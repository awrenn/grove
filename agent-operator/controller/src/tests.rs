mod model;
use super::*;
use agent_operator::{
    lifecycle::{Event, Outcome, Phase},
    store::Policy,
};
use axum::{
    body::{to_bytes, Body},
    http::{Request, Response},
};
use kube::api::ListParams;
use serde_json::{json, Value};
use std::{collections::BTreeMap, convert::Infallible};
use uuid::Uuid;

// A separate Kubernetes API store. Exercise actual kube-client requests and status
// subresources without touching a cluster or launching a model.
type Objects = Arc<Mutex<BTreeMap<String, Value>>>;
pub(crate) async fn serve(
    k: Objects,
    req: Request<kube::client::Body>,
) -> Result<Response<Body>, Infallible> {
    let (parts, body) = req.into_parts();
    let url = parts
        .uri
        .path()
        .split("/test-namespace/")
        .last()
        .unwrap()
        .trim_end_matches("/status");
    let mut k = k.lock().await;
    let mut code = 200;
    let value = match parts.method.as_str() {
        "GET" if !url.contains('/') => {
            let params=axum::extract::Query::<BTreeMap<String,String>>::try_from_uri(&parts.uri).unwrap();
            let mut items:Vec<_>=k.iter().filter(|(key,_)|key.starts_with(&format!("{url}/")))
                .map(|(_,v)|v).filter(|v| match params.get("labelSelector").map(String::as_str) {
                    Some(LIVE_RUNS)=>v["metadata"]["labels"][ARCHIVED]!="true",
                    Some(HISTORY)=>v["metadata"]["labels"][ARCHIVED]=="true",
                    Some(selector) if selector.starts_with(RUN_REVISION)=>v["metadata"]["labels"][RUN_REVISION]==selector.split_once('=').unwrap().1,
                    _=>true,
                }).collect();
            let mut metadata=json!({});
            if let Some(limit)=params.get("limit"){
                let limit:usize=limit.parse().unwrap();
                let start=params.get("continue").map(|v|v.parse::<usize>().unwrap()).unwrap_or_default();
                if items.len()>start+limit {metadata["continue"]=json!((start+limit).to_string());}
                items=items.into_iter().skip(start).take(limit).collect();
            }
            json!({"apiVersion":"agents.grove/v1alpha1","kind":"List","metadata":metadata,"items":items})
        }
        "GET" => k.get(url).cloned().unwrap_or_else(||{
            code=404;
            json!({"kind":"Status","code":404,"reason":"NotFound","message":"missing","status":"Failure"})
        }),
        method => {
            let bytes=to_bytes(Body::new(body),1<<20).await.unwrap();
            let mut v:Value=serde_json::from_slice(&bytes).unwrap();
            match method {
                "POST" => {
                    let path=format!("{url}/{}",v["metadata"]["name"].as_str().unwrap());
                    if let std::collections::btree_map::Entry::Vacant(entry)=k.entry(path){
                        v["metadata"]["uid"]=json!(Uuid::new_v4().to_string());
                        if matches!(url,"agenttrusts"|"groveagentbackups"){v["metadata"]["resourceVersion"]=json!("1");}
                        entry.insert(v.clone());
                        v
                    } else {
                        code=409;
                        json!({"kind":"Status","code":409,"reason":"Conflict","message":"exists","status":"Failure"})
                    }
                }
                "PATCH" if v["metadata"]["resourceVersion"].is_string() &&
                    v["metadata"]["resourceVersion"]!=k[url]["metadata"]["resourceVersion"]=>{
                    code=409;
                    json!({"kind":"Status","code":409,"reason":"Conflict","message":"stale","status":"Failure"})
                }
                "PATCH"=>{
                    let obj=k.get_mut(url).unwrap();
                    if url.starts_with("cronjobs/"){
                        let query=axum::extract::Query::<BTreeMap<String,String>>::try_from_uri(&parts.uri).unwrap();
                        assert_eq!(query.get("force").map(String::as_str),Some("true"));
                        assert_eq!(v["metadata"]["resourceVersion"],obj["metadata"]["resourceVersion"]);
                        obj["spec"]=v["spec"].clone();
                    } else if url.starts_with("groveagentbackups/"){
                        assert_eq!(v["metadata"]["uid"],obj["metadata"]["uid"]);
                        assert_eq!(v["metadata"]["resourceVersion"],obj["metadata"]["resourceVersion"]);
                        for (k,x) in v["spec"].as_object().unwrap(){obj["spec"][k]=x.clone();}
                        obj["metadata"]["resourceVersion"]=json!(Uuid::new_v4().to_string());
                    } else if url=="configmaps/grove-account-revisions"{
                        obj["data"]=v["data"].clone();
                        obj["data"].as_object_mut().unwrap().retain(|_,v| !v.is_null());
                    } else if v.get("status").is_some(){obj["status"]=v["status"].clone();}
                    else if let Some(resources)=v["spec"].get("resources"){
                        assert_eq!(v["metadata"]["uid"],obj["metadata"]["uid"]);
                        assert_eq!(v["metadata"]["resourceVersion"],obj["metadata"]["resourceVersion"]);
                        obj["spec"]["resources"]=resources.clone();
                    }
                    else if let Some(retired)=v["spec"]["retired"].as_bool(){
                        assert_eq!(v["metadata"]["uid"],obj["metadata"]["uid"]);
                        obj["spec"]["retired"]=json!(retired);
                    }
                    else if let Some(annotations)=v["metadata"]["annotations"].as_object(){
                        assert_eq!(obj["metadata"]["uid"],v["metadata"]["uid"]);
                        if let Some(suspended) = v["spec"]["suspended"].as_bool() {
                            obj["spec"]["suspended"]=json!(suspended);
                        }
                        for (key,value) in annotations{
                            if value.is_null(){
                                obj["metadata"]["annotations"].as_object_mut().unwrap().remove(key);
                            } else {obj["metadata"]["annotations"][key]=value.clone();}
                        }
                    }
                    else {
                        if let Some(labels)=v["metadata"]["labels"].as_object(){
                            for (key,value) in labels{obj["metadata"]["labels"][key]=value.clone();}
                        }
                        obj["metadata"]["finalizers"]=v["metadata"]["finalizers"].clone();}
                    obj.clone()
                }
                "PUT"=>{if url.starts_with("agenttrusts/"){assert_eq!(v["metadata"]["resourceVersion"], k[url]["metadata"]["resourceVersion"]);v["metadata"]["resourceVersion"]=json!(Uuid::new_v4().to_string());}k.insert(url.into(),v.clone());v}
                "DELETE"=>{
                    assert_eq!(k[url]["metadata"]["uid"],v["preconditions"]["uid"]);
                    k.remove(url).unwrap()
                }
                _=>panic!("unexpected {method}")
            }
        }
    };
    Ok(Response::builder()
        .status(code)
        .body(Body::from(value.to_string()))
        .unwrap())
}
pub(crate) async fn fixture() -> (App, Objects, String) {
    let k = Objects::default();
    let m = k.clone();
    let client = Client::new(
        tower::service_fn(move |req| serve(m.clone(), req)),
        "test-namespace",
    );
    let mut root: Agent = serde_yaml::from_str(include_str!("../../deploy/shepherd.yaml")).unwrap();
    root.metadata.finalizers = Some(vec![FINAL.to_string()]);
    let uid = Uuid::new_v4().to_string();
    root.metadata.uid = Some(uid.clone());
    k.lock().await.insert("agents/shepherd".into(), json!(root));
    let mut db = db::open(":memory:", &uid).unwrap();
    let token = login(&mut db, &root, "root");
    let temp = Arc::new(tempfile::tempdir().unwrap());
    let mut directory =
        memory::SharedStore::directory(db.connection(), temp.path().join("dir.git"), &uid).unwrap();
    directory._temp = Some(temp);
    let app = App {
        backup_claim: None,
        reconcile_concurrency: 4,
        agent_lookup_timeout: 60.try_into().unwrap(),
        sts: None,
        leases: Default::default(),
        changes: tokio::sync::broadcast::channel(256).0,
        pairs: Default::default(),
        policy: Default::default(),
        inventory: Default::default(),
        events: events::attach(&mut db),
        directory,
        agents: Api::default_namespaced(client.clone()),
        runs: Api::default_namespaced(client.clone()),
        schedules: Api::default_namespaced(client.clone()),
        client,
        root: uid,
        db: Arc::new(database::Database::new(db)),
    };
    app.policy.seed(vec![], vec![]);
    app.inventory.created(&root);
    app.inventory
        .runs(kube::runtime::watcher::Event::Restarted(vec![]));
    app.inventory
        .schedules(kube::runtime::watcher::Event::Restarted(vec![]));
    (app, k, token)
}
pub(crate) fn login(db: &mut Store, a: &Agent, run: &str) -> String {
    let token = prepare(db, a, run);
    db.claim(run, true, true, |_| Ok(())).unwrap();
    token
}
pub(crate) fn prepare(db: &mut Store, a: &Agent, run: &str) -> String {
    let token = format!("op1.{}", hash(run));
    db.admit(
        run,
        Policy {
            agent: &a.id(),
            caps: &a.caps().unwrap(),
            suspended: false,
        },
        4,
    )
    .unwrap();
    db::bind(db, run, &a.fingerprint(), &token).unwrap();
    assert!(db::authenticate(db, &token, false).is_err());

    token
}
async fn action(app: &App, t: &str, body: Value) -> Result<Value> {
    api::dispatch(app, t, body).await
}
#[tokio::test]
async fn unversioned_session_rejects_an_isolation_change() {
    let (app, objects, token) = fixture().await;
    let request = json!({"action":"get_self"});
    action(&app, &token, request.clone()).await.unwrap();
    let mut objects = objects.lock().await;
    let spec = &mut objects.get_mut("agents/shepherd").unwrap()["spec"];
    spec["secure"] = json!(true);
    drop(objects);
    assert!(action(&app, &token, request).await.is_err());
}

#[tokio::test]
async fn dispatch_enforces_actor_and_revocation() {
    let (app, _, root) = fixture().await;
    let definition = json!({
        "instructions":"Research",
        "capabilities":["message.send","directory.publish"],
        "image":"registry.example/untrusted:latest"
    });
    let response = action(
        &app,
        &root,
        json!({"action":"create_agent","definition":definition,"documents":{"MEMORY.md":"seed"}}),
    )
    .await
    .unwrap();
    let target = response["agent"].as_str().unwrap();
    let child = app
        .agents
        .list(&ListParams::default())
        .await
        .unwrap()
        .items
        .into_iter()
        .find(|a| a.id() == target)
        .unwrap();
    assert_eq!(child.spec.secure, None);
    assert_eq!(child.spec.image, None);
    let token = login(&mut *app.db.lock().await, &child, "child");
    let adv = json!({"action":"directory_publish","body":"I research","agent":app.root});
    action(&app, &token, adv.clone()).await.unwrap();
    assert_eq!(
        action(&app, &root, json!({"action":"directory_list"}))
            .await
            .unwrap()["entries"][0]["id"],
        target
    );
    for denied in [
        json!({"action":"cancel_run","target":"root"}),
        json!({"action":"read_agent_memory","target":app.root}),
        json!({"action":"create_agent","definition":definition}),
        json!({"action":"directory_remove","target":target}),
    ] {
        assert!(action(&app, &token, denied).await.is_err());
    }
    assert!(action(
        &app,
        &root,
        json!({"action":"modify_agent","target":app.root,"suspended":true})
    )
    .await
    .is_err());
    action(
        &app,
        &root,
        json!({"action":"revoke","target":target,"capability":"directory.publish"}),
    )
    .await
    .unwrap();
    assert!(action(&app, &token, adv.clone()).await.is_err());
    action(
        &app,
        &root,
        json!({"action":"restore","target":target,"capability":"directory.publish"}),
    )
    .await
    .unwrap();
    action(&app, &token, adv).await.unwrap();
    let id=action(&app,&token,json!({"action":"send_message","source":app.root,"target":app.root,"body":"report","subject":"test"})).await.unwrap()["id"].clone();
    let pending = action(&app, &root, json!({"action":"list_unread"}))
        .await
        .unwrap();
    assert_eq!(pending["messages"][0]["source"], target);
    assert_eq!(pending["messages"][0]["id"], id);
    action(&app, &root, json!({"action":"cancel_run","target":"child"}))
        .await
        .unwrap();
    assert!(action(&app, &token, json!({"action":"list_unread"}))
        .await
        .is_err());
}
#[tokio::test]
async fn expired_session_and_hop_coalescing() {
    let (app, _, t) = fixture().await;
    assert!(action(&app, "op1.invalid", json!({"action":"get_self"}))
        .await
        .is_err());
    let child = app
        .create_agent(
            "monitor",
            Definition {
                instructions: "test".into(),
                ..Default::default()
            },
            &app.root,
            &app.root,
        )
        .await
        .unwrap();
    for _ in 0..2 {
        action(
            &app,
            &t,
            json!({"action":"send_message","target":child.id(),"subject":"hi","body":"x"}),
        )
        .await
        .unwrap();
    }
    let db = app.db.lock().await;
    let (high, hops) = db::pending(&db, &child.id(), 1000).unwrap().unwrap();
    assert_eq!((high, hops), (2, 3));
    db::notified(&db, &child.id(), high, 1000).unwrap();
    assert!(db::pending(&db, &child.id(), 1200).unwrap().is_none());
    db.connection()
        .execute("UPDATE runtime SET expires=0", [])
        .unwrap();
    assert!(db::authenticate(&db, &t, true).is_err());
}
#[tokio::test]
async fn tick_materializes_one_agent_and_run_and_transfers_ownership() {
    let (app, k, _) = fixture().await;
    let parent = app
        .create_agent(
            "parent",
            Definition {
                instructions: "plan".into(),
                ..Default::default()
            },
            &app.root,
            &app.root,
        )
        .await
        .unwrap();
    let schedule = AgentSchedule::new(
        "test",
        AgentScheduleSpec {
            owner: Some(parent.id()),
            creator: Some(parent.id()),
            invocation: Invocation {
                task_name: None,
                instructions: None,
                requirements: None,
                tools: Some(vec!["agents.get_self".into()]),
                agent_uid: None,
                inline: Some(Definition {
                    instructions: "test".into(),
                    ..Default::default()
                }),
                task: "run".into(),
            },
            cron: "* * * * *".into(),
            timezone: "America/Los_Angeles".into(),
            suspended: false,
        },
    );
    let mut schedule = app
        .schedules
        .create(&Default::default(), &schedule)
        .await
        .unwrap();
    schedule.metadata.finalizers = Some(vec![FINAL.into()]);
    let minute = 1_800_000_000;
    let agents = app.agents.list(&Default::default()).await.unwrap().items;
    for _ in 0..2 {
        app.schedule(&schedule, &agents, minute).await.unwrap();
    }
    let children = app.agents.list(&Default::default()).await.unwrap().items;
    assert_eq!(children.len(), 3);
    let runs = app.runs.list(&Default::default()).await.unwrap().items;
    assert_eq!(runs.len(), 1);
    assert_eq!(
        runs[0].spec.invocation.tools,
        schedule.spec.invocation.tools
    );
    let uid = runs[0].spec.invocation.agent_uid.clone().unwrap();
    let child = children.iter().find(|a| a.id() == uid).unwrap();
    assert_eq!(child.spec.owner, Some(parent.id()));
    k.lock().await.get_mut("agents/parent").unwrap()["metadata"]["deletionTimestamp"] =
        json!("2026-01-01T01:00:00Z");
    let deleted = app.agents.get("parent").await.unwrap();
    app.reconcile_agent(&deleted, &children, &[schedule], &runs)
        .await
        .unwrap();
    let updated = app.agents.get(&child.name_any()).await.unwrap();
    assert_eq!(updated.id(), uid);
    assert_eq!(updated.spec.owner, Some(app.root.clone()));
    assert_eq!(
        app.schedules.get("test").await.unwrap().spec.owner,
        Some(app.root.clone())
    );
}
#[tokio::test]
async fn retirement_drains_reparents_and_pauses_only_related_schedules() -> Result<()> {
    let (app, k, _) = fixture().await;
    let def = Definition {
        instructions: "test".into(),
        ..Default::default()
    };
    let mut parent = app
        .create_agent("parent", def.clone(), &app.root, &app.root)
        .await?;
    let child = app
        .create_agent("child", def.clone(), &parent.id(), &parent.id())
        .await?;
    let neighbor = app
        .create_agent("neighbor", def, &app.root, &app.root)
        .await?;
    let mut schedules = vec![];
    for (name, owner, target) in [
        ("owned", parent.id(), child.id()),
        ("targeted", neighbor.id(), parent.id()),
        ("other", neighbor.id(), neighbor.id()),
    ] {
        let s = AgentSchedule::new(
            name,
            AgentScheduleSpec {
                owner: Some(owner.clone()),
                creator: Some(owner),
                invocation: Invocation::named(target, "task".into()),
                cron: "* * * * *".into(),
                timezone: "UTC".into(),
                suspended: false,
            },
        );
        schedules.push(app.schedules.create(&Default::default(), &s).await?);
    }
    let family = app.agents.list(&Default::default()).await?.items;
    login(&mut *app.db.lock().await, &parent, "draining");
    parent.spec.retired = true;
    k.lock().await.insert("agents/parent".into(), json!(parent));
    app.reconcile_agent(&parent, &family, &schedules, &[])
        .await?;
    let st = app.agents.get("parent").await?.status.unwrap();
    assert_eq!(st.phase, "Retiring");
    assert_eq!(st.reason.as_deref(), Some("Draining"));
    assert!(st.retirement.is_none());
    assert_eq!(
        app.agents.get("child").await?.spec.owner,
        Some(app.root.clone())
    );
    assert_eq!(app.agents.get("neighbor").await?.spec, neighbor.spec);
    assert!(app.schedules.get("owned").await?.spec.suspended);
    assert!(app.schedules.get("targeted").await?.spec.suspended);
    assert!(!app.schedules.get("other").await?.spec.suspended);
    assert!(app
        .submit(
            "blocked",
            AgentRunSpec::new(Invocation::named(parent.id(), "run".into())),
            &parent
        )
        .await
        .is_err());
    assert!(!k.lock().await.contains_key("agentruns/blocked"));
    Ok(())
}

