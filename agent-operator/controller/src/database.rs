//! Measure the serialization boundary shared by all operator SQLite callers.
use crate::telemetry::Metrics;
use agent_operator::store::Store;
use std::time::Instant;
use tokio::sync::{Mutex, MutexGuard};

// A Tokio mutex guard is Send by default. Keep the SQLite guard local so
// spawned tasks cannot suspend with the shared database locked.
pub(crate) struct StoreGuard<'a> {
    guard: MutexGuard<'a, Store>,
    _hold: prometheus::HistogramTimer,
    _local: std::marker::PhantomData<std::rc::Rc<()>>,
}
impl std::ops::Deref for StoreGuard<'_> {
    type Target = Store;
    fn deref(&self) -> &Store {
        &self.guard
    }
}
impl std::ops::DerefMut for StoreGuard<'_> {
    fn deref_mut(&mut self) -> &mut Store {
        &mut self.guard
    }
}

pub(crate) struct Database {
    pub agents: crate::locks::Keys,
    pub revisions: crate::locks::Keys,
    pub anonymous: crate::locks::Keys,
    store: Mutex<Store>,
    pub metrics: Metrics,
}
impl Database {
    pub fn new(mut store: Store) -> Self {
        Self {
            agents: Default::default(),
            revisions: Default::default(),
            anonymous: Default::default(),
            metrics: Metrics::new(&mut store),
            store: Mutex::new(store),
        }
    }
    pub async fn lock(&self) -> StoreGuard<'_> {
        let start = Instant::now();
        let guard = self.store.lock().await;
        let elapsed = start.elapsed().as_secs_f64();
        self.metrics.wait.inc_by(elapsed);
        self.metrics.wait_latency.observe(elapsed);
        self.metrics.acquisitions.inc();
        StoreGuard {
            guard,
            _hold: self.metrics.hold_latency.start_timer(),
            _local: std::marker::PhantomData,
        }
    }
    #[cfg(test)]
    pub fn try_lock(&self) -> Result<MutexGuard<'_, Store>, tokio::sync::TryLockError> {
        self.store.try_lock()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    #[tokio::test]
    async fn measures_contended_acquisitions() {
        let db = Database::new(Store::open(":memory:", "root").unwrap());
        let guard = db.lock().await;
        let next = db.lock();
        tokio::pin!(next);
        assert!(futures_util::poll!(&mut next).is_pending());
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        drop(guard);
        drop(next.await);
        assert!(db.metrics.wait.get() >= 0.001);
        assert!(db
            .metrics
            .render()
            .unwrap()
            .contains("agent_operator_db_lock_acquisitions_total 2\n"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "local synthetic SQLite throughput measurement"]
    async fn message_throughput() {
        for concurrency in [1, 8, 32] {
            let folder = tempfile::tempdir().unwrap();
            let db = Arc::new(Database::new(
                Store::open(folder.path().join("test.db"), "root").unwrap(),
            ));
            let mut tasks = tokio::task::JoinSet::new();
            let start = Instant::now();
            for caller in 0..concurrency {
                let db = db.clone();
                tasks.spawn(async move {
                    let mut latencies = vec![];
                    for n in (caller..1024).step_by(concurrency) {
                        let recipient = format!("agent-{}", n % 64);
                        let begin = Instant::now();
                        db.lock()
                            .await
                            .human_send("human:fixture", &recipient, "sample")
                            .unwrap();
                        latencies.push(begin.elapsed().as_micros());
                    }
                    latencies
                });
            }
            let mut latencies = vec![];
            while let Some(result) = tasks.join_next().await {
                latencies.extend(result.unwrap());
            }
            let elapsed = start.elapsed().as_secs_f64();
            latencies.sort_unstable();
            assert_eq!(latencies.len(), 1024);
            let wait = db.metrics.wait.get() * 1e9 / 1024.0 / 1000.0;
            let count: i64 = db
                .lock()
                .await
                .connection()
                .query_row("SELECT count(*) FROM messages", [], |r| r.get(0))
                .unwrap();
            assert_eq!(count, 1024);
            println!("writers={concurrency} commits/s={:.0} mean_lock_us={wait:.1} p50_us={} p95_us={} p99_us={}",1024.0/elapsed,latencies[512],latencies[972],latencies[1013]);
        }
    }
}

#[cfg(test)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "local SQLite mixed message and queue admission load"]
async fn mixed_contention() -> anyhow::Result<()> {
    use agent_operator::queue::Decision;
    use std::sync::Arc;
    for callers in [1, 4, 8, 16, 32] {
        let folder = tempfile::tempdir()?;
        let store = crate::db::open(folder.path().join("mixed.db"), "root")?;
        // Each target has a running owner, so each admission must reserve a queue slot.
        store.connection().execute("WITH RECURSIVE seq(n) AS (VALUES(0) UNION ALL SELECT n+1 FROM seq WHERE n<63)
            INSERT INTO runs(uid,agent,phase,hops) SELECT 'active-'||n,'agent-'||n,'running',0 FROM seq",[])?;
        let db = Arc::new(Database::new(store));
        let mut tasks = tokio::task::JoinSet::new();
        let start = Instant::now();
        for caller in 0..callers {
            let db = db.clone();
            tasks.spawn(async move {
                let mut times = vec![];
                for n in (caller..1024).step_by(callers) {
                    let agent = format!("agent-{}", n % 64);
                    let run = format!("run-{n}");
                    let begin = Instant::now();
                    db.lock()
                        .await
                        .human_send("human:fixture", &agent, "sample")?;
                    let queued = Instant::now();
                    {
                        let guard = db.lock().await;
                        assert_eq!(
                            crate::queue::admit(&guard, &agent, &run, Some(16), true)?,
                            Decision::Enqueue
                        );
                    }
                    times.push(((queued - begin).as_micros(), queued.elapsed().as_micros()));
                    if n % 16 == 0 {
                        db.metrics.render()?;
                    }
                }
                anyhow::Ok(times)
            });
        }
        let (mut messages, mut admissions) = (vec![], vec![]);
        while let Some(result) = tasks.join_next().await {
            for (m, a) in result?? {
                messages.push(m);
                admissions.push(a);
            }
        }
        let elapsed = start.elapsed();
        messages.sort_unstable();
        admissions.sort_unstable();
        let mean = db.metrics.wait.get() * 1e9 / db.metrics.acquisitions.get() as f64 / 1000.;
        let guard = db.lock().await;
        for (table, metric) in [("messages", "unread"), ("waiting", "queue_depth")] {
            let count: i64 = guard.connection().query_row(
                &format!("SELECT count(*) FROM {table}"),
                [],
                |r| r.get(0),
            )?;
            assert_eq!(count, 1024);
            assert!(db
                .metrics
                .render()?
                .contains(&format!("agent_operator_{metric} {count}\n")));
        }
        println!("callers={callers} writes/s={:.0} mean_lock_us={mean:.1} message_p95_us={} admission_p95_us={} message_p99_us={} admission_p99_us={}",2048./elapsed.as_secs_f64(),messages[972],admissions[972],messages[1013],admissions[1013]);
    }
    Ok(())
}
