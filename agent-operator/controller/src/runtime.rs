//! Detached OpenShell workloads. The runtime and tools use distinct OpenShell grants.
mod admission;
pub(crate) mod archive;
pub(crate) mod bootstrap;
mod direct;
pub(crate) mod handoff;
mod inference;
pub(crate) mod pairs;
pub(crate) mod plan;
pub(crate) mod pool;
mod published;
pub(crate) mod repository;
pub(crate) mod statistics;
pub(crate) use published::published_memory;

mod stream;
use crate::{
    artifacts, db,
    resources::*,
    workload::{Group, Member},
    App,
};
use agent_operator::{
    lifecycle::{Event, Outcome, Phase},
    status::{self, Invocation, Mode, Progress, Runtime},
    store::Store,
};
use anyhow::{anyhow, ensure, Context, Result};
pub(crate) use inference::Inference;
use k8s_openapi::api::core::v1::PersistentVolumeClaim;
use kube::{
    api::{Patch, PatchParams, PostParams},
    Api, ResourceExt,
};
use rusqlite::params;
use serde_json::{json, Value};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{process::Command, time::timeout};
use uuid::Uuid;
const CLI: &str = "/tools/openshell";
const ATTEMPT: &str = "runtime.grove/attempt";
const RUN: &str = "runtime.grove/run";

