//! OpenShell owns the Sandbox resources. Metadata events wake the operator,
//! which uses the workspace gateway for identity checks and all mutations.
use super::*;
use agent_operator::pair::{decide, may_launch, may_remove, Action, Owner, Peer};
use futures_util::StreamExt;
use kube::{
    core::{ApiResource, DynamicObject, GroupVersionKind, PartialObjectMeta},
    runtime::{metadata_watcher, watcher, WatchStreamExt},
};
use serde::Deserialize;
use std::collections::HashMap;

const OWNER: &str = "runtime.grove/tool-owner";
const VERSION: &str = "runtime.grove/tool-version";
const TRIGGER: &str = "runtime.grove/tools";

mod gate;

pub(crate) use gate::Pairs;

fn api(app: &App) -> Api<DynamicObject> {
    let resource = ApiResource::from_gvk_with_plural(
        &GroupVersionKind::gvk("agents.x-k8s.io", "v1beta1", "Sandbox"),
        "sandboxes",
    );
    Api::default_namespaced_with(app.client.clone(), &resource)
}

pub(super) fn name(owner: Uuid) -> String {
    format!("m-{}", &owner.simple().to_string()[..16])
}

fn id(row: &Value) -> Result<Uuid> {
    let uid = Uuid::parse_str(row["id"].as_str().context("sandbox id")?)?;
    ensure!(!uid.is_nil(), "empty sandbox id");
    Ok(uid)
}

// An OpenShell lookup error is only a reason to check the Kubernetes
// inventory. Neither an API failure nor a still-terminating pod is absence.
pub(crate) async fn absent(app: &App, key: &str) -> Result<bool> {
    if api(app).get_metadata_opt(key).await?.is_some() {
        return Ok(false);
    }
    let pods: Api<k8s_openapi::api::core::v1::Pod> = Api::default_namespaced(app.client.clone());
    Ok(pods.get_metadata_opt(key).await?.is_none())
}

pub(super) async fn lookup(app: &App, name: &str) -> Result<Option<Value>> {
    let ws = std::env::var("WORKSPACE")?;
    let Some(meta) = api(app).get_metadata_opt(&format!("{ws}--{name}")).await? else {
        return Ok(None);
    };
    let row = get(&["sandbox", "get", name]).await?;
    ensure!(
        row["workspace"] == ws
            && row["name"] == name
            && meta.labels().get("openshell.ai/sandbox-id") == Some(&id(&row)?.to_string()),
        "sandbox identity mismatch"
    );
    Ok(Some(row))
}

pub(super) struct Attempt<'a> {
    pub name: &'a str,
    pub agent: &'a str,
    pub run: &'a str,
    pub attempt: &'a str,
}

impl Attempt<'_> {
    pub(super) fn check(&self, row: &Value) -> Result<()> {
        ensure!(
            row["name"] == self.name
                && row["labels"][RUN] == self.run
                && row["labels"]["agents.grove/agent"] == self.agent
                && row["labels"][ATTEMPT] == self.attempt,
            "wrong bootstrap identity"
        );
        Ok(())
    }

    // OpenShell publishes the physical sandbox before its create command returns.
    // The same run cannot get a second worker until this one finishes.
    pub(super) async fn create<T, F>(
        &self,
        owner: gate::Workload,
        slot: tokio::sync::SemaphorePermit<'_>,
        mut changes: tokio::sync::broadcast::Receiver<String>,
        create: impl std::future::Future<Output = T>,
        lookup: impl Fn() -> F,
        provision: impl AsyncFnOnce(&Value) -> Result<()>,
    ) -> T
    where
        F: std::future::Future<Output = Result<Option<Value>>>,
    {
        use tokio::sync::broadcast::error::RecvError;
        let _lifecycle = owner.allow_peer();
        let create = async {
            let result = create.await;
            // A peer may be waiting for this very permit, even with concurrency > 1.
            drop(slot);
            result
        };
        tokio::pin!(create);
        let discover = async {
            // One fallback read covers a missed initial watch event. Subsequent
            // owner events can retry a read that raced gateway publication.
            let fallback = tokio::time::sleep(Duration::from_millis(500));
            tokio::pin!(fallback);
            let mut checked = false;
            loop {
                tokio::select! {
                    change = changes.recv() => match change {
                        Ok(name) if !name.is_empty() && name != self.name => continue,
                        Err(RecvError::Closed) => return None,
                        _ => {}
                    },
                    _ = &mut fallback, if !checked => checked = true,
                }
                if let Ok(Some(row)) = lookup().await {
                    return (self.check(&row).is_ok() && owner_state(&row) == Owner::Starting)
                        .then_some(row);
                }
            }
        };
        let row = tokio::select! {
            biased;
            result = &mut create => return result,
            row = discover => row,
        };
        let Some(row) = row else { return create.await };
        // Only discovery is cancellable. Drain all mutations under the lifecycle
        // lock. Normal bootstrap re-reads each peer and admits only Ready pairs,
        // including after a partial create or a lost CLI response.
        // A starting owner is expected to fail the final readiness check.
        let (result, _) = tokio::join!(create, provision(&row));
        result
    }
}

