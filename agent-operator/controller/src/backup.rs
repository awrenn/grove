//! Reconcile schedules only. Kubernetes owns Job creation and execution.
pub(crate) mod agent;
pub(crate) mod snapshot;
use anyhow::{ensure, Context, Result};
use futures_util::StreamExt;
use k8s_openapi::api::batch::v1::CronJob;
use kube::{
    api::{Patch, PatchParams, PostParams},
    runtime::{controller::Action, reflector::Store, watcher, Controller},
    Api, CustomResource, Resource, ResourceExt,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};

/// Schedule encrypted operator SQLite snapshots on a deployment-approved claim.
#[derive(CustomResource, Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[kube(
    group = "agents.grove",
    version = "v1alpha1",
    kind = "GroveBackup",
    namespaced,
    status = "BackupStatus"
)]
pub struct GroveBackupSpec {
    #[schemars(length(min = 1, max = 128))]
    pub schedule: String,
    #[schemars(length(min = 1, max = 100))]
    pub timezone: String,
    #[serde(default)]
    pub suspended: bool,
    pub destination: Destination,
    pub retention: Retention,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Destination {
    #[schemars(length(min = 1, max = 253))]
    pub claim_name: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct Retention {
    #[schemars(range(min = 1, max = 10000))]
    pub count: u32,
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct BackupStatus {
    pub observed_generation: Option<i64>,
    pub phase: String,
    pub cron_job: Option<String>,
    pub last_attempt: Option<String>,
    pub last_successful_backup: Option<String>,
    pub active_job: Option<String>,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Config {
    node: String,
    image: String,
    image_pull_secrets: Vec<k8s_openapi::api::core::v1::LocalObjectReference>,
    claim_name: String,
    recipients: Vec<String>,
}
fn valid_recipients(keys: &[String]) -> bool {
    !keys.is_empty()
        && keys
            .iter()
            .all(|k| k.starts_with("age1") || k.starts_with("ssh-ed25519 "))
        && keys.iter().collect::<std::collections::HashSet<_>>().len() == keys.len()
}

struct Contexts {
    schedules: Api<GroveBackup>,
    crons: Api<CronJob>,
    config: Config,
}

fn job_template(c: &Config, uid: &str, keep: u32, labels: &serde_json::Value) -> serde_json::Value {
    json!({"metadata":{"labels":labels},"spec":{
        "backoffLimit":1,"activeDeadlineSeconds":3600,
        "template":{"metadata":{"labels":labels},"spec":{
            "restartPolicy":"Never","automountServiceAccountToken":false,
            "nodeSelector":{"kubernetes.io/hostname":c.node},"imagePullSecrets":c.image_pull_secrets,
            "securityContext":{"runAsNonRoot":true,"runAsUser":10001,"runAsGroup":10001,
                "fsGroup":10001,"fsGroupChangePolicy":"OnRootMismatch","seccompProfile":{"type":"RuntimeDefault"}},
            "containers":[{"name":"backup","image":c.image,"args":["backup"],
                "securityContext":{"allowPrivilegeEscalation":false,"readOnlyRootFilesystem":true,"capabilities":{"drop":["ALL"]}},
                "env":[{"name":"GROVE_IMAGE","value":c.image},{"name":"BACKUP_UID","value":uid},
                    {"name":"BACKUP_RECIPIENTS","value":serde_json::to_string(&c.recipients).expect("string array")},{"name":"BACKUP_KEEP","value":keep.to_string()},
                    {"name":"TMPDIR","value":"/scratch"}],
                "volumeMounts":[{"name":"state","mountPath":"/source","readOnly":true},
                    {"name":"scratch","mountPath":"/scratch"},{"name":"destination","mountPath":"/backups"}]
            }],
            "volumes":[{"name":"state","persistentVolumeClaim":{"claimName":"agent-operator-state","readOnly":true}},
                {"name":"scratch","emptyDir":{}},{"name":"destination","persistentVolumeClaim":{"claimName":c.claim_name}}]
        }}
    }})
}

fn desired(b: &GroveBackup, c: &Config) -> Result<CronJob> {
    let uid = b.uid().context("missing backup uid")?;
    uuid::Uuid::parse_str(&uid)?;
    let mut owner = b.controller_owner_ref(&()).context("owner")?;
    owner.block_owner_deletion = Some(false);
    let labels = json!({"app":"grove-backup","agents.grove/backup":uid});
    let valid = b.spec.destination.claim_name == c.claim_name;
    let spec = json!({
        "apiVersion":"batch/v1","kind":"CronJob",
        "metadata":{"name":format!("grove-backup-{uid}"),"ownerReferences":[owner],"labels":labels},
        "spec":{
            "schedule":b.spec.schedule,"timeZone":b.spec.timezone,
            "suspend":b.spec.suspended || !valid,"concurrencyPolicy":"Forbid",
            "startingDeadlineSeconds":600,"successfulJobsHistoryLimit":2,"failedJobsHistoryLimit":3,
            "jobTemplate":job_template(c,&uid,b.spec.retention.count,&labels)
        }
    });
    Ok(serde_json::from_value(spec)?)
}

fn status(b: &GroveBackup, cron: &CronJob, c: &Config) -> BackupStatus {
    let st = cron.status.clone().unwrap_or_default();
    let active_job = st
        .active
        .unwrap_or_default()
        .into_iter()
        .find_map(|a| a.name);
    let phase = if b.spec.destination.claim_name != c.claim_name {
        "DestinationDenied"
    } else if b.spec.suspended {
        "Suspended"
    } else if active_job.is_some() {
        "Running"
    } else {
        "Scheduled"
    };
    BackupStatus {
        phase: phase.into(),
        observed_generation: b.metadata.generation,
        cron_job: Some(cron.name_any()),
        last_attempt: st.last_schedule_time.map(|v| v.0.to_rfc3339()),
        last_successful_backup: st.last_successful_time.map(|v| v.0.to_rfc3339()),
        active_job,
    }
}

async fn sync(b: &GroveBackup, ctx: &Contexts) -> Result<BackupStatus> {
    let mut cron = desired(b, &ctx.config)?;
    let name = cron.name_any();
    let actual = if let Some(existing) = ctx.crons.get_opt(&name).await? {
        ensure!(
            existing
                .owner_references()
                .iter()
                .any(|o| o.controller == Some(true)
                    && o.kind == "GroveBackup"
                    && o.api_version == GroveBackup::api_version(&())
                    && o.name == b.name_any()
                    && Some(&o.uid) == b.metadata.uid.as_ref()),
            "foreign CronJob"
        );
        // POST and server-side apply have distinct managed-field owners even
        // with the same manager name. Claim our template only after verifying
        // ownership and pinning the exact object version.
        cron.metadata.resource_version = Some(
            existing
                .resource_version()
                .context("missing CronJob version")?,
        );
        ctx.crons
            .patch(
                &name,
                &PatchParams::apply("grove-backup").force(),
                &Patch::Apply(&cron),
            )
            .await?
    } else {
        ctx.crons
            .create(
                &PostParams {
                    field_manager: Some("grove-backup".into()),
                    ..Default::default()
                },
                &cron,
            )
            .await?
    };
    Ok(status(b, &actual, &ctx.config))
}

async fn reconcile(b: Arc<GroveBackup>, ctx: Arc<Contexts>) -> Result<Action> {
    if b.metadata.deletion_timestamp.is_some() {
        return Ok(Action::await_change());
    }
    let result = sync(&b, &ctx).await;
    let next = match &result {
        Ok(s) => s.clone(),
        Err(_) => BackupStatus {
            phase: "ReconcileError".into(),
            observed_generation: b.metadata.generation,
            ..b.status.clone().unwrap_or_default()
        },
    };
    if b.status.as_ref() != Some(&next) {
        let body = json!({"metadata":{"resourceVersion":b.resource_version()},"status":next});
        ctx.schedules
            .patch_status(&b.name_any(), &PatchParams::default(), &Patch::Merge(body))
            .await?;
    }
    result?;
    Ok(Action::await_change())
}

static CACHE: OnceLock<Store<GroveBackup>> = OnceLock::new();
fn configuration() -> Result<Option<Config>> {
    let Some(raw) = std::env::var_os("GROVE_BACKUP") else {
        return Ok(None);
    };
    let config: Config =
        serde_json::from_str(raw.to_str().context("invalid backup configuration")?)?;
    ensure!(
        !config.claim_name.is_empty()
            && !matches!(
                config.claim_name.as_str(),
                "agent-operator-state" | "memory-archive" | "grove-gitea"
            )
            && valid_recipients(&config.recipients),
        "invalid backup configuration"
    );
    Ok(Some(config))
}
pub(crate) fn start(app: &mut crate::App) -> Result<()> {
    let client = app.client.clone();
    let Some(config) = configuration()? else {
        return Ok(());
    };
    app.backup_claim = Some(config.claim_name.clone());
    agent::start(app.clone(), config.clone())?;
    let ctx = Arc::new(Contexts {
        config,
        schedules: Api::default_namespaced(client.clone()),
        crons: Api::default_namespaced(client),
    });
    let controller = Controller::new(ctx.schedules.clone(), watcher::Config::default()).owns(
        ctx.crons.clone(),
        watcher::Config::default().labels("app=grove-backup"),
    );
    CACHE
        .set(controller.store())
        .map_err(|_| anyhow::anyhow!("backup controller already started"))?;
    tokio::spawn(async move {
        controller
            .run(
                |b, ctx| async move { reconcile(b, ctx).await.map_err(std::io::Error::other) },
                |_, _, _| Action::requeue(Duration::from_secs(30)),
                ctx,
            )
            .for_each(|result| async move {
                if let Err(e) = result {
                    eprintln!("backup reconcile: {e:?}");
                }
            })
            .await;
    });
    Ok(())
}

pub(crate) fn metrics(text: &mut String) {
    agent::metrics(text);
    let Some(store) = CACHE.get() else { return };
    for b in store.state() {
        let st = b.status.clone().unwrap_or_default();
        let timestamp = |s: Option<String>| {
            s.and_then(|v| chrono::DateTime::parse_from_rfc3339(&v).ok())
                .map_or(0, |v| v.timestamp())
        };
        for (name, value) in [
            (
                "last_success_timestamp_seconds",
                timestamp(st.last_successful_backup),
            ),
            ("last_attempt_timestamp_seconds", timestamp(st.last_attempt)),
            ("active", i64::from(st.active_job.is_some())),
            (
                "reconcile_error",
                i64::from(matches!(
                    st.phase.as_str(),
                    "DestinationDenied" | "ReconcileError"
                )),
            ),
        ] {
            text.push_str(&format!(
                "agent_operator_backup_{name}{{schedule=\"{}\"}} {value}\n",
                b.name_any()
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> (GroveBackup, Config) {
        let mut b = GroveBackup::new(
            "nightly",
            GroveBackupSpec {
                schedule: "0 3 * * *".into(),
                timezone: "Etc/UTC".into(),
                suspended: false,
                destination: Destination {
                    claim_name: "snapshots".into(),
                },
                retention: Retention { count: 14 },
            },
        );
        b.metadata.uid = Some(uuid::Uuid::new_v4().to_string());
        b.metadata.generation = Some(4);
        (
            b,
            Config {
                image: "controller:fixture".into(),
                node: "worker".into(),
                claim_name: "snapshots".into(),
                recipients: vec!["age1fixture".into(), "age1second".into()],
                image_pull_secrets: vec![],
            },
        )
    }
    #[test]
    fn only_the_job_mounts_the_destination_and_it_cannot_write_state() -> Result<()> {
        let (mut b, c) = fixture();
        let cron = desired(&b, &c)?;
        assert_eq!(cron.owner_references()[0].uid, b.uid().unwrap());
        let v = json!(cron);
        assert_eq!(v["spec"]["timeZone"], "Etc/UTC");
        assert_eq!(v["spec"]["concurrencyPolicy"], "Forbid");
        assert_eq!(v["spec"]["suspend"], false);
        let p = &v["spec"]["jobTemplate"]["spec"]["template"]["spec"];
        assert_eq!(p["nodeSelector"]["kubernetes.io/hostname"], "worker");
        assert_eq!(p["automountServiceAccountToken"], false);
        assert_eq!(p["volumes"][0]["persistentVolumeClaim"]["readOnly"], true);
        assert_eq!(p["containers"][0]["volumeMounts"][0]["readOnly"], true);
        assert_eq!(p["containers"][0]["args"], json!(["backup"]));
        let env = p["containers"][0]["env"].as_array().unwrap();
        let encoded = env
            .iter()
            .find(|e| e["name"] == "BACKUP_RECIPIENTS")
            .unwrap()["value"]
            .as_str()
            .unwrap();
        assert_eq!(serde_json::from_str::<Vec<String>>(encoded)?, c.recipients);
        b.spec.suspended = true;
        assert_eq!(json!(desired(&b, &c)?)["spec"]["suspend"], true);
        b.spec.suspended = false;
        b.spec.destination.claim_name = "unapproved".into();
        let denied = desired(&b, &c)?;
        assert_eq!(status(&b, &denied, &c).phase, "DestinationDenied");
        assert_eq!(json!(denied)["spec"]["suspend"], true);
        assert!(!serde_json::to_string(&denied)?.contains("unapproved"));
        Ok(())
    }

    #[tokio::test]
    async fn reconciliation_updates_one_owned_cron_and_observes_completion() -> Result<()> {
        let (app, objects, _) = crate::tests::fixture().await;
        let (b, config) = fixture();
        let ctx = Arc::new(Contexts {
            schedules: Api::default_namespaced(app.client.clone()),
            crons: Api::default_namespaced(app.client),
            config,
        });
        let mut b = ctx.schedules.create(&PostParams::default(), &b).await?;
        let key = format!("cronjobs/grove-backup-{}", b.uid().unwrap());
        reconcile(Arc::new(b.clone()), ctx.clone()).await?;
        let cron_uid;
        {
            let mut store = objects.lock().await;
            let cron = store.get_mut(&key).unwrap();
            cron_uid = cron["metadata"]["uid"].clone();
            cron["metadata"]["resourceVersion"] = json!("11");
            cron["spec"]["jobTemplate"]["spec"]["template"]["spec"]["containers"][0]["image"] =
                json!("controller:previous");
            cron["status"] = json!({"lastSuccessfulTime":"2026-01-01T03:01:00Z"});
        }
        b.spec.suspended = true;
        b.spec.retention.count = 5;
        b = ctx
            .schedules
            .replace("nightly", &PostParams::default(), &b)
            .await?;
        reconcile(Arc::new(b.clone()), ctx.clone()).await?;
        let current = ctx.schedules.get("nightly").await?.status.unwrap();
        assert_eq!(current.phase, "Suspended");
        assert!(current.last_successful_backup.is_some());
        {
            let mut store = objects.lock().await;
            let cron = store.get_mut(&key).unwrap();
            assert_eq!(cron["spec"]["suspend"], true);
            assert_eq!(cron["metadata"]["uid"], cron_uid);
            assert_eq!(
                cron["spec"]["jobTemplate"]["spec"]["template"]["spec"]["containers"][0]["image"],
                "controller:fixture"
            );
            cron["metadata"]["ownerReferences"][0]["uid"] = json!("another-owner");
        }
        b.spec.suspended = false;
        assert!(reconcile(Arc::new(b), ctx.clone()).await.is_err());
        assert_eq!(objects.lock().await[&key]["spec"]["suspend"], true);
        assert_eq!(
            ctx.schedules.get("nightly").await?.status.unwrap().phase,
            "ReconcileError"
        );
        Ok(())
    }

    #[test]
    fn status_tracks_active_job_and_prior_success_separately() -> Result<()> {
        let (b, c) = fixture();
        let mut cron = desired(&b, &c)?;
        cron.status = Some(serde_json::from_value(
            json!({"lastScheduleTime":"2026-01-02T03:00:00Z","lastSuccessfulTime":"2026-01-01T03:00:07Z","active":[{"name":"nightly-1"}]}),
        )?);
        let st = status(&b, &cron, &c);
        assert_eq!(st.active_job.as_deref(), Some("nightly-1"));
        assert_eq!(st.observed_generation, Some(4));
        assert!(st.last_successful_backup.unwrap().starts_with("2026-01-01"));
        assert!(st.last_attempt.unwrap().starts_with("2026-01-02"));
        Ok(())
    }
}
