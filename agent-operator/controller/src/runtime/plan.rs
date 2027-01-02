//! Tools plans for run startup and admission.
use super::*;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

// Pin the workspace mode to the physical owner so an operator rollout cannot
// change the driver digest and replace tools in an already running sandbox.
pub(super) const WORKSPACE_VOLUME: &str = "runtime.grove/tools-workspace";

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
struct Profile {
    groups: Vec<String>,
    optional: Vec<String>,
    network: Vec<String>,
    env: BTreeMap<String, String>,
    env_from: Vec<String>,
    group_env: Option<String>,
    writable_dirs: Vec<String>,
    require_agent: Option<String>,
}
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct GroupConfig {
    providers: Vec<String>,
    enrollment: Option<Vec<String>>,
}

pub(super) fn field<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str()
        .filter(|s| !s.is_empty())
        .with_context(|| format!("missing {k}"))
}
pub(super) fn inputs(
    revision: crate::revision::AgentRevision,
    row: &Value,
    installation: &Value,
) -> Result<(Value, Value)> {
    let spec = revision.spec;
    ensure!(
        field(&row["labels"], "agents.grove/agent")? == spec.agent_uid
            && spec.configuration.digest()? == spec.digest,
        "wrong tools revision"
    );
    let mut cfg = spec.configuration.settings;
    cfg["giteaServers"] = installation["giteaServers"].clone();
    ensure!(
        cfg["pool"] == installation["pool"],
        "storage revision mismatch"
    );
    Ok((cfg, json!(spec.configuration.inference)))
}

