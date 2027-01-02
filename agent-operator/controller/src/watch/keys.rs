//! Reverse indexes for watch invalidation. Rebuild on replacement lists, never
//! hold the index across an API call. UIDs distinguish same-name replacements.
use super::*;
use kube::runtime::watcher::Event;
use std::collections::{BTreeSet, HashSet};

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub(super) enum Key {
    Agent(String),
    Schedule(String),
    Run(String),
}

#[derive(Default)]
pub(super) struct Timers {
    due: BTreeSet<(i64, Key)>,
    by_key: HashMap<Key, i64>,
}
impl Timers {
    pub(super) fn merge(&mut self, other: Self) {
        for (key, at) in other.by_key {
            self.set(key, Some(at));
        }
    }
    pub(super) fn set(&mut self, key: Key, at: Option<i64>) {
        if let Some(old) = self.by_key.remove(&key) {
            self.due.remove(&(old, key.clone()));
        }
        if let Some(at) = at {
            self.due.insert((at, key.clone()));
            self.by_key.insert(key, at);
        }
    }
    pub(super) fn delay(&self, now: i64) -> Duration {
        // Recheck wall time at minute boundaries even when there is no work.
        let next = now.div_euclid(60) * 60 + 60;
        let deadline = self.due.first().map_or(next, |(at, _)| next.min(*at));
        Duration::from_secs(deadline.saturating_sub(now).max(0) as u64)
    }
    pub(super) fn drain(&mut self, now: i64, work: &mut Work) {
        while self.due.first().is_some_and(|(at, _)| *at <= now) {
            let (_, key) = self.due.pop_first().unwrap();
            self.by_key.remove(&key);
            work.add(key);
        }
    }
}

#[derive(Default)]
pub(super) struct Work {
    pub full: bool,
    pub agents: HashSet<String>,
    pub schedules: HashSet<String>,
    pub runs: HashSet<String>,
}
impl Work {
    pub fn add(&mut self, key: Key) {
        match key {
            Key::Agent(id) => self.agents.insert(id),
            Key::Run(id) => self.runs.insert(id),
            Key::Schedule(id) => self.schedules.insert(id),
        };
    }
    pub fn empty(&self) -> bool {
        !self.full && self.agents.is_empty() && self.runs.is_empty() && self.schedules.is_empty()
    }
}

#[derive(Default)]
struct Links(HashMap<String, HashSet<String>>);
impl Links {
    fn edit(&mut self, owner: Option<&str>, id: &str, insert: bool) {
        let Some(owner) = owner else { return };
        if insert {
            self.0.entry(owner.into()).or_default().insert(id.into());
        } else if let Some(ids) = self.0.get_mut(owner) {
            ids.remove(id);
            if ids.is_empty() {
                self.0.remove(owner);
            }
        }
    }
    fn ids(&self, owner: &str) -> impl Iterator<Item = &String> {
        self.0.get(owner).into_iter().flatten()
    }
}

