//! Processes share capability names. Numeric indices never leave this process.
use super::*;
use std::sync::OnceLock;

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
struct ExtensionRule {
    delegable: bool,
    requires_enrollment: bool,
    /// Operator-owned OpenShell rule, never supplied by an agent.
    network: Option<AgentNetwork>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentNetwork {
    binaries: Vec<String>,
    host: String,
    rules: Vec<HttpRule>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HttpRule {
    method: String,
    path: String,
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Catalog {
    capabilities: BTreeMap<String, ExtensionRule>,
    profiles: BTreeMap<String, Vec<String>>,
}
static CATALOG: OnceLock<Catalog> = OnceLock::new();

pub(super) fn init() -> Result<()> {
    let json = match std::env::var("GROVE_CATALOG") {
        Ok(v) => v,
        Err(std::env::VarError::NotPresent) => "{}".into(),
        Err(err) => return Err(err.into()),
    };
    CATALOG
        .set(Catalog::read(&json)?)
        .map_err(|_| anyhow!("catalog already initialized"))
}

pub(super) fn current() -> &'static Catalog {
    #[cfg(test)]
    return CATALOG.get_or_init(||Catalog::read(r#"{"capabilities":{"project.edit":{},"project.review":{}},"profiles":{"editor":["project.edit"],"reviewer":["project.review"],
        "test-send":["message.send"],"test-clock":["agents.scheduleSelf"],
        "test-coordinator":["delegate:3","agents.schedule","agents.manage"]}}"#).unwrap());
    #[cfg(not(test))]
    CATALOG.get().expect("catalog initialized at startup")
}

impl Catalog {
    fn read(json: &str) -> Result<Self> {
        let this: Self = serde_json::from_str(json)?;
        let valid = |s: &str| {
            (1..=128).contains(&s.len())
                && s.as_bytes()[0].is_ascii_alphabetic()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        };
        for name in this.capabilities.keys() {
            ensure!(
                valid(name) && builtin(name).is_err(),
                "invalid or reserved capability {name}"
            );
        }
        for (name, caps) in &this.profiles {
            ensure!(valid(name), "invalid profile {name}");
            for cap in caps {
                this.parse(cap)?;
            }
        }
        Ok(this)
    }
    pub(super) fn configure_network(
        &self,
        grants: &[Cap],
        settings: &mut serde_json::Value,
    ) -> Result<()> {
        use serde_json::json;
        for &grant in grants {
            let Extension(id, _) = grant else { continue };
            let cap = self.name(id);
            let Some(net) = &self.capabilities[cap].network else {
                continue;
            };
            ensure!(
                !net.binaries.is_empty()
                    && net
                        .binaries
                        .iter()
                        .all(|s| s.starts_with('/') && !s.contains('*')),
                "invalid network binaries for {cap}"
            );
            ensure!(
                !net.rules.is_empty()
                    && net
                        .rules
                        .iter()
                        .all(|r| matches!(r.method.as_str(), "GET" | "HEAD" | "POST")
                            && r.path.starts_with('/')),
                "invalid HTTP rules for {cap}"
            );
            let host = &net.host;
            ensure!(
                host.contains('.')
                    && !host.ends_with('.')
                    && !host.ends_with(".local")
                    && host.parse::<std::net::IpAddr>().is_err()
                    && host.bytes().all(|b| b.is_ascii_lowercase()
                        || b.is_ascii_digit()
                        || b == b'.'
                        || b == b'-'),
                "invalid public host for {cap}"
            );
            let name = key("grant-", cap);
            let policies = settings["agentNetwork"]
                .as_object_mut()
                .ok_or_else(|| anyhow!("missing agent network"))?;
            ensure!(!policies.contains_key(&name), "duplicate network grant");
            let rules = net
                .rules
                .iter()
                .map(|r| json!({"allow":{"method":r.method,"path":r.path}}))
                .collect::<Vec<_>>();
            let binaries = net
                .binaries
                .iter()
                .map(|p| json!({"path":p}))
                .collect::<Vec<_>>();
            policies.insert(name.clone(), json!({"name":name,"binaries":binaries,"endpoints":[{"host":host,"port":443,"protocol":"rest","enforcement":"enforce","rules":rules}]}));
        }
        Ok(())
    }
    pub(super) fn known(&self, name: &str) -> bool {
        self.profiles.contains_key(name)
    }
    fn parse(&self, s: &str) -> Result<Cap> {
        if let Some((id, (_, r))) = self
            .capabilities
            .iter()
            .enumerate()
            .find(|(_, (name, _))| name.as_str() == s)
        {
            return Ok(Extension(id.try_into()?, r.delegable));
        }
        builtin(s)
    }
    pub(super) fn name(&self, id: u32) -> &str {
        self.capabilities
            .keys()
            .nth(id as usize)
            .expect("catalog index")
    }
    pub(super) fn bound(&self, cap: &Cap) -> bool {
        matches!(cap,Extension(id,_) if self.capabilities[self.name(*id)].requires_enrollment)
    }
    pub(super) fn resolve(
        &self,
        names: &[String],
        literal: &[String],
        revoked: &[String],
    ) -> Result<Vec<Cap>> {
        let mut additional = Vec::new();
        for name in names {
            if let Some(caps) = self.profiles.get(name) {
                for cap in caps {
                    additional.push(self.parse(cap)?);
                }
            } else {
                bail!("unknown profile {name}");
            }
        }
        for cap in literal {
            additional.push(self.parse(cap)?);
        }
        let revoked = revoked
            .iter()
            .map(|c| self.parse(c))
            .collect::<Result<Vec<_>>>()?;
        profiles::resolve(&additional, &revoked).map_err(|e| anyhow!(e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn deployment_grants_are_explicit_and_attenuated() -> Result<()> {
        let c = Catalog::read(
            r#"{"capabilities":{"project.read":{"delegable":true},"project.write":{"requiresEnrollment":true}},"profiles":{"editor":["project.read","project.write","message.send"]}}"#,
        )?;
        let p = c.resolve(
            &["editor".into()],
            &["project.read".into(), "delegate:3".into()],
            &[],
        )?;
        let read = c.parse("project.read")?;
        let write = c.parse("project.write")?;
        assert_eq!(p.iter().filter(|x| **x == read).count(), 1);
        assert!(p.contains(&MessageSend) && c.bound(&write) && !c.bound(&read));
        assert!(agent_operator::authority::can_delegate(&p, &[read]));
        assert!(!agent_operator::authority::can_delegate(&p, &[write]));
        assert!(!c
            .resolve(&["editor".into()], &[], &["project.read".into()])?
            .contains(&read));
        assert!(c.resolve(&[], &["unknown".into()], &[]).is_err());
        assert!(Catalog::default()
            .resolve(&["messaging".into()], &[], &[])
            .is_err());
        for bad in [
            r#"{"capabilities":{"message.send":{}}}"#,
            r#"{"profiles":{"invalid name":[]}}"#,
            r#"{"profiles":{"test":["unknown"]}}"#,
            r#"{"capabilities":{"delegate:3":{}}}"#,
        ] {
            assert!(Catalog::read(bad).is_err());
        }
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn only_granted_rules_reach_agent_network() -> Result<()> {
    use serde_json::json;
    let rule = json!({"network":{"host":"docs.example.org","binaries":["/usr/bin/reader"],"rules":[{"method":"GET","path":"/reference/**"},{"method":"POST","path":"/search"}]}});
    let c = Catalog::read(&json!({"capabilities":{"docs.read":rule}}).to_string())?;
    let mut settings = json!({"agentNetwork":{},"toolsPolicy":{}});
    c.configure_network(&[], &mut settings)?;
    assert_eq!(settings["agentNetwork"], json!({}));
    let cap = c.parse("docs.read")?;
    c.configure_network(&[cap], &mut settings)?;
    let endpoint = &settings["agentNetwork"][key("grant-", "docs.read")]["endpoints"][0];
    assert_eq!(endpoint["enforcement"], "enforce");
    assert_eq!(endpoint["rules"].as_array().unwrap().len(), 2);
    assert_eq!(endpoint["rules"][1]["allow"]["path"], "/search");
    assert_eq!(settings["toolsPolicy"], json!({}));
    for host in ["internal.namespace.svc.cluster.local", "*", "127.0.0.1"] {
        let bad = Catalog::read(
            &json!({"capabilities":{"docs.read":rule}})
                .to_string()
                .replace("docs.example.org", host),
        )?;
        assert!(bad
            .configure_network(&[cap], &mut json!({"agentNetwork":{}}))
            .is_err());
    }
    Ok(())
}
