//! One operator-owned WakeDemand per selected Agent. Concurrent gateways
//! update only holder status with resourceVersion compare-and-swap.
use crate::{
    leases::{Deadlines, Leases},
    resources::{Agent, WakeDemand, WakeDemandSpec, WakeStatus as Record},
};
use crate::{reconcile::now, App};
use agent_operator::coordination::{can_forward, demanded};
use anyhow::{ensure, Context, Result};
use kube::{runtime::watcher::Event, Resource};

use kube::{Api, ResourceExt};
use std::time::Duration;
use tokio::time::{sleep, timeout};

const TTL: i64 = 60;
#[derive(Clone, Copy)]
enum Change {
    Acquire,
    Renew,
    Cancel,
    Release,
}
impl WakeDemandSpec {
    fn idle(&self, default: i64) -> i64 {
        self.idle_seconds.map(i64::from).unwrap_or(default)
    }
    fn deadlines(&self, record: &Record, default: i64) -> Deadlines {
        let active = record.holders.values().copied().max().unwrap_or(0);
        Deadlines {
            idle_seconds: self.idle_seconds,
            active,
            warm: record.idle.max(active.saturating_add(self.idle(default))),
        }
    }
}

impl Record {
    fn change(&mut self, op: Change, id: &str, t: i64, idle: i64) -> Result<i64> {
        let deadline = t + TTL;
        self.holders.retain(|_, v| *v > t);
        match op {
            Change::Acquire => {
                ensure!(
                    self.holders.len() < 1024 && !self.holders.contains_key(id),
                    "holder unavailable"
                );
                self.holders.insert(id.into(), deadline);
            }
            Change::Renew => {
                let old = self.holders.get_mut(id).context("expired holder")?;
                ensure!(can_forward(t, *old), "holder fenced");
                *old = deadline;
            }
            Change::Cancel => {
                // An unadmitted caller cannot start or extend a warm period.
                self.holders.remove(id);
            }
            Change::Release => {
                if self.holders.remove(id).is_some() {
                    self.idle = t + idle;
                }
            }
        }
        Ok(deadline)
    }
}
pub fn separated() -> bool {
    std::env::var_os("GROVE_WAKE_IDLE_SECONDS").is_some()
}
fn name(uid: &str) -> String {
    format!("grove-demand-{uid}")
}
pub(crate) fn idle() -> Result<i64> {
    let v = std::env::var("GROVE_WAKE_IDLE_SECONDS")?.parse()?;
    ensure!((0..=86400).contains(&v), "invalid idle interval");
    Ok(v)
}

fn identity(obj: &WakeDemand) -> Result<&str> {
    let uid = &obj.spec.agent_uid;
    ensure!(
        obj.name_any() == name(uid)
            && uuid::Uuid::parse_str(uid)?.to_string() == *uid
            && obj.owner_references().iter().any(|r| r.uid == *uid
                && r.kind == "Agent"
                && r.api_version == "agents.grove/v1alpha1"
                && r.controller == Some(true)),
        "foreign wake record"
    );
    Ok(uid)
}

pub async fn reconcile(
    app: &App,
    a: &Agent,
    serving: Option<&crate::revision::AgentRevision>,
    valid: bool,
) -> Result<()> {
    let uid = a.id();
    // Match the gateway's serving revision, including a selected companion
    // whose private upstream isn't itself exposed to clients.
    let eligible = if let Some(rev) = serving {
        let mut pinned = a.clone();
        rev.apply(&mut pinned)?;
        pinned.enabled() && !pinned.spec.services.is_empty()
    } else {
        valid && a.enabled() && !a.spec.services.is_empty()
    };
    // Idle policy governs the connection lifecycle, independent of the running image.
    let idle_seconds = a.spec.runtime.as_ref().and_then(|r| r.idle_seconds);
    if app
        .leases
        .matches_registration(&uid, eligible, idle_seconds)
    {
        return Ok(());
    }
    let api = Api::<WakeDemand>::default_namespaced(app.client.clone());
    let key = name(&uid);
    if eligible {
        if let Some(mut current) = api.get_opt(&key).await? {
            ensure!(identity(&current)? == uid, "wake identity mismatch");
            if current.spec.idle_seconds != idle_seconds {
                // Preserve active holders. ResourceVersion fences concurrent renewals.
                current.spec.idle_seconds = idle_seconds;
                api.replace(&key, &Default::default(), &current).await?;
            }
            return Ok(());
        }
        let mut obj = WakeDemand::new(
            &key,
            WakeDemandSpec {
                agent_uid: uid.clone(),
                idle_seconds,
            },
        );
        let mut owner = a.controller_owner_ref(&()).context("agent UID")?;
        owner.block_owner_deletion = None;
        obj.metadata.owner_references = Some(vec![owner]);
        api.create(&Default::default(), &obj).await?;
    } else if let Some(obj) = api.get_opt(&key).await? {
        ensure!(identity(&obj)? == uid, "wake identity mismatch");
        api.delete(
            &key,
            &kube::api::DeleteParams {
                preconditions: Some(kube::api::Preconditions {
                    uid: Some(obj.uid().context("missing wake UID")?),
                    resource_version: None,
                }),
                ..Default::default()
            },
        )
        .await?;
    }
    Ok(())
}

