//! Subscribers receive keys after index writes. Reading the current value also
//! covers updates queued between subscribing and taking the initial snapshot.
use super::*;
use crate::{
    fleet_view::{Change, Item},
    human::access::Access,
};
use kube::runtime::watcher::Event;

pub(crate) struct Feed(broadcast::Sender<Option<Key>>);
impl Default for Feed {
    fn default() -> Self {
        Self(broadcast::channel(512).0)
    }
}
pub(crate) struct Subscription {
    rx: broadcast::Receiver<Option<Key>>,
    seen: HashSet<String>,
}
impl Inventory {
    pub(super) fn publish<K: ResourceExt>(
        &self,
        event: Event<K>,
        kind: fn(String) -> Key,
        apply: impl FnOnce(&mut Catalog, Event<K>),
    ) {
        self.edit(|c| {
            let key = match &event {
                Event::Applied(r) | Event::Deleted(r) => r.uid().map(kind),
                Event::Restarted(_) => None,
            };
            let old = if let Event::Applied(r) = &event {
                let name = r.name_any();
                match &key {
                    Some(Key::Agent(_)) => c.agent_names.get(&name).cloned(),
                    Some(Key::Schedule(_)) => c.schedule_names.get(&name).cloned(),
                    Some(Key::Run(_)) => self.runs.named(&name),
                    None => None,
                }
                .map(kind)
            } else {
                None
            };
            apply(c, event);
            if old.is_some() && old != key {
                let _ = self.feed.0.send(old);
            }
            let _ = self.feed.0.send(key);
        });
    }
    pub(crate) fn subscribe(&self, access: &Access) -> Option<(Subscription, Change)> {
        let c = self.catalog.lock().unwrap();
        if !c.agents_ready || !c.schedules_ready || !self.runs.initialized() {
            return None;
        }
        let mut sub = Subscription {
            rx: self.feed.0.subscribe(),
            seen: HashSet::new(),
        };
        let keys = c
            .agents
            .keys()
            .cloned()
            .map(Key::Agent)
            .chain(c.schedules.keys().cloned().map(Key::Schedule))
            .chain(self.runs.active_runs().into_iter().map(Key::Run));
        let mut change = Change::default();
        for key in keys {
            sub.project(&c, &self.runs, access, key, &mut change);
        }
        Some((sub, change))
    }
    pub(crate) fn visible(&self, access: &Access, id: &str) -> bool {
        self.catalog
            .lock()
            .unwrap()
            .agents
            .get(id)
            .is_some_and(|a| access.visible(a))
    }
}
impl Subscription {
    fn project(&mut self, c: &Catalog, runs: &Runs, access: &Access, key: Key, out: &mut Change) {
        let visible =
            |id: &str| access.admin() || c.agents.get(id).is_some_and(|a| access.visible(a));
        let (uid, item) = match key {
            Key::Agent(id) => {
                let item = c.agents.get(&id).filter(|a| access.visible(a)).map(|a| {
                    let status = a.status.as_ref();
                    let state = if a.metadata.deletion_timestamp.is_some() {
                        "Deleting"
                    } else if a.spec.retired {
                        if status.is_some_and(|s| s.phase == "Retired") {
                            "Retired"
                        } else {
                            "Retiring"
                        }
                    } else if a.spec.suspended {
                        "Suspended"
                    } else {
                        status
                            .map(|s| s.phase.as_str())
                            .filter(|s| !s.is_empty())
                            .unwrap_or("Pending")
                    };
                    Item::Agent {
                        uid: id.clone(),
                        name: a.name_any(),
                        owner: a.spec.owner.clone(),
                        state: state.into(),
                        profiles: a.spec.definition.profiles.clone(),
                        runtime: match a.spec.runtime.as_ref().map(|_| {
                            if a.persistent() {
                                Mode::Persistent
                            } else {
                                Mode::OnDemand
                            }
                        }) {
                            Some(Mode::OnDemand) => "OnDemand",
                            Some(Mode::Persistent) => "Persistent",
                            None => "",
                        }
                        .into(),
                        created: a
                            .metadata
                            .creation_timestamp
                            .as_ref()
                            .map(|t| t.0.timestamp()),
                        last_run: status.and_then(|s| s.last_run_at),
                        appearance: a.annotations().get(crate::appearance::ANNOTATION).cloned(),
                        doodles: crate::appearance::doodle::collect(a.annotations().iter()),
                    }
                });
                (id, item)
            }
            Key::Run(id) => {
                let item = runs.get(&id).and_then(|r| {
                    let agent = owner(&r);
                    visible(agent).then(|| run(&r))
                });
                (id, item)
            }
            Key::Schedule(id) => {
                let item = c.schedules.get(&id).and_then(|s| {
                    let agent = keys::target(s).unwrap_or_default();
                    visible(agent).then(|| Item::Schedule {
                        uid: id.clone(),
                        agent: agent.into(),
                        cron: s.spec.cron.clone(),
                        timezone: s.spec.timezone.clone(),
                        paused: s.spec.suspended,
                    })
                });
                (id, item)
            }
        };
        if let Some(v) = item {
            self.seen.insert(v.uid().into());
            out.updated.push(v);
        } else if self.seen.remove(&uid) {
            out.removed.push(uid);
        }
    }
    pub(crate) async fn next(&mut self, inventory: &Inventory, access: &Access) -> Option<Change> {
        loop {
            let key = self.rx.recv().await.ok()??;
            let c = inventory.catalog.lock().unwrap();
            let mut out = Change::default();
            // A label edit can grant or withdraw the agent and its dependents.
            if let Key::Agent(id) = &key {
                if !access.admin()
                    && self.seen.contains(id) != c.agents.get(id).is_some_and(|a| access.visible(a))
                {
                    for uid in inventory.runs.owned(id) {
                        self.project(&c, &inventory.runs, access, Key::Run(uid), &mut out);
                    }
                    for uid in c.targeted(id) {
                        self.project(
                            &c,
                            &inventory.runs,
                            access,
                            Key::Schedule(uid.clone()),
                            &mut out,
                        );
                    }
                }
            }
            self.project(&c, &inventory.runs, access, key, &mut out);
            if !out.updated.is_empty() || !out.removed.is_empty() {
                return Some(out);
            }
        }
    }
}
pub(crate) fn owner(r: &AgentRun) -> &str {
    r.status
        .as_ref()
        .and_then(|s| s.agent_uid.as_deref())
        .or(r.spec.invocation.agent_uid.as_deref())
        .unwrap_or_default()
}
pub(crate) fn run(r: &AgentRun) -> Item {
    Item::Run {
        uid: r.uid().unwrap_or_default(),
        name: r.name_any(),
        agent: owner(r).into(),
        activity: r.status.as_ref().and_then(|s| s.activity.clone()),
        phase: r
            .status
            .as_ref()
            .map(|s| s.phase.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Pending".into()),
        started: r
            .metadata
            .creation_timestamp
            .as_ref()
            .map(|t| t.0.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
            .unwrap_or_default(),
    }
}