pub(crate) fn settings() -> Result<Value> {
    Ok(serde_json::from_slice(&std::fs::read(
        "/framework/pairs.json",
    )?)?)
}
fn cli() -> Command {
    let mut c = Command::new(CLI);
    c.kill_on_drop(true)
        .args([
            "--gateway",
            "grove",
            "--workspace",
            &std::env::var("WORKSPACE").expect("workspace"),
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    c
}
async fn output(c: &mut Command) -> Result<Vec<u8>> {
    let result = timeout(Duration::from_secs(120), c.output()).await??;
    ensure!(result.status.success(), "OpenShell operation failed");
    Ok(result.stdout)
}
pub(crate) async fn get(args: &[&str]) -> Result<Value> {
    Ok(serde_json::from_slice(
        &output(cli().args(args).args(["-o", "json"])).await?,
    )?)
}
pub(crate) async fn expose(sandbox: &str, name: &str, port: u16) -> Result<()> {
    output(cli().args(["service", "expose", sandbox, &port.to_string(), name])).await?;
    Ok(())
}
async fn gateway() -> Result<()> {
    let dir = Path::new("/profile/.config/openshell/gateways/grove");
    std::fs::create_dir_all(dir)?;
    if !dir.join("mtls").exists() {
        std::os::unix::fs::symlink("/tls", dir.join("mtls"))?;
    }
    output(Command::new(CLI).args([
        "gateway",
        "add",
        "--name",
        "grove",
        "--local",
        &std::env::var("GATEWAY")?,
    ]))
    .await?;
    Ok(())
}

pub async fn init() -> Result<()> {
    let mut cfg = settings()?;
    Inference::deployment()?.configure_network(&mut cfg)?;
    ensure!(
        cfg["runtime"].is_string()
            && cfg["template"].is_string()
            && cfg["agentBinaries"].is_array()
            && cfg["agentNetwork"].is_object()
            && cfg["toolBindings"].is_object()
            && cfg["entrypoint"]
                .as_array()
                .is_some_and(|v| !v.is_empty() && v.iter().all(Value::is_string)),
        "invalid workload settings"
    );
    ensure!(
        cfg["workspace"] == std::env::var("WORKSPACE")?,
        "workspace mismatch"
    );
    gateway().await?;
    for kind in ["agent-operator", "grove-runtime"] {
        let path = format!("/framework/{kind}.yaml");
        let file = path.as_str();
        if get(&["provider", "profile", "export", kind]).await.is_err() {
            output(cli().args(["provider", "profile", "import", "--file", file])).await?;
        }
        let expected: Value = serde_yaml::from_slice(&std::fs::read(file)?)?;
        let binaries = expected["binaries"]
            .as_array()
            .context("missing provider binaries")?
            .iter()
            .map(|b| b["path"].as_str().context("invalid provider binary"))
            .collect::<Result<Vec<_>>>()?;
        let actual = get(&["provider", "profile", "export", kind]).await?;
        ensure!(
            actual["endpoints"] == expected["endpoints"]
                && actual["credentials"][0]["env_vars"] == expected["credentials"][0]["env_vars"]
                && actual["scope"] == "workspace"
                && !binaries.is_empty()
                && actual["binaries"] == json!(binaries),
            "operator provider drift"
        );
    }
    Ok(())
}
pub(crate) fn tools(a: &Agent, cfg: &Value) -> Result<String> {
    selected_tools(&a.caps()?, cfg)
}
pub(crate) fn selected_tools(
    grants: &[agent_operator::authority::Cap],
    cfg: &Value,
) -> Result<String> {
    let bindings = cfg["toolBindings"]
        .as_object()
        .context("missing tool bindings")?;
    let mut selected = vec!["agents"];
    for &c in grants {
        if let Some(tool) = bindings.get(&label(c)) {
            let name = tool.as_str().context("invalid tool binding")?;
            ensure!(
                !name.is_empty()
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
                "invalid tool name"
            );
            selected.push(name);
        }
    }
    selected.sort_unstable();
    selected.dedup();
    Ok(selected.join("."))
}
fn sandbox(id: &str) -> String {
    format!("t-{id}")
}
// Also harden previously captured revisions before submitting a sandbox.
fn filesystem_policy(cfg: &Value, name: &str) -> Value {
    let mut policy = cfg[name].clone();
    if cfg["pool"].is_object() {
        policy["landlock"]["compatibility"] = json!("hard_requirement");
        policy["filesystem_policy"]["include_workdir"] = json!(false);
    }
    policy
}
// The gateway reports the effective policy. A policy submitted successfully
// can still differ from the policy attached to the actual sandbox.
fn check_filesystem(live: &Value, expected: &Value) -> Result<()> {
    let fs = &expected["filesystem_policy"];
    ensure!(
        expected["landlock"]["compatibility"] == "hard_requirement"
            && live["landlock"] == expected["landlock"]
            && fs["include_workdir"] == false
            && fs["read_write"]
                .as_array()
                .is_some_and(|paths| !paths.is_empty())
            && live["filesystem_policy"] == *fs,
        "pooled sandbox filesystem policy mismatch"
    );
    Ok(())
}

fn policy(cfg: &Value, target: &str, port: u16) -> Value {
    let mut p = filesystem_policy(cfg, "policy");
    p["filesystem_policy"]["read_write"]
        .as_array_mut()
        .unwrap()
        .retain(|v| v != "/ipc");
    p["network_policies"] = cfg["agentNetwork"].clone();
    p["network_policies"]["agent-tools"] = json!({"name":"agent-tools","binaries":cfg["agentBinaries"],
 "endpoints":[{"host":target,"port":port,"protocol":"rest","enforcement":"enforce",
 "rules":[{"allow":{"method":"GET","path":"/inventory"}},{"allow":{"method":"POST","path":"/mcp/**"}}]}]});
    p
}
fn owner_policy(cfg: &Value, target: &str, port: u16, run: &str, split: bool) -> Result<Value> {
    let mut p = policy(cfg, target, port);
    if split {
        let rules = if cfg["additionalServer"]["inventory"] == true {
            p["network_policies"]["agent-tools"]["endpoints"][0]["rules"].clone()
        } else {
            json!([{"allow":{"method":"POST","path":"/mcp"}}])
        };
        p["network_policies"]["site-tools"] = json!({"name":"site-tools","binaries":cfg["agentBinaries"],
            "endpoints":[{"host":direct::site_endpoint(cfg,run)?,"port":direct::PORT,"protocol":"rest","enforcement":"enforce","rules":rules}]});
    }
    Ok(p)
}
fn placement<'a>(cfg: &'a Value, claim: &str) -> &'a Value {
    cfg["homeNodes"].get(claim).unwrap_or(&cfg["node"])
}
const LAYOUT: &str = "agents.grove/home-layout";
const PRIVATE_HOME: &str = "private-v1";
fn driver(cfg: &Value, claim: &str, class: Option<&str>) -> Value {
    let mut volumes = vec![];
    let mut mounts = vec![];
    for (key, pvc, path, ro) in [
        ("home", claim, "/sandbox/data", false),
        (
            "runtime",
            cfg["runtime"].as_str().unwrap(),
            "/runtime",
            true,
        ),
        (
            "template",
            cfg["template"].as_str().unwrap(),
            "/template",
            true,
        ),
    ] {
        if pvc.is_empty() {
            continue;
        }
        volumes
            .push(json!({"name":key,"persistent_volume_claim":{"claim_name":pvc,"read_only":ro}}));
        let mut mount = json!({"name":key,"mount_path":path,"read_only":ro});
        if key == "home" {
            mount["sub_path"] = json!("private");
        }
        mounts.push(mount);
    }
    mounts.push(json!({"name":"home","mount_path":"/sandbox/data/memory","sub_path":"memory","read_only":true}));
    let mut pod = json!({"node_selector":{"kubernetes.io/hostname":placement(cfg,claim)}});
    if let Some(name) = class {
        pod["runtime_class_name"] = json!(name);
        if name == "grove-nvidia" {
            // A physical GPU and an OpenShell time slice have the same resource key.
            pod["node_selector"]["agents.grove/gpu-mode"] = json!("time-slicing");
        }
    }
    json!({"kubernetes":{"pod":pod,"volumes":volumes,"containers":{"agent":{"volume_mounts":mounts}}}})
}
fn home_driver(
    cfg: &Value,
    claim: &str,
    class: Option<&str>,
    uid: &str,
    pooled: bool,
    workload: &str,
) -> Result<Value> {
    let mut d = driver(cfg, claim, class);
    if pooled {
        let root = pool::path(uid)?;
        for m in d["kubernetes"]["containers"]["agent"]["volume_mounts"]
            .as_array_mut()
            .context("home mounts")?
        {
            if m["name"] == "home" {
                m["sub_path"] = json!(format!(
                    "{root}/{}",
                    if m["read_only"] == true {
                        "memory"
                    } else {
                        "private"
                    }
                ));
            }
        }
    }
    let slot = if cfg["bindings"][workload].is_object() {
        workload
    } else {
        "*"
    };
    if let Some(dirs) = cfg["toolProfiles"][slot]["writableDirs"].as_array() {
        for dir in dirs {
            let dir = dir.as_str().context("invalid directory")?;
            ensure!(
                !dir.is_empty()
                    && !matches!(
                        dir,
                        "private" | "history" | "memory" | "audit-core" | "audit-site"
                    )
                    && dir.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
                "invalid shared directory"
            );
            let sub = if pooled {
                format!("{}/{dir}", pool::path(uid)?)
            } else {
                dir.to_owned()
            };
            d["kubernetes"]["containers"]["agent"]["volume_mounts"].as_array_mut().context("mounts")?.push(json!({"name":"home","mount_path":format!("/sandbox/data/{dir}"),"sub_path":sub,"read_only":true}));
        }
    }
    if handoff::enabled(cfg) {
        ensure!(pooled, "launcher requires pooled storage");
        d["kubernetes"]["containers"]["agent"]["volume_mounts"].as_array_mut().context("mounts")?.push(
            json!({"name":"home","mount_path":handoff::BINARY,"sub_path":"bootstrap/grove-init","read_only":true}));
    }
    Ok(d)
}
async fn pvc(
    app: &App,
    a: &Agent,
    run: &str,
    grants: &str,
) -> Result<(String, String, Option<(u64, String)>)> {
    crate::identity::bind(app.db.lock().await.connection(), a)?;
    let name = a.workload();
    let claim = a
        .binding()
        .map_or_else(|| format!("task-{name}-home"), |b| b.claim.clone());
    let api: Api<PersistentVolumeClaim> = Api::default_namespaced(app.client.clone());
    let ws = std::env::var("WORKSPACE")?;
    let cfg = a.settings()?;
    ensure!(
        cfg["pool"] == settings()?["pool"],
        "refresh revision after storage change"
    );
    if cfg["pool"].is_object() {
        return pool::acquire(app, a, &cfg, run, grants).await;
    }
    ensure!(
        !app.db.lock().await.connection().query_row(
            "SELECT EXISTS(SELECT 1 FROM home_shards WHERE agent=?)",
            [a.id()],
            |r| r.get::<_, bool>(0)
        )?,
        "pooled home requires pooled storage"
    );
    let obj=match api.get_opt(&claim).await?{
 Some(v)=>v,
 None if a.binding().is_some()=>anyhow::bail!("registered home missing"),
 None=>api.create(&PostParams::default(),&serde_json::from_value(json!({
 "metadata":{"name":claim,"annotations":{(LAYOUT):PRIVATE_HOME},"labels":{"openshell.ai/sandbox-attachable-workspace":ws,"openshell.ai/sandbox-attachable":"true",("runtime.grove/task"):name,("agents.grove/agent"):a.id()}},
 "spec":{"storageClassName":cfg["homeStorageClass"],"accessModes":["ReadWriteOnce"],"resources":{"requests":{"storage":cfg["homeSize"]}}}
 }))?).await?
 };
    let uid = obj.uid().unwrap();
    ensure!(
        a.binding().map_or_else(
            || obj.labels().get("agents.grove/agent") == Some(&a.id()),
            |b| b.pvc == uid
        ) && obj
            .annotations()
            .get("agents.grove/agent")
            .is_none_or(|v| *v == a.id())
            && (a.binding().is_some() || obj.labels().get("runtime.grove/task") == Some(&name))
            && obj
                .labels()
                .get("openshell.ai/sandbox-attachable-workspace")
                == Some(&ws)
            && obj.metadata.deletion_timestamp.is_none(),
        "home mismatch"
    );
    ensure!(
        obj.annotations().get(LAYOUT).map(String::as_str) == Some(PRIVATE_HOME),
        "invalid private home layout"
    );
    api.patch(&claim,&PatchParams::default(),&Patch::Merge(json!({"metadata":{"resourceVersion":obj.resource_version(),"annotations":{("agents.grove/agent"):a.id(),("agents.grove/run"):run,("agents.grove/tools"):grants}}}))).await?;
    Ok((claim, uid, None))
}
pub(crate) fn concurrency() -> Result<usize> {
    let limit = match std::env::var("GROVE_SANDBOX_CONCURRENCY") {
        Ok(v) => v.parse::<usize>().context("invalid sandbox concurrency")?,
        Err(std::env::VarError::NotPresent) => 4,
        Err(e) => return Err(e.into()),
    };
    ensure!(
        (1..=64).contains(&limit),
        "sandbox concurrency must be 1..64"
    );
    Ok(limit)
}