#[derive(Default)]
pub(super) struct Catalog {
    pub agents: HashMap<String, Agent>,
    // Only routing and public directory metadata. Never authorize from this view.
    pub routes: HashMap<String, std::sync::Arc<super::Route>>,
    pub schedules: HashMap<String, AgentSchedule>,
    pub pending: Work,
    workloads: Links,
    profile_users: Links,
    pub profiles_ready: bool,
    children: Links,
    temporary: Links,
    // Owner links for successful creates awaiting their first watch event.
    new_agents: HashMap<String, String>,
    owned: Links,
    // UID -> (name, owner) for successful creates awaiting watch delivery.
    new_schedules: HashMap<String, (String, String)>,
    targets: Links,
    pub(super) agent_names: HashMap<String, String>,
    pub(super) schedule_names: HashMap<String, String>,
    pub agents_ready: bool,
    pub agent_watch_interrupted: bool,
    pub deferred_lookups: HashSet<String>,
    pub schedules_ready: bool,
    pub demand_ready: bool,
}
impl Inventory {
    pub(crate) fn created(&self, a: &Agent) {
        let mut c = self.catalog.lock().unwrap();
        let uid = a.id();
        if c.routes.contains_key(&uid) || c.agents.contains_key(&uid) {
            return;
        }
        if let Some(owner) = &a.spec.owner {
            c.new_agents.insert(uid.clone(), owner.clone());
            c.children.edit(Some(owner), &uid, true);
        }
        c.routes.insert(uid, Route::from(a).into());
    }
    pub(crate) fn forget_created_agent(&self, uid: &str) {
        let mut c = self.catalog.lock().unwrap();
        if c.new_agents.contains_key(uid) {
            c.forget_created_agent(uid);
            c.routes.remove(uid);
        }
    }
    // Expose only a count, never the identities or activity of unrelated agents.
    pub(crate) fn temporary_children(&self, owner: &str) -> usize {
        let c = self.catalog.lock().unwrap();
        c.temporary
            .ids(owner)
            .filter(|id| {
                let Some(a) = c.agents.get(*id) else {
                    return false;
                };
                let Some((name, parent)) = a
                    .annotations()
                    .get(crate::reconcile::TEMPORARY)
                    .and_then(|s| s.split_once('/'))
                else {
                    return false;
                };
                self.runs
                    .named(name)
                    .and_then(|uid| self.runs.get(&uid))
                    .is_some_and(|r| {
                        r.spec.invocation.agent_uid.as_ref() == Some(*id)
                            && r.spec.parent_run.as_deref() == Some(parent)
                            && !crate::reconcile::terminal(&r.status)
                    })
            })
            .count()
    }
    pub(crate) fn owned_agents(&self, owner: &str) -> Option<Vec<(String, String)>> {
        let c = self.catalog.lock().unwrap();
        c.agents_ready.then(|| {
            c.children
                .ids(owner)
                .filter_map(|uid| Some((uid.clone(), c.routes.get(uid)?.name.clone())))
                .collect()
        })
    }
    pub(crate) fn created_schedule(&self, s: &AgentSchedule) {
        let mut c = self.catalog.lock().unwrap();
        let uid = s.uid().unwrap();
        if let Some(owner) = &s.spec.owner {
            if !c.schedules.contains_key(&uid) {
                c.new_schedules
                    .insert(uid.clone(), (s.name_any(), owner.clone()));
                c.owned.edit(Some(owner), &uid, true);
            }
        }
    }
    pub(crate) fn forget_created_schedule(&self, uid: &str) {
        self.catalog.lock().unwrap().forget_created(uid);
    }
    pub(crate) fn schedule_name(&self, uid: &str) -> Option<String> {
        self.catalog.lock().unwrap().schedule_name(uid)
    }
    pub(crate) fn owned_schedules(&self, owner: &str) -> Option<Vec<(String, String)>> {
        let c = self.catalog.lock().unwrap();
        c.schedules_ready.then(|| {
            c.owned
                .ids(owner)
                .filter_map(|uid| Some((uid.clone(), c.schedule_name(uid)?)))
                .collect()
        })
    }
}