#[tokio::test]
async fn restart_after_handoff_never_relaunches() {
    let (app, _, _) = fixture().await;
    let run = app
        .create_run(
            "work",
            AgentRunSpec::new(Invocation::named(app.root.clone(), "hello".into())),
        )
        .await
        .unwrap();
    let a = app.agents.get(ROOT).await.unwrap();
    let uid = run.uid().unwrap();
    login(&mut *app.db.lock().await, &a, &uid);
    let mut workers = reconcile::Workers::new();
    app.run(&run, &[a], &mut workers, &[]).await.unwrap();
    assert_eq!(app.db.lock().await.phase(&uid).unwrap(), Phase::Running);
    assert!(workers.contains_key(&uid));
    for (_, worker) in workers {
        worker.abort();
    }
}
#[test]
fn sunday_local_time_and_invalid_grants() {
    let mut s = AgentScheduleSpec {
        owner: None,
        creator: None,
        invocation: Invocation::named("a".into(), "task".into()),
        cron: "30 7 * * 0".into(),
        timezone: "America/Los_Angeles".into(),
        suspended: false,
    };
    let at = chrono::DateTime::parse_from_rfc3339("2026-12-27T15:30:00Z")
        .unwrap()
        .timestamp();
    assert!(s.tick(at).unwrap());
    assert!(!s.tick(at + 60).unwrap());
    s.timezone = "invalid".into();
    assert!(s.tick(at).is_err());
    for c in ["delegate:0", "delegate:256", "unknown"] {
        assert!(Definition {
            instructions: "test".into(),
            capabilities: vec![c.into()],
            ..Default::default()
        }
        .caps(&[])
        .is_err());
    }
}

#[tokio::test]
async fn http_auth_and_pending_delivery() {
    use tower::ServiceExt;
    let (app, _, token) = fixture().await;
    let router = api::router(app.clone());
    for (credential, status) in [
        (None, 401),
        (Some("other"), 403),
        (Some(token.as_str()), 200),
    ] {
        let mut r = Request::post("/v1/call").header("content-type", "application/json");
        if let Some(t) = credential {
            r = r.header("authorization", format!("Bearer {t}"));
        }
        let res = router
            .clone()
            .oneshot(
                r.body(Body::from(r#"{"action":"get_self","agent":"forged"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), status);
        if status == 200 {
            let v: Value =
                serde_json::from_slice(&to_bytes(res.into_body(), 8192).await.unwrap()).unwrap();
            assert_eq!(v["id"], app.root);
        }
    }
    let mut target = app
        .create_agent(
            "idle",
            Definition {
                instructions: "task".into(),
                ..Default::default()
            },
            &app.root,
            &app.root,
        )
        .await
        .unwrap();
    target.spec.suspended = true;
    let body =
        json!({"action":"send_message","target":target.id(),"subject":"notice","body":"hello"});
    action(&app, &token, body.clone()).await.unwrap();
    action(&app, &token, body).await.unwrap();
    app.reconcile_agent(&target, &[], &[], &[]).await.unwrap();
    assert!(app
        .runs
        .list(&Default::default())
        .await
        .unwrap()
        .items
        .is_empty());
    target.spec.suspended = false;
    for _ in 0..2 {
        app.reconcile_agent(&target, &[], &[], &[]).await.unwrap();
    }
    let runs = app.runs.list(&Default::default()).await.unwrap().items;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].spec.wake, Some(2));
    assert_eq!(runs[0].spec.hops, Some(3));
}

#[tokio::test]
async fn invalid_delegation_inputs_do_not_create_agents_or_expose_values() {
    let (app, _, token) = fixture().await;
    for body in [
        json!({"action":"create_agent","definition":{"instructions":"helper","profiles":["private-value"]}}),
        json!({"action":"create_agent","definition":{"instructions":"helper"},"documents":{"../private-value.md":"private-value"}}),
        json!({"action":"spawn","task":"do work","tools":["private-value"],"definition":{"instructions":"helper"}}),
    ] {
        let error = action(&app, &token, body).await.unwrap_err();
        let reply = feedback::failure(error);
        assert_eq!(reply.status(), 422);
        let payload = to_bytes(reply.into_body(), 8192).await.unwrap();
        let value: Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(value["diagnostic"], "invalid_input");
        assert!(!value.to_string().contains("private-value"));
    }
    assert_eq!(
        app.agents
            .list(&Default::default())
            .await
            .unwrap()
            .items
            .len(),
        1
    );
}

#[tokio::test]
async fn delegation_grant_drift_and_breadth_are_checked() {
    let (app, k, t) = fixture().await;
    let mut first = None;
    let request = json!({"action":"spawn","definition":{"instructions":"helper","capabilities":["message.send"]},"task":"summarize"});
    for _ in 0..3 {
        let result = action(&app, &t, request.clone()).await.unwrap();
        first.get_or_insert(result);
    }
    let failure = action(&app, &t, request).await.unwrap_err();
    assert_eq!(feedback::failure(failure).status(), 429);
    let first = first.unwrap();
    let run = app
        .runs
        .list(&Default::default())
        .await
        .unwrap()
        .items
        .into_iter()
        .find(|r| r.uid().unwrap() == first["run"])
        .unwrap();
    let mut agents = app.agents.list(&Default::default()).await.unwrap().items;
    let target = agents
        .iter_mut()
        .find(|a| a.id() == first["agent"])
        .unwrap();
    target
        .spec
        .definition
        .capabilities
        .push("project.edit".into());
    let mut workers = reconcile::Workers::new();
    app.run(&run, &agents, &mut workers, &[]).await.unwrap();
    assert!(workers.is_empty());
    assert_eq!(
        k.lock().await[&format!("agentruns/{}", run.name_any())]["status"]["phase"],
        "Rejected"
    );
}

#[test]
fn schemas_match_checked_in_resources() {
    let stream = include_str!("../../deploy/crds.yaml");
    let generated = [
        crate::resources::agent_crd(),
        AgentProfile::crd(),
        AgentTrust::crd(),
        revision::crd(),
        AgentRun::crd(),
        AgentSchedule::crd(),
        GroveRoleBinding::crd(),
        GroveGroup::crd(),
        WakeDemand::crd(),
        crate::backup::GroveBackup::crd(),
        crate::backup::agent::GroveAgentBackup::crd(),
    ]
    .iter()
    .map(|c| format!("---\n{}", serde_yaml::to_string(c).unwrap()))
    .collect::<String>();
    assert_eq!(stream, generated);
}

#[tokio::test]
async fn directory_initializes_empty_reopens_and_detects_loss() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("directory.git");
    let db = db::open(":memory:", "root").unwrap();
    let c = db.connection();
    let id = Uuid::new_v4().to_string();
    let dir = memory::SharedStore::directory(c, path.clone(), "root").unwrap();
    assert!(dir.snapshot().unwrap().is_empty());
    dir.enqueue(&id, Some("existing"), None, &id, "run")
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(dir.get(&id).unwrap().as_deref(), Some("existing"));
    let original = hash("existing");
    dir.enqueue(&id, Some("updated"), Some(&original), &id, "run")
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    let restarted = memory::SharedStore::directory(c, path.clone(), "root").unwrap();
    assert_eq!(restarted.get(&id).unwrap().as_deref(), Some("updated"));
    let repo = git2::Repository::open_bare(&path).unwrap();
    let head = repo
        .find_reference("refs/heads/main")
        .unwrap()
        .peel_to_commit()
        .unwrap();
    let base = head.parent(0).unwrap();
    repo.reference("refs/heads/main", base.id(), true, "restore")
        .unwrap();
    assert_eq!(dir.get(&id).unwrap().as_deref(), Some("existing"));
    std::fs::rename(&path, tmp.path().join("saved")).unwrap();
    assert!(memory::SharedStore::directory(c, path.clone(), "root").is_err());
    assert!(!path.exists());
    std::fs::create_dir(&path).unwrap();
    assert!(memory::SharedStore::directory(c, path.clone(), "root").is_err());
    assert_eq!(path.read_dir().unwrap().count(), 0);
}

#[test]
fn directory_accepts_empty_mount_and_rejects_foreign_data() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("directory.git");
    let db = db::open(":memory:", "root").unwrap();
    std::fs::create_dir(&path).unwrap();
    let file = path.join("note");
    std::fs::write(&file, "keep").unwrap();
    assert!(memory::SharedStore::directory(db.connection(), path.clone(), "root").is_err());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "keep");
    std::fs::remove_file(file).unwrap();
    let store = memory::SharedStore::directory(db.connection(), path.clone(), "root").unwrap();
    assert!(store.snapshot().unwrap().is_empty());
    memory::SharedStore::directory(db.connection(), path, "root").unwrap();
}

#[tokio::test]
async fn shared_directory_revisions_are_scoped_and_paginated() {
    let (app, _, root) = fixture().await;
    let resp=action(&app,&root,json!({"action":"create_agent","definition":{"instructions":"publish","capabilities":["directory.publish"]}})).await.unwrap();
    let uid = resp["agent"].as_str().unwrap();
    let child = app
        .agents
        .list(&ListParams::default())
        .await
        .unwrap()
        .items
        .into_iter()
        .find(|a| a.id() == uid)
        .unwrap();
    let token = login(&mut *app.db.lock().await, &child, "publisher");
    let publish = |text: &str, rev: &str| json!({"action":"directory_publish","target":app.root,"body":text,"revision":rev});
    let first = action(&app, &token, publish("First", "")).await.unwrap();
    let read = action(&app, &root, json!({"action":"directory_read","target":uid}))
        .await
        .unwrap();
    assert_eq!(read["revision"], first["revision"]);
    assert_eq!(read["body"], "First");
    assert_eq!(
        action(&app, &root, json!({"action":"directory_read"}))
            .await
            .unwrap()["found"],
        false
    );
    assert!(action(&app, &token, json!({"action":"directory_history"}))
        .await
        .is_err());
    let updated = action(
        &app,
        &token,
        publish("Second", read["revision"].as_str().unwrap()),
    )
    .await
    .unwrap();
    let stale = action(
        &app,
        &token,
        publish("overwrite", read["revision"].as_str().unwrap()),
    )
    .await
    .unwrap();
    assert_eq!(stale["diagnostic"], "revision_conflict");
    assert_eq!(
        action(
            &app,
            &token,
            json!({"action":"directory_search","search":"SECOND"})
        )
        .await
        .unwrap()["entries"][0]["body"],
        "Second"
    );
    let remove = json!({"action":"directory_remove","target":uid,"revision":updated["revision"]});
    assert!(action(&app, &token, remove.clone()).await.is_err());
    action(&app, &root, remove).await.unwrap();
    assert!(!app
        .directory
        .snapshot()
        .unwrap()
        .contains_key(&format!("{uid}.md")));
    let page = action(&app, &root, json!({"action":"directory_history","limit":1}))
        .await
        .unwrap();
    assert_eq!(page["entries"][0]["action"], "remove");
    assert_eq!(page["entries"][0]["actor"], app.root);
    action(&app, &token, publish("Third", "")).await.unwrap();
    let earlier = action(
        &app,
        &root,
        json!({"action":"directory_history","before":page["next_before"]}),
    )
    .await
    .unwrap();
    assert_eq!(earlier["entries"][0]["body"], "Second");
    assert_eq!(earlier["entries"][1]["actor"], uid);
    assert_eq!(earlier["entries"][1]["body"], "First");
    assert!(earlier["next_before"].is_null());
}