// The caller owns the workload name until cleanup or replacement has completed.
async fn cleanup(app: &App, id: &str, agent: &str, run: &str) -> Result<bool> {
    crate::companions::remove(app, run).await?;
    if !crate::companions::tracked(app, run).await?.is_empty() {
        return Ok(false);
    }
    let name = sandbox(id);

    let observed = {
        let _slot = app.pairs.slots.acquire().await?;
        pairs::lookup(app, &name).await?
    };
    if let Some(row) = observed {
        ensure!(
            row["labels"][RUN] == run && row["workspace"] == std::env::var("WORKSPACE")?,
            "foreign sandbox"
        );
        let owner = row["id"]
            .as_str()
            .ok_or_else(|| anyhow!("missing sandbox identity"))?;
        ensure!(row["labels"]["agents.grove/agent"]==agent && app.db.lock().await.connection().query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM workloads WHERE run=? AND sandbox IS NOT NULL AND sandbox!=?)",
            [run,owner],|r|r.get::<_,bool>(0))?, "sandbox identity changed");
        let uid = Uuid::parse_str(owner)?;
        let keys = direct::names(&row, uid)?;
        let mut _peers = Vec::new();
        for key in &keys {
            _peers.push(app.pairs.lock(key).await);
        }
        let _slot = app.pairs.slots.acquire().await?;
        for key in keys {
            let live = pairs::lookup(app, &name).await?.context("owner gone")?;
            ensure!(
                live["id"] == owner && live["labels"] == row["labels"],
                "owner changed during cleanup"
            );
            if let Some(peer) = pairs::lookup(app, &key).await? {
                pairs::remove(
                    &key,
                    app,
                    uid,
                    Uuid::parse_str(peer["id"].as_str().context("peer id")?)?,
                )
                .await?;
            }
        }
        output(cli().args(["sandbox", "delete", &name]))
            .await
            .context("delete task sandbox")?;
    } else {
        // The main sandbox may have vanished before its paired tools.
        let pinned: Option<String> = app.db.lock().await.connection().query_row(
            "SELECT (SELECT sandbox FROM workloads WHERE run=?)",
            [run],
            |r| r.get(0),
        )?;
        if let Some(owner) = pinned {
            let uid = Uuid::parse_str(&owner)?;
            for key in [
                pairs::name(uid),
                direct::peer(run)?,
                direct::site_peer(run)?,
            ] {
                let _peer = app.pairs.lock(&key).await;
                let _slot = app.pairs.slots.acquire().await?;
                if let Some(peer) = pairs::lookup(app, &key).await? {
                    pairs::remove(
                        &key,
                        app,
                        uid,
                        Uuid::parse_str(peer["id"].as_str().context("peer id")?)?,
                    )
                    .await?;
                    return Ok(false);
                }
            }
        }
    }
    let _slot = app.pairs.slots.acquire().await?;
    revoke(run).await?;
    Ok(true)
}
// Validate both provider kinds from one stable scan. Deleting a provider
// during pagination can move the second one across a page boundary.
fn collect_providers(
    run: &str,
    inventory: &Value,
    found: &mut std::collections::BTreeSet<String>,
) -> Result<()> {
    for (prefix, kind) in [("run", "agent-operator"), ("runtime", "grove-runtime")] {
        let name = format!("{prefix}-{run}");
        for row in inventory["providers"]
            .as_array()
            .context("inventory")?
            .iter()
            .filter(|p| p["name"] == name)
        {
            ensure!(row["type"] == kind, "wrong provider");
            found.insert(name.clone());
        }
    }
    Ok(())
}

async fn revoke(run: &str) -> Result<()> {
    let mut found = std::collections::BTreeSet::new();
    let mut pages = std::collections::HashSet::new();
    let mut token = String::new();
    loop {
        let mut args = vec!["provider", "list"];
        if !token.is_empty() {
            args.extend(["--page-token", &token]);
        }
        let inventory = get(&args).await?;
        collect_providers(run, &inventory, &mut found)?;
        let next = inventory["next_page_token"].as_str().unwrap_or_default();
        if next.is_empty() || found.len() == 2 {
            break;
        }
        ensure!(pages.insert(next.to_owned()), "provider pagination");
        token = next.into();
    }
    for provider in found {
        output(cli().args(["provider", "delete", &provider]))
            .await
            .context("revoke run provider")?;
    }
    Ok(())
}

#[test]
fn run_providers_match_exact_names_and_types_across_pages() -> Result<()> {
    let mut found = std::collections::BTreeSet::new();
    collect_providers(
        "abc",
        &json!({"providers":[{"name":"run-abcd","type":"agent-operator"},{"name":"runtime-abc","type":"grove-runtime"}]}),
        &mut found,
    )?;
    collect_providers(
        "abc",
        &json!({"providers":[{"name":"run-abc","type":"agent-operator"}]}),
        &mut found,
    )?;
    assert_eq!(
        found.into_iter().collect::<Vec<_>>(),
        ["run-abc", "runtime-abc"]
    );
    assert!(collect_providers(
        "abc",
        &json!({"providers":[{"name":"run-abc","type":"foreign"}]}),
        &mut Default::default()
    )
    .is_err());
    Ok(())
}

pub(crate) fn launch_data(
    a: &Agent,
    run: &AgentRun,
    wake: Option<Value>,
    inference: &Inference,
) -> Value {
    let inference = inference.launch();
    let inv = &run.spec.invocation;
    json!({
        "hints":a.spec.pinned.as_ref().map(|p|p.hints.as_slice()).unwrap_or_default(),
        "companions":a.companion_names(),
        "agent":a.id(),"run":run.uid(),"persistent":run.spec.persistent,
        "instructions":inv.instructions.as_ref().unwrap_or(&a.spec.definition.instructions),
        "task":inv.task,"taskName":inv.task_name,"wake":wake,
        "model":inference["model"],"inference":inference,
        "requirements":inv.requirements
    })
}

