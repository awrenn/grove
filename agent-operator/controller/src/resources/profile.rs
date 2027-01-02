//! Namespaced profile composition. A watch maintains the reverse edges so an
//! edit only wakes consumers of that profile (including transitive consumers).
use super::*;
use kube::runtime::watcher::Event;
use std::{
    collections::BTreeSet,
    sync::{LazyLock, RwLock},
};

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct Hint {
    #[schemars(length(min = 1, max = 160))]
    pub title: String,
    #[schemars(length(min = 1, max = 8192))]
    pub text: String,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(default)]
pub struct Rules {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 128))]
    pub capabilities: Vec<String>,
}
impl Rules {
    pub fn empty(&self) -> bool {
        self.capabilities.is_empty()
    }
}
#[derive(CustomResource, Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
#[kube(
    group = "agents.grove",
    version = "v1alpha1",
    kind = "AgentProfile",
    namespaced
)]
#[serde(default)]
pub struct AgentProfileSpec {
    #[schemars(length(max = 32))]
    pub profiles: Vec<String>,
    pub allow: Rules,
    pub disallow: Rules,
    #[schemars(length(max = 64))]
    pub hints: Vec<Hint>,
}

#[derive(Default)]
pub(crate) struct Directory {
    specs: BTreeMap<String, AgentProfileSpec>,
    parents: BTreeMap<String, BTreeSet<String>>,
}
static DIRECTORY: LazyLock<RwLock<Directory>> = LazyLock::new(Default::default);

impl Directory {
    fn update(
        &mut self,
        name: String,
        spec: Option<AgentProfileSpec>,
        changed: &mut BTreeSet<String>,
    ) {
        if self.specs.get(&name) == spec.as_ref() {
            return;
        }
        if let Some(old) = self.specs.remove(&name) {
            for child in old.profiles {
                if let Some(set) = self.parents.get_mut(&child) {
                    set.remove(&name);
                    if set.is_empty() {
                        self.parents.remove(&child);
                    }
                }
            }
        }
        if let Some(spec) = spec {
            for child in &spec.profiles {
                self.parents
                    .entry(child.clone())
                    .or_default()
                    .insert(name.clone());
            }
            self.specs.insert(name.clone(), spec);
        }
        changed.insert(name);
    }
    fn apply(&mut self, event: Event<AgentProfile>) -> BTreeSet<String> {
        let mut changed = BTreeSet::new();
        match event {
            Event::Applied(p) => self.update(p.name_any(), Some(p.spec), &mut changed),
            Event::Deleted(p) => self.update(p.name_any(), None, &mut changed),
            Event::Restarted(items) => {
                let mut missing: BTreeSet<_> = self.specs.keys().cloned().collect();
                for p in items {
                    missing.remove(&p.name_any());
                    self.update(p.name_any(), Some(p.spec), &mut changed);
                }
                for name in missing {
                    self.update(name, None, &mut changed);
                }
            }
        }
        let mut affected = BTreeSet::new();
        while let Some(name) = changed.pop_first() {
            if affected.insert(name.clone()) {
                changed.extend(self.parents.get(&name).into_iter().flatten().cloned());
            }
        }
        affected
    }
}
pub(crate) fn apply(event: Event<AgentProfile>) -> BTreeSet<String> {
    DIRECTORY.write().unwrap().apply(event)
}