fn binding(row: &Value, owner: Uuid, version: &str) -> Result<Peer> {
    let label = Uuid::parse_str(row["labels"][OWNER].as_str().context("missing owner")?)?;
    let actual = row["labels"][VERSION].as_str().context("missing version")?;
    ensure!(
        row["name"] == direct::name(row, owner)?
            && actual.len() == 20
            && actual.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid tools sandbox"
    );
    Ok(Peer::Present {
        id: id(row)?.as_u128(),
        owner: label.as_u128(),
        current: actual == version,
        ready: row["phase"] == "Ready",
    })
}

fn removable(owner: Uuid, expected: Uuid, live: &Value) -> Result<()> {
    let Peer::Present {
        id, owner: label, ..
    } = binding(live, owner, "")?
    else {
        anyhow::bail!("missing peer")
    };
    ensure!(
        may_remove(expected.as_u128(), owner.as_u128(), id, label),
        "tools sandbox replaced"
    );
    Ok(())
}

pub(super) async fn remove(peer: &str, app: &App, owner: Uuid, expected: Uuid) -> Result<()> {
    if let Some(live) = lookup(app, peer).await? {
        removable(owner, expected, &live)?;
        admission::revoke(&app.client, &expected.to_string()).await?;
        output(cli().args(["sandbox", "delete", peer]))
            .await
            .context("delete tools sandbox")?;
    }
    Ok(())
}

#[derive(Deserialize)]
struct Plan {
    owner: String,
    name: String,
    version: String,
    launch: Option<Launch>,
    #[serde(skip)]
    owner_policy: Option<Value>,
}

#[derive(Deserialize)]
struct Launch {
    size: crate::sizing::Size,
    policy: Value,
    driver: Value,
    image: String,
    entrypoint: Vec<String>,
    providers: Vec<String>,
    env: std::collections::BTreeMap<String, String>,
}

// Only deployment configuration supplies a handler. An unknown or stale
// owner label must never select the cluster default.
fn apply_isolation(row: &Value, driver: &mut Value, configured: &str) -> Result<()> {
    if row["labels"][TRIGGER] != "operator" {
        return Ok(());
    }
    let tag = row["labels"][ISOLATION]
        .as_str()
        .context("missing agent isolation")?;
    let pod = driver["kubernetes"]["pod"]
        .as_object_mut()
        .context("missing tools pod")?;
    ensure!(
        !pod.contains_key("runtime_class_name"),
        "tools runtime must come from agent isolation"
    );
    if tag != "standard" {
        ensure!(
            !configured.trim().is_empty() && tag == isolation_tag(Some(configured)),
            "tools runtime does not match owner"
        );
        pod.insert("runtime_class_name".into(), json!(configured));
    }
    Ok(())
}

