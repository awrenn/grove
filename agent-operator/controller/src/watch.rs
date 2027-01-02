//! Kubernetes inventory is driven by list/watch streams. The watches keep
//! draining while reconciliation awaits writes. One notification represents
//! a set of dirty UIDs. Only a relist or a lost event requires a full pass.
use crate::{
    reconcile::{now, Workers},
    resources::*,
    App,
};
use agent_operator::events::Fact;
use futures_util::StreamExt;
use kube::{
    runtime::{watcher, WatchStreamExt},
    Api, Resource, ResourceExt,
};
use serde::de::DeserializeOwned;
use std::{
    collections::{HashMap, HashSet},
    fmt::Debug,
    future::{poll_fn, Future},
    sync::{Arc, LazyLock, Mutex},
    task::Poll,
    time::Duration,
};
use tokio::sync::{broadcast, Notify};
mod dispatch;
pub(crate) mod fleet;
use dispatch::Dispatch;
use futures_util::stream::FuturesUnordered;
mod keys;
pub(crate) use keys::target as schedule_target;
mod runs;
mod trust;
use keys::{Catalog, Key, Timers, Work};
use runs::Runs;

// Committed runtime handoffs carry the affected agent UID.
pub(crate) static AGENT_CHANGES: LazyLock<broadcast::Sender<String>> =
    LazyLock::new(|| broadcast::channel(256).0);

#[derive(Default)]
pub struct Inventory {
    pub(crate) reconciliation: crate::telemetry::Reconciliation,
    pub(crate) feed: fleet::Feed,
    catalog: Mutex<Catalog>,
    runs: Runs,
    changed: Notify,
    trust: trust::Queue,
}
pub(crate) struct Route {
    pub name: String,
    pub available: bool,
    pub deleting: bool,
    pub retired: bool,
}
impl From<&Agent> for Route {
    fn from(a: &Agent) -> Self {
        Self {
            name: a.name_any(),
            available: a.enabled(),
            retired: a.spec.retired,
            deleting: a.metadata.deletion_timestamp.is_some(),
        }
    }
}
impl Inventory {
    pub(crate) fn route(&self, uid: &str) -> Option<Arc<Route>> {
        self.catalog.lock().unwrap().routes.get(uid).cloned()
    }
    // Invalidate reads overlapping a controller edit before releasing the DB lock.
    pub(crate) fn edited(&self, uid: &str, updated: Option<&Agent>) {
        let mut c = self.catalog.lock().unwrap();
        if let Some(a) = updated {
            if let Some(route) = c.routes.get_mut(uid) {
                *route = Route::from(a).into();
            }
        } else {
            c.forget_created_agent(uid);
            c.routes.remove(uid);
        }
    }

    pub(crate) fn backup_changed(&self, uid: &str) {
        self.edit(|c| {
            c.pending.agents.insert(uid.to_owned());
            c.pending.runs.extend(self.runs.owned(uid));
        });
    }

    fn edit(&self, apply: impl FnOnce(&mut Catalog)) {
        apply(&mut self.catalog.lock().unwrap());
        self.changed.notify_one();
    }
    pub(crate) fn queue_trust(&self, uid: &str) {
        self.trust.queue(uid);
    }
    pub(crate) fn agents(&self, event: watcher::Event<Agent>) {
        self.publish(event, Key::Agent, |c, e| {
            c.apply_agents(e, |uid| self.queue_trust(uid));
        });
    }
    pub(crate) fn schedules(&self, event: watcher::Event<AgentSchedule>) {
        self.publish(event, Key::Schedule, |c, e| c.schedules_event(e));
    }
    pub(crate) fn runs(&self, event: watcher::Event<AgentRun>) {
        self.publish(event, Key::Run, |c, e| self.runs.update(e, &mut c.pending));
    }
    async fn ready(&self) {
        self.runs.ready().await;
        loop {
            {
                let c = self.catalog.lock().unwrap();
                if c.agents_ready
                    && c.profiles_ready
                    && c.schedules_ready
                    && (!crate::demand::separated() || c.demand_ready)
                {
                    return;
                }
            }
            self.changed.notified().await;
        }
    }
    pub(crate) fn reject_missing_agent(
        &self,
        run: &str,
        uid: &str,
        deadline: i64,
        observed: i64,
    ) -> bool {
        let mut c = self.catalog.lock().unwrap();
        if observed >= deadline && (!c.agents_ready || c.agent_watch_interrupted) {
            c.deferred_lookups.insert(run.to_owned());
        }
        agent_operator::lifecycle::reject_missing_agent(
            deadline,
            observed,
            c.agents_ready && !c.agent_watch_interrupted,
            c.routes.contains_key(uid) || c.agents.contains_key(uid),
        )
    }
    fn agent(&self, uid: &str) -> Option<Agent> {
        self.catalog.lock().unwrap().agents.get(uid).cloned()
    }
}

