//! Processes share capability names. Numeric indices never leave this process.
use super::*;
use std::sync::OnceLock;

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
struct ExtensionRule {
    delegable: bool,
    requires_enrollment: bool,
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
