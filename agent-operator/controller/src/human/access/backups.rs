//! Human control of a single agent's backup schedule. The deployment owns
//! storage and recipients, and the operator constructs every Kubernetes write.
use super::*;
use crate::backup::agent::{GroveAgentBackup, GroveAgentBackupSpec};
use kube::Api;

fn settings(
    req: &Value,
    agent: &Agent,
    claim: &str,
    prior: Option<&GroveAgentBackupSpec>,
) -> Result<GroveAgentBackupSpec> {
    let fields = req["settings"]
        .as_object()
        .context("expected backup settings")?;
    ensure!(!fields.is_empty(), "empty backup settings");
    let mut spec = match prior {
        Some(spec) => json!(spec),
        None => {
            json!({"agentRef":agent.name_any(),"agentUid":agent.id(),"destination":{"claimName":claim}})
        }
    };
    for (key, value) in fields {
        ensure!(
            matches!(
                key.as_str(),
                "schedule"
                    | "timezone"
                    | "consistencyPolicy"
                    | "retention"
                    | "strategy"
                    | "suspended"
            ),
            "unsupported backup setting"
        );
        if matches!(key.as_str(), "strategy" | "retention") {
            let object = value.as_object().context("expected an object")?;
            ensure!(!object.is_empty(), "empty backup setting");
            for (k, v) in object {
                ensure!(
                    matches!(
                        (key.as_str(), k.as_str()),
                        ("strategy", "mode" | "milestoneSchedule") | ("retention", "count")
                    ),
                    "unsupported backup field"
                );
                spec[key][k] = v.clone();
            }
        } else {
            spec[key] = value.clone();
        }
    }
    let spec: GroveAgentBackupSpec = serde_json::from_value(spec)?;
    ensure!(
        (1..=10000).contains(&spec.retention.count) && spec.timezone.len() <= 100,
        "invalid retention or timezone"
    );
    let minute = crate::reconcile::now().div_euclid(60) * 60;
    for cron in [&spec.schedule, &spec.strategy.milestone_schedule] {
        ensure!(cron.len() <= 128, "schedule too long");
        crate::resources::tick(cron, &spec.timezone, minute)?;
        crate::resources::next_tick(cron, &spec.timezone, minute)?;
    }
    Ok(spec)
}

fn response(b: &GroveAgentBackup) -> Value {
    json!({"name":b.name_any(),"uid":b.uid(),"spec":b.spec,"status":b.status})
}