// A resumed watch may stay silent indefinitely. After an error, require
// a fresh paginated snapshot before using absence for admission decisions.
// Normal watch EOF still resumes at the last resource version inside kube.
async fn reflect_agents(api: Api<Agent>, inventory: &Inventory) {
    let mut delay = 1;
    loop {
        let stream = watcher(api.clone(), watcher::Config::default().page_size(500));
        tokio::pin!(stream);
        while let Some(event) = stream.next().await {
            match event {
                Ok(event) => {
                    inventory.agents(event);
                    delay = 1;
                }
                Err(e) => {
                    eprintln!("Agent watch interrupted: {e}");
                    break;
                }
            }
        }
        inventory.catalog.lock().unwrap().agent_watch_interrupted = true;
        tokio::time::sleep(Duration::from_secs(delay)).await;
        delay = (delay * 2).min(30);
    }
}

async fn reflect<K>(api: Api<K>, apply: impl Fn(watcher::Event<K>))
where
    K: Resource<DynamicType = ()> + Clone + Debug + DeserializeOwned + Send + Sync + 'static,
{
    let mut config = watcher::Config::default();
    if K::kind(&()) == "AgentRun" {
        config = config.labels(crate::resources::LIVE_RUNS);
    }
    let stream = watcher(api, config).default_backoff();
    tokio::pin!(stream);
    while let Some(event) = stream.next().await {
        match event {
            Ok(event) => apply(event),
            Err(e) => eprintln!("{} watch interrupted: {e}", K::kind(&())),
        }
    }
}
pub async fn controller(app: App) {
    let inventory = app.inventory.clone();
    tokio::select! {
        _ = signals(app.events.subscribe(), AGENT_CHANGES.subscribe(), &inventory) => (),
        _ = pods(app.clone()) => (),
        _ = async {
            let idle = crate::demand::idle().expect("validated idle interval");
            reflect(Api::<WakeDemand>::default_namespaced(app.client.clone()), |event| {
                let initial = matches!(event, watcher::Event::Restarted(_));
                let changed = crate::demand::apply(&app.leases, event, idle);
                if changed.is_empty() && !initial { return; }
                inventory.edit(|c| {
                    c.demand_ready = true;
                    c.pending.agents.extend(changed);
                });
            }).await
        }, if crate::demand::separated() => (),
        _ = trust::worker(&app) => (),
        _ = reflect(Api::<AgentProfile>::default_namespaced(app.client.clone()), |event|inventory.edit(|c|c.profiles_event(event))) => (),
        _ = reflect_agents(app.agents.clone(), &inventory) => (),
        _ = reflect(app.schedules.clone(), |e|inventory.schedules(e)) => (),
        _ = reflect(app.runs.clone(), |e|inventory.runs(e)) => (),
        _ = reconcile(&app, &inventory) => (),
    }
}

