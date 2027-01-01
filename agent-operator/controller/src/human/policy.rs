//! Shared authorization indexes. Only initialization and watch recovery read
//! the namespace. A request follows the user's direct and inherited grants.
use super::*;
use crate::resources::{GroveGroup, GroveRoleBinding, Subject};
use futures_util::StreamExt;
use kube::{
    runtime::{watcher, watcher::Event},
    Api, ResourceExt,
};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::RwLock,
};
use tokio::sync::{broadcast, watch};

#[derive(Clone, Eq, PartialEq, Hash)]
enum Key {
    User(String),
    Group(String),
}
pub(super) struct Audience(HashMap<Key, usize>);
impl Audience {
    fn ranked(keys: impl Iterator<Item = Key>) -> Self {
        let mut positions = HashMap::new();
        for (i, key) in keys.enumerate() {
            positions.entry(key).or_insert(i);
        }
        Self(positions)
    }
    fn group(g: &GroveGroup) -> Self {
        Self::ranked(g.spec.users.iter().cloned().map(Key::User))
    }
    fn binding(b: &GroveRoleBinding) -> Self {
        Self::ranked(b.spec.subjects.iter().map(|s| match s {
            Subject::User { user } => Key::User(user.clone()),
            Subject::Group { group } => Key::Group(group.clone()),
        }))
    }
    pub(super) fn matches(&self, human: &str, access: &access::Access) -> bool {
        human
            .strip_prefix("human:")
            .is_some_and(|u| self.0.contains_key(&Key::User(u.into())))
            || access
                .groups
                .iter()
                .any(|g| self.0.contains_key(&Key::Group(g.clone())))
    }
}
pub(super) type Invalidation = Option<Arc<Audience>>;
pub(super) type Grant = (Arc<GroveRoleBinding>, Option<Arc<GroveGroup>>);

struct Index<T> {
    rows: HashMap<String, (Arc<T>, Arc<Audience>)>,
    // Subject position preserves the first matching subject in a binding,
    // even when several group and user entries match the same caller.
    links: HashMap<Key, BTreeMap<String, usize>>,
}
impl<T: ResourceExt> Index<T> {
    fn new() -> Self {
        Self {
            rows: HashMap::new(),
            links: HashMap::new(),
        }
    }
    fn remove(&mut self, name: &str) -> Option<Arc<Audience>> {
        let (_, old) = self.rows.remove(name)?;
        for key in old.0.keys() {
            if let Some(names) = self.links.get_mut(key) {
                names.remove(name);
                if names.is_empty() {
                    self.links.remove(key);
                }
            }
        }
        Some(old)
    }
    fn insert(&mut self, row: T, targets: fn(&T) -> Audience) -> Option<Arc<Audience>> {
        if row.meta().deletion_timestamp.is_some() {
            return None;
        }
        let name = row.name_any();
        let audience = Arc::new(targets(&row));
        for (key, &rank) in &audience.0 {
            self.links
                .entry(key.clone())
                .or_default()
                .entry(name.clone())
                .or_insert(rank);
        }
        self.rows.insert(name, (Arc::new(row), audience.clone()));
        Some(audience)
    }
    fn update(
        &mut self,
        event: Event<T>,
        targets: fn(&T) -> Audience,
        tx: &broadcast::Sender<Invalidation>,
    ) {
        match event {
            Event::Applied(row) => {
                let old = self.remove(&row.name_any());
                let new = self.insert(row, targets);
                for audience in old.into_iter().chain(new) {
                    let _ = tx.send(Some(audience));
                }
            }
            Event::Deleted(row) => {
                let name = row.name_any();
                if self
                    .rows
                    .get(&name)
                    .is_some_and(|(current, _)| current.uid() == row.uid())
                {
                    if let Some(old) = self.remove(&name) {
                        let _ = tx.send(Some(old));
                    }
                }
            }
            Event::Restarted(_) => unreachable!("rebuild outside the lock"),
        }
    }
}
type Table<T> = RwLock<Option<Index<T>>>;
pub(crate) struct Policy {
    pub(super) publisher: revisions::Publisher,
    groups: Table<GroveGroup>,
    bindings: Table<GroveRoleBinding>,
    pub(super) changes: broadcast::Sender<Invalidation>,
    pub(super) ready: watch::Sender<[bool; 2]>,
}
impl Default for Policy {
    fn default() -> Self {
        Self {
            publisher: Default::default(),
            groups: Default::default(),
            bindings: Default::default(),
            changes: broadcast::channel(128).0,
            ready: watch::channel([false; 2]).0,
        }
    }
}
impl Policy {
    pub(super) fn lookup(&self, user: &str) -> Result<(HashSet<String>, Vec<Grant>)> {
        let groups = self.groups.read().unwrap();
        let bindings = self.bindings.read().unwrap();
        let groups = groups.as_ref().context("group watch unavailable")?;
        let bindings = bindings.as_ref().context("role watch unavailable")?;
        let key = Key::User(user.into());
        let memberships = groups.links.get(&key).into_iter().flat_map(|m| m.keys());
        let mut selected = BTreeMap::new();
        let mut names = HashSet::new();
        for subject in std::iter::once(key.clone()).chain(memberships.cloned().map(Key::Group)) {
            let group = match &subject {
                Key::User(_) => None,
                Key::Group(name) => {
                    names.insert(name.clone());
                    Some(&groups.rows[name].0)
                }
            };
            for (name, &rank) in bindings.links.get(&subject).into_iter().flatten() {
                let found = selected.entry(name).or_insert((rank, group));
                if rank < found.0 {
                    *found = (rank, group);
                }
            }
        }
        Ok((
            names,
            selected
                .into_iter()
                .map(|(name, (_, group))| (bindings.rows[name].0.clone(), group.cloned()))
                .collect(),
        ))
    }
    pub(super) fn account_changed(&self) {
        self.ready.send_modify(|_| {});
    }

