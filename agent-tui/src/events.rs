//! Subscribe via the configured Grove gateway or Kubernetes transport.
use anyhow::{Context, Result, ensure};
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use http_body_util::{BodyExt, Empty};
use hyper::{Request, body::Bytes, client::conn::http1};
use hyper_util::rt::TokioIo;
use k8s_openapi::api::core::v1::Pod;
use kube::{
    Api, Client, Config,
    api::{ListParams, Portforwarder},
    config::KubeConfigOptions,
};
use std::{
    sync::mpsc::{self, SyncSender},
    time::{Duration, Instant},
};
use tokio::time::{sleep, timeout};

const PORT: u16 = 9099;
const FLEET_PORT: u16 = 9102;
pub const TTL: Duration = Duration::from_secs(5);

pub struct Link {
    pub id: i64,
    pub source: String,
    pub destination: String,
    pub at: Instant,
}
pub enum Update {
    Connected,
    Offline,
    RunsChanged,
    Fleet {
        snapshot: bool,
        change: crate::fleet_view::Change,
    },
    Message(Link),
}

pub fn listen(
    context: String,
    namespace: String,
    enrolled: bool,
) -> (mpsc::Receiver<Update>, tokio::sync::watch::Sender<()>) {
    let (reset, mut restart) = tokio::sync::watch::channel(());
    let (tx, rx) = mpsc::sync_channel(128);
    std::thread::spawn(move || {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        runtime.block_on(async move {
            let port = if enrolled { FLEET_PORT } else { PORT };
            loop {
                if let Ok(Ok((mut tunnel, port, token))) =
                    timeout(Duration::from_secs(12), connect(&context, &namespace, port)).await
                {
                    if let Some(io) = tunnel.take_stream(port) {
                        if enrolled {
                            tokio::select! {
                                _ = authenticated(io, &tx,token) => (),
                                result = restart.changed() => {
                                    tunnel.abort();
                                    if result.is_err() { return; }
                                    continue;
                                }
                            }
                        } else {
                            let _ = read(io, &tx, false).await;
                        }
                    }
                    tunnel.abort();
                }
                if tx.send(Update::Offline).is_err() {
                    break;
                }
                sleep(Duration::from_secs(5)).await;
            }
        });
    });
    (rx, reset)
}

async fn connect(
    context: &str,
    namespace: &str,
    port: u16,
) -> Result<(Tunnel, u16, Option<String>)> {
    let op = operator_connection(context, namespace).await?;
    let token = if port == FLEET_PORT {
        crate::chat::session(&op).await?
    } else {
        None
    };
    let port = if token.is_some() { 9104 } else { port };
    Ok((forward(&op, port).await?, port, token))
}
pub async fn operator_connection(context: &str, namespace: &str) -> Result<Operator> {
    if let Some(endpoint) = crate::network::endpoint(context) {
        return Ok(Operator::Gateway(endpoint.to_owned()));
    }
    Ok(Operator::Cluster(
        Api::namespaced(kube_client(context).await?, namespace),
        format!("kube:{context}/{namespace}"),
    ))
}

pub async fn kube_client(context: &str) -> Result<Client> {
    ensure!(
        crate::network::endpoint(context).is_none(),
        "Kubernetes administration requires --context"
    );
    let config = Config::from_kubeconfig(&KubeConfigOptions {
        context: Some(context.to_owned()),
        ..Default::default()
    })
    .await?;
    Ok(Client::try_from(config)?)
}

