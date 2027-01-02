//! The queue holds keys only. Resolve the current target and take run snapshots
//! when a slot opens. No inventory locks span Kubernetes or database awaits.
use super::*;
use anyhow::Context;
use std::collections::VecDeque;

#[derive(Default)]
pub(super) struct Dispatch {
    ready: VecDeque<Key>,
    queued: HashMap<Key, Work>,
    // Each reserved key collects changes until its current pass finishes.
    busy: HashMap<Key, Work>,
}

pub(super) struct Batch {
    reserved: HashSet<Key>,
    agent: Option<String>,
    schedules: Vec<AgentSchedule>,
    runs: Vec<AgentRun>,
    latest: Option<Arc<AgentRun>>,
    local: Controller,
}

impl Work {
    fn keys(self) -> impl Iterator<Item = Key> {
        self.agents
            .into_iter()
            .map(Key::Agent)
            .chain(self.schedules.into_iter().map(Key::Schedule))
            .chain(self.runs.into_iter().map(Key::Run))
    }
}

fn scope(inventory: &Inventory, key: &Key) -> Key {
    match key {
        Key::Agent(_) => None,
        Key::Schedule(uid) => inventory
            .catalog
            .lock()
            .unwrap()
            .schedules
            .get(uid)
            .and_then(keys::target)
            .map(str::to_owned),
        Key::Run(uid) => inventory
            .runs
            .get(uid)
            .and_then(|r| runs::owners(&r).next().cloned()),
    }
    .map(Key::Agent)
    .unwrap_or_else(|| key.clone())
}

impl Dispatch {
    fn queue(&mut self, owner: Key, key: Key) {
        if let Some(waiting) = self.busy.get_mut(&owner) {
            waiting.add(key);
        } else {
            self.queued
                .entry(owner.clone())
                .or_insert_with(|| {
                    self.ready.push_back(owner);
                    Work::default()
                })
                .add(key);
        }
    }
    pub(super) fn enqueue(
        &mut self,
        controller: &mut Controller,
        inventory: &Inventory,
        mut work: Work,
    ) {
        if work.full {
            controller.timers = Timers::default();
            work.runs.extend(inventory.runs.active_runs());
        }
        for key in work.keys() {
            controller.timers.set(key.clone(), None);
            self.queue(scope(inventory, &key), key);
        }
    }

    pub(super) fn start(
        &mut self,
        controller: &mut Controller,
        inventory: &Inventory,
    ) -> Option<Batch> {
        while let Some(owner) = self.ready.pop_front() {
            let mut work = Work::default();
            for key in self.queued.remove(&owner).unwrap().keys() {
                let current = scope(inventory, &key);
                if current == owner {
                    work.add(key);
                } else {
                    self.queue(current, key);
                }
            }
            if work.empty() {
                continue;
            }
            // A run without a target can acquire one while its first pass is
            // still publishing status. Reserve resource UIDs as well as owners.
            let (runs, mut latest) = inventory.runs.select(&work);
            let mut reserved = HashSet::from([owner.clone()]);
            let schedules: Vec<_> = {
                let catalog = inventory.catalog.lock().unwrap();
                work.schedules
                    .iter()
                    .filter_map(|id| catalog.schedules.get(id).cloned())
                    .collect()
            };
            for s in &schedules {
                reserved.insert(Key::Schedule(s.uid().unwrap()));
                if let Some(id) = keys::target(s) {
                    reserved.insert(Key::Agent(id.to_owned()));
                }
            }
            for r in &runs {
                reserved.insert(Key::Run(r.uid().unwrap()));
                reserved.extend(runs::owners(r).cloned().map(Key::Agent));
            }
            if let Some(blocker) = reserved.iter().find(|k| self.busy.contains_key(*k)) {
                let waiting = self.busy.get_mut(blocker).unwrap();
                for key in work.keys() {
                    waiting.add(key);
                }
                continue;
            }
            let mut local = Controller::default();
            for key in &reserved {
                self.busy.insert(key.clone(), Work::default());
                if let Key::Run(uid) = key {
                    controller.timers.set(key.clone(), None);
                    if let Some(worker) = controller.workers.remove(uid) {
                        local.workers.insert(uid.clone(), worker);
                    }
                }
            }
            let agent = work.agents.into_iter().next();
            let latest = agent.as_ref().and_then(|uid| latest.remove(uid));
            return Some(Batch {
                reserved,
                agent,
                schedules,
                runs,
                latest,
                local,
            });
        }
        None
    }

