//! Execution history is operator-owned. The SQLite journal survives collection
//! of the Kubernetes projections and ties each run UID to one immutable snapshot.
use crate::{
    resources::*,
    runtime::{self, Inference},
    services, App,
};

use anyhow::{ensure, Context, Result};
use k8s_openapi::apiextensions_apiserver::pkg::apis::apiextensions::v1::CustomResourceDefinition;
use kube::{
    api::{DeleteParams, PostParams, Preconditions},
    Api, Client, CustomResource, CustomResourceExt, ResourceExt,
};
use rusqlite::{params, Connection, OptionalExtension};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct Reference {
    pub name: String,
    pub uid: String,
    pub number: i64,
    pub digest: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Launch {
    definition: Definition,
    runtime: Option<RuntimePolicy>,
    secure: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<crate::sizing::Allocation>,
    pub runtime_class: Option<String>,
    pub capabilities: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hints: Vec<Hint>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disallow: Vec<String>,
    services: Vec<String>,
    pub catalog: services::Catalog,
    pub inference: Inference,
    pub settings: Value,
    clients: Vec<BTreeMap<String, String>>,
    domain: Option<String>,
    operator_image: Option<String>,
}

#[derive(CustomResource, Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
#[kube(
    group = "agents.grove",
    version = "v1alpha1",
    kind = "AgentRevision",
    namespaced
)]
#[serde(rename_all = "camelCase")]
pub struct AgentRevisionSpec {
    pub agent_uid: String,
    pub number: i64,
    pub digest: String,
    pub agent_generation: Option<i64>,
    #[schemars(schema_with = "crate::resources::service_metadata")]
    pub configuration: Launch,
}