// Fence the old connections so their renewals and releases cannot wake
// the replacement. A concurrent acquisition invalidates this snapshot.
pub(crate) async fn retire_inactive(app: &App, uid: &str, run: &str) -> Result<()> {
    let api = Api::<WakeDemand>::default_namespaced(app.client.clone());
    let key = name(uid);
    let Some(mut obj) = timeout(Duration::from_secs(2), api.get_opt(&key)).await?? else {
        return Ok(());
    };
    ensure!(
        identity(&obj)? == uid && obj.resource_version().is_some(),
        "invalid wake registration"
    );
    if obj
        .status
        .as_ref()
        .is_none_or(|r| r.holders.is_empty() && r.idle == 0)
    {
        return Ok(());
    }
    if !crate::runtime::inactive(&*app.db.lock().await, run, now())? {
        return Ok(());
    }
    obj.status = Some(Record::default());
    timeout(
        Duration::from_secs(2),
        api.replace_status(&key, &Default::default(), serde_json::to_vec(&obj)?),
    )
    .await??;
    Ok(())
}

// A failed live read never authorizes an idle stop.
pub async fn live(app: &App, uid: &str, queued: bool) -> Result<bool> {
    if !separated() {
        return Ok(false);
    }
    let api = Api::<WakeDemand>::default_namespaced(app.client.clone());
    let Some(obj) = timeout(Duration::from_secs(2), api.get_opt(&name(uid))).await?? else {
        return Ok(false);
    };
    ensure!(identity(&obj)? == uid, "wake identity mismatch");
    let d = obj.spec.deadlines(&obj.status.unwrap_or_default(), idle()?);
    Ok(demanded(d.active, d.warm, now(), queued))
}

pub(crate) fn apply(
    cache: &Leases,
    event: Event<WakeDemand>,
    idle: i64,
) -> std::collections::HashSet<String> {
    let mut changed = std::collections::HashSet::new();
    let mut previous = matches!(event, Event::Restarted(_)).then(|| cache.uids());
    for obj in match event {
        Event::Restarted(list) => list,
        Event::Applied(obj) => vec![obj],
        Event::Deleted(obj) => {
            if let Ok(uid) = identity(&obj) {
                if cache.remove(uid) {
                    changed.insert(uid.into());
                }
            }
            return changed;
        }
    } {
        let Ok(uid) = identity(&obj).map(str::to_owned) else {
            continue;
        };
        if let Some(old) = &mut previous {
            old.remove(&uid);
        }
        let updated = if obj.metadata.deletion_timestamp.is_some() {
            cache.remove(&uid)
        } else {
            cache.update(
                &uid,
                obj.spec.deadlines(&obj.status.unwrap_or_default(), idle),
            )
        };
        if updated {
            changed.insert(uid);
        }
    }
    for uid in previous.into_iter().flatten() {
        if cache.remove(&uid) {
            changed.insert(uid);
        }
    }
    changed
}