async fn subscribe(app: &App, peer: &str, query: &str) -> Response<Body> {
    use tower::ServiceExt;
    let remote: std::net::SocketAddr = peer.parse().unwrap();
    events::router(app.events.clone())
        .oneshot(
            Request::builder()
                .uri(format!("/v1/events?{query}"))
                .extension(axum::extract::ConnectInfo(remote))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn observer_boundary_and_lag() {
    use futures_util::StreamExt;
    use tower::ServiceExt;
    let (app, _, _) = fixture().await;
    let query = "types=message.sent";
    let result = api::router(app.clone())
        .oneshot(
            Request::builder()
                .uri(format!("/v1/events?{query}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(result.status(), 404);
    assert_eq!(subscribe(&app, "10.0.0.5:1234", query).await.status(), 403);
    for bad in [
        "",
        "types=",
        "types=*",
        "types=message.sent,private",
        "types=run.started&extra=x",
        "types=run.started&types=message.sent",
    ] {
        assert_eq!(subscribe(&app, "127.0.0.1:1", bad).await.status(), 400);
    }
    let mut slow = subscribe(&app, "127.0.0.1:1", query)
        .await
        .into_body()
        .into_data_stream();
    for id in 1..=257 {
        app.events
            .send(agent_operator::events::Fact::Message {
                id,
                source: "a".into(),
                destination: "b".into(),
                sent_at: 0,
            })
            .unwrap();
    }
    assert!(slow.next().await.is_none());
    assert_eq!(app.events.receiver_count(), 0);
}

#[tokio::test]
async fn live_messages_are_filtered_committed_and_private() {
    use futures_util::StreamExt;
    let (app, _, root) = fixture().await;
    let response = subscribe(&app, "127.0.0.1:1", "types=message.sent,run.finished").await;
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    let mut stream = response.into_body().into_data_stream();
    let child = app
        .create_agent(
            "worker",
            Definition {
                instructions: "read".into(),
                capabilities: vec!["message.send".into()],
                ..Default::default()
            },
            &app.root,
            &app.root,
        )
        .await
        .unwrap();
    let token = login(&mut *app.db.lock().await, &child, "worker-run");
    let send = json!({"action":"send_message","target":child.id(),"subject":"secret-title","body":"secret-body"});
    let sent = action(&app, &root, send.clone()).await.unwrap();
    let reply = action(
        &app,
        &token,
        json!({"action":"reply","message":sent["id"],"body":"secret-answer"}),
    )
    .await
    .unwrap();
    {
        let mut db = app.db.lock().await;
        db.connection().execute_batch("CREATE TRIGGER reject BEFORE INSERT ON messages BEGIN SELECT RAISE(ABORT,'reject'); END;").unwrap();
        db.observe("worker-run", Event::ModelSucceeded).unwrap();
    }
    assert!(action(&app, &root, send).await.is_err());
    app.db
        .lock()
        .await
        .observe("worker-run", Event::Cleaned)
        .unwrap();
    for (id, source, destination) in [
        (sent["id"].clone(), app.root.clone(), child.id()),
        (reply["id"].clone(), child.id(), app.root.clone()),
    ] {
        let frame = stream.next().await.unwrap().unwrap();
        let text = std::str::from_utf8(&frame).unwrap();
        assert!(text.starts_with("event: message.sent\n"));
        let data: Value =
            serde_json::from_str(text.lines().nth(1).unwrap().strip_prefix("data: ").unwrap())
                .unwrap();
        assert!(data["sentAt"].is_i64());
        assert_eq!(
            data,
            json!({"id":id,"source":source,"destination":destination,"sentAt":data["sentAt"]})
        );
    }
    let frame = stream.next().await.unwrap().unwrap();
    assert!(frame.starts_with(b"event: run.finished\n"));
    let count: i64 = app
        .db
        .lock()
        .await
        .connection()
        .query_row("SELECT count(*) FROM receipts", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn loopback_stream_starts_at_tail_and_emits_phase_changes_once() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (app, _, _) = fixture().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = events::router(app.events.clone())
        .into_make_service_with_connect_info::<std::net::SocketAddr>();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    tokio::time::timeout(std::time::Duration::from_secs(3),async {
        let mut stream=tokio::net::TcpStream::connect(addr).await.unwrap();
        stream.write_all(b"GET /v1/events?types=agent.spawned,run.started,run.finished HTTP/1.1\r\nHost: localhost\r\n\r\n").await.unwrap();
        let mut data=Vec::new();
        while !data.ends_with(b"\r\n\r\n"){data.push(stream.read_u8().await.unwrap());}
        assert!(data.starts_with(b"HTTP/1.1 200"));
        let child=app.create_agent("worker",Definition{instructions:"task".into(),..Default::default()},&app.root,&app.root).await.unwrap();
        {
            let mut db=app.db.lock().await;
            login(&mut db,&child,"worker-run");
            db.claim("worker-run",true,true,|_|Ok(())).unwrap();
            db.observe("worker-run",Event::ModelSucceeded).unwrap();
            db.observe("worker-run",Event::Cleaned).unwrap();
        }
        let mut payload=String::new();
        while !payload.contains("event: run.finished\n"){
            let mut buf=[0u8;1024];
            let n=stream.read(&mut buf).await.unwrap();
            assert!(n>0);
            payload.push_str(std::str::from_utf8(&buf[..n]).unwrap());
        }
        let names:Vec<_>=payload.lines().filter_map(|s|s.strip_prefix("event: ")).collect();
        assert_eq!(names,["agent.spawned","run.started","run.finished"]);
        assert!(payload.contains(&child.id()));
    }).await.unwrap();
    server.abort();
}

#[tokio::test]
async fn runtime_policy_reconciles_one_resident_and_respects_job_ownership() -> Result<()> {
    let (app, _, _) = fixture().await;
    let mut a = app
        .create_agent(
            "test",
            Definition {
                instructions: "Handle messages".into(),
                ..Default::default()
            },
            &app.root,
            &app.root,
        )
        .await?;
    assert!(!a.persistent());
    app.reconcile_agent(&a, &[], &[], &[]).await?;
    assert!(app.runs.list(&Default::default()).await?.items.is_empty());
    a.spec.runtime = Some(RuntimePolicy {
        mode: Mode::Persistent,
        ..Default::default()
    });
    for _ in 0..2 {
        app.reconcile_agent(&a, &[], &[], &[]).await?;
    }
    let mut runs = app.runs.list(&Default::default()).await?.items;
    assert_eq!(runs.len(), 1);
    assert!(runs[0].spec.persistent);
    assert_eq!(runs[0].spec.wake, None);
    app.db
        .lock()
        .await
        .human_send("human:alice", &a.id(), "hello")?;
    app.reconcile_agent(&a, &[], &[], &runs).await?;
    assert_eq!(app.runs.list(&Default::default()).await?.items.len(), 1);
    runs[0].status = Some(Status {
        phase: "Failed".into(),
        ..Default::default()
    });
    a.spec.suspended = true;
    app.reconcile_agent(&a, &[], &[], &runs).await?;
    a.spec.suspended = false;
    let mut job = runs[0].clone();
    job.spec.persistent = false;
    job.spec.schedule_uid = Some("schedule".into());
    job.status = None;
    runs.push(job);
    app.reconcile_agent(&a, &[], &[], &runs).await?;
    assert_eq!(app.runs.list(&Default::default()).await?.items.len(), 1);
    runs.pop();
    let mut old = runs.pop().unwrap();
    old.metadata.finalizers = Some(vec![FINAL.into()]);
    old.metadata.resource_version = Some("2".into());
    app.runs
        .replace(&old.name_any(), &Default::default(), &old)
        .await?;
    let mut workers = Default::default();
    // A stale run patch fails after the generation write. A relist must
    // still see the finalizer and retry without consuming another generation.
    let mut stale = old.clone();
    stale.metadata.resource_version = Some("1".into());
    assert!(app
        .run(&stale, std::slice::from_ref(&a), &mut workers, &[])
        .await
        .is_err());
    let pending = app
        .runs
        .list(&ListParams::default().labels(LIVE_RUNS))
        .await?
        .items;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].finalizers(), &[FINAL.to_string()]);
    let refreshed = app.agents.get(&a.name_any()).await?;
    assert_eq!(refreshed.status.unwrap().resident_generation, Some(1));
    for _ in 0..2 {
        app.run(&old, std::slice::from_ref(&a), &mut workers, &[])
            .await?;
    }
    assert!(app
        .runs
        .list(&ListParams::default().labels(LIVE_RUNS))
        .await?
        .items
        .is_empty());
    assert_eq!(
        app.runs
            .list(&ListParams::default().labels(HISTORY))
            .await?
            .items
            .len(),
        1
    );
    assert!(app
        .submit(&old.name_any(), old.spec.clone(), &a)
        .await
        .is_err());
    a.status = app.agents.get(&a.name_any()).await?.status;
    assert_eq!(a.status.as_ref().unwrap().resident_generation, Some(1));
    app.reconcile_agent(&a, &[], &[], &runs).await?;
    assert_eq!(app.runs.list(&Default::default()).await?.items.len(), 2);
    a.spec.runtime = Some(RuntimePolicy::default());
    app.reconcile_agent(&a, &[], &[], &runs).await?;
    let all = app.runs.list(&Default::default()).await?.items;
    assert_eq!(all.iter().filter(|r| r.spec.wake.is_some()).count(), 1);
    Ok(())
}

#[tokio::test]
async fn scheduled_job_preempts_startup_and_drains_only_its_own_resident() -> Result<()> {
    let (app, _, _) = fixture().await;
    let mut a = app
        .create_agent(
            "available",
            Definition {
                instructions: "handle mail".into(),
                ..Default::default()
            },
            &app.root,
            &app.root,
        )
        .await?;
    a.spec.runtime = Some(RuntimePolicy {
        mode: Mode::Persistent,
        ..Default::default()
    });
    app.reconcile_agent(&a, &[], &[], &[]).await?;
    let run = app
        .runs
        .list(&Default::default())
        .await?
        .items
        .pop()
        .unwrap();
    let uid = run.uid().unwrap();
    let mut job = AgentRunSpec::new(Invocation::named(a.id(), "daily".into()));
    job.schedule_uid = Some("schedule".into());
    let job = app.create_run("scheduled", job).await?;
    let mut workers = reconcile::Workers::new();
    let agents = std::slice::from_ref(&a);
    app.run(&run, agents, &mut workers, std::slice::from_ref(&job))
        .await?;
    assert!(workers.is_empty());
    assert_eq!(
        app.runs.get(&run.name_any()).await?.status.unwrap().phase,
        "Rejected"
    );

    // Another run already has an admitted, active turn. It can only yield after draining.
    let running = app.create_run("active", run.spec).await?;
    let active = running.uid().unwrap();
    assert_ne!(uid, active);
    login(&mut *app.db.lock().await, &a, &active);
    workers.insert(active.clone(), tokio::spawn(std::future::pending()));
    let mut unrelated = job.clone();
    unrelated.spec.invocation.agent_uid = Some(app.root.clone());
    app.run(&running, agents, &mut workers, &[unrelated])
        .await?;
    app.run(&running, agents, &mut workers, std::slice::from_ref(&job))
        .await?;

    app.run(&job, agents, &mut workers, &[]).await?;
    assert!(app.db.lock().await.phase(&job.uid().unwrap()).is_err());
    assert_eq!(app.db.lock().await.phase(&active)?, Phase::Running);
    workers[&active].abort();
    Ok(())
}

#[tokio::test]
async fn early_sandbox_pin_survives_restart_and_only_binds_its_own_process() -> Result<()> {
    let (app, _, _) = fixture().await;
    let agent = app.agents.get(ROOT).await?;
    let r = app
        .create_run(
            "parallel",
            AgentRunSpec::new(Invocation::named(agent.id(), "test".into())),
        )
        .await?;
    let run = r.uid().unwrap();
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path();
    let path = dir.join("state.db");
    let owner = Uuid::new_v4().to_string();
    let process = Uuid::new_v4().to_string();

    {
        let mut db = db::open(&path, &agent.id())?;
        login(&mut db, &agent, &run);
        db.connection().execute(
            "INSERT INTO workloads(run,sandbox) VALUES(?,?)",
            rusqlite::params![run, owner],
        )?;
    }
    let mut db = db::open(&path, &agent.id())?;
    let mut row = json!({"labels":{("runtime.grove/run"):run,("agents.grove/agent"):agent.id()},
        "id":Uuid::new_v4().to_string(),"main_process_instance_id":process,"phase":"Ready"});
    runtime::observe_row(&mut db, &r, &agent, &row, false)?;
    assert!(runtime::unknown(&db, &run)?);
    row["id"] = json!(owner);
    runtime::observe_row(&mut db, &r, &agent, &row, false)?;
    assert!(!runtime::unknown(&db, &run)?);
    let recorded: String =
        db.connection()
            .query_row("SELECT process FROM workloads WHERE run=?", [&run], |r| {
                r.get(0)
            })?;
    assert_eq!(recorded, process);
    Ok(())
}

#[tokio::test]
async fn stopped_sandbox_with_retained_process_releases_the_agent() -> Result<()> {
    let (app, _, _) = fixture().await;
    let a = app.agents.get(ROOT).await?;
    for persistent in [true, false] {
        let mut spec = AgentRunSpec::new(Invocation::named(a.id(), "test".into()));
        spec.persistent = persistent;
        let r = app.create_run(&Uuid::new_v4().to_string(), spec).await?;
        let run = r.uid().unwrap();
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();

        let path = dir.join("state.db");
        let process = Uuid::new_v4().to_string();
        let mut row = json!({
            "labels":{("runtime.grove/run"):run,("agents.grove/agent"):a.id()},
            "id":Uuid::new_v4().to_string(),"main_process_instance_id":process,"phase":"Ready"
        });
        {
            let mut db = db::open(&path, &a.id())?;
            login(&mut db, &a, &run);
            db.connection()
                .execute("INSERT INTO workloads(run) VALUES(?)", [&run])?;
            runtime::observe_row(&mut db, &r, &a, &row, false)?;
        }
        let mut db = db::open(&path, &a.id())?;
        row["phase"] = json!("Stopped");
        row["main_process_instance_id"] = json!(Uuid::new_v4().to_string());
        runtime::observe_row(&mut db, &r, &a, &row, false)?;
        assert_eq!(db.phase(&run)?, Phase::Running);
        row["main_process_instance_id"] = json!(process);
        runtime::observe_row(&mut db, &r, &a, &row, false)?;
        assert_eq!(db.phase(&run)?, Phase::Cleaning(Outcome::Failed));
        db.observe(&run, Event::Cleaned)?;
        assert!(!db::busy(&db, &a.id())?);
    }
    Ok(())
}

#[tokio::test]
async fn detached_workload_reopens_and_requires_matching_exit() -> Result<()> {
    let (app, _, _) = fixture().await;
    let a = app.agents.get(ROOT).await?;
    let agent = a.id();
    for (code, valid, outcome) in [
        (0, true, Outcome::Succeeded),
        (1, true, Outcome::Failed),
        (0, false, Outcome::Succeeded),
    ] {
        let r = app
            .create_run(
                &Uuid::new_v4().to_string(),
                AgentRunSpec::new(Invocation::named(agent.clone(), "test".into())),
            )
            .await?;
        let run = r.uid().unwrap();
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let path = dir.join("state.db");

        let row = json!({"labels":{("runtime.grove/run"):run,("agents.grove/agent"):agent},"id":Uuid::new_v4().to_string(),"main_process_instance_id":Uuid::new_v4().to_string(),"phase":"Ready"});
        {
            let mut db = db::open(&path, &agent)?;
            prepare(&mut db, &a, &run);
            db.connection()
                .execute("INSERT INTO workloads(run) VALUES(?)", [&run])?;
        }
        let mut db = db::open(&path, &agent)?;
        let result = json!({"answer":"done","agent":agent,"run":if valid{&run}else{"foreign"}});
        let token = format!("rt1.{}", "a".repeat(64));
        db.connection().execute(
            "INSERT INTO runtime_sessions(run,digest,launch) VALUES(?,?,?)",
            rusqlite::params![
                run,
                resources::hash(&token),
                runtime::launch_data(&a, &r, None, &Default::default()).to_string()
            ],
        )?;
        db.connection().execute(
            "INSERT INTO bootstrap VALUES(?,'current',unixepoch()+300,NULL)",
            [&run],
        )?;
        runtime::bootstrap::bind(
            &db,
            &run,
            "current",
            row["id"].as_str().unwrap(),
            row["main_process_instance_id"].as_str().unwrap(),
            "pod",
        )?;
        let mut v = artifacts::session(&db, &token, &json!({"op":"launch","run":run}))?;
        v["op"] = json!("result");
        v["calls"] = json!([{"tool":"forged"}]);
        v["run"] = result["run"].clone();
        assert_eq!(artifacts::session(&db, &token, &v).is_ok(), valid);
        if valid {
            let stored: String = db.connection().query_row(
                "SELECT receipt FROM runtime WHERE run=?",
                [&run],
                |r| r.get(0),
            )?;
            assert!(serde_json::from_str::<serde_json::Value>(&stored)?
                .get("calls")
                .is_none());
        }
        runtime::observe_row(&mut db, &r, &a, &row, false)?;
        assert_eq!(db.phase(&run)?, Phase::Running);
        let mut exit = row.clone();
        exit["phase"] = json!("Completed");
        exit["exit_code"] = json!(code);
        exit["main_process_instance_id"] = json!(Uuid::new_v4().to_string());
        runtime::observe_row(&mut db, &r, &a, &exit, false)?;
        assert!(runtime::unknown(&db, &run)?);
        assert_eq!(db.phase(&run)?, Phase::Running);
        exit["main_process_instance_id"] = row["main_process_instance_id"].clone();
        runtime::observe_row(&mut db, &r, &a, &exit, false)?;
        assert_eq!(db.phase(&run)?, Phase::Cleaning(outcome));
        assert_eq!(
            db.connection().query_row(
                "SELECT receipt IS NOT NULL FROM runtime WHERE run=?",
                [&run],
                |r| r.get::<_, bool>(0)
            )?,
            valid
        );
    }
    Ok(())
}

#[tokio::test]
async fn persistent_delivery_recovers_and_drains_once() -> Result<()> {
    let (app, _, _) = fixture().await;
    let a = app.agents.get(ROOT).await?;
    let agent = a.id();
    let run = Uuid::new_v4().to_string();
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path();
    let path = dir.join("state.db");

    let instance = Some(agent_operator::status::Instance {
        sandbox: 1,
        process: 2,
    });
    {
        let mut db = db::open(&path, &agent)?;
        login(&mut db, &a, &run);
        db.human_send("human:test", &agent, "hello")?;
        assert!(artifacts::inbox(&db, &agent, &run, instance, false)?);
    }
    let db = db::open(&path, &agent)?;
    let (id, message): (String, i64) =
        db.connection()
            .query_row("SELECT id,message FROM deliveries", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
    let token = format!("rt1.{}", "c".repeat(64));
    let sandbox = Uuid::from_u128(1).to_string();
    let process = Uuid::from_u128(2).to_string();
    db.connection().execute(
        "INSERT INTO workloads(run,sandbox,process) VALUES(?,?,?)",
        rusqlite::params![run, sandbox, process],
    )?;
    db.connection().execute(
        "INSERT INTO runtime_sessions(run,digest,launch,claimed) VALUES(?,?,?,1)",
        rusqlite::params![
            run,
            resources::hash(&token),
            json!({"agent":agent,"run":run,"persistent":true}).to_string()
        ],
    )?;
    let mut v = json!({"agent":agent,"run":run,"process":process,"sandbox":sandbox});
    v["op"] = json!("events");
    assert_eq!(artifacts::session(&db, &token, &v)?["id"], id);
    v["op"] = json!("claim");
    v["id"] = json!(id);
    let mut item = artifacts::session(&db, &token, &v)?;
    assert_eq!(item["body"], "hello");
    assert_eq!(item["message"], message);
    drop(db);
    let db = db::open(&path, &agent)?;
    assert!(artifacts::session(&db, &token, &v).is_err());
    item["op"] = json!("accept");
    assert_eq!(item["conversation"], format!("main:{message}"));
    artifacts::session(&db, &token, &item)?;
    artifacts::session(&db, &token, &item)?;
    assert!(artifacts::inbox(&db, &agent, &run, instance, true)?);
    assert_eq!(
        db.connection()
            .query_row("SELECT count(*) FROM receipts", [], |r| r
                .get::<_, usize>(0))?,
        1
    );
    item["op"] = json!("result");
    item["success"] = json!(true);
    let mut other = item.clone();
    other["process"] = json!(Uuid::new_v4().to_string());
    assert!(artifacts::session(&db, &token, &other).is_err());
    assert!(artifacts::inbox(&db, &agent, &run, instance, true)?);
    assert!(!artifacts::inbox(&db, &agent, &run, None, true)?);
    assert_eq!(
        db.connection()
            .query_row("SELECT phase FROM deliveries", [], |r| r
                .get::<_, String>(0))?,
        "unknown"
    );
    artifacts::session(&db, &token, &item)?;
    assert!(!artifacts::inbox(&db, &agent, &run, instance, true)?);

    assert_eq!(
        db.connection()
            .query_row("SELECT phase FROM deliveries", [], |r| r
                .get::<_, String>(0))?,
        "succeeded"
    );
    assert!(!artifacts::inbox(&db, &agent, &run, instance, false)?);
    Ok(())
}
#[tokio::test]
async fn first_tick_admits_wakes_and_residents_without_an_inventory_delay() -> Result<()> {
    for persistent in [false, true] {
        let (app, objects, _) = fixture().await;
        let agent = app
            .create_agent(
                "recipient",
                Definition {
                    instructions: "Handle messages".into(),
                    ..Default::default()
                },
                &app.root,
                &app.root,
            )
            .await?;
        if persistent {
            objects.lock().await.get_mut("agents/recipient").unwrap()["spec"]["runtime"] =
                json!({"mode":"Persistent"});
        }
        let message = app
            .db
            .lock()
            .await
            .human_send("human:test", &agent.id(), "hello")?;
        let inventory = watch::Inventory::default();
        inventory.agents(kube::runtime::watcher::Event::Restarted(
            app.agents.list(&Default::default()).await?.items,
        ));
        inventory.runs(kube::runtime::watcher::Event::Restarted(vec![]));
        let mut controller = watch::Controller::default();
        controller.step(&app, &inventory).await;
        let mut workers = controller.workers;
        // The fixture has no gateway. Verify dispatch without executing a workload.
        assert_eq!(workers.len(), 1);
        let (uid, worker) = workers.drain().next().unwrap();
        worker.abort();
        let runs = app.runs.list(&Default::default()).await?.items;
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].uid().unwrap(), uid);
        assert_eq!(runs[0].spec.persistent, persistent);
        assert_eq!(runs[0].spec.wake, (!persistent).then_some(message));
        assert_eq!(app.db.lock().await.phase(&uid)?, Phase::Provisioning);
        app.reconcile_agent(&agent, &[], &[], &runs).await?;
        assert_eq!(app.runs.list(&Default::default()).await?.items.len(), 1);
    }
    Ok(())
}

#[tokio::test]
async fn secure_request_without_a_class_rejects_before_provisioning() -> Result<()> {
    let (app, _, _) = fixture().await;
    let mut child = app
        .create_agent(
            "secure",
            Definition {
                instructions: "Test".into(),
                ..Default::default()
            },
            &app.root,
            &app.root,
        )
        .await?;
    child.spec.secure = Some(true);
    let run = app
        .create_run(
            "secure",
            AgentRunSpec::new(Invocation::named(child.id(), "hello".into())),
        )
        .await?;
    let mut workers = reconcile::Workers::new();
    app.run(&run, &[child], &mut workers, &[]).await?;
    assert!(workers.is_empty());
    assert_eq!(
        app.runs.get("secure").await?.status.unwrap().phase,
        "Rejected"
    );
    assert!(app.db.lock().await.phase(&run.uid().unwrap()).is_err());
    Ok(())
}

#[tokio::test]
async fn run_arriving_before_agent_watch_keeps_its_binding() -> Result<()> {
    for inline in [false, true] {
        let (app, _, _) = fixture().await;
        let invocation = if inline {
            Invocation {
                task_name: None,
                instructions: None,
                requirements: None,
                tools: Some(vec!["agents.get_self".into()]),
                agent_uid: None,
                inline: Some(Definition {
                    instructions: "Handle messages".into(),
                    ..Default::default()
                }),
                task: "hello".into(),
            }
        } else {
            let child = app
                .create_agent(
                    "early-child",
                    Definition {
                        instructions: "Handle messages".into(),
                        ..Default::default()
                    },
                    &app.root,
                    &app.root,
                )
                .await?;
            Invocation::named(child.id(), "hello".into())
        };
        let run = app
            .create_run("early", AgentRunSpec::new(invocation))
            .await?;
        let uid = run.uid().unwrap();
        let mut workers = reconcile::Workers::new();
        // Keep the gateway out of this admission test.
        workers.insert(uid.clone(), tokio::spawn(std::future::pending()));
        // Neither the agent nor the run's first status update has arrived yet.
        for _ in 0..2 {
            app.run(&run, &[], &mut workers, &[]).await?;
            assert_eq!(app.db.lock().await.phase(&uid)?, Phase::Provisioning);
        }
        workers.remove(&uid).unwrap().abort();
        if inline {
            let selected: String = app.db.lock().await.connection().query_row(
                "SELECT tools FROM run_tools WHERE run=?",
                [&uid],
                |r| r.get(0),
            )?;
            assert_eq!(selected, r#"["agents.get_self"]"#);
        }
        assert_eq!(app.agents.list(&Default::default()).await?.items.len(), 2);
    }
    Ok(())
}

#[tokio::test]
async fn self_schedule_is_bound_to_the_authenticated_agent() -> Result<()> {
    let (app, _, root) = fixture().await;
    let mut tokens = vec![];
    for name in ["first", "second"] {
        let a = app
            .create_agent(
                name,
                Definition {
                    profiles: vec!["test-clock".into()],
                    instructions: "project".into(),
                    ..Default::default()
                },
                &app.root,
                &app.root,
            )
            .await?;
        tokens.push((a.id(), login(&mut *app.db.lock().await, &a, name)));
    }
    let (uid, token) = &tokens[0];
    let permissions = action(&app, token, json!({"action":"permissions"})).await?;
    let actions = permissions["actions"].as_array().unwrap();
    for allowed in [
        "schedule_self",
        "list_schedules",
        "modify_schedule",
        "delete_schedule",
    ] {
        assert!(actions.contains(&json!(allowed)));
    }
    for denied in [
        "schedule",
        "create_agent",
        "spawn",
        "invoke",
        "modify_agent",
    ] {
        assert!(!actions.contains(&json!(denied)));
    }
    let request = json!({"action":"schedule_self","tools":["project.status"],"task":"check project","cron":"* * * * *","timezone":"America/Los_Angeles"});
    assert!(action(&app, &root, request.clone()).await.is_err());
    for (key, value) in [
        ("target", json!(tokens[1].0)),
        ("definition", json!({"instructions":"child"})),
        ("tools", json!(["project.*"])),
        ("timezone", json!("Invalid")),
        ("cron", json!("bad")),
        ("task", json!(" ")),
    ] {
        let mut bad = request.clone();
        bad[key] = value;
        assert!(action(&app, token, bad).await.is_err());
    }
    for op in ["schedule", "spawn", "invoke", "create_agent"] {
        let mut bad = request.clone();
        bad["action"] = json!(op);
        bad["definition"] = json!({"instructions":"child"});
        assert!(action(&app, token, bad).await.is_err());
    }
    assert!(app
        .schedules
        .list(&Default::default())
        .await?
        .items
        .is_empty());
    let created = action(&app, token, request.clone()).await?;
    assert_eq!(created["agent"], *uid);
    let sid = &created["schedule"];
    let foreign = action(&app, &tokens[1].1, request).await?;
    let list = json!({"action":"list_schedules"});
    let items = action(&app, token, list.clone()).await?;
    assert_eq!(items["schedules"].as_array().unwrap().len(), 1);
    assert_eq!(items["schedules"][0]["id"], *sid);
    for op in ["modify_schedule", "delete_schedule"] {
        assert!(action(
            &app,
            token,
            json!({"action":op,"target":foreign["schedule"],"task":"other"})
        )
        .await
        .is_err());
    }
    let find = || async {
        app.schedules
            .list(&Default::default())
            .await
            .unwrap()
            .items
            .into_iter()
            .find(|s| json!(s.uid()) == *sid)
            .unwrap()
    };
    let mut agents = app.agents.list(&Default::default()).await?.items;
    let minute = 1_800_000_000;
    action(
        &app,
        token,
        json!({"action":"modify_schedule","target":sid,"suspended":true,"task":"updated"}),
    )
    .await?;
    let schedule = find().await;
    assert!(schedule.spec.is_self_schedule(uid));
    assert_eq!(
        schedule.spec.invocation.tools,
        Some(vec!["project.status".into()])
    );
    app.schedule(&schedule, &agents, minute).await?;
    assert!(app.runs.list(&Default::default()).await?.items.is_empty());
    action(
        &app,
        token,
        json!({"action":"modify_schedule","target":sid,"suspended":false}),
    )
    .await?;
    for _ in 0..2 {
        app.schedule(&find().await, &agents, minute).await?;
    }
    let runs = app.runs.list(&Default::default()).await?.items;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].spec.invocation.agent_uid.as_ref(), Some(uid));
    assert_eq!(runs[0].spec.invocation.task, "updated");
    assert_eq!(
        runs[0].spec.invocation.tools,
        Some(vec!["project.status".into()])
    );
    assert_eq!(json!(runs[0].spec.schedule_uid), *sid);
    agents
        .iter_mut()
        .find(|a| a.id() == *uid)
        .unwrap()
        .spec
        .revoked
        .push("agents.scheduleSelf".into());
    app.schedule(&find().await, &agents, minute + 60).await?;
    assert_eq!(find().await.status.unwrap().phase, "Suspended");
    assert_eq!(app.runs.list(&Default::default()).await?.items.len(), 1);
    action(
        &app,
        token,
        json!({"action":"delete_schedule","target":sid}),
    )
    .await?;
    assert_eq!(action(&app, token, list).await?["schedules"], json!([]));
    assert_eq!(
        app.schedules.list(&Default::default()).await?.items.len(),
        1
    );
    Ok(())
}

#[tokio::test]
async fn pin_feedback_requires_a_grant_and_allows_correction() -> Result<()> {
    use tower::ServiceExt;
    let (app, _, token) = fixture().await;
    let router = api::router(app.clone());
    let post = |credential: &str, key: &str, bitmap: &str| {
        let request = Request::post("/v1/call")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {credential}"))
            .body(Body::from(
                json!({"action":"pin_doodle","key":key,"bitmap":bitmap}).to_string(),
            ))
            .unwrap();
        let service = router.clone();
        async move {
            let response = service.oneshot(request).await.unwrap();
            (
                response.status().as_u16(),
                to_bytes(response.into_body(), 8192).await.unwrap(),
            )
        }
    };
    let (status, body) = post("other", "test", "rr/r").await;
    assert_eq!(status, 403);
    assert!(body.is_empty());
    let selection = |tools: &str| {
        let db = app.db.try_lock().unwrap();
        db.connection()
            .execute(
                "INSERT OR REPLACE INTO run_tools(run,tools) VALUES('root',?)",
                [tools],
            )
            .unwrap();
    };
    selection("[]");
    let (status, body) = post(&token, "test", "rr/r").await;
    assert_eq!(status, 403);
    assert!(body.is_empty());
    selection(r#"["agents.pin_doodle"]"#);
    for (key, art, code, hint) in [
        ("Bad Key", "r", "invalid_input", "hyphens"),
        ("test", "rr/r", "invalid_bitmap", "Row 2 has 1"),
        ("test", "r/private", "invalid_bitmap", "row 2, column 3"),
        ("test", "........", "invalid_bitmap", "at least one pixel"),
        ("test", "rrrrrrrrrrrrr", "invalid_bitmap", "12 pixels"),
        ("test", "r/r/r/r/r/r/r/r/r/r/r", "invalid_bitmap", "10 rows"),
        ("test", "", "invalid_input", "No drawing"),
    ] {
        let (status, body) = post(&token, key, art).await;
        assert_eq!(status, 422);
        let error: Value = serde_json::from_slice(&body)?;
        assert_eq!(error["diagnostic"], code);
        let message = error["message"].as_str().unwrap();
        assert!(message.contains(hint), "{message}");
        assert!(!message.contains("private"));
    }
    let (status, body) = post(&token, "test", "rr/r.").await;
    assert_eq!(status, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&body)?,
        json!({"doodles":{"test":"rr/r."}})
    );
    assert_eq!(post(&token, "test", "r/rr").await.0, 422);
    assert_eq!(
        app.agents.get("shepherd").await?.annotations()["doodles.agents.grove/test"],
        "rr/r."
    );
    Ok(())
}

#[tokio::test]
async fn doodles_are_bounded_and_self_scoped() -> Result<()> {
    let (app, _, token) = fixture().await;
    let pin = |key: &str, bitmap: &str| json!({"action":"pin_doodle","key":key,"bitmap":bitmap});
    for input in [
        pin("agents.grove/appearance", "r"),
        pin("a", "r/gg"),
        pin("a", "............"),
        pin("a", "\u{001b}"),
        pin("a", "rrrrrrrrrrrrr"),
        pin("a", "r/r/r/r/r/r/r/r/r/r/r"),
        json!({"action":"pin_doodle","key":"a","bitmap":"r","target":"other"}),
    ] {
        assert!(action(&app, &token, input).await.is_err());
    }
    for key in ["a", "b", "c"] {
        action(&app, &token, pin(key, "r./.g")).await?;
    }
    assert!(action(&app, &token, pin("d", "b")).await.is_err());
    action(&app, &token, pin("a", "p")).await?;
    action(&app, &token, pin("b", "")).await?;
    let me = action(&app, &token, json!({"action":"get_self"})).await?;
    assert_eq!(me["doodles"], json!({"a":"p","c":"r./.g"}));
    assert_eq!(
        app.agents.get("shepherd").await?.annotations()["doodles.agents.grove/a"],
        "p"
    );
    Ok(())
}

#[tokio::test]
async fn appearance_is_self_scoped_and_preserves_the_run() -> Result<()> {
    let (app, _, token) = fixture().await;
    let original = action(&app, &token, json!({"action":"get_self"})).await?;
    for invalid in [
        json!({"view":"avatar","target":"other","color":"mint"}),
        json!({"view":"avatar","color":"ultraviolet"}),
        json!({"view":"portrait","expression":"\u{001b}[31m"}),
        json!({"view":"portrait","reset":true,"color":"gold"}),
    ] {
        let mut body = invalid;
        body["action"] = json!("update_avatar");
        assert!(action(&app, &token, body).await.is_err());
    }
    let updated = action(
        &app,
        &token,
        json!({"action":"update_avatar","view":"avatar","color":"mint","expression":"cat"}),
    )
    .await?;
    assert_eq!(updated["avatar"]["color"], "mint");
    assert_eq!(updated["portrait"], updated["avatar"]);
    action(
        &app,
        &token,
        json!({"action":"update_avatar","view":"portrait","color":"rose"}),
    )
    .await?;
    let me = action(&app, &token, json!({"action":"get_self"})).await?;
    assert_eq!(me["appearance"]["portrait"]["color"], "rose");
    assert_eq!(me["appearance"]["portrait"]["expression"], "cat");
    assert_eq!(me["appearance"]["avatar"], updated["avatar"]);
    for view in ["portrait", "avatar"] {
        action(
            &app,
            &token,
            json!({"action":"update_avatar","view":view,"reset":true}),
        )
        .await?;
    }
    assert_eq!(
        action(&app, &token, json!({"action":"get_self"})).await?,
        original
    );
    Ok(())
}

#[tokio::test]
async fn run_selection_also_restricts_direct_operator_calls() -> Result<()> {
    let (app, _, token) = fixture().await;
    for invalid in [
        "*",
        "agents.*",
        "agents",
        "agents.get.self",
        "agents.get_self ",
    ] {
        assert!(validate_tools(&[invalid.into()]).is_err());
    }
    for tools in [json!(["agents.get_self"]), json!([])] {
        app.db.lock().await.connection().execute(
            "INSERT OR REPLACE INTO run_tools(run,tools) VALUES('root',?)",
            [tools.to_string()],
        )?;
        assert_eq!(
            action(&app, &token, json!({"action":"permissions"})).await?["tools"],
            tools
        );
        assert_eq!(
            action(&app, &token, json!({"action":"get_self"}))
                .await
                .is_ok(),
            tools != json!([])
        );
        assert!(action(
            &app,
            &token,
            json!({"action":"update_avatar","view":"avatar","color":"sky"})
        )
        .await
        .is_err());
    }
    Ok(())
}

#[tokio::test]
async fn preview_can_be_granted_alone_and_does_not_save() -> Result<()> {
    let (app, _, token) = fixture().await;
    let before = app.agents.get("shepherd").await?;
    app.db.lock().await.connection().execute(
        "INSERT INTO run_tools(run,tools) VALUES('root',?)",
        [r#"["agents.render_avatar"]"#],
    )?;
    let preview = action(
        &app,
        &token,
        json!({"action":"render_avatar","color":"mint","expression":"cat","headpiece":"ears"}),
    )
    .await?;
    assert!(preview["preview"]
        .as_str()
        .unwrap()
        .contains("Portrait · mint cat ears"));
    assert!(action(
        &app,
        &token,
        json!({"action":"update_avatar","color":"mint"})
    )
    .await
    .is_err());
    assert_eq!(
        app.agents.get("shepherd").await?.annotations(),
        before.annotations()
    );
    Ok(())
}

#[tokio::test]
async fn schedules_share_an_agent_but_not_instructions_or_evidence() -> Result<()> {
    let (app, _, _) = fixture().await;
    let agent = app
        .create_agent(
            "daily-report",
            Definition {
                profiles: vec!["test-send".into()],
                instructions: "Keep data private.".into(),
                ..Default::default()
            },
            &app.root,
            &app.root,
        )
        .await?;
    let uid = agent.id();
    let routine = json!({"agentUid":uid,"taskName":"daily-report","task":"Send the report",
        "requirements":{"requiredCalls":["reports.list","reports.get|reports.search"],"requiredDiagnostics":["post_verified"]}});
    let creative = json!({"agentUid":uid,"taskName":"dream","task":"Choose a look","instructions":"Creative assignment",
        "tools":["agents.get_self","agents.update_avatar"],"requirements":{"requiredCalls":["agents.update_avatar"]}});
    for (name, inv) in [("routine", routine), ("night", creative)] {
        let mut s = AgentSchedule::new(
            name,
            serde_json::from_value(
                json!({"owner":app.root,"creator":app.root,"cron":"* * * * *","timezone":"UTC","invocation":inv}),
            )?,
        );
        s.metadata.finalizers = Some(vec![FINAL.into()]);
        let s = app.schedules.create(&Default::default(), &s).await?;
        app.schedule(&s, std::slice::from_ref(&agent), 1800000000)
            .await?;
        let run = app
            .runs
            .list(&Default::default())
            .await?
            .items
            .into_iter()
            .find(|r| r.spec.schedule_uid == s.uid())
            .unwrap();
        assert_eq!(run.spec.invocation, s.spec.invocation);
        let launch = runtime::launch_data(&agent, &run, None, &Default::default());
        assert_eq!(launch["task"], inv["task"]);
        assert_eq!(launch["taskName"], inv["taskName"]);
        assert_eq!(launch["requirements"], inv["requirements"]);
        assert_eq!(
            launch["instructions"],
            if name == "night" {
                "Creative assignment"
            } else {
                "Keep data private."
            }
        );
    }
    let run = app
        .create_run(
            "ordinary",
            AgentRunSpec::new(Invocation::named(uid, "Separate request".into())),
        )
        .await?;
    let launch = runtime::launch_data(&agent, &run, None, &Default::default());
    assert!(launch["requirements"].is_null() && launch["taskName"].is_null());
    assert!(launch["model"].is_null());
    assert_eq!(launch["companions"], json!([]));
    let mut paired = agent.clone();
    paired.spec.services = vec!["example".into()];
    assert_ne!(paired.fingerprint(), agent.fingerprint());
    assert_eq!(
        runtime::launch_data(&paired, &run, None, &Default::default())["companions"],
        json!(["example"])
    );
    let mut pinned = agent.clone();
    pinned.spec.runtime = Some(serde_json::from_value(json!({"model":"example-model"}))?);
    assert!(!pinned.persistent());
    assert_eq!(
        runtime::launch_data(
            &pinned,
            &run,
            None,
            &runtime::Inference::default().resolve(pinned.spec.runtime.as_ref())
        )["model"],
        "example-model"
    );
    let mut conflict = run.spec.invocation;
    conflict.requirements = Some(Requirements {
        required_calls: vec!["reports.list".into()],
        required_diagnostics: vec![],
    });
    conflict.tools = Some(vec!["agents.get_self".into()]);
    assert!(conflict.validate().is_err());
    Ok(())
}

#[tokio::test]
async fn runtime_stream_scopes_claims_and_rejects_conflicting_results() -> Result<()> {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;
    let (app, _, tools) = fixture().await;
    let agent = app.agents.get(ROOT).await?;
    let id = agent.id();
    let run = "workload";
    let rt = format!("rt1.{}", "b".repeat(64));
    let sandbox = Uuid::new_v4().to_string();
    let process = Uuid::new_v4().to_string();
    let instance = Some(artifacts::instance(&sandbox, &process)?);
    {
        let mut db = app.db.lock().await;
        prepare(&mut db, &agent, run);
        let c = db.connection();
        c.execute(
            "INSERT INTO workloads(run,sandbox,process) VALUES(?,?,?)",
            rusqlite::params![run, sandbox, process],
        )?;
        c.execute(
            "INSERT INTO runtime_sessions(run,digest,launch) VALUES(?,?,?)",
            rusqlite::params![
                run,
                hash(&rt),
                json!({"agent":id,"run":run,"persistent":true,"sleepPolicy":"Inactive","idleSeconds":30,"reportedServices":["app","viewer"]})
                    .to_string()
            ],
        )?;
        c.execute(
            "INSERT INTO bootstrap VALUES(?,'current',unixepoch()+300,'pod')",
            [run],
        )?;
        assert!(db::authenticate(&db, &rt, false).is_err());
    }
    let call = |token: &str, b: &Value| {
        api::router(app.clone()).oneshot(
            Request::post("/v1/runtime")
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(b.to_string()))
                .unwrap(),
        )
    };
    let launch = json!({"op":"launch","run":run});
    assert_eq!(call(&tools, &launch).await?.status(), 403);
    assert_eq!(call(&rt, &launch).await?.status(), 200);
    // A worker selected while provisioning can first be polled after launch
    // has committed and removed its bootstrap record. It must not re-enter start.
    let stale: resources::AgentRun = serde_json::from_value(json!({
        "apiVersion":"agents.grove/v1alpha1","kind":"AgentRun",
        "metadata":{"uid":run,"name":run},
        "spec":{"persistent":true,"invocation":{"task":"","agentUid":id}}
    }))?;
    runtime::bootstrap::provision(&app, &stale, &agent).await?;
    assert_eq!(app.db.lock().await.phase(run)?, Phase::Running);

    assert_eq!(call(&rt, &launch).await?.status(), 403);
    let mut b = json!({"agent":id,"run":run,"process":process,"sandbox":sandbox,"op":"events"});
    let mut wrong = b.clone();
    wrong["process"] = json!("wrong-process");
    assert_eq!(call(&rt, &wrong).await?.status(), 403);
    let mut report = b.clone();
    report["op"] = json!("status");
    report["activity"] = json!("Idle");
    report["readyServices"] = json!(["app"]);
    assert_eq!(call(&tools, &report).await?.status(), 403);
    for key in [
        "run",
        "agent",
        "sandbox",
        "process",
        "activity",
        "readyServices",
    ] {
        let mut foreign = report.clone();
        foreign[key] = json!("foreign");
        assert_eq!(call(&rt, &foreign).await?.status(), 403);
    }
    for (activity, services) in [
        ("Idle", vec!["app"]),
        ("Busy", vec!["app", "viewer"]),
        ("Unknown", vec![]),
        ("Idle", vec!["viewer"]),
    ] {
        report["activity"] = json!(activity);
        report["readyServices"] = json!(services);
        assert_eq!(call(&rt, &report).await?.status(), 200);
        let db = app.db.lock().await;
        let mut st = Status::default();
        snapshot::project(db.connection(), run, reconcile::now(), &mut st)?;
        assert_eq!(
            st.ready_services,
            Some(services.into_iter().map(String::from).collect())
        );
        assert_eq!(st.activity.as_deref(), Some(activity));
        assert!(st.last_reported_at.is_some());
        assert_eq!(
            runtime::inactive(&db, run, reconcile::now() + 31)?,
            activity == "Idle"
        );
        assert!(!runtime::inactive(&db, "neighbor", i64::MAX)?);
    }
    for bad in [
        json!(["viewer", "foreign"]),
        json!(["app", "app"]),
        json!(null),
    ] {
        report["readyServices"] = bad;
        assert_eq!(call(&rt, &report).await?.status(), 403);
    }
    let stream = call(&rt, &b).await?;
    {
        let guard = app.db.lock().await;
        let c = guard.connection();
        assert_eq!(crate::companions::reported_ready(c, run)?, ["viewer"]);
        c.execute(
            "UPDATE workloads SET process='replacement' WHERE run=?",
            [run],
        )?;
        assert!(crate::companions::reported_ready(c, run)?.is_empty());
        c.execute(
            "UPDATE workloads SET process=? WHERE run=?",
            rusqlite::params![process, run],
        )?;
        assert_eq!(crate::companions::reported_ready(c, run)?, ["viewer"]);
        c.execute("UPDATE workloads SET lost=1 WHERE run=?", [run])?;
        assert!(crate::companions::reported_ready(c, run)?.is_empty());
        c.execute("UPDATE workloads SET lost=0 WHERE run=?", [run])?;
    }
    assert_eq!(stream.headers()["content-type"], "text/event-stream");
    let message = {
        let mut db = app.db.lock().await;
        let high = db.human_send("human:local", &id, "private")?;
        artifacts::inbox(&db, &id, run, instance, false)?;
        high
    };
    use futures_util::StreamExt;
    let mut frames = stream.into_body().into_data_stream();
    let first = tokio::time::timeout(std::time::Duration::from_secs(2), frames.next())
        .await?
        .unwrap()?;
    let event = std::str::from_utf8(&first)?
        .trim()
        .strip_prefix("data:")
        .unwrap()
        .trim();
    let delivery = Uuid::parse_str(event)?;
    b["id"] = json!(delivery.to_string());
    b["op"] = json!("claim");
    let mut stale = b.clone();
    stale["process"] = json!("foreign");
    assert_eq!(call(&rt, &stale).await?.status(), 403);
    let res = call(&rt, &b).await?;
    let item: Value = serde_json::from_slice(&axum::body::to_bytes(res.into_body(), 65536).await?)?;
    assert_eq!(item["body"], "private");
    assert_eq!(call(&rt, &b).await?.status(), 403);
    b["message"] = json!(message);
    b["success"] = json!(true);
    b["op"] = json!("result");
    assert_eq!(call(&rt, &b).await?.status(), 403);
    b["op"] = json!("accept");
    assert_eq!(item["conversation"], format!("main:{message}"));
    assert_eq!(call(&rt, &b).await?.status(), 200);
    b["op"] = json!("result");
    assert_eq!(call(&rt, &b).await?.status(), 200);
    assert_eq!(call(&rt, &b).await?.status(), 200);
    b["success"] = json!(false);
    assert_eq!(call(&rt, &b).await?.status(), 403);
    Ok(())
}

#[tokio::test]
async fn forced_suspension_cleans_busy_residents_and_jobs_despite_demand() -> Result<()> {
    for persistent in [false, true] {
        let (app, _, _) = fixture().await;
        let mut a = app.agents.get(ROOT).await?;
        let mut spec = AgentRunSpec::new(Invocation::named(a.id(), "test".into()));
        spec.persistent = persistent;
        let r = app.create_run("busy", spec).await?;
        let uid = r.uid().unwrap();
        login(&mut *app.db.lock().await, &a, &uid);
        app.leases.update(
            &a.id(),
            leases::Deadlines {
                idle_seconds: None,
                active: i64::MAX,
                warm: i64::MAX,
            },
        );
        let mut workers = reconcile::Workers::new();
        workers.insert(uid.clone(), tokio::spawn(std::future::pending()));
        a.spec.suspended = true;
        app.run(&r, std::slice::from_ref(&a), &mut workers, &[])
            .await?;
        assert_eq!(app.db.lock().await.phase(&uid)?, Phase::Running);
        a.annotations_mut()
            .insert(crate::resources::FORCE_SUSPEND.into(), "true".into());
        app.run(&r, &[a], &mut workers, &[]).await?;
        assert_eq!(
            app.db.lock().await.phase(&uid)?,
            Phase::Cleaning(Outcome::Failed)
        );
        workers.remove(&uid).unwrap().abort();
    }
    Ok(())
}

#[tokio::test]
async fn grant_change_cannot_resolve_a_lost_run_or_release_queued_work() -> Result<()> {
    let (app, _, _) = fixture().await;
    let a = app.agents.get(ROOT).await?;
    let spec = || AgentRunSpec::new(Invocation::named(a.id(), "test".into()));
    let lost = app.create_run("lost", spec()).await?;
    let next = app.create_run("queued", spec()).await?;
    let uid = lost.uid().unwrap();
    {
        let mut db = app.db.lock().await;
        login(&mut db, &a, &uid);
        db.connection()
            .execute("INSERT INTO workloads(run,lost) VALUES(?,1)", [&uid])?;
        db.connection().execute(
            "UPDATE runtime SET grant_hash='previous',expires=0 WHERE run=?",
            [&uid],
        )?;
    }
    let mut workers = reconcile::Workers::new();
    let agents = [a];
    app.run(&lost, &agents, &mut workers, &[]).await?;
    app.run(&next, &agents, &mut workers, &[]).await?;
    assert_eq!(workers.len(), 1);
    workers.remove(&uid).unwrap().abort();
    assert_eq!(app.runs.get("lost").await?.status.unwrap().phase, "Unknown");
    let db = app.db.lock().await;
    assert_eq!(db.phase(&uid)?, Phase::Running);
    assert!(db::busy(&db, &agents[0].id())?);
    assert!(db.phase(&next.uid().unwrap()).is_err());
    Ok(())
}

#[tokio::test]
async fn confirmed_absence_survives_restart_and_only_cleanup_releases_agent() -> Result<()> {
    let (app, _, _) = fixture().await;
    let a = app.agents.get(ROOT).await?;
    let r = app
        .create_run(
            "missing",
            AgentRunSpec::new(Invocation::named(a.id(), "test".into())),
        )
        .await?;
    let run = r.uid().unwrap();
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("state.db");
    {
        let mut db = db::open(&path, &a.id())?;
        login(&mut db, &a, &run);
        db.connection()
            .execute("INSERT INTO workloads(run) VALUES(?)", [&run])?;
        runtime::absence(&mut db, &r, &a.id(), true, 100)?;
        assert!(runtime::unknown(&db, &run)?);
        runtime::absence(&mut db, &r, &a.id(), false, 150)?;
        runtime::absence(&mut db, &r, &a.id(), true, 161)?;
        assert_eq!(db.phase(&run)?, Phase::Running);
    }
    let mut db = db::open(&path, &a.id())?;
    runtime::absence(&mut db, &r, &a.id(), true, 220)?;
    assert_eq!(db.phase(&run)?, Phase::Running);
    runtime::absence(&mut db, &r, &a.id(), true, 221)?;
    assert_eq!(db.phase(&run)?, Phase::Cleaning(Outcome::Lost));
    assert!(db::busy(&db, &a.id())?);
    db.observe(&run, Event::InfrastructureFailure)?;
    db.observe(&run, Event::Cleaned)?;
    db.claim(&run, true, true, |_| Ok(()))?;
    db.observe(&run, Event::ModelSucceeded)?;
    assert_eq!(db.phase(&run)?, Phase::Done(Outcome::Lost));
    assert!(!db::busy(&db, &a.id())?);
    Ok(())
}

#[tokio::test]
async fn backlog_after_loss_is_bounded_and_fifo_with_durable_rejection() -> Result<()> {
    let (app, _, _) = fixture().await;
    let mut a = app.agents.get(ROOT).await?;
    let id = a.id();
    let spec = || AgentRunSpec::new(Invocation::named(id.clone(), "test".into()));
    let mut scheduled = spec();
    scheduled.schedule_uid = Some("schedule".into());
    let first = app.create_run("tick", scheduled).await?;
    let second = app.create_run("manual", spec()).await?;
    let overflow = app.create_run("extra", spec()).await?;
    let mut workers = reconcile::Workers::new();
    a.spec.max_queue_depth = Some(2);
    for r in [&first, &first, &second, &overflow, &overflow] {
        app.run(r, std::slice::from_ref(&a), &mut workers, &[])
            .await?;
    }
    assert!(workers.is_empty());
    assert_eq!(app.runs.get("tick").await?.status.unwrap().phase, "Queued");
    let rejection = app.runs.get("extra").await?.status.unwrap();
    assert_eq!(rejection.phase, "Rejected");
    assert_eq!(rejection.reason.as_deref(), Some("QueueFull"));
    let metrics = api::metrics(axum::extract::State(app.clone()))
        .await
        .unwrap();
    assert!(metrics.contains("agent_operator_queue_depth 2\n"));
    assert!(metrics.contains("agent_operator_queue_rejections_total 1\n"));
    {
        let mut db = app.db.lock().await;
        db.observe("root", Event::ConfirmedLoss)?;
        db.observe("root", Event::Cleaned)?;
    }
    a.spec.max_queue_depth = Some(0);
    for r in [&overflow, &second, &first] {
        app.run(r, std::slice::from_ref(&a), &mut workers, &[])
            .await?;
    }
    assert_eq!(workers.len(), 1);
    workers.remove(&first.uid().unwrap()).unwrap().abort();
    let db = app.db.lock().await;
    assert_eq!(queue::depth(&db, &id)?, 1);
    assert!(db.phase(&overflow.uid().unwrap()).is_err());
    assert!(db.phase(&second.uid().unwrap()).is_err());
    queue::discard(&db, &second.uid().unwrap())?;
    assert_eq!(queue::depth(&db, &id)?, 0);
    drop(db);
    let metrics = api::metrics(axum::extract::State(app.clone()))
        .await
        .unwrap();
    assert!(metrics.contains("agent_operator_queue_depth 0\n"));
    assert!(metrics.contains("agent_operator_queue_rejections_total 1\n"));
    Ok(())
}

#[test]
fn zero_depth_and_rejection_recovery() -> Result<()> {
    use agent_operator::queue::Decision::*;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("store");
    {
        let db = db::open(&path, "root")?;
        assert_eq!(queue::admit(&db, "a", "1", Some(0), true)?, Start);
        assert_eq!(queue::admit(&db, "a", "2", Some(0), false)?, Reject);
        assert_eq!(queue::admit(&db, "a", "3", Some(1), false)?, Enqueue);
        assert_eq!(queue::admit(&db, "b", "4", Some(1), false)?, Enqueue);
    }
    let db = db::open(&path, "root")?;
    assert_eq!(queue::admit(&db, "a", "2", None, true)?, Reject);
    assert_eq!(queue::admit(&db, "a", "3", Some(0), true)?, Start);
    assert_eq!(queue::depth(&db, "b")?, 1);
    Ok(())
}

#[tokio::test]
async fn loss_requires_two_negative_resource_lookups() -> Result<()> {
    let (mut app, objects, _) = fixture().await;
    let key = "workspace--test";
    assert!(runtime::pairs::absent(&app, key).await?);
    for resource in ["pods", "sandboxes"] {
        let name = format!("{resource}/{key}");
        objects.lock().await.insert(name.clone(),json!({"apiVersion":"meta.k8s.io/v1","kind":"PartialObjectMetadata","metadata":{"name":key}}));
        assert!(!runtime::pairs::absent(&app, key).await?);
        objects.lock().await.remove(&name);
    }
    app.client = Client::new(
        tower::service_fn(|_: Request<kube::client::Body>| async {
            Ok::<_,Infallible>(Response::builder().status(503).body(Body::from(r#"{"kind":"Status","status":"Failure","message":"unavailable","reason":"ServiceUnavailable","code":503}"#)).unwrap())
        }),
        "test-namespace",
    );
    assert!(runtime::pairs::absent(&app, key).await.is_err());
    Ok(())
}

#[tokio::test]
async fn delayed_pod_retries_before_handoff_and_fences_late_launch() -> Result<()> {
    use rusqlite::params;
    let (app, _, _) = fixture().await;
    let a = app.agents.get(ROOT).await?;
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("operator.db");
    let run = Uuid::new_v4().to_string();
    let process = Uuid::new_v4().to_string();
    let sandbox = Uuid::new_v4().to_string();
    let claim = json!({"op":"launch","run":run});
    let first = format!("rt1.{}", "a".repeat(64));
    let second = format!("rt1.{}", "b".repeat(64));
    let seed = |db: &Store, token: &str, attempt: &str| -> Result<()> {
        let c = db.connection();
        c.execute("INSERT OR REPLACE INTO workloads(run) VALUES(?)", [&run])?;
        c.execute(
            "INSERT INTO runtime_sessions(run,digest,launch) VALUES(?,?,?)",
            params![
                run,
                hash(token),
                json!({"agent":a.id(),"run":run,"wake":{"message":10}}).to_string()
            ],
        )?;
        c.execute(
            "INSERT INTO bootstrap(run,attempt,deadline) VALUES(?,?,unixepoch()+300)",
            params![run, attempt],
        )?;
        Ok(())
    };
    {
        let mut db = db::open(&path, &a.id())?;
        prepare(&mut db, &a, &run);
        seed(&db, &first, "one")?;
        assert_eq!(
            artifacts::session(&db, &first, &claim)?,
            json!({"starting":true})
        );
        assert_eq!(db.phase(&run)?, Phase::Provisioning);
        db.connection()
            .execute("UPDATE bootstrap SET deadline=unixepoch()-5", [])?;
        assert!(artifacts::session(&db, &first, &claim).is_err());
        assert!(runtime::bootstrap::bind(&db, &run, "one", &sandbox, &process, "pod").is_err());
        runtime::retry_unclaimed(&mut db, &run)?;
        assert_eq!(db.phase(&run)?, Phase::Provisioning);
        assert_eq!(
            db.connection()
                .query_row("SELECT count(*) FROM wakes", [], |r| r.get::<_, i64>(0))?,
            0
        );
        seed(&db, &second, "two")?;
        assert!(runtime::bootstrap::bind(&db, &run, "one", &sandbox, &process, "pod").is_err());
        assert!(artifacts::session(&db, &first, &claim).is_err());
        runtime::bootstrap::bind(&db, &run, "two", &sandbox, &process, "pod")?;
        assert_eq!(db.phase(&run)?, Phase::Provisioning);
        assert!(
            runtime::bootstrap::bind(&db, &run, "two", &sandbox, &process, "replacement").is_err()
        );
    }
    {
        let db = db::open(&path, &a.id())?;
        assert_eq!(
            artifacts::session(&db, &second, &claim)?["process"],
            process
        );
        assert_eq!(db.phase(&run)?, Phase::Running);
        assert_eq!(
            db.connection()
                .query_row("SELECT high FROM wakes", [], |r| r.get::<_, i64>(0))?,
            10
        );
    }
    let mut db = db::open(&path, &a.id())?;
    runtime::retry_unclaimed(&mut db, &run)?;
    assert_eq!(db.phase(&run)?, Phase::Running);
    assert!(artifacts::session(&db, &second, &claim).is_err());
    assert_eq!(
        db.connection().query_row(
            "SELECT count(*) FROM transitions WHERE phase='running'",
            [],
            |r| r.get::<_, i64>(0)
        )?,
        1
    );
    Ok(())
}

#[tokio::test]
async fn interactive_demand_coalesces_on_demand_runs_without_faking_mail() -> Result<()> {
    let (app, _, _) = fixture().await;
    let mut a = app
        .create_agent(
            "sleepy",
            Definition {
                instructions: "listen".into(),
                ..Default::default()
            },
            &app.root,
            &app.root,
        )
        .await?;
    a.spec.services = vec!["app".into()];
    let id = a.id();
    assert!(app.leases.update(
        &id,
        leases::Deadlines {
            idle_seconds: None,
            active: i64::MAX,
            warm: i64::MAX
        }
    ));
    assert!(!app.leases.update(
        &id,
        leases::Deadlines {
            idle_seconds: None,
            active: i64::MAX,
            warm: i64::MAX
        }
    ));
    for _ in 0..2 {
        app.reconcile_agent(&a, &[], &[], &[]).await?;
    }
    let mut runs = app.runs.list(&Default::default()).await?.items;
    assert_eq!(runs.len(), 1);
    assert!(runs[0].spec.persistent && runs[0].spec.wake.is_none() && !a.persistent());
    assert!(app.leases.demanded(&id, true));
    runs[0].status = Some(Status {
        phase: "Failed".into(),
        ..Default::default()
    });
    a.spec.suspended = true;
    app.reconcile_agent(&a, &[], &[], &runs).await?;
    a.spec.suspended = false;
    app.leases.remove(&id);
    app.reconcile_agent(&a, &[], &[], &runs).await?;
    assert_eq!(app.runs.list(&Default::default()).await?.items.len(), 1);
    Ok(())
}

#[tokio::test]
async fn launch_wakes_on_binding_and_rechecks_session() -> Result<()> {
    for replace in [false, true] {
        let (app, _, _) = fixture().await;
        let agent = app.agents.get(ROOT).await?;
        let run = Uuid::new_v4().to_string();
        let token = format!("rt1.{}", "a".repeat(64));
        let request = json!({"op":"launch","run":run});
        {
            let mut db = app.db.lock().await;
            prepare(&mut db, &agent, &run);
            let c = db.connection();
            c.execute("INSERT INTO workloads(run) VALUES(?)", [&run])?;
            c.execute(
                "INSERT INTO runtime_sessions(run,digest,launch) VALUES(?,?,?)",
                rusqlite::params![
                    run,
                    hash(&token),
                    json!({"agent":agent.id(),"run":run}).to_string()
                ],
            )?;
            c.execute(
                "INSERT INTO bootstrap(run,attempt,deadline) VALUES(?,'attempt',unixepoch()+300)",
                [&run],
            )?;
        }
        let response = artifacts::initial_response(&app, &token, &request);
        tokio::pin!(response);
        assert!(futures_util::poll!(&mut response).is_pending());
        let process = Uuid::new_v4().to_string();
        {
            let db = app.db.lock().await;
            if replace {
                db.connection().execute(
                    "UPDATE runtime_sessions SET digest='changed' WHERE run=?",
                    [&run],
                )?;
            }
            runtime::bootstrap::bind(
                &db,
                &run,
                "attempt",
                &Uuid::new_v4().to_string(),
                &process,
                "pod",
            )?;
        }
        let response =
            tokio::time::timeout(std::time::Duration::from_millis(500), response).await?;
        if replace {
            assert!(response.is_err());
            assert_eq!(app.db.lock().await.phase(&run)?, Phase::Provisioning);
        } else {
            assert_eq!(response?["process"], process);
            assert_eq!(app.db.lock().await.phase(&run)?, Phase::Running);
            assert!(artifacts::initial_response(&app, &token, &request)
                .await
                .is_err());
        }
    }
    Ok(())
}

#[tokio::test]
#[ignore = "synthetic telemetry scaling"]
async fn telemetry_scaling_operator() -> Result<()> {
    use std::time::Instant;
    for (runs, owners) in [
        (100, 2),
        (10000, 2),
        (100000, 2),
        (1000, 1000),
        (10000, 10000),
        (100000, 100000),
    ] {
        let (app, _, _) = fixture().await;
        // Use the real schema and handler. Only the history population is synthetic.
        {
            let store = app.db.lock().await;
            let tx = store.connection().unchecked_transaction()?;
            tx.execute("WITH RECURSIVE seq(n) AS (VALUES(0) UNION ALL SELECT n+1 FROM seq WHERE n+1<?1)
                INSERT INTO runs(uid,agent,phase,hops) SELECT printf('run-%d',n),printf('00000000-0000-4000-8000-%012d',n%?2),'succeeded',0 FROM seq",
                [runs,owners])?;
            tx.execute("INSERT INTO transitions(run,event,phase) SELECT uid,'finish',phase FROM runs WHERE uid LIKE 'run-%'",[])?;
            tx.commit()?;
        }
        let mut samples = Vec::new();
        for i in 0..21 {
            let start = Instant::now();
            let report = crate::api::metrics(axum::extract::State(app.clone()))
                .await
                .unwrap();
            let us = start.elapsed().as_micros();
            if i > 0 {
                samples.push(us);
            }
            if i == 20 {
                samples.sort_unstable();
                let series = report.lines().filter(|s| !s.starts_with('#')).count();
                assert_eq!(
                    report
                        .lines()
                        .filter(|s| s.starts_with("agent_operator_queue_depth "))
                        .count(),
                    1
                );
                assert!(!report.contains("agent="));
                assert!(series < 60);
                println!("TELEMETRY operator runs={runs} owners={owners} series={series} bytes={} p50_us={} p95_us={} max_us={}",report.len(),samples[9],samples[18],samples[19]);
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn find_ancestor_matches_live_grants_along_only_the_owner_chain() -> Result<()> {
    let (mut app, objects, root) = fixture().await;
    let definition = |caps: &[&str]| Definition {
        instructions: "test".into(),
        capabilities: caps.iter().map(|c| c.to_string()).collect(),
        ..Default::default()
    };
    let parent = app
        .create_agent(
            "parent",
            definition(&["message.send", "project.edit"]),
            &app.root,
            &app.root,
        )
        .await?;
    let agent = app
        .create_agent("caller", definition(&[]), &parent.id(), &parent.id())
        .await?;
    let token = login(&mut *app.db.lock().await, &agent, "caller-run");
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = calls.clone();
    let store = objects.clone();
    app.agents = Api::default_namespaced(Client::new(
        tower::service_fn(move |req: Request<kube::client::Body>| {
            seen.lock()
                .unwrap()
                .push(req.uri().path().rsplit('/').next().unwrap().to_string());
            serve(store.clone(), req)
        }),
        "test-namespace",
    ));
    let find = json!({"action":"find_ancestor","capabilities":["message.send"]});
    let delegate =
        json!({"action":"find_ancestor","capabilities":["message.send"],"delegatable":true});
    for size in [0, 128] {
        for i in 0..size {
            let mut idle = parent.clone();
            idle.metadata.name = Some(format!("idle-{i}"));
            idle.metadata.uid = Some(Uuid::new_v4().to_string());
            app.inventory
                .agents(kube::runtime::watcher::Event::Applied(idle));
        }
        assert_eq!(
            action(&app, &token, find.clone()).await?,
            json!({"ancestor":{"id":parent.id(),"name":"parent","distance":1}})
        );
        assert_eq!(
            action(&app, &token, delegate.clone()).await?,
            json!({"ancestor":{"id":app.root,"name":"shepherd","distance":2}})
        );
        assert_eq!(
            std::mem::take(&mut *calls.lock().unwrap()),
            ["caller", "parent", "caller", "parent", "shepherd"]
        );
    }
    for (names, delegatable, expected) in [
        (json!(["project.edit"]), false, json!(parent.id())),
        (
            json!(["message.send", "directory.publish"]),
            false,
            json!(app.root),
        ),
        (json!([]), true, json!(app.root)),
        (json!(["delegate:2"]), true, json!(app.root)),
        (json!(["delegate:3"]), true, Value::Null),
        (json!(["agents.manageAll"]), true, Value::Null),
    ] {
        let result = action(
            &app,
            &token,
            json!({"action":"find_ancestor","capabilities":names,"delegatable":delegatable}),
        )
        .await?;
        assert_eq!(result["ancestor"]["id"], expected);
    }
    assert_eq!(
        action(&app, &root, find.clone()).await?,
        json!({"ancestor":null})
    );
    for names in [json!([]), json!(["unknown"]), json!([1])] {
        assert!(action(
            &app,
            &token,
            json!({"action":"find_ancestor","capabilities":names})
        )
        .await
        .is_err());
    }
    objects.lock().await.get_mut("agents/parent").unwrap()["spec"]["suspended"] = json!(true);
    assert_eq!(
        action(&app, &token, find.clone()).await?["ancestor"]["id"],
        app.root
    );
    objects.lock().await.get_mut("agents/parent").unwrap()["spec"]["suspended"] = json!(false);
    objects.lock().await.get_mut("agents/parent").unwrap()["spec"]["revoked"] =
        json!(["message.send"]);
    assert_eq!(
        action(&app, &token, find.clone()).await?["ancestor"]["id"],
        app.root
    );
    objects.lock().await.get_mut("agents/parent").unwrap()["spec"]["owner"] = json!(agent.id());
    assert!(action(&app, &token, find.clone()).await.is_err());
    objects.lock().await.get_mut("agents/parent").unwrap()["metadata"]["uid"] =
        json!(Uuid::new_v4().to_string());
    assert!(action(&app, &token, find.clone()).await.is_err());
    assert_eq!(action(&app, &root, find).await?, json!({"ancestor":null}));
    Ok(())
}

#[tokio::test]
async fn tool_reads_are_keyed_and_reject_reused_names() -> Result<()> {
    let (mut app, objects, token) = fixture().await;
    let child = app
        .create_agent(
            "peer",
            Definition {
                instructions: "test".into(),
                ..Default::default()
            },
            &app.root,
            &app.root,
        )
        .await?;
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = calls.clone();
    let store = objects.clone();
    app.agents = Api::default_namespaced(Client::new(
        tower::service_fn(move |req: Request<kube::client::Body>| {
            seen.lock()
                .unwrap()
                .push(req.uri().path().rsplit('/').next().unwrap().to_string());
            serve(store.clone(), req)
        }),
        "test-namespace",
    ));
    let read = json!({"action":"directory_read","target":child.id()});
    for size in [0, 1024] {
        for i in 0..size {
            let mut idle = child.clone();
            idle.metadata.name = Some(format!("idle-{i}"));
            idle.metadata.uid = Some(Uuid::new_v4().to_string());
            objects
                .lock()
                .await
                .insert(format!("agents/idle-{i}"), json!(idle));
            app.inventory
                .agents(kube::runtime::watcher::Event::Applied(idle));
        }
        action(
            &app,
            &token,
            json!({"action":"get_self","target":child.id()}),
        )
        .await?;
        action(&app, &token, read.clone()).await?;
        assert_eq!(
            std::mem::take(&mut *calls.lock().unwrap()),
            ["shepherd", "shepherd", "peer"]
        );
    }
    let list = action(&app, &token, json!({"action":"list_agents"})).await?;
    assert_eq!(list["agents"].as_array().unwrap().len(), 1026);
    let pages = std::mem::take(&mut *calls.lock().unwrap());
    assert_eq!(pages.len(), 12);
    assert_eq!(pages[0], "shepherd");
    assert!(pages[1..].iter().all(|path| path == "agents"));
    objects.lock().await.get_mut("agents/peer").unwrap()["metadata"]["uid"] =
        json!(Uuid::new_v4().to_string());
    assert!(action(&app, &token, read.clone()).await.is_err());
    app.inventory
        .agents(kube::runtime::watcher::Event::Deleted(child));
    assert!(action(&app, &token, read).await.is_err());
    action(&app, &token, json!({"action":"get_self"})).await?;
    assert_eq!(
        *calls.lock().unwrap(),
        ["shepherd", "peer", "shepherd", "shepherd"]
    );
    Ok(())
}

#[tokio::test]
async fn slow_tool_get_does_not_block_revocation_or_admit_stale_permissions() -> Result<()> {
    let (app, objects, root) = fixture().await;
    let child = app
        .create_agent(
            "worker",
            Definition {
                instructions: "work".into(),
                capabilities: vec!["directory.publish".into()],
                ..Default::default()
            },
            &app.root,
            &app.root,
        )
        .await?;
    let token = login(&mut *app.db.lock().await, &child, "worker-run");
    let mut slow = app.clone();
    let fetched = Arc::new(tokio::sync::Notify::new());
    let resume = Arc::new(tokio::sync::Notify::new());
    let gate = (fetched.clone(), resume.clone());
    slow.agents = Api::default_namespaced(Client::new(
        tower::service_fn(move |req| {
            let (ready, release) = gate.clone();
            let store = objects.clone();
            async move {
                let response = serve(store, req).await;
                ready.notify_one();
                release.notified().await;
                response
            }
        }),
        "test-namespace",
    ));
    let pending = tokio::spawn(async move {
        action(
            &slow,
            &token,
            json!({"action":"directory_publish","body":"forbidden"}),
        )
        .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(3), fetched.notified()).await?;
    assert!(app.db.try_lock().is_ok());
    action(
        &app,
        &root,
        json!({"action":"revoke","target":child.id(),"capability":"directory.publish"}),
    )
    .await?;
    resume.notify_one();
    assert!(pending.await?.is_err());
    assert!(app.directory.get(&child.id())?.is_none());
    Ok(())
}

mod scoped;

#[tokio::test]
async fn full_operator_scrape_parses_and_round_trips_labels() -> Result<()> {
    use prometheus_scraper::{parse_payload, Format, TextFormat};
    let (app, _, _) = fixture().await;
    let state = "quoted\"\\line\nbreak";
    {
        let mut db = app.db.lock().await;
        db.record(agent_operator::store::Activity::Delivery(None, state));
        db.observe("root", Event::ConfirmedLoss)?;
    }
    let held = app.db.lock().await;
    let text = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        api::metrics(axum::extract::State(app.clone())),
    )
    .await?
    .unwrap();
    drop(held);
    let format = Format::Text(TextFormat::Prometheus);
    let families = parse_payload(text.as_bytes(), format).collect::<Result<Vec<_>, _>>()?;
    assert!(text.contains("agent_operator_db_lock_wait_seconds_count 2\n"));
    assert!(text.contains("agent_operator_db_lock_hold_seconds_count 1\n"));
    for name in [
        "agent_operator_deliveries",
        "agent_operator_runs",
        "agent_operator_events_total",
        "agent_operator_reconcile_retries_total",
        "agent_operator_db_lock_acquisitions_total",
        "agent_operator_queue_depth",
    ] {
        assert!(
            families.iter().any(|f| f.name == name),
            "{name} absent from {text}"
        );
    }
    let family = families
        .iter()
        .find(|f| f.name == "agent_operator_deliveries")
        .unwrap();
    assert!(family
        .metric
        .iter()
        .flat_map(|m| &m.label)
        .any(|l| l.name == "state" && l.value == state));
    let broken = b"agent_operator_deliveries{{state=\"succeeded\"}} 6\n";
    assert!(parse_payload(broken, format).any(|f| f.is_err()));
    Ok(())
}

#[tokio::test]
async fn stale_archive_only_releases_pin_for_matching_completed_write() -> Result<()> {
    let (app, objects, _) = fixture().await;
    let mut r = app
        .create_run(
            "stale-archive",
            AgentRunSpec::new(Invocation::named("unknown".into(), "probe".into())),
        )
        .await?;
    let uid = r.uid().unwrap();
    r.metadata.resource_version = Some("1".into());
    r.status = Some(Status {
        phase: "Rejected".into(),
        ..Default::default()
    });
    let mut live = r.clone();
    live.metadata.resource_version = Some("2".into());
    let path = "agentruns/stale-archive";
    app.db.lock().await.connection().execute(
        "INSERT INTO live_pins(run,name) VALUES(?,?)",
        [uid.as_str(), "stale-archive"],
    )?;
    let pinned = || async {
        app.db
            .lock()
            .await
            .connection()
            .query_row(
                "SELECT count(*) FROM live_pins WHERE run=?",
                [&uid],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
    };
    let mut workers = reconcile::Workers::new();
    for stage in 0..3 {
        if stage == 1 {
            live.labels_mut().insert(ARCHIVED.into(), "true".into());
        }
        if stage == 2 {
            live.metadata.finalizers = None;
            live.metadata.uid = Some(Uuid::new_v4().to_string());
        }
        objects.lock().await.insert(path.into(), json!(live));
        let err = app.run(&r, &[], &mut workers, &[]).await.unwrap_err();
        assert!(crate::telemetry::conflict(
            err.downcast_ref::<kube::Error>().unwrap()
        ));
        assert_eq!(err.to_string(), "archive run");
        assert_eq!(pinned().await, 1);
        assert_eq!(objects.lock().await[path], json!(live));
    }
    live.metadata.uid = Some(uid.clone());
    objects.lock().await.insert(path.into(), json!(live));
    app.run(&r, &[], &mut workers, &[]).await?;
    assert_eq!(pinned().await, 0);
    assert!(app
        .inventory
        .reconciliation
        .metrics()
        .unwrap()
        .contains("agent_operator_duplicate_archives_total 1\n"));
    assert!(workers.is_empty());
    Ok(())
}

#[tokio::test]
async fn stale_status_counts_conflict_and_reconciles_the_next_watch_version() -> Result<()> {
    use kube::runtime::watcher::Event;
    let (app, objects, _) = fixture().await;
    let mut r = app
        .create_run(
            "versioned",
            AgentRunSpec::new(Invocation::named("unknown".into(), "probe".into())),
        )
        .await?;
    r.metadata.resource_version = Some("1".into());
    objects.lock().await.get_mut("agentruns/versioned").unwrap()["metadata"]["resourceVersion"] =
        json!("2");
    let mut controller = watch::Controller::default();
    let inventory = &app.inventory;
    inventory.agents(Event::Restarted(vec![]));
    inventory.runs(Event::Restarted(vec![r]));
    controller.step(&app, inventory).await;
    let newest = app.runs.get("versioned").await?;
    assert!(newest.status.is_none());
    inventory.runs(Event::Applied(newest));
    controller.step(&app, inventory).await;
    assert_eq!(
        app.runs
            .get("versioned")
            .await?
            .status
            .unwrap()
            .reason
            .as_deref(),
        Some("AwaitingAgent")
    );
    let metrics = inventory.reconciliation.metrics()?;
    assert!(metrics.contains("agent_operator_reconcile_retries_total{reason=\"conflict\"} 1\n"));
    assert!(metrics.contains("agent_operator_reconcile_retries_total{reason=\"error\"} 0\n"));
    assert!(controller.workers.is_empty());
    Ok(())
}

#[tokio::test]
async fn temporary_spawn_is_scoped_to_one_run() -> anyhow::Result<()> {
    let (app, _, _) = fixture().await;
    let parent = app
        .create_agent(
            "parent",
            Definition {
                instructions: "do work".into(),
                capabilities: vec!["delegate:2".into(), "message.send".into()],
                ..Default::default()
            },
            &app.root,
            &app.root,
        )
        .await?;
    let token = login(&mut *app.db.lock().await, &parent, "worker");
    let spawn = json!({"action":"spawn","temporary":true,"definition":{"instructions":"send one report","capabilities":["message.send"]},"tools":["agents.send_message"],"task":"report"});
    let mut unrestricted = spawn.clone();
    unrestricted.as_object_mut().unwrap().remove("tools");
    assert!(action(&app, &token, unrestricted).await.is_err());
    for (field, value) in [
        ("snapshot", json!(true)),
        ("documents", json!({"note.md":"private"})),
        ("paths", json!([])),
        ("temporary", json!("true")),
    ] {
        let mut invalid = spawn.clone();
        invalid[field] = value;
        assert!(action(&app, &token, invalid).await.is_err());
    }
    let mut recursive = spawn.clone();
    recursive["definition"]["capabilities"] = json!(["delegate:1"]);
    assert!(action(&app, &token, recursive).await.is_err());
    let helper = action(&app, &token, spawn).await?;
    let sibling = action(
        &app,
        &token,
        json!({"action":"create_agent","definition":{"instructions":"keep"}}),
    )
    .await?;
    let agents = app.agents.list(&Default::default()).await?.items;
    let child = agents.iter().find(|a| a.id() == helper["agent"]).unwrap();
    let neighbor = agents.iter().find(|a| a.id() == sibling["agent"]).unwrap();
    let mut run = app
        .runs
        .list(&Default::default())
        .await?
        .items
        .pop()
        .unwrap();
    assert_eq!(
        run.spec.invocation.tools,
        Some(vec!["agents.send_message".to_string()])
    );
    assert_eq!(run.spec.invocation.agent_uid, child.uid());
    assert!(app.submit("second", run.spec.clone(), child).await.is_err());
    use kube::runtime::watcher::Event::Applied;
    app.inventory.agents(Applied(child.clone()));
    app.inventory.runs(Applied(run.clone()));
    assert_eq!(app.inventory.temporary_children(&parent.id()), 1);
    assert_eq!(app.inventory.temporary_children(&app.root), 0);
    let orphan = app
        .create_labeled_agent(
            "orphan",
            Definition {
                instructions: "interrupted".into(),
                ..Default::default()
            },
            &app.root,
            &app.root,
            None,
            Some(reconcile::Origin::Temporary(
                "temporary-0123456789abcdef0123456789abcdef",
                "root",
            )),
        )
        .await?;
    app.reconcile_agent(&orphan, &[], &[], &[]).await?;
    assert!(app.agents.get_opt("orphan").await?.is_none());
    run.status.as_mut().unwrap().phase = "Failed".into();
    app.inventory.runs(Applied(run.clone()));
    assert_eq!(app.inventory.temporary_children(&parent.id()), 0);
    app.run(&run, &agents, &mut reconcile::Workers::new(), &[])
        .await?;
    assert!(app.agents.get_opt(&child.name_any()).await?.is_none());
    assert_eq!(
        app.agents.get(&neighbor.name_any()).await?.uid(),
        neighbor.uid()
    );
    assert_eq!(app.agents.get(ROOT).await?.id(), app.root);
    Ok(())
}

#[tokio::test]
async fn descendant_memory_reads_and_clones_follow_live_owners() -> Result<()> {
    let (app, objects, root) = fixture().await;
    let def = |caps: &[&str]| Definition {
        instructions: "test".into(),
        capabilities: caps.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    };
    let manager = app
        .create_agent(
            "manager",
            def(&[
                "delegate:2",
                "memory.readDescendants",
                "memory.cloneDescendants",
            ]),
            &app.root,
            &app.root,
        )
        .await?;
    let child = app
        .create_agent(
            "child",
            def(&["memory.readDescendants"]),
            &manager.id(),
            &manager.id(),
        )
        .await?;
    let leaf = app
        .create_agent("leaf", def(&[]), &child.id(), &child.id())
        .await?;
    let neighbor = app
        .create_agent(
            "neighbor",
            def(&["memory.cloneDescendants", "delegate:1"]),
            &app.root,
            &app.root,
        )
        .await?;
    let mgr = login(&mut *app.db.lock().await, &manager, "manager-run");
    let reader = login(&mut *app.db.lock().await, &child, "reader-run");
    let other = login(&mut *app.db.lock().await, &neighbor, "neighbor-run");
    let path = app
        .directory
        ._temp
        .as_ref()
        .unwrap()
        .path()
        .join(hash(&leaf.id()));
    let revision = {
        let repo = git2::Repository::init_bare(path)?;
        let mut builder = repo.treebuilder(None)?;
        builder.insert("MEMORY.md", repo.blob(b"independent")?, 0o100644)?;
        let tree = repo.find_tree(builder.write()?)?;
        let sig = git2::Signature::now("test", "test@example.org")?;
        let id = repo.commit(Some("refs/heads/main"), &sig, &sig, "initial", &tree, &[])?;
        id.to_string()
    };
    let read = json!({"action":"read_agent_memory","target":leaf.id()});
    let clone = json!({"action":"create_agent","definition":{"instructions":"assist"},"memory":{"source":leaf.id(),"revision":revision,"paths":["MEMORY.md"]}});
    for token in [&mgr, &root, &reader] {
        let view = action(&app, token, read.clone()).await?;
        assert_eq!(view["revision"], revision);
        assert_eq!(view["documents"]["MEMORY.md"], "independent");
    }
    assert!(action(&app, &other, read.clone()).await.is_err());
    assert!(action(&app, &other, clone.clone()).await.is_err());
    assert!(action(&app, &reader, clone.clone()).await.is_err());
    let made = action(&app, &mgr, clone.clone()).await?;
    assert_eq!(made["memory"]["revision"], revision);
    let copied = app
        .agents
        .list(&Default::default())
        .await?
        .items
        .into_iter()
        .find(|x| x.id() == made["agent"])
        .unwrap();
    assert_eq!(copied.spec.owner, Some(manager.id()));
    assert!(copied.caps()?.is_empty());
    let token = login(&mut *app.db.lock().await, &copied, "copy-run");
    assert_eq!(
        action(&app, &token, json!({"action":"seed"})).await?,
        json!({"MEMORY.md":"independent"})
    );
    objects.lock().await.get_mut("agents/leaf").unwrap()["spec"]["owner"] = json!(neighbor.id());
    assert!(action(&app, &mgr, read.clone()).await.is_err());
    assert!(action(&app, &mgr, clone.clone()).await.is_err());
    assert!(action(&app, &other, read).await.is_err());
    assert!(action(&app, &other, clone).await.is_ok());
    Ok(())
}

#[tokio::test]
async fn explicit_sleep_policy_overrides_runtime_mode() -> Result<()> {
    let (app, _, _) = fixture().await;
    let mut agent = app.agents.get(ROOT).await?;
    for (mode, policy, persistent) in [
        ("OnDemand", "Never", true),
        ("Persistent", "Inactive", false),
        ("Persistent", "Disconnected", false),
    ] {
        agent.spec.runtime = Some(serde_json::from_value(
            json!({"mode":mode, "sleepPolicy":policy}),
        )?);
        assert_eq!(agent.persistent(), persistent);
    }
    Ok(())
}

async fn connected_chat() -> Result<(App, Agent, String, String)> {
    let (app, _, _) = fixture().await;
    let mut agent = app
        .create_agent(
            "awake",
            Definition {
                instructions: "chat".into(),
                ..Default::default()
            },
            &app.root,
            &app.root,
        )
        .await?;
    agent.spec.runtime = Some(RuntimePolicy {
        mode: Mode::Persistent,
        ..Default::default()
    });
    app.reconcile_agent(&agent, &[], &[], &[]).await?;
    let resident = app
        .runs
        .list(&Default::default())
        .await?
        .items
        .pop()
        .unwrap();
    let host = resident.uid().unwrap();
    let agent_id = agent.id();
    let token = format!("rt1.{}", hash("hosted"));
    app.leases.update(
        &agent_id,
        leases::Deadlines {
            idle_seconds: None,
            active: i64::MAX,
            warm: i64::MAX,
        },
    );
    {
        let mut store = app.db.lock().await;
        login(&mut store, &agent, &host);
        let c = store.connection();
        c.execute(
            "INSERT INTO workloads(run,sandbox,process) VALUES(?,'sandbox','proc')",
            [&host],
        )?;
        c.execute(
            "INSERT INTO runtime_sessions(run,digest,launch,claimed) VALUES(?,?,?,1)",
            rusqlite::params![
                host,
                hash(&token),
                json!({"persistent":true,"agent":agent_id,"run":host}).to_string()
            ],
        )?;
    }
    Ok((app, agent, host, token))
}

#[tokio::test]
async fn schedule_runs_in_connected_resident_with_independent_receipts() -> Result<()> {
    let (app, agent, host, token) = connected_chat().await?;
    let agent_id = agent.id();
    let request = |op: &str| json!({"op":op,"agent":agent_id,"run":host,"sandbox":"sandbox","process":"proc","schedules":true});
    artifacts::initial_response(&app, &token, &request("events")).await?;
    let mut workers = reconcile::Workers::new();
    let agents = std::slice::from_ref(&agent);
    for index in [4, 0, 1, 2, 3] {
        let mut spec = AgentRunSpec::new(Invocation::named(agent_id.clone(), "scheduled".into()));
        spec.schedule_uid = Some("cron".into());
        spec.invocation.tools = Some(vec!["memory.memory_read".into()]);
        let job = app
            .submit(&format!("scheduled-{index}"), spec, &agent)
            .await?;
        let uid = job.uid().unwrap();
        app.run(&job, agents, &mut workers, &[]).await?;
        assert!(workers.is_empty());
        {
            let mut db = app.db.lock().await;
            assert!(hosted::occupied(&db, &host)?);
            assert_eq!(
                artifacts::session(&db, &token, &request("events"))?["id"],
                uid
            );
            let mut claim = request("claim");
            claim["id"] = json!(uid);
            let mut wrong = claim.clone();
            wrong["process"] = json!("another");
            assert!(artifacts::session(&db, &token, &wrong).is_err());
            if index == 4 {
                db.cancel(
                    agent_operator::store::Session {
                        agent: &app.root,
                        run: "root",
                    },
                    &uid,
                )?;
                assert_eq!(
                    hosted::reconcile(&mut db, &uid, false)?,
                    Some(Phase::Done(Outcome::Cancelled))
                );
                assert!(!hosted::occupied(&db, &host)?);
                assert_eq!(artifacts::session(&db, &token, &claim)?["cancel"], true);
                assert_eq!(db.phase(&host)?, Phase::Running);
                continue;
            }
            let item = artifacts::session(&db, &token, &claim)?;
            assert_eq!(item["invocation"]["tools"], json!(["memory.memory_read"]));
            assert_eq!(item["invocation"]["task"], "scheduled");
            assert!(artifacts::session(&db, &token, &claim).is_err());
            assert_eq!(db.phase(&uid)?, Phase::Running);
            assert_eq!(db.phase(&host)?, Phase::Running);
            if index == 3 {
                db.observe(&host, Event::ConfirmedLoss)?;
            } else {
                if index == 2 {
                    db.cancel(
                        agent_operator::store::Session {
                            agent: &app.root,
                            run: "root",
                        },
                        &uid,
                    )?;
                    hosted::reconcile(&mut db, &uid, false)?;
                    assert_eq!(
                        artifacts::session(&db, &token, &request("events"))?["id"],
                        uid
                    );
                    assert_eq!(artifacts::session(&db, &token, &claim)?["cancel"], true);
                    assert!(hosted::occupied(&db, &host)?);
                }
                let mut result = request("result");
                result["id"] = json!(uid);
                result["success"] = json!(index == 0);
                result["answer"] = json!("task answer");
                artifacts::session(&db, &token, &result)?;
                artifacts::session(&db, &token, &result)?;
                result["answer"] = json!("changed");
                assert!(artifacts::session(&db, &token, &result).is_err());
            }
        }
        app.run(&job, agents, &mut workers, &[]).await?;
        assert!(workers.is_empty());
        let db = app.db.lock().await;
        assert!(!hosted::occupied(&db, &host)?);
        assert_eq!(
            db.phase(&uid)?,
            Phase::Done(
                [
                    Outcome::Succeeded,
                    Outcome::Failed,
                    Outcome::Cancelled,
                    Outcome::Lost
                ][index]
            )
        );
        if index < 3 {
            let mut replay = request("result");
            replay["id"] = json!(uid);
            replay["success"] = json!(index == 0);
            replay["answer"] = json!("task answer");
            artifacts::session(&db, &token, &replay)?;
            assert_eq!(db.phase(&host)?, Phase::Running);
        }
    }
    Ok(())
}

#[tokio::test]
async fn overlapping_schedule_ticks_queue_while_chat_stays_connected() -> Result<()> {
    use axum::{extract::State, http::HeaderMap, Json};
    use futures_util::StreamExt;
    let (app, agent, host, token) = connected_chat().await?;
    let agents = std::slice::from_ref(&agent);
    let mut workers = reconcile::Workers::new();
    let request = |op: &str| json!({"op":op,"agent":agent.id(),"run":host,"sandbox":"sandbox","process":"proc","schedules":true});
    let subscribe = || {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", format!("Bearer {token}").parse().unwrap());
        artifacts::endpoint(State(app.clone()), headers, Json(request("events")))
    };
    let tick = |name: &str, tool: &str| {
        let mut s = AgentSchedule::new(
            name,
            serde_json::from_value(json!({
                "owner":app.root,"creator":app.root,"cron":"* * * * *","timezone":"UTC",
                "invocation":{"agentUid":agent.id(),"taskName":name,"task":name,"tools":[tool]}
            }))
            .unwrap(),
        );
        s.metadata.finalizers = Some(vec![FINAL.into()]);
        let app = &app;
        async move {
            let s = app.schedules.create(&Default::default(), &s).await?;
            let minute = 1800000000;
            app.schedule(&s, agents, minute).await?;
            let name = key("tick-", &format!("{}/{minute}", s.uid().unwrap()));
            Ok::<_, anyhow::Error>(app.runs.get(&name).await?)
        }
    };
    let mut next = subscribe().await.into_body().into_data_stream();
    let mut ids = vec![];
    let mut queued = None;
    for (name, tool) in [
        ("daily", "memory.memory_read"),
        ("weekly", "memory.memory_append"),
    ] {
        let job = match queued.take() {
            None => tick(name, tool).await?,
            Some(job) => job,
        };
        let uid = job.uid().unwrap();
        assert!(!ids.contains(&uid));
        ids.push(uid.clone());
        app.run(&job, agents, &mut workers, &[]).await?;
        let frame = tokio::time::timeout(std::time::Duration::from_secs(2), next.next())
            .await?
            .unwrap()?;
        assert_eq!(std::str::from_utf8(&frame)?.trim(), format!("data: {uid}"));
        let mut claim = request("claim");
        claim["id"] = json!(uid);
        let got = artifacts::initial_response(&app, &token, &claim).await?;
        assert_eq!(got["invocation"]["tools"], json!([tool]));
        assert_eq!(got["invocation"]["taskName"], name);
        assert_eq!(got["run"], host);
        next = subscribe().await.into_body().into_data_stream();
        if name == "daily" {
            let second = tick("weekly", "memory.memory_append").await?;
            app.run(&second, agents, &mut workers, &[]).await?;
            let second = app.runs.get(&second.name_any()).await?;
            assert_eq!(second.status.as_ref().unwrap().phase, "Queued");
            let db = app.db.lock().await;
            assert_eq!(queue::depth(&db, &agent.id())?, 1);
            assert!(artifacts::session(&db, &token, &request("events"))?["id"].is_null());
            let mut early = request("claim");
            early["id"] = json!(second.uid());
            assert!(artifacts::session(&db, &token, &early).is_err());
            queued = Some(second);
        }
        {
            let db = app.db.lock().await;
            assert_eq!(db.phase(&host)?, Phase::Running);
            assert_eq!(db.phase(&uid)?, Phase::Running);
            assert!(hosted::occupied(&db, &host)?);
        }
        let mut result = request("result");
        result["id"] = json!(uid);
        result["success"] = json!(true);
        artifacts::initial_response(&app, &token, &result).await?;
        app.run(&job, agents, &mut workers, &[]).await?;
        let db = app.db.lock().await;
        assert_eq!(db.phase(&uid)?, Phase::Done(Outcome::Succeeded));
        assert_eq!(db.phase(&host)?, Phase::Running);
        assert!(!hosted::occupied(&db, &host)?);
        assert!(workers.is_empty());
    }
    assert_eq!(queue::depth(&*app.db.lock().await, &agent.id())?, 0);
    Ok(())
}

#[tokio::test]
async fn heartbeats_preserve_idle_and_expiry_clears_readiness_until_fresh_report() -> Result<()> {
    let (app, agent, run, token) = connected_chat().await?;
    let db = app.db.lock().await;
    let c = db.connection();
    let mut report = json!({"op":"status","run":run,"agent":agent.id(),"sandbox":"sandbox","process":"proc","activity":"Busy","readyServices":[]});
    // No activity-based policy or reported services are required.
    artifacts::session(&db, &token, &report)?;
    let mut status = Status::default();
    snapshot::project(c, &run, reconcile::now(), &mut status)?;
    assert_eq!(status.activity.as_deref(), Some("Busy"));
    let config = json!({"reportedServices":["app"],"sleepPolicy":"Inactive","idleSeconds":300});
    report["activity"] = json!("Idle");
    report["readyServices"] = json!(["app"]);
    for at in [1000, 1060, 1120, 1180, 1240] {
        snapshot::record(c, &config, &report, at)?;
    }
    assert!(!runtime::inactive(&db, &run, 1299)?);
    assert!(runtime::inactive(&db, &run, 1300)?);
    snapshot::project(c, &run, 1419, &mut status)?;
    assert_eq!(status.ready_services, Some(vec!["app".to_owned()]));
    assert!(snapshot::fresh(status.last_reported_at.as_deref(), 1419));
    assert!(!snapshot::fresh(status.last_reported_at.as_deref(), 1420));
    snapshot::project(c, &run, 1420, &mut status)?;
    assert_eq!(status.activity.as_deref(), Some("Unknown"));
    assert_eq!(status.ready_services, Some(vec![]));
    assert!(status.last_reported_at.is_some());
    assert!(!runtime::inactive(&db, &run, 1420)?);
    snapshot::record(c, &config, &report, 1421)?;
    snapshot::project(c, &run, 1421, &mut status)?;
    assert_eq!(status.activity.as_deref(), Some("Idle"));
    assert_eq!(status.ready_services, Some(vec!["app".to_owned()]));
    assert!(!runtime::inactive(&db, &run, 1421)?);
    Ok(())
}

#[tokio::test]
async fn resident_snapshot_reaches_run_status_expires_and_recovers() -> Result<()> {
    let (app, agent, run, token) = connected_chat().await?;
    let mut resident = app
        .runs
        .list(&Default::default())
        .await?
        .items
        .pop()
        .unwrap();
    let mut workers = reconcile::Workers::new();
    workers.insert(run.clone(), tokio::spawn(std::future::pending()));
    app.db.lock().await.connection().execute(
        "UPDATE runtime_sessions SET launch=json_set(launch,'$.reportedServices',json_array('app')) WHERE run=?",
        [&run],
    )?;
    let mut snapshot = json!({"op":"status","run":run,"agent":agent.id(),"sandbox":"sandbox",
                            "process":"proc","activity":"Busy","readyServices":["app"]});
    let mut last = None;
    for stage in ["initial", "report", "expire", "recover"] {
        if stage == "expire" {
            app.db.lock().await.connection().execute(
                "UPDATE runtime_status SET expires=unixepoch()-1, reported=unixepoch()-181 WHERE run=?",[&run])?;
        } else if stage != "initial" {
            if stage == "recover" {
                snapshot["activity"] = json!("Idle");
            }
            artifacts::initial_response(&app, &token, &snapshot).await?;
        }
        app.run(&resident, std::slice::from_ref(&agent), &mut workers, &[])
            .await?;
        resident = app.runs.get(&resident.name_any()).await?;
        let status = resident.status.as_ref().unwrap();
        assert_eq!(status.phase, "Running");
        assert_eq!(status.last_reported_at.is_some(), stage != "initial");
        if matches!(stage, "initial" | "expire") {
            assert_eq!(status.activity.as_deref(), Some("Unknown"));
            assert_eq!(status.ready_services, Some(vec![]));
        } else {
            assert_eq!(status.activity.as_deref(), snapshot["activity"].as_str());
            assert_eq!(status.ready_services, Some(vec!["app".to_owned()]));
            assert!(snapshot::fresh(
                status.last_reported_at.as_deref(),
                reconcile::now()
            ));
        }
        if stage == "recover" {
            assert_ne!(status.last_reported_at, last);
        }
        last = status.last_reported_at.clone();
    }
    workers.remove(&run).unwrap().abort();
    Ok(())
}