impl Plan {
    fn create(&self, mut cmd: Command, path: &str, group: Option<&Group>) -> Result<Command> {
        let launch = self.launch.as_ref().context("missing admission")?;
        ensure!(
            launch.policy.is_object()
                && launch.driver.is_object()
                && launch
                    .entrypoint
                    .first()
                    .is_some_and(|path| path.starts_with('/')),
            "invalid tools plan"
        );
        cmd.args([
            "sandbox",
            "create",
            "--name",
            &self.name,
            "--from",
            &launch.image,
            "--label",
            &format!("{OWNER}={}", self.owner),
            "--label",
            &format!("{VERSION}={}", self.version),
            "--no-auto-providers",
            "--policy",
            path,
            "--detach",
            "--no-tty",
            "--restart-policy",
            "always",
            "--driver-config-json",
            &launch.driver.to_string(),
        ]);
        launch.size.args(&mut cmd);
        if self.name.starts_with("md-") || self.name.starts_with("ms-") {
            let run = launch.env.get("RUN_ID").context("missing direct run")?;
            if self.name.starts_with("ms-") {
                ensure!(self.name == direct::site_peer(run)?, "invalid site peer");
                cmd.args(["--label", &format!("{}=peer", direct::SITE)]);
            } else {
                ensure!(self.name == direct::peer(run)?, "invalid direct peer");
            }
            cmd.args([
                "--label",
                &format!("{}={run}", direct::LABEL),
                "--expose",
                "8787",
            ]);
        }
        for provider in &launch.providers {
            cmd.args(["--provider", provider]);
        }
        for (key, value) in &launch.env {
            cmd.args(["--env", &format!("{key}={value}")]);
        }
        if let Some(group) = group {
            use crate::workload::{AGENT, PUBLIC, RUN as RUN_ENV, TOKEN};
            for key in [TOKEN, PUBLIC, AGENT, RUN_ENV] {
                ensure!(
                    !launch.env.contains_key(key),
                    "reserved workload environment variable"
                );
            }
            group.sandbox(
                &mut cmd,
                if self.name.starts_with("ms-") {
                    Member::SiteTools
                } else {
                    Member::Tools
                },
            );
        }
        cmd.arg("--").args(&launch.entrypoint);
        Ok(cmd)
    }
}

async fn plan(app: &App, row: &Value, provision: bool, site: bool) -> Result<Plan> {
    let run = super::plan::field(&row["labels"], RUN)?;
    let revision = crate::revision::for_run(app.db.lock().await.connection(), run)?
        .context("missing pinned tools revision")?;
    let size = revision
        .spec
        .configuration
        .resources
        .unwrap_or_default()
        .tools;
    let (cfg, inference) = super::plan::inputs(revision, row, &settings()?)?;
    let data = super::plan::build_for(row, &cfg, site)?;
    let mut plan: Plan = serde_json::from_value(data.clone())?;
    if provision {
        plan.owner_policy = Some(
            super::plan::expected_owner_policy(&app.client, row, &cfg, &data, &inference).await?,
        );
        let mut launch = Launch {
            size,
            env: serde_json::from_value(data["env"].clone())?,
            providers: data["grants"]
                .as_object()
                .context("missing grants")?
                .keys()
                .cloned()
                .collect(),
            image: serde_json::from_value(cfg["toolsImage"].clone())?,
            entrypoint: serde_json::from_value(cfg["toolsEntrypoint"].clone())?,
            policy: data["policy"].clone(),
            driver: data["driver"].clone(),
        };
        if site {
            use rusqlite::OptionalExtension;
            launch.image = super::plan::field(&cfg["additionalServer"], "image")?.into();
            launch.entrypoint = serde_json::from_value(cfg["additionalServer"]["command"].clone())?;
            let selection = app
                .db
                .lock()
                .await
                .connection()
                .query_row("SELECT tools FROM run_tools WHERE run=?", [run], |r| {
                    r.get::<_, String>(0)
                })
                .optional()?;
            launch.env.insert(
                "GROVE_TOOL_SELECTION".into(),
                selection.unwrap_or_else(|| "null".into()),
            );
        }
        for key in serde_json::from_value::<Vec<String>>(data["envFrom"].clone())? {
            launch.env.insert(
                key.clone(),
                std::env::var(format!("GROVE_TOOLS_ENV_{key}"))?,
            );
        }
        apply_isolation(
            row,
            &mut launch.driver,
            &std::env::var("GROVE_SECURE_RUNTIME_CLASS").unwrap_or_default(),
        )?;
        plan.launch = Some(launch);
    }
    ensure!(
        plan.owner == id(row)?.to_string()
            && direct::names(row, id(row)?)?.get(usize::from(site)) == Some(&plan.name),
        "wrong tools target"
    );
    Ok(plan)
}

fn owner_state(row: &Value) -> Owner {
    match row["phase"].as_str() {
        Some("Ready") => Owner::Ready,
        Some("Pending" | "Provisioning" | "Starting") if row["labels"][TRIGGER] == "operator" => {
            Owner::Starting
        }
        Some("Stopped" | "Error" | "Completed") => Owner::Retired,
        _ => Owner::Pending,
    }
}

