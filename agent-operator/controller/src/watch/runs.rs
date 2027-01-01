//! Index only outstanding work, including runs awaiting archival.
use super::*;
use crate::reconcile::terminal;
use kube::runtime::watcher::Event;
use std::collections::BTreeMap;
use std::sync::Arc;

type Order = (
    Option<k8s_openapi::apimachinery::pkg::apis::meta::v1::Time>,
    String,
);
fn order(run: &AgentRun) -> Order {
    (run.metadata.creation_timestamp.clone(), run.name_any())
}
pub(super) fn owners(run: &AgentRun) -> impl Iterator<Item = &String> {
    let requested = run.spec.invocation.agent_uid.as_ref();
    let assigned = run.status.as_ref().and_then(|s| s.agent_uid.as_ref());
    requested
        .into_iter()
        .chain(assigned.filter(|id| Some(*id) != requested))
}

#[derive(PartialEq)]
enum Submission {
    Uncertain,
    Accepted,
}
#[derive(Default)]
struct Index {
    children: HashMap<String, HashSet<String>>,
    revisions: HashMap<String, HashSet<String>>,
    // Names reserved under the submission lock, until observed by the watch.
    submitting: HashMap<String, HashMap<String, Submission>>,
    by_name: HashMap<String, Arc<AgentRun>>,
    work: BTreeMap<Order, Arc<AgentRun>>,
    work_uid: HashMap<String, Order>,
    active: HashMap<String, std::collections::BTreeSet<Order>>,
}
fn unlink(map: &mut HashMap<String, HashSet<String>>, parent: &str, name: &str) {
    if let Some(names) = map.get_mut(parent) {
        names.remove(name);
        if names.is_empty() {
            map.remove(parent);
        }
    }
}
impl Index {
    fn release(&mut self, parent: &str, name: &str) {
        if let Some(names) = self.submitting.get_mut(parent) {
            names.remove(name);
            if names.is_empty() {
                self.submitting.remove(parent);
            }
        }
    }
    fn available(&self, parent: &str) -> bool {
        agent_operator::queue::child_available(
            self.children.get(parent).map_or(0, HashSet::len),
            self.submitting.get(parent).map_or(0, HashMap::len),
        )
    }
    fn remove(&mut self, name: &str) {
        let Some(run) = self.by_name.remove(name) else {
            return;
        };
        if let Some(parent) = &run.spec.parent_run {
            unlink(&mut self.children, parent, name);
        }
        if let Some(reference) = run.status.as_ref().and_then(|s| s.revision_ref.as_ref()) {
            unlink(&mut self.revisions, &reference.name, name);
        }
        let key = order(&run);
        self.work.remove(&key);
        self.work_uid.remove(&run.uid().unwrap());
        for owner in owners(&run) {
            if let Some(active) = self.active.get_mut(owner) {
                active.remove(&key);
                if active.is_empty() {
                    self.active.remove(owner);
                }
            }
        }
    }
    fn insert(&mut self, run: AgentRun) {
        let key = order(&run);
        self.remove(&key.1);
        if let Some(parent) = &run.spec.parent_run {
            self.release(parent, &key.1);
        }
        let archived = run.labels().get(ARCHIVED).is_some_and(|v| v == "true");
        if archived || terminal(&run.status) {
            self.submitting.remove(&run.uid().unwrap());
        }
        if archived {
            return;
        }
        if let Some(parent) = &run.spec.parent_run {
            if !terminal(&run.status) {
                self.children
                    .entry(parent.clone())
                    .or_default()
                    .insert(key.1.clone());
            }
        }
        if let Some(reference) = run.status.as_ref().and_then(|s| s.revision_ref.as_ref()) {
            self.revisions
                .entry(reference.name.clone())
                .or_default()
                .insert(key.1.clone());
        }
        let run = Arc::new(run);
        self.work_uid.insert(run.uid().unwrap(), key.clone());
        self.work.insert(key.clone(), run.clone());
        for owner in owners(&run) {
            self.active
                .entry(owner.clone())
                .or_default()
                .insert(key.clone());
        }
        self.by_name.insert(key.1, run);
    }
}

