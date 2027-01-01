//! A physical sandbox attempt is disposable until the authenticated launch
//! transaction commits. Never let an old attempt claim a replacement's session.
use super::*;
use k8s_openapi::api::core::v1::Pod;
use rusqlite::OptionalExtension;

pub(super) fn started(pod: &Pod, sandbox: &str) -> Option<String> {
    let status = pod.status.as_ref()?;
    if pod.metadata.deletion_timestamp.is_some()
        || pod.labels().get("openshell.ai/boundary-pair")?.as_str() != sandbox
        || status.phase.as_deref() != Some("Running")
        || !status.container_statuses.as_ref()?.iter().any(|c| {
            c.name == "agent"
                && c.started == Some(true)
                && c.state.as_ref().is_some_and(|st| st.running.is_some())
        })
    {
        return None;
    }
    pod.uid()
}

pub(crate) static BOUND: std::sync::LazyLock<tokio::sync::broadcast::Sender<String>> =
    std::sync::LazyLock::new(|| tokio::sync::broadcast::channel(256).0);

pub(crate) fn bind(
    db: &Store,
    run: &str,
    attempt: &str,
    sandbox: &str,
    process: &str,
    pod: &str,
) -> Result<()> {
    artifacts::instance(sandbox, process)?;
    let tx = db.connection().unchecked_transaction()?;
    ensure!(tx.execute("UPDATE bootstrap SET pod=?1 WHERE run=?2 AND attempt=?3 AND (pod IS NULL OR pod=?1)
        AND deadline>unixepoch() AND EXISTS(SELECT 1 FROM runs WHERE uid=?2 AND phase='provisioning')",
        params![pod,run,attempt])?==1,"stale launch attempt");
    ensure!(
        tx.execute(
            "UPDATE workloads SET sandbox=?1,process=?2 WHERE run=?3 AND lost=0
        AND (sandbox IS NULL OR sandbox=?1) AND (process IS NULL OR process=?2)",
            params![sandbox, process, run]
        )? == 1,
        "workload instance changed"
    );
    tx.commit()?;
    // A waiting launch must read the committed binding and recheck its attempt.
    let _ = BOUND.send(run.to_owned());
    Ok(())
}

pub(crate) async fn provision(app: &App, r: &AgentRun, a: &Agent) -> Result<i64> {
    let uid = r.uid().context("run uid")?;
    let now = crate::reconcile::now();
    // The work queue carries a phase snapshot. A launch can commit before
    // this worker is polled, deleting bootstrap while marking the run live.
    // Read both under the same lock. Absence alone cannot authorize cleanup.
    let pending: Option<(String, i64)> = {
        let db = app.db.lock().await;
        if db.phase(&uid)? != Phase::Provisioning {
            return Ok(now);
        }
        db.connection()
            .query_row(
                "SELECT attempt,deadline FROM bootstrap WHERE run=?",
                [&uid],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
    };
    let Some((attempt, deadline)) = pending else {
        start(app, r, a).await?;
        return Ok(crate::reconcile::now());
    };
    ensure!(now < deadline, "launch deadline elapsed");
    let name = sandbox(&a.workload());
    let ws = std::env::var("WORKSPACE")?;
    let key = format!("{ws}--{name}");
    // An inventory outage does not justify replacing an unclaimed process.
    let row = match pairs::lookup(app, &name).await {
        Ok(Some(row)) => row,
        Ok(None) => anyhow::bail!("unclaimed sandbox absent"),
        Err(e) => {
            eprintln!("bootstrap inventory {uid}: {e:#}");
            return Ok(deadline.min(crate::reconcile::now() + 2));
        }
    };
    ensure!(
        row["labels"][RUN] == uid
            && row["labels"]["agents.grove/agent"] == a.id()
            && row["labels"][ATTEMPT] == attempt,
        "wrong bootstrap identity"
    );
    if !matches!(
        row["phase"].as_str(),
        Some("Stopped" | "Error" | "Completed")
    ) {
        if let Err(e) = pairs::provision(app, &row).await {
            eprintln!("tools admission {uid}: {e:#}");
            return Ok(deadline.min(crate::reconcile::now() + 1));
        }
    }
    match row["phase"].as_str() {
        Some("Ready") => (),
        Some("Stopped" | "Error" | "Completed") => anyhow::bail!("workload exited before launch"),
        _ => return Ok(deadline),
    }
    let Some(process) = row["main_process_instance_id"]
        .as_str()
        .filter(|v| !v.is_empty())
    else {
        return Ok(deadline);
    };
    let sandbox = row["id"].as_str().context("sandbox id")?;
    let pods: Api<Pod> = Api::default_namespaced(app.client.clone());
    let pod = match pods.get_opt(&key).await {
        Ok(Some(pod)) => pod,
        Ok(None) => return Ok(deadline),
        Err(e) => {
            eprintln!("bootstrap pod {uid}: {e}");
            return Ok(deadline.min(crate::reconcile::now() + 2));
        }
    };
    let Some(pod_uid) = started(&pod, sandbox) else {
        return Ok(deadline);
    };
    let cfg = a.settings()?;
    if cfg["pool"].is_object() {
        check_filesystem(&row["policy"], &filesystem_policy(&cfg, "policy"))?;
        handoff::verify_home(app, &cfg, a, &uid, &row, &pod).await?;
    }
    bind(
        &*app.db.lock().await,
        &uid,
        &attempt,
        sandbox,
        process,
        &pod_uid,
    )?;
    Ok(deadline)
}

#[test]
fn pod_must_be_started_and_belong_to_the_same_sandbox() {
    let mut pod:Pod=serde_json::from_value(json!({
        "metadata":{"uid":"p","labels":{"openshell.ai/boundary-pair":"s"}},
        "status":{"phase":"Pending","containerStatuses":[{"name":"agent","image":"test","imageID":"id","restartCount":0,"ready":false,"started":false,"state":{"running":{}}}]}
    })).unwrap();
    assert_eq!(started(&pod, "s"), None);
    pod.status.as_mut().unwrap().phase = Some("Running".into());
    assert_eq!(started(&pod, "s"), None);
    pod.status
        .as_mut()
        .unwrap()
        .container_statuses
        .as_mut()
        .unwrap()[0]
        .started = Some(true);
    assert_eq!(started(&pod, "wrong"), None);
    assert_eq!(started(&pod, "s").as_deref(), Some("p"));
}
