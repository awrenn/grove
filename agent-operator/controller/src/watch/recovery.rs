//! Opt-in Linux client benchmark. The live Kubernetes client is used only
//! for reads. The controller has a separate test API, store and workers.
use super::*;
use anyhow::{ensure, Result};
use axum::{body::Body, http::Request};
use futures_util::TryStreamExt;
use kube::{client::Body as RequestBody, config::KubeConfigOptions, Client, Config};
use std::{env, sync::Arc, time::Instant};

#[derive(Default)]
struct Sample {
    pages: [usize; 2],
    watches: usize,
    expired: Option<Instant>,
    resumed: Option<Instant>,
    bytes: usize,
    start: Option<Instant>,
    list: Option<Instant>,
    received: Option<Instant>,
}

fn memory(key: &str) -> usize {
    std::fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find_map(|s| s.strip_prefix(key))
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

#[tokio::test]
#[ignore = "requires a disposable deployment with stable resident runs"]
async fn live_run_watch_recovery() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(180), measure()).await?
}

async fn measure() -> Result<()> {
    let ns = env::var("GROVE_BENCH_NAMESPACE")?;
    let cfg = Config::from_kubeconfig(&KubeConfigOptions {
        context: Some(env::var("GROVE_BENCH_CONTEXT")?),
        ..Default::default()
    })
    .await?;
    ensure!(cfg.cluster_url.to_string().trim_end_matches('/') == env::var("GROVE_BENCH_API")?);
    let live = Client::try_from(cfg)?;
    let mut agents = Api::<Agent>::namespaced(live.clone(), &ns)
        .list(&Default::default())
        .await?
        .items;
    ensure!(agents.iter().filter(|a| a.spec.owner.is_none()).count() == 1);
    let (mut app, objects, _) = crate::tests::fixture().await;
    app.root = agents
        .iter()
        .find(|a| a.spec.owner.is_none())
        .expect("root")
        .id();
    for a in &mut agents {
        // Test catalog and isolation policy are local. No sandbox work is dispatched.
        a.spec.services.clear();
        a.spec.secure = Some(false);
        objects.lock().await.insert(
            format!("agents/{}", a.name_any()),
            serde_json::to_value(&a)?,
        );
    }
    let inv = Inventory::default();
    inv.agents(watcher::Event::Restarted(agents));
    inv.schedules(watcher::Event::Restarted(vec![]));
    let stats = Arc::new(Mutex::new(Sample::default()));
    let state = stats.clone();
    let proceed = Arc::new(Notify::new());
    let gate = proceed.clone();
    let resumed = Arc::new(Notify::new());
    let done = resumed.clone();
    let client = Client::new(
        tower::service_fn(move |mut req: Request<RequestBody>| {
            let (live, state, gate, done) =
                (live.clone(), state.clone(), gate.clone(), done.clone());
            async move {
                assert_eq!(req.method(), "GET");
                let path = req.uri().path().to_string();
                let mut query = req.uri().query().unwrap_or("").to_string();
                let watch = query.contains("watch=true");
                let initial = {
                    let mut s = state.lock().unwrap();
                    if watch {
                        s.watches += 1;
                        s.watches == 1
                    } else {
                        let initial = s.watches == 0;
                        s.pages[usize::from(!initial)] += 1;
                        if !initial {
                            s.list.get_or_insert_with(Instant::now);
                        }
                        initial
                    }
                };
                if watch && initial {
                    gate.notified().await;
                    // Change only this client's first watch cursor. The API server
                    // must actually report Expired before the sample is accepted.
                    query = query
                        .split('&')
                        .map(|q| {
                            if q.starts_with("resourceVersion=") {
                                "resourceVersion=1"
                            } else {
                                q
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("&");
                    assert!(query.contains("resourceVersion=1"));
                    state.lock().unwrap().start = Some(Instant::now());
                }
                *req.uri_mut() = format!("{path}?{query}").parse().unwrap();
                let response = live.send(req).await?;
                assert!(response.status().is_success());
                let (parts, body) = response.into_parts();
                if watch && !initial {
                    state.lock().unwrap().resumed = Some(Instant::now());
                    done.notify_one();
                }
                let mut error = Vec::new();
                let stream = Body::new(body).into_data_stream().inspect_ok(move |chunk| {
                    if watch && initial {
                        error.extend_from_slice(chunk);
                        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&error) {
                            assert_eq!(v["object"]["code"], 410);
                            state.lock().unwrap().expired = Some(Instant::now());
                        }
                    } else if !watch && !initial {
                        let mut s = state.lock().unwrap();
                        s.bytes += chunk.len();
                        s.received = Some(Instant::now());
                    }
                });
                Ok::<_, kube::Error>(axum::http::Response::from_parts(
                    parts,
                    Body::from_stream(stream),
                ))
            }
        }),
        ns,
    );
    let mut controller = Controller::default();
    let api = Api::<AgentRun>::default_namespaced(client);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let watch = reflect(api, |e| {
        let watcher::Event::Restarted(rows) = e else {
            panic!("run inventory changed during measurement")
        };
        let len = rows.len();
        let start = Instant::now();
        inv.runs(watcher::Event::Restarted(rows));
        tx.send((len, start.elapsed())).unwrap();
    });
    let check = async {
        let (len, _) = rx.recv().await.unwrap();
        let active = inv.runs.snapshot(true).0;
        ensure!(!active.is_empty());
        for run in &active {
            ensure!(run.status.as_ref().unwrap().phase == "Running" && run.spec.persistent);
            let uid = run.uid().unwrap();
            objects.lock().await.insert(
                format!("agentruns/{}", run.name_any()),
                serde_json::to_value(run)?,
            );
            let owner = inv
                .agent(run.spec.invocation.agent_uid.as_ref().unwrap())
                .unwrap();
            crate::tests::login(&mut *app.db.lock().await, &owner, &uid);
            controller
                .workers
                .insert(uid, tokio::spawn(std::future::pending()));
        }
        controller.step(&app, &inv).await;
        ensure!(controller.dirty.len() == active.len());
        controller.dirty.clear();
        let rss = memory("VmRSS:");
        std::fs::write("/proc/self/clear_refs", "5")?;
        proceed.notify_one();
        let (count, index) = rx.recv().await.unwrap();
        ensure!(len == count && inv.catalog.lock().unwrap().pending.empty());
        let indexed = Instant::now();
        let peak = memory("VmHWM:");
        let recovered = inv.runs.snapshot(true).0;
        ensure!(
            recovered.len() == active.len()
                && recovered
                    .iter()
                    .all(|r| controller.workers.contains_key(&r.uid().unwrap()))
        );
        let pass = Instant::now();
        controller.step(&app, &inv).await;
        let reconciled = Instant::now();
        ensure!(controller.dirty.is_empty() && controller.workers.len() == active.len());
        for task in controller.workers.values() {
            task.abort();
        }
        resumed.notified().await;
        let s = stats.lock().unwrap();
        ensure!(s.pages[0] > 0 && s.pages[0] == s.pages[1] && s.watches == 2);
        let expired = s.expired.unwrap();
        let ms = |d: Duration| d.as_secs_f64() * 1000.;
        let start = s.start.unwrap();
        let list = s.list.unwrap();
        let received = s.received.unwrap();
        eprintln!(
            "RECOVERY {}",
            serde_json::json!({
               "pages":s.pages[1],"runs":len,"active":active.len(),"bytes":s.bytes,"rss_kib":rss,"peak_kib":peak,
               "expiry_ms":ms(expired-start),"backoff_ms":ms(list-expired),"transfer_ms":ms(received-list),
               "decode_index_ms":ms(indexed-received),"index_ms":ms(index),
               "pass_ms":ms(reconciled-pass),"reconciled_ms":ms(reconciled-start),"total_ms":ms(reconciled.max(s.resumed.unwrap())-start)
            })
        );
        Ok(())
    };
    tokio::select! {_ = watch => anyhow::bail!("watch stopped"), result=check=>result}
}