// Watch only sandbox workload pods. No pod specs or environment are cached.
async fn pods(app: App) {
    let api: Api<k8s_openapi::api::core::v1::Pod> = Api::default_namespaced(app.client.clone());
    let prefix = format!("{}--", std::env::var("WORKSPACE").expect("workspace"));
    let stream = kube::runtime::metadata_watcher(
        api,
        watcher::Config::default().labels("agents.x-k8s.io/sandbox-uid"),
    )
    .default_backoff();
    tokio::pin!(stream);
    while let Some(event) = stream.next().await {
        match event {
            Ok(watcher::Event::Applied(p) | watcher::Event::Deleted(p)) => {
                if let Some(name) = p.name_any().strip_prefix(&prefix) {
                    let _ = app.changes.send(name.into());
                }
            }
            Ok(watcher::Event::Restarted(_)) => {
                let _ = app.changes.send(String::new());
            }
            Err(e) => {
                eprintln!("pod watch interrupted: {e}");
                let _ = app.changes.send(String::new());
            }
        }
    }
}

async fn completed(workers: &mut Workers) -> (String, i64) {
    poll_fn(|cx| {
        for (uid, worker) in workers.iter_mut() {
            if let Poll::Ready(result) = std::pin::Pin::new(worker).poll(cx) {
                return Poll::Ready((
                    uid.clone(),
                    result.unwrap_or_else(|e| {
                        eprintln!("worker {uid} failed: {e}");
                        now() + 2
                    }),
                ));
            }
        }
        Poll::Pending
    })
    .await
}

#[derive(Default)]
pub(crate) struct Controller {
    pub(crate) workers: Workers,
    dirty: HashSet<String>,
    timers: Timers,
}

impl Controller {
    fn take(&mut self, inventory: &Inventory) -> Work {
        let mut work = inventory.catalog.lock().unwrap().take();
        self.timers.drain(now(), &mut work);
        work
    }
    #[cfg(test)]
    pub(crate) async fn step(&mut self, app: &App, inventory: &Inventory) {
        let work = self.take(inventory);
        self.tick(app, inventory, work).await;
    }
    #[cfg(test)]
    async fn tick(&mut self, app: &App, inventory: &Inventory, work: Work) {
        let mut dispatch = Dispatch::default();
        dispatch.enqueue(self, inventory, work);
        let mut active = FuturesUnordered::new();
        loop {
            while active.len() < app.reconcile_concurrency {
                let Some(batch) = dispatch.start(self, inventory) else {
                    break;
                };
                active.push(batch.execute(app, inventory));
            }
            let Some(batch) = active.next().await else {
                break;
            };
            dispatch.finish(self, inventory, batch);
        }
    }
}

// Keep draining the broadcast channels during slow Kubernetes writes. A burst
// of events for the same agent takes one slot in the pending set.
async fn signals(
    mut events: broadcast::Receiver<Fact>,
    mut changes: broadcast::Receiver<String>,
    inventory: &Inventory,
) {
    loop {
        let change = tokio::select! {
            event=events.recv()=>event.map(|fact|match fact{
                Fact::Message{destination,..}=>destination,
                Fact::Spawn{agent,..}|Fact::Start{agent,..}|Fact::Finish{agent,..}=>agent,
            }),
            change=changes.recv()=>change,
        };
        inventory.edit(|c| match change {
            Ok(uid) => {
                c.pending.agents.insert(uid);
            }
            Err(broadcast::error::RecvError::Lagged(_)) => c.pending.full = true,
            Err(broadcast::error::RecvError::Closed) => unreachable!("controller owns the senders"),
        });
    }
}

