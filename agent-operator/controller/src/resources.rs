use agent_operator::{
    authority::Cap::{self, *},
    profiles,
};
use anyhow::{anyhow, bail, ensure, Result};
use kube::{CustomResource, ResourceExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

pub const CHILD_USER: &str = "agents.grove/child-user";
pub const CHILD_OPERATOR: &str = "agents.grove/child-operator";
pub const FORCE_SUSPEND: &str = "agents.grove/force-suspend";
pub const FINAL: &str = "agents.grove/retain";
pub const ROOT: &str = "shepherd";
// OpenShell --from also accepts local archives. Only expose image references.
pub const IMAGE_PATTERN: &str = concat!(
    r"^([a-z0-9]+([.-][a-z0-9]+)*(:[0-9]{1,5})?/)?",
    r"([a-z0-9]+(([._]|__|-+)[a-z0-9]+)*/)*",
    r"[a-z0-9]+(([._]|__|-+)[a-z0-9]+)*",
    r"(:[a-zA-Z0-9_][a-zA-Z0-9_.-]{0,127})?(@sha256:[a-f0-9]{64})?$",
);
pub const ISOLATION: &str = "agents.grove/isolation";

fn resolve_class(request: Option<bool>, default: bool, class: &str) -> Result<Option<String>> {
    if !request.unwrap_or(default) {
        return Ok(None);
    }
    ensure!(
        !class.trim().is_empty() && class.trim() == class,
        "secure agent requires isolation.secureRuntimeClass"
    );
    Ok(Some(class.to_owned()))
}

// Only the operator configuration supplies a class name. Keep the sandbox
// label short even for a fully qualified Kubernetes RuntimeClass.
pub fn isolation_tag(class: Option<&str>) -> String {
    class.map_or_else(|| "standard".into(), |name| key("secure-", name))
}

#[test]
fn deployment_default_and_agent_override() {
    assert_eq!(resolve_class(None, false, "").unwrap(), None);
    assert_eq!(
        resolve_class(None, true, "vm-a").unwrap().as_deref(),
        Some("vm-a")
    );
    assert_eq!(
        resolve_class(Some(true), false, "vm-b").unwrap().as_deref(),
        Some("vm-b")
    );
    assert_eq!(resolve_class(Some(false), true, "vm-b").unwrap(), None);
    assert!(resolve_class(Some(true), false, "").is_err());
    assert!(resolve_class(None, true, " ").is_err());
}
pub type Documents = BTreeMap<String, String>;
pub fn hash(s: &str) -> String {
    format!("{:x}", Sha256::digest(s.as_bytes()))
}
pub fn key(prefix: &str, id: &str) -> String {
    format!("{prefix}{}", &hash(id)[..24])
}
pub fn home(uid: &str) -> String {
    format!("o{}", &hash(crate::identity::storage(uid))[..16])
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Definition {
    #[serde(default, skip_serializing_if = "Rules::empty")]
    pub allow: Rules,
    #[serde(default, skip_serializing_if = "Rules::empty")]
    pub disallow: Rules,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 64))]
    pub hints: Vec<Hint>,
    pub instructions: String,
    #[serde(default)]
    pub profiles: Vec<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
}
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub enum SleepPolicy {
    Never,
    #[default]
    Disconnected,
    Inactive,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub enum Mode {
    #[default]
    OnDemand,
    Persistent,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RuntimePolicy {
    #[serde(default)]
    pub mode: Mode,
    /// Overrides mode. Inactive requires a harness that reports activity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sleep_policy: Option<SleepPolicy>,
    /// Grace after disconnect or inactivity. Omit for the gateway default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(max = 86400))]
    pub idle_seconds: Option<u32>,
    /// Optional router model name. Omit to follow the router default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 63), regex(pattern = "^[a-z][a-z0-9-]*$"))]
    pub model: Option<String>,
    /// Override the deployment model for this agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inference: Option<InferenceOverride>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct InferenceOverride {
    #[schemars(
        length(min = 1, max = 256),
        regex(pattern = "^[^[:space:][:cntrl:]]+$")
    )]
    pub model: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Companion {
    #[schemars(
        length(min = 1, max = 63),
        regex(pattern = "^[a-z]([-a-z0-9]*[a-z0-9])?$")
    )]
    pub name: String,
    #[schemars(length(min = 1))]
    pub image: String,
    /// Project a short-lived API token for companion-<agent UID>.<companion name> into the companion only.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub kubernetes_api: bool,
    /// Read-only ConfigMap mounted at /config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_ref: Option<String>,
    /// Read-only Secret mounted at /store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_ref: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub options: BTreeMap<String, String>,
    /// Optional TCP listeners published through a dedicated ClusterIP.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<CompanionPort>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CompanionPort {
    #[schemars(
        length(min = 1, max = 15),
        regex(pattern = "^[a-z]([-a-z0-9]*[a-z0-9])?$")
    )]
    pub name: String,
    #[schemars(range(min = 1, max = 65535))]
    pub port: u16,
    #[schemars(range(min = 1, max = 65535))]
    pub target_port: u16,
}