struct Holder {
    api: Api<WakeDemand>,
    uid: String,
    id: String,
    idle: i64,
}
impl Holder {
    async fn write(&self, op: Change) -> Result<i64> {
        let key = name(&self.uid);
        for _ in 0..10 {
            let mut obj = self.api.get(&key).await?;
            ensure!(
                identity(&obj)? == self.uid
                    && obj.metadata.deletion_timestamp.is_none()
                    && obj.resource_version().is_some(),
                "invalid wake registration"
            );
            let mut r = obj.status.take().unwrap_or_default();
            let t = now();
            let deadline = r.change(op, &self.id, t, obj.spec.idle(self.idle))?;
            obj.status = Some(r);
            match self
                .api
                .replace_status(&key, &Default::default(), serde_json::to_vec(&obj)?)
                .await
            {
                Ok(_) => return Ok(deadline),
                Err(kube::Error::Api(e)) if e.code == 409 => sleep(Duration::from_millis(30)).await,
                Err(e) => return Err(e.into()),
            }
        }
        anyhow::bail!("lease contention")
    }
}

// The renewal worker is independent of the operator and of blocked writes.
// Dropping the guard ends the worker. A failed release is bounded by expiry.
pub struct Guard(tokio::sync::oneshot::Receiver<()>);
impl Guard {
    pub async fn acquire(
        api: Api<WakeDemand>,
        uid: &str,
        idle: i64,
        mut admitted: tokio::sync::oneshot::Receiver<()>,
    ) -> Result<Self> {
        let h = Holder {
            api,
            uid: uid.into(),
            id: uuid::Uuid::new_v4().to_string(),
            idle,
        };
        let mut deadline = timeout(Duration::from_secs(7), h.write(Change::Acquire)).await??;
        ensure!(can_forward(now(), deadline), "late lease");
        let (mut tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let mut next = now() + 20;
            let mut fence = tokio::time::Instant::now() + Duration::from_secs(45);
            loop {
                if !can_forward(now(), deadline) || tokio::time::Instant::now() >= fence {
                    break;
                }
                tokio::select! {_ = tx.closed()=>break, _=sleep(Duration::from_secs(1))=>()}
                if now() >= next {
                    let start = tokio::time::Instant::now();
                    if let Ok(Ok(d)) = timeout(Duration::from_secs(4), h.write(Change::Renew)).await
                    {
                        if !can_forward(now(), deadline) || tokio::time::Instant::now() >= fence {
                            break;
                        }
                        deadline = d;
                        next = now() + 20;
                        fence = start + Duration::from_secs(45);
                    }
                }
            }
            let _ = tx.send(());
            let op = if admitted.try_recv().is_ok() {
                Change::Release
            } else {
                Change::Cancel
            };
            let _ = timeout(Duration::from_secs(5), h.write(op)).await;
        });
        Ok(Self(rx))
    }
}
pub async fn fenced(guard: &mut Option<Guard>) {
    if let Some(g) = guard {
        let _ = (&mut g.0).await;
    } else {
        std::future::pending::<()>().await;
    }
}
#[cfg(test)]
impl Record {
    fn state(&self, t: i64, default: i64) -> (bool, bool) {
        let spec = WakeDemandSpec {
            agent_uid: "test".into(),
            idle_seconds: None,
        };
        let d = spec.deadlines(self, default);
        (
            demanded(d.active, d.warm, t, false),
            demanded(d.active, d.warm, t, true),
        )
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cancellation_preserves_existing_idle_deadline_and_other_callers() -> Result<()> {
        let mut r = Record::default();
        r.change(Change::Acquire, "live", 100, 30)?;
        r.change(Change::Acquire, "pending", 101, 30)?;
        r.change(Change::Cancel, "pending", 102, 30)?;
        assert_eq!(r.state(102, 30), (true, true));
        assert_eq!(r.idle, 0);
        r.change(Change::Release, "live", 103, 30)?;
        r.change(Change::Acquire, "retry", 110, 30)?;
        r.change(Change::Cancel, "retry", 120, 30)?;
        assert_eq!(r.idle, 133);
        assert_eq!(r.state(133, 30), (false, false));
        Ok(())
    }

    #[test]
    fn unrelated_release_and_late_renewal() {
        let mut r = Record::default();
        r.change(Change::Acquire, "one", 100, 30).unwrap();
        r.change(Change::Acquire, "two", 103, 30).unwrap();
        r.change(Change::Release, "one", 110, 30).unwrap();
        assert_eq!(r.state(140, 30), (true, true));
        assert!(r.change(Change::Renew, "two", 155, 30).is_err());
        assert_eq!(r.state(163, 30), (true, false));
        assert_eq!(r.state(193, 30), (false, false));
        assert!(r.change(Change::Renew, "two", 194, 30).is_err());
    }
}

#[cfg(test)]
mod enrollment {
    use super::*;
    use crate::resources::Definition;