impl Catalog {
    pub fn workload(&self, name: &str) -> impl Iterator<Item = &String> {
        self.workloads.ids(name)
    }
    pub(super) fn profiles_event(&mut self, event: Event<AgentProfile>) {
        for name in crate::resources::profile::apply(event) {
            self.pending
                .agents
                .extend(self.profile_users.ids(&name).cloned());
        }
        self.profiles_ready = true;
    }
    fn link_agent(&mut self, a: &Agent, insert: bool) {
        for name in &a.spec.definition.profiles {
            self.profile_users.edit(Some(name), &a.id(), insert);
        }
        let id = a.id();
        self.workloads.edit(Some(&a.workload()), &id, insert);
        self.children.edit(a.spec.owner.as_deref(), &id, insert);
        if a.metadata.deletion_timestamp.is_none()
            && a.annotations().contains_key(crate::reconcile::TEMPORARY)
        {
            self.temporary.edit(a.spec.owner.as_deref(), &id, insert);
        }
    }
    pub(super) fn forget_created_agent(&mut self, id: &str) {
        if let Some(owner) = self.new_agents.remove(id) {
            self.children.edit(Some(&owner), id, false);
        }
    }
    fn agent(&mut self, a: Agent, insert: bool) {
        let id = a.id();
        self.forget_created_agent(&id);
        let name = a.name_any();
        if !insert {
            self.routes.remove(&id);
        }
        if !insert && self.agent_names.get(&name) != Some(&id) {
            return;
        }
        let old = self
            .agent_names
            .remove(&name)
            .and_then(|uid| self.agents.remove(&uid));
        let changed = !insert
            || old.as_ref().is_none_or(|v| {
                v.id() != id
                    || v.spec != a.spec
                    || v.metadata.deletion_timestamp != a.metadata.deletion_timestamp
            });
        if let Some(previous) = old {
            let uid = previous.id();
            self.link_agent(&previous, false);
            if uid != id {
                self.routes.remove(&uid);
                self.pending
                    .schedules
                    .extend(self.targets.ids(&uid).cloned());
            }
            if uid != id || !insert {
                self.pending.agents.insert(uid);
            }
        }
        if insert {
            if let Some(parent) = a
                .spec
                .owner
                .as_ref()
                .filter(|p| self.agents.get(*p).is_some_and(|p| p.spec.retired))
            {
                self.pending.agents.insert(parent.clone());
            }
            self.link_agent(&a, true);
            if changed || !self.routes.contains_key(&id) {
                self.routes
                    .insert(id.clone(), super::Route::from(&a).into());
            }
            self.agent_names.insert(name, id.clone());
            self.agents.insert(id.clone(), a);
        }
        if changed {
            self.pending
                .schedules
                .extend(self.targets.ids(&id).cloned());
        }
        self.pending.agents.insert(id);
    }
    #[cfg(test)]
    fn agents_event(&mut self, event: Event<Agent>) {
        self.apply_agents(event, |_| {});
    }
    pub(super) fn apply_agents(&mut self, event: Event<Agent>, queue_trust: impl Fn(&str)) {
        match event {
            Event::Restarted(items) => {
                self.pending.full |= !self.agents_ready;
                // Only watch-confirmed UIDs can be removed by a relist.
                // Successful creates can postdate this snapshot.
                let mut missing: HashSet<_> = self.agents.keys().cloned().collect();
                for item in items {
                    let id = item.uid().unwrap();
                    missing.remove(&id);
                    if self.agents.get(&id).is_none_or(|old| {
                        old.metadata != item.metadata
                            || old.spec != item.spec
                            || old.status != item.status
                    }) {
                        queue_trust(&id);
                        self.agent(item, true);
                    }
                }
                for id in missing {
                    // A same-name replacement already retired its predecessor.
                    if let Some(old) = self.agents.get(&id).cloned() {
                        self.agent(old, false);
                    }
                }
                self.agents_ready = true;
                self.agent_watch_interrupted = false;
                self.pending.runs.extend(self.deferred_lookups.drain());
            }
            Event::Applied(a) => {
                queue_trust(&a.id());
                self.agent(a, true);
            }
            Event::Deleted(a) => self.agent(a, false),
        }
    }
    fn schedule_name(&self, uid: &str) -> Option<String> {
        self.schedules
            .get(uid)
            .map(ResourceExt::name_any)
            .or_else(|| self.new_schedules.get(uid).map(|(name, _)| name.clone()))
    }
    fn forget_created(&mut self, uid: &str) {
        if let Some((_, owner)) = self.new_schedules.remove(uid) {
            self.owned.edit(Some(&owner), uid, false);
        }
    }
    fn link_schedule(&mut self, s: &AgentSchedule, insert: bool) {
        let id = s.uid().unwrap();
        self.owned.edit(s.spec.owner.as_deref(), &id, insert);
        self.targets.edit(target(s), &id, insert);
    }
    fn schedule(&mut self, s: AgentSchedule, insert: bool) {
        let id = s.uid().unwrap();
        let name = s.name_any();
        self.forget_created(&id);
        if !insert && self.schedule_names.get(&name) != Some(&id) {
            return;
        }
        if let Some(old) = self
            .schedule_names
            .remove(&name)
            .and_then(|uid| self.schedules.remove(&uid))
        {
            self.link_schedule(&old, false);
            self.pending.schedules.insert(old.uid().unwrap());
        }
        if insert {
            for uid in s.spec.owner.as_deref().into_iter().chain(target(&s)) {
                if self.agents.get(uid).is_some_and(|a| a.spec.retired) {
                    self.pending.agents.insert(uid.to_owned());
                }
            }
            self.link_schedule(&s, true);
            self.schedule_names.insert(name, id.clone());
            self.schedules.insert(id.clone(), s);
        }
        self.pending.schedules.insert(id);
    }
    pub fn schedules_event(&mut self, event: Event<AgentSchedule>) {
        match event {
            Event::Restarted(items) => {
                self.pending.full |= !self.schedules_ready;
                // Only watch-confirmed UIDs can be removed by a relist.
                // Successful creates can postdate this snapshot.
                let mut missing: HashSet<_> = self.schedules.keys().cloned().collect();
                for item in items {
                    let id = item.uid().unwrap();
                    missing.remove(&id);
                    if self.schedules.get(&id).is_none_or(|old| {
                        old.metadata != item.metadata
                            || old.spec != item.spec
                            || old.status != item.status
                    }) {
                        self.schedule(item, true);
                    }
                }
                for id in missing {
                    // A same-name replacement already retired its predecessor.
                    if let Some(old) = self.schedules.get(&id).cloned() {
                        self.schedule(old, false);
                    }
                }
                self.schedules_ready = true;
            }
            Event::Applied(s) => self.schedule(s, true),
            Event::Deleted(s) => self.schedule(s, false),
        }
    }
    pub fn take(&mut self) -> Work {
        let mut work = std::mem::take(&mut self.pending);
        if work.full {
            work.agents.extend(self.agents.keys().cloned());
            work.schedules.extend(self.schedules.keys().cloned());
        }
        work
    }
    pub(super) fn targeted(&self, id: &str) -> impl Iterator<Item = &String> {
        self.targets.ids(id)
    }
    pub fn family(&self, a: &Agent, root: &str) -> (Vec<Agent>, Vec<AgentSchedule>) {
        if a.metadata.deletion_timestamp.is_none() && !a.spec.retired {
            return Default::default();
        }
        let id = a.id();
        let mut ids: HashSet<_> = self.children.ids(&id).cloned().collect();
        ids.insert(root.into());
        let mut parent = a.spec.owner.as_ref();
        while let Some(uid) = parent {
            if !ids.insert(uid.clone()) {
                break;
            }
            parent = self.agents.get(uid).and_then(|v| v.spec.owner.as_ref());
        }
        let agents = ids
            .iter()
            .filter_map(|uid| self.agents.get(uid).cloned())
            .collect();
        let schedules = self
            .owned
            .ids(&id)
            .chain(self.targets.ids(&id).filter(|s| {
                a.spec.retired
                    && self
                        .schedules
                        .get(*s)
                        .is_some_and(|s| s.spec.owner.as_ref() != Some(&id))
            }))
            .filter_map(|uid| self.schedules.get(uid).cloned())
            .collect();
        (agents, schedules)
    }
}
pub(crate) fn target(s: &AgentSchedule) -> Option<&str> {
    s.spec
        .invocation
        .agent_uid
        .as_deref()
        .or_else(|| s.status.as_ref()?.agent_uid.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn agent(id: &str) -> Agent {
        let mut a: Agent =
            serde_yaml::from_str(include_str!("../../../deploy/shepherd.yaml")).unwrap();
        a.metadata.uid = Some(id.to_string());
        a.metadata.name = Some(id.to_string());
        a
    }
    #[test]
    fn profile_updates_only_enqueue_dependents() {
        let mut c = fleet(1000);
        let mut a = agent("a1");
        a.spec.definition.profiles = vec!["dev-test".into()];
        c.agents_event(Event::Applied(a));
        c.take();
        let p = AgentProfile::new(
            "dev-test",
            crate::resources::profile::AgentProfileSpec {
                profiles: vec!["git-test".into()],
                ..Default::default()
            },
        );
        c.profiles_event(Event::Applied(p.clone()));
        c.take();
        let git = AgentProfile::new("git-test", Default::default());
        c.profiles_event(Event::Applied(git.clone()));
        let work = c.take();
        assert!(!work.full);
        assert_eq!(work.agents, HashSet::from(["a1".into()]));
        c.agents_event(Event::Applied(agent("a1")));
        c.take();
        c.profiles_event(Event::Deleted(git));
        c.profiles_event(Event::Deleted(p));
        assert!(c.take().agents.is_empty());
    }
    fn schedule(id: &str, uid: &str) -> AgentSchedule {
        let mut s = AgentSchedule::new(
            id,
            AgentScheduleSpec {
                invocation: Invocation::named(uid.into(), "task".into()),
                cron: "30 1 * * *".into(),
                timezone: "America/Los_Angeles".into(),
                owner: Some("root".into()),
                creator: None,
                suspended: false,
            },
        );
        s.metadata.uid = Some(id.to_string());
        s
    }
    fn fleet(count: usize) -> Catalog {
        let mut c = Catalog::default();
        let mut template = agent("a");
        let mut agents = Vec::with_capacity(count);
        let mut schedules = Vec::with_capacity(count);
        for n in 0..count {
            let id = format!("a{n}");
            template.metadata.name = Some(id.clone());
            template.metadata.uid = Some(id.clone());
            agents.push(template.clone());
            schedules.push(schedule(&format!("s{n}"), &id));
        }
        let start = std::time::Instant::now();
        c.agents_event(Event::Restarted(agents));
        c.schedules_event(Event::Restarted(schedules));
        let work = c.take();
        assert!(work.full);
        assert_eq!((work.agents.len(), work.schedules.len()), (count, count));
        eprintln!(
            "relist agents={count} schedules={count} index_ms={}",
            start.elapsed().as_millis()
        );
        c
    }
    #[test]
    fn relists_keep_unchanged_routes_and_target_only_changes() {
        let mut c = fleet(2048);
        let unchanged = c.routes["a0"].clone();
        let agents = || (0..2048).map(|i| format!("a{i}"));
        let mut snapshot: Vec<_> = agents().map(|id| c.agents[&id].clone()).collect();
        c.apply_agents(Event::Restarted(snapshot.clone()), |_| {
            panic!("unchanged agent queued for trust")
        });
        c.schedules_event(Event::Restarted(c.schedules.values().cloned().collect()));
        assert!(c.take().empty());
        snapshot[1].spec.suspended = true;
        snapshot[2].metadata.uid = Some("replacement".into());
        snapshot.remove(3);
        let trust = std::cell::RefCell::new(Vec::new());
        c.apply_agents(Event::Restarted(snapshot), |uid| {
            trust.borrow_mut().push(uid.to_owned())
        });
        assert_eq!(trust.into_inner(), ["a1", "replacement"]);
        let work = c.take();
        assert!(!work.full);
        assert_eq!(
            work.agents,
            HashSet::from(["a1".into(), "a2".into(), "a3".into(), "replacement".into()])
        );
        assert_eq!(
            work.schedules,
            HashSet::from(["s1".into(), "s2".into(), "s3".into()])
        );
        assert!(Arc::ptr_eq(&unchanged, &c.routes["a0"]));
        assert!(!c.routes.contains_key("a2") && !c.routes.contains_key("a3"));
        let mut schedules: Vec<_> = c
            .schedules
            .values()
            .filter(|s| s.name_any() != "s4")
            .cloned()
            .collect();
        schedules
            .iter_mut()
            .find(|s| s.name_any() == "s1")
            .unwrap()
            .spec
            .invocation
            .agent_uid = Some("a0".into());
        c.schedules_event(Event::Restarted(schedules));
        let work = c.take();
        assert!(!work.full && work.agents.is_empty());
        assert_eq!(work.schedules, HashSet::from(["s1".into(), "s4".into()]));
        assert_eq!(c.targeted("a0").count(), 2);
        assert_eq!(c.targeted("a1").count(), 0);
    }
    #[test]
    fn affected_targets_coalesce_and_retarget() {
        let mut c = fleet(1000);
        let mut a = c.agents["a1"].clone();
        a.spec.suspended = true;
        c.agents_event(Event::Applied(a.clone()));
        c.agents_event(Event::Applied(a.clone()));
        let work = c.take();
        assert!(!work.full);
        assert_eq!(work.agents, HashSet::from(["a1".into()]));
        assert_eq!(work.schedules, HashSet::from(["s1".into()]));
        a.status = Some(Status::default());
        c.agents_event(Event::Applied(a.clone()));
        assert!(c.take().schedules.is_empty());
        c.schedules_event(Event::Applied(schedule("s1", "a2")));
        c.take();
        c.agents_event(Event::Deleted(a.clone()));
        assert!(c.take().schedules.is_empty());
        let mut replacement = a.clone();
        replacement.metadata.uid = Some("new".into());
        c.agents_event(Event::Applied(replacement));
        c.agents_event(Event::Deleted(a));
        assert!(c.agents.contains_key("new"));
        let old = c.agents["a2"].clone();
        c.agents_event(Event::Deleted(old));
        assert_eq!(
            c.take().schedules,
            HashSet::from(["s1".into(), "s2".into()])
        );
        c.schedules_event(Event::Restarted(vec![]));
        let removed = c.take();
        assert!(!removed.full);
        assert_eq!(removed.schedules.len(), 1000);
        assert!(c.targets.0.is_empty());
    }
    #[test]
    fn deletion_selects_immediate_children_owned_schedules_and_ancestors() {
        let mut c = Catalog::default();
        let mut parent = agent("parent");
        parent.spec.owner = Some("root".into());
        parent.metadata.deletion_timestamp = Some(
            k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(chrono::Utc::now()),
        );
        let mut child = agent("child");
        child.spec.owner = Some("parent".into());
        c.agents_event(Event::Restarted(vec![
            agent("root"),
            parent.clone(),
            child,
            agent("other"),
        ]));
        let mut owned = schedule("one", "other");
        owned.spec.owner = Some("parent".into());
        c.schedules_event(Event::Restarted(vec![owned, schedule("two", "parent")]));
        let (family, schedules) = c.family(&parent, "root");
        assert_eq!(
            family.iter().map(Agent::id).collect::<HashSet<_>>(),
            HashSet::from(["root".into(), "child".into()])
        );
        assert_eq!(schedules.len(), 1);
        assert_eq!(schedules[0].name_any(), "one");
        parent.metadata.deletion_timestamp = None;
        parent.spec.retired = true;
        c.agents_event(Event::Applied(parent.clone()));
        c.take();
        let mut late = agent("late");
        late.spec.owner = Some("parent".into());
        c.agents_event(Event::Applied(late));
        assert!(c.take().agents.contains("parent"));
        let (family, schedules) = c.family(&parent, "root");
        assert_eq!(family.len(), 3);
        assert_eq!(schedules.len(), 2);
    }
    #[test]
    fn replacement_cancellation_and_simultaneous_deadlines() {
        let mut t = Timers::default();
        let mut w = Work::default();
        let k = Key::Schedule("s".into());
        t.set(k.clone(), Some(10));
        t.set(k.clone(), Some(30));
        t.set(Key::Agent("a".into()), Some(30));
        t.set(Key::Run("cancelled".into()), Some(5));
        t.set(Key::Run("cancelled".into()), None);
        t.drain(20, &mut w);
        assert!(w.empty());
        t.drain(30, &mut w);
        assert!(w.agents.contains("a") && w.schedules.contains("s"));
        assert!(w.runs.is_empty() && t.by_key.is_empty());
    }
    #[test]
    fn next_deadline_preserves_repeated_local_minutes() {
        let s = schedule("s", "a");
        let at = chrono::DateTime::parse_from_rfc3339("2026-11-01T08:30:00Z")
            .unwrap()
            .timestamp();
        assert_eq!(s.spec.next_tick(at - 60).unwrap(), at);
        assert_eq!(s.spec.next_tick(at).unwrap(), at + 3600);
        assert!(s.spec.tick(at + 3600).unwrap());
        for restart in [at + 60, at + 1800, at + 3540] {
            assert_eq!(s.spec.next_tick(restart).unwrap(), at + 3600);
        }
        assert_eq!(s.spec.next_tick(at + 3600).unwrap(), at + 3600 + 86400);
    }
    async fn isolated_passes(count: usize, passes: usize) {
        let (app, objects, _) = crate::tests::fixture().await;
        let mut a = app.agents.get("shepherd").await.unwrap();
        let inventory = Inventory::default();
        let mut c = fleet(count);
        let mut s = schedule("target", &a.id());
        s.spec.suspended = true;
        s.metadata.finalizers = Some(vec![FINAL.into()]);
        objects
            .lock()
            .await
            .insert("agentschedules/target".into(), serde_json::json!(s));
        c.schedules_event(Event::Applied(s));
        c.take();
        *inventory.catalog.lock().unwrap() = c;
        inventory.runs(Event::Restarted(vec![]));
        // Measure incremental work after the initial lists. Idle objects have
        // no backing mock API entries, so attempting to patch any fails.
        inventory.catalog.lock().unwrap().take();
        let mut controller = Controller::default();
        let at = now();
        crate::db::notified(&*app.db.lock().await, &a.id(), 1, at).unwrap();
        let mut samples = Vec::new();
        for _ in 0..passes {
            a.spec.suspended = !a.spec.suspended;
            let start = std::time::Instant::now();
            inventory.agents(Event::Applied(a.clone()));
            let work = inventory.catalog.lock().unwrap().take();
            assert_eq!((work.agents.len(), work.schedules.len()), (1, 1));
            controller.tick(&app, &inventory, work).await;
            samples.push(start.elapsed().as_nanos());
            assert_eq!(
                objects.lock().await["agents/shepherd"]["status"]["phase"],
                if a.spec.suspended {
                    "Suspended"
                } else {
                    "Enabled"
                }
            );
        }
        assert_eq!(
            objects.lock().await["agentschedules/target"]["status"]["phase"],
            "Suspended"
        );
        let mut work = Work::default();
        controller.timers.drain(at + 59, &mut work);
        assert!(work.empty());
        controller.timers.drain(at + 60, &mut work);
        assert_eq!(work.agents, HashSet::from([a.id()]));
        assert!(work.schedules.is_empty());
        if passes == 1000 {
            samples.sort_unstable();
            eprintln!(
                "idle_agents={count} idle_schedules={count} mock_tick_ns p50={} p95={} p99={}",
                samples[499], samples[949], samples[989]
            );
        }
    }
    #[tokio::test]
    async fn targeted_pass_updates_only_bound_objects_and_rearms_mailbox() {
        isolated_passes(100, 2).await;
    }
    #[tokio::test]
    #[ignore = "synthetic idle fleet timing"]
    async fn idle_fleet_cost() {
        for n in [100, 10_000, 100_000] {
            isolated_passes(n, 1000).await;
        }
    }
}