async fn start(app: &App, run: &AgentRun, a: &Agent) -> Result<()> {
    let uid = run.uid().unwrap();
    let name = sandbox(&a.workload());
    let cfg = a.settings()?;
    let inference = a.inference()?;
    let class = a.runtime_class()?;
    let allocation = a.allocation()?;
    let grants = tools(a, &cfg)?;
    let split = direct::enabled(&cfg, &grants)?;
    let server = repository::assign(app.db.lock().await.connection(), &settings()?, &a.id())?;
    let (claim, pvc_uid, shard) = pvc(app, a, &uid, &grants).await?;
    let owner = app.pairs.workload(&name).await;
    if !cleanup(app, &a.workload(), &a.id(), &uid)
        .await
        .context("prepare sandbox")?
    {
        anyhow::bail!("waiting for previous attempt cleanup");
    }
    let slot = app.pairs.slots.acquire().await?;
    let target = direct::endpoint(&cfg, &uid)?;
    let mcp_port = {
        let store = app.db.lock().await;
        ensure!(store.phase(&uid)? == Phase::Provisioning, "run retired");
        let tx = store.connection().unchecked_transaction()?;
        let port = direct::PORT;
        tx.execute(
            "DELETE FROM runtime_sessions WHERE run=? AND claimed=0",
            [&uid],
        )?;
        tx.execute("DELETE FROM workloads WHERE run=?", [&uid])?;
        tx.commit()?;
        port
    };
    let attempt = Uuid::new_v4().to_string();
    let group = issue(app, a, &uid).await.context("issue identity")?;
    let file = format!("/profile/{uid}.json");
    std::fs::write(
        &file,
        serde_json::to_vec(&owner_policy(&cfg, &target, mcp_port, &uid, split)?)?,
    )?;
    let mut c = cli();
    c.args([
        "sandbox",
        "create",
        "--name",
        &name,
        "--from",
        cfg["image"].as_str().unwrap(),
        "--policy",
        &file,
        "--no-auto-providers",
        "--provider",
        &format!("runtime-{uid}"),
        "--detach",
        "--no-tty",
        "--restart-policy",
        "never",
    ]);
    let agent_class = allocation.configure_agent(&mut c, class.as_deref())?;
    c.args([
        "--driver-config-json",
        &home_driver(
            &cfg,
            &claim,
            agent_class,
            &pvc_uid,
            shard.is_some(),
            &a.workload(),
        )?
        .to_string(),
    ]);
    if let Some((index, volume)) = &shard {
        c.arg("--label").arg(format!("{}={index}", pool::SHARD));
        c.arg("--label").arg(format!("{}={volume}", pool::VOLUME));
    }
    let ports = transport_ports(a)?;
    let bootstrap = handoff::enabled(&cfg);
    if !bootstrap && !ports.is_empty() {
        c.args([
            "--env",
            &format!("GROVE_SERVICE_PORTS={}", serde_json::to_string(&ports)?),
        ]);
    }
    if let Some(port) = ports.get("app") {
        c.args([
            "--label",
            &format!("agents.grove/service-port={}", port),
            "--expose",
            &port.to_string(),
        ]);
        if !bootstrap {
            c.args(["--env", &format!("GROVE_SERVICE_PORT={port}")]);
        }
    }
    inference.attach(&mut c);
    if !bootstrap {
        group.sandbox(&mut c, Member::Agent);
    }
    if run.spec.persistent {
        c.args([
            "--label",
            &format!(
                "agents.grove/runtime-revision={}",
                runtime_revision(&cfg, &inference)
            ),
        ]);
    }
    c.args(["--label", "agents.grove/workload-identity=v1"]);
    if run.spec.persistent {
        if let Some(binding) = listener_binding(a, &ports) {
            c.arg("--label")
                .arg(format!("agents.grove/listener={}", binding));
        }
    }
    if let Some(task) = &run.spec.invocation.task_name {
        c.arg("--label")
            .arg(format!("agents.grove/task-name={}", task));
    }
    for (key, value) in [
        (RUN, uid.clone()),
        (ATTEMPT, attempt.clone()),
        (direct::LABEL, uid.clone()),
        (ISOLATION, isolation_tag(class.as_deref())),
        ("agents.grove/runtime-api", "v1".into()),
        ("agents.grove/agent", a.id()),
        (repository::LABEL, server),
        (
            "agents.grove/mode",
            if run.spec.persistent {
                "persistent"
            } else {
                "on-demand"
            }
            .into(),
        ),
        ("runtime.grove/tools", "operator".into()),
        (plan::WORKSPACE_VOLUME, "empty_dir".into()),
        ("runtime.grove/task", a.workload()),
        (
            "runtime.grove/profile",
            a.binding()
                .map_or("operator", |b| b.profile.as_str())
                .into(),
        ),
        ("runtime.grove/preview", "false".into()),
        ("agents.grove/home-uid", pvc_uid),
        ("agents.grove/tools", grants),
    ] {
        c.arg("--label").arg(format!("{key}={value}"));
    }
    let servers = split.then(|| direct::manifest(&cfg, &uid)).transpose()?;
    if split {
        c.arg("--label").arg(format!("{}=enabled", direct::SITE));
    }
    let url = cfg["runtimeURL"]
        .as_str()
        .unwrap_or("http://agent-operator:8080/v1/runtime");
    c.arg("--env").arg(format!("GROVE_RUNTIME_URL={url}"));
    if bootstrap {
        c.args([
            "--",
            handoff::BINARY,
            "agent",
            &a.id(),
            &uid,
            &attempt,
            "--",
        ]);
    } else {
        for (key, value) in [
            ("HOME", "/sandbox/data".into()),
            ("TASK_ID", a.workload()),
            ("RUN_ID", uid.clone()),
            ("MCP_AUTHORITY", format!("{target}:{mcp_port}")),
        ] {
            c.arg("--env").arg(format!("{key}={value}"));
        }
        if let Some(manifest) = &servers {
            c.arg("--env").arg(format!("GROVE_MCP_SERVERS={manifest}"));
        }
        c.args(["--env", "MCP_SCHEME=https"]);
        c.arg("--");
    }
    for arg in cfg["entrypoint"].as_array().context("entrypoint")? {
        c.arg(arg.as_str().context("argument")?);
    }
    let wake = {
        let db = app.db.lock().await;
        run.spec
            .wake
            .map(|h| artifacts::mail(&db, &a.id(), h))
            .transpose()?
    };
    let mut launch = launch_data(a, run, wake, &inference);
    if run.spec.persistent {
        launch["reportedServices"] = json!(a.reported_services()?);
        if a.sleep_policy() == crate::resources::SleepPolicy::Inactive {
            launch["sleepPolicy"] = json!("Inactive");
            launch["idleSeconds"] =
                json!(match a.spec.runtime.as_ref().and_then(|r| r.idle_seconds) {
                    Some(seconds) => i64::from(seconds),
                    None => crate::demand::idle()?,
                });
        }
    }
    let mut current = app.agents.get(&a.name_any()).await?;
    if let Some(rev) = crate::revision::for_run(app.db.lock().await.connection(), &uid)? {
        rev.apply(&mut current)?;
    }
    ensure!(
        current.id() == a.id()
            && current.enabled()
            && (!run.spec.persistent
                || current.persistent()
                || app.leases.demanded(&current.id(), false))
            && current.fingerprint() == a.fingerprint(),
        "admission changed"
    );
    let latest = app.runs.get(&run.name_any()).await?;
    ensure!(
        latest.uid() == run.uid() && latest.spec == run.spec,
        "run changed"
    );

    {
        let store = app.db.lock().await;
        ensure!(store.phase(&uid)? == Phase::Provisioning, "run retired");
        let tx = store.connection().unchecked_transaction()?;
        tx.execute("INSERT INTO workloads(run) VALUES(?)", [&uid])?;
        ensure!(
            tx.execute(
                "UPDATE runtime_sessions SET launch=? WHERE run=? AND claimed=0",
                params![launch.to_string(), uid]
            )? == 1,
            "missing session"
        );
        tx.execute(
            "INSERT INTO bootstrap(run,attempt,deadline) VALUES(?,?,unixepoch()+300)",
            params![uid, attempt],
        )?;
        if bootstrap {
            let settings = json!({"task":a.workload(),"authority":format!("{target}:{mcp_port}"),
                "ports":ports,"direct":true,"servers":servers,
                "uid":pool::OWNER.0,"gid":pool::OWNER.1,
                "inference_key":inference.launch()["apiKeyEnv"]});
            tx.execute(
                "INSERT INTO launcher_settings(run,settings) VALUES(?,?)",
                params![uid, settings.to_string()],
            )?;
        }
        tx.execute(
            "UPDATE runtime SET expires=unixepoch()+300 WHERE run=?",
            [&uid],
        )?;
        tx.commit()?;
    }
    let identity = pairs::Attempt {
        name: &name,
        agent: &a.id(),
        run: &uid,
        attempt: &attempt,
    };
    let created = identity
        .create(
            owner,
            slot,
            app.changes.subscribe(),
            output(&mut c),
            || pairs::lookup(app, &name),
            async |row| pairs::provision(app, row).await,
        )
        .await;
    std::fs::remove_file(file)?;
    // Even a lost create response can leave a live workload. Check its
    // identity before deciding whether to retry the unclaimed attempt.
    if let Err(e) = created {
        eprintln!("create {uid} awaiting inventory: {e:#}");
    }
    Ok(())
}
async fn issue(app: &App, a: &Agent, uid: &str) -> Result<Group> {
    let runtime = format!("rt1.{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let token = format!("op1.{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let group = {
        let store = app.db.lock().await;
        db::bind(&store, uid, &a.fingerprint(), &token)?;
        store.connection().execute(
            "INSERT INTO runtime_sessions(run,digest) VALUES(?,?)",
            params![uid, hash(&runtime)],
        )?;
        Group::admit(store.connection(), &a.id(), uid)?
    };
    // Both credentials are already bound to this run. Wait for both CLI
    // children even on error so cleanup cannot race an unfinished create.
    let mut agent = cli();
    agent
        .args([
            "provider",
            "create",
            "--name",
            &format!("runtime-{uid}"),
            "--type",
            "grove-runtime",
            "--credential",
            "GROVE_RUNTIME_TOKEN",
        ])
        .env("GROVE_RUNTIME_TOKEN", runtime);
    let mut tools = cli();
    tools
        .args([
            "provider",
            "create",
            "--name",
            &format!("run-{uid}"),
            "--type",
            "agent-operator",
            "--credential",
            "AGENT_OPERATOR_TOKEN",
        ])
        .env("AGENT_OPERATOR_TOKEN", token);
    let (agent, tools) = tokio::join!(output(&mut agent), output(&mut tools));
    agent?;
    tools?;
    Ok(group)
}

pub fn unknown(db: &Store, run: &str) -> Result<bool> {
    Ok(db.connection().query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM workloads WHERE run=? AND lost=0)",
        [run],
        |r| r.get(0),
    )?)
}
fn lost(db: &Store, r: &AgentRun, agent: &str) -> Result<()> {
    let uid = r.uid().context("run uid")?;
    let uid = uid.as_str();
    db.connection()
        .execute("UPDATE workloads SET lost=1 WHERE run=?", [uid])?;
    db.record(agent_operator::store::Activity::WorkloadLost(uid, true));
    db.connection()
        .execute("UPDATE runtime SET expires=0 WHERE run=?", [uid])?;
    if r.spec.persistent {
        // A receipt from the original process can arrive after loss was observed.
        artifacts::inbox(db, agent, uid, None, true)?;
    }
    Ok(())
}

