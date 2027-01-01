//! Admission is a launch step. No route worker owns live connections.
use super::*;
use k8s_openapi::api::networking::v1::NetworkPolicy;
use kube::{
    core::{ApiResource, DynamicObject, GroupVersionKind},
    Client,
};
use plan::field;
use std::collections::BTreeSet;
mod native;
pub(super) use native::revoke;
const OWNER: &str = "runtime.grove/tool-owner";
const VERSION: &str = "runtime.grove/tool-version";
fn sandboxes(client: Client) -> Api<DynamicObject> {
    let resource = ApiResource::from_gvk_with_plural(
        &GroupVersionKind::gvk("agents.x-k8s.io", "v1beta1", "Sandbox"),
        "sandboxes",
    );
    Api::default_namespaced_with(client, &resource)
}

fn peer_matches(peer: &Value, plan: &Value) -> bool {
    peer["phase"] == "Ready"
        && peer["name"] == plan["name"]
        && peer["labels"][OWNER] == plan["owner"]
        && peer["labels"][VERSION] == plan["version"]
}
fn network_matches(policy: &Value, expected: &Value) -> bool {
    let (Some(policy), Some(expected)) = (policy.as_object(), expected.as_object()) else {
        return false;
    };
    // OpenShell omits empty maps when serializing an isolated sandbox.
    match policy.get("network_policies") {
        None => {
            expected.is_empty()
                && policy
                    .get("filesystem_policy")
                    .is_some_and(Value::is_object)
        }
        Some(actual) => actual.as_object() == Some(expected),
    }
}
async fn verify(row: &Value, plan: &Value, cfg: &Value, policy: &Value) -> Result<()> {
    let name = field(row, "name")?;
    let attached = get(&["sandbox", "provider", "list", name]).await?;
    ensure!(
        attached["next_page_token"]
            .as_str()
            .unwrap_or_default()
            .is_empty(),
        "partial list"
    );
    let grants = plan["grants"].as_object().context("grants")?;
    let mut seen = BTreeSet::new();
    let mut expected = policy["network_policies"].clone();
    for item in attached["providers"].as_array().context("providers")? {
        let key = field(item, "name")?;
        let mut keys = item["credential_keys"]
            .as_array()
            .context("keys")?
            .iter()
            .map(|v| v.as_str().context("key"))
            .collect::<Result<Vec<_>>>()?;
        keys.sort();
        ensure!(
            seen.insert(key) && grants.get(key) == Some(&json!(keys)),
            "wrong grant"
        );
        let kind = if key
            .strip_prefix("run-")
            .is_some_and(|id| Uuid::parse_str(id).is_ok())
        {
            "agent-operator"
        } else {
            key
        };
        ensure!(item["type"] == kind, "provider type");
        let profile = if plan["memoryProfile"]["id"] == kind {
            plan["memoryProfile"].clone()
        } else {
            cfg["providers"][kind].clone()
        };
        plan::validate(
            &profile,
            &get(&["provider", "profile", "export", kind]).await?,
        )?;
        let rule = format!("_provider_{}", key.replace('-', "_"));
        expected[&rule] =
            json!({"name":rule,"endpoints":profile["endpoints"],"binaries":profile["binaries"]});
    }
    ensure!(seen.len() == grants.len(), "missing grant");
    let live = get(&["sandbox", "get", name]).await?;
    if cfg["pool"].is_object() {
        check_filesystem(&live["policy"], policy)?;
    }
    ensure!(
        live["id"] == row["id"]
            && live["workspace"] == row["workspace"]
            && live["labels"] == row["labels"]
            && live["phase"] == "Ready"
            && network_matches(&live["policy"], &expected),
        "effective policy mismatch"
    );
    Ok(())
}

pub(super) async fn admit(app: &App, owner: &Value, peer: &Value, site: bool) -> Result<()> {
    let run = field(&owner["labels"], RUN)?;
    let revision = crate::revision::for_run(app.db.lock().await.connection(), run)?
        .context("missing pinned revision")?;
    let (cfg, inference) = plan::inputs(revision, owner, &settings()?)?;
    let p = plan::build_for(owner, &cfg, site)?;
    ensure!(peer_matches(peer, &p), "unverified tools peer");
    plan::check_owner(&app.client, owner, &cfg, &p, &inference).await?;
    verify(peer, &p, &cfg, &p["policy"]).await?;
    native::publish(app, &cfg, owner, peer).await?;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn isolated_peer_may_omit_only_an_empty_network_map() {
        let isolated = json!({"filesystem_policy":{}});
        let grant = json!({"service":{"name":"service"}});
        let routed = json!({"network_policies":grant});
        assert!(network_matches(&isolated, &json!({})));
        assert!(network_matches(&routed, &grant));
        assert!(!network_matches(&isolated, &grant));
        assert!(!network_matches(&routed, &json!({})));
        assert!(!network_matches(&json!({}), &json!({})));
        assert!(!network_matches(
            &json!({"network_policies":null}),
            &json!({})
        ));
    }
}
