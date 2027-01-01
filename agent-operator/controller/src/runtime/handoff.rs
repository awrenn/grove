//! A handoff does not claim launch. The application still has to present the
//! same launch-scoped provider after the launcher replaces itself.
use super::*;
use crate::workload::{PUBLIC, TOKEN};
use k8s_openapi::api::core::v1::Pod;
pub(super) const BINARY: &str = "/opt/grove-init";
pub(super) fn enabled(cfg: &Value) -> bool {
    cfg["pool"]["bootstrap"] == true
}

fn mounted(pod: &Pod, claim: &str, uid: &str, launcher: bool) -> Result<()> {
    let spec = pod.spec.as_ref().context("missing pod spec")?;
    let agent = spec
        .containers
        .iter()
        .find(|c| c.name == "agent")
        .context("agent container")?;
    let security = agent
        .security_context
        .as_ref()
        .context("missing workload security context")?;
    ensure!(
        security.run_as_user == Some(pool::OWNER.0.into())
            && security.run_as_group == Some(pool::OWNER.1.into())
            && security.run_as_non_root == Some(true)
            && security.privileged != Some(true)
            && security.allow_privilege_escalation == Some(false)
            && security.capabilities.as_ref().is_some_and(|caps| caps
                .add
                .as_ref()
                .is_none_or(Vec::is_empty)
                && caps
                    .drop
                    .as_ref()
                    .is_some_and(|list| list.iter().any(|cap| cap == "ALL"))),
        "unexpected pooled workload identity or capabilities"
    );
    let volumes = spec.volumes.as_deref().unwrap_or_default();
    let shard_mount = |name: &str| {
        volumes.iter().any(|v| {
            v.name == name
                && v.persistent_volume_claim.as_ref().is_some_and(|p| {
                    p.claim_name == claim || p.claim_name.starts_with("grove-homes-")
                })
        })
    };
    for other in spec
        .containers
        .iter()
        .filter(|c| c.name != "agent")
        .chain(spec.init_containers.iter().flatten())
    {
        ensure!(
            !other
                .volume_mounts
                .iter()
                .flatten()
                .any(|m| shard_mount(&m.name)),
            "unexpected shard mount outside agent"
        );
    }
    let mounts = agent.volume_mounts.as_deref().unwrap_or_default();
    let root = pool::path(uid)?;
    let mut expected = vec![
        ("/sandbox/data", format!("{root}/private"), false),
        ("/sandbox/data/memory", format!("{root}/memory"), true),
    ];
    if launcher {
        expected.push((BINARY, "bootstrap/grove-init".to_owned(), true));
    }
    ensure!(
        mounts.iter().filter(|m| shard_mount(&m.name)).count() == expected.len(),
        "unexpected shard exposure"
    );
    for (path, sub, ro) in expected {
        ensure!(
            mounts.iter().any(|m| m.mount_path == path
                && m.read_only.unwrap_or(false) == ro
                && m.sub_path.as_ref() == Some(&sub)
                && m.sub_path_expr.is_none()
                && volumes.iter().any(|v| v.name == m.name
                    && v.persistent_volume_claim
                        .as_ref()
                        .is_some_and(|p| p.claim_name == claim))),
            "wrong pooled mount at {path}"
        );
    }
    Ok(())
}