pub(super) fn build(row: &Value, cfg: &Value) -> Result<Value> {
    build_for(row, cfg, false)
}
pub(super) fn build_for(row: &Value, cfg: &Value, site: bool) -> Result<Value> {
    let split = direct::split(row);
    ensure!(!site || split, "unrequested tools server");
    let bindings = cfg["bindings"].as_object().context("missing bindings")?;
    let labels = &row["labels"];
    let identity = field(labels, "runtime.grove/task")?;
    let run = field(labels, RUN)?;
    let uid = Uuid::parse_str(field(row, "id")?)?;
    let owner = uid.to_string();
    let name = field(row, "name")?;
    let (target, port) = direct::resolve(cfg, row)?;
    let profile = field(labels, "runtime.grove/profile")?;
    ensure!(
        row["workspace"] == field(cfg, "workspace")?
            && labels["runtime.grove/tools"] == "operator"
            && labels["runtime.grove/preview"].as_str().unwrap_or("false") == "false"
            && !uid.is_nil()
            && name == sandbox(identity)
            && Uuid::parse_str(run)?.to_string() == run,
        "wrong tools owner"
    );
    let binding = bindings.get(identity).unwrap_or(&Value::Null);
    let claim = if binding.is_null() {
        ensure!(
            identity.len() == 17
                && identity.starts_with('o')
                && identity.as_bytes()[1..]
                    .iter()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                && profile == "operator",
            "unregistered home"
        );
        format!("task-{identity}-home")
    } else {
        ensure!(
            field(binding, "pvc")? == labels["agents.grove/home-uid"]
                && field(binding, "profile")? == profile,
            "home binding mismatch"
        );
        field(binding, "claim")?.to_string()
    };
    let task = labels["agents.grove/task-name"]
        .as_str()
        .unwrap_or(identity);
    ensure!(
        task.as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
            && task.len() <= 63
            && task
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
        "invalid task"
    );
    let mut grants = json!({format!("run-{run}"):["AGENT_OPERATOR_TOKEN"]});
    let mut selected = field(labels, "agents.grove/tools")?
        .split('.')
        .collect::<BTreeSet<_>>();
    ensure!(selected.remove("agents"), "missing operator grant");
    let additional = &cfg["additionalServer"];
    ensure!(
        direct::enabled(cfg, field(labels, "agents.grove/tools")?)? == split,
        "wrong MCP server set"
    );
    let inventory = additional["inventory"] == true;
    let mut policy = filesystem_policy(cfg, "toolsPolicy");
    ensure!(policy.is_object(), "missing tool policy");
    let mut env = BTreeMap::<String, String>::new();
    let mut dirs = vec!["memory".to_owned()];
    let mut keys = BTreeSet::<String>::new();
    let mut from = vec![];
    if site {
        grants = json!({});
        dirs.clear();
        policy["filesystem_policy"]["read_write"]
            .as_array_mut()
            .context("tool writes")?
            .retain(|v| v != "/history" && v != "/sandbox/data/memory");
    }
    let group_profile = if cfg["toolProfiles"].is_object() {
        let slot = if binding.is_null() { "*" } else { identity };
        let spec: Profile = serde_json::from_value(cfg["toolProfiles"][slot].clone())?;
        if let Some(expected) = &spec.require_agent {
            ensure!(
                labels["agents.grove/agent"] == *expected,
                "wrong enrolled agent"
            );
        }
        Some((slot, spec))
    } else {
        None
    };
    if site && !inventory {
        if let Some(list) = additional.get("providers") {
            keys.extend(serde_json::from_value::<Vec<String>>(list.clone())?);
        }
    } else if split && !site && inventory {
        // Only the framework process owns the operator grant and archive.
        env.insert("MCP_TOOLS".into(), json!(["agents", "memory"]).to_string());
    } else if let Some((slot, spec)) = group_profile {
        let mut groups = vec![];
        for g in spec.groups.into_iter().chain(
            spec.optional
                .into_iter()
                .filter(|g| selected.contains(g.as_str())),
        ) {
            if site && matches!(g.as_str(), "agents" | "memory") {
                continue;
            }
            let item: GroupConfig = serde_json::from_value(cfg["toolGroups"][slot][&g].clone())?;
            if item
                .enrollment
                .is_some_and(|ids| !ids.iter().any(|id| labels["agents.grove/agent"] == *id))
            {
                continue;
            }
            keys.extend(item.providers);
            groups.push(g);
        }
        if binding.is_null() {
            ensure!(
                selected.iter().all(|g| groups.iter().any(|s| s == g)),
                "unbound group"
            );
        }
        env = spec.env;
        if site {
            ensure!(
                spec.group_env.as_deref() == Some("MCP_TOOLS"),
                "site inventory requires MCP_TOOLS"
            );
            ensure!(
                !spec.writable_dirs.iter().any(|v| v == "memory"),
                "reserved memory mount"
            );
        }
        from = spec.env_from;
        for variable in &from {
            ensure!(
                !variable.is_empty()
                    && variable
                        .bytes()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
                    && !variable.starts_with("GROVE_"),
                "invalid public environment variable"
            );
        }
        if let Some(k) = spec.group_env {
            env.insert(k, serde_json::to_string(&groups)?);
        }
        for network in spec.network {
            let rule = &cfg["policy"]["network_policies"][&network];
            ensure!(rule.is_object(), "unknown network");
            policy["network_policies"][&network] = rule.clone();
        }
        for dir in spec.writable_dirs {
            ensure!(
                !matches!(
                    dir.as_str(),
                    "private" | "history" | "audit-core" | "audit-site"
                ),
                "reserved home directory"
            );
            ensure!(
                !dir.is_empty() && dir.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
                "invalid home directory"
            );
            let writes = policy["filesystem_policy"]["read_write"]
                .as_array_mut()
                .context("write paths")?;
            let index = writes
                .iter()
                .position(|v| v == "/history")
                .unwrap_or(writes.len());
            writes.insert(index, json!(format!("/sandbox/data/{dir}")));
            dirs.push(dir);
        }
    } else {
        let mut extensions = json!({});
        for group in selected {
            if split && additional["name"] == group {
                continue;
            }
            let v = &cfg["extensions"][group];
            ensure!(
                v["tools"].is_array() && v["executable"].is_string(),
                "unknown extension"
            );
            extensions[group] = json!({"tools":v["tools"],"executable":v["executable"]});
            if !v["providers"].is_null() {
                keys.extend(serde_json::from_value::<Vec<String>>(
                    v["providers"].clone(),
                )?);
            }
        }
        env.insert("GROVE_EXTENSIONS".into(), extensions.to_string());
    }
    if !site {
        env.insert(
            "GROVE_OPERATOR_URL".into(),
            field(cfg, "operatorURL")?.into(),
        );
    }
    let audit_config = &cfg["audit"];
    let enabled = match audit_config.get("enabled") {
        None => true,
        Some(v) => v.as_bool().context("invalid audit.enabled")?,
    };
    let audit = enabled && (!site || additional["audit"] == true);
    for key in [
        "GROVE_AUDIT_ENABLED",
        "GROVE_AUDIT_AGENT",
        "GROVE_AUDIT_PEER",
        "GROVE_AUDIT_SINK",
    ] {
        ensure!(!env.contains_key(key), "reserved audit configuration");
    }
    env.insert("GROVE_AUDIT_ENABLED".into(), audit.to_string());
    if audit && !audit_config["sink"].is_null() {
        let sink = &audit_config["sink"];
        field(sink, "type")?;
        let provider = field(sink, "provider")?;
        ensure!(
            cfg["providers"][provider].is_object(),
            "unknown audit provider"
        );
        keys.insert(provider.to_owned());
        env.insert("GROVE_AUDIT_SINK".into(), sink.to_string());
    }
    for provider in keys {
        ensure!(
            !provider.starts_with("run-")
                && !provider.starts_with("runtime-")
                && !provider.starts_with("memory-")
                && !matches!(provider.as_str(), "agent-operator" | "grove-runtime"),
            "reserved provider"
        );
        let mut vars = Vec::<String>::new();
        for cred in cfg["providers"][&provider]["credentials"]
            .as_array()
            .context("missing provider")?
        {
            vars.extend(serde_json::from_value::<Vec<String>>(
                cred["env_vars"].clone(),
            )?);
        }
        vars.sort();
        grants[provider] = json!(vars);
    }
    if site {
        for key in [
            "AGENT_OPERATOR_TOKEN",
            "GROVE_OPERATOR_URL",
            "MEMORY_REMOTE",
            "ARCHIVE_AUTH",
            "GROVE_TOOL_SELECTION",
        ] {
            ensure!(
                !env.contains_key(key)
                    && !from.iter().any(|v| v == key)
                    && !grants
                        .as_object()
                        .unwrap()
                        .values()
                        .any(|vars| vars.as_array().unwrap().contains(&json!(key))),
                "reserved site credential"
            );
        }
    }
    let mut mirror = Value::Null;
    if !site && cfg["providers"]["memory-git"].is_object() {
        let (key, url, profile) = published::binding(
            &repository::routed(cfg, repository::server(labels)?)?,
            field(labels, "agents.grove/agent")?,
        )?;
        ensure!(
            !env.contains_key("MEMORY_REMOTE") && !env.contains_key("ARCHIVE_AUTH"),
            "reserved mirror environment"
        );
        grants[&key] = json!(["ARCHIVE_AUTH"]);
        env.insert("MEMORY_REMOTE".into(), url);
        mirror = profile;
    }
    let target = if site {
        direct::site_endpoint(cfg, run)?
    } else {
        target
    };
    env.insert("RUN_ID".into(), run.into());
    env.insert("TASK_ID".into(), task.into());
    env.insert("MCP_AUTHORITY".into(), format!("{target}:{port}"));
    let mut physical = claim.clone();
    let mut prefix = String::new();
    if cfg["pool"].is_object() {
        ensure!(binding.is_null(), "unexpected static pooled home");
        let index = field(labels, pool::SHARD)?.parse::<u64>()?;
        ensure!(
            index < cfg["pool"]["count"].as_u64().context("shard count")?,
            "unknown shard"
        );
        physical = pool::claim(index);
        prefix = format!("{}/", pool::path(field(labels, "agents.grove/home-uid")?)?);
    } else {
        ensure!(labels[pool::SHARD].is_null(), "stale pooled owner");
    }
    let mut mounts=dirs.iter().map(|d|json!({"name":"data","mount_path":format!("/sandbox/data/{d}"),"sub_path":format!("{prefix}{d}"),"read_only":false})).collect::<Vec<_>>();

    let mut volumes = vec![];
    if !site || !dirs.is_empty() || audit {
        volumes.push(
            json!({"name":"data","persistent_volume_claim":{"claim_name":physical,"read_only":false}}),
        );
    }
    if !site {
        mounts.push(
            json!({"name":"data","mount_path":"/history","sub_path":format!("{prefix}history"),"read_only":false}),
        );
    }
    for key in [
        "GROVE_AUDIT_ENABLED",
        "GROVE_AUDIT_AGENT",
        "GROVE_AUDIT_PEER",
        "RUN_ID",
        "GROVE_AUDIT_SINK",
    ] {
        ensure!(
            !from.iter().any(|v| v == key)
                && !grants
                    .as_object()
                    .unwrap()
                    .values()
                    .any(|vars| vars.as_array().unwrap().contains(&json!(key))),
            "reserved audit identity"
        );
    }
    if audit {
        let peer = if site { "site" } else { "core" };
        let agent = field(labels, "agents.grove/agent")?;
        env.insert("GROVE_AUDIT_AGENT".into(), agent.to_owned());
        env.insert("GROVE_AUDIT_PEER".into(), peer.to_owned());
        policy["filesystem_policy"]["read_write"]
            .as_array_mut()
            .context("tools write policy")?
            .push(json!("/audit"));
        mounts.push(json!({"name":"data","mount_path":"/audit","sub_path":format!("{prefix}audit-{peer}"),"read_only":false}));
    }
    let mut driver = json!({"kubernetes":{"pod":{"node_selector":{"kubernetes.io/hostname":placement(cfg,&claim)}},
        "volumes":volumes,"containers":{"agent":{"volume_mounts":mounts}}}});
    if let Some(volume) = labels.get(WORKSPACE_VOLUME) {
        ensure!(volume == "empty_dir", "invalid tools workspace volume");
        driver["kubernetes"]["workspace_volume"] = volume.clone();
    }
    let (image, command) = if site {
        (&additional["image"], &additional["command"])
    } else {
        (&cfg["toolsImage"], &cfg["toolsEntrypoint"])
    };
    let name = if site {
        direct::site_peer(run)?
    } else {
        direct::name(row, uid)?
    };
    let digest = hash(&json!([env, from, grants, driver, policy, image, command]).to_string());
    Ok(
        json!({"name":name,"owner":owner,"identity":identity,"version":&digest[..20],"port":port,
        "claim":claim,"memoryProfile":mirror,"profile":profile,"driver":driver,"grants":grants,
        "env":env,"envFrom":from,"policy":policy}),
    )
}
pub(crate) fn cli_plan() -> Result<()> {
    let input: Value = serde_json::from_reader(std::io::stdin())?;
    let mut out = build(&input["row"], &input["settings"])?;
    if direct::split(&input["row"]) {
        out["additional"] = build_for(&input["row"], &input["settings"], true)?;
    }
    println!("{out}");
    Ok(())
}