pub(crate) struct Runs(tokio::sync::watch::Sender<Option<Index>>);
impl Default for Runs {
    fn default() -> Self {
        Self(tokio::sync::watch::channel(None).0)
    }
}
impl Inventory {
    pub(crate) fn revision_in_use(&self, revision: &str) -> bool {
        self.runs
            .0
            .borrow()
            .as_ref()
            .is_none_or(|i| i.revisions.contains_key(revision))
    }
    pub(crate) async fn initial_run_keys(&self) -> Vec<(String, String)> {
        self.runs.ready().await;
        let guard = self.runs.0.borrow();
        guard
            .as_ref()
            .unwrap()
            .by_name
            .iter()
            .map(|(name, r)| (r.uid().unwrap(), name.clone()))
            .collect()
    }

    pub(crate) fn child_available(&self, parent: &str) -> bool {
        self.runs
            .0
            .borrow()
            .as_ref()
            .is_some_and(|i| i.available(parent))
    }
    pub(crate) fn reserve_child(&self, parent: &str, name: &str) -> bool {
        let mut ok = false;
        self.runs.0.send_modify(|slot| {
            if let Some(i) = slot {
                if i.available(parent) && !i.by_name.contains_key(name) {
                    let entries = i.submitting.entry(parent.into()).or_default();
                    if let std::collections::hash_map::Entry::Vacant(slot) =
                        entries.entry(name.into())
                    {
                        slot.insert(Submission::Uncertain);
                        ok = true;
                    }
                }
            }
        });
        ok
    }
    pub(crate) fn accepted_child(&self, parent: &str, name: &str) {
        self.runs.0.send_modify(|slot| {
            if let Some(state) = slot
                .as_mut()
                .and_then(|i| i.submitting.get_mut(parent))
                .and_then(|names| names.get_mut(name))
            {
                *state = Submission::Accepted;
            }
        });
    }
    // A 404 cannot clear an uncertain POST that could still commit later.
    // Only check accepted creates, and only when the parent is full.
    pub(crate) fn unobserved_children(&self, parent: &str) -> Vec<String> {
        let guard = self.runs.0.borrow();
        let Some(index) = guard.as_ref() else {
            return Vec::new();
        };
        if index.available(parent) {
            return Vec::new();
        }
        index
            .submitting
            .get(parent)
            .into_iter()
            .flatten()
            .filter(|(_, state)| **state == Submission::Accepted)
            .map(|(name, _)| name.clone())
            .collect()
    }
    pub(crate) fn release_unobserved(&self, parent: &str, name: &str) {
        self.runs.0.send_modify(|slot| {
            if let Some(i) = slot {
                i.release(parent, name);
            }
        });
    }
}
impl Runs {
    pub(super) async fn ready(&self) {
        self.0
            .subscribe()
            .wait_for(Option::is_some)
            .await
            .expect("run inventory closed");
    }
    pub(super) fn update(&self, event: Event<AgentRun>, pending: &mut Work) {
        self.0.send_modify(|slot| match event {
            Event::Restarted(rows) => {
                pending.full |= slot.is_none();
                let index = slot.get_or_insert_with(Index::default);
                let mut missing: HashSet<_> = index.work_uid.keys().cloned().collect();
                for row in rows {
                    let uid = row.uid().unwrap();
                    missing.remove(&uid);
                    if let Some(old) = index.by_name.get(&row.name_any()) {
                        if old.metadata == row.metadata
                            && old.spec == row.spec
                            && old.status == row.status
                        {
                            continue;
                        }
                        pending.agents.extend(owners(old).cloned());
                        pending.runs.insert(old.uid().unwrap());
                    }
                    pending.agents.extend(owners(&row).cloned());
                    pending.runs.insert(uid);
                    index.insert(row);
                }
                // Only forget reservations for a previously observed parent.
                // A successful child POST can be newer than the list.
                for uid in missing {
                    index.submitting.remove(&uid);
                    if let Some(key) = index.work_uid.get(&uid) {
                        let name = key.1.clone();
                        pending.agents.extend(owners(&index.work[key]).cloned());
                        pending.runs.insert(uid);
                        index.remove(&name);
                    }
                }
            }
            change => {
                let index = slot.as_mut().expect("initial run list");
                let (run, insert) = match change {
                    Event::Applied(r) => (r, true),
                    Event::Deleted(r) => (r, false),
                    _ => unreachable!(),
                };
                let name = run.name_any();
                if let Some(old) = index.by_name.get(&name) {
                    if !insert && old.uid() != run.uid() {
                        return;
                    }
                    pending.agents.extend(owners(old).cloned());
                    pending.runs.insert(old.uid().unwrap());
                }
                pending.agents.extend(owners(&run).cloned());
                pending.runs.insert(run.uid().unwrap());
                if insert {
                    index.insert(run)
                } else {
                    if let Some(parent) = &run.spec.parent_run {
                        index.release(parent, &name);
                    }
                    index.submitting.remove(&run.uid().unwrap());
                    index.remove(&name)
                }
            }
        });
    }
    pub(super) fn initialized(&self) -> bool {
        self.0.borrow().is_some()
    }
    pub(super) fn owned(&self, owner: &str) -> Vec<String> {
        let g = self.0.borrow();
        let Some(index) = g.as_ref() else {
            return Vec::new();
        };
        index
            .active
            .get(owner)
            .into_iter()
            .flatten()
            .filter_map(|k| index.work.get(k)?.uid())
            .collect()
    }
    pub(super) fn named(&self, name: &str) -> Option<String> {
        self.0.borrow().as_ref()?.by_name.get(name)?.uid()
    }
    pub(super) fn get(&self, uid: &str) -> Option<Arc<AgentRun>> {
        let guard = self.0.borrow();
        let index = guard.as_ref()?;
        index.work.get(index.work_uid.get(uid)?).cloned()
    }
    pub(super) fn affected(&self, owner: &str) -> Option<String> {
        let guard = self.0.borrow();
        let index = guard.as_ref()?;
        index
            .active
            .get(owner)?
            .iter()
            .filter_map(|key| index.work.get(key))
            .find(|r| {
                r.status.as_ref().is_some_and(|st| {
                    st.agent_uid.as_deref() == Some(owner)
                        && matches!(
                            st.phase.as_str(),
                            "Running" | "Provisioning" | "Unknown" | "Cleaning"
                        )
                })
            })?
            .uid()
    }
    pub(super) fn active_runs(&self) -> Vec<String> {
        self.0
            .borrow()
            .as_ref()
            .unwrap()
            .work_uid
            .keys()
            .cloned()
            .collect()
    }
    pub(super) fn select(&self, work: &Work) -> (Vec<AgentRun>, HashMap<String, Arc<AgentRun>>) {
        let guard = self.0.borrow();
        let index = guard.as_ref().expect("initial run list");
        let mut keys = std::collections::BTreeSet::new();
        let mut latest = HashMap::new();
        if work.full {
            keys.extend(index.work.keys());
        }
        for id in &work.agents {
            let active = index.active.get(id);
            keys.extend(active.into_iter().flatten());
            if let Some(r) = active
                .into_iter()
                .flatten()
                .map(|key| &index.work[key])
                .find(|r| !terminal(&r.status))
                .or_else(|| active?.first().map(|key| &index.work[key]))
            {
                latest.insert(id.clone(), r.clone());
            }
        }
        for uid in &work.runs {
            if let Some(key) = index.work_uid.get(uid) {
                keys.insert(key);
                // A resident must see queued siblings when deciding to yield.
                let run = &index.work[key];
                if run.spec.persistent {
                    for id in owners(run) {
                        keys.extend(index.active.get(id).into_iter().flatten());
                    }
                }
            }
        }
        (
            keys.into_iter()
                .map(|key| (*index.work[key]).clone())
                .collect(),
            latest,
        )
    }
    #[cfg(test)]
    fn apply(&self, event: Event<AgentRun>) {
        self.update(event, &mut Work::default());
    }
    #[cfg(test)]
    // Take the work and owner information from the same watch version.
    // Never hold the watch borrow across an await.
    pub(crate) fn snapshot(&self, full: bool) -> (Vec<AgentRun>, HashMap<String, Arc<AgentRun>>) {
        let agents = self
            .0
            .borrow()
            .as_ref()
            .unwrap()
            .active
            .keys()
            .cloned()
            .collect();
        let (mut runs, owners) = self.select(&Work {
            full: true,
            agents,
            ..Default::default()
        });
        if !full {
            runs.retain(|r| !terminal(&r.status));
        }
        (runs, owners)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn run(name: &str, phase: &str) -> AgentRun {
        let mut run = AgentRun::new(
            name,
            AgentRunSpec::new(Invocation::named("owner".into(), "task".into())),
        );
        run.metadata.uid = Some(format!("uid-{name}"));
        run.status = Some(Status {
            agent_uid: Some("owner".into()),
            phase: phase.into(),
            ..Default::default()
        });
        if terminal(&run.status) {
            run.labels_mut().insert(ARCHIVED.into(), "true".into());
        }
        run
    }
    #[test]
    fn relist_tracks_changed_deleted_and_replaced_runs_without_touching_neighbors() {
        let inv = Inventory::default();
        let mut rows: Vec<_> = (0..2048)
            .map(|i| {
                let mut r = run(&format!("r{i}"), "Running");
                r.spec.invocation.agent_uid = Some(format!("a{i}"));
                r.status.as_mut().unwrap().agent_uid = r.spec.invocation.agent_uid.clone();
                r
            })
            .collect();
        inv.runs(Event::Restarted(rows.clone()));
        assert!(inv.catalog.lock().unwrap().take().full);
        let first = inv.runs.get("uid-r0").unwrap();
        inv.runs(Event::Restarted(rows.clone()));
        assert!(inv.catalog.lock().unwrap().take().empty());
        rows[1].status.as_mut().unwrap().phase = "Cleaning".into();
        rows[2].metadata.uid = Some("replacement".into());
        rows.remove(3);
        inv.runs(Event::Restarted(rows));
        let work = inv.catalog.lock().unwrap().take();
        assert!(!work.full);
        assert_eq!(
            work.runs,
            HashSet::from([
                "uid-r1".into(),
                "uid-r2".into(),
                "replacement".into(),
                "uid-r3".into()
            ])
        );
        assert_eq!(
            work.agents,
            HashSet::from(["a1".into(), "a2".into(), "a3".into()])
        );
        assert!(Arc::ptr_eq(&first, &inv.runs.get("uid-r0").unwrap()));
        assert_eq!(inv.runs.select(&work).0.len(), 2);
    }
    #[test]
    fn child_slots_follow_parent_uid_through_watch_recovery() {
        let inventory = Inventory::default();
        assert!(!inventory.reserve_child("uid-parent", "early"));
        let parent = run("parent", "Running");
        inventory.runs(Event::Restarted(vec![parent.clone()]));
        for name in ["a", "b", "c"] {
            assert!(inventory.reserve_child("uid-parent", name));
        }
        assert!(!inventory.reserve_child("uid-parent", "overflow"));
        inventory.runs(Event::Restarted(vec![parent.clone()]));
        assert!(!inventory.child_available("uid-parent"));
        let mut replacement = parent.clone();
        replacement.metadata.uid = Some("new".into());
        inventory.runs(Event::Restarted(vec![replacement]));
        assert!(inventory
            .runs
            .0
            .borrow()
            .as_ref()
            .unwrap()
            .submitting
            .is_empty());
        assert!(inventory.reserve_child("new", "d"));
        inventory.runs(Event::Deleted(parent));
        assert!(inventory
            .runs
            .0
            .borrow()
            .as_ref()
            .unwrap()
            .submitting
            .contains_key("new"));
    }

    #[test]
    fn select_keeps_queued_siblings_and_finalizers_scoped_to_owner() {
        let index = Runs::default();
        let mut resident = run("resident", "Running");
        resident.spec.persistent = true;
        let queued = run("queued", "Queued");
        let mut other = run("other", "Suspended");
        other.spec.invocation.agent_uid = Some("unrelated".into());
        other.status.as_mut().unwrap().agent_uid = Some("unrelated".into());
        index.apply(Event::Restarted(vec![resident.clone(), queued, other]));
        let mut pending = Work::default();
        pending.runs.insert(resident.uid().unwrap());
        let (selected, _) = index.select(&pending);
        assert_eq!(
            selected
                .iter()
                .map(ResourceExt::name_any)
                .collect::<Vec<_>>(),
            ["queued", "resident"]
        );
        resident.status.as_mut().unwrap().phase = "Succeeded".into();
        resident.metadata.finalizers = Some(vec![FINAL.into()]);
        index.update(Event::Applied(resident.clone()), &mut pending);
        assert_eq!(pending.agents.len(), 1);
        let (selected, latest) = index.select(&pending);
        assert_eq!(selected.len(), 2);
        assert_eq!(latest["owner"].name_any(), "queued");
        index.update(Event::Deleted(resident), &mut pending);
        assert_eq!(index.select(&pending).0.len(), 1);
    }
    #[test]
    #[ignore = "synthetic run index timing"]
    fn update_cost() {
        for count in [100, 10_000] {
            let index = Runs::default();
            index.apply(Event::Restarted(
                (0..count)
                    .map(|n| run(&format!("r{n:05}"), "Succeeded"))
                    .collect(),
            ));
            let mut samples = Vec::new();
            for _ in 0..1000 {
                let event = Event::Applied(run("active", "Running"));
                let start = std::time::Instant::now();
                index.apply(event);
                let (work, owners) = index.snapshot(true);
                samples.push(start.elapsed().as_nanos());
                assert_eq!((work.len(), owners.len()), (1, 1));
            }
            samples.sort_unstable();
            println!(
                "history={count} update_snapshot_ns p50={} p95={} p99={}",
                samples[500], samples[950], samples[990]
            );
        }
    }
    #[test]
    fn indexed_history_handles_ties_finalizers_deletion_and_relist() {
        let index = Runs::default();
        index.apply(Event::Restarted(
            (0..10_000)
                .rev()
                .map(|n| run(&format!("r{n:04}"), "Succeeded"))
                .collect(),
        ));
        let (work, owners) = index.snapshot(true);
        assert!(work.is_empty());
        assert!(owners.is_empty());
        assert!(index.0.borrow().as_ref().unwrap().by_name.is_empty());
        let mut r = run("r0000", "Running");
        index.apply(Event::Applied(r.clone()));
        assert_eq!(index.affected("owner").as_deref(), Some("uid-r0000"));
        assert_eq!(index.snapshot(true).1["owner"].name_any(), "r0000");
        r.status.as_mut().unwrap().phase = "Lost".into();
        r.metadata.finalizers = Some(vec![FINAL.into()]);
        index.apply(Event::Applied(r.clone()));
        assert_eq!(index.snapshot(true).0.len(), 1);
        assert!(index.snapshot(false).0.is_empty());
        assert!(index.affected("owner").is_none());
        r.metadata.finalizers = None;
        index.apply(Event::Applied(r.clone()));
        assert_eq!(index.snapshot(true).0.len(), 1);
        r.labels_mut().insert(ARCHIVED.into(), "true".into());
        index.apply(Event::Applied(r));
        assert!(index.snapshot(true).0.is_empty());
        index.apply(Event::Restarted(vec![]));
        assert!(index.snapshot(true).1.is_empty());
    }
}