// The owner can be observed before its process ID exists. Pin the physical
// sandbox at the final admission check so a replacement cannot inherit the run.
pub(super) async fn authorize(app: &App, row: &Value, pin: bool) -> Result<bool> {
    let labels = &row["labels"];
    if labels[TRIGGER] == "operator" {
        let run = labels[RUN].as_str().context("missing run")?;
        let agent = labels["agents.grove/agent"]
            .as_str()
            .context("missing agent")?;
        let db = app.db.lock().await;
        if !matches!(db.phase(run)?, Phase::Running | Phase::Provisioning) {
            // Cleanup owns teardown. Do not retry provisioning on a stale Ready event.
            return Ok(false);
        }
        let uid = id(row)?.to_string();
        let bound: bool = db.connection().query_row(
            "SELECT EXISTS(SELECT 1 FROM runs JOIN workloads ON workloads.run=runs.uid
             WHERE runs.uid=? AND runs.agent=? AND (workloads.sandbox IS NULL OR workloads.sandbox=?) AND lost=0
             AND (runs.phase='running' OR EXISTS(SELECT 1 FROM bootstrap WHERE bootstrap.run=runs.uid AND attempt=? AND deadline>unixepoch())))",
            params![run, agent, uid,labels[super::ATTEMPT].as_str()], |r| r.get(0))?;
        ensure!(bound, "inactive run binding");
        if pin {
            db.connection().execute(
                "UPDATE workloads SET sandbox=? WHERE run=? AND sandbox IS NULL",
                params![uid, run],
            )?;
        }
    }
    Ok(true)
}

async fn launch_peer(app: &App, row: &Value, site: bool) -> Result<()> {
    let uid = id(row)?;
    let state = owner_state(row);
    ensure!(
        matches!(state, Owner::Ready | Owner::Starting) && authorize(app, row, false).await?,
        "inactive tools owner"
    );
    let plan = plan(app, row, true, site).await?;
    let key = plan.name.clone();
    let path = format!("/profile/tools-{uid}-{key}.json");
    let owner_name = row["name"].as_str().context("missing owner name")?;
    let _peer = app.pairs.lock(&key).await;
    let _slot = app.pairs.slots.acquire().await?;
    // A create may have succeeded even if its response or watch event was lost.
    let existing = lookup(app, &plan.name).await?;
    let live = lookup(app, owner_name).await?.context("owner gone")?;
    super::plan::check_live_owner(
        row,
        &live,
        plan.owner_policy.as_ref().context("missing owner policy")?,
    )?;
    if let Some(existing) = existing {
        let found = binding(&existing, uid, &plan.version)?;
        ensure!(
            matches!(found, Peer::Present {owner,current:true,..} if owner == uid.as_u128())
                && decide(uid.as_u128(), state, found) != Action::Reject,
            "unexpected existing peer"
        );
        ensure!(
            state == Owner::Ready && existing["phase"] == "Ready",
            "awaiting ready pair"
        );
        return admission::admit(app, &live, &existing, site).await;
    }
    let live_id = id(&live)?;
    let after = owner_state(&live);
    let active =
        matches!(after, Owner::Ready | Owner::Starting) && authorize(app, &live, true).await?;
    if !may_launch(uid.as_u128(), live_id.as_u128(), state, after, active) {
        return Ok(());
    }
    let group = if live["labels"][TRIGGER] == "operator"
        && live["labels"]["agents.grove/workload-identity"] == "v1"
    {
        let db = app.db.lock().await;
        Some(Group::load(
            db.connection(),
            live["labels"]["agents.grove/agent"]
                .as_str()
                .context("agent")?,
            live["labels"][RUN].as_str().context("run")?,
        )?)
    } else {
        None
    };
    let mut cmd = plan.create(cli(), &path, group.as_ref())?;
    std::fs::write(
        &path,
        serde_json::to_vec(&plan.launch.context("missing tools policy")?.policy)?,
    )?;
    let created = output(&mut cmd).await;
    std::fs::remove_file(path)?;
    created.context("create tools sandbox")?;
    let peer = lookup(app, &key)
        .await?
        .context("awaiting tools metadata")?;
    ensure!(
        peer["phase"] == "Ready" && state == Owner::Ready,
        "awaiting ready pair"
    );
    admission::admit(app, &live, &peer, site).await
}