pub(crate) fn observe_row(
    db: &mut Store,
    r: &AgentRun,
    a: &Agent,
    row: &Value,
    retiring: bool,
) -> Result<()> {
    let uid = r.uid().unwrap();
    let agent = a.id();
    if db.phase(&uid)? != Phase::Running {
        return Ok(());
    }
    if row["labels"][RUN] != uid || row["labels"]["agents.grove/agent"] != agent {
        return lost(db, r, &agent);
    }
    let Some(process) = row["main_process_instance_id"]
        .as_str()
        .filter(|s| !s.is_empty())
    else {
        if matches!(
            row["phase"].as_str(),
            Some("Error" | "Completed" | "Stopped")
        ) {
            lost(db, r, &agent)?;
        }
        return Ok(());
    };
    let sandbox = row["id"].as_str().context("sandbox id")?;
    let instance = artifacts::instance(sandbox, process)?;
    let matched=db.connection().execute(
        "UPDATE workloads SET sandbox=?,process=?,lost=0 WHERE run=? AND (sandbox IS NULL OR sandbox=?1) AND (process IS NULL OR process=?2)",
        params![sandbox,process,uid])?;
    if matched != 1 {
        return lost(db, r, &agent);
    }
    db.record(agent_operator::store::Activity::WorkloadLost(&uid, false));
    // OpenShell retains the last process ID on a stopped sandbox after host
    // shutdown. Only retire the matching instance. Never replay a delivery.
    if row["phase"] == "Stopped" {
        lost(db, r, &agent)?;
        db.observe(&uid, Event::ModelFailed)?;
        return Ok(());
    }
    let ready = row["phase"] == "Ready";
    let exited = matches!(row["phase"].as_str(), Some("Completed" | "Error"));
    if !ready && !exited {
        return Ok(());
    }
    if ready {
        db.connection().execute(
            "UPDATE runtime SET expires=unixepoch()+300 WHERE run=?",
            [&uid],
        )?;
    }
    if r.spec.persistent {
        let busy = artifacts::inbox(db, &agent, &uid, ready.then_some(instance), retiring)?;
        if exited {
            db.observe(&uid, Event::ModelFailed)?;
        } else if retiring && !busy && !crate::hosted::occupied(db, &uid)? {
            let active_turn = a.spec.retired
                && db.connection().prepare(
                    "SELECT 1 FROM runtime_status WHERE run=? AND activity='Busy' AND expires>unixepoch()",
                )?.exists([&uid])?;
            if !active_turn {
                db.observe(&uid, Event::ModelSucceeded)?;
            }
        }
    } else if exited {
        let Some(code) = row["exit_code"]
            .as_i64()
            .and_then(|c| i32::try_from(c).ok())
        else {
            return lost(db, r, &agent);
        };
        let inv = Invocation {
            agent: artifacts::uuid(&agent)?,
            run: artifacts::uuid(&uid)?,
            instance,
            mode: Mode::OnDemand,
        };
        let state = status::observe(
            inv,
            Progress::InFlight,
            Runtime::Exited(instance, code),
            None,
        );
        let ok = state == Progress::Finished(Outcome::Succeeded);
        db.observe(
            &uid,
            if ok {
                Event::ModelSucceeded
            } else {
                Event::ModelFailed
            },
        )?;
    }
    Ok(())
}
fn needs_rebind(binding: Option<&Binding>, persistent: bool, row: &Value) -> bool {
    persistent
        && row["phase"] == "Ready"
        && binding.is_some_and(|b| row["labels"]["agents.grove/home-uid"] != b.pvc)
}