    #[tokio::test]
    async fn holder_only_keeps_the_agent_warm_after_admission() -> Result<()> {
        let (app, objects, _) = crate::tests::fixture().await;
        let mut agent = app.agents.get("shepherd").await?;
        agent.spec.services = vec!["app".into()];
        reconcile(&app, &agent, None, true).await?;
        let uid = agent.id();
        let key = name(&uid);
        objects
            .lock()
            .await
            .get_mut(&format!("wakedemands/{key}"))
            .unwrap()["metadata"]["resourceVersion"] = "1".into();
        let api = Api::<WakeDemand>::default_namespaced(app.client.clone());
        for accepted in [false, true] {
            let (signal, rx) = tokio::sync::oneshot::channel();
            let guard = Guard::acquire(api.clone(), &uid, 300, rx).await?;
            assert_eq!(api.get(&key).await?.status.unwrap().holders.len(), 1);
            if accepted {
                signal.send(()).unwrap();
            }
            drop(guard);
            timeout(Duration::from_secs(2), async {
                loop {
                    let record = api.get(&key).await.unwrap().status.unwrap();
                    if record.holders.is_empty() {
                        assert_eq!(record.state(now(), 300), (accepted, false));
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn idle_override_survives_relist_and_edits_preserve_holders() -> Result<()> {
        let (app, objects, _) = crate::tests::fixture().await;
        let api = Api::<WakeDemand>::default_namespaced(app.client.clone());
        let mut agent = app.agents.get("shepherd").await?;
        agent.spec.services = vec!["example".into()];
        let mut neighbor = agent.clone();
        neighbor.metadata.uid = Some(uuid::Uuid::new_v4().to_string());
        neighbor.metadata.name = Some("neighbor".into());
        let uid = agent.id();
        let key = name(&uid);
        agent.spec.runtime.get_or_insert_default().idle_seconds = Some(15);
        for a in [&agent, &neighbor] {
            reconcile(&app, a, None, true).await?;
            objects
                .lock()
                .await
                .get_mut(&format!("wakedemands/{}", name(&a.id())))
                .unwrap()["metadata"]["resourceVersion"] = "1".into();
        }
        let holder = Holder {
            api: api.clone(),
            uid: uid.clone(),
            id: "one".into(),
            idle: 300,
        };
        let other = Holder {
            api: api.clone(),
            uid: neighbor.id(),
            id: "two".into(),
            idle: 300,
        };
        let expiry = holder.write(Change::Acquire).await?;
        let other_expiry = other.write(Change::Acquire).await?;
        let other_obj = api.get(&name(&neighbor.id())).await?;
        let cache = &app.leases;
        apply(
            cache,
            Event::Restarted(vec![api.get(&key).await?, other_obj]),
            300,
        );
        assert_eq!(cache.deadline(&uid, expiry), Some(expiry + 15));
        assert_eq!(
            cache.deadline(&neighbor.id(), other_expiry),
            Some(other_expiry + 300)
        );

        let released = holder.write(Change::Release).await? - TTL;
        apply(cache, Event::Applied(api.get(&key).await?), 300);
        assert_eq!(cache.deadline(&uid, released), Some(released + 15));
        let expiry = holder.write(Change::Acquire).await?;
        apply(cache, Event::Applied(api.get(&key).await?), 300);
        assert!(cache.demanded(&uid, true));

        agent.spec.runtime.as_mut().unwrap().idle_seconds = Some(0);
        reconcile(&app, &agent, None, true).await?;
        let updated = api.get(&key).await?;
        assert_eq!(updated.status.as_ref().unwrap().holders["one"], expiry);
        assert_eq!(
            apply(cache, Event::Applied(updated), 300),
            [uid.clone()].into()
        );
        assert_eq!(cache.deadline(&uid, expiry), None);
        assert!(cache.demanded(&uid, true));
        holder.write(Change::Release).await?;
        apply(cache, Event::Applied(api.get(&key).await?), 300);
        assert!(!cache.demanded(&uid, false));
        assert!(cache.demanded(&neighbor.id(), true));

        agent.spec.runtime.as_mut().unwrap().idle_seconds = None;
        reconcile(&app, &agent, None, true).await?;
        holder.write(Change::Acquire).await?;
        let released = holder.write(Change::Release).await? - TTL;
        apply(cache, Event::Applied(api.get(&key).await?), 300);
        assert_eq!(cache.deadline(&uid, released), Some(released + 300));
        assert!(!cache.demanded(&uid, true));
        Ok(())
    }

    #[tokio::test]
    async fn inactivity_fences_only_the_idle_resident_and_allows_reconnect() -> Result<()> {
        let (app, objects, _) = crate::tests::fixture().await;
        let mut agent = app.agents.get("shepherd").await?;
        agent.spec.services = vec!["example".into()];
        let uid = agent.id();
        let key = name(&uid);
        let api = Api::<WakeDemand>::default_namespaced(app.client.clone());
        reconcile(&app, &agent, None, true).await?;
        objects
            .lock()
            .await
            .get_mut(&format!("wakedemands/{key}"))
            .unwrap()["metadata"]["resourceVersion"] = "1".into();
        let holder = Holder {
            api: api.clone(),
            uid: uid.clone(),
            id: "old".into(),
            idle: 300,
        };
        holder.write(Change::Acquire).await?;
        {
            let mut db = app.db.lock().await;
            crate::tests::prepare(&mut db, &agent, "resident");
            db.connection().execute(
                "INSERT INTO runtime_sessions(run,digest) VALUES('resident','fixture')",
                [],
            )?;
            db.connection().execute(
                "INSERT INTO workloads(run,sandbox,process) VALUES('resident','s','p')",
                [],
            )?;
            db.connection().execute(
                "INSERT INTO runtime_status(run,agent,sandbox,process,services,activity,reported,expires) VALUES('resident',?,'s','p','[]','Idle',unixepoch(),unixepoch()+180)",
                [&uid],
            )?;
        }
        retire_inactive(&app, &uid, "resident").await?;
        holder.write(Change::Renew).await?;
        app.db.lock().await.connection().execute(
            "UPDATE runtime_status SET idle_until=0 WHERE run='resident'",
            [],
        )?;
        retire_inactive(&app, &uid, "resident").await?;
        assert!(holder.write(Change::Renew).await.is_err());
        holder.write(Change::Release).await?;
        assert_eq!(
            api.get(&key).await?.status.unwrap().state(now(), 300),
            (false, false)
        );
        let fresh = Holder {
            id: "fresh".into(),
            ..holder
        };
        fresh.write(Change::Acquire).await?;
        assert_eq!(
            api.get(&key).await?.status.unwrap().state(now(), 300),
            (true, true)
        );
        Ok(())
    }

    #[tokio::test]
    async fn watches_registration_replacement_and_expiry() -> Result<()> {
        let (app, objects, _) = crate::tests::fixture().await;
        let mut agent = app
            .create_agent(
                "sleeper",
                Definition {
                    instructions: "listen".into(),
                    ..Default::default()
                },
                &app.root,
                &app.root,
            )
            .await?;
        let uid = agent.id();

        let api = Api::<WakeDemand>::default_namespaced(app.client.clone());
        let key = name(&uid);
        let cache = app.leases.clone();
        for service in [None, Some("missing")] {
            agent.spec.services = service.into_iter().map(String::from).collect();
            reconcile(&app, &agent, None, true).await?;
            assert!(api.get_opt(&key).await?.is_none());
        }
        agent.spec.services = vec!["example".into()];
        reconcile(&app, &agent, None, true).await?;
        let obj = api.get(&key).await?;
        assert_eq!(identity(&obj)?, uid);
        apply(&cache, Event::Applied(obj.clone()), 30);
        assert!(!cache.demanded(&uid, false));
        reconcile(&app, &agent, None, true).await?;
        assert_eq!(obj.uid(), api.get(&key).await?.uid());

        objects
            .lock()
            .await
            .get_mut(&format!("wakedemands/{key}"))
            .unwrap()["metadata"]["resourceVersion"] = "1".into();
        let holder = Holder {
            api: api.clone(),
            uid: uid.clone(),
            id: "session".into(),
            idle: 30,
        };
        holder.write(Change::Acquire).await?;
        apply(&cache, Event::Restarted(vec![api.get(&key).await?]), 30);
        assert!(cache.demanded(&uid, true));
        holder.write(Change::Release).await?;
        apply(&cache, Event::Applied(api.get(&key).await?), 30);
        assert!(cache.demanded(&uid, false));
        assert!(!cache.demanded(&uid, true));

        let mut replacement = agent.clone();
        replacement.metadata.uid = Some(uuid::Uuid::new_v4().to_string());
        replacement.spec.services = vec!["app".into()];
        reconcile(&app, &replacement, None, true).await?;
        let new_obj = api.get(&name(&replacement.id())).await?;
        assert!(!cache.demanded(&replacement.id(), false));
        // Keep the serving revision enrolled while the next definition has no services.
        let launch = crate::revision::Launch::resolve(&agent)?;
        let revision = crate::revision::AgentRevision::new(
            "pinned",
            crate::revision::AgentRevisionSpec {
                agent_uid: uid.clone(),
                agent_generation: None,
                number: 1,
                digest: launch.digest()?,
                configuration: launch,
            },
        );
        agent.spec.services.clear();
        reconcile(&app, &agent, Some(&revision), true).await?;
        assert!(api.get_opt(&key).await?.is_some());
        reconcile(&app, &agent, None, true).await?;
        assert!(api.get_opt(&key).await?.is_none());
        assert!(holder.write(Change::Renew).await.is_err());
        // A lost deletion is repaired by the replacement list.
        apply(&cache, Event::Restarted(vec![new_obj.clone()]), 30);
        assert!(!cache.enrolled(&uid));
        assert!(cache.enrolled(&replacement.id()));
        replacement.spec.suspended = true;
        reconcile(&app, &replacement, None, true).await?;
        assert!(api.get_opt(&new_obj.name_any()).await?.is_none());
        apply(&cache, Event::Deleted(new_obj), 30);
        assert!(cache.uids().is_empty());
        Ok(())
    }
}

#[cfg(test)]
#[test]
#[ignore = "synthetic WakeDemand replacement list timing"]
fn demand_relist_cost() {
    for count in [100, 1_000, 10_000] {
        let mut agent: Agent =
            serde_yaml::from_str(include_str!("../../deploy/shepherd.yaml")).unwrap();
        let mut list = Vec::new();
        for i in 1..=count {
            let uid = uuid::Uuid::from_u128(i).to_string();
            agent.metadata.uid = Some(uid.clone());
            let mut obj = WakeDemand::new(
                &name(&uid),
                WakeDemandSpec {
                    agent_uid: uid,
                    idle_seconds: None,
                },
            );
            obj.metadata.owner_references = Some(vec![agent.controller_owner_ref(&()).unwrap()]);
            if i <= 10 {
                obj.status = Some(Record {
                    holders: std::collections::BTreeMap::from([("session".into(), now() + 60)]),
                    idle: 0,
                });
            }
            list.push(obj);
        }
        let cache = Leases::default();
        assert_eq!(
            apply(&cache, Event::Restarted(list.clone()), 30).len(),
            count as usize
        );
        let removed = list.pop().unwrap().spec.agent_uid;
        let body = serde_json::to_vec(&list).unwrap();
        drop(list);
        let start = std::time::Instant::now();
        let list = serde_json::from_slice(&body).unwrap();
        let decoded = start.elapsed();
        let changed = apply(&cache, Event::Restarted(list), 30);
        assert_eq!(changed, std::collections::HashSet::from([removed]));
        eprintln!(
            "records={count} active=10 bytes={} decode_ms={} total_ms={} dirty={}",
            body.len(),
            decoded.as_millis(),
            start.elapsed().as_millis(),
            changed.len()
        );
    }
}