async fn reconcile(app: &App, inventory: &Inventory) {
    let mut updates = app.changes.subscribe();
    let mut controller = Controller::default();
    inventory.ready().await;
    let mut dispatch = Dispatch::default();
    let mut active = FuturesUnordered::new();
    loop {
        let work = controller.take(inventory);
        dispatch.enqueue(&mut controller, inventory, work);
        while active.len() < app.reconcile_concurrency {
            let Some(batch) = dispatch.start(&mut controller, inventory) else {
                break;
            };
            active.push(batch.execute(app, inventory));
        }
        tokio::select! {
            Some(batch)=active.next(), if !active.is_empty()=>dispatch.finish(&mut controller,inventory,batch),
            _=inventory.changed.notified()=>{},
            change=updates.recv()=>inventory.edit(|c|match change {
                Ok(name) if !name.is_empty()=>{
                    if let Some(name)=name.strip_prefix("t-"){
                        let runs=c.workload(name).filter_map(|id|inventory.runs.affected(id)).collect::<Vec<_>>();
                        c.pending.runs.extend(runs);
                    }
                }
                _=>c.pending.runs.extend(inventory.runs.active_runs()),
            }),
            (uid,due)=completed(&mut controller.workers)=>{
                controller.workers.remove(&uid);
                let at=if controller.dirty.remove(&uid){now()}else{due};
                controller.timers.set(Key::Run(uid),Some(at));
            }
            _=tokio::time::sleep(controller.timers.delay(now()))=>{}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Body,
        http::{Request, Response},
    };
    use futures_util::FutureExt;
    use kube::runtime::watcher::Event;
    use serde_json::json;
    use std::convert::Infallible;
    use tokio::sync::{mpsc, oneshot};

    #[tokio::test]
    async fn waits_for_all_initial_lists_even_when_empty() {
        let inventory = Inventory::default();
        inventory.agents(Event::Restarted(vec![]));
        inventory.runs(Event::Restarted(vec![]));
        assert!(inventory.ready().now_or_never().is_none());
        inventory.schedules(Event::Restarted(vec![]));
        inventory.edit(|c| c.profiles_ready = true);
        inventory.ready().await;
    }

    #[tokio::test]
    async fn change_drives_reconciliation_without_waiting_for_a_timer() {
        let (app, objects, _) = crate::tests::fixture().await;
        let inventory = Inventory::default();
        let mut agent = app.agents.get("shepherd").await.unwrap();
        inventory.agents(Event::Restarted(vec![agent.clone()]));
        inventory.schedules(Event::Restarted(vec![]));
        inventory.edit(|c| c.profiles_ready = true);
        inventory.runs(Event::Restarted(vec![]));

        let check = async {
            for phase in ["Enabled", "Suspended"] {
                if phase == "Suspended" {
                    agent.spec.suspended = true;
                    inventory.agents(Event::Applied(agent.clone()));
                }
                while objects.lock().await["agents/shepherd"]["status"]["phase"] != phase {
                    tokio::task::yield_now().await;
                }
            }
        };
        tokio::select! {
            _ = reconcile(&app, &inventory) => panic!("reconciler ended"),
            result = tokio::time::timeout(Duration::from_secs(2), check) => result.unwrap(),
        }
    }

    #[tokio::test]
    async fn inbox_bursts_coalesce_and_lag_requests_recovery() {
        let (app, _, _) = crate::tests::fixture().await;
        let inventory = Inventory::default();
        let (changes, rx) = broadcast::channel(8);
        let listener = signals(app.events.subscribe(), rx, &inventory);
        tokio::pin!(listener);
        assert!(futures_util::poll!(&mut listener).is_pending());
        let message = |id| Fact::Message {
            id,
            source: "sender".into(),
            destination: "recipient".into(),
            sent_at: now(),
        };
        for id in 0..8 {
            app.events.send(message(id)).unwrap();
        }
        assert!(futures_util::poll!(&mut listener).is_pending());
        let work = inventory.catalog.lock().unwrap().take();
        assert_eq!(work.agents, HashSet::from(["recipient".into()]));
        assert!(!work.full && work.schedules.is_empty() && work.runs.is_empty());
        changes.send("lease".into()).unwrap();
        assert!(futures_util::poll!(&mut listener).is_pending());
        assert_eq!(
            inventory.catalog.lock().unwrap().take().agents,
            HashSet::from(["lease".into()])
        );
        for id in 8..600 {
            app.events.send(message(id)).unwrap();
        }
        assert!(futures_util::poll!(&mut listener).is_pending());
        assert!(inventory.catalog.lock().unwrap().take().full);
    }

    #[tokio::test]
    async fn missing_agent_deadlines_survive_restart_and_wait_for_watch_recovery(
    ) -> anyhow::Result<()> {
        let (mut app, objects, _) = crate::tests::fixture().await;
        let inventory = app.inventory.clone();
        let created = now();
        inventory.agents(Event::Restarted(vec![]));
        let mut ids = vec![];
        for (name, age) in [("missing", 30), ("neighbor", 0)] {
            let run = app
                .create_run(
                    name,
                    AgentRunSpec::new(Invocation::named(
                        uuid::Uuid::new_v4().to_string(),
                        "work".into(),
                    )),
                )
                .await?;
            ids.push(run.uid().unwrap());
            objects
                .lock()
                .await
                .get_mut(&format!("agentruns/{name}"))
                .unwrap()["metadata"]["creationTimestamp"] =
                json!(chrono::DateTime::from_timestamp(created - age, 0).unwrap());
            inventory.runs(Event::Applied(app.runs.get(name).await?));
        }
        let mut controller = Controller::default();
        controller.step(&app, &inventory).await;
        let mut due = Work::default();
        controller.timers.drain(created + 29, &mut due);
        assert!(due.empty());
        controller.timers.drain(created + 30, &mut due);
        assert_eq!(due.runs, HashSet::from([ids[0].clone()]));
        controller.timers.drain(created + 59, &mut due);
        assert_eq!(due.runs.len(), 1);
        controller.timers.drain(created + 60, &mut due);
        assert!(due.runs.contains(&ids[1]));

        // Restart with a shorter grace period while the watch is disconnected.
        app.agent_lookup_timeout = 20.try_into().unwrap();
        let mut controller = Controller::default();
        inventory.catalog.lock().unwrap().agent_watch_interrupted = true;
        inventory.runs(Event::Restarted(vec![
            app.runs.get("missing").await?,
            app.runs.get("neighbor").await?,
        ]));
        controller.step(&app, &inventory).await;
        assert_eq!(
            app.runs.get("missing").await?.status.unwrap().phase,
            "Pending"
        );
        let mut overdue = Work::default();
        controller.timers.drain(now(), &mut overdue);
        assert!(overdue.empty());
        inventory.agents(Event::Restarted(vec![]));
        controller.step(&app, &inventory).await;
        let rejected = app.runs.get("missing").await?.status.unwrap();
        assert_eq!(rejected.phase, "Rejected");
        assert_eq!(rejected.reason.as_deref(), Some("AgentNotFound"));
        assert_eq!(
            app.runs.get("neighbor").await?.status.unwrap().phase,
            "Pending"
        );
        assert!(controller.workers.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn schedule_deadline_dispatches_once_and_disappears_on_deletion() {
        let (app, _, _) = crate::tests::fixture().await;
        let inventory = Inventory::default();
        let controller = &mut Controller::default();
        inventory.runs(Event::Restarted(vec![]));
        inventory.agents(Event::Restarted(vec![app
            .agents
            .get("shepherd")
            .await
            .unwrap()]));
        let mut s = AgentSchedule::new(
            "minute",
            AgentScheduleSpec {
                invocation: Invocation::named(app.root.clone(), "scheduled".into()),
                cron: "* * * * *".into(),
                timezone: "UTC".into(),
                owner: Some(app.root.clone()),
                creator: None,
                suspended: false,
            },
        );
        s.metadata.finalizers = Some(vec![FINAL.into()]);
        let s = app.schedules.create(&Default::default(), &s).await.unwrap();
        let id = s.uid().unwrap();
        inventory.schedules(Event::Restarted(vec![s.clone()]));
        controller.step(&app, &inventory).await;
        let current = app.schedules.get("minute").await.unwrap();
        let minute = current.status.as_ref().unwrap().last_tick.unwrap();
        let mut due = Work::default();
        controller.timers.drain(minute + 59, &mut due);
        assert!(due.empty());
        controller.timers.drain(minute + 60, &mut due);
        assert_eq!(due.schedules, HashSet::from([id]));
        assert!(due.agents.is_empty() && due.runs.is_empty());
        inventory.schedules(Event::Applied(current));
        controller.step(&app, &inventory).await;
        let runs = app.runs.list(&Default::default()).await.unwrap().items;
        // A status event in the same minute must not duplicate the scheduled run.
        let observed = app
            .schedules
            .get("minute")
            .await
            .unwrap()
            .status
            .unwrap()
            .last_tick
            .unwrap();
        assert_eq!(runs.len(), if observed == minute { 1 } else { 2 });
        inventory.schedules(Event::Deleted(s));
        controller.step(&app, &inventory).await;
        let mut later = Work::default();
        controller.timers.drain(minute + 180, &mut later);
        assert!(later.empty());
    }

    #[tokio::test]
    async fn watch_resumes_from_last_version_and_replaces_expired_inventory() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let client = kube::Client::new(
            tower::service_fn(move |req: Request<kube::client::Body>| {
                let (send, recv) = oneshot::channel::<String>();
                tx.send((req.uri().to_string(), send)).unwrap();
                async move { Ok::<_, Infallible>(Response::new(Body::from(recv.await.unwrap()))) }
            }),
            "test-namespace",
        );
        let inventory = Inventory::default();
        let changed = &inventory.changed;
        let check = async {
            let list = |rv| {
                json!({"apiVersion":"agents.grove/v1alpha1","kind":"AgentList",
                "metadata":{"resourceVersion":rv},"items":[]})
                .to_string()
            };
            let (url, send) = rx.recv().await.unwrap();
            assert!(!url.contains("watch=true"));
            send.send(list("1")).unwrap();
            changed.notified().await;
            assert!(inventory.catalog.lock().unwrap().agents.is_empty());
            let mut agent: Agent =
                serde_yaml::from_str(include_str!("../../deploy/shepherd.yaml")).unwrap();
            agent.metadata.uid = Some("agent-uid".into());
            for (kind, rv, count) in [
                ("ADDED", 2, 1),
                ("MODIFIED", 3, 1),
                ("DELETED", 4, 0),
                ("ADDED", 5, 1),
            ] {
                let (url, send) = rx.recv().await.unwrap();
                assert!(
                    url.contains("watch=true")
                        && url.contains(&format!("resourceVersion={}", rv - 1)),
                    "{url}"
                );
                agent.metadata.resource_version = Some(rv.to_string());
                send.send(format!("{}\n", json!({"type":kind,"object":agent})))
                    .unwrap();
                changed.notified().await;
                let items = inventory
                    .catalog
                    .lock()
                    .unwrap()
                    .agents
                    .values()
                    .cloned()
                    .collect::<Vec<_>>();
                assert_eq!(items.len(), count);
                if count != 0 {
                    assert_eq!(
                        items[0].metadata.resource_version,
                        agent.metadata.resource_version
                    );
                }
            }
            let (url, send) = rx.recv().await.unwrap();
            assert!(url.contains("resourceVersion=5"));
            let expired = json!({"type":"ERROR","object":{
                "kind":"Status","apiVersion":"v1","status":"Failure",
                "message":"expired","reason":"Expired","code":410
            }});
            send.send(format!("{expired}\n")).unwrap();
            // The expired watch must reconnect even without another event.
            let (url, send) = rx.recv().await.unwrap();
            assert_eq!(inventory.catalog.lock().unwrap().agents.len(), 1);
            assert!(!inventory.reject_missing_agent("run", "unknown", 1, 1));
            assert!(!url.contains("watch=true"));
            send.send(list("6")).unwrap();
            changed.notified().await;
            assert!(inventory.reject_missing_agent("run", "unknown", 1, 1));
            assert!(inventory.catalog.lock().unwrap().agents.is_empty());
            let (url, _send) = rx.recv().await.unwrap();
            assert!(url.contains("watch=true") && url.contains("resourceVersion=6"));
        };
        tokio::select! {
            _ = reflect_agents(Api::default_namespaced(client), &inventory) => panic!("watch ended"),
            result = tokio::time::timeout(Duration::from_secs(8), check) => result.unwrap(),
        }
    }
}

#[cfg(test)]
mod recovery;