pub(super) async fn verify_home(
    app: &App,
    cfg: &Value,
    a: &Agent,
    run: &str,
    row: &Value,
    pod: &Pod,
) -> Result<()> {
    let (index, pvc, uid): (u64, String, String) = app.db.lock().await.connection().query_row(
        "SELECT shard,pvc_uid,home_uid FROM home_shards WHERE agent=?",
        [a.id()],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let labels = &row["labels"];
    ensure!(
        labels[pool::SHARD].as_str() == Some(index.to_string().as_str())
            && labels[pool::VOLUME] == pvc
            && labels["agents.grove/home-uid"] == uid,
        "wrong launch storage"
    );
    mounted(pod, &pool::claim(index), &uid, enabled(cfg))?;
    let obj = pool::homes(app.client.clone(), cfg)
        .get(&format!("task-{}-home", a.workload()))
        .await?;
    ensure!(
        obj.metadata.deletion_timestamp.is_none()
            && obj.uid().as_ref() == Some(&uid)
            && obj.data["spec"]["agent"] == a.id()
            && obj.data["spec"]["volume"] == pvc
            && obj.data["spec"]["shard"] == index
            && obj
                .annotations()
                .get("agents.grove/run")
                .map(String::as_str)
                == Some(run)
            && obj.annotations().get("agents.grove/prepared") == Some(&format!("{uid}/{pvc}"))
            && pool::volume(app.client.clone(), cfg, index).await? == pvc,
        "stale launch storage"
    );
    Ok(())
}

pub(crate) fn resolve(db: &Store, token: &str, body: &Value) -> Result<Option<Value>> {
    ensure!(
        token.starts_with("rt1.") && token.len() == 68,
        "wrong provider"
    );
    let agent = plan::field(body, "agent")?;
    let run = plan::field(body, "run")?;
    let attempt = plan::field(body, "attempt")?;
    let (bound, settings): (bool, String) = db.connection().query_row(
        "SELECT b.pod IS NOT NULL AND w.sandbox IS NOT NULL AND w.process IS NOT NULL,h.settings
        FROM bootstrap b JOIN runs r ON r.uid=b.run JOIN workloads w ON w.run=r.uid
        JOIN runtime_sessions s ON s.run=r.uid JOIN launcher_settings h ON h.run=r.uid
        JOIN runtime t ON t.run=r.uid
        WHERE b.run=? AND r.agent=? AND b.attempt=? AND s.digest=?
        AND s.claimed=0 AND w.lost=0 AND r.phase='provisioning'
        AND b.deadline>unixepoch() AND t.expires>unixepoch()",
        params![run, agent, attempt, hash(token)],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if !bound {
        return Ok(None);
    }
    let settings: Value = serde_json::from_str(&settings)?;
    let env = Group::load(db.connection(), agent, run)?
        .environment(Member::Agent)
        .into_iter()
        .collect::<std::collections::BTreeMap<_, _>>();
    Ok(Some(
        json!({"agent":agent,"run":run,"member":"agent","attempt":attempt,
        "settings":settings,"public_key":env[PUBLIC],"workload_token":env[TOKEN]}),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_the_pinned_home_is_mounted() -> Result<()> {
        let uid = Uuid::new_v4().to_string();
        let claim = "grove-homes-0";
        let root = pool::path(&uid)?;
        let mut pod: Pod = serde_json::from_value(json!({"metadata":{},"spec":{
            "volumes":[{"name":"home","persistentVolumeClaim":{"claimName":claim}}],
            "containers":[{"name":"agent","securityContext":{"runAsUser":10001,"runAsGroup":10001,
                "runAsNonRoot":true,"allowPrivilegeEscalation":false,"capabilities":{"drop":["ALL"]}},
                "volumeMounts":[
                {"name":"home","mountPath":"/sandbox/data","subPath":format!("{root}/private")},
                {"name":"home","mountPath":"/sandbox/data/memory","readOnly":true,"subPath":format!("{root}/memory")},
                {"name":"home","mountPath":BINARY,"readOnly":true,"subPath":"bootstrap/grove-init"}
            ]}]
        }}))?;
        mounted(&pod, claim, &uid, true)?;
        let mut altered = pod.clone();
        let agent = &mut altered.spec.as_mut().unwrap().containers[0];
        agent.security_context.as_mut().unwrap().run_as_user = Some(0);
        assert!(mounted(&altered, claim, &uid, true).is_err());
        let mut altered = pod.clone();
        altered
            .spec
            .as_mut()
            .unwrap()
            .containers
            .push(serde_json::from_value(json!({
                "name":"unexpected","volumeMounts":[{"name":"home","mountPath":"/other"}]
            }))?);
        assert!(mounted(&altered, claim, &uid, true).is_err());
        let mut cold = pod.clone();
        cold.spec.as_mut().unwrap().containers[0]
            .volume_mounts
            .as_mut()
            .unwrap()
            .pop();
        mounted(&cold, claim, &uid, false)?;
        assert!(mounted(&cold, claim, &uid, true).is_err());
        assert!(mounted(&pod, "grove-homes-1", &uid, true).is_err());
        assert!(mounted(&pod, claim, &Uuid::new_v4().to_string(), true).is_err());
        let mounts = pod.spec.as_mut().unwrap().containers[0]
            .volume_mounts
            .as_mut()
            .unwrap();
        mounts.push(serde_json::from_value(
            json!({"name":"home","mountPath":"/other"}),
        )?);
        assert!(mounted(&pod, claim, &uid, true).is_err());
        let mounts = pod.spec.as_mut().unwrap().containers[0]
            .volume_mounts
            .as_mut()
            .unwrap();
        mounts.pop();
        mounts[1].read_only = None;
        assert!(mounted(&pod, claim, &uid, true).is_err());
        Ok(())
    }
    async fn setup() -> Result<(App, Value, String)> {
        let (app, _, _) = crate::tests::fixture().await;
        let agent = app.agents.get(ROOT).await?;
        let run = Uuid::new_v4().to_string();
        let attempt = Uuid::new_v4().to_string();
        let token = format!("rt1.{}", hash(&attempt));
        let body = json!({"op":"handoff","agent":agent.id(),"run":run,"attempt":attempt});
        {
            let mut store = app.db.lock().await;
            crate::tests::prepare(&mut store, &agent, &run);
            let db = store.connection();
            db.execute("INSERT INTO workloads(run) VALUES(?)", [&run])?;
            db.execute(
                "INSERT INTO runtime_sessions(run,digest,launch) VALUES(?,?,?)",
                params![
                    run,
                    hash(&token),
                    json!({"run":run,"agent":agent.id()}).to_string()
                ],
            )?;
            Group::admit(db, &agent.id(), &run)?;
            db.execute(
                "INSERT INTO bootstrap(run,attempt,deadline) VALUES(?,?,unixepoch()+300)",
                params![run, attempt],
            )?;
            db.execute("INSERT INTO launcher_settings(run,settings) VALUES(?,?)",params![run,json!({"task":"agent-task","uid":unsafe{libc::geteuid()},"gid":unsafe{libc::getegid()},"authority":"tools:4500","ports":{"app":4500},"direct":false,"servers":null}).to_string()])?;
        }
        Ok((app, body, token))
    }
    fn bind(db: &Store, body: &Value) -> Result<()> {
        bootstrap::bind(
            db,
            plan::field(body, "run")?,
            plan::field(body, "attempt")?,
            &Uuid::new_v4().to_string(),
            &Uuid::new_v4().to_string(),
            "physical-pod",
        )
    }
    #[tokio::test]
    async fn handoff_is_bound_to_one_unclaimed_attempt() -> Result<()> {
        let (app, body, token) = setup().await?;
        let db = app.db.lock().await;
        assert!(resolve(&db, &token, &body)?.is_none());
        bind(&db, &body)?;
        for key in ["run", "agent", "attempt"] {
            let mut stale = body.clone();
            stale[key] = json!(Uuid::new_v4().to_string());
            assert!(resolve(&db, &token, &stale).is_err());
        }
        assert!(resolve(&db, &format!("rt1.{}", hash("other")), &body).is_err());
        let out = resolve(&db, &token, &body)?.unwrap();
        assert_eq!(out["member"], "agent");
        assert_eq!(out["settings"]["task"], "agent-task");
        assert_eq!(db.phase(plan::field(&body, "run")?)?, Phase::Provisioning);
        artifacts::session(&db, &token, &json!({"op":"launch","run":body["run"]}))?;
        assert!(resolve(&db, &token, &body).is_err());
        Ok(())
    }
    #[tokio::test]
    #[ignore = "requires GROVE_INIT_TEST_BINARY and local loopback"]
    async fn static_agent_over_http() -> Result<()> {
        let (app, body, token) = setup().await?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/v1/runtime", listener.local_addr()?);
        let router = crate::api::router(app.clone());
        let server = tokio::spawn(async move { axum::serve(listener, router).await });
        let child=Command::new(std::env::var("GROVE_INIT_TEST_BINARY")?)
 .args(["agent",plan::field(&body,"agent")?,plan::field(&body,"run")?,plan::field(&body,"attempt")?,"--","/usr/bin/python3","-c",
 "import os,sys; e=os.environ; assert e['GROVE_WORKLOAD_TOKEN'] and e['GROVE_RUN_ID']==e['RUN_ID']; assert e['GROVE_SERVICE_PORT']=='4500' and e['MCP_AUTHORITY']=='tools:4500'; assert sys.argv[1]=='two words'; print(os.getpid())","two words"])
 .env_clear().env("GROVE_RUNTIME_URL",url).env("GROVE_RUNTIME_TOKEN",&token)
 .stdout(Stdio::piped()).kill_on_drop(true).spawn()?;
        let pid = child.id().unwrap();
        tokio::time::sleep(Duration::from_millis(250)).await;
        bind(&*app.db.lock().await, &body)?;
        let result = timeout(Duration::from_secs(12), child.wait_with_output()).await??;
        assert!(result.status.success());
        assert_eq!(String::from_utf8(result.stdout)?.trim(), pid.to_string());
        artifacts::initial_response(&app, &token, &json!({"op":"launch","run":body["run"]}))
            .await?;
        server.abort();
        Ok(())
    }
}
