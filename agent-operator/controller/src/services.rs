//! Only the administrator may define workloads, trust roots and access roles.
use crate::resources::{Agent, Companion, CompanionPort};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::OnceLock};

#[derive(Debug, Clone, Serialize, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceSpec {
    pub access: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ready_on_events: bool,
    #[serde(default, skip_serializing_if = "Readiness::automatic")]
    pub readiness: Readiness,
    #[serde(default)]
    pub identity: Identity,
    #[serde(flatten)]
    pub target: Target,
}
#[derive(Debug, Clone, Serialize, PartialEq, Deserialize)]
#[serde(tag = "target", rename_all = "camelCase", deny_unknown_fields)]
pub enum Target {
    Agent {
        port: u16,
    },
    Companion {
        image: String,
        host: String,
        ca: String,
        port: u16,
        #[serde(rename = "targetPort")]
        target_port: u16,
        #[serde(default, rename = "kubernetesApi")]
        kubernetes_api: bool,
        #[serde(default, rename = "configRef")]
        config_ref: Option<String>,
        #[serde(default, rename = "secretRef")]
        secret_ref: Option<String>,
        #[serde(default)]
        options: BTreeMap<String, String>,
    },
}
#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Identity {
    #[default]
    None,
    Preamble,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Readiness {
    #[default]
    Automatic,
    Reported,
}
impl Readiness {
    fn automatic(&self) -> bool {
        *self == Self::Automatic
    }
}
pub const APP_PORT_NAME: &str = "app";
pub type Catalog = BTreeMap<String, ServiceSpec>;
static SERVICES: OnceLock<Catalog> = OnceLock::new();
fn parse(raw: &str) -> Result<Catalog> {
    let entries: Catalog = serde_json::from_str(raw)?;
    for (name, spec) in &entries {
        ensure!(
            !name.is_empty()
                && name.len() <= 63
                && name.as_bytes()[0].is_ascii_lowercase()
                && !name.ends_with('-')
                && name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
            "invalid service name"
        );
        ensure!(spec.access.contains('/'), "expected namespaced access role");
        ensure!(
            !spec.ready_on_events || matches!(spec.target, Target::Agent { .. }),
            "readyOnEvents requires an agent service"
        );
        ensure!(
            spec.readiness == Readiness::Automatic
                || (!spec.ready_on_events && matches!(spec.target, Target::Agent { .. })),
            "reported readiness requires an agent service without readyOnEvents"
        );
        if let Target::Agent { port } = spec.target {
            ensure!(
                port > 0 && spec.identity == Identity::None,
                "agent services require a nonzero HTTP port and no preamble"
            );
            ensure!(
                name.len() <= 19 && !name.contains("--"),
                "invalid OpenShell service name"
            );
        }
        if let Target::Companion {
            host,
            ca,
            image,
            port,
            target_port,
            ..
        } = &spec.target
        {
            ensure!(
                !host.is_empty()
                    && !image.is_empty()
                    && ca.contains("BEGIN CERTIFICATE")
                    && *port > 0
                    && *target_port > 0,
                "invalid service"
            );
        }
    }
    if entries
        .values()
        .any(|s| matches!(s.target, Target::Companion { .. }))
    {
        ensure!(
            matches!(
                entries.get("app").map(|s| &s.target),
                Some(Target::Agent { .. })
            ),
            "companions require an app endpoint"
        );
    }
    Ok(entries)
}
pub fn init() -> Result<()> {
    let c = parse(&std::env::var("GROVE_SERVICES").unwrap_or_else(|_| "{}".into()))?;
    SERVICES
        .set(c)
        .map_err(|_| anyhow::anyhow!("catalog already initialized"))
}
fn catalog() -> &'static Catalog {
    SERVICES.get_or_init(|| {
        #[cfg(test)]
        return parse(r#"{"app":{"access":"grove/direct","target":"agent","port":4500},"viewer":{"access":"sample.test/read","target":"agent","port":8123},"example":{"access":"sample.test/read","target":"companion","image":"fixture","port":443,"targetPort":8443,"host":"example.test","ca":"BEGIN CERTIFICATE"}}"#).unwrap();
        #[cfg(not(test))]
        Catalog::new()
    })
}
impl Agent {
    fn catalog(&self) -> &Catalog {
        match &self.spec.pinned {
            Some(l) => &l.catalog,
            None => catalog(),
        }
    }
    pub fn selected(&self) -> Result<BTreeMap<&str, &ServiceSpec>> {
        let mut out = BTreeMap::new();
        let mut ports = std::collections::BTreeSet::new();
        for name in &self.spec.services {
            let spec = self.catalog().get(name).context("unknown agent service")?;
            if let Target::Agent { port } = spec.target {
                ensure!(ports.insert(port), "duplicate application port");
            }
            ensure!(
                out.insert(name.as_str(), spec).is_none(),
                "duplicate service"
            );
        }
        Ok(out)
    }
    // Companions consume the private app endpoint. This dependency never
    // adds app to selected(), which governs external grant issuance.
    pub fn application_ports(&self) -> Result<BTreeMap<&str, u16>> {
        let mut ports = BTreeMap::new();
        for (name, service) in self.selected()? {
            match service.target {
                Target::Agent { port } => {
                    ports.insert(name, port);
                }
                Target::Companion { .. } => {
                    ports.insert("app", app_port(self.catalog())?);
                }
            }
        }
        if !self.clients().is_empty() {
            ports.insert("app", app_port(self.catalog())?);
        }
        ensure!(
            ports
                .values()
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                == ports.len(),
            "duplicate application port"
        );
        Ok(ports)
    }
    pub fn reported_services(&self) -> Result<Vec<String>> {
        Ok(self
            .application_ports()?
            .into_keys()
            .filter(|name| {
                self.catalog()
                    .get(*name)
                    .is_some_and(|s| s.readiness == Readiness::Reported)
            })
            .map(str::to_owned)
            .collect())
    }
    pub fn companion_names(&self) -> Vec<&str> {
        self.selected()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(name, s)| matches!(s.target, Target::Companion { .. }).then_some(name))
            .collect()
    }
    pub fn deployments(&self) -> Result<Vec<Companion>> {
        let mut specs = vec![];
        for (name, s) in self.selected()? {
            if let Target::Companion {
                image,
                port,
                target_port,
                kubernetes_api,
                secret_ref,
                config_ref,
                options,
                ..
            } = &s.target
            {
                specs.push(Companion {
                    name: name.into(),
                    image: image.clone(),
                    kubernetes_api: *kubernetes_api,
                    secret_ref: secret_ref.clone(),
                    config_ref: config_ref.clone(),
                    options: options.clone(),
                    ports: vec![CompanionPort {
                        name: "wss".into(),
                        port: *port,
                        target_port: *target_port,
                    }],
                });
            }
        }
        Ok(specs)
    }
}
fn app_port(c: &Catalog) -> Result<u16> {
    match c.get("app").context("missing app")?.target {
        Target::Agent { port } => Ok(port),
        _ => anyhow::bail!("app must target the agent"),
    }
}
pub fn application_name(uid: &str, service: &str) -> String {
    if service == "app" {
        format!("grove-app-{uid}")
    } else {
        crate::resources::key("grove-app-", &format!("{uid}/{service}"))
    }
}
pub fn resolved(a: &Agent) -> Result<Catalog> {
    let mut entries: Catalog = a
        .selected()?
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect();
    if a.application_ports()?.contains_key("app") {
        entries.insert(
            "app".into(),
            a.catalog().get("app").context("missing app")?.clone(),
        );
    }
    Ok(entries)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn multiple_services_and_private_companion_upstream() -> Result<()> {
        let (app, _, _) = crate::tests::fixture().await;
        let mut agent = app.agents.get("shepherd").await?;
        agent.spec.services = vec!["app".into(), "viewer".into()];
        assert_eq!(
            agent.application_ports()?,
            BTreeMap::from([("app", 4500), ("viewer", 8123)])
        );
        assert_ne!(
            application_name("a", "app"),
            application_name("a", "viewer")
        );
        agent.spec.services.push("viewer".into());
        assert!(agent.selected().is_err());
        agent.spec.services = vec!["example".into()];
        assert!(!agent.selected()?.contains_key("app"));
        assert_eq!(agent.application_ports()?, BTreeMap::from([("app", 4500)]));
        agent.spec.services.clear();
        assert!(agent.application_ports()?.is_empty());
        Ok(())
    }

    #[test]
    fn readiness_is_pinned_only_when_selected() -> Result<()> {
        let entries = parse(
            r#"{"app":{"target":"agent","port":4500,"access":"grove/direct","readyOnEvents":true},"other":{"target":"agent","port":4501,"access":"grove/other"}}"#,
        )?;
        let stored = serde_json::to_value(&entries)?;
        assert_eq!(stored["app"]["readyOnEvents"], true);
        assert!(stored["other"].get("readyOnEvents").is_none());
        assert_eq!(serde_json::from_value::<Catalog>(stored)?, entries);
        Ok(())
    }

    #[test]
    fn deployment_owns_service_definitions() {
        assert!(parse(r#"{"app":{"target":"agent","port":8134,"access":"grove/direct"}}"#).is_ok());
        assert!(parse(r#"{"x":{"target":"companion","access":"grove/direct"}}"#).is_err());
        for bad in [
            r#"{"target":"agent","access":"grove/direct"}"#,
            r#"{"target":"agent","port":0,"access":"grove/direct"}"#,
            r#"{"target":"agent","port":65536,"access":"grove/direct"}"#,
            r#"{"target":"agent","port":80,"access":"user"}"#,
            r#"{"target":"agent","port":80,"access":"grove/direct","identity":"preamble"}"#,
        ] {
            assert!(parse(&format!(r#"{{"x":{bad}}}"#)).is_err());
        }
    }
}