// OpenShell applies supervisor listener settings when creating the sandbox.
// Verify the resident against its own pinned launch inputs.
fn runtime_revision(cfg: &Value, inference: &Inference) -> String {
    let mut inputs = vec![cfg["image"].clone(), cfg["entrypoint"].clone()];
    if cfg["pool"].is_object() {
        inputs.push(json!("pooled-landlock-v1"));
    }
    if !inference.launch().is_null() {
        inputs.push(json!(inference));
    }
    key("runtime-", &json!(inputs).to_string())
}
fn needs_runtime(persistent: bool, row: &Value, cfg: &Value, inference: &Inference) -> bool {
    persistent
        && row["phase"] == "Ready"
        && row["labels"]["agents.grove/runtime-revision"] != runtime_revision(cfg, inference)
}

pub(crate) fn transport_ports(a: &Agent) -> Result<std::collections::BTreeMap<&str, u16>> {
    let ports = a.application_ports()?;
    ensure!(
        ports.is_empty() || crate::human::issuer::listener_enabled().is_some(),
        "application listener disabled"
    );
    Ok(ports)
}
fn listener_binding(a: &Agent, ports: &std::collections::BTreeMap<&str, u16>) -> Option<String> {
    a.domain()
        .map(|domain| key("app-", &format!("{domain}/{ports:?}")))
}

fn needs_transport(
    persistent: bool,
    row: &Value,
    port: Option<u16>,
    binding: Option<&str>,
) -> bool {
    persistent
        && row["phase"] == "Ready"
        && (row["labels"]["agents.grove/workload-identity"] != "v1"
            || row["labels"]["agents.grove/listener"].as_str() != binding
            || row["labels"]["agents.grove/runtime-api"] != "v1"
            || row["labels"]["agents.grove/service-port"].as_str()
                != port.map(|p| p.to_string()).as_deref())
}

// Only a successful negative inventory check may advance this timer.
// Lost is an execution outcome, never permission to replay a handoff.
pub(crate) fn absence(
    db: &mut Store,
    r: &AgentRun,
    agent: &str,
    absent: bool,
    now: i64,
) -> Result<()> {
    let uid = r.uid().context("run uid")?;
    if !absent {
        db.connection()
            .execute("DELETE FROM absence WHERE run=?", [&uid])?;
        return Ok(());
    }
    if db.phase(&uid)? != Phase::Running {
        return Ok(());
    }
    lost(db, r, agent)?;
    let first = db.connection().execute(
        "INSERT OR IGNORE INTO absence(run,since) VALUES(?,?)",
        params![uid, now],
    )?;
    if first == 0 {
        let since: i64 =
            db.connection()
                .query_row("SELECT since FROM absence WHERE run=?", [&uid], |r| {
                    r.get(0)
                })?;
        if agent_operator::lifecycle::confirmed_absence(Some(since), now) {
            db.observe(&uid, Event::ConfirmedLoss)?;
        }
    }
    Ok(())
}

pub(crate) async fn check_absence(app: &App, r: &AgentRun, a: &Agent) -> Result<bool> {
    let name = sandbox(&a.workload());
    let ws = std::env::var("WORKSPACE")?;
    let key = format!("{ws}--{name}");
    let absent = pairs::absent(app, &key).await?;
    absence(
        &mut *app.db.lock().await,
        r,
        &a.id(),
        absent,
        crate::reconcile::now(),
    )?;
    Ok(absent)
}

#[derive(Clone, Copy)]
pub enum Retirement {
    Inactive,
    Keep,
    Idle,
    Preempt,
}

// Missing reports are unknown, never evidence of inactivity.
pub(crate) fn inactive(db: &Store, run: &str, at: i64) -> Result<bool> {
    Ok(db
        .connection()
        .prepare(
            "SELECT 1 FROM runtime_status s JOIN workloads w USING(run)
        WHERE s.run=?1 AND s.idle_until<=?2 AND s.expires>?2 AND w.lost=0
        AND s.sandbox=w.sandbox AND s.process=w.process",
        )?
        .exists(rusqlite::params![run, at])?)
}

