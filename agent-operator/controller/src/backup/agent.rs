//! Materialize one Job per due tick. Resolve and pin the target before mounting any storage.
pub(crate) mod retirement;
use super::*;
use crate::{
    reconcile::now,
    resources::{self, Agent},
    App,
};
use k8s_openapi::api::batch::v1::Job;
pub use retirement::Retirement;
use rusqlite::{params, Connection};

#[derive(Default, Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
pub enum ConsistencyPolicy {
    #[default]
    Live,
    Quiesce,
    Defer,
}

#[derive(Default, Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
pub enum BackupMode {
    #[default]
    Full,
    Differential,
}

fn weekly() -> String {
    "0 0 * * 0".into()
}
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Strategy {
    #[serde(default)]
    pub mode: BackupMode,
    #[serde(default = "weekly")]
    #[schemars(length(min = 1, max = 128))]
    pub milestone_schedule: String,
}
impl Default for Strategy {
    fn default() -> Self {
        Self {
            mode: BackupMode::Full,
            milestone_schedule: weekly(),
        }
    }
}

#[derive(CustomResource, Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[kube(
    group = "agents.grove",
    version = "v1alpha1",
    kind = "GroveAgentBackup",
    namespaced,
    status = "AgentBackupStatus"
)]
#[serde(rename_all = "camelCase")]
pub struct GroveAgentBackupSpec {
    #[schemars(length(min = 1, max = 253))]
    pub agent_ref: String,
    /// Pin a specific Agent before the first reconciliation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_uid: Option<String>,
    #[serde(default)]
    pub consistency_policy: ConsistencyPolicy,
    #[serde(default)]
    pub strategy: Strategy,
    #[schemars(length(min = 1, max = 128))]
    pub schedule: String,
    #[schemars(length(min = 1, max = 100))]
    pub timezone: String,
    #[serde(default)]
    pub suspended: bool,
    pub destination: Destination,
    pub retention: Retention,
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AgentBackupStatus {
    observed_generation: Option<i64>,
    phase: String,
    pub(crate) agent_uid: Option<String>,
    last_tick: Option<i64>,
    pending_tick: Option<i64>,
    pub(crate) active_job: Option<String>,
    last_attempt: Option<String>,
    last_successful_backup: Option<String>,
}
struct AgentContext {
    app: App,
    config: Config,
    schedules: Api<GroveAgentBackup>,
    jobs: Api<Job>,
}
const LABEL: &str = "agents.grove/agent-backup";
fn desired_job(
    b: &GroveAgentBackup,
    c: &Config,
    a: &Agent,
    name: &str,
    home: (String, Option<String>, String),
) -> Result<Job> {
    let uid = b.uid().context("missing UID")?;
    let (claim, sub, node) = home;
    ensure!(
        claim != c.claim_name && b.spec.destination.claim_name == c.claim_name,
        "invalid destination"
    );
    let mut owner = b.controller_owner_ref(&()).context("owner")?;
    owner.block_owner_deletion = Some(false);
    let labels = json!({"app":"grove-backup",(LABEL):uid,"agents.grove/backup-target":a.id()});
    let mut j = job_template(c, &uid, b.spec.retention.count, &labels);
    j["metadata"]["name"] = json!(name);
    j["metadata"]["ownerReferences"] = json!([owner]);
    j["spec"]["ttlSecondsAfterFinished"] = json!(86400);
    let plan = if b.spec.strategy.mode == BackupMode::Differential {
        let tick = b
            .status
            .as_ref()
            .and_then(|s| s.pending_tick)
            .context("missing backup tick")?;
        Some(
            json!({"milestoneSchedule":b.spec.strategy.milestone_schedule,"timezone":b.spec.timezone,"tick":tick}),
        )
    } else {
        None
    };
    home_job(j, a, (claim, sub, node), b.spec.consistency_policy, plan)
}

fn home_job(
    mut j: serde_json::Value,
    a: &Agent,
    home: (String, Option<String>, String),
    consistency: ConsistencyPolicy,
    plan: Option<serde_json::Value>,
) -> Result<Job> {
    let (claim, sub, node) = home;
    let p = &mut j["spec"]["template"]["spec"];
    p["nodeSelector"]["kubernetes.io/hostname"] = json!(node);
    p["volumes"][0] =
        json!({"name":"home","persistentVolumeClaim":{"claimName":claim,"readOnly":true}});
    let differential = plan.is_some();
    if differential {
        p["volumes"].as_array_mut().unwrap().push(json!({"name":"index-key","secret":{"secretName":"grove-backup-index","defaultMode":288}}));
    }
    let container = &mut p["containers"][0];
    container["args"] = json!(["agent-backup"]);
    let mounts = container["volumeMounts"].as_array_mut().unwrap();
    let prefix = sub
        .as_ref()
        .map(|path| format!("{path}/"))
        .unwrap_or_default();
    mounts[0] = json!({"name":"home","mountPath":"/source/home","readOnly":true,"subPath":format!("{prefix}private")});
    for leaf in ["memory", "history"] {
        mounts.push(json!({"name":"home","mountPath":format!("/source/{leaf}"),"readOnly":true,"subPath":format!("{prefix}{leaf}")}));
    }
    if let Some(plan) = plan {
        mounts.push(json!({"name":"index-key","mountPath":"/index-key","readOnly":true}));
        container["env"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name":"BACKUP_DIFFERENTIAL","value":plan.to_string()}));
    }
    let info = json!({
        "apiVersion":"agents.grove/v1alpha1","kind":"Agent",
        "metadata":{"name":a.name_any(),"uid":a.id(),"namespace":a.namespace(),"generation":a.metadata.generation,"labels":a.metadata.labels},
        "spec":a.spec,"consistencyPolicy":consistency
    });
    // Kubelet expands $(NAME) in literal environment values. Preserve the exact spec.
    container["env"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name":"BACKUP_AGENT","value":info.to_string().replace('$',"$$")}));
    Ok(serde_json::from_value(j)?)
}

// Admission and acquisition both run under the operator's database mutex.
// Expiration bounds stale holds even if the schedule is deleted or the controller disabled.
pub(crate) fn held(db: &Connection, id: &str) -> Result<bool> {
    Ok(db
        .prepare("SELECT 1 FROM backup_holds WHERE agent=? AND expires>?")?
        .exists(params![id, now()])?)
}
fn acquire(
    db: &Connection,
    id: &str,
    owner: &str,
    busy: bool,
    policy: ConsistencyPolicy,
) -> Result<bool> {
    if policy == ConsistencyPolicy::Live {
        return Ok(true);
    }
    if policy == ConsistencyPolicy::Defer && busy {
        return Ok(false);
    }
    let changed = db.execute(
        "INSERT INTO backup_holds(agent,owner,expires) VALUES(?,?,?)
      ON CONFLICT(agent) DO UPDATE SET owner=excluded.owner,expires=excluded.expires
      WHERE owner=excluded.owner OR expires<=?",
        params![id, owner, now() + if busy { 90 } else { 3900 }, now()],
    )?;
    Ok(changed == 1 && !busy)
}
impl AgentContext {
    async fn release(&self, owner: &str, st: &AgentBackupStatus) -> Result<()> {
        if let Some(id) = &st.agent_uid {
            let changed = self.app.db.lock().await.connection().execute(
                "DELETE FROM backup_holds WHERE agent=? AND owner=?",
                params![id, owner],
            )?;
            if changed > 0 {
                self.app.inventory.backup_changed(id)
            }
        }
        Ok(())
    }
}

fn later(seconds: i64) -> Action {
    Action::requeue(Duration::from_secs(seconds.max(1) as u64))
}
fn timestamp(secs: i64) -> String {
    chrono::DateTime::from_timestamp(secs, 0)
        .unwrap()
        .to_rfc3339()
}
async fn sync(
    b: &GroveAgentBackup,
    ctx: &AgentContext,
    st: &mut AgentBackupStatus,
) -> Result<Action> {
    let uid = b.uid().context("missing schedule UID")?;
    let s = &b.spec;
    let at = now();
    let minute = at - at % 60;
    let generation_changed = st.observed_generation != b.metadata.generation;
    st.observed_generation = b.metadata.generation;
    if let Some(name) = &st.active_job {
        if let Some(j) = ctx.jobs.get_opt(name).await? {
            ensure!(
                j.owner_references()
                    .iter()
                    .any(|r| r.controller == Some(true)
                        && r.uid == uid
                        && r.kind == "GroveAgentBackup")
                    && j.labels().get("agents.grove/backup-target") == st.agent_uid.as_ref(),
                "foreign backup job"
            );
            let status = j.status.unwrap_or_default();
            let done =
                status.conditions.iter().flatten().find(|c| {
                    c.status == "True" && matches!(c.type_.as_str(), "Complete" | "Failed")
                });
            let Some(done) = done else {
                st.phase = "Running".into();
                return Ok(later(300));
            };
            if done.type_ == "Complete" {
                st.last_successful_backup = Some(
                    status
                        .completion_time
                        .map_or_else(|| timestamp(at), |t| t.0.to_rfc3339()),
                );
                st.phase = "Succeeded".into();
            } else {
                st.phase = "Failed".into()
            }
            ctx.release(&uid, st).await?;
            st.active_job = None;
            st.pending_tick = None;
            return Ok(later(1));
        } else if st.phase == "Running" {
            ctx.release(&uid, st).await?;
            st.active_job = None;
            st.pending_tick = None;
            st.phase = "JobLost".into();
            return Ok(later(1));
        }
    }
    let denied = s.destination.claim_name != ctx.config.claim_name;
    if generation_changed || denied || s.suspended {
        ctx.release(&uid, st).await?;
        st.pending_tick = None;
        st.active_job = None;
        if denied || s.suspended {
            st.phase = if denied {
                "DestinationDenied"
            } else {
                "Suspended"
            }
            .into();
            return Ok(Action::await_change());
        }
    }
    if s.strategy.mode == BackupMode::Differential {
        resources::tick(&s.strategy.milestone_schedule, &s.timezone, minute)?;
        resources::next_tick(&s.strategy.milestone_schedule, &s.timezone, minute)?;
    }
    let due = resources::tick(&s.schedule, &s.timezone, minute)?;
    let next = resources::next_tick(&s.schedule, &s.timezone, minute)?;
    if st.pending_tick.is_none()
        && (!due || st.last_tick.is_some_and(|t| t >= minute))
        && st.agent_uid.is_some()
        && !generation_changed
    {
        if !matches!(
            st.phase.as_str(),
            "Failed"
                | "JobLost"
                | "TargetChanged"
                | "TargetMissing"
                | "Succeeded"
                | "ReconcileError"
        ) {
            st.phase = "Scheduled".into()
        }
        return Ok(later(next - at));
    }
    let Some(a) = ctx
        .app
        .agents
        .get_opt(&s.agent_ref)
        .await?
        .filter(|a| a.metadata.deletion_timestamp.is_none())
    else {
        ctx.release(&uid, st).await?;
        st.phase = "TargetMissing".into();
        return Ok(later(60));
    };
    if s.agent_uid.as_ref().is_some_and(|id| *id != a.id())
        || st.agent_uid.as_ref().is_some_and(|id| *id != a.id())
    {
        ctx.release(&uid, st).await?;
        st.phase = "TargetChanged".into();
        return Ok(Action::await_change());
    }
    if a.spec.retired {
        ctx.release(&uid, st).await?;
        st.phase = "Retired".into();
        st.pending_tick = None;
        st.active_job = None;
        return Ok(Action::await_change());
    }
    st.agent_uid = Some(a.id());
    if st.pending_tick.is_none() {
        st.phase = "Scheduled".into();
        if !due || st.last_tick.is_some_and(|t| t >= minute) {
            return Ok(later(next - at));
        }
        st.pending_tick = Some(minute);
        st.last_tick = Some(minute);
        st.active_job = Some(format!("gab-{uid}-{minute}"));
        st.phase = "Pending".into();
        return Ok(later(1));
    }
    let name = st.active_job.as_deref().context("missing job name")?;
    let home = crate::runtime::backup_home(&ctx.app, &a).await?;
    let job = desired_job(b, &ctx.config, &a, name, home)?;
    if s.consistency_policy != ConsistencyPolicy::Live {
        let ready = {
            let db = ctx.app.db.lock().await;
            acquire(
                db.connection(),
                &a.id(),
                &uid,
                crate::db::busy(&db, &a.id())?,
                s.consistency_policy,
            )?
        };
        if ready {
            // Arm this agent’s expiry timer even when it has no pending work.
            ctx.app.inventory.backup_changed(&a.id());
        } else {
            if s.consistency_policy == ConsistencyPolicy::Quiesce {
                if st.phase != "Draining" {
                    ctx.app.inventory.backup_changed(&a.id())
                }
                st.phase = "Draining".into();
            } else {
                st.phase = "Deferred".into()
            }
            return Ok(later(15));
        }
    }
    if let Err(error) = ctx.jobs.create(&PostParams::default(), &job).await {
        // A timeout or conflict can mean the Job was accepted. Observe it by
        // deterministic name before allowing another launch.
        if matches!(&error,kube::Error::Api(e) if matches!(e.code,400|401|403|404|413|422)) {
            ctx.release(&uid, st).await?;
            st.active_job = None;
            st.pending_tick = None;
        }
        return Err(error.into());
    }
    st.last_attempt = Some(timestamp(at));
    st.phase = "Running".into();
    Ok(later(300))
}

async fn reconcile(b: Arc<GroveAgentBackup>, ctx: Arc<AgentContext>) -> Result<Action> {
    let mut st = b.status.clone().unwrap_or_default();
    if b.metadata.deletion_timestamp.is_some() {
        return Ok(Action::await_change());
    }
    let result = sync(&b, &ctx, &mut st).await;
    if result.is_err() && st.phase != "Running" {
        st.phase = "ReconcileError".into()
    }
    if b.status.as_ref() != Some(&st) {
        ctx.schedules
            .patch_status(
                &b.name_any(),
                &PatchParams::default(),
                &Patch::Merge(
                    json!({"metadata":{"resourceVersion":b.resource_version()},"status":st}),
                ),
            )
            .await?;
    }
    result
}
static CACHE: OnceLock<Store<GroveAgentBackup>> = OnceLock::new();
pub(super) fn start(app: App, config: Config) -> Result<()> {
    let client = app.client.clone();
    let ctx = Arc::new(AgentContext {
        app,
        config,
        schedules: Api::default_namespaced(client.clone()),
        jobs: Api::default_namespaced(client),
    });
    let controller = Controller::new(ctx.schedules.clone(), watcher::Config::default())
        .owns(ctx.jobs.clone(), watcher::Config::default().labels(LABEL));
    CACHE
        .set(controller.store())
        .map_err(|_| anyhow::anyhow!("agent backup controller already started"))?;
    tokio::spawn(async move {
        controller
            .run(
                |b, c| async move { reconcile(b, c).await.map_err(std::io::Error::other) },
                |_, _, _| later(30),
                ctx,
            )
            .for_each(|r| async move {
                if let Err(e) = r {
                    eprintln!("agent backup reconcile: {e:?}")
                }
            })
            .await;
    });
    Ok(())
}
pub(super) fn metrics(text: &mut String) {
    let Some(cache) = CACHE.get() else { return };
    for b in cache.state() {
        let st = b.status.clone().unwrap_or_default();
        let last = st
            .last_successful_backup
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(&s).ok())
            .map_or(0, |t| t.timestamp());
        for (key, value) in [
            ("last_success_timestamp_seconds", last),
            ("active", i64::from(st.phase == "Running")),
            (
                "error",
                i64::from(matches!(
                    st.phase.as_str(),
                    "Failed"
                        | "ReconcileError"
                        | "JobLost"
                        | "TargetMissing"
                        | "TargetChanged"
                        | "DestinationDenied"
                )),
            ),
        ] {
            text.push_str(&format!(
                "agent_operator_agent_backup_{key}{{schedule=\"{}\"}} {value}\n",
                b.name_any()
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> (GroveAgentBackup, Config) {
        let mut b:GroveAgentBackup=serde_json::from_value(json!({
            "apiVersion":"agents.grove/v1alpha1","kind":"GroveAgentBackup",
            "metadata":{"name":"nightly","generation":1},
            "spec":{"agentRef":"shepherd","schedule":"* * * * *","timezone":"Etc/UTC","destination":{"claimName":"backups"},"retention":{"count":2}}
        })).unwrap();
        b.metadata.uid = Some(uuid::Uuid::new_v4().to_string());
        (
            b,
            Config {
                node: "worker".into(),
                image: "operator".into(),
                claim_name: "backups".into(),
                image_pull_secrets: vec![],
                recipients: vec!["age1test".into()],
            },
        )
    }
    #[test]
    fn live_never_blocks_and_exclusive_policies_only_hold_the_selected_agent() -> Result<()> {
        use ConsistencyPolicy::*;
        let db = crate::db::open(":memory:", "root")?;
        let c = db.connection();
        assert!(acquire(c, "a", "s", true, Live)?);
        assert!(!held(c, "a")?);
        assert!(!acquire(c, "a", "s", true, Defer)?);
        assert!(!held(c, "a")?);
        assert!(!acquire(c, "a", "s", true, Quiesce)?);
        assert!(held(c, "a")?);
        assert!(!held(c, "b")?);
        assert!(!acquire(c, "a", "another", false, Defer)?);
        assert!(acquire(c, "a", "s", false, Quiesce)?);
        c.execute("UPDATE backup_holds SET expires=0", [])?;
        assert!(!held(c, "a")?);
        assert!(acquire(c, "a", "another", false, Defer)?);
        Ok(())
    }

    #[tokio::test]
    async fn pin_target_and_release_on_failed_job() -> Result<()> {
        let (app, objects, _) = crate::tests::fixture().await;
        let (b, config) = fixture();
        assert_eq!(b.spec.consistency_policy, ConsistencyPolicy::Live);
        let ctx = AgentContext {
            jobs: Api::default_namespaced(app.client.clone()),
            schedules: Api::default_namespaced(app.client.clone()),
            app,
            config,
        };
        let mut st = AgentBackupStatus::default();
        let mut stale = b.clone();
        stale.spec.agent_uid = Some("replaced-before-first-reconcile".into());
        sync(&stale, &ctx, &mut st).await?;
        assert_eq!(st.phase, "TargetChanged");
        assert!(st.agent_uid.is_none() && st.active_job.is_none());
        let mut st = AgentBackupStatus::default();
        sync(&b, &ctx, &mut st).await?;
        let a = ctx.app.agents.get("shepherd").await?;
        assert_eq!(st.agent_uid, Some(a.id()));
        let name = st.active_job.clone().unwrap();
        let dedicated = desired_job(
            &b,
            &ctx.config,
            &a,
            &name,
            ("dedicated".into(), None, "node".into()),
        )?;
        let direct = json!(dedicated);
        let spec = &direct["spec"]["template"]["spec"];
        assert_eq!(
            spec["volumes"][0]["persistentVolumeClaim"]["claimName"],
            "dedicated"
        );
        let mounts = &spec["containers"][0]["volumeMounts"];
        assert_eq!(mounts[0]["subPath"], "private");
        assert_eq!(mounts[3]["subPath"], "memory");
        assert_eq!(mounts[4]["subPath"], "history");
        assert!(!spec.to_string().contains("memory-archive"));
        let job = desired_job(
            &b,
            &ctx.config,
            &a,
            &name,
            ("shard".into(), Some("homes/one".into()), "worker2".into()),
        )?;
        let mut diff = b.clone();
        diff.spec.strategy.mode = BackupMode::Differential;
        diff.status = Some(st.clone());
        let planned = json!(desired_job(
            &diff,
            &ctx.config,
            &a,
            &name,
            ("dedicated".into(), None, "worker".into())
        )?);
        assert!(planned.to_string().contains("grove-backup-index"));
        assert!(planned.to_string().contains("BACKUP_DIFFERENTIAL"));
        assert!(!direct.to_string().contains("index-key"));
        let mut data = json!(job);
        let pod = &data["spec"]["template"]["spec"];
        assert_eq!(pod["automountServiceAccountToken"], false);
        assert_eq!(pod["nodeSelector"]["kubernetes.io/hostname"], "worker2");
        assert!(!pod.to_string().contains("agent-operator-state"));
        let mounts = &pod["containers"][0]["volumeMounts"];
        assert_eq!(mounts[0]["subPath"], "homes/one/private");
        assert_eq!(mounts[3]["subPath"], "homes/one/memory");
        assert_eq!(mounts[4]["subPath"], "homes/one/history");
        for i in [0, 3, 4] {
            assert_eq!(mounts[i]["readOnly"], true)
        }
        data["status"] = json!({"conditions":[{"type":"Failed","status":"True"}]});
        objects.lock().await.insert(format!("jobs/{name}"), data);
        acquire(
            ctx.app.db.lock().await.connection(),
            &a.id(),
            &b.uid().unwrap(),
            false,
            ConsistencyPolicy::Quiesce,
        )?;
        sync(&b, &ctx, &mut st).await?;
        assert_eq!(st.phase, "Failed");
        assert!(!held(ctx.app.db.lock().await.connection(), &a.id())?);
        assert!(st.last_successful_backup.is_none());
        objects.lock().await.get_mut("agents/shepherd").unwrap()["metadata"]["uid"] =
            json!(uuid::Uuid::new_v4().to_string());
        st.last_tick = None;
        sync(&b, &ctx, &mut st).await?;
        assert_eq!(st.phase, "TargetChanged");
        assert_eq!(st.agent_uid, Some(a.id()));
        Ok(())
    }
}