pub(super) async fn manage(app: &App, agent: &Agent, op: &str, v: &Value) -> Result<Value> {
    let claim = app
        .backup_claim
        .as_deref()
        .context("agent backups disabled")?;
    let key = if v.get("backup").is_some() {
        checked_name(field(v, "backup")?)?.to_owned()
    } else {
        agent.name_any()
    };
    let api: Api<GroveAgentBackup> = Api::default_namespaced(app.client.clone());
    if op == "createBackup" {
        // Use the agent's name for the default schedule. Existing named schedules
        // can also be managed by specifying their resource name.
        ensure!(key == agent.name_any(), "use agent name for new backup");
        let desired = GroveAgentBackup::new(&key, settings(v, agent, claim, None)?);
        return Ok(response(
            &api.create(&PostParams::default(), &desired).await?,
        ));
    }
    let b = api.get(&key).await?;
    let pins = [
        b.spec.agent_uid.as_deref(),
        b.status.as_ref().and_then(|s| s.agent_uid.as_deref()),
    ];
    let id = agent.id();
    ensure!(
        b.metadata.deletion_timestamp.is_none()
            && b.spec.agent_ref == agent.name_any()
            && pins.contains(&Some(id.as_str()))
            && pins.into_iter().flatten().all(|pin| pin == id)
            && b.spec.destination.claim_name == claim,
        "backup unavailable"
    );
    if op == "getBackup" {
        return Ok(response(&b));
    }
    let uid = b.uid().context("missing backup UID")?;
    let version = b.resource_version().context("missing backup version")?;
    let change = match op {
        "updateBackup" => json!(settings(v, agent, claim, Some(&b.spec))?),
        "pauseBackup" | "resumeBackup" => json!({"suspended":op=="pauseBackup"}),
        "deleteBackup" => {
            ensure!(
                b.status.as_ref().is_none_or(|s| s.active_job.is_none()),
                "pause the schedule and wait for its Job to finish"
            );
            api.delete(
                &key,
                &DeleteParams {
                    preconditions: Some(Preconditions {
                        uid: Some(uid.clone()),
                        resource_version: Some(version),
                    }),
                    ..Default::default()
                },
            )
            .await?;
            return Ok(json!({"name":key,"uid":uid}));
        }
        _ => anyhow::bail!("unknown backup action"),
    };
    let patch = json!({"metadata":{"uid":uid,"resourceVersion":version},"spec":change});
    Ok(response(
        &api.patch(&key, &PatchParams::default(), &Patch::Merge(patch))
            .await?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::human::tests::{enroll, request};

    #[tokio::test]
    async fn scoped_backup_management_over_mtls() -> Result<()> {
        let (mut app, objects, _) = crate::tests::fixture().await;
        app.backup_claim = Some("approved".into());
        let (client, _) = enroll(app.db.lock().await.connection(), "alice")?;
        let a = app
            .create_agent(
                "editor",
                Definition {
                    instructions: "example".into(),
                    ..Default::default()
                },
                &app.root,
                &app.root,
            )
            .await?;
        let other = app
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
        objects.lock().await.get_mut("agents/editor").unwrap()["metadata"]["labels"] =
            json!({"team":"green"});
        let grant = |role: &str, labels: Value| -> Result<()> {
            app.policy.seed(vec![serde_json::from_value(json!({"metadata":{"name":"team","resourceVersion":"1"},"spec":{"users":["alice"]}}))?],
            vec![serde_json::from_value(json!({"metadata":{"name":"grant","resourceVersion":"1"},"spec":{"role":role,"subjects":[{"group":"team"}],"selector":{"matchLabels":labels}}}))?]);
            Ok(())
        };
        let call = |target: &Agent, op: &str, extra: Value| {
            let mut req =
                json!({"identity":"agent","action":op,"name":target.name_any(),"uid":target.id()});
            req.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            request(&app, client.clone(), req)
        };
        let spec = json!({"settings":{"schedule":"0 4 * * *","timezone":"Etc/UTC","retention":{"count":14}}});
        for role in ["user", "operator"] {
            grant(role, json!({}))?;
            assert!(call(&a, "createBackup", spec.clone()).await?["error"].is_string());
        }
        grant("backup-manager", json!({"team":"green"}))?;
        assert!(call(&other, "createBackup", spec.clone()).await?["error"].is_string());
        assert!(call(&a, "run", json!({"task":"hello"})).await?["error"].is_string());
        assert!(call(&a, "suspend", json!({})).await?["error"].is_string());
        assert_eq!(call(&a, "resolve", json!({})).await?["uid"], a.id());
        assert!(request(
            &app,
            client.clone(),
            json!({"name":"editor","uid":a.id(),"after":0,"body":"hello"})
        )
        .await
        .is_err());
        let created = call(&a, "createBackup", spec.clone()).await?;
        assert_eq!(created["spec"]["agentUid"], a.id(), "{created}");
        assert_eq!(created["spec"]["destination"]["claimName"], "approved");
        assert_eq!(created["spec"]["consistencyPolicy"], "Live");
        let updated = call(
            &a,
            "updateBackup",
            json!({"settings":{"strategy":{"mode":"Differential"},"retention":{"count":7}}}),
        )
        .await?;
        assert_eq!(updated["spec"]["strategy"]["mode"], "Differential");
        assert_eq!(updated["spec"]["retention"]["count"], 7);
        assert_eq!(updated["spec"]["schedule"], "0 4 * * *");
        for bad in [
            json!({"destination":{"claimName":"redirect"}}),
            json!({"agentRef":"neighbor"}),
            json!({"retention":{"count":0}}),
            json!({"strategy":{"milestoneSchedule":"bogus"}}),
            json!({"recipients":["other"]}),
        ] {
            assert!(call(&a, "updateBackup", json!({"settings":bad})).await?["error"].is_string());
        }
        assert!(call(&a, "getBackup", json!({"uid":"old"})).await?["error"].is_string());
        assert_eq!(
            call(&a, "pauseBackup", json!({})).await?["spec"]["suspended"],
            true
        );
        assert_eq!(
            call(&a, "resumeBackup", json!({})).await?["spec"]["suspended"],
            false
        );
        let path = "groveagentbackups/editor";
        {
            let mut store = objects.lock().await;
            let mut adjacent = store[path].clone();
            adjacent["metadata"]["name"] = json!("other");
            adjacent["spec"]["agentRef"] = json!("neighbor");
            adjacent["spec"]["agentUid"] = json!(other.id());
            store.insert("groveagentbackups/other".into(), adjacent);
            store.get_mut(path).unwrap()["status"] =
                json!({"agentUid":"previous","phase":"Scheduled"});
        }
        assert!(call(&a, "deleteBackup", json!({"backup":"other"})).await?["error"].is_string());
        assert!(call(&a, "getBackup", json!({})).await?["error"].is_string());
        objects.lock().await.get_mut(path).unwrap()["status"] =
            json!({"agentUid":a.id(),"phase":"Running","activeJob":"active"});
        assert!(call(&a, "deleteBackup", json!({})).await?["error"].is_string());
        objects.lock().await.get_mut(path).unwrap()["status"] =
            json!({"agentUid":a.id(),"phase":"Scheduled"});
        app.policy.seed(vec![], vec![]);
        assert!(call(&a, "deleteBackup", json!({})).await?["error"].is_string());
        grant("backup-manager", json!({}))?;
        let root = app.agents.get("shepherd").await?;
        assert!(call(&root, "createBackup", spec.clone()).await?["error"].is_string());
        grant("admin", json!({}))?;
        assert_eq!(
            call(&root, "createBackup", spec).await?["spec"]["agentUid"],
            root.id()
        );
        grant("backup-manager", json!({"team":"green"}))?;
        assert_eq!(
            call(&a, "getBackup", json!({})).await?["uid"],
            created["uid"]
        );
        assert_eq!(
            call(&a, "deleteBackup", json!({})).await?["uid"],
            created["uid"]
        );
        assert!(objects.lock().await.contains_key("groveagentbackups/other"));
        Ok(())
    }
}
