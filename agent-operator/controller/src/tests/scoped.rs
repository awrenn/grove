use super::*;
use kube::runtime::watcher::Event::{Applied, Deleted, Restarted};

type Requests = Arc<std::sync::Mutex<Vec<String>>>;

// Observe actual kube-client requests. Fail the test if a dispatch lookup
// holds SQLite across the network, even when the fake API responds immediately.
fn trace(app: &mut App, objects: Objects) -> Requests {
    let calls = Requests::default();
    let seen = calls.clone();
    let db = app.db.clone();
    let client = Client::new(
        tower::service_fn(move |req: Request<kube::client::Body>| {
            let path = req.uri().path().split("/test-namespace/").last().unwrap();
            let kind = path.split('/').next().unwrap();
            assert!(
                db.try_lock().is_ok(),
                "locked during {} {path}",
                req.method()
            );
            seen.lock().unwrap().push(format!(
                "{} {kind}{}",
                req.method(),
                if path.contains('/') { "/key" } else { "" }
            ));
            serve(objects.clone(), req)
        }),
        "test-namespace",
    );
    app.schedules = Api::default_namespaced(client.clone());
    app.agents = Api::default_namespaced(client.clone());
    app.client = client.clone();
    app.runs = Api::default_namespaced(client);
    calls
}
fn take(calls: &Requests) -> Vec<String> {
    std::mem::take(&mut *calls.lock().unwrap())
}

async fn populate(app: &App, objects: &Objects, count: usize) {
    let mut data = objects.lock().await;
    for n in 0..count {
        let name = format!("other-{n}");
        let inv = Invocation::named(name.clone(), "task".into());
        let mut run = AgentRun::new(&name, AgentRunSpec::new(inv.clone()));
        run.metadata.uid = Some(format!("run-{n}"));
        run.spec.parent_run = Some(name.clone());
        data.insert(format!("agentruns/{name}"), json!(run));
        app.inventory.runs(Applied(run));
        let mut s = AgentSchedule::new(
            &name,
            AgentScheduleSpec {
                invocation: inv,
                cron: "* * * * *".into(),
                timezone: "UTC".into(),
                owner: Some(name.clone()),
                creator: Some(name.clone()),
                suspended: false,
            },
        );
        s.metadata.uid = Some(format!("schedule-{n}"));
        data.insert(format!("agentschedules/{name}"), json!(s));
        app.inventory.schedules(Applied(s));
    }
}

#[tokio::test]
async fn scoped_request_counts_and_admin_pages() -> Result<()> {
    let (mut app, objects, root) = fixture().await;
    let owner = app
        .create_agent(
            "owner",
            Definition {
                profiles: vec!["self-scheduling".into()],
                instructions: "check".into(),
                ..Default::default()
            },
            &app.root,
            &app.root,
        )
        .await?;
    let token = login(&mut *app.db.lock().await, &owner, "own");
    let calls = trace(&mut app, objects.clone());
    let mut baseline = None;
    for count in [0, 2048] {
        populate(&app, &objects, count).await;
        // Compare two first invocations, including their revision POSTs.
        let worker = app
            .create_agent(
                &format!("worker-{count}"),
                Definition {
                    instructions: "work".into(),
                    ..Default::default()
                },
                &app.root,
                &app.root,
            )
            .await?;

        action(
            &app,
            &root,
            json!({"action":"invoke","target":worker.id(),"task":"test"}),
        )
        .await?;
        let response = action(
            &app,
            &token,
            json!({"action":"schedule_self","task":"check","cron":"* * * * *","timezone":"UTC"}),
        )
        .await?;
        let uid = &response["schedule"];
        // Withhold the watch event and simulate a relist taken before the POST.
        if count == 0 {
            app.inventory.schedules(Restarted(vec![]));
        }
        let list = action(&app, &token, json!({"action":"list_schedules"})).await?;
        let rows = list["schedules"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], *uid);
        action(
            &app,
            &token,
            json!({"action":"modify_schedule","target":uid,"suspended":true}),
        )
        .await?;
        action(
            &app,
            &token,
            json!({"action":"delete_schedule","target":uid}),
        )
        .await?;
        let current = take(&calls);
        assert!(!current
            .iter()
            .any(|s| s == "GET agentruns" || s == "GET agentschedules"));
        assert_eq!(
            current
                .iter()
                .filter(|s| *s == "GET agentschedules/key")
                .count(),
            3
        );
        if let Some(expected) = &baseline {
            assert_eq!(&current, expected);
        }
        baseline = Some(current);
    }
    let list = action(&app, &root, json!({"action":"list_schedules"})).await?;
    assert_eq!(list["schedules"].as_array().unwrap().len(), 2048);
    assert_eq!(
        take(&calls)
            .iter()
            .filter(|s| *s == "GET agentschedules")
            .count(),
        21
    );
    Ok(())
}