fn credentials(profile: &Value) -> Result<Value> {
    let mut values = profile["credentials"].clone();
    for item in values.as_array_mut().context("credentials")? {
        item.as_object_mut()
            .context("credential")?
            .retain(|k, v| k != "description" && v != "");
    }
    Ok(values)
}
pub(super) fn validate(expected: &Value, live: &Value) -> Result<()> {
    let paths = expected["binaries"]
        .as_array()
        .context("binaries")?
        .iter()
        .map(|v| field(v, "path"))
        .collect::<Result<Vec<_>>>()?;
    ensure!(
        live["scope"] == "workspace"
            && !live["inference_capable"].as_bool().unwrap_or(false)
            && !paths.is_empty()
            && live["binaries"] == json!(paths)
            // OpenShell omits empty discovery when exporting credential-free profiles.
            && ((expected.get("discovery").is_some_and(Value::is_object)
                && expected["discovery"] == live["discovery"])
                || (expected["credentials"] == json!([])
                    && expected["discovery"] == json!({"credentials":[]})
                    && live.get("discovery").is_none()))
            && ["id", "endpoints"]
                .iter()
                .all(|k| !expected[*k].is_null() && expected[*k] == live[*k])
            && credentials(expected)? == credentials(live)?,
        "unexpected provider profile"
    );
    Ok(())
}
fn inference_policy(cfg: &Value, binding: &Value, profile: &Value) -> Result<Value> {
    let uri: axum::http::Uri = field(binding, "baseUrl")?.parse()?;
    let port = uri
        .port_u16()
        .unwrap_or(if uri.scheme_str() == Some("https") {
            443
        } else {
            80
        });
    let host = uri.host().context("inference host")?;
    let binaries = profile["binaries"]
        .as_array()
        .context("binaries")?
        .iter()
        .map(|path| json!({"path":path}))
        .collect::<Vec<_>>();
    let allowed = cfg["agentBinaries"].as_array().context("agent binaries")?;
    let endpoints = profile["endpoints"].as_array().context("endpoints")?;
    ensure!(
        profile["scope"] == "workspace"
            && profile["credentials"]
                .as_array()
                .is_some_and(|items| items.len() == 1)
            && profile["credentials"][0]["env_vars"] == json!([field(binding, "apiKeyEnv")?])
            && !binaries.is_empty()
            && binaries.iter().all(|b| allowed.contains(b))
            && !endpoints.is_empty()
            && endpoints
                .iter()
                .all(|e| e["host"] == host && e["port"] == port && e["enforcement"] == "enforce"),
        "inference provider drift"
    );
    Ok(json!({"endpoints":endpoints,"binaries":binaries}))
}
fn check_home(row: &Value, home: &Value) -> Result<()> {
    let uid = field(home, "uid")?;
    let ann = &home["annotations"];
    let labels = &row["labels"];
    ensure!(
        home["deletionTimestamp"].is_null()
            && ann[LAYOUT] == PRIVATE_HOME
            && home["labels"]["openshell.ai/sandbox-attachable-workspace"] == row["workspace"]
            && labels["agents.grove/home-uid"] == uid
            && ann["agents.grove/run"] == labels[RUN]
            && ann["agents.grove/agent"] == field(labels, "agents.grove/agent")?
            && ann["agents.grove/tools"] == field(labels, "agents.grove/tools")?,
        "unverified tools volume"
    );
    Ok(())
}
pub(super) async fn expected_owner_policy(
    client: &kube::Client,
    row: &Value,
    cfg: &Value,
    plan: &Value,
    inference: &Value,
) -> Result<Value> {
    let name = field(row, "name")?;
    let runtime = format!("runtime-{}", field(&row["labels"], RUN)?);
    let provider = inference["provider"].as_str();
    ensure!(
        cfg["inference"]["provider"] == inference["provider"]
            && (provider.is_none()
                || (cfg["inference"]["apiKeyEnv"] == inference["apiKeyEnv"]
                    && cfg["inference"]["baseUrl"] == inference["baseUrl"])),
        "inference settings disagree"
    );
    // These read-only requests depend only on the pinned plan. Fetch the
    // optional inference profile only after checking its attachment identity.
    let home = async {
        let pvc = pool::homes(client.clone(), cfg)
            .get(field(plan, "claim")?)
            .await?;
        if cfg["pool"].is_object() {
            let labels = &row["labels"];
            let index = field(labels, pool::SHARD)?.parse::<u64>()?;
            let volume = pool::volume(client.clone(), cfg, index).await?;
            ensure!(
                pvc.data["spec"]["shard"] == index
                    && pvc.data["spec"]["slot"] == 0
                    && pvc.data["spec"]["volume"] == volume
                    && pvc.data["spec"]["agent"] == labels["agents.grove/agent"]
                    && labels[pool::VOLUME] == volume
                    && pvc.annotations().get("agents.grove/prepared")
                        == Some(&format!(
                            "{}/{}",
                            field(labels, "agents.grove/home-uid")?,
                            volume
                        )),
                "unverified shard assignment"
            );
        }
        check_home(row, &json!(pvc.metadata))
    };
    let profile = |kind| async move { get(&["provider", "profile", "export", kind]).await };
    let ((), attached, runtime_profile) = tokio::try_join!(
        home,
        async { get(&["sandbox", "provider", "list", name]).await },
        profile("grove-runtime"),
    )?;
    ensure!(
        attached["next_page_token"]
            .as_str()
            .unwrap_or("")
            .is_empty(),
        "incomplete provider list"
    );
    let (target, port) = direct::resolve(cfg, row)?;
    let mut expected = owner_policy(
        cfg,
        &target,
        port,
        field(&row["labels"], RUN)?,
        direct::split(row),
    )?;
    let mut seen = BTreeSet::new();
    for item in attached["providers"]
        .as_array()
        .context("missing providers")?
    {
        let k = field(item, "name")?;
        ensure!(seen.insert(k), "duplicate provider");
        let kind = field(item, "type")?;
        let profile = if k == runtime {
            ensure!(
                kind == "grove-runtime"
                    && item["credential_keys"] == json!(["GROVE_RUNTIME_TOKEN"]),
                "wrong runtime binding"
            );
            let configured = &cfg["providers"][kind];
            validate(configured, &runtime_profile)?;
            configured.clone()
        } else {
            ensure!(
                Some(k) == provider
                    && item["credential_keys"] == json!([field(inference, "apiKeyEnv")?]),
                "unexpected attachment"
            );
            inference_policy(cfg, inference, &profile(kind).await?)?
        };
        let rule = format!("_provider_{}", k.replace('-', "_"));
        expected["network_policies"][&rule] =
            json!({"name":rule,"binaries":profile["binaries"],"endpoints":profile["endpoints"]});
    }
    ensure!(
        seen.contains(runtime.as_str()) && seen.len() == 1 + usize::from(provider.is_some()),
        "missing provider"
    );
    Ok(expected)
}