pub(super) async fn provision(app: &App, row: &Value) -> Result<()> {
    provision_with(&app.pairs, row, |site| launch_peer(app, row, site)).await
}

async fn provision_with<F: std::future::Future<Output = Result<()>>>(
    pairs: &Pairs,
    row: &Value,
    launch: impl Fn(bool) -> F,
) -> Result<()> {
    ensure!(
        row["labels"][TRIGGER] == "operator" && row["labels"][direct::LABEL] == row["labels"][RUN],
        "invalid tools binding"
    );
    let name = super::plan::field(row, "name")?;
    pairs
        .with_peers(
            name,
            launch(false),
            direct::split(row).then(|| launch(true)),
        )
        .await
}

// Cache only the routing fields. Sandbox specs and CLI responses can contain
// invocation data and must not be retained in the inventory.
type Meta = PartialObjectMeta<DynamicObject>;
pub(super) type Snapshot = HashMap<String, (String, String)>;

pub(super) fn update(snapshot: &mut Snapshot, event: watcher::Event<Meta>) {
    let apply = |snapshot: &mut Snapshot, meta: Meta| {
        if let (Some(id), Some(name), Some(version)) = (
            meta.labels().get("openshell.ai/sandbox-id"),
            meta.labels().get("openshell.ai/sandbox-name"),
            meta.resource_version(),
        ) {
            snapshot.insert(id.clone(), (name.clone(), version));
        }
    };
    match event {
        watcher::Event::Applied(meta) => apply(snapshot, meta),
        watcher::Event::Deleted(meta) => {
            if let Some(id) = meta.labels().get("openshell.ai/sandbox-id") {
                snapshot.remove(id);
            }
        }
        watcher::Event::Restarted(items) => {
            snapshot.clear();
            for meta in items {
                apply(snapshot, meta);
            }
        }
    }
}

pub async fn watch_status(app: App) -> Result<()> {
    let workspace = std::env::var("WORKSPACE")?;
    let config =
        watcher::Config::default().labels(&format!("openshell.ai/sandbox-workspace={workspace}"));
    let events = metadata_watcher(api(&app), config).default_backoff();
    tokio::pin!(events);
    let mut snapshot = Snapshot::new();
    let mut streams = super::stream::Streams::new()?;
    while let Some(event) = events.next().await {
        match event {
            Ok(event) => {
                match &event {
                    watcher::Event::Deleted(meta) | watcher::Event::Applied(meta) => {
                        if let Some(name) = meta.labels().get("openshell.ai/sandbox-name") {
                            let _ = app.changes.send(name.clone());
                        }
                    }
                    watcher::Event::Restarted(_) => {
                        let _ = app.changes.send(String::new());
                    }
                }
                update(&mut snapshot, event);
                streams.sync(&workspace, &snapshot, &app.changes);
            }
            Err(e) => {
                eprintln!("sandbox watch interrupted: {e}");
                let _ = app.changes.send(String::new());
            }
        }
    }
    anyhow::bail!("sandbox watch ended")
}
#[cfg(test)]
mod tests {
    use super::*;

    fn peer(owner: Uuid, physical: Uuid) -> Value {
        json!({"name":name(owner), "id":physical.to_string(),
            "labels":{(OWNER):owner.to_string(),(VERSION):"a".repeat(20)}})
    }

    #[test]
    fn reject_replaced_sandbox_and_colliding_owner_before_delete() {
        let owner = Uuid::new_v4();
        let other = Uuid::from_u128(owner.as_u128() ^ 1);
        let target = Uuid::new_v4();
        assert_eq!(name(owner), name(other));
        assert!(removable(owner, target, &peer(owner, target)).is_ok());
        assert!(removable(owner, target, &peer(owner, Uuid::new_v4())).is_err());
        assert!(removable(owner, target, &peer(other, target)).is_err());
        let collision = binding(&peer(other, target), owner, &"a".repeat(20)).unwrap();
        assert_eq!(
            decide(owner.as_u128(), Owner::Ready, collision),
            Action::Reject
        );
    }