#[derive(CustomResource, Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[kube(
    group = "agents.grove",
    version = "v1alpha1",
    kind = "Agent",
    namespaced,
    status = "Status"
)]
#[serde(rename_all = "camelCase")]
pub struct AgentSpec {
    // Only the controller can construct the execution view. Never deserialize this from an Agent.
    #[serde(skip)]
    pub(crate) pinned: Option<Box<crate::revision::Launch>>,
    /// Names in the deployment service catalog.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<String>,
    /// Maximum waiting runs, excluding active work. Zero disables waiting. Omit for unlimited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_queue_depth: Option<u32>,
    /// Agent container image. Omit to inherit agent.image. The deployment supplies the command and policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 512), regex(path = "IMAGE_PATTERN"))]
    pub image: Option<String>,
    /// Human-managed sandbox reservations and limits. Omit to inherit the deployment policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<crate::sizing::Allocation>,
    pub definition: Definition,
    /// Use the deployment's secure RuntimeClass for the agent and tools sandboxes. Omit to inherit the deployment default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secure: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<RuntimePolicy>,
    #[serde(default)]
    pub revoked: Vec<String>,
    #[serde(default)]
    pub suspended: bool,
    /// Permanent retirement. Blocks new work and requests a final encrypted archive.
    #[serde(default)]
    pub retired: bool,
    pub owner: Option<String>,
    pub creator: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Requirements {
    pub required_calls: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_diagnostics: Vec<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Invocation {
    /// Select the task guidance and operational history for this invocation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_name: Option<String>,
    /// Administrator-supplied task instructions for this invocation only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// Successful calls and verified diagnostics needed for this task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requirements: Option<Requirements>,
    /// Exact MCP server.tool allowlist. Omitted inherits the profile, [] exposes none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    pub agent_uid: Option<String>,
    pub inline: Option<Definition>,
    pub task: String,
}
#[derive(CustomResource, Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[kube(
    group = "agents.grove",
    version = "v1alpha1",
    kind = "AgentRun",
    namespaced,
    status = "Status"
)]
#[serde(rename_all = "camelCase")]
pub struct AgentRunSpec {
    pub invocation: Invocation,
    pub parent_run: Option<String>,
    pub schedule_uid: Option<String>,
    #[serde(default)]
    pub persistent: bool,
    pub wake: Option<i64>,
    pub hops: Option<u8>,
    pub grant: Option<String>,
}
#[derive(CustomResource, Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[kube(
    group = "agents.grove",
    version = "v1alpha1",
    kind = "AgentSchedule",
    namespaced,
    status = "Status"
)]
#[serde(rename_all = "camelCase")]
pub struct AgentScheduleSpec {
    pub invocation: Invocation,
    pub cron: String,
    pub timezone: String,
    pub owner: Option<String>,
    pub creator: Option<String>,
    #[serde(default)]
    pub suspended: bool,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retirement: Option<crate::backup::agent::Retirement>,
    /// Services explicitly reported ready by the active runtime instance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_services: Option<Vec<String>>,
    /// Aggregate activity across all resident threads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<String>,
    /// Operator receipt time of the most recent runtime snapshot, in UTC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_reported_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resident_generation: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_revision: Option<crate::revision::Reference>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_revision: Option<crate::revision::Reference>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_run: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_server: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configuration_current: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_ref: Option<crate::revision::Reference>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub phase: String,
    pub agent_uid: Option<String>,
    pub last_tick: Option<i64>,
}

