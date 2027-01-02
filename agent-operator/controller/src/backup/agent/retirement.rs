//! Retirement uses its own full snapshot directory, independent of scheduled retention.
use super::*;
use k8s_openapi::api::core::v1::PersistentVolumeClaim as Claim;
use kube::api::{DeleteParams, Preconditions};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Retirement {
    pub archive_id: String,
    destination: String,
    destination_uid: String,
    source: String,
    source_uid: String,
    release: bool,
    job_uid: Option<String>,
    verified_at: Option<String>,
}

fn claim_id(pvc: &Claim) -> Result<String> {
    ensure!(
        pvc.metadata.deletion_timestamp.is_none(),
        "claim terminating"
    );
    pvc.uid().context("claim UID missing")
}
impl Retirement {
    fn job_name(&self) -> String {
        format!("retire-{}", self.archive_id)
    }
    fn job(&self, cfg: &Config, a: &Agent, home: (String, Option<String>, String)) -> Result<Job> {
        ensure!(
            home.0 == self.source
                && cfg.claim_name == self.destination
                && self.source != self.destination,
            "wrong backup volumes"
        );
        let labels = json!({"app":"grove-backup","agents.grove/retirement":self.archive_id,"agents.grove/backup-target":a.id()});
        let mut template = job_template(cfg, &self.archive_id, 1, &labels);
        let mut owner = a.controller_owner_ref(&()).context("missing agent UID")?;
        owner.block_owner_deletion = Some(false);
        template["metadata"]["name"] = json!(self.job_name());
        template["metadata"]["ownerReferences"] = json!([owner]);
        template["metadata"]["annotations"] = json!({"agents.grove/source":self.source_uid,"agents.grove/destination":self.destination_uid});
        template["spec"]["ttlSecondsAfterFinished"] = json!(86400);
        home_job(template, a, home, ConsistencyPolicy::Quiesce, None)
    }
    fn observe(&mut self, a: &Agent, j: &Job) -> Result<&'static str> {
        let uid = j.uid().context("job UID missing")?;
        ensure!(
            j.name_any() == self.job_name()
                && j.metadata.deletion_timestamp.is_none()
                && j.owner_references()
                    .iter()
                    .any(|o| o.controller == Some(true)
                        && o.kind == "Agent"
                        && o.uid == a.id()
                        && o.name == a.name_any())
                && j.labels().get("agents.grove/retirement") == Some(&self.archive_id)
                && j.labels().get("agents.grove/backup-target") == Some(&a.id())
                && j.annotations().get("agents.grove/source") == Some(&self.source_uid)
                && j.annotations().get("agents.grove/destination") == Some(&self.destination_uid)
                && self
                    .job_uid
                    .as_ref()
                    .is_none_or(|expected| expected == &uid),
            "foreign retirement job"
        );
        self.job_uid = Some(uid);
        let mut conditions = j
            .status
            .iter()
            .flat_map(|st| st.conditions.iter().flatten())
            .filter(|c| c.status == "True");
        if conditions.clone().any(|c| c.type_ == "Failed") {
            return Ok("ArchiveFailed");
        }
        if conditions.any(|c| c.type_ == "Complete") {
            self.verified_at = Some(timestamp(now()));
            return Ok("ArchiveVerified");
        }
        Ok("Archiving")
    }

    // Only controller-created private claims are disposable. Neither registered
    // volumes nor pool infrastructure belong to this agent's lifecycle.
    async fn finish(
        &self,
        api: &Api<Claim>,
        a: &Agent,
        destination: (&str, &str),
    ) -> Result<&'static str> {
        use agent_operator::coordination::{retired_home, HomeAction};
        match retired_home(
            a.spec.retired,
            a.name_any() == resources::ROOT,
            self.verified_at.is_some() && self.job_uid.is_some(),
            self.destination == destination.0 && self.destination_uid == destination.1,
            self.release,
            a.binding().is_none()
                && self.source == format!("task-{}-home", a.workload())
                && self.source != self.destination,
        ) {
            HomeAction::Block => anyhow::bail!("unverified archive or home ownership"),
            HomeAction::Retain => return Ok("Retired"),
            HomeAction::Release => {}
        }
        let Some(home) = api.get_opt(&self.source).await? else {
            return Ok("Retired");
        };
        ensure!(
            home.uid().as_ref() == Some(&self.source_uid)
                && home.labels().get("agents.grove/agent") == Some(&a.id())
                && home.annotations().get("agents.grove/agent") == Some(&a.id())
                && home.labels().get("runtime.grove/task") == Some(&a.workload()),
            "home replaced"
        );
        if home.metadata.deletion_timestamp.is_none() {
            api.delete(
                &self.source,
                &DeleteParams {
                    preconditions: Some(Preconditions {
                        uid: Some(self.source_uid.clone()),
                        resource_version: Some(
                            home.resource_version().context("missing claim version")?,
                        ),
                    }),
                    ..Default::default()
                },
            )
            .await?;
        }
        Ok("ReleasingHome")
    }
}