// Reuse the Kubernetes client, but resolve the current ready controller
// for every new tunnel so a rollout cannot leave us bound to an old pod.
pub enum Operator {
    Cluster(Api<Pod>, String),
    Gateway(String),
}
impl Operator {
    pub fn target(&self) -> String {
        match self {
            Self::Cluster(_, id) => id.clone(),
            Self::Gateway(host) => format!("tls://{host}"),
        }
    }
}
pub enum Tunnel {
    Cluster(Portforwarder),
    Gateway(Option<crate::network::Io>),
}
impl Tunnel {
    pub fn take_stream(&mut self, port: u16) -> Option<crate::network::Io> {
        match self {
            Self::Cluster(t) => t
                .take_stream(port)
                .map(|s| Box::new(s) as crate::network::Io),
            Self::Gateway(io) => io.take(),
        }
    }
    pub fn abort(self) {
        if let Self::Cluster(t) = self {
            t.abort();
        }
    }
}
pub async fn forward(operator: &Operator, port: u16) -> Result<Tunnel> {
    use crate::transport::Channel;
    let pods = match operator {
        Operator::Cluster(pods, _) => pods,
        Operator::Gateway(endpoint) => {
            let channel = match port {
                9100 => Channel::Device,
                9101 => Channel::Enrollment,
                9104 => Channel::SessionFleet,
                FLEET_PORT => Channel::Fleet,
                _ => anyhow::bail!("Gateway requires an enrolled Grove identity"),
            };
            return Ok(Tunnel::Gateway(Some(
                crate::network::connect(endpoint, channel).await?,
            )));
        }
    };
    let targets = ready_pods(pods, "agent-operator").await?;
    let operator = single_operator(&targets)?;
    Ok(Tunnel::Cluster(pods.portforward(operator, &[port]).await?))
}

fn single_operator(targets: &[String]) -> Result<&str> {
    let [name] = targets else {
        anyhow::bail!("Unexpected ready pods for agent-operator")
    };
    Ok(name)
}

async fn ready_pods(pods: &Api<Pod>, service: &str) -> Result<Vec<String>> {
    use k8s_openapi::api::discovery::v1::EndpointSlice;
    let namespace = pods
        .resource_url()
        .split("/namespaces/")
        .nth(1)
        .and_then(|p| p.split('/').next())
        .context("namespaced connection required")?;
    let slices = Api::<EndpointSlice>::namespaced(pods.clone().into_client(), namespace);
    let list = slices
        .list(&ListParams::default().labels(&format!("kubernetes.io/service-name={service}")))
        .await?;
    Ok(ready_names(list, namespace))
}

fn ready_names(
    list: impl IntoIterator<Item = k8s_openapi::api::discovery::v1::EndpointSlice>,
    namespace: &str,
) -> Vec<String> {
    let mut targets = std::collections::BTreeSet::new();
    for slice in list {
        if slice.metadata.deletion_timestamp.is_some() {
            continue;
        }
        for endpoint in slice.endpoints {
            if !endpoint.conditions.is_some_and(|c| {
                c.ready == Some(true) && c.terminating != Some(true) && c.serving != Some(false)
            }) {
                continue;
            }
            if let Some(target) = endpoint.target_ref
                && target.kind.as_deref() == Some("Pod")
                && target.namespace.as_deref() == Some(namespace)
                && let Some(name) = target.name
            {
                targets.insert(name);
            }
        }
    }
    targets.into_iter().collect()
}

pub async fn gateway_pods(pods: &Api<Pod>) -> Result<Vec<String>> {
    let targets = ready_pods(pods, "grove-gateway").await?;
    gateway_order(targets, &mut rand::thread_rng())
}

fn gateway_order(mut targets: Vec<String>, rng: &mut impl rand::Rng) -> Result<Vec<String>> {
    use rand::seq::SliceRandom;
    ensure!(!targets.is_empty(), "No ready pods for grove-gateway");
    targets.shuffle(rng);
    Ok(targets)
}