pub fn agent_crd(
) -> k8s_openapi::apiextensions_apiserver::pkg::apis::apiextensions::v1::CustomResourceDefinition {
    use kube::CustomResourceExt;
    let mut schema = serde_json::json!(Agent::crd());
    // Structural CRDs prune unknown properties and disallow additionalProperties: false.
    let sizes = &mut schema["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]
        ["spec"]["properties"]["resources"];
    sizes
        .as_object_mut()
        .unwrap()
        .remove("additionalProperties");
    // GPU inheritance is handled by serde. Shared CRD expansion excludes defaults.
    sizes["properties"]["gpu"]
        .as_object_mut()
        .unwrap()
        .remove("default");
    for role in ["agent", "tools"] {
        sizes["properties"][role]
            .as_object_mut()
            .unwrap()
            .remove("additionalProperties");
    }
    schema["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["x-kubernetes-validations"] = serde_json::json!([
        {"rule":"!has(oldSelf.spec.retired) || !oldSelf.spec.retired || (has(self.spec.retired) && self.spec.retired)", "message":"Retirement is permanent"},
        {"rule":"!has(self.spec.retired) || !self.spec.retired || self.metadata.name != 'shepherd'", "message":"Cannot retire the root agent"}
    ]);
    serde_json::from_value(schema).expect("agent CRD")
}

mod catalog;
pub(crate) mod profile;
pub use profile::{AgentProfile, Hint, Rules};
fn builtin(s: &str) -> Result<Cap> {
    Ok(match s {
        "memory.readDescendants" => MemoryReadDescendants,
        "memory.cloneDescendants" => MemoryCloneDescendants,
        "message.send" => MessageSend,
        "directory.publish" => DirectoryPublish,
        "directory.history" => DirectoryHistory,
        "agents.manage" => ManageAgents,
        "agents.manageAll" => ManageAllAgents,
        "agents.scheduleSelf" => ScheduleSelf,
        "agents.schedule" => ScheduleAgents,
        "agents.scheduleAll" => ManageAllSchedules,
        _ => {
            let n = s
                .strip_prefix("delegate:")
                .ok_or_else(|| anyhow!("unknown capability"))?
                .parse::<u8>()?;
            ensure!(n > 0 && s == format!("delegate:{n}"), "invalid depth");
            Delegate(n)
        }
    })
}
pub fn label(c: Cap) -> String {
    match c {
        Extension(id, _) => catalog::current().name(id),
        MemoryReadDescendants => "memory.readDescendants",
        MemoryCloneDescendants => "memory.cloneDescendants",
        MessageSend => "message.send",
        DirectoryPublish => "directory.publish",
        DirectoryHistory => "directory.history",
        ManageAgents => "agents.manage",
        ManageAllAgents => "agents.manageAll",
        ScheduleSelf => "agents.scheduleSelf",
        ScheduleAgents => "agents.schedule",
        ManageAllSchedules => "agents.scheduleAll",
        Delegate(n) => return format!("delegate:{n}"),
    }
    .into()
}
pub(crate) fn configure_grants(grants: &[Cap], settings: &mut serde_json::Value) -> Result<()> {
    catalog::current().configure_network(grants, settings)
}
pub(crate) fn resolve_capabilities(names: &[String]) -> Result<Vec<Cap>> {
    catalog::current().resolve(&[], names, &[])
}