async fn observe(app: &App, r: &AgentRun, a: &Agent, stop: Retirement) -> Result<bool> {
    let name = sandbox(&a.workload());
    let uid = r.uid().unwrap();
    let row = match get(&["sandbox", "get", &name]).await {
        Ok(v) => v,
        Err(e) => {
            if !check_absence(app, r, a).await? {
                return Err(e);
            }
            return crate::companions::remove(app, &uid).await.map(|_| false);
        }
    };
    ensure!(
        row["workspace"] == std::env::var("WORKSPACE")?,
        "foreign workspace"
    );
    absence(
        &mut *app.db.lock().await,
        r,
        &a.id(),
        false,
        crate::reconcile::now(),
    )?;
    // A resident without its registered home binding cannot use its tools.
    // Drain it through normal reconciliation so the replacement is provisioned
    // with the current binding. Never replay a one-shot invocation.
    let stop = if r.spec.persistent && crate::hosted::occupied(&*app.db.lock().await, &uid)? {
        Retirement::Keep
    } else {
        stop
    };
    let inactivity = matches!(stop, Retirement::Inactive);
    if inactivity && crate::demand::separated() {
        crate::demand::retire_inactive(app, &a.id(), &uid).await?;
    }
    let keep = matches!(stop, Retirement::Keep)
        || (!inactivity
            && a.enabled()
            && crate::demand::live(app, &a.id(), matches!(stop, Retirement::Preempt)).await?);
    let transport = transport_ports(a);
    let ports = transport.as_ref().ok().cloned().unwrap_or_default();
    let invalid = transport.is_err()
        || needs_rebind(a.binding(), r.spec.persistent, &row)
        || (r.spec.persistent && needs_runtime(true, &row, &a.settings()?, &a.inference()?))
        || needs_transport(
            r.spec.persistent,
            &row,
            ports.get("app").copied(),
            listener_binding(a, &ports).as_deref(),
        );
    let live = {
        let mut db = app.db.lock().await;
        // Recheck under the same lock as the terminal transition.
        let retiring =
            invalid || (!keep && (!inactivity || inactive(&db, &uid, crate::reconcile::now())?));
        observe_row(&mut db, r, a, &row, retiring)?;
        row["phase"] == "Ready"
            && !retiring
            && db.phase(&uid)? == Phase::Running
            && !unknown(&db, &uid)?
    };
    if live {
        app.pairs.stats.register(&uid, &row, &a.settings()?)?;
        crate::companions::sync(app, a, r, &row).await
    } else {
        crate::companions::remove(app, &uid).await.map(|_| false)
    }
}
// Return the next explicit deadline. Inventory changes may wake the run earlier.
pub async fn work(
    app: App,
    r: AgentRun,
    id: String,
    a: Option<Agent>,
    p: Phase,
    retiring: Retirement,
    hold: bool,
) -> i64 {
    match perform(&app, &r, &id, a.as_ref(), p, retiring, hold).await {
        Ok(due) => due,
        Err(err) => {
            eprintln!("reconciliation {}: {err:#}", r.name_any());
            crate::reconcile::now() + 2
        }
    }
}

pub(crate) fn retry_unclaimed(db: &mut Store, uid: &str) -> Result<()> {
    if db.phase(uid)? != Phase::Provisioning {
        return Ok(());
    }
    // Invalidate the old session before cleanup can race a delayed claim.
    let tx = db.connection().unchecked_transaction()?;
    ensure!(
        !tx.prepare("SELECT 1 FROM runtime_sessions WHERE run=? AND claimed=1")?
            .exists([uid])?,
        "claimed invocation"
    );
    tx.execute("DELETE FROM runtime_sessions WHERE run=?", [uid])?;
    tx.execute("UPDATE runtime SET attempt=attempt+1,retry=unixepoch()+min(120,2 << min(attempt,6)),digest=NULL,expires=0 WHERE run=?",[uid])?;
    tx.commit()?;
    db.observe(uid, Event::InfrastructureFailure)?;
    Ok(())
}

async fn perform(
    app: &App,
    r: &AgentRun,
    id: &str,
    a: Option<&Agent>,
    p: Phase,
    retiring: Retirement,
    hold: bool,
) -> Result<i64> {
    let uid = r.uid().unwrap();
    let now = crate::reconcile::now;
    match p {
        Phase::Provisioning => {
            let result = bootstrap::provision(app, r, a.context("definition")?).await;
            let mut db = app.db.lock().await;
            if db.phase(&uid)? != p {
                return Ok(now());
            }
            match result {
                Ok(deadline) => Ok(deadline),
                Err(e) => {
                    retry_unclaimed(&mut db, &uid)?;
                    Err(e)
                }
            }
        }
        Phase::Running => {
            let agent = a.context("definition")?;
            if hold {
                check_absence(app, r, agent).await?;
            } else if observe(app, r, agent, retiring).await? {
                return Ok(now() + 2);
            }
            let db = app.db.lock().await;
            if db.phase(&uid)? != p {
                return Ok(now());
            }
            // Recheck a missing instance at its confirmation deadline, or
            // refresh the workload lease one minute before expiration.
            Ok(db.connection().query_row(
                "SELECT coalesce((SELECT since+60 FROM absence WHERE run=?1),
                  CASE WHEN expires>unixepoch()+60 THEN expires-60 ELSE unixepoch()+60 END)
                 FROM runtime WHERE run=?1",
                [uid],
                |row| row.get(0),
            )?)
        }
        Phase::Cleaning(_) => {
            let workload = a.map_or_else(|| home(id), Agent::workload);
            let result = {
                let _owner = app.pairs.workload(&sandbox(&workload)).await;
                cleanup(app, &workload, id, &uid).await
            };
            let mut db = app.db.lock().await;
            if db.phase(&uid)? != p {
                return Ok(now());
            }
            match result {
                Ok(true) => {
                    let tx = db.connection().unchecked_transaction()?;
                    tx.execute("DELETE FROM runtime_sessions WHERE run=?", [&uid])?;
                    app.pairs.stats.remove(&uid);
                    tx.commit()?;
                    db.observe(&uid, Event::Cleaned)?;
                    Ok(now())
                }
                Ok(false) => Ok(now() + 2),
                Err(e) => {
                    db.connection().execute("UPDATE runtime SET attempt=attempt+1,retry=unixepoch()+min(120,2 << min(attempt,6)),digest=NULL WHERE run=?",[&uid])?;
                    db.observe(&uid, Event::InfrastructureFailure)?;
                    Err(e)
                }
            }
        }
        Phase::Done(_) => Ok(i64::MAX),
    }
}