    fn apply<T: ResourceExt>(
        &self,
        table: &Table<T>,
        slot: usize,
        targets: fn(&T) -> Audience,
        event: Option<Event<T>>,
    ) {
        let replacement = match event {
            Some(Event::Restarted(items)) => {
                let mut index = Index::new();
                for item in items {
                    index.insert(item, targets);
                }
                Some(index)
            }
            Some(change) => {
                if let Some(index) = table.write().unwrap().as_mut() {
                    index.update(change, targets, &self.changes);
                }
                return;
            }
            None => None,
        };
        let mut guard = table.write().unwrap();
        let old = std::mem::replace(&mut *guard, replacement);
        self.ready.send_modify(|r| r[slot] = guard.is_some());
        let _ = self.changes.send(None);
        drop(guard);
        drop(old);
    }
    pub(super) fn group_event(&self, e: Option<Event<GroveGroup>>) {
        self.apply(&self.groups, 0, Audience::group, e);
    }
    pub(super) fn binding_event(&self, e: Option<Event<GroveRoleBinding>>) {
        self.apply(&self.bindings, 1, Audience::binding, e);
    }

    async fn observe<K>(&self, api: Api<K>, apply: fn(&Self, Option<Event<K>>))
    where
        K: kube::Resource<DynamicType = ()>
            + Clone
            + std::fmt::Debug
            + serde::de::DeserializeOwned
            + Send
            + Sync
            + 'static,
    {
        loop {
            let events = watcher(api.clone(), watcher::Config::default().page_size(500));
            tokio::pin!(events);
            while let Some(result) = events.next().await {
                match result {
                    Ok(event) => apply(self, Some(event)),
                    Err(e) => {
                        eprintln!("{} authorization watch interrupted: {e}", K::kind(&()));
                        break;
                    }
                }
            }
            // Discard the failed side immediately. Deltas cannot restore
            // authority before the next complete list.
            apply(self, None);
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    }
    pub(super) async fn monitor(&self, app: &App) {
        tokio::join!(
            self.observe(
                Api::default_namespaced(app.client.clone()),
                Self::group_event
            ),
            self.observe(
                Api::default_namespaced(app.client.clone()),
                Self::binding_event
            )
        );
    }
    #[cfg(test)]
    pub(crate) fn seed(&self, groups: Vec<GroveGroup>, bindings: Vec<GroveRoleBinding>) {
        self.group_event(Some(Event::Restarted(groups)));
        self.binding_event(Some(Event::Restarted(bindings)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kube::runtime::watcher::Event::*;
    use serde_json::json;

    fn group(name: &str, users: &[&str]) -> GroveGroup {
        serde_json::from_value(json!({"metadata":{"name":name,"uid":name,"resourceVersion":"1"},"spec":{"users":users}})).unwrap()
    }
    fn binding(name: &str, subjects: serde_json::Value) -> GroveRoleBinding {
        serde_json::from_value(
            json!({"metadata":{"name":name,"uid":name,"resourceVersion":"1"},
            "spec":{"role":"admin","subjects":subjects,"selector":{"matchLabels":{}}}}),
        )
        .unwrap()
    }

    #[test]
    fn first_subject_wins_and_late_deletion_preserves_replacement() {
        let p = Policy::default();
        let old = binding(
            "read",
            json!([{"group":"dev"},{"user":"alice"},{"group":"dev"}]),
        );
        p.group_event(Some(Restarted(vec![group("dev", &["alice", "bob"])])));
        p.binding_event(Some(Applied(old.clone())));
        assert!(p.lookup("alice").is_err());
        p.binding_event(Some(Restarted(vec![old.clone()])));
        let (_, grants) = p.lookup("alice").unwrap();
        assert_eq!(grants.len(), 1);
        assert_eq!(grants[0].1.as_ref().unwrap().name_any(), "dev");
        let mut new = binding("read", json!([{"user":"alice"},{"group":"dev"}]));
        new.metadata.uid = Some("replacement".into());
        p.binding_event(Some(Applied(new.clone())));
        p.binding_event(Some(Deleted(old)));
        assert!(p.lookup("alice").unwrap().1[0].1.is_none());
        p.group_event(Some(Applied(group("dev", &["alice"]))));
        assert!(p.lookup("bob").unwrap().1.is_empty());
        new.metadata.deletion_timestamp = Some(
            k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(chrono::Utc::now()),
        );
        p.binding_event(Some(Applied(new)));
        assert!(p.lookup("alice").unwrap().1.is_empty());
        p.binding_event(None);
        assert!(p.lookup("alice").is_err());
    }

    #[tokio::test]
    async fn unrelated_growth_and_membership_churn_require_no_api_requests() -> Result<()> {
        use axum::http::{Request, Response};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (mut app, _, _) = crate::tests::fixture().await;
        let (_, device) = super::super::tests::enroll(app.db.lock().await.connection(), "alice")?;
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        app.client = kube::Client::new(
            tower::service_fn(move |_: Request<kube::client::Body>| {
                count.fetch_add(1, Ordering::Relaxed);
                async {
                    Ok::<_, std::convert::Infallible>(Response::new(axum::body::Body::empty()))
                }
            }),
            "test-namespace",
        );
        let p = &app.policy;
        p.seed(
            vec![group("dev", &["alice"])],
            vec![binding("access", json!([{"group":"dev"},{"user":"bob"}]))],
        );
        let neighbor = p.lookup("bob")?.1[0].0.clone();
        for i in 0..=1000 {
            if matches!(i, 0 | 100 | 1000) {
                assert!(access::Access::load(&app, &device).await?.admin());
                p.group_event(Some(Applied(group("dev", &[]))));
                assert!(!access::Access::load(&app, &device).await?.admin());
                let (_, other) = p.lookup("bob")?;
                assert_eq!(other.len(), 1);
                assert!(Arc::ptr_eq(&neighbor, &other[0].0));
                p.group_event(Some(Applied(group("dev", &["alice"]))));
            }
            let name = format!("idle-{i}");
            p.group_event(Some(Applied(group(&name, &[&name]))));
            p.binding_event(Some(Applied(binding(&name, json!([{"group":name}])))));
        }
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        Ok(())
    }

    #[tokio::test]
    async fn expired_watch_denies_until_fresh_list() {
        use axum::{
            body::Body,
            http::{Request, Response},
        };
        use tokio::sync::{mpsc, oneshot};
        let (tx, mut rx) = mpsc::unbounded_channel();
        let client = kube::Client::new(
            tower::service_fn(move |req: Request<kube::client::Body>| {
                let (send, recv) = oneshot::channel::<String>();
                tx.send((req.uri().to_string(), send)).unwrap();
                async move {
                    Ok::<_, std::convert::Infallible>(Response::new(Body::from(
                        recv.await.unwrap(),
                    )))
                }
            }),
            "test-namespace",
        );
        let p = Policy::default();
        p.binding_event(Some(Restarted(vec![binding(
            "read",
            json!([{"group":"dev"}]),
        )])));
        let mut ready = p.ready.subscribe();
        let check = async {
            let list = |rv, items: Vec<GroveGroup>| {
                json!({"apiVersion":"agents.grove/v1alpha1","kind":"GroveGroupList","metadata":{"resourceVersion":rv},"items":items}).to_string()
            };
            let (url, send) = rx.recv().await.unwrap();
            assert!(url.contains("limit=500"), "{url}");
            send.send(list("1", vec![group("dev", &["alice"])]))
                .unwrap();
            let (url, send) = rx.recv().await.unwrap();
            assert!(url.contains("watch=true"));
            assert_eq!(p.lookup("alice").unwrap().1.len(), 1);
            send.send(format!("{}\n",json!({"type":"ERROR","object":{"status":"Failure","code":410,"message":"expired","reason":"Expired"}}))).unwrap();
            ready.wait_for(|r| !r[0]).await.unwrap();
            p.group_event(Some(Applied(group("dev", &["alice"]))));
            assert!(p.lookup("alice").is_err());
            let (url, send) = rx.recv().await.unwrap();
            assert!(url.contains("limit=500") && !url.contains("watch=true"));
            send.send(list("2", vec![])).unwrap();
            ready.wait_for(|r| r[0]).await.unwrap();
            assert!(p.lookup("alice").unwrap().1.is_empty());
        };
        tokio::select! {
            _=p.observe(Api::default_namespaced(client),Policy::group_event)=>panic!("observer stopped"),
            result=tokio::time::timeout(Duration::from_secs(12),check)=>result.unwrap()
        }
    }
}