impl Definition {
    pub fn caps(&self, revoked: &[String]) -> Result<Vec<Cap>> {
        let mut caps = self.effective()?.grants;
        let revoked = resolve_capabilities(revoked)?;
        caps.retain(|cap| !revoked.contains(cap));
        Ok(caps)
    }
}
impl Agent {
    pub fn id(&self) -> String {
        self.uid().expect("persisted agent")
    }
    pub fn caps(&self) -> Result<Vec<Cap>> {
        if let Some(launch) = &self.spec.pinned {
            return catalog::current().resolve(&[], &launch.capabilities, &self.spec.revoked);
        }
        self.checked_grants(self.spec.definition.effective()?.grants)
    }
    pub(crate) fn checked_grants(&self, mut caps: Vec<Cap>) -> Result<Vec<Cap>> {
        let revoked = resolve_capabilities(&self.spec.revoked)?;
        caps.retain(|cap| !revoked.contains(cap));
        if let Some(binding) = self.binding() {
            let expected =
                catalog::current().resolve(std::slice::from_ref(&binding.profile), &[], &[])?;
            ensure!(
                expected.iter().all(|c| caps.contains(c)),
                "bound profile not granted"
            );
        } else {
            ensure!(
                !caps.iter().any(|c| catalog::current().bound(c)),
                "profile requires enrollment"
            );
        }
        Ok(caps)
    }
    pub fn runtime_class(&self) -> Result<Option<String>> {
        if let Some(launch) = &self.spec.pinned {
            return Ok(launch.runtime_class.clone());
        }
        let default = std::env::var("GROVE_DEFAULT_SECURE")
            .unwrap_or_else(|_| "false".into())
            .parse()?;
        let class = std::env::var("GROVE_SECURE_RUNTIME_CLASS").unwrap_or_default();
        resolve_class(self.spec.secure, default, &class)
    }
    pub fn fingerprint(&self) -> String {
        let grant = serde_json::to_string(&(&self.spec.definition, &self.spec.revoked)).unwrap();
        let tag = self
            .runtime_class()
            .map(|c| isolation_tag(c.as_deref()))
            .unwrap_or_else(|_| "invalid".into());
        // A harness can base its listener policy on the launch-time peer set.
        let mut binding = format!("isolation:{tag}:{grant}");
        if let Ok(caps) = self.caps() {
            let labels: Vec<_> = caps.into_iter().map(label).collect();
            binding.push_str(&serde_json::to_string(&labels).unwrap());
        }
        let peers = self.companion_names();
        if !peers.is_empty() {
            binding.push_str(":companions:");
            binding.push_str(&peers.join(","));
        }
        hash(&binding)
    }
    pub fn enabled(&self) -> bool {
        !self.spec.retired
            && !self.spec.suspended
            && self.metadata.deletion_timestamp.is_none()
            && self.selected().is_ok()
    }
}
pub fn validate_tools(tools: &[String]) -> Result<()> {
    ensure!(tools.len() <= 256, "too many tool names");
    for name in tools {
        ensure!(
            name.len() <= 128
                && name.split_once('.').is_some_and(|(s, t)| {
                    !s.is_empty()
                        && !t.is_empty()
                        && s.bytes().all(|b| b.is_ascii_lowercase())
                        && t.bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                }),
            "expected server.tool"
        );
    }
    Ok(())
}