// Check the effective policy before admitting the pair.
pub(super) async fn check_owner(
    client: &kube::Client,
    row: &Value,
    cfg: &Value,
    plan: &Value,
    inference: &Value,
) -> Result<()> {
    let expected = expected_owner_policy(client, row, cfg, plan, inference).await?;
    let live = get(&["sandbox", "get", field(row, "name")?]).await?;
    check_live_owner(row, &live, &expected)
}

// Check the actual policy on the last live owner read under the mutation lock.
pub(super) fn check_live_owner(row: &Value, live: &Value, expected: &Value) -> Result<()> {
    if !row["labels"][pool::SHARD].is_null() {
        check_filesystem(&live["policy"], expected)?;
    }
    let starting = |v: &Value| {
        matches!(
            v["phase"].as_str(),
            Some("Pending" | "Provisioning" | "Starting")
        )
    };
    ensure!(
        live["id"] == row["id"]
            && live["workspace"] == row["workspace"]
            && live["labels"] == row["labels"]
            && (live["phase"] == "Ready" || (starting(row) && starting(live)))
            && expected["network_policies"].is_object()
            && live["policy"]["network_policies"] == expected["network_policies"],
        "effective owner policy mismatch"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_can_be_omitted_only_for_credential_free_profiles() {
        let mut profile = json!({"id":"public-index", "credentials":[],
            "discovery":{"credentials":[]}, "binaries":[{"path":"/adapter"}],
            "endpoints":[{"host":"index.example","port":8080}]});
        let mut live = profile.clone();
        live["binaries"] = json!(["/adapter"]);
        live["scope"] = json!("workspace");
        validate(&profile, &live).unwrap();
        live.as_object_mut().unwrap().remove("discovery");
        validate(&profile, &live).unwrap();
        for (field, value) in [
            ("discovery", json!({"credentials":["token"]})),
            ("credentials", json!([{"env_vars":["TOKEN"]}])),
            ("endpoints", json!([{"host":"other.example","port":8080}])),
            ("binaries", json!(["/shell"])),
        ] {
            let mut changed = live.clone();
            changed[field] = value;
            assert!(validate(&profile, &changed).is_err());
        }
        profile["credentials"] = json!([{"env_vars":["TOKEN"]}]);
        live["credentials"] = profile["credentials"].clone();
        assert!(validate(&profile, &live).is_err());
    }

    #[test]
    fn pooled_owner_requires_effective_landlock_on_last_read() {
        let cfg = json!({"pool":{},"policy":{"landlock":{"compatibility":"best_effort"},
            "filesystem_policy":{"read_write":["/sandbox/data"],"include_workdir":true}}});
        let mut policy = filesystem_policy(&cfg, "policy");
        policy["network_policies"] = json!({});
        let owner = json!({"id":"one","workspace":"lab","phase":"Ready",
            "labels":{(pool::SHARD):"0"},"policy":policy});
        let mut row = owner.clone();
        row.as_object_mut().unwrap().remove("policy");
        check_live_owner(&row, &owner, &policy).unwrap();
        for (path, value) in [
            ("/policy/landlock/compatibility", json!("best_effort")),
            ("/policy/landlock", Value::Null),
            ("/policy/filesystem_policy/include_workdir", json!(true)),
            ("/policy/filesystem_policy/read_write", json!(["/"])),
        ] {
            let mut changed = owner.clone();
            *changed.pointer_mut(path).unwrap() = value;
            assert!(check_live_owner(&row, &changed, &policy).is_err());
            check_live_owner(&row, &owner, &policy).unwrap();
        }
    }

    #[test]
    fn final_owner_read_rejects_replacement_retirement_or_changed_policy() {
        let expected = json!({"network_policies":{"agent-tools":{"port":12345}}});
        let row =
            json!({"id":"owner","workspace":"lab","phase":"Starting","labels":{"attempt":"a"}});
        let mut live = row.clone();
        live["policy"] = expected.clone();
        check_live_owner(&row, &live, &expected).unwrap();
        live["phase"] = json!("Ready");
        check_live_owner(&row, &live, &expected).unwrap();
        for (pointer, value) in [
            ("/id", json!("replacement")),
            ("/workspace", json!("other")),
            ("/phase", json!("Completed")),
            ("/labels/attempt", json!("b")),
            ("/policy/network_policies/agent-tools/port", json!(54321)),
        ] {
            let mut changed = live.clone();
            *changed.pointer_mut(pointer).unwrap() = value;
            assert!(
                check_live_owner(&row, &changed, &expected).is_err(),
                "{pointer}"
            );
        }
        assert!(check_live_owner(&live, &row, &expected).is_err());
    }

    #[test]
    fn inference_checks_actual_credential_scope_and_transport() {
        let cfg = json!({"agentBinaries":[{"path":"/opt/agent"}]});
        let binding = json!({"baseUrl":"https://model.example:8443/v1","apiKeyEnv":"MODEL_KEY"});
        let profile = json!({"scope":"workspace","binaries":["/opt/agent"],
            "credentials":[{"env_vars":["MODEL_KEY"]}],
            "endpoints":[{"host":"model.example","port":8443,"enforcement":"enforce"}]});
        let live = inference_policy(&cfg, &binding, &profile).unwrap();
        assert_eq!(live["binaries"], cfg["agentBinaries"]);
        for (pointer, value) in [
            ("/scope", json!("global")),
            ("/binaries/0", json!("/other")),
            ("/credentials/0/env_vars", json!(["MODEL_KEY", "OTHER"])),
            ("/endpoints/0/host", json!("other.example")),
            ("/endpoints/0/port", json!(443)),
            ("/endpoints/0/enforcement", json!("audit")),
        ] {
            let mut changed = profile.clone();
            *changed.pointer_mut(pointer).unwrap() = value;
            assert!(
                inference_policy(&cfg, &binding, &changed).is_err(),
                "{pointer}"
            );
        }
    }

    #[test]
    fn home_admission_pins_the_volume_agent_run_and_grants() {
        let a = "agents.grove";
        let row = json!({"workspace":"lab","labels":{
            (format!("{a}/home-uid")):"uid",(RUN):"run",
            (format!("{a}/agent")):"agent",(format!("{a}/tools")):"agents"}});
        let annotations = json!({(LAYOUT):PRIVATE_HOME,
            (format!("{a}/run")):"run",(format!("{a}/agent")):"agent",(format!("{a}/tools")):"agents"});
        let home = json!({"uid":"uid","annotations":annotations,
            "labels":{"openshell.ai/sandbox-attachable-workspace":"lab"}});
        check_home(&row, &home).unwrap();
        for key in annotations.as_object().unwrap().keys() {
            let mut changed = home.clone();
            changed["annotations"][key] = json!("stale");
            assert!(check_home(&row, &changed).is_err(), "{key}");
        }
        for key in ["uid", "deletionTimestamp"] {
            let mut changed = home.clone();
            changed[key] = json!("other");
            assert!(check_home(&row, &changed).is_err());
        }
    }
}

#[cfg(test)]
mod split_tests {
    use super::*;
    fn fixture() -> (Value, Value) {
        let run = Uuid::new_v4().to_string();
        let row = json!({"id":Uuid::new_v4().to_string(),"name":"t-o1234567890abcdef","workspace":"example",
            "labels":{(RUN):run,(direct::LABEL):run,(direct::SITE):"enabled","agents.grove/agent":"alice",
            "runtime.grove/tools":"operator","agents.grove/tools":"agents.notes",
            "runtime.grove/task":"o1234567890abcdef","runtime.grove/profile":"operator"}});
        let cfg = json!({"bindings":{},"workspace":"example","writer":"writer","repositoryUrl":"http://git",
            "providers":{"notes-api":{"credentials":[{"env_vars":["NOTES_TOKEN"]}]}},
            "toolsPolicy":{"filesystem_policy":{"read_write":["/tmp","/sandbox/data/memory","/history"]},"network_policies":{}},
            "toolsImage":"core","toolsEntrypoint":["/bin/tools"],"operatorURL":"http://operator",
            "directMcpDomain":"lab.svc.cluster.local","additionalServer":{"image":"notes","command":["/bin/notes"],"name":"notes","providers":["notes-api"]}});
        (row, cfg)
    }
    #[test]
    fn audit_sink_is_configured_independently_of_memory() -> Result<()> {
        let (row, mut cfg) = fixture();
        cfg["audit"] = json!({"enabled":true,"sink":{"type":"example","provider":"delivery","prefix":"events"}});
        cfg["providers"]["delivery"] = json!({"credentials":[{"env_vars":["DELIVERY_KEY"]}]});
        let core = build(&row, &cfg)?;
        assert_eq!(core["grants"]["delivery"], json!(["DELIVERY_KEY"]));
        assert!(core["memoryProfile"].is_null());
        let extra = build_for(&row, &cfg, true)?;
        assert!(extra["grants"]["delivery"].is_null());
        cfg["additionalServer"]["audit"] = json!(true);
        let extra = build_for(&row, &cfg, true)?;
        assert_eq!(
            extra["env"]["GROVE_AUDIT_SINK"],
            core["env"]["GROVE_AUDIT_SINK"]
        );
        assert_eq!(extra["grants"]["delivery"], json!(["DELIVERY_KEY"]));
        assert_eq!(extra["env"]["GROVE_AUDIT_ENABLED"], "true");
        let has_mount = |plan: &Value| {
            plan["driver"]["kubernetes"]["containers"]["agent"]["volume_mounts"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["mount_path"] == "/audit")
        };
        cfg["audit"]["enabled"] = json!(false);
        for plan in [build(&row, &cfg)?, build_for(&row, &cfg, true)?] {
            assert_eq!(plan["env"]["GROVE_AUDIT_ENABLED"], "false");
            assert!(plan["env"]["GROVE_AUDIT_SINK"].is_null());
            assert!(plan["grants"]["delivery"].is_null());
            assert!(!has_mount(&plan));
        }
        cfg["audit"]["enabled"] = json!(true);
        cfg["audit"]["sink"]["provider"] = json!("absent");
        assert!(build(&row, &cfg).is_err());
        cfg["audit"] = json!({"enabled":true});
        let local = build(&row, &cfg)?;
        assert!(local["env"]["GROVE_AUDIT_SINK"].is_null());
        assert!(has_mount(&local));
        Ok(())
    }
    #[test]
    fn mirror_access_is_per_agent_and_only_for_core_tools() -> Result<()> {
        let (mut row, mut cfg) = fixture();
        cfg["providers"]["memory-git"] = json!({"endpoints":[{"protocol":"rest"}]});
        let alice = build(&row, &cfg)?;
        let site = build_for(&row, &cfg, true)?;
        let (key, url, profile) = published::binding(&cfg, "alice")?;
        assert_eq!(alice["grants"][&key], json!(["ARCHIVE_AUTH"]));
        assert_eq!(alice["memoryProfile"], profile);
        assert!(site["memoryProfile"].is_null());
        assert!(!site.to_string().contains("ARCHIVE_AUTH"));
        assert!(!site.to_string().contains(&url));
        row["labels"]["agents.grove/agent"] = json!("bob");
        let bob = build(&row, &cfg)?;
        assert!(bob["grants"][&key].is_null());
        assert_ne!(bob["memoryProfile"]["endpoints"], profile["endpoints"]);
        assert!(!bob.to_string().contains(&url));
        Ok(())
    }
    #[test]
    fn dedicated_neighbors_share_only_their_own_memory_with_core_tools() -> Result<()> {
        let (mut row, mut cfg) = fixture();
        cfg["runtime"] = json!("runtime");
        cfg["template"] = json!("template");
        cfg["node"] = json!("worker");
        for (name, task, class) in [
            ("alice", "o1234567890abcdef", None),
            ("bob", "o1234567890abcde0", Some("kata")),
        ] {
            let claim = format!("task-{task}-home");
            row["name"] = json!(sandbox(task));
            row["labels"]["runtime.grove/task"] = json!(task);
            row["labels"]["agents.grove/agent"] = json!(name);
            let agent = driver(&cfg, &claim, class);
            let core = build(&row, &cfg)?;
            let site = build_for(&row, &cfg, true)?;
            let volumes = |driver: &Value| {
                let k = &driver["kubernetes"];
                let mut paths = std::collections::BTreeMap::new();
                for mount in k["containers"]["agent"]["volume_mounts"]
                    .as_array()
                    .unwrap()
                {
                    let volume = k["volumes"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|v| v["name"] == mount["name"])
                        .unwrap();
                    let path = field(mount, "mount_path").unwrap().to_owned();
                    let source = &volume["persistent_volume_claim"];
                    assert!(paths
                        .insert(
                            path,
                            json!([
                                source["claim_name"],
                                mount["sub_path"],
                                mount["read_only"],
                                source["read_only"]
                            ])
                        )
                        .is_none());
                }
                json!(paths)
            };
            assert_eq!(
                volumes(&agent),
                json!({
                    "/sandbox/data":[claim,"private",false,false],
                    "/sandbox/data/memory":[claim,"memory",true,false],
                    "/runtime":["runtime",null,true,true],
                    "/template":["template",null,true,true]
                })
            );
            assert_eq!(
                volumes(&core["driver"]),
                json!({
                    "/sandbox/data/memory":[claim,"memory",false,false],
                    "/history":[claim,"history",false,false],
                    "/audit":[claim,"audit-core",false,false]
                })
            );
            assert_eq!(volumes(&site["driver"]), json!({}));
            let mut audited = cfg.clone();
            audited["additionalServer"]["audit"] = json!(true);
            let adapter = build_for(&row, &audited, true)?;
            assert_eq!(
                volumes(&adapter["driver"]),
                json!({"/audit":[claim,"audit-site",false,false]})
            );
            assert_eq!(adapter["env"]["GROVE_AUDIT_AGENT"], name);
            assert_eq!(adapter["env"]["GROVE_AUDIT_PEER"], "site");
            assert_eq!(core["env"]["GROVE_AUDIT_PEER"], "core");
            // A stale pin must also deny the optional server, even with no mounts.
            cfg["bindings"][task] = json!({"claim":claim,"pvc":"old","profile":"operator"});
            row["labels"]["agents.grove/home-uid"] = json!(Uuid::new_v4().to_string());
            assert!(build(&row, &cfg).is_err());
            assert!(build_for(&row, &cfg, true).is_err());
        }
        Ok(())
    }

    #[test]
    fn pooled_neighbors_have_distinct_private_and_memory_mounts() -> Result<()> {
        let (mut row, mut cfg) = fixture();
        cfg["pool"] = json!({"count":2});
        cfg["node"] = json!("node-a");
        cfg["runtime"] = json!("");
        cfg["template"] = json!("");
        for index in 0..2 {
            row["labels"][pool::SHARD] = json!(index.to_string());
            let claim = pool::claim(index);
            let id = Uuid::new_v4().to_string();
            row["labels"]["agents.grove/home-uid"] = json!(id);
            let agent = home_driver(&cfg, &claim, None, &id, true, "test")?;
            let mounts = &agent["kubernetes"]["containers"]["agent"]["volume_mounts"];
            assert_eq!(mounts[0]["sub_path"], format!("homes/{id}/private"));
            assert_eq!(mounts[1]["sub_path"], format!("homes/{id}/memory"));
            assert_eq!(mounts[1]["read_only"], true);
            let tools = build(&row, &cfg)?;
            assert_eq!(
                tools["policy"]["landlock"]["compatibility"],
                "hard_requirement"
            );
            assert_eq!(
                tools["policy"]["filesystem_policy"]["include_workdir"],
                false
            );
            let k = &tools["driver"]["kubernetes"];
            assert_eq!(
                k["volumes"][0]["persistent_volume_claim"]["claim_name"],
                claim
            );
            assert_eq!(
                k["containers"]["agent"]["volume_mounts"][0]["sub_path"],
                mounts[1]["sub_path"]
            );
            assert_eq!(k["volumes"].as_array().unwrap().len(), 1);
            assert_eq!(
                k["containers"]["agent"]["volume_mounts"][1]["sub_path"],
                format!("homes/{id}/history")
            );
            assert_eq!(
                k["containers"]["agent"]["volume_mounts"][2]["sub_path"],
                format!("homes/{id}/audit-core")
            );
            assert!(!mounts.to_string().contains("audit-"));
            assert!(!k.to_string().contains("/private"));
        }
        row["labels"][pool::SHARD] = json!("2");
        assert!(build(&row, &cfg).is_err());
        row["labels"][pool::SHARD] = json!("1");
        row["labels"]["agents.grove/home-uid"] = json!("../neighbor");
        assert!(build(&row, &cfg).is_err());
        Ok(())
    }
    #[test]
    fn both_tools_use_ephemeral_workspaces_without_changing_explicit_mounts() -> Result<()> {
        let (mut row, mut cfg) = fixture();
        for site in [false, true] {
            let pinned = build_for(&row, &cfg, site)?;
            assert!(pinned["driver"]["kubernetes"]
                .get("workspace_volume")
                .is_none());
            row["labels"][WORKSPACE_VOLUME] = json!("empty_dir");
            let next = build_for(&row, &cfg, site)?;
            let mut expected = pinned["driver"].clone();
            expected["kubernetes"]["workspace_volume"] = json!("empty_dir");
            assert_eq!(next["driver"], expected);
            assert_ne!(next["version"], pinned["version"]);
            assert_eq!(next["grants"], pinned["grants"]);
            row["labels"]
                .as_object_mut()
                .unwrap()
                .remove(WORKSPACE_VOLUME);
        }
        row["labels"].as_object_mut().unwrap().remove(direct::SITE);
        cfg.as_object_mut().unwrap().remove("additionalServer");
        row["labels"]["agents.grove/tools"] = json!("agents");
        row["labels"][WORKSPACE_VOLUME] = json!("empty_dir");
        let single = build(&row, &cfg)?;
        assert_eq!(
            single["driver"]["kubernetes"]["workspace_volume"],
            "empty_dir"
        );
        assert_eq!(
            single["driver"]["kubernetes"]["volumes"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        row["labels"][WORKSPACE_VOLUME] = json!("unexpected");
        assert!(build(&row, &cfg).is_err());
        Ok(())
    }

    #[test]
    fn separate_grants_storage_and_endpoints() -> Result<()> {
        let (mut row, mut cfg) = fixture();
        let core = build(&row, &cfg)?;
        let site = build_for(&row, &cfg, true)?;
        let run = field(&row["labels"], RUN)?;
        assert_ne!(core["version"], site["version"]);
        for plan in [&core, &site] {
            assert_eq!(
                field(plan, "identity")?,
                field(&row["labels"], "runtime.grove/task")?
            );
        }
        assert_eq!(site["grants"], json!({"notes-api":["NOTES_TOKEN"]}));
        assert!(core["grants"]["notes-api"].is_null());
        assert_eq!(
            core["grants"][format!("run-{run}")],
            json!(["AGENT_OPERATOR_TOKEN"])
        );
        assert_eq!(
            core["grants"],
            json!({format!("run-{run}"):["AGENT_OPERATOR_TOKEN"]})
        );
        assert!(core["env"].get("MEMORY_REMOTE").is_none());
        assert_eq!(site["driver"]["kubernetes"]["volumes"], json!([]));
        assert_eq!(
            site["policy"]["filesystem_policy"]["read_write"],
            json!(["/tmp"])
        );
        assert!(
            site["env"]["MEMORY_REMOTE"].is_null() && site["env"]["GROVE_OPERATOR_URL"].is_null()
        );
        let manifest = direct::manifest(&cfg, run)?;
        for (plan, source, kind, suffix) in [
            (&core, "grove", "inventory", "inventory"),
            (&site, "notes", "url", "mcp"),
        ] {
            assert_eq!(
                manifest[source][kind],
                format!("https://{}/{suffix}", field(&plan["env"], "MCP_AUTHORITY")?)
            );
        }
        cfg["additionalServer"]["providers"] = json!(["agent-operator"]);
        assert!(build_for(&row, &cfg, true).is_err());
        row["labels"]["agents.grove/tools"] = json!("agents");
        assert!(build_for(&row, &cfg, true).is_err());
        row["labels"].as_object_mut().unwrap().remove(direct::SITE);
        assert!(build(&row, &cfg).is_ok());
        assert!(build_for(&row, &cfg, true).is_err());
        Ok(())
    }
    #[test]
    fn site_inventory_cannot_claim_memory_or_operator() -> Result<()> {
        let (row, mut cfg) = fixture();
        cfg["additionalServer"]["inventory"] = json!(true);
        cfg["toolProfiles"] = json!({"*":{"groups":["agents","memory"],"optional":["notes"],"groupEnv":"MCP_TOOLS","writableDirs":["shared"]}});
        cfg["toolGroups"] =
            json!({"*":{"notes":{"providers":["notes-api"],"enrollment":["alice"]}}});
        let site = build_for(&row, &cfg, true)?;
        assert_eq!(site["env"]["MCP_TOOLS"], r#"["notes"]"#);
        assert_eq!(site["grants"], json!({"notes-api":["NOTES_TOKEN"]}));
        let mounts = site["driver"]["kubernetes"]["containers"]["agent"]["volume_mounts"]
            .as_array()
            .unwrap();
        assert_eq!(mounts.len(), 1);
        assert_eq!(mounts[0]["sub_path"], "shared");
        cfg["toolProfiles"]["*"]["writableDirs"] = json!(["memory"]);
        assert!(build_for(&row, &cfg, true).is_err());
        cfg["toolProfiles"]["*"]["writableDirs"] = json!([]);
        cfg["toolGroups"]["*"]["notes"]["enrollment"] = json!(["other"]);
        assert!(build_for(&row, &cfg, true).is_err());
        Ok(())
    }
}