pub(crate) async fn advance(
    app: &App,
    a: &Agent,
    st: &mut resources::Status,
) -> Result<&'static str> {
    let cfg = configuration()?.context("backups disabled")?;
    let claims = Api::<Claim>::default_namespaced(app.client.clone());
    let dest = claim_id(&claims.get(&cfg.claim_name).await?)?;
    if let Some(r) = &st.retirement {
        if r.verified_at.is_some() {
            return r.finish(&claims, a, (&cfg.claim_name, &dest)).await;
        }
        ensure!(
            r.destination == cfg.claim_name && r.destination_uid == dest,
            "archive destination changed"
        );
    }
    if st.retirement.is_none() && a.binding().is_none() {
        let unused = {
            let guard = app.db.lock().await;
            let db = guard.connection();
            let mut used=db.prepare("SELECT 1 FROM runs WHERE agent=?1 UNION ALL SELECT 1 FROM home_shards WHERE agent=?1 LIMIT 1")?;
            !used.exists([a.id()])?
        };
        if unused
            && claims
                .get_opt(&format!("task-{}-home", a.workload()))
                .await?
                .is_none()
        {
            return Ok("NeverProvisioned");
        }
    }
    let home = crate::runtime::backup_home(app, a).await?;
    let source = claim_id(&claims.get(&home.0).await?)?;
    ensure!(source != dest, "cannot archive onto source");
    let Some(plan) = st.retirement.as_mut() else {
        st.retirement = Some(Retirement {
            archive_id: uuid::Uuid::new_v4().to_string(),
            destination: cfg.claim_name,
            destination_uid: dest,
            source: home.0,
            source_uid: source,
            release: a.binding().is_none() && home.1.is_none(),
            job_uid: None,
            verified_at: None,
        });
        return Ok("ArchivePending");
    };
    ensure!(
        plan.source == home.0 && plan.source_uid == source,
        "archive source changed"
    );
    let jobs = Api::<Job>::default_namespaced(app.client.clone());
    let job = match jobs.get_opt(&plan.job_name()).await? {
        Some(_) if plan.job_uid.is_none() => return Ok("ArchiveUnconfirmed"),
        Some(j) => j,
        None if plan.job_uid.is_some() => {
            // Lost Job or expired failure. Never trust an unobserved result.
            plan.job_uid = None;
            plan.archive_id = uuid::Uuid::new_v4().to_string();
            return Ok("ArchivePending");
        }
        None => {
            jobs.create(&PostParams::default(), &plan.job(&cfg, a, home)?)
                .await?
        }
    };
    plan.observe(a, &job)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resources::Definition;
    #[tokio::test]
    async fn only_a_completed_pinned_job_can_release_its_private_home() -> Result<()> {
        let (app, objects, _) = crate::tests::fixture().await;
        let mut a = app
            .create_agent(
                "owl",
                Definition {
                    instructions: "read".into(),
                    ..Default::default()
                },
                &app.root,
                &app.root,
            )
            .await?;
        a.spec.retired = true;
        let cfg = Config {
            node: "worker".into(),
            image: "operator".into(),
            image_pull_secrets: vec![],
            claim_name: "cold".into(),
            recipients: vec!["age1test".into()],
        };
        let mut plan = Retirement {
            archive_id: uuid::Uuid::new_v4().to_string(),
            destination: "cold".into(),
            destination_uid: "dest".into(),
            source: format!("task-{}-home", a.workload()),
            source_uid: "original".into(),
            release: true,
            job_uid: None,
            verified_at: None,
        };
        let api = Api::<Claim>::default_namespaced(app.client.clone());
        let path = format!("persistentvolumeclaims/{}", plan.source);
        let pvc = json!({"apiVersion":"v1","kind":"PersistentVolumeClaim","metadata":{"resourceVersion":"12","name":plan.source,"uid":"original",
            "labels":{"agents.grove/agent":a.id(),"runtime.grove/task":a.workload()},"annotations":{"agents.grove/agent":a.id()}}});
        objects.lock().await.insert(path.clone(), pvc.clone());
        objects.lock().await.insert(
            "persistentvolumeclaims/neighbor".into(),
            json!({"metadata":{"uid":"neighbor"}}),
        );
        let mut j = plan.job(&cfg, &a, (plan.source.clone(), None, "worker".into()))?;
        let body = json!(j);
        let pod = &body["spec"]["template"]["spec"];
        assert_eq!(pod["volumes"][0]["persistentVolumeClaim"]["readOnly"], true);
        assert_eq!(
            pod["volumes"][2]["persistentVolumeClaim"]["claimName"],
            "cold"
        );
        assert_eq!(pod["containers"][0]["args"], json!(["agent-backup"]));
        let env = pod["containers"][0]["env"].as_array().unwrap();
        assert!(!env.iter().any(|v| v["name"] == "BACKUP_DIFFERENTIAL"));
        assert!(env
            .iter()
            .any(|v| v["name"] == "BACKUP_UID" && v["value"] == plan.archive_id));
        j.metadata.uid = Some("job-a".into());
        assert_eq!(plan.observe(&a, &j)?, "Archiving");
        j.status = Some(serde_json::from_value(
            json!({"conditions":[{"type":"Failed","status":"True"}]}),
        )?);
        assert_eq!(plan.observe(&a, &j)?, "ArchiveFailed");
        assert!(plan.finish(&api, &a, ("cold", "dest")).await.is_err());
        j.status = Some(serde_json::from_value(
            json!({"conditions":[{"type":"Complete","status":"True"}]}),
        )?);
        j.metadata.uid = Some("foreign".into());
        assert!(plan.observe(&a, &j).is_err());
        assert!(plan.finish(&api, &a, ("cold", "dest")).await.is_err());
        j.metadata.uid = Some("job-a".into());
        assert_eq!(plan.observe(&a, &j)?, "ArchiveVerified");
        let mut plan: Retirement = serde_json::from_value(json!(plan))?;
        assert!(plan
            .finish(&api, &a, ("cold", "replacement"))
            .await
            .is_err());
        assert!(objects.lock().await.contains_key(&path));
        plan.release = false;
        assert_eq!(plan.finish(&api, &a, ("cold", "dest")).await?, "Retired");
        assert!(objects.lock().await.contains_key(&path));
        plan.release = true;
        objects.lock().await.get_mut(&path).unwrap()["metadata"]["uid"] = json!("replacement");
        assert!(plan.finish(&api, &a, ("cold", "dest")).await.is_err());
        assert!(objects.lock().await.contains_key(&path));
        objects.lock().await.insert(path.clone(), pvc);
        assert_eq!(
            plan.finish(&api, &a, ("cold", "dest")).await?,
            "ReleasingHome"
        );
        assert_eq!(plan.finish(&api, &a, ("cold", "dest")).await?, "Retired");
        assert!(!objects.lock().await.contains_key(&path));
        assert!(objects
            .lock()
            .await
            .contains_key("persistentvolumeclaims/neighbor"));
        Ok(())
    }
}
