//! Administration of the multiplayer plugin's own namespaced API.
pub mod ssh;
use anyhow::{Context, Result, bail, ensure};
use kube::{
    Api, Client, ResourceExt,
    api::{DeleteParams, DynamicObject as Object, PostParams, Preconditions},
    core::{ApiResource, GroupVersionKind},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs;
pub const HELP: &str = r#"grove token AGENT --service multiplayer
grove proxy access grant USER --selector KEY=VALUE --provider NAME
grove proxy access revoke USER --selector KEY=VALUE
grove proxy invite USER AGENT --endpoint wss://HOST[:PORT] --ca PEM > invite.json
grove proxy join invite.json [--chat|--codex|--check]
Join reads a short-lived Grove grant from CODEX_PROXY_TOKEN."#;
#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct Invitation {
    pub user: String,
    pub agent: String,
    pub uid: String,
    pub endpoint: String,
    pub ca: String,
}

fn name(s: &str) -> Result<()> {
    ensure!(
        !s.is_empty()
            && s.len() <= 253
            && s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b".-".contains(&b))
            && s.split('.')
                .all(|p| !p.is_empty() && !p.starts_with('-') && !p.ends_with('-')),
        "Invalid resource name"
    );
    Ok(())
}
impl Invitation {
    pub fn destination(&self) -> Result<(String, u16)> {
        name(&self.agent)?;
        name(&self.user)?;
        name(&self.uid)?;
        let u = url::Url::parse(&self.endpoint)?;
        ensure!(
            u.scheme() == "wss"
                && u.username() == ""
                && u.password().is_none()
                && u.path() == "/"
                && u.query().is_none()
                && u.fragment().is_none(),
            "Expected wss://HOST[:PORT]"
        );
        let host = u.host_str().context("Missing hostname")?;
        name(host)?;
        ensure!(
            self.ca.contains("-----BEGIN CERTIFICATE-----") && !self.ca.contains("PRIVATE KEY"),
            "Expected public PEM CA certificates only"
        );
        Ok((host.into(), u.port().unwrap_or(443)))
    }
}

fn resource(group: &str, kind: &str, plural: &str) -> ApiResource {
    ApiResource::from_gvk_with_plural(&GroupVersionKind::gvk(group, "v1alpha1", kind), plural)
}
const ROLE: &str = "codex-proxy.grove/participant";

fn binding(user: &str, selector: &str) -> Result<(String, Value)> {
    name(user)?;
    let (key, value) = selector.split_once('=').context("Expected key=value")?;
    ensure!(
        !key.is_empty() && !value.is_empty() && !value.contains('='),
        "Expected a single label"
    );
    let id = format!(
        "participant-{}",
        &format!("{:x}", Sha256::digest(format!("{user}:{selector}")))[..24]
    );
    Ok((
        id,
        json!({"role":ROLE,"subjects":[{"user":user}],"selector":{"matchLabels":{(key):value}}}),
    ))
}

pub async fn admin(client: Client, ns: &str, args: &[String]) -> Result<()> {
    let bindings: Api<Object> = Api::namespaced_with(
        client.clone(),
        ns,
        &resource(
            "agents.grove",
            "GroveRoleBinding",
            "groverolebindings",
        ),
    );
    let a: Vec<_> = args.iter().map(String::as_str).collect();
    match a.as_slice() {
        [
            "access",
            "grant",
            user,
            "--selector",
            label,
            "--provider",
            model,
        ] => {
            ensure!(
                (1..=128).contains(&model.len())
                    && model
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)),
                "Invalid provider name"
            );
            let (id, mut spec) = binding(user, label)?;
            spec["metadata"] = json!({"provider":{"local":model}});
            let obj: Object = serde_json::from_value(
                json!({"apiVersion":"agents.grove/v1alpha1","kind":"GroveRoleBinding","metadata":{"name":id},"spec":spec}),
            )?;
            bindings.create(&PostParams::default(), &obj).await?;
            println!("Created {id}. Reconcile the inference router.");
        }
        ["access", "revoke", user, "--selector", label] => {
            let (id, spec) = binding(user, label)?;
            let obj = bindings.get(&id).await?;
            for key in ["role", "subjects", "selector"] {
                ensure!(
                    obj.data["spec"][key] == spec[key],
                    "Refusing to revoke an unrelated grant"
                );
            }
            bindings
                .delete(
                    &id,
                    &DeleteParams {
                        preconditions: Some(Preconditions {
                            uid: Some(obj.uid().context("UID")?),
                            resource_version: Some(obj.resource_version().context("version")?),
                        }),
                        ..Default::default()
                    },
                )
                .await?;
            println!("Removed {id}. Reconcile the inference router.");
        }
        ["invite", user, agent, "--endpoint", endpoint, "--ca", ca] => {
            name(agent)?;
            let agents: Api<Object> = Api::namespaced_with(
                client,
                ns,
                &resource("agents.grove", "Agent", "agents"),
            );
            let uid = agents.get(agent).await?.uid().context("Agent UID")?;
            let i = Invitation {
                user: user.to_string(),
                agent: agent.to_string(),
                uid,
                endpoint: endpoint.to_string(),
                ca: fs::read_to_string(ca)?,
            };
            i.destination()?;
            println!("{}", serde_json::to_string_pretty(&i)?);
        }
        _ => bail!(HELP),
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn invitation_accepts_only_a_tls_origin_and_public_certificates() -> Result<()> {
        let mut i = Invitation {
            user: "alice".into(),
            agent: "nova".into(),
            uid: "uid".into(),
            endpoint: "wss://example.org:8443".into(),
            ca: "-----BEGIN CERTIFICATE-----".into(),
        };
        assert_eq!(i.destination()?, ("example.org".into(), 8443));
        for url in [
            "ws://example.org",
            "wss://user@example.org",
            "wss://example.org/?token=abc",
            "wss://example.org/path",
        ] {
            i.endpoint = url.into();
            assert!(i.destination().is_err());
        }
        i.endpoint = "wss://example.org".into();
        i.ca.push_str("-----BEGIN PRIVATE KEY-----");
        assert!(i.destination().is_err());
        Ok(())
    }
    #[test]
    fn selector_is_explicit() {
        assert!(binding("bob", "").is_err());
        assert!(binding("bob", "team=").is_err());
        assert_ne!(
            binding("bob", "team=dev").unwrap().0,
            binding("bob", "team=sre").unwrap().0
        );
    }
}