    #[test]
    fn sandbox_relist_and_delayed_delete_preserve_replacement() {
        fn meta(id: &str, rv: &str) -> Meta {
            serde_json::from_value(json!({"metadata":{"resourceVersion":rv,"labels":{
                "openshell.ai/sandbox-name":"t-test","openshell.ai/sandbox-id":id}}}))
            .unwrap()
        }
        let mut state = Snapshot::default();
        update(
            &mut state,
            watcher::Event::Restarted(vec![meta("old", "1")]),
        );
        update(&mut state, watcher::Event::Applied(meta("new", "2")));
        update(&mut state, watcher::Event::Deleted(meta("old", "3")));
        assert_eq!(state.len(), 1);
        assert_eq!(state["new"].1, "2");
        update(&mut state, watcher::Event::Restarted(vec![]));
        assert!(state.is_empty());
    }

    #[test]
    fn early_launch_requires_an_operator_run_and_known_startup_phase() {
        for trigger in ["operator", "task", "chat"] {
            let mut row = json!({"phase":"Pending", "labels":{(TRIGGER):trigger}});
            assert_eq!(
                owner_state(&row),
                if trigger == "operator" {
                    Owner::Starting
                } else {
                    Owner::Pending
                }
            );
            row["phase"] = json!("Unknown");
            assert_eq!(owner_state(&row), Owner::Pending);
            row["phase"] = json!("Stopped");
            assert_eq!(owner_state(&row), Owner::Retired);
        }
    }