pub fn crd() -> CustomResourceDefinition {
    let mut schema = json!(AgentRevision::crd());
    schema["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["spec"]
        ["x-kubernetes-validations"] =
        json!([{"rule":"self == oldSelf","message":"AgentRevision is immutable"}]);
    serde_json::from_value(schema).expect("revision CRD")
}

impl Launch {
    pub fn resolve(a: &Agent) -> Result<Self> {
        let effective = a.spec.definition.effective()?;
        let granted = a.checked_grants(effective.grants.clone())?;
        let capabilities = effective.grants.into_iter().map(label).collect();
        let catalog = services::resolved(a)?;
        #[cfg(not(test))]
        runtime::transport_ports(a)?;
        #[cfg(not(test))]
        let mut settings = runtime::settings()?;
        #[cfg(test)]
        let mut settings = json!({"image":"fixture","entrypoint":["fixture"],"toolBindings":{}});
        a.override_image(&mut settings)?;
        // The framework ConfigMap contains provider declarations, never Secret data.
        // Limit per-workload maps to this agent so unrelated home edits do not
        // change its digest or disclose other agents' configuration.
        for key in ["giteaAssignments", "giteaCapacity", "giteaServers"] {
            settings.as_object_mut().context("settings")?.remove(key);
        }
        let workload = a.workload();
        for key in [
            "bindings",
            "historyConfigMaps",
            "toolProfiles",
            "toolGroups",
        ] {
            if let Some(map) = settings.get_mut(key).and_then(Value::as_object_mut) {
                map.retain(|id, _| id == &workload || (id == "*" && a.binding().is_none()));
            }
        }
        let inference = Inference::deployment()?.resolve(a.spec.runtime.as_ref());
        inference.configure_network(&mut settings)?;
        configure_grants(&granted, &mut settings)?;
        runtime::selected_tools(&granted, &settings)?;
        ensure!(
            settings["image"].as_str().is_some_and(|s| !s.is_empty())
                && settings["entrypoint"]
                    .as_array()
                    .is_some_and(|v| !v.is_empty() && v.iter().all(Value::is_string)),
            "invalid harness"
        );
        Ok(Self {
            definition: a.spec.definition.clone(),
            hints: effective.hints,
            disallow: effective.disallow,
            runtime: a.spec.runtime.clone(),
            secure: a.spec.secure,
            resources: Some(a.allocation()?).filter(|r| *r != Default::default()),
            runtime_class: a.runtime_class()?,
            capabilities,
            services: a.spec.services.clone(),
            catalog,
            inference,
            settings,
            clients: shared_clients(&a.name_any()).to_vec(),
            domain: std::env::var("GROVE_APPLICATION_DOMAIN").ok(),
            operator_image: std::env::var("GROVE_IMAGE").ok(),
        })
    }
    pub(crate) fn digest(&self) -> Result<String> {
        let mut v = serde_json::to_value(self)?;
        v.sort_all_objects();
        Ok(format!("sha256:{}", hash(&v.to_string())))
    }
}
impl Agent {
    pub fn clients(&self) -> &[BTreeMap<String, String>] {
        match &self.spec.pinned {
            Some(p) => &p.clients,
            None => shared_clients(&self.name_any()),
        }
    }
    pub fn domain(&self) -> Option<String> {
        match &self.spec.pinned {
            Some(p) => p.domain.clone(),
            None => std::env::var("GROVE_APPLICATION_DOMAIN").ok(),
        }
    }
    pub fn operator_image(&self) -> Result<String> {
        match &self.spec.pinned {
            Some(p) => p.operator_image.clone().context("missing operator image"),
            None => Ok(std::env::var("GROVE_IMAGE")?),
        }
    }
    fn override_image(&self, settings: &mut Value) -> Result<()> {
        if let Some(image) = &self.spec.image {
            static IMAGE: std::sync::LazyLock<regex::Regex> =
                std::sync::LazyLock::new(|| regex::Regex::new(IMAGE_PATTERN).unwrap());
            ensure!(
                image.len() <= 512 && IMAGE.is_match(image),
                "invalid agent image"
            );
            settings["image"] = json!(image);
        }
        Ok(())
    }
    pub fn settings(&self) -> Result<Value> {
        match &self.spec.pinned {
            Some(p) => Ok(p.settings.clone()),
            None => {
                let mut settings = runtime::settings()?;
                self.override_image(&mut settings)?;
                Ok(settings)
            }
        }
    }
    pub fn inference(&self) -> Result<Inference> {
        match &self.spec.pinned {
            Some(p) => Ok(p.inference.clone()),
            None => Ok(Inference::deployment()?.resolve(self.spec.runtime.as_ref())),
        }
    }
}
impl AgentRevision {
    pub fn reference(&self) -> Reference {
        Reference {
            name: self.name_any(),
            uid: self.uid().expect("persisted revision"),
            number: self.spec.number,
            digest: self.spec.digest.clone(),
        }
    }
    pub fn apply(&self, a: &mut Agent) -> Result<()> {
        ensure!(
            self.spec.agent_uid == a.id() && self.spec.configuration.digest()? == self.spec.digest,
            "revision identity mismatch"
        );
        let l = &self.spec.configuration;
        a.spec.definition = l.definition.clone();
        a.spec.runtime = l.runtime.clone();
        a.spec.secure = l.secure;
        a.spec.resources = l.resources;
        a.spec.services = l.services.clone();
        a.spec.pinned = Some(Box::new(l.clone()));
        Ok(())
    }
}
fn latest(db: &Connection, agent: &str) -> Result<Option<AgentRevision>> {
    let row: Option<String> = db
        .query_row(
            "SELECT snapshot FROM agent_revisions WHERE agent=? ORDER BY number DESC LIMIT 1",
            [agent],
            |r| r.get(0),
        )
        .optional()?;
    Ok(row.map(|s| serde_json::from_str(&s)).transpose()?)
}
pub fn for_run(db: &Connection, run: &str) -> Result<Option<AgentRevision>> {
    let row:Option<String>=db.query_row("SELECT snapshot FROM run_revisions r JOIN agent_revisions a ON a.name=r.revision WHERE r.run=?",[run],|r|r.get(0)).optional()?;
    Ok(row.map(|s| serde_json::from_str(&s)).transpose()?)
}

pub fn audit(db: &Connection, run: &str) -> Result<Value> {
    let rev = for_run(db, run)?.context("run has no archived revision")?;
    let spec: String = db.query_row(
        "SELECT invocation FROM run_revisions WHERE run=?",
        [run],
        |r| r.get(0),
    )?;
    Ok(json!({"runUid":run,"runSpec":serde_json::from_str::<AgentRunSpec>(&spec)?,"revision":rev}))
}

// Journal the candidate before contacting Kubernetes. Recover an interrupted
// create before allocating another number, even if the desired spec has changed.
// Caller holds the per-agent revision key through recovery and pinning.
pub async fn recover(app: &App, agent: &str) -> Result<()> {
    let pending: Option<(String, String, String)> = app
        .db
        .lock()
        .await
        .connection()
        .query_row(
            "SELECT run,invocation,candidate FROM pending_revision WHERE agent=?",
            [agent],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((run, invocation, raw)) = pending else {
        return Ok(());
    };
    let candidate: AgentRevision = serde_json::from_str(&raw)?;
    let api = Api::<AgentRevision>::default_namespaced(app.client.clone());
    let saved = match api.create(&PostParams::default(), &candidate).await {
        Ok(v) => v,
        Err(kube::Error::Api(e)) if e.code == 409 => api.get(&candidate.name_any()).await?,
        Err(e) => return Err(e.into()),
    };
    ensure!(
        saved.spec == candidate.spec && saved.metadata.deletion_timestamp.is_none(),
        "revision collision"
    );
    let store = app.db.lock().await;
    let tx = store.connection().unchecked_transaction()?;
    tx.execute(
        "UPDATE agent_revisions SET superseded=? WHERE agent=? AND number=?",
        params![crate::reconcile::now(), agent, saved.spec.number - 1],
    )?;
    tx.execute(
        "INSERT INTO agent_revisions(agent,number,name,snapshot) VALUES(?,?,?,?)",
        params![
            agent,
            saved.spec.number,
            saved.name_any(),
            serde_json::to_string(&saved)?
        ],
    )?;
    tx.execute(
        "INSERT INTO run_revisions VALUES(?,?,?)",
        params![run, saved.name_any(), invocation],
    )?;
    tx.execute(
        "UPDATE live_pins SET revision=? WHERE run=?",
        params![saved.name_any(), run],
    )?;
    tx.execute("DELETE FROM pending_revision WHERE agent=?", [agent])?;
    tx.commit()?;
    Ok(())
}

pub async fn pin(
    app: &App,
    a: &Agent,
    r: &AgentRun,
    candidate: Option<Launch>,
) -> Result<AgentRevision> {
    let uid = r.uid().context("missing run UID")?;
    recover(app, &a.id()).await?;
    {
        let store = app.db.lock().await;
        crate::db::remember_agent(store.connection(), a)?;
        // Register the run name before a create. Recovery links the pin
        // inside the same transaction that commits the durable binding.
        track_pin(store.connection(), &uid, &r.name_any())?;
        if let Some(issuer) = &app.sts {
            issuer.register(store.connection(), a)?;
        }
        if let Some(existing) = for_run(store.connection(), &uid)? {
            let spec: String = store.connection().query_row(
                "SELECT invocation FROM run_revisions WHERE run=?",
                [&uid],
                |r| r.get(0),
            )?;
            ensure!(
                existing.spec.agent_uid == a.id()
                    && serde_json::from_str::<AgentRunSpec>(&spec)? == r.spec,
                "run binding changed"
            );
            return Ok(existing);
        }
        ensure!(
            r.status
                .as_ref()
                .and_then(|s| s.revision_ref.as_ref())
                .is_none(),
            "missing archived run binding"
        );
        let launch = candidate.context("missing revision candidate")?;
        let digest = launch.digest()?;
        let previous = latest(store.connection(), &a.id())?;
        let invocation = serde_json::to_string(&r.spec)?;
        if let Some(old) = previous.as_ref().filter(|v| v.spec.digest == digest) {
            store.connection().execute(
                "INSERT INTO run_revisions VALUES(?,?,?)",
                params![uid, old.name_any(), invocation],
            )?;
            track_pin(store.connection(), &uid, &r.name_any())?;
            return Ok(old.clone());
        }
        {
            let number = previous.map_or(1, |v| v.spec.number + 1);
            let name = format!("rev-{}-{number}-{}", &hash(&a.id())[..20], &digest[7..19]);
            let mut candidate = AgentRevision::new(
                &name,
                AgentRevisionSpec {
                    agent_uid: a.id(),
                    number,
                    digest,
                    agent_generation: a.metadata.generation,
                    configuration: launch,
                },
            );
            candidate.metadata.labels =
                Some(BTreeMap::from([("agents.grove/agent".into(), a.id())]));
            store.connection().execute(
                "INSERT INTO pending_revision VALUES(?,?,?,?)",
                params![a.id(), uid, invocation, serde_json::to_string(&candidate)?],
            )?;
        }
    }
    recover(app, &a.id()).await?;
    for_run(app.db.lock().await.connection(), &uid)?.context("revision missing after creation")
}

pub async fn inspect(app: &App, a: &Agent, st: &mut Status) -> Result<Option<AgentRevision>> {
    // Resolving a launch reads the deployment configuration from disk.
    let candidate = Launch::resolve(a).and_then(|l| l.digest());
    #[cfg(not(test))]
    if candidate.is_ok() && a.metadata.deletion_timestamp.is_none() {
        let cfg = runtime::settings()?;
        if cfg["providers"]["memory-git"].is_object() {
            st.memory_server = Some(runtime::repository::assign(
                app.db.lock().await.connection(),
                &cfg,
                &a.id(),
            )?);
        }
    }
    if candidate.is_err() {
        st.phase = "Invalid".into();
        st.reason = Some("InvalidConfiguration".into());
    }
    let store = app.db.lock().await;
    let db = store.connection();
    let Some(latest) = latest(db, &a.id())? else {
        return Ok(None);
    };
    st.latest_revision = Some(latest.reference());
    let active:Option<String>=db.query_row("SELECT uid FROM runs WHERE agent=? AND NOT EXISTS(SELECT 1 FROM hosted WHERE task=uid) AND phase NOT IN ('succeeded','failed','cancelled','lost')",[a.id()],|r|r.get(0)).optional()?;
    let mut serving = None;
    if let Some(uid) = active {
        serving = for_run(db, &uid)?;
        st.active_revision = serving.as_ref().map(|v| v.reference());
        st.active_run = Some(uid);
    }
    let compare = st
        .active_revision
        .as_ref()
        .unwrap_or_else(|| st.latest_revision.as_ref().unwrap());
    st.configuration_current = Some(candidate.ok().as_ref() == Some(&compare.digest));
    Ok(serving)
}

pub async fn serving(client: Client, mut a: Agent) -> Result<Agent> {
    if let Some(reference) = a.status.as_ref().and_then(|s| s.active_revision.as_ref()) {
        let rev = Api::<AgentRevision>::default_namespaced(client)
            .get(&reference.name)
            .await?;
        ensure!(
            rev.metadata.deletion_timestamp.is_none() && rev.reference() == *reference,
            "stale active revision"
        );
        rev.apply(&mut a)?;
    }
    Ok(a)
}

fn track_pin(db: &Connection, uid: &str, name: &str) -> Result<()> {
    db.execute(
        "INSERT OR REPLACE INTO live_pins(run,name,revision)
         VALUES(?1,?2,(SELECT revision FROM run_revisions WHERE run=?1))",
        params![uid, name],
    )?;
    Ok(())
}

// The watch supplies status references. Reconstruct the separate journal
// index once on startup for pins whose status write was interrupted.
async fn restore_pins(app: &App) -> Result<()> {
    let keys = app.inventory.initial_run_keys().await;
    for page in keys.chunks(128) {
        let store = app.db.lock().await;
        for (uid, name) in page {
            track_pin(store.connection(), uid, name)?;
        }
    }
    Ok(())
}

async fn retained(app: &App, revision: &str) -> Result<bool> {
    if app.inventory.revision_in_use(revision) {
        return Ok(true);
    }
    // A deleted or archived run may have missed its local cleanup. Bound
    // repair work per revision and defer deletion if more remains.
    for _ in 0..16 {
        let pin: Option<(String, String)> = app
            .db
            .lock()
            .await
            .connection()
            .query_row(
                "SELECT run,name FROM live_pins WHERE revision=? LIMIT 1",
                [revision],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((uid, name)) = pin else {
            // Check archived labels last. Archival publishes the label
            // before dropping the live pin.
            return Ok(!app
                .runs
                .list_metadata(
                    &kube::api::ListParams::default()
                        .labels(&format!("{}={revision}", crate::resources::RUN_REVISION))
                        .limit(1),
                )
                .await?
                .items
                .is_empty());
        };
        if app
            .runs
            .get_metadata_opt(&name)
            .await?
            .is_some_and(|run| run.uid().as_deref() == Some(&uid))
        {
            return Ok(true);
        }
        app.db
            .lock()
            .await
            .connection()
            .execute("DELETE FROM live_pins WHERE run=?", [uid])?;
    }
    Ok(true)
}

async fn collect(app: &App, cutoff: i64) -> Result<()> {
    let api = Api::<AgentRevision>::default_namespaced(app.client.clone());
    let mut cursor = (i64::MIN, String::new());
    loop {
        let candidates = {
            let store = app.db.lock().await;
            let mut q = store.connection().prepare(
                "SELECT superseded,name,snapshot FROM agent_revisions
                 WHERE superseded<=? AND (superseded,name)>(?,?) ORDER BY superseded,name LIMIT 32",
            )?;
            let rows = q
                .query_map(params![cutoff, cursor.0, cursor.1], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };
        if candidates.is_empty() {
            break;
        }
        for (at, name, data) in candidates {
            cursor = (at, name.clone());
            let rev: AgentRevision = serde_json::from_str(&data)?;
            let _key = app.db.revisions.lock(&rev.spec.agent_uid).await;
            if retained(app, &name).await? {
                continue;
            }
            let params = DeleteParams {
                preconditions: Some(Preconditions {
                    uid: rev.uid(),
                    resource_version: None,
                }),
                ..Default::default()
            };
            match api.delete(&name, &params).await {
                Ok(_) => (),
                Err(kube::Error::Api(e)) if e.code == 404 => (),
                Err(e) => return Err(e.into()),
            }
            app.db.lock().await.connection().execute(
                "UPDATE agent_revisions SET superseded=NULL WHERE name=?",
                [name],
            )?;
        }
    }
    Ok(())
}
pub fn start_gc(app: App) -> Result<()> {
    let seconds: i64 = std::env::var("GROVE_REVISION_RETENTION_SECONDS")
        .unwrap_or_else(|_| "0".into())
        .parse()?;
    ensure!(seconds >= 0, "negative retention");
    if seconds > 0 {
        tokio::spawn(async move {
            let mut timer =
                tokio::time::interval(std::time::Duration::from_secs(seconds.min(3600) as u64));
            let mut ready = false;
            loop {
                timer.tick().await;
                if !ready {
                    if let Err(e) = restore_pins(&app).await {
                        eprintln!("revision index initialization: {e}");
                        continue;
                    }
                    ready = true;
                }
                if let Err(e) = collect(&app, crate::reconcile::now() - seconds).await {
                    eprintln!("revision collection: {e}");
                }
            }
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{fixture, login};
    use agent_operator::lifecycle::Phase;
    use kube::api::ListParams;

    fn job(a: &Agent) -> AgentRunSpec {
        AgentRunSpec::new(Invocation::named(a.id(), "test".into()))
    }
    fn reference(r: &AgentRun) -> Reference {
        r.status.as_ref().unwrap().revision_ref.clone().unwrap()
    }

    #[tokio::test]
    async fn gc_uses_live_pins_and_bounded_archive_probes_after_restart() -> Result<()> {
        use kube::runtime::watcher::Event;
        let (mut app, objects, _) = fixture().await;
        let owner = app.agents.get(ROOT).await?;
        let first = app.submit("first", job(&owner), &owner).await?;
        let old = reference(&first);
        objects.lock().await.get_mut("agents/shepherd").unwrap()["spec"]["runtime"] =
            json!({"model":"changed"});
        app.submit("second", job(&owner), &owner).await?;
        let mut early = first.clone();
        early.status = None;
        objects
            .lock()
            .await
            .insert("agentruns/first".into(), json!(early));
        let mut snapshot = vec![early];
        for n in 0..2048 {
            let key = format!("neighbor-{n}");
            let mut r = AgentRun::new(
                &key,
                AgentRunSpec::new(Invocation::named(key.clone(), "work".into())),
            );
            r.metadata.uid = Some(key);
            snapshot.push(r);
        }
        app.inventory.runs(Event::Restarted(snapshot));
        app.db
            .lock()
            .await
            .connection()
            .execute("DELETE FROM live_pins", [])?;
        restore_pins(&app).await?;
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let requests = seen.clone();
        let k = objects.clone();
        let db = app.db.clone();
        app.runs = Api::default_namespaced(Client::new(
            tower::service_fn(move |req: axum::http::Request<kube::client::Body>| {
                assert!(db.try_lock().is_ok());
                let uri = req.uri();
                if uri.path().ends_with("/agentruns") {
                    let params =
                        axum::extract::Query::<BTreeMap<String, String>>::try_from_uri(uri)
                            .unwrap();
                    assert_eq!(params["limit"], "1");
                    assert!(params["labelSelector"].starts_with(crate::resources::RUN_REVISION));
                }
                requests
                    .lock()
                    .unwrap()
                    .push(uri.path().rsplit('/').next().unwrap().to_owned());
                crate::tests::serve(k.clone(), req)
            }),
            "test-namespace",
        ));
        let api = Api::<AgentRevision>::default_namespaced(app.client.clone());
        collect(&app, i64::MAX).await?;
        assert_eq!(*seen.lock().unwrap(), ["first"]);
        assert!(api.get_opt(&old.name).await?.is_some());
        // A status-only reference protects a run independently of the journal.
        app.inventory.runs(Event::Applied(first.clone()));
        app.db
            .lock()
            .await
            .connection()
            .execute("DELETE FROM live_pins", [])?;
        collect(&app, i64::MAX).await?;
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert!(api.get_opt(&old.name).await?.is_some());
        app.inventory.runs(Event::Deleted(first));
        objects.lock().await.remove("agentruns/first");
        collect(&app, i64::MAX).await?;
        assert_eq!(*seen.lock().unwrap(), ["first", "agentruns"]);
        assert!(api.get_opt(&old.name).await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_creation_rollback_and_retained_runs() -> Result<()> {
        let (app, k, _) = fixture().await;
        let a = app.agents.get(ROOT).await?;
        let api = Api::<AgentRevision>::default_namespaced(app.client.clone());
        let (first, second) = tokio::try_join!(
            app.submit("first", job(&a), &a),
            app.submit("second", job(&a), &a)
        )?;
        let one = reference(&first);
        assert_eq!(one, reference(&second));
        assert_eq!(one.number, 1);
        let spec = json!(a.spec);
        k.lock().await.get_mut("agents/shepherd").unwrap()["spec"]["runtime"] =
            json!({"model":"different"});
        let third = app.submit("third", job(&a), &a).await?;
        let two = reference(&third);
        k.lock().await.get_mut("agentruns/third").unwrap()["status"]["phase"] = json!("Failed");
        let retry = app.submit("retry", job(&a), &a).await?;
        assert_eq!(reference(&retry), two);
        assert_eq!(two.number, 2);
        assert_ne!(one.digest, two.digest);
        // A retried create (e.g. after losing the response) must use the original pin.
        assert_eq!(reference(&app.submit("first", job(&a), &a).await?), one);
        k.lock().await.get_mut("agents/shepherd").unwrap()["spec"] = spec;
        let three = reference(&app.submit("fourth", job(&a), &a).await?);
        assert_eq!(three.number, 3);
        assert_eq!(one.digest, three.digest);
        assert_ne!(one.uid, three.uid);
        for mut r in [first.clone(), second] {
            r.status.as_mut().unwrap().phase = "Succeeded".into();
            app.run(&r, std::slice::from_ref(&a), &mut Default::default(), &[])
                .await?;
            assert_eq!(
                app.runs.get(&r.name_any()).await?.labels()[crate::resources::RUN_REVISION],
                one.name
            );
        }
        collect(&app, i64::MAX).await?;
        assert_eq!(api.list(&ListParams::default()).await?.items.len(), 3);
        k.lock()
            .await
            .retain(|name, _| !name.starts_with("agentruns/"));
        collect(&app, 0).await?;
        assert_eq!(api.list(&ListParams::default()).await?.items.len(), 3);
        collect(&app, i64::MAX).await?;
        let kept = api.list(&ListParams::default()).await?.items;
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].reference(), three);
        assert_eq!(
            for_run(app.db.lock().await.connection(), &first.uid().unwrap())?
                .unwrap()
                .reference(),
            one
        );
        let record = audit(app.db.lock().await.connection(), &first.uid().unwrap())?;
        assert_eq!(record["revision"]["metadata"]["uid"], one.uid);
        assert_eq!(record["runSpec"]["invocation"]["task"], "test");
        Ok(())
    }

    #[tokio::test]
    async fn lost_create_response_is_recovered_before_next_transition() -> Result<()> {
        let (app, k, _) = fixture().await;
        let a = app.agents.get(ROOT).await?;
        let first = app.submit("first", job(&a), &a).await?;
        let one = reference(&first);
        // Recreate the boundary immediately after Kubernetes accepted the CR,
        // before the transaction that commits its UID and the run binding.
        {
            let store = app.db.lock().await;
            let db = store.connection();
            db.execute("INSERT INTO pending_revision SELECT a.agent,r.run,r.invocation,a.snapshot FROM agent_revisions a JOIN run_revisions r ON r.revision=a.name",[])?;
            db.execute("DELETE FROM run_revisions", [])?;
            db.execute("DELETE FROM agent_revisions", [])?;
        }
        k.lock().await.get_mut("agents/shepherd").unwrap()["spec"]["runtime"] =
            json!({"model":"next"});
        let two = reference(&app.submit("second", job(&a), &a).await?);
        assert_eq!(two.number, 2);
        assert_eq!(
            for_run(app.db.lock().await.connection(), &first.uid().unwrap())?
                .unwrap()
                .reference(),
            one
        );
        Ok(())
    }

    #[tokio::test]
    async fn profile_changes_are_pinned_and_conflicts_prevent_wake() -> Result<()> {
        use kube::runtime::watcher::Event;
        let (app, _, _) = fixture().await;
        let profile = |text: &str| {
            AgentProfile::new(
                "revision-test",
                serde_json::from_value(json!({
                    "profiles":["test-send"],"hints":[{"title":"Filesystem","text":text}]
                }))
                .unwrap(),
            )
        };
        profile::apply(Event::Applied(profile("First")));
        let mut a = app
            .create_agent(
                "consumer",
                Definition {
                    instructions: "work".into(),
                    profiles: vec!["revision-test".into()],
                    ..Default::default()
                },
                &app.root,
                &app.root,
            )
            .await?;
        let initial = app.submit("initial", job(&a), &a).await?;
        let mut pinned = a.clone();
        let rev = for_run(app.db.lock().await.connection(), &initial.uid().unwrap())?.unwrap();
        profile::apply(Event::Applied(profile("Second")));
        rev.apply(&mut pinned)?;
        assert_eq!(
            runtime::launch_data(&pinned, &initial, None, &Default::default())["hints"][0]["text"],
            "First"
        );
        let updated = Launch::resolve(&a)?;
        assert_eq!(updated.hints[0].text, "Second");
        assert_ne!(rev.spec.digest, updated.digest()?);
        a.spec
            .definition
            .disallow
            .capabilities
            .push("message.send".into());
        let a = app
            .agents
            .replace("consumer", &PostParams::default(), &a)
            .await?;
        assert!(app.reconcile_agent(&a, &[], &[], &[]).await?.is_none());
        let status = app.agents.get("consumer").await?.status.unwrap();
        assert_eq!(status.phase, "Invalid");
        assert_eq!(status.latest_revision, Some(reference(&initial)));
        profile::apply(Event::Deleted(profile("Second")));
        assert!(Launch::resolve(&a).is_err());
        assert!(pinned
            .caps()?
            .contains(&agent_operator::authority::Cap::MessageSend));
        Ok(())
    }

    #[tokio::test]
    async fn invalid_wake_keeps_mail_and_never_falls_back() -> Result<()> {
        let (app, _, _) = fixture().await;
        let mut a = app
            .create_agent(
                "reviewer",
                Definition {
                    instructions: "observe".into(),
                    ..Default::default()
                },
                &app.root,
                &app.root,
            )
            .await?;
        let original = app.submit("first", job(&a), &a).await?;
        app.db
            .lock()
            .await
            .human_send("human:alice", &a.id(), "pending")?;
        a.spec.services = vec!["nonexistent".into()];
        let a = app
            .agents
            .replace("reviewer", &PostParams::default(), &a)
            .await?;
        assert!(app.reconcile_agent(&a, &[], &[], &[]).await?.is_none());
        let st = app.agents.get("reviewer").await?.status.unwrap();
        assert_eq!(st.phase, "Invalid");
        assert_eq!(st.latest_revision, Some(reference(&original)));
        assert_eq!(st.configuration_current, Some(false));
        assert!(
            crate::db::pending(&*app.db.lock().await, &a.id(), crate::reconcile::now())?.is_some()
        );
        assert_eq!(app.runs.list(&Default::default()).await?.items.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn running_revision_survives_edits_and_revocation_still_applies() -> Result<()> {
        let (app, _, _) = fixture().await;
        let mut a = app
            .create_agent(
                "reviewer",
                Definition {
                    instructions: "observe".into(),
                    hints: vec![Hint {
                        title: "Tools".into(),
                        text: "Pinned".into(),
                    }],
                    profiles: vec!["test-send".into()],
                    ..Default::default()
                },
                &app.root,
                &app.root,
            )
            .await?;
        a.spec.services = vec!["example".into()];
        a.spec.runtime = Some(RuntimePolicy {
            mode: Mode::Persistent,
            model: Some("original".into()),
            ..Default::default()
        });
        let a = app
            .agents
            .replace("reviewer", &PostParams::default(), &a)
            .await?;
        let mut spec = job(&a);
        spec.persistent = true;
        let run = app.submit("resident", spec, &a).await?;
        let uid = run.uid().unwrap();
        let token = login(&mut *app.db.lock().await, &a, &uid);
        let mut edited = a.clone();
        edited.spec.definition.instructions = "different".into();
        edited.spec.definition.hints[0].text = "Updated".into();
        edited.spec.runtime.as_mut().unwrap().model = Some("next".into());
        edited.spec.services = vec!["viewer".into()];
        let edited = app
            .agents
            .replace("reviewer", &PostParams::default(), &edited)
            .await?;
        let mut workers = crate::reconcile::Workers::new();
        workers.insert(uid.clone(), tokio::spawn(std::future::pending()));
        app.run(&run, std::slice::from_ref(&edited), &mut workers, &[])
            .await?;
        workers[&uid].abort();
        assert_eq!(app.db.lock().await.phase(&uid)?, Phase::Running);
        app.reconcile_agent(&edited, &[], &[], std::slice::from_ref(&run))
            .await?;
        let mut live = app.agents.get("reviewer").await?;
        let status = live.status.as_ref().unwrap();
        assert_eq!(status.configuration_current, Some(false));
        assert_eq!(status.active_revision, Some(reference(&run)));
        let pinned = serving(app.client.clone(), live.clone()).await?;
        assert_eq!(pinned.companion_names(), vec!["example"]);
        assert_eq!(pinned.application_ports()?["app"], 4500);
        assert!(!pinned.selected()?.contains_key("viewer"));
        let launch = runtime::launch_data(&pinned, &run, None, &pinned.inference()?);
        assert_eq!(launch["instructions"], "observe");
        assert_eq!(launch["hints"], json!([{"title":"Tools","text":"Pinned"}]));
        assert_eq!(launch["model"], "original");
        crate::api::dispatch(&app, &token, json!({"action":"get_self"})).await?;
        live.spec.revoked.push("message.send".into());
        app.agents
            .replace("reviewer", &PostParams::default(), &live)
            .await?;
        assert!(
            crate::api::dispatch(&app, &token, json!({"action":"get_self"}))
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn image_override_is_scoped_and_pinned_across_rollback() -> Result<()> {
        let (app, _, _) = fixture().await;
        let neighbor = app.agents.get(ROOT).await?;
        let before = Launch::resolve(&neighbor)?.digest()?;
        let mut a = app
            .create_agent(
                "canary",
                Definition {
                    instructions: "observe".into(),
                    ..Default::default()
                },
                &app.root,
                &app.root,
            )
            .await?;
        let default = Launch::resolve(&a)?;
        assert!(json!(a.spec).get("image").is_none());
        for bad in [
            "",
            "--policy",
            "/tmp/image.tar",
            "../image",
            "repo:test extra",
            "a@sha256:abc",
        ] {
            a.spec.image = Some(bad.into());
            assert!(Launch::resolve(&a).is_err(), "{bad}");
        }
        a.spec.image = Some("localhost:5000/grove/codex:fix-403".into());
        let tagged = Launch::resolve(&a)?;
        assert_ne!(tagged.digest()?, default.digest()?);
        let image = format!("registry.example/grove-codex@sha256:{}", "a".repeat(64));
        a.spec.image = Some(image.clone());
        let a = app
            .agents
            .replace("canary", &PostParams::default(), &a)
            .await?;
        let run = app.submit("test-image", job(&a), &a).await?;
        let rev = for_run(app.db.lock().await.connection(), &run.uid().unwrap())?.unwrap();
        let mut expected = default.settings.clone();
        expected["image"] = json!(image);
        assert_eq!(rev.spec.configuration.settings, expected);
        let mut reverted = a;
        reverted.spec.image = None;
        let mut reverted = app
            .agents
            .replace("canary", &PostParams::default(), &reverted)
            .await?;
        assert_eq!(Launch::resolve(&reverted)?.digest()?, default.digest()?);
        rev.apply(&mut reverted)?;
        assert_eq!(reverted.settings()?, expected);
        assert_eq!(
            Launch::resolve(&app.agents.get(ROOT).await?)?.digest()?,
            before
        );
        Ok(())
    }

    #[tokio::test]
    async fn sandbox_sizes_are_pinned_without_changing_legacy_digests() -> Result<()> {
        let (app, _, _) = fixture().await;
        let neighbor = app.agents.get(ROOT).await?;
        let before = Launch::resolve(&neighbor)?.digest()?;
        let mut a = app
            .create_agent(
                "sized",
                Definition {
                    instructions: "observe".into(),
                    ..Default::default()
                },
                &app.root,
                &app.root,
            )
            .await?;
        let old = Launch::resolve(&a)?;
        assert!(serde_json::to_value(&old)?.get("resources").is_none());
        let mut sizes = a.allocation()?;
        sizes.tools.cpu_millis = 350;
        sizes.agent.memory_mib = 1024;
        a.spec.resources = Some(sizes);
        let launch = Launch::resolve(&a)?;
        let digest = launch.digest()?;
        assert_ne!(digest, old.digest()?);
        let revision = AgentRevision::new(
            "test",
            AgentRevisionSpec {
                agent_uid: a.id(),
                number: 2,
                digest,
                agent_generation: None,
                configuration: launch,
            },
        );
        a.spec.resources = None;
        revision.apply(&mut a)?;
        assert_eq!(a.allocation()?, sizes);
        assert_eq!(
            Launch::resolve(&app.agents.get(ROOT).await?)?.digest()?,
            before
        );
        Ok(())
    }

    #[tokio::test]
    async fn reporting_is_pinned_even_for_a_private_companion_upstream() -> Result<()> {
        let (app, _, _) = fixture().await;
        let mut a = app.agents.get(ROOT).await?;
        a.spec.services = vec!["example".into(), "viewer".into()];
        let mut config = Launch::resolve(&a)?;
        assert!(a.reported_services()?.is_empty());
        let automatic = config.digest()?;
        config.catalog.get_mut("app").unwrap().readiness = services::Readiness::Reported;
        let digest = config.digest()?;
        assert_ne!(automatic, digest);
        let revision = AgentRevision::new(
            "test",
            AgentRevisionSpec {
                agent_uid: a.id(),
                number: 2,
                digest,
                agent_generation: None,
                configuration: config,
            },
        );
        revision.apply(&mut a)?;
        assert_eq!(a.reported_services()?, ["app"]);
        assert!(!a.selected()?.contains_key("app"));
        Ok(())
    }

    #[tokio::test]
    async fn port_change_alone_changes_digest_and_foreign_agent_is_rejected() -> Result<()> {
        let (app, _, _) = fixture().await;
        let mut a = app.agents.get(ROOT).await?;
        a.spec.services = vec!["viewer".into()];
        let mut config = Launch::resolve(&a)?;
        let old = config.digest()?;
        config.catalog.get_mut("viewer").unwrap().target = services::Target::Agent { port: 9999 };
        let digest = config.digest()?;
        assert_ne!(old, digest);
        let rev = AgentRevision::new(
            "test",
            AgentRevisionSpec {
                agent_uid: a.id(),
                number: 2,
                digest,
                agent_generation: None,
                configuration: config,
            },
        );
        rev.apply(&mut a)?;
        assert_eq!(a.application_ports()?["viewer"], 9999);
        a.metadata.uid = Some("another".into());
        assert!(rev.apply(&mut a).is_err());
        Ok(())
    }
}