#[derive(Default)]
struct Expansion {
    visiting: BTreeSet<String>,
    visited: BTreeSet<String>,
    profiles: BTreeSet<String>,
    allow: BTreeSet<String>,
    disallow: BTreeSet<String>,
    hints: BTreeMap<String, String>,
    bytes: usize,
}
impl Expansion {
    fn add(&mut self, allow: &Rules, disallow: &Rules, hints: &[Hint]) -> Result<()> {
        self.allow.extend(allow.capabilities.iter().cloned());
        self.disallow.extend(disallow.capabilities.iter().cloned());
        ensure!(
            self.allow.len() + self.disallow.len() <= 512,
            "too many profile capabilities"
        );
        for h in hints {
            ensure!(
                !h.title.trim().is_empty()
                    && h.title.len() <= 160
                    && !h.title.contains(['\r', '\n'])
                    && !h.text.trim().is_empty()
                    && h.text.len() <= 8192,
                "invalid environment hint"
            );
            if let Some(text) = self.hints.get(&h.title) {
                ensure!(text == &h.text, "conflicting hint title {}", h.title);
            } else {
                self.bytes += h.title.len() + h.text.len();
                ensure!(
                    self.bytes <= 32768 && self.hints.len() < 64,
                    "too many environment hints"
                );
                self.hints.insert(h.title.clone(), h.text.clone());
            }
        }
        Ok(())
    }
    fn include(&mut self, name: &str, dir: &Directory) -> Result<()> {
        if self.visited.contains(name) {
            return Ok(());
        }
        ensure!(
            self.visiting.len() < 32 && self.visited.len() < 256,
            "profile expansion limit exceeded"
        );
        ensure!(
            self.visiting.insert(name.to_owned()),
            "cyclic profile {name}"
        );
        // Deployment names cannot be overridden by a CR.
        if catalog::current().known(name) {
            self.profiles.insert(name.to_owned());
        } else {
            let spec = dir
                .specs
                .get(name)
                .ok_or_else(|| anyhow!("unknown profile {name}"))?;
            self.add(&spec.allow, &spec.disallow, &spec.hints)?;
            for child in &spec.profiles {
                self.include(child, dir)?;
            }
        }
        self.visiting.remove(name);
        self.visited.insert(name.to_owned());
        Ok(())
    }
}
pub(crate) struct Effective {
    pub grants: Vec<Cap>,
    pub hints: Vec<Hint>,
    pub disallow: Vec<String>,
}
impl Definition {
    pub(crate) fn has_dynamic_profile(&self) -> bool {
        self.profiles
            .iter()
            .any(|name| !catalog::current().known(name))
    }
    pub(crate) fn effective(&self) -> Result<Effective> {
        self.expand(&DIRECTORY.read().unwrap())
    }
    fn expand(&self, dir: &Directory) -> Result<Effective> {
        ensure!(
            !self.instructions.trim().is_empty() && self.instructions.len() <= 32768,
            "invalid instructions"
        );
        let mut e = Expansion::default();
        e.allow.extend(self.capabilities.iter().cloned());
        e.add(&self.allow, &self.disallow, &self.hints)?;
        for name in &self.profiles {
            e.include(name, dir)?;
        }
        let disallow: Vec<_> = e.disallow.into_iter().collect();
        let denied = resolve_capabilities(&disallow)?;
        let mut grants = catalog::current().resolve(
            &e.profiles.into_iter().collect::<Vec<_>>(),
            &e.allow.into_iter().collect::<Vec<_>>(),
            &[],
        )?;
        for grant in &grants {
            ensure!(
                !denied.contains(grant),
                "conflicting capability {}",
                label(*grant)
            );
        }
        grants.sort_by_cached_key(|c| label(*c));
        Ok(Effective {
            grants,
            disallow,
            hints: e
                .hints
                .into_iter()
                .map(|(title, text)| Hint { title, text })
                .collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    fn profile(name: &str, spec: Value) -> AgentProfile {
        AgentProfile::new(name, serde_json::from_value(spec).unwrap())
    }
    fn definition(names: &[&str]) -> Definition {
        serde_json::from_value(json!({"instructions":"build","profiles":names})).unwrap()
    }
    #[test]
    fn composition_is_order_independent_and_conflicts_fail_closed() -> Result<()> {
        let mut dir = Directory::default();
        let hint = json!({"title":"Paths","text":"Use your home"});
        dir.apply(Event::Restarted(vec![
            profile("base", json!({"profiles":["test-send"],"hints":[hint]})),
            profile(
                "dev",
                json!({"profiles":["base","reviewer"],"allow":{"capabilities":["message.send"]}}),
            ),
            profile(
                "deny",
                json!({"disallow":{"capabilities":["message.send"]}}),
            ),
            profile("other", json!({"profiles":["base"],"hints":[hint]})),
        ]));
        let mut def = definition(&["dev", "other"]);
        def.hints = serde_json::from_value(json!([hint,{"title":"A","text":"hello"}]))?;
        let one = def.expand(&dir)?;
        def.profiles.reverse();
        let two = def.expand(&dir)?;
        assert_eq!(one.grants, two.grants);
        assert_eq!(one.grants.len(), 2);
        assert_eq!(one.hints, two.hints);
        assert_eq!(one.hints.len(), 2);
        assert_eq!(one.hints[0].title, "A");
        def.hints[0].text = "different".into();
        assert!(def.expand(&dir).is_err());
        assert!(definition(&["dev", "deny"]).expand(&dir).is_err());
        let mut def = definition(&["deny"]);
        def.capabilities.push("message.send".into());
        assert!(def.expand(&dir).is_err());
        let mut notes = definition(&[]);
        notes.hints = one.hints;
        assert!(notes.expand(&dir)?.grants.is_empty());
        Ok(())
    }
    #[test]
    fn missing_and_cyclic_profiles_recover_on_relist() {
        let mut d = Directory::default();
        let def = definition(&["outer"]);
        let outer = profile("outer", json!({"profiles":["inner"]}));
        d.apply(Event::Applied(outer.clone()));
        assert!(def.expand(&d).is_err());
        d.apply(Event::Applied(profile(
            "inner",
            json!({"profiles":["outer"]}),
        )));
        assert!(def.expand(&d).is_err());
        let inner = profile("inner", json!({}));
        let affected = d.apply(Event::Restarted(vec![outer.clone(), inner.clone()]));
        assert_eq!(affected, BTreeSet::from(["inner".into(), "outer".into()]));
        assert!(def.expand(&d).is_ok());
        assert!(d.apply(Event::Applied(inner.clone())).is_empty());
        d.apply(Event::Deleted(inner));
        assert!(def.expand(&d).is_err());
        d.apply(Event::Deleted(outer));
        assert!(d.parents.is_empty());
    }
}