    pub(super) fn finish(
        &mut self,
        controller: &mut Controller,
        inventory: &Inventory,
        batch: Batch,
    ) {
        controller.workers.extend(batch.local.workers);
        controller.dirty.extend(batch.local.dirty);
        controller.timers.merge(batch.local.timers);
        for key in batch.reserved {
            let waiting = self.busy.remove(&key).unwrap();
            self.enqueue(controller, inventory, waiting);
        }
    }
}
impl Batch {
    pub(super) async fn execute(mut self, app: &App, inventory: &Inventory) -> Self {
        let runs = &mut self.runs;
        if let Some(uid) = self.agent.as_ref() {
            let key = Key::Agent(uid.clone());
            self.local.timers.set(key.clone(), None);
            if let Some(agent) = inventory.agent(uid) {
                let (family, owned) = inventory.catalog.lock().unwrap().family(&agent, &app.root);
                let own = self
                    .latest
                    .as_ref()
                    .map(|r| std::slice::from_ref(r.as_ref()))
                    .unwrap_or_default();
                // Capture the cooldown before checking the inbox. A deadline
                // crossed during reconciliation must still trigger a follow-up.
                let at = now();
                let deadline = app.db.lock().await.connection().query_row(
                    "SELECT MIN(deadline) FROM (
                        SELECT at+60 AS deadline FROM wakes WHERE agent=?1 AND at+60>?2
                        UNION ALL SELECT idle_until FROM runtime_status WHERE agent=?1 AND idle_until>?2 AND expires>?2
                        UNION ALL SELECT expires FROM runtime_status WHERE agent=?1 AND expires>?2
                        UNION ALL SELECT expires FROM backup_holds WHERE agent=?1 AND expires>?2
                    )",
                    rusqlite::params![uid, at],
                    |row| row.get::<_, Option<i64>>(0),
                );
                let result = app
                    .reconcile_agent(&agent, &family, &owned, own)
                    .await
                    .and_then(|run| Ok((run, deadline.context("read wake deadline")?)));
                match result {
                    Ok((run, due)) => {
                        runs.extend(run);
                        self.local.timers.set(
                            key,
                            due.into_iter()
                                .chain(app.leases.deadline(uid, at))
                                .chain(
                                    (agent.spec.retired
                                        && agent
                                            .status
                                            .as_ref()
                                            .is_none_or(|s| s.phase != "Retired"))
                                    .then_some(at + 15),
                                )
                                .min(),
                        );
                    }
                    Err(error) => {
                        self.local.timers.set(key, Some(now() + 2));
                        inventory
                            .reconciliation
                            .retry("Agent", &agent.name_any(), uid, &error);
                    }
                }
            }
        }
        let minute = now().div_euclid(60) * 60;
        for s in &self.schedules {
            let key = Key::Schedule(s.uid().unwrap());
            let target = keys::target(s).and_then(|id| inventory.agent(id));
            if let Err(error) = app.schedule(s, target.as_slice(), minute).await {
                self.local.timers.set(key, Some(now() + 2));
                inventory.reconciliation.retry(
                    "AgentSchedule",
                    &s.name_any(),
                    &s.uid().unwrap(),
                    &error,
                );
            } else if s.metadata.deletion_timestamp.is_none()
                && !s.spec.suspended
                && (keys::target(s).is_none() || target.as_ref().is_some_and(Agent::enabled))
            {
                self.local
                    .timers
                    .set(key, Some(s.spec.next_tick(minute).unwrap_or(minute + 60)));
            }
        }
        for r in runs.iter() {
            let uid = r.uid().unwrap();
            self.local.timers.set(Key::Run(uid.clone()), None);
            if self.local.workers.contains_key(&uid) {
                self.local.dirty.insert(uid.clone());
            }
            let agent = r
                .spec
                .invocation
                .agent_uid
                .as_deref()
                .or_else(|| r.status.as_ref()?.agent_uid.as_deref())
                .and_then(|id| inventory.agent(id));
            match app
                .run(r, agent.as_slice(), &mut self.local.workers, runs)
                .await
            {
                Ok(deadline) => self.local.timers.set(Key::Run(uid), deadline),
                Err(error) => {
                    inventory
                        .reconciliation
                        .retry("AgentRun", &r.name_any(), &uid, &error);
                    self.local.timers.set(Key::Run(uid), Some(now() + 2));
                }
            }
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kube::{runtime::watcher::Event, Client};
    use tokio::sync::{mpsc, oneshot};

    #[test]
    fn retargeted_schedule_waits_for_its_resource_and_uses_the_latest_target() {
        let inventory = Inventory::default();
        inventory.runs(Event::Restarted(vec![]));
        let mut schedule = AgentSchedule::new(
            "minute",
            AgentScheduleSpec {
                invocation: Invocation::named("first".into(), "task".into()),
                cron: "* * * * *".into(),
                timezone: "UTC".into(),
                owner: Some("root".into()),
                creator: None,
                suspended: false,
            },
        );
        schedule.metadata.uid = Some("schedule".into());
        let mut controller = Controller::default();
        let mut dispatch = Dispatch::default();
        inventory.schedules(Event::Restarted(vec![schedule.clone()]));
        let work = controller.take(&inventory);
        dispatch.enqueue(&mut controller, &inventory, work);
        let original = dispatch.start(&mut controller, &inventory).unwrap();
        assert_eq!(original.schedules.len(), 1);
        for target in ["second", "third", "second"] {
            schedule.spec.invocation.agent_uid = Some(target.into());
            inventory.schedules(Event::Applied(schedule.clone()));
            let work = controller.take(&inventory);
            dispatch.enqueue(&mut controller, &inventory, work);
            assert!(dispatch.start(&mut controller, &inventory).is_none());
        }
        dispatch.finish(&mut controller, &inventory, original);
        let updated = dispatch.start(&mut controller, &inventory).unwrap();
        assert_eq!(updated.schedules.len(), 1);
        assert_eq!(keys::target(&updated.schedules[0]), Some("second"));
        assert!(updated.reserved.contains(&Key::Agent("second".into())));
        dispatch.finish(&mut controller, &inventory, updated);
        assert!(dispatch.start(&mut controller, &inventory).is_none());
        assert!(dispatch.busy.is_empty());
    }

    #[tokio::test]
    async fn blocked_status_writes_serialize_one_agent_and_leave_free_slots_live(
    ) -> anyhow::Result<()> {
        let (mut app, objects, _) = crate::tests::fixture().await;
        app.reconcile_concurrency = 2;
        let make = |owner: &str| AgentRunSpec::new(Invocation::named(owner.into(), "work".into()));
        let first = app.create_run("a1", make("a")).await?;
        let sibling = app.create_run("a2", make("a")).await?;
        let second = app.create_run("b", make("b")).await?;
        let third = app.create_run("c", make("c")).await?;
        let (tx, mut requests) = mpsc::unbounded_channel();
        let client = Client::new(
            tower::service_fn(move |req: axum::http::Request<kube::client::Body>| {
                let objects = objects.clone();
                let tx = tx.clone();
                async move {
                    assert_eq!(req.method(), "PATCH");
                    let name = req
                        .uri()
                        .path()
                        .strip_suffix("/status")
                        .unwrap()
                        .rsplit('/')
                        .next()
                        .unwrap()
                        .to_owned();
                    let (release, wait) = oneshot::channel::<()>();
                    tx.send((name, release)).unwrap();
                    wait.await.unwrap();
                    crate::tests::serve(objects, req).await
                }
            }),
            "test-namespace",
        );
        app.runs = Api::default_namespaced(client);
        let inventory = &app.inventory;
        inventory.agents(Event::Restarted(vec![]));
        inventory.edit(|c| c.profiles_ready = true);
        inventory.runs(Event::Applied(first.clone()));
        let check = async {
            let (name, release_a) = requests.recv().await.unwrap();
            assert_eq!(name, "a1");
            for _ in 0..100 {
                inventory.runs(Event::Applied(sibling.clone()));
            }
            inventory.runs(Event::Applied(second));
            let (name, release_b) = requests.recv().await.unwrap();
            assert_eq!(name, "b");
            inventory.runs(Event::Applied(third));
            assert!(
                tokio::time::timeout(Duration::from_millis(50), requests.recv())
                    .await
                    .is_err()
            );
            release_b.send(()).unwrap();
            let (name, release_c) = requests.recv().await.unwrap();
            assert_eq!(name, "c");
            // A new watch version arriving mid-pass must replace the queued
            // snapshot. A deleted run must never receive a second patch.
            inventory.runs(Event::Deleted(first));
            release_c.send(()).unwrap();
            release_a.send(()).unwrap();
            let (name, release_sibling) = requests.recv().await.unwrap();
            assert_eq!(name, "a2");
            release_sibling.send(()).unwrap();
            assert!(
                tokio::time::timeout(Duration::from_millis(50), requests.recv())
                    .await
                    .is_err()
            );
        };
        tokio::select! {
            _=reconcile(&app,inventory)=>panic!("controller stopped"),
            result=tokio::time::timeout(Duration::from_secs(5),check)=>result?,
        }
        Ok(())
    }
}