impl Invocation {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.task.trim().is_empty() && self.task.len() <= 32768,
            "invalid task"
        );
        if let Some(name) = &self.task_name {
            ensure!(
                !name.is_empty()
                    && name.len() <= 63
                    && !name.starts_with('-')
                    && !name.ends_with('-')
                    && name
                        .bytes()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-'),
                "invalid task name"
            );
        }
        if let Some(text) = &self.instructions {
            ensure!(
                !text.trim().is_empty() && text.len() <= 32768,
                "invalid invocation instructions"
            );
        }
        if let Some(req) = &self.requirements {
            ensure!(
                !req.required_calls.is_empty()
                    && req.required_calls.len() <= 256
                    && req.required_diagnostics.len() <= 256,
                "invalid evidence requirements"
            );
            for call in &req.required_calls {
                ensure!(call.len() <= 1024, "invalid call requirement");
                let mut available = false;
                for option in call.split('|') {
                    let method = option.split(':').next().unwrap();
                    validate_tools(&[method.to_string()])?;
                    available |= self
                        .tools
                        .as_ref()
                        .is_none_or(|v| v.iter().any(|t| t == method));
                }
                ensure!(available, "required call outside selected tools");
            }
            ensure!(
                req.required_diagnostics
                    .iter()
                    .all(|d| !d.trim().is_empty() && d.len() <= 128),
                "invalid diagnostic"
            );
        }
        if let Some(tools) = &self.tools {
            validate_tools(tools)?;
        }
        match (&self.agent_uid, &self.inline) {
            (Some(uid), None) if !uid.is_empty() => Ok(()),
            (None, Some(d)) => d.caps(&[]).map(|_| ()),
            _ => bail!("choose one of agentUid and inline"),
        }
    }
    pub fn named(uid: String, task: String) -> Self {
        Self {
            task_name: None,
            instructions: None,
            requirements: None,
            tools: None,
            agent_uid: Some(uid),
            inline: None,
            task,
        }
    }
}
impl AgentRunSpec {
    pub fn new(invocation: Invocation) -> Self {
        Self {
            invocation,
            parent_run: None,
            schedule_uid: None,
            persistent: false,
            wake: None,
            hops: None,
            grant: None,
        }
    }
}
impl AgentScheduleSpec {
    pub fn is_self_schedule(&self, agent: &str) -> bool {
        self.creator.as_deref() == Some(agent)
            && self.owner.as_deref() == Some(agent)
            && self.invocation.agent_uid.as_deref() == Some(agent)
            && self.invocation.inline.is_none()
    }
    pub fn next_tick(&self, minute: i64) -> Result<i64> {
        next_tick(&self.cron, &self.timezone, minute)
    }
    pub fn tick(&self, now: i64) -> Result<bool> {
        tick(&self.cron, &self.timezone, now)
    }
}
// A fixed wall-clock minute may occur twice when the offset falls back.
// Keep both UTC instants eligible, as with the per-minute match predicate.
pub fn next_tick(cron: &str, timezone: &str, minute: i64) -> Result<i64> {
    use chrono::{LocalResult, TimeZone};
    use std::str::FromStr;
    let zone = chrono_tz::Tz::from_str(timezone)?;
    let instant = zone
        .timestamp_opt(minute, 0)
        .single()
        .ok_or_else(|| anyhow!("invalid timestamp"))?;
    let cron = croner::Cron::from_str(cron)?;
    let mut next = cron.find_next_occurrence(&instant, false)?.timestamp();
    if let LocalResult::Ambiguous(_, later) = zone.from_local_datetime(&instant.naive_local()) {
        // A restart may land anywhere in the repeated hour. Search the
        // second offset from the current instant, including minutes that
        // already passed under the first offset. tick() checks actual time.
        let second = instant.with_timezone(later.fixed_offset().offset());
        next = next.min(cron.find_next_occurrence(&second, false)?.timestamp());
    }
    ensure!(next > minute, "invalid cron deadline");
    Ok(next)
}
pub fn tick(cron: &str, timezone: &str, now: i64) -> Result<bool> {
    use chrono::TimeZone;
    use std::str::FromStr;
    ensure!(
        cron.split_whitespace().count() == 5,
        "expected five cron fields"
    );
    let zone = chrono_tz::Tz::from_str(timezone)?;
    let instant = zone
        .timestamp_opt(now, 0)
        .single()
        .ok_or_else(|| anyhow!("invalid timestamp"))?;
    let cron = croner::Cron::from_str(cron)?;
    Ok(cron.is_time_matching(&instant)?)
}

#[derive(Clone, Deserialize, Debug)]
pub struct Binding {
    pub claim: String,
    pub pvc: String,
    pub profile: String,
}
type Clients = BTreeMap<String, Vec<BTreeMap<String, String>>>;
static CLIENTS: std::sync::OnceLock<Clients> = std::sync::OnceLock::new();
pub fn shared_clients(name: &str) -> &'static [BTreeMap<String, String>] {
    CLIENTS
        .get()
        .and_then(|m| m.get(name))
        .map(Vec::as_slice)
        .unwrap_or_default()
}
static BINDINGS: std::sync::OnceLock<BTreeMap<String, Binding>> = std::sync::OnceLock::new();
pub fn load_bindings() -> Result<()> {
    catalog::init()?;
    let clients = serde_json::from_str(
        &std::env::var("GROVE_SHARED_CLIENTS").unwrap_or_else(|_| "{}".into()),
    )?;
    CLIENTS
        .set(clients)
        .map_err(|_| anyhow!("clients already loaded"))?;
    let map = serde_json::from_value(crate::runtime::settings()?["bindings"].clone())?;
    BINDINGS
        .set(map)
        .map_err(|_| anyhow!("bindings already initialized"))
}
fn bindings() -> &'static BTreeMap<String, Binding> {
    #[cfg(test)]
    return BINDINGS.get_or_init(BTreeMap::new);
    #[cfg(not(test))]
    BINDINGS.get().expect("bindings initialized at startup")
}
pub(crate) fn reserved_name(name: &str) -> bool {
    name == ROOT || bindings().contains_key(name) || !shared_clients(name).is_empty()
}
impl Agent {
    pub fn binding(&self) -> Option<&'static Binding> {
        bindings().get(&self.name_any())
    }
    pub fn workload(&self) -> String {
        self.binding()
            .map_or_else(|| home(&self.id()), |_| self.name_any())
    }
    pub fn sleep_policy(&self) -> SleepPolicy {
        let Some(r) = &self.spec.runtime else {
            return SleepPolicy::Disconnected;
        };
        r.sleep_policy.unwrap_or(match r.mode {
            Mode::Persistent => SleepPolicy::Never,
            Mode::OnDemand => SleepPolicy::Disconnected,
        })
    }
    pub fn persistent(&self) -> bool {
        self.sleep_policy() == SleepPolicy::Never
    }
}

