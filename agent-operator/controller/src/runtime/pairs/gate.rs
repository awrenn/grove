//! Serialize exact resource names, including peer names that share a UUID prefix.
//! Lock order: lifecycle, workload, tools, capacity. Only start and cleanup
//! take the lifecycle key.
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard, Semaphore};

/// Hold both keys through cleanup and bootstrap admission. Once the attempt is
/// committed, the run bootstrap can verify the live owner while OpenShell
/// finishes starting it. Another start or cleanup must still wait.
#[must_use]
pub(in crate::runtime) struct Workload {
    lifecycle: OwnedMutexGuard<()>,
    mutation: OwnedMutexGuard<()>,
}

impl Workload {
    pub(in crate::runtime) fn allow_peer(self) -> OwnedMutexGuard<()> {
        drop(self.mutation);
        self.lifecycle
    }
}

pub(crate) struct Pairs {
    pub(crate) stats: crate::runtime::statistics::Statistics,
    #[cfg(test)]
    pub(super) limit: usize,
    keys: Mutex<HashMap<String, Weak<AsyncMutex<()>>>>,
    pub(in crate::runtime) slots: Semaphore,
}

impl Pairs {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            stats: Default::default(),
            #[cfg(test)]
            limit,
            keys: Mutex::new(HashMap::new()),
            slots: Semaphore::new(limit),
        }
    }
    pub(in crate::runtime) async fn workload(&self, name: &str) -> Workload {
        // A slash cannot occur in an OpenShell sandbox name.
        let lifecycle = self.lock(&format!("lifecycle/{name}")).await;
        let mutation = self.lock(name).await;
        Workload {
            lifecycle,
            mutation,
        }
    }

    // Fence cleanup once for the whole mutation. Each peer takes its own
    // name and capacity permit. Always drain both, even on a partial failure.
    pub(super) async fn with_peers<E>(
        &self,
        owner: &str,
        framework: impl std::future::Future<Output = Result<(), E>>,
        personal: Option<impl std::future::Future<Output = Result<(), E>>>,
    ) -> Result<(), E> {
        let _owner = self.lock(owner).await;
        if let Some(personal) = personal {
            let (a, b) = tokio::join!(framework, personal);
            a.and(b)
        } else {
            framework.await
        }
    }

    pub(in crate::runtime) async fn lock(&self, name: &str) -> OwnedMutexGuard<()> {
        let key = {
            let mut map = self.keys.lock().unwrap();
            if let Some(key) = map.get(name).and_then(Weak::upgrade) {
                key
            } else {
                // Bound dead entries even if a waiting future was cancelled.
                if map.len() >= map.capacity() {
                    map.retain(|_, key| key.strong_count() != 0);
                }
                let key = Arc::new(AsyncMutex::new(()));
                map.insert(name.to_owned(), Arc::downgrade(&key));
                key
            }
        };
        key.lock_owned().await
    }
}
impl Default for Pairs {
    fn default() -> Self {
        Self::new(4)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;
    #[tokio::test]
    async fn sibling_launches_overlap_and_cleanup_waits_for_both() {
        let gate = Pairs::new(2);
        let (fail, failed) = tokio::sync::oneshot::channel();
        let (finish, finished) = tokio::sync::oneshot::channel();
        let launch = gate.with_peers(
            "t-one",
            async {
                let _peer = gate.lock("md-one").await;
                let _slot = gate.slots.acquire().await.unwrap();
                failed.await.unwrap();
                Err("failed")
            },
            Some(async {
                let _peer = gate.lock("ms-one").await;
                let _slot = gate.slots.acquire().await.unwrap();
                finished.await.unwrap();
                Ok(())
            }),
        );
        tokio::pin!(launch);
        assert!(futures_util::poll!(&mut launch).is_pending());
        assert_eq!(gate.slots.available_permits(), 0);
        assert!(gate.lock("md-one").now_or_never().is_none());
        assert!(gate.lock("ms-one").now_or_never().is_none());
        let cleanup = gate.workload("t-one");
        tokio::pin!(cleanup);
        assert!(futures_util::poll!(&mut cleanup).is_pending());
        fail.send(()).unwrap();
        assert!(futures_util::poll!(&mut launch).is_pending());
        assert_eq!(gate.slots.available_permits(), 1);
        assert!(futures_util::poll!(&mut cleanup).is_pending());
        assert!(gate.workload("t-other").now_or_never().is_some());
        finish.send(()).unwrap();
        assert_eq!(launch.await, Err("failed"));
        assert!(cleanup.now_or_never().is_some());
        assert_eq!(gate.slots.available_permits(), 2);
    }

    #[tokio::test]
    async fn admitted_create_allows_tools_but_fences_cleanup_and_replacement() {
        let gate = Pairs::new(2);
        let owner = gate.workload("t-one").await;
        let slot = gate.slots.acquire().await.unwrap();
        let tools = gate.lock("t-one");
        let cleanup = gate.workload("t-one");
        tokio::pin!(tools, cleanup);
        assert!(futures_util::poll!(&mut tools).is_pending());
        assert!(futures_util::poll!(&mut cleanup).is_pending());

        let creating = owner.allow_peer();
        let tools = tools
            .now_or_never()
            .expect("peer must overlap owner startup");
        let peer = gate.lock("md-one").await;
        let peer_slot = gate.slots.try_acquire().unwrap();
        assert!(gate.slots.try_acquire().is_err());
        assert!(futures_util::poll!(&mut cleanup).is_pending());
        assert!(gate.workload("t-one").now_or_never().is_none());
        assert!(gate.workload("t-other").now_or_never().is_some());
        drop((slot, creating));
        assert!(futures_util::poll!(&mut cleanup).is_pending());
        drop((peer_slot, peer, tools));
        let cleaning = cleanup
            .now_or_never()
            .expect("cleanup follows both creates");
        assert!(gate.lock("t-one").now_or_never().is_none());
        drop(cleaning);
        assert!(gate.workload("t-one").now_or_never().is_some());
    }

    #[tokio::test]
    async fn unrelated_work_proceeds_while_cleanup_waits_for_creation() {
        let gate = Pairs::new(2);
        let owner = gate.lock("t-one").await;
        let tools = gate.lock("m-0000000000000001").await;
        let slot = gate.slots.acquire().await.unwrap();
        let cleanup = gate.lock("t-one");
        tokio::pin!(cleanup);
        assert!(futures_util::poll!(&mut cleanup).is_pending());
        assert!(gate.lock("m-0000000000000001").now_or_never().is_none());
        let _other = gate.lock("t-two").now_or_never().unwrap();
        let _second = gate.slots.try_acquire().unwrap();
        assert!(gate.slots.try_acquire().is_err());
        drop((slot, tools, owner));
        let _cleanup = cleanup.await;
        assert!(gate.slots.try_acquire().is_ok());
    }

    #[tokio::test]
    async fn colliding_peer_names_serialize_and_cancelled_waiters_release_keys() {
        let gate = Pairs::default();
        let owner = uuid::Uuid::new_v4();
        let replacement = uuid::Uuid::from_u128(owner.as_u128() ^ 1);
        let key = super::super::name(owner);
        let _active = gate.lock(&key).await;
        for i in 0..200 {
            assert!(gate
                .lock(&super::super::name(replacement))
                .now_or_never()
                .is_none());
            drop(gate.lock(&format!("t-{i}")).await);
        }
        assert!(gate.keys.lock().unwrap().len() <= 64);
    }

    #[tokio::test]
    #[ignore = "synthetic sandbox mutation contention"]
    async fn stress_pair_gate() {
        use std::collections::HashSet;
        use std::time::{Duration, Instant};
        for count in [4, 32, 256, 1024] {
            let gate = Arc::new(Pairs::default());
            let active = Arc::new(Mutex::new((HashSet::new(), HashSet::new(), 0usize)));
            let mut tasks = tokio::task::JoinSet::new();
            let start = Instant::now();
            for i in 0..count {
                let gate = gate.clone();
                let active = active.clone();
                // Replacement shares the owner, cleanup shares the physical peer.
                let owner = i % (count / 2);
                let peer = if i < count / 2 {
                    i
                } else {
                    (i + 1) % (count / 2)
                };
                tasks.spawn(async move {
                    let _owner = gate.lock(&format!("t-{owner}")).await;
                    let _peer = gate.lock(&format!("m-{peer}")).await;
                    let _slot = gate.slots.acquire().await.unwrap();
                    let waited = start.elapsed().as_micros();
                    {
                        let mut state = active.lock().unwrap();
                        assert!(state.0.insert(owner));
                        assert!(state.1.insert(peer));
                        state.2 = state.2.max(state.0.len());
                        assert!(state.2 <= gate.limit);
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    let mut state = active.lock().unwrap();
                    assert!(state.0.remove(&owner));
                    assert!(state.1.remove(&peer));
                    waited
                });
            }
            let mut waits = Vec::new();
            tokio::time::timeout(Duration::from_secs(20), async {
                while let Some(t) = tasks.join_next().await {
                    waits.push(t.unwrap());
                }
            })
            .await
            .expect("gate stalled");
            waits.sort_unstable();
            assert_eq!(waits.len(), count);
            assert_eq!(gate.slots.available_permits(), gate.limit);
            let state = active.lock().unwrap();
            assert!(state.0.is_empty() && state.1.is_empty());
            println!(
                "GATE tasks={count} peak={} p50_us={} p95_us={} p99_us={}",
                state.2,
                waits[count / 2],
                waits[(count * 95).div_ceil(100) - 1],
                waits[(count * 99).div_ceil(100) - 1]
            );
        }
    }
}