async fn authenticated(
    io: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    tx: &SyncSender<Update>,
    token: Option<String>,
) -> Result<()> {
    if let Some(token) = token {
        use tokio::io::AsyncWriteExt;
        let mut io = io;
        io.write_u16(token.len().try_into()?).await?;
        io.write_all(token.as_bytes()).await?;
        io.flush().await?;
        return read(io, tx, true).await;
    }
    let tls = timeout(
        Duration::from_secs(10),
        crate::chat::device_tls()?.connect("mailbox.internal".try_into()?, io),
    )
    .await??;
    read(tls, tx, true).await
}
async fn read(
    io: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    tx: &SyncSender<Update>,
    fleet: bool,
) -> Result<()> {
    let (mut sender, connection) = http1::handshake(TokioIo::new(io)).await?;
    let consume = async {
        let req = Request::get(if fleet {
            "/v1/fleet"
        } else {
            "/v1/events?types=message.sent,run.started,run.finished"
        })
        .header("Host", "localhost")
        .header("Accept", "text/event-stream")
        .body(Empty::<Bytes>::new())?;
        let response = timeout(Duration::from_secs(10), sender.send_request(req)).await??;
        ensure!(
            response.status() == 200
                && response
                    .headers()
                    .get("content-type")
                    .is_some_and(|h| h == "text/event-stream"),
            "Missing SSE endpoint"
        );
        if !fleet {
            tx.send(Update::Connected)?;
        }
        let mut initialized = !fleet;
        // Axum sends heartbeat comments even during long periods of silence.
        // Apply the deadline to raw chunks, before the SSE decoder hides them.
        let chunks = futures_util::stream::try_unfold(
            response.into_body().into_data_stream(),
            |mut body| async move {
                let next = timeout(Duration::from_secs(45), body.next()).await?;
                Ok::<_, anyhow::Error>(next.transpose()?.map(|chunk| (chunk, body)))
            },
        );
        let data = chunks.eventsource();
        futures_util::pin_mut!(data);
        while let Some(event) = data.next().await {
            let event = event?;
            if fleet && matches!(event.event.as_str(), "fleet.snapshot" | "fleet.changed") {
                let snapshot = event.event == "fleet.snapshot";
                ensure!(snapshot || initialized, "Missing fleet snapshot");
                initialized = true;
                let change = serde_json::from_str(&event.data)?;
                tx.try_send(Update::Fleet { snapshot, change })
                    .map_err(|_| anyhow::anyhow!("event consumer unavailable"))?;
                continue;
            }
            ensure!(initialized, "Missing fleet snapshot");
            if !fleet && matches!(event.event.as_str(), "run.started" | "run.finished") {
                tx.try_send(Update::RunsChanged)
                    .map_err(|_| anyhow::anyhow!("event consumer unavailable"))?;
                continue;
            }
            if event.event != "message.sent" {
                continue;
            }
            let msg: serde_json::Value = serde_json::from_str(&event.data)?;
            let (Some(source), Some(destination)) =
                (msg["source"].as_str(), msg["destination"].as_str())
            else {
                continue;
            };
            if source.is_empty() || destination.is_empty() || source == destination {
                continue;
            }
            tx.try_send(Update::Message(Link {
                id: msg["id"].as_i64().unwrap_or_default(),
                source: source.into(),
                destination: destination.into(),
                at: Instant::now(),
            }))
            .map_err(|_| anyhow::anyhow!("event consumer unavailable"))?;
        }
        Ok(())
    };
    tokio::select! {result=connection=>Ok(result?), result=consume=>result}
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn gateway_balances_unique_ready_pods_only() {
        use rand::SeedableRng;
        use serde_json::json;
        let endpoint = |name: &str| {
            json!({
                "addresses":["10.0.0.1"], "conditions":{"ready":true},
                "targetRef":{"kind":"Pod","namespace":"lab","name":name}
            })
        };
        let mut excluded = vec![
            endpoint("draining"),
            endpoint("down"),
            endpoint("foreign"),
            endpoint("stopped"),
            endpoint("other"),
        ];
        excluded[0]["conditions"]["terminating"] = json!(true);
        excluded[1]["conditions"]["ready"] = json!(false);
        excluded[2]["targetRef"]["namespace"] = json!("other");
        excluded[3]["conditions"]["serving"] = json!(false);
        excluded[4]["targetRef"]["kind"] = json!("Service");
        excluded.extend([endpoint("a"), endpoint("b")]);
        let slices = [
            json!({"addressType":"IPv4","endpoints":excluded}),
            json!({"addressType":"IPv4","endpoints":[endpoint("a")]}),
            json!({"addressType":"IPv4","metadata":{"deletionTimestamp":"2026-12-01T00:00:00Z"},"endpoints":[endpoint("gone")]}),
        ].map(|v|serde_json::from_value(v).unwrap());
        let ready = ready_names(slices, "lab");
        assert_eq!(ready, ["a", "b"]);
        assert!(single_operator(&ready).is_err());
        assert_eq!(single_operator(&ready[..1]).unwrap(), "a");
        assert!(single_operator(&[]).is_err());
        let mut rng = rand::rngs::StdRng::seed_from_u64(87);
        assert!(gateway_order(vec![], &mut rng).is_err());
        let mut first = 0;
        for _ in 0..1000 {
            let candidates = gateway_order(ready.clone(), &mut rng).unwrap();
            first += usize::from(candidates[0] == "a");
            assert_ne!(candidates[0], candidates[1]);
        }
        assert!((430..570).contains(&first));
    }

    #[tokio::test]
    async fn authenticated_feed_requires_a_snapshot_and_decodes_domain_deltas() {
        for initial in [true, false] {
            let (client, mut server) = tokio::io::duplex(2048);
            let (tx, rx) = mpsc::sync_channel(8);
            let fake = async move {
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(server.read_u8().await.unwrap());
                }
                assert!(request.starts_with(b"GET /v1/fleet HTTP/1.1"));
                let first = if initial {
                    "event: fleet.snapshot\ndata: {\"updated\":[],\"removed\":[]}\n\n"
                } else {
                    ""
                };
                server.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n{first}event: fleet.changed\ndata: {{\"updated\":[],\"removed\":[\"old\"]}}\n\n").as_bytes()).await.unwrap();
                server.shutdown().await.unwrap();
            };
            let (_, result) = tokio::join!(fake, read(client, &tx, true));
            if !initial {
                assert!(result.is_err() && rx.try_recv().is_err());
                continue;
            }
            assert!(matches!(
                rx.try_recv(),
                Ok(Update::Fleet { snapshot: true, .. })
            ));
            let Update::Fleet {
                snapshot: false,
                change,
            } = rx.try_recv().unwrap()
            else {
                panic!("missing delta")
            };
            assert_eq!(change.removed, ["old"]);
        }
    }

    #[tokio::test]
    async fn subscribe_and_decode_split_frames() {
        let (client, mut server) = tokio::io::duplex(512);
        let (tx, rx) = mpsc::sync_channel(8);
        let fake = async move {
            let mut request = vec![];
            while !request.ends_with(b"\r\n\r\n") {
                request.push(server.read_u8().await.unwrap());
            }
            assert!(request.starts_with(
                b"GET /v1/events?types=message.sent,run.started,run.finished HTTP/1.1"
            ));
            server.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n: ping\n\nevent: run.started\ndata: {}\n\nevent: message.").await.unwrap();
            tokio::task::yield_now().await;
            server
                .write_all(b"sent\ndata: {\"id\":7,\"source\":\"a\",\"destination\":\"b\"}\n\n")
                .await
                .unwrap();
            let next = || async {
                loop {
                    if let Ok(update) = rx.try_recv() {
                        return update;
                    }
                    tokio::task::yield_now().await;
                }
            };
            assert!(matches!(next().await, Update::Connected));
            assert!(matches!(next().await, Update::RunsChanged));
            let Update::Message(link) = next().await else {
                panic!("missing message")
            };
            assert_eq!(link.id, 7);
            assert_eq!(
                (link.source.as_str(), link.destination.as_str()),
                ("a", "b")
            );
        };
        timeout(Duration::from_secs(2),async{
            tokio::select!{result=read(client,&tx,false)=>panic!("premature disconnect {result:?}"),()=fake=>{}}
        }).await.unwrap();
    }
}