    fn attempt() -> Attempt<'static> {
        Attempt {
            name: "t-one",
            agent: "one",
            run: "run",
            attempt: "current",
        }
    }

    fn starting() -> Value {
        json!({"name":"t-one","id":Uuid::new_v4().to_string(),"phase":"Starting",
            "labels":{(TRIGGER):"operator",(RUN):"run","agents.grove/agent":"one",
            (ATTEMPT):"current",(direct::LABEL):"run",(direct::SITE):"enabled"}})
    }

    #[tokio::test]
    async fn both_tools_start_before_owner_create_can_finish() {
        use tokio::sync::{broadcast, mpsc, Barrier};
        for unrelated in [0, 1000] {
            let gate = Pairs::new(4);
            let (watch, changes) = broadcast::channel(2048);
            let (started, mut launches) = mpsc::unbounded_channel();
            let ready = Barrier::new(3);
            let reads = std::cell::Cell::new(0);
            let create = async {
                for i in 0..unrelated {
                    watch.send(format!("t-other-{i}")).unwrap();
                }
                watch.send("t-one".to_owned()).unwrap();
                let first = launches.recv().await.unwrap();
                let second = launches.recv().await.unwrap();
                assert_ne!(first, second);
                // A neighboring launch still has independent capacity.
                let _other = gate.workload("t-other").await;
                let _slot = gate.slots.try_acquire().unwrap();
                ready.wait().await;
            };
            let launch = async |site| {
                let _slot = gate.slots.acquire().await.unwrap();
                started.send(site).unwrap();
                ready.wait().await;
                Ok(())
            };
            let owner = gate.workload("t-one").await;
            let slot = gate.slots.acquire().await.unwrap();
            let identity = attempt();
            let work = identity.create(
                owner,
                slot,
                changes,
                create,
                || async {
                    reads.set(reads.get() + 1);
                    Ok(Some(starting()))
                },
                async |row| provision_with(&gate, row, launch).await,
            );
            timeout(Duration::from_secs(3), work)
                .await
                .expect("serialized owner and peers");
            assert_eq!(reads.get(), 1);
            assert_eq!(gate.slots.available_permits(), 4);
        }
    }

    #[tokio::test]
    async fn single_slot_is_released_before_waiting_for_peer_completion() {
        use tokio::sync::{broadcast, Notify};
        let gate = Pairs::new(1);
        let (watch, changes) = broadcast::channel(1);
        let waiting = Notify::new();
        let owner = gate.workload("t-one").await;
        let slot = gate.slots.acquire().await.unwrap();
        let identity = attempt();
        let work = identity.create(
            owner,
            slot,
            changes,
            async {
                watch.send("t-one".to_owned()).unwrap();
                waiting.notified().await;
                "lost create response"
            },
            || async { Ok(Some(starting())) },
            async |_| {
                waiting.notify_one();
                let _slot = gate.slots.acquire().await.unwrap();
                Err(anyhow!("failed peer"))
            },
        );
        assert_eq!(
            timeout(Duration::from_secs(3), work).await.unwrap(),
            "lost create response"
        );
        assert_eq!(gate.slots.available_permits(), 1);
    }

    #[tokio::test]
    async fn missed_watch_and_partial_launch_still_fence_cleanup() {
        use futures_util::FutureExt;
        use tokio::sync::{broadcast, Notify};
        let gate = Pairs::new(3);
        let (_watch, changes) = broadcast::channel(1);
        let started = Notify::new();
        let finish = Notify::new();
        let identity = attempt();
        let work = identity.create(
            gate.workload("t-one").await,
            gate.slots.acquire().await.unwrap(),
            changes,
            started.notified(),
            || async { Ok(Some(starting())) },
            async |row| {
                provision_with(&gate, row, async |site| {
                    if site {
                        started.notify_one();
                        anyhow::bail!("site create failed");
                    }
                    finish.notified().await;
                    Ok(())
                })
                .await
            },
        );
        let check = async {
            // The owner and one peer have finished, but the other create is in flight.
            let _all = gate.slots.acquire_many(3).await.unwrap();
            assert!(gate.workload("t-one").now_or_never().is_none());
            assert!(gate.workload("t-other").now_or_never().is_some());
            finish.notify_one();
        };
        timeout(Duration::from_secs(3), async { tokio::join!(work, check) })
            .await
            .unwrap();
        assert!(gate.workload("t-one").now_or_never().is_some());
    }

    #[tokio::test]
    async fn stale_owner_and_replaced_attempt_cannot_launch_peers() {
        for key in [RUN, ATTEMPT, "agents.grove/agent"] {
            let gate = Pairs::new(2);
            let (watch, changes) = tokio::sync::broadcast::channel(1);
            let mut row = starting();
            row["labels"][key] = json!("stale");
            let owner = gate.workload("t-one").await;
            let slot = gate.slots.acquire().await.unwrap();
            let identity = attempt();
            identity
                .create(
                    owner,
                    slot,
                    changes,
                    async {
                        watch.send("t-one".to_owned()).unwrap();
                        tokio::task::yield_now().await;
                    },
                    || async { Ok(Some(row.clone())) },
                    async |_| panic!("stale tools launch"),
                )
                .await;
        }
    }

    #[tokio::test]
    async fn tools_can_start_only_for_the_current_bootstrap_attempt() -> Result<()> {
        let (app, _, _) = crate::tests::fixture().await;
        let mut agent = app.agents.get("shepherd").await?;
        agent.metadata.uid = Some(Uuid::new_v4().to_string());
        let mut row = json!({"id":Uuid::new_v4().to_string(),"labels":{
            (TRIGGER):"operator",(RUN):"pending",("agents.grove/agent"):agent.id(),
            (super::super::ATTEMPT):"stale"}});
        {
            let mut db = app.db.lock().await;
            crate::tests::prepare(&mut db, &agent, "pending");
            db.connection().execute_batch(
                "
                INSERT INTO workloads(run) VALUES('pending');
                INSERT INTO runtime_sessions(run,digest,launch) VALUES('pending','digest','{}');
                INSERT INTO bootstrap VALUES('pending','current',unixepoch()+300,NULL);",
            )?;
        }
        assert!(authorize(&app, &row, true).await.is_err());
        row["labels"][super::super::ATTEMPT] = json!("current");
        assert!(authorize(&app, &row, true).await?);
        app.db
            .lock()
            .await
            .connection()
            .execute("UPDATE bootstrap SET deadline=0", [])?;
        assert!(authorize(&app, &row, false).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn only_live_run_owning_physical_sandbox_can_provision() -> Result<()> {
        let (app, _, _) = crate::tests::fixture().await;
        let uid = Uuid::new_v4().to_string();
        let mut row = json!({"id":uid,"labels":{(TRIGGER):"operator",(RUN):"root",("agents.grove/agent"):app.root}});
        assert!(authorize(&app, &row, false).await.is_err());
        app.db
            .lock()
            .await
            .connection()
            .execute("INSERT INTO workloads(run) VALUES('root')", [])?;
        row["phase"] = json!("Pending");
        assert_eq!(owner_state(&row), Owner::Starting);
        assert!(authorize(&app, &row, true).await?);
        row["labels"]["agents.grove/agent"] = json!("other");
        assert!(authorize(&app, &row, false).await.is_err());
        row["labels"]["agents.grove/agent"] = json!(app.root);
        row["id"] = json!(Uuid::new_v4().to_string());
        assert!(authorize(&app, &row, false).await.is_err());
        row["id"] = json!(uid);
        app.db.lock().await.observe("root", Event::ModelFailed)?;
        assert!(!authorize(&app, &row, true).await?);
        Ok(())
    }

    #[test]
    fn tools_inherit_only_the_bound_runtime() -> Result<()> {
        let mut row = json!({"labels":{(TRIGGER):"operator"}});
        let pod = json!({"kubernetes":{"pod":{"node_selector":{"node":"test"}}}});
        let mut driver = pod.clone();
        assert!(apply_isolation(&row, &mut driver, "vm").is_err());
        row["labels"][ISOLATION] = json!("standard");
        apply_isolation(&row, &mut driver, "vm")?;
        assert_eq!(driver, pod);
        row["labels"][ISOLATION] = json!(isolation_tag(Some("vm")));
        assert!(apply_isolation(&row, &mut driver, "").is_err());
        assert!(apply_isolation(&row, &mut driver, "different").is_err());
        apply_isolation(&row, &mut driver, "vm")?;
        assert_eq!(driver["kubernetes"]["pod"]["runtime_class_name"], "vm");
        assert_eq!(driver["kubernetes"]["pod"]["node_selector"]["node"], "test");
        Ok(())
    }

    #[test]
    fn create_uses_only_explicit_providers_and_admitted_tools_entrypoint() {
        let owner = Uuid::new_v4();
        let mut data =
            json!({"owner":owner.to_string(),"name":name(owner),"version":"b".repeat(20)});
        let preview: Plan = serde_json::from_value(data.clone()).unwrap();
        assert!(preview.create(Command::new(CLI), "/policy", None).is_err());
        data["launch"] = json!({"size":{"cpuMillis":350,"memoryMiB":768},"image":"code","entrypoint":["/runtime/tools","serve"],"driver":{},"policy":{},"providers":["run-abc","memory-abc"],"env":{"RUN_ID":"abc"}});
        let mut plan: Plan = serde_json::from_value(data.clone()).unwrap();
        let run = Uuid::new_v4().to_string();
        data["name"] = json!(direct::peer(&run).unwrap());
        data["launch"]["env"]["RUN_ID"] = json!(run);
        let direct_plan: Plan = serde_json::from_value(data).unwrap();
        let direct_cmd = direct_plan
            .create(Command::new(CLI), "/policy", None)
            .unwrap();
        let args: Vec<_> = direct_cmd
            .as_std()
            .get_args()
            .map(|s| s.to_str().unwrap())
            .collect();
        assert!(args
            .windows(4)
            .any(|w| w == ["--cpu", "350m", "--memory", "768Mi"]));
        assert!(args.windows(2).any(|w| w == ["--expose", "8787"]));
        assert_eq!(args.iter().filter(|a| **a == "--expose").count(), 1);
        let group = Group::fixture("a", "abc");
        let cmd = plan
            .create(Command::new(CLI), "/policy", Some(&group))
            .unwrap();
        let env: std::collections::BTreeMap<_, _> = cmd
            .as_std()
            .get_envs()
            .map(|(k, v)| (k.to_str().unwrap(), v.unwrap().to_str().unwrap()))
            .collect();
        for (key, value) in group.environment(Member::Tools) {
            assert_eq!(env[key], value);
        }
        plan.launch
            .as_mut()
            .unwrap()
            .env
            .insert("GROVE_WORKLOAD_TOKEN".into(), "override".into());
        assert!(plan
            .create(Command::new(CLI), "/policy", Some(&group))
            .is_err());
        let args: Vec<_> = cmd
            .as_std()
            .get_args()
            .map(|s| s.to_str().unwrap())
            .collect();
        assert_eq!(
            &args[..4],
            &["sandbox", "create", "--name", name(owner).as_str()]
        );
        assert!(args.contains(&"--no-auto-providers"));
        assert!(!args.contains(&"--expose"));
        assert_eq!(
            args.windows(2)
                .filter(|w| w[0] == "--provider")
                .map(|w| w[1])
                .collect::<Vec<_>>(),
            ["run-abc", "memory-abc"]
        );
        assert!(args.ends_with(&["--", "/runtime/tools", "serve"]));
    }
}