/// Resolve storage without provisioning a home or changing a live run's grants.
pub(crate) async fn backup_home(app: &App, a: &Agent) -> Result<(String, Option<String>, String)> {
    let cfg = settings()?;
    let name = a.workload();
    let claim = a
        .binding()
        .map_or_else(|| format!("task-{name}-home"), |b| b.claim.clone());
    let node = placement(&cfg, &claim)
        .as_str()
        .context("missing home node")?
        .to_owned();
    let pooled = cfg["pool"].is_object();
    let obj = pool::homes(app.client.clone(), &cfg).get(&claim).await?;
    let uid = obj.uid().context("missing home UID")?;
    ensure!(
        obj.metadata.deletion_timestamp.is_none()
            && obj.annotations().get(LAYOUT).map(String::as_str) == Some(PRIVATE_HOME),
        "retiring home or invalid home layout"
    );
    {
        let db = app.db.lock().await;
        crate::identity::bind(db.connection(), a)?;
        let assigned = db
            .connection()
            .prepare("SELECT 1 FROM home_shards WHERE agent=?")?
            .exists([a.id()])?;
        ensure!(pooled == assigned, "storage mode mismatch");
    }
    if pooled {
        let (i, pvc, home): (u64, String, String) = app.db.lock().await.connection().query_row(
            "SELECT shard,pvc_uid,home_uid FROM home_shards WHERE agent=?",
            [a.id()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        ensure!(
            a.binding().is_none()
                && home == uid
                && obj.data["spec"]["agent"] == a.id()
                && obj.data["spec"]["volume"] == pvc
                && obj.data["spec"]["shard"] == i
                && obj.annotations().get("agents.grove/prepared") == Some(&format!("{uid}/{pvc}"))
                && pool::volume(app.client.clone(), &cfg, i).await? == pvc,
            "wrong pooled storage"
        );
        return Ok((pool::claim(i), Some(pool::path(&uid)?), node));
    }
    ensure!(
        a.binding().map_or_else(
            || obj.labels().get("agents.grove/agent") == Some(&a.id())
                && obj.labels().get("runtime.grove/task") == Some(&name),
            |b| b.pvc == uid
        ) && obj.annotations().get("agents.grove/agent") == Some(&a.id())
            && obj
                .labels()
                .get("openshell.ai/sandbox-attachable-workspace")
                == Some(&std::env::var("WORKSPACE")?)
            && obj.annotations().get(LAYOUT).map(String::as_str) == Some(PRIVATE_HOME),
        "home mismatch"
    );
    Ok((claim, None, node))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn registered_resident_requires_current_home() {
        let binding = Binding {
            claim: "home".into(),
            pvc: "current".into(),
            profile: "isolated".into(),
        };
        let mut row = json!({"phase":"Ready","labels":{}});
        assert!(needs_rebind(Some(&binding), true, &row));
        assert!(!needs_rebind(Some(&binding), false, &row));
        assert!(!needs_rebind(None, true, &row));
        row["labels"]["agents.grove/home-uid"] = json!("other");
        assert!(needs_rebind(Some(&binding), true, &row));
        row["labels"]["agents.grove/home-uid"] = json!("current");
        assert!(!needs_rebind(Some(&binding), true, &row));
    }

    #[test]
    fn extension_grants_can_be_revoked_independently() {
        use agent_operator::authority::Cap;
        let cfg = json!({"toolBindings":{"project.edit":"edit","project.review":"review"}});
        let mut agent = Agent::new(
            "assistant",
            AgentSpec {
                retired: false,
                pinned: None,
                services: vec![],
                max_queue_depth: None,
                image: None,
                resources: None,
                definition: Definition {
                    profiles: vec!["editor".into(), "reviewer".into()],
                    instructions: "Manage the project".into(),
                    ..Default::default()
                },
                secure: None,
                runtime: None,
                revoked: vec![],
                suspended: false,
                owner: None,
                creator: None,
            },
        );
        assert_eq!(tools(&agent, &cfg).unwrap(), "agents.edit.review");
        agent.spec.revoked.push(label(Cap::Extension(1, false)));
        assert_eq!(tools(&agent, &cfg).unwrap(), "agents.edit");
        agent.metadata.name = Some("metadata-only".into());
        agent.spec.revoked.clear();
        agent.spec.definition.profiles.clear();
        agent.spec.definition.capabilities = vec!["project.review".into()];
        assert_eq!(tools(&agent, &cfg).unwrap(), "agents.review");
    }

    #[test]
    fn agent_isolation_selects_only_the_pod_runtime() {
        let cfg = json!({"runtime":"runtime","template":"template","node":"worker-1"});
        let shared = driver(&cfg, "home", Some("grove-nvidia"));
        assert_eq!(
            shared["kubernetes"]["pod"]["node_selector"]["agents.grove/gpu-mode"],
            "time-slicing"
        );
        let mut secure = driver(&cfg, "home", Some("vm-test"));
        let standard = driver(&cfg, "home", None);
        let pod = secure["kubernetes"]["pod"].as_object_mut().unwrap();
        assert_eq!(pod.remove("runtime_class_name"), Some(json!("vm-test")));
        assert_eq!(secure, standard);
        assert!(standard["kubernetes"]["pod"]
            .get("runtime_class_name")
            .is_none());
    }

    #[test]
    fn placement_is_per_claim() {
        let cfg = json!({"runtime":"runtime","template":"template","node":"one","homeNodes":{"home-b":"two"}});
        for (claim, node) in [("home-a", "one"), ("home-b", "two")] {
            let d = driver(&cfg, claim, None);
            assert_eq!(
                d["kubernetes"]["pod"]["node_selector"]["kubernetes.io/hostname"],
                node
            );
        }
    }
    #[test]
    fn rotate_only_residents_on_image_or_command_change() {
        let mut cfg = json!({"image":"registry/a:1","entrypoint":["/agent"]});
        let row = json!({"phase":"Ready","labels":{("agents.grove/runtime-revision"):runtime_revision(&cfg,&Default::default())}});
        assert!(!needs_runtime(true, &row, &cfg, &Default::default()));
        cfg["image"] = json!("registry/a:2");
        assert!(needs_runtime(true, &row, &cfg, &Default::default()));
        assert!(!needs_runtime(false, &row, &cfg, &Default::default()));
        cfg["image"] = json!("registry/a:1");
        cfg["entrypoint"] = json!(["/agent", "--mode"]);
        assert!(needs_runtime(true, &row, &cfg, &Default::default()));
    }
    #[test]
    fn verify_the_resident_transport_binding() {
        let mut row = json!({"phase":"Ready","labels":{}});
        assert!(needs_transport(true, &row, None, None));
        assert!(!needs_transport(false, &row, None, None));
        row["labels"]["agents.grove/runtime-api"] = json!("v1");
        assert!(needs_transport(true, &row, None, None));
        row["labels"]["agents.grove/workload-identity"] = json!("v1");
        assert!(!needs_transport(true, &row, None, None));
        assert!(needs_transport(true, &row, Some(4500), None));
        row["labels"]["agents.grove/service-port"] = json!("4500");
        assert!(!needs_transport(true, &row, Some(4500), None));
        assert!(needs_transport(true, &row, Some(4500), Some("app-a")));
        assert!(!needs_transport(false, &row, Some(4500), Some("app-a")));
        row["labels"]["agents.grove/listener"] = json!("app-a");
        assert!(!needs_transport(true, &row, Some(4500), Some("app-a")));
        assert!(needs_transport(true, &row, Some(4500), Some("app-b")));
        assert!(needs_transport(true, &row, None, None));
    }
    #[test]
    fn only_private_data_is_writable() {
        for reserved in ["audit-core", "audit-site"] {
            let cfg = json!({"runtime":"","template":"","node":"worker","toolProfiles":{"*":{"writableDirs":[reserved]}}});
            assert!(home_driver(&cfg, "home", None, "agent", false, "test").is_err());
        }
        let driver = driver(
            &json!({"runtime":"runtime","template":"template","node":"worker-1"}),
            "home",
            Some("vm-test"),
        );
        let mounts = &driver["kubernetes"]["containers"]["agent"]["volume_mounts"];
        assert_eq!(mounts[0]["sub_path"], "private");
        assert_eq!(mounts[3]["sub_path"], "memory");
        assert_eq!(mounts[3]["read_only"], true);
        assert!(!mounts.to_string().contains("history"));
        let v = driver["kubernetes"]["volumes"].as_array().unwrap();
        assert_eq!(
            v.iter()
                .filter(|v| v["persistent_volume_claim"]["read_only"] != true)
                .map(|v| &v["name"])
                .collect::<Vec<_>>(),
            vec!["home"]
        );
    }
}