#[tokio::test]
async fn replaced_schedule_and_changed_owner_cannot_be_mutated() -> Result<()> {
    let (app, objects, root) = fixture().await;
    let owner = app
        .create_agent(
            "owner",
            Definition {
                profiles: vec!["self-scheduling".into()],
                instructions: "check".into(),
                ..Default::default()
            },
            &app.root,
            &app.root,
        )
        .await?;
    let token = login(&mut *app.db.lock().await, &owner, "own");
    let response = action(
        &app,
        &token,
        json!({"action":"schedule_self","task":"check","cron":"* * * * *","timezone":"UTC"}),
    )
    .await?;
    let uid = response["schedule"].as_str().unwrap();
    let name = app.inventory.schedule_name(uid).unwrap();
    let mut s = app.schedules.get(&name).await?;
    app.inventory.schedules(Applied(s.clone()));
    let original = s.clone();
    for replacement in [false, true] {
        s.spec.owner = Some(app.root.clone());
        if replacement {
            s.metadata.uid = Some(Uuid::new_v4().to_string());
        }
        let key = format!("agentschedules/{name}");
        objects.lock().await.insert(key.clone(), json!(s));
        for op in ["modify_schedule", "delete_schedule"] {
            let who = if replacement { &root } else { &token };
            assert!(action(
                &app,
                who,
                json!({"action":op,"target":uid,"suspended":true})
            )
            .await
            .is_err());
        }
        assert!(
            action(&app, &token, json!({"action":"list_schedules"})).await?["schedules"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert_eq!(objects.lock().await[&key], json!(s));
    }
    app.inventory.schedules(Applied(s.clone()));
    app.inventory.schedules(Deleted(original));
    assert!(app.inventory.schedule_name(uid).is_none());
    assert_eq!(app.inventory.schedule_name(&s.uid().unwrap()), Some(name));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_children_are_bounded_before_watch_and_after_relist() -> Result<()> {
    let (app, objects, token) = fixture().await;
    let peer = app
        .create_agent(
            "peer",
            Definition {
                instructions: "work".into(),
                ..Default::default()
            },
            &app.root,
            &app.root,
        )
        .await?;
    let request = json!({"action":"invoke","task":"work","target":peer.id()});
    let mut group = tokio::task::JoinSet::new();
    for n in 0..24 {
        let app = app.clone();
        let t = token.clone();
        let req = if n % 2 == 0 {
            request.clone()
        } else {
            json!({"action":"spawn","definition":{"instructions":"work"},"task":"work"})
        };
        group.spawn(async move { action(&app, &t, req).await });
    }
    let mut admitted = 0;
    while let Some(res) = group.join_next().await {
        match res? {
            Ok(_) => admitted += 1,
            Err(e) => assert_eq!(feedback::failure(e).status(), 429),
        }
    }
    assert_eq!(admitted, 3);
    let runs = app.runs.list(&Default::default()).await?.items;
    assert_eq!(runs.len(), 3);
    assert!(app.inventory.child_available("unrelated"));
    app.inventory.runs(Restarted(vec![]));
    assert_eq!(
        feedback::failure(action(&app, &token, request.clone()).await.unwrap_err()).status(),
        429
    );
    app.inventory.runs(Applied(runs[0].clone()));
    app.inventory.runs(Applied(runs[0].clone()));
    assert!(!app.inventory.child_available("root"));
    app.inventory.runs(Restarted(runs.clone()));
    assert!(!app.inventory.child_available("root"));
    let mut finished = runs[0].clone();
    finished.status.as_mut().unwrap().phase = "Succeeded".into();
    objects.lock().await.insert(
        format!("agentruns/{}", finished.name_any()),
        json!(finished),
    );
    app.inventory.runs(Applied(finished));
    action(&app, &token, request.clone()).await?;
    assert_eq!(
        feedback::failure(action(&app, &token, request).await.unwrap_err()).status(),
        429
    );
    Ok(())
}

#[tokio::test]
async fn ambiguous_create_cannot_be_freed_by_an_early_404() -> Result<()> {
    let (mut app, objects, token) = fixture().await;
    let worker = app
        .create_agent(
            "worker",
            Definition {
                instructions: "work".into(),
                ..Default::default()
            },
            &app.root,
            &app.root,
        )
        .await?;
    let req = json!({"action":"invoke","target":worker.id(),"task":"check"});
    let original = app.runs.clone();
    for code in [403, 504] {
        app.runs = Api::default_namespaced(Client::new(
            tower::service_fn(move |request: Request<kube::client::Body>| async move {
                assert_eq!(request.method(), "POST");
                Ok::<_,Infallible>(Response::builder().status(code).body(Body::from(json!({
                "kind":"Status","status":"Failure","reason":"Failure","message":"create failed","code":code
            }).to_string())).unwrap())
            }),
            "test-namespace",
        ));
        assert!(action(&app, &token, req.clone()).await.is_err());
    }
    app.runs = original;
    // The rejected POST released its slot. The ambiguous one has no object
    // visible yet and must still count even after a relist and keyed reads.
    action(&app, &token, req.clone()).await?;
    action(&app, &token, req.clone()).await?;
    app.inventory.runs(Restarted(vec![]));
    assert_eq!(
        feedback::failure(action(&app, &token, req.clone()).await.unwrap_err()).status(),
        429
    );
    let runs = app.runs.list(&Default::default()).await?.items;
    assert_eq!(runs.len(), 2);
    // A confirmed create that disappeared before delivery can be reclaimed.
    objects
        .lock()
        .await
        .remove(&format!("agentruns/{}", runs[0].name_any()));
    action(&app, &token, req).await?;
    assert!(!app.inventory.child_available("root"));
    Ok(())
}

#[tokio::test]
async fn manager_lists_only_live_owned_agents_without_scanning_neighbors() -> Result<()> {
    let (mut app, objects, _) = fixture().await;
    let owner = app
        .create_agent(
            "manager",
            Definition {
                profiles: vec!["orchestration".into()],
                instructions: "manage".into(),
                ..Default::default()
            },
            &app.root,
            &app.root,
        )
        .await?;
    let token = login(&mut *app.db.lock().await, &owner, "manager-run");
    let list = json!({"action":"list_agents"});
    assert!(action(&app, &token, list.clone()).await.is_err());
    let root: Agent = serde_json::from_value(objects.lock().await["agents/shepherd"].clone())?;
    app.inventory.agents(Restarted(vec![root, owner.clone()]));
    let mut child = app
        .create_agent(
            "worker",
            Definition {
                instructions: "work".into(),
                ..Default::default()
            },
            &owner.id(),
            &owner.id(),
        )
        .await?;
    // A list started before the child was created arrives after its POST.
    app.inventory.agents(Restarted(vec![owner.clone()]));
    let calls = trace(&mut app, objects.clone());
    // The first read precedes watch delivery. The second follows watch
    // delivery and growth of another owner's population.
    for count in [0, 1024] {
        if count > 0 {
            app.inventory.agents(Applied(child.clone()));
            for n in 0..count {
                let mut other = child.clone();
                other.metadata.name = Some(format!("neighbor-{n}"));
                other.metadata.uid = Some(format!("other-{n}"));
                other.spec.owner = Some(app.root.clone());
                app.inventory.agents(Applied(other));
            }
        }
        let rows = action(&app, &token, list.clone()).await?;
        assert_eq!(
            rows["agents"],
            json!([{"id":child.id(),"name":"worker","suspended":false}])
        );
        assert_eq!(take(&calls), ["GET agents/key", "GET agents/key"]);
    }
    let mut retired = child.clone();
    retired.spec.retired = true;
    objects
        .lock()
        .await
        .insert("agents/worker".into(), json!(retired));
    assert_eq!(
        action(&app, &token, list.clone()).await?["agents"],
        json!([])
    );
    assert_eq!(take(&calls), ["GET agents/key", "GET agents/key"]);
    // A replacement with the same name and owner is still a different identity.
    let mut replacement = child.clone();
    replacement.metadata.uid = Some(Uuid::new_v4().to_string());
    objects
        .lock()
        .await
        .insert("agents/worker".into(), json!(replacement));
    assert_eq!(
        action(&app, &token, list.clone()).await?["agents"],
        json!([])
    );
    assert_eq!(take(&calls), ["GET agents/key", "GET agents/key"]);
    child.spec.owner = Some(app.root.clone());
    objects
        .lock()
        .await
        .insert("agents/worker".into(), json!(child));
    assert_eq!(
        action(&app, &token, list.clone()).await?["agents"],
        json!([])
    );
    assert_eq!(take(&calls), ["GET agents/key", "GET agents/key"]);
    app.inventory.agents(Applied(child));
    assert_eq!(action(&app, &token, list).await?["agents"], json!([]));
    assert_eq!(take(&calls), ["GET agents/key"]);
    Ok(())
}

#[tokio::test]
async fn watch_miss_waits_for_uid_and_rejects_a_reused_name_without_listing() -> Result<()> {
    let (mut app, objects, _) = fixture().await;
    let mut late = app.agents.get("shepherd").await?;
    late.metadata.name = Some("late".into());
    late.metadata.uid = Some(Uuid::new_v4().to_string());
    late.spec.owner = Some(app.root.clone());
    objects
        .lock()
        .await
        .insert("agents/late".into(), json!(late));
    let calls = trace(&mut app, objects.clone());
    let make = || AgentRunSpec::new(Invocation::named(late.id(), "work".into()));
    let run = app.create_run("early", make()).await?;
    let mut workers = reconcile::Workers::new();
    let uid = run.uid().unwrap();
    workers.insert(uid.clone(), tokio::spawn(std::future::pending()));
    app.run(&run, &[], &mut workers, &[]).await?;
    let pending = app.runs.get("early").await?;
    assert_eq!(
        pending.status.as_ref().unwrap().reason.as_deref(),
        Some("AwaitingAgent")
    );
    assert!(app.db.lock().await.phase(&uid).is_err());
    app.inventory.agents(Applied(late.clone()));
    app.run(&pending, &[], &mut workers, &[]).await?;
    assert_eq!(app.db.lock().await.phase(&uid)?, Phase::Provisioning);
    workers.remove(&uid).unwrap().abort();
    app.inventory.agents(Deleted(late.clone()));
    objects.lock().await.get_mut("agents/late").unwrap()["metadata"]["uid"] =
        json!(Uuid::new_v4().to_string());
    let stale = app.create_run("stale", make()).await?;
    app.run(&stale, &[], &mut workers, &[]).await?;
    assert_eq!(
        app.runs.get("stale").await?.status.unwrap().phase,
        "Rejected"
    );
    assert!(!take(&calls).iter().any(|p| p == "GET agents"));
    Ok(())
}

#[tokio::test]
async fn active_page_work_is_independent_of_retained_history() -> Result<()> {
    use rusqlite::StatementStatus;
    let (app, _, token) = fixture().await;
    let db = app.db.lock().await;
    let conn = db.connection();
    conn.execute_batch("WITH RECURSIVE seq(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM seq WHERE x<80)
        INSERT INTO runs(uid,agent,phase,hops) SELECT printf('a%03d',x),'agent','provisioning',1 FROM seq;
        INSERT INTO transitions(run,event,phase,at) SELECT uid,'start',phase,unixepoch()-90 FROM runs;
        INSERT INTO transitions(run,event,phase,at) SELECT uid,'later',phase,unixepoch()-10 FROM runs;")?;
    let measure = || -> Result<i32> {
        let mut q = conn.prepare(db::ACTIVE_RUNS)?;
        let rows = q
            .query_map([0], |r| r.get::<_, i64>(3))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(rows.len(), 50);
        assert!(rows.iter().all(|age| *age >= 90));
        Ok(q.get_status(StatementStatus::VmStep))
    };
    let before = measure()?;
    conn.execute_batch("WITH RECURSIVE seq(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM seq WHERE x<20000)
        INSERT INTO runs(uid,agent,phase,hops) SELECT printf('0%06d',x),'agent','succeeded',1 FROM seq;
        INSERT INTO transitions(run,event,phase) SELECT uid,'finish',phase FROM runs WHERE phase='succeeded';")?;
    let after = measure()?;
    eprintln!("active page VM steps before={before} after={after}");
    assert_eq!(before, after);
    drop(db);
    let page = action(&app, &token, json!({"action":"list_runs","after":50})).await?;
    assert_eq!(page["runs"][0]["id"], "a051");
    assert_eq!(page["runs"].as_array().unwrap().len(), 31);
    Ok(())
}

#[tokio::test]
async fn stalled_revision_post_leaves_other_agent_calls_and_writes_available() -> Result<()> {
    use tokio::time::{timeout, Duration};
    let (mut app, objects, root) = fixture().await;
    let worker = app
        .create_agent(
            "worker",
            Definition {
                instructions: "work".into(),
                ..Default::default()
            },
            &app.root,
            &app.root,
        )
        .await?;
    let neighbor = app
        .create_agent(
            "neighbor",
            Definition {
                instructions: "other".into(),
                ..Default::default()
            },
            &app.root,
            &app.root,
        )
        .await?;
    let token = login(&mut *app.db.lock().await, &neighbor, "other-run");
    let ready = Arc::new(tokio::sync::Notify::new());
    let resume = Arc::new(tokio::sync::Notify::new());
    let pause = (ready.clone(), resume.clone());
    let first = Arc::new(std::sync::atomic::AtomicBool::new(true));
    app.client = Client::new(
        tower::service_fn(move |req: Request<kube::client::Body>| {
            let (notice, release) = pause.clone();
            let k = objects.clone();
            let block = req.method() == "POST"
                && req.uri().path().ends_with("/agentrevisions")
                && first.swap(false, std::sync::atomic::Ordering::SeqCst);
            async move {
                if block {
                    notice.notify_one();
                    release.notified().await;
                }
                serve(k, req).await
            }
        }),
        "test-namespace",
    );
    let other = app.clone();
    let pending = tokio::spawn(async move {
        action(
            &other,
            &root,
            json!({"action":"invoke","target":worker.id(),"task":"slow"}),
        )
        .await
    });
    let limit = Duration::from_secs(3);
    timeout(limit, ready.notified()).await?;
    assert!(app.db.try_lock().is_ok());
    let out = timeout(limit, action(&app, &token, json!({"action":"get_self"}))).await??;
    assert_eq!(out["id"], neighbor.id());
    timeout(
        limit,
        app.submit(
            "other-work",
            AgentRunSpec::new(Invocation::named(neighbor.id(), "other".into())),
            &neighbor,
        ),
    )
    .await??;
    resume.notify_one();
    timeout(limit, pending).await???;
    Ok(())
}

#[tokio::test]
async fn scrapes_need_neither_kubernetes_nor_the_store_at_any_fleet_size() -> Result<()> {
    let (mut app, objects, _) = fixture().await;
    let calls = trace(&mut app, objects.clone());
    for count in [0, 2048] {
        populate(&app, &objects, count).await;
        let held = app.db.lock().await;
        let report = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            api::metrics(axum::extract::State(app.clone())),
        )
        .await?
        .unwrap();
        drop(held);
        assert!(!report.contains("other-2047"));
        assert!(!report.is_empty());
        assert_eq!(take(&calls), Vec::<String>::new());
    }
    Ok(())
}