#[derive(CustomResource, Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[kube(
    group = "agents.grove",
    version = "v1alpha1",
    kind = "GroveGroup",
    namespaced
)]
pub struct GroveGroupSpec {
    #[schemars(length(min = 1))]
    pub users: Vec<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum Subject {
    User { user: String },
    Group { group: String },
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Scope {
    pub match_labels: BTreeMap<String, String>,
}
#[derive(CustomResource, Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[kube(
    group = "agents.grove",
    version = "v1alpha1",
    kind = "GroveRoleBinding",
    namespaced
)]
pub struct GroveRoleBindingSpec {
    #[schemars(length(min = 1))]
    pub subjects: Vec<Subject>,
    #[schemars(regex(
        pattern = "^(admin|operator|user|backup-manager|[a-z0-9.-]+/[a-z][a-z0-9-]*)$"
    ))]
    pub role: String,
    /// An explicit empty matchLabels selects the entire namespace.
    pub selector: Scope,
    #[serde(default)]
    #[schemars(schema_with = "service_metadata")]
    pub metadata: BTreeMap<String, serde_json::Value>,
}

// additionalProperties: true alone allows the key, but Kubernetes prunes nested fields.
pub(crate) fn service_metadata(_: &mut schemars::gen::SchemaGenerator) -> schemars::schema::Schema {
    let mut schema = schemars::schema::SchemaObject {
        instance_type: Some(schemars::schema::InstanceType::Object.into()),
        ..Default::default()
    };
    schema.extensions.insert(
        "x-kubernetes-preserve-unknown-fields".into(),
        serde_json::Value::Bool(true),
    );
    schema.into()
}

/// Operator-owned registration. Gateways may update only the status subresource.
#[derive(CustomResource, Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[kube(
    group = "agents.grove",
    version = "v1alpha1",
    kind = "WakeDemand",
    namespaced,
    status = "WakeStatus"
)]
#[serde(rename_all = "camelCase")]
pub struct WakeDemandSpec {
    pub agent_uid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(max = 86400))]
    pub idle_seconds: Option<u32>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct WakeStatus {
    pub holders: std::collections::BTreeMap<String, i64>,
    pub idle: i64,
}

pub const ARCHIVED: &str = "agents.grove/archived";
pub const LIVE_RUNS: &str = "agents.grove/archived!=true";
pub const HISTORY: &str = "agents.grove/archived=true";
pub const RUN_REVISION: &str = "agents.grove/revision";

/// Public projection of operator-owned service-token state, named by Agent UID.
#[derive(CustomResource, Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[kube(
    group = "agents.grove",
    version = "v1alpha1",
    kind = "AgentTrust",
    plural = "agenttrusts",
    namespaced
)]
pub struct AgentTrustSpec {
    #[serde(rename = "agentUID")]
    pub agent_uid: String,
    #[schemars(length(min = 1))]
    pub keys: Vec<ServicePublicKey>,
    /// JWT ID to expiry in Unix seconds.
    pub revoked: BTreeMap<String, i64>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ServicePublicKey {
    pub kid: String,
    pub kty: String,
    pub crv: String,
    pub alg: String,
    #[serde(rename = "use")]
    pub usage: String,
    pub x: String,
    #[serde(rename = "expiresAt", skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
}
