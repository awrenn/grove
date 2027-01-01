//! Process-local metrics. Only initialization reads persisted state.
use agent_operator::store::{Activity, Store};
use prometheus::{
    Counter, Histogram, HistogramOpts, IntCounter, IntCounterVec, IntGauge, IntGaugeVec, Opts,
    Registry, TextEncoder,
};
use std::collections::HashSet;
use std::sync::Mutex;

fn register<T: prometheus::core::Collector + Clone + 'static>(
    registry: &Registry,
    collector: prometheus::Result<T>,
) -> T {
    let collector = collector.expect("static metric descriptor");
    registry
        .register(Box::new(collector.clone()))
        .expect("unique metric descriptor");
    collector
}

fn encode(registry: &Registry) -> prometheus::Result<String> {
    TextEncoder::new().encode_to_string(&registry.gather())
}

pub(crate) struct Reconciliation {
    registry: Registry,
    conflicts: IntCounter,
    errors: IntCounter,
    duplicate_archives: IntCounter,
}

impl Default for Reconciliation {
    fn default() -> Self {
        let registry = Registry::new();
        let retries = register(
            &registry,
            IntCounterVec::new(
                Opts::new(
                    "agent_operator_reconcile_retries_total",
                    "Reconciliation retries by cause.",
                ),
                &["reason"],
            ),
        );
        Self {
            conflicts: retries.with_label_values(&["conflict"]),
            errors: retries.with_label_values(&["error"]),
            duplicate_archives: register(
                &registry,
                IntCounter::new(
                    "agent_operator_duplicate_archives_total",
                    "Duplicate archives observed.",
                ),
            ),
            registry,
        }
    }
}

/// Kubernetes also uses HTTP 409 for AlreadyExists on create.
pub(crate) fn conflict(error: &kube::Error) -> bool {
    matches!(error, kube::Error::Api(response) if response.code == 409 && response.reason == "Conflict")
}

impl Reconciliation {
    pub(crate) fn archived(&self) {
        self.duplicate_archives.inc();
    }

    pub(crate) fn retry(&self, kind: &str, name: &str, uid: &str, error: &anyhow::Error) {
        let api = error.downcast_ref::<kube::Error>();
        let class = if api.is_some_and(conflict) {
            self.conflicts.inc();
            "conflict"
        } else {
            self.errors.inc();
            "error"
        };
        // API status bodies can contain submitted object contents.
        let detail = match api {
            Some(kube::Error::Api(response)) => {
                let context = error
                    .chain()
                    .take_while(|e| !e.is::<kube::Error>())
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(": ");
                format!("{context} HTTP {} {}", response.code, response.reason)
            }
            _ => format!("{error:#}"),
        };
        eprintln!(
            "reconcile {class} kind={kind} name={name} uid={uid} retry_seconds=2 detail={detail:?}"
        );
    }

    pub(crate) fn metrics(&self) -> prometheus::Result<String> {
        encode(&self.registry)
    }
}

pub(crate) struct Metrics {
    registry: Registry,
    pub acquisitions: IntCounter,
    pub wait: Counter,
    pub wait_latency: Histogram,
    pub hold_latency: Histogram,
}

impl Metrics {
    pub fn new(store: &mut Store) -> Self {
        let registry = Registry::new();
        let r = &registry;
        let states = |name, help| register(r, IntGaugeVec::new(Opts::new(name, help), &["state"]));
        let runs = states("agent_operator_runs", "Runs by current state.");
        let deliveries = states("agent_operator_deliveries", "Deliveries by current state.");
        let events = register(
            r,
            IntCounterVec::new(
                Opts::new("agent_operator_events_total", "Committed run transitions."),
                &["state"],
            ),
        );
        // Publish a baseline before the first transition so increase() can see it.
        use agent_operator::lifecycle::Event::*;
        for event in [
            InfrastructureFailure,
            Rejected,
            Claim(true, true),
            ModelSucceeded,
            ModelFailed,
            ConfirmedLoss,
            Cancel,
            Cleaned,
        ] {
            events.with_label_values(&[&format!("{event:?}")]);
        }
        let waiting = register(
            r,
            IntGauge::new("agent_operator_queue_depth", "Queued runs."),
        );
        let rejected = register(
            r,
            IntCounter::new(
                "agent_operator_queue_rejections_total",
                "Newly rejected runs.",
            ),
        );
        let unread = register(
            r,
            IntGauge::new("agent_operator_unread", "Messages without receipts."),
        );
        let c = store.connection();
        // Recovery runs once, before sharing the store. Counters start at zero.
        let recovered = register(
            r,
            IntGauge::new(
                "agent_operator_gauge_recovery_success",
                "Whether all state gauges were restored at startup.",
            ),
        );
        let restore = || -> rusqlite::Result<HashSet<String>> {
            waiting.set(c.query_row("SELECT count(*) FROM waiting", [], |r| r.get(0))?);
            unread.set(c.query_row(
                "SELECT (SELECT count(*) FROM messages)-(SELECT count(*) FROM receipts)",
                [],
                |r| r.get(0),
            )?);
            for (sql, gauge, states) in [
                (
                    "SELECT phase,count(*) FROM runs GROUP BY phase",
                    &runs,
                    &[
                        "running",
                        "provisioning",
                        "saving",
                        "losing",
                        "failing",
                        "cancelling",
                        "succeeded",
                        "failed",
                        "cancelled",
                        "lost",
                    ][..],
                ),
                (
                    "SELECT phase,count(*) FROM deliveries GROUP BY phase",
                    &deliveries,
                    &["running", "unknown", "succeeded", "failed"][..],
                ),
            ] {
                let mut stmt = c.prepare(sql)?;
                let mut rows = stmt.query([])?;
                while let Some(row) = rows.next()? {
                    let phase: String = row.get(0)?;
                    if states.contains(&phase.as_str()) {
                        gauge.with_label_values(&[&phase]).set(row.get(1)?);
                    }
                }
            }
            let mut stmt = c.prepare(
                "SELECT uid FROM runs INDEXED BY active_runs_by_uid
                 JOIN workloads ON run=uid
                 WHERE phase IN ('running','provisioning') AND phase='running' AND lost=1",
            )?;
            let rows = stmt.query_map([], |row| row.get(0))?;
            rows.collect()
        };
        let lost = match restore() {
            Ok(ids) => {
                recovered.set(1);
                ids
            }
            Err(e) => {
                eprintln!("operator metric recovery incomplete: {e}");
                HashSet::new()
            }
        };
        runs.with_label_values(&["running"]).sub(lost.len() as i64);
        runs.with_label_values(&["unknown"]).set(lost.len() as i64);
        let lost = Mutex::new(lost);
        store.on_activity(move |activity| {
            use Activity::*;
            match activity {
                Admitted => runs.with_label_values(&["provisioning"]).inc(),
                Transition(uid, from, to, event) => {
                    events.with_label_values(&[&format!("{event:?}")]).inc();
                    if from != to {
                        let was_lost = lost.lock().unwrap_or_else(|e| e.into_inner()).remove(uid);
                        runs.with_label_values(&[if was_lost { "unknown" } else { from }])
                            .dec();
                        runs.with_label_values(&[to]).inc();
                    }
                }
                WorkloadLost(uid, missing) => {
                    let mut ids = lost.lock().unwrap_or_else(|e| e.into_inner());
                    let changed = if missing {
                        ids.insert(uid.to_owned())
                    } else {
                        ids.remove(uid)
                    };
                    if changed {
                        let delta = if missing { 1 } else { -1 };
                        runs.with_label_values(&["running"]).sub(delta);
                        runs.with_label_values(&["unknown"]).add(delta);
                    }
                }
                Unread(delta) => unread.add(delta),
                Waiting(delta) => waiting.add(delta),
                Rejected => rejected.inc(),
                Delivery(from, to) => {
                    if let Some(from) = from {
                        deliveries.with_label_values(&[from]).dec();
                    }
                    deliveries.with_label_values(&[to]).inc();
                }
            }
        });
        let latency = |name, help| {
            register(
                r,
                Histogram::with_opts(
                    HistogramOpts::new(name, help)
                        .buckets(vec![0.00001, 0.0001, 0.001, 0.01, 0.1, 1., 10.]),
                ),
            )
        };
        Self {
            acquisitions: register(
                r,
                IntCounter::new(
                    "agent_operator_db_lock_acquisitions_total",
                    "Store lock acquisitions.",
                ),
            ),
            wait: register(
                r,
                Counter::new(
                    "agent_operator_db_lock_wait_seconds_total",
                    "Cumulative store lock wait.",
                ),
            ),
            wait_latency: latency(
                "agent_operator_db_lock_wait_seconds",
                "Seconds waiting for the store lock.",
            ),
            hold_latency: latency(
                "agent_operator_db_lock_hold_seconds",
                "Seconds holding the store lock.",
            ),
            registry,
        }
    }

    pub fn render(&self) -> prometheus::Result<String> {
        encode(&self.registry)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn already_exists_is_not_a_version_conflict() {
        let stats = Reconciliation::default();
        let error = kube::Error::Api(kube::core::ErrorResponse {
            code: 409,
            reason: "AlreadyExists".into(),
            message: "object exists".into(),
            status: "Failure".into(),
        });
        stats.retry(
            "AgentSchedule",
            "schedule",
            "uid",
            &anyhow::Error::from(error).context("create schedule"),
        );
        let text = stats.metrics().unwrap();
        assert!(text.contains("reason=\"error\"} 1\n"));
        assert!(text.contains("reason=\"conflict\"} 0\n"));
    }

    #[test]
    fn reopen_recovers_only_gauges() -> anyhow::Result<()> {
        use agent_operator::{
            lifecycle::Event,
            store::{Policy, Session},
        };
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("controller.db");
        {
            let mut db = crate::db::open(&path, "root")?;
            let metrics = Metrics::new(&mut db);
            db.connection().execute_batch(
                "CREATE TEMP TRIGGER fail_write AFTER INSERT ON messages BEGIN
                    SELECT RAISE(ABORT,'failed insert');
                END;",
            )?;
            assert!(db.human_send("human:test", "root", "failed").is_err());
            db.connection().execute_batch("DROP TRIGGER fail_write;")?;
            assert!(metrics.render()?.contains("agent_operator_unread 0\n"));
            db.admit(
                "job",
                Policy {
                    agent: "root",
                    caps: &[],
                    suspended: false,
                },
                8,
            )?;
            db.claim("job", true, true, |_| Ok(()))?;
            db.connection()
                .execute("INSERT INTO workloads(run,lost) VALUES('job',1)", [])?;
            db.record(Activity::WorkloadLost("job", true));
            db.record(Activity::WorkloadLost("job", true));
            let id = db.human_send("human:test", "root", "ok")?;
            let me = Session {
                agent: "root",
                run: "job",
            };
            db.read(me, id)?;
            db.read(me, id)?;
            db.human_send("human:test", "root", "pending")?;
            crate::queue::admit(&db, "root", "next", Some(1), true)?;
            crate::queue::admit(&db, "root", "extra", Some(1), true)?;
            let text = metrics.render()?;
            assert!(text.contains("agent_operator_queue_rejections_total 1\n"));
            assert!(text.contains("agent_operator_events_total{state=\"Claim(true, true)\"} 1\n"));
            assert!(text.contains("agent_operator_runs{state=\"unknown\"} 1\n"));
            assert!(text.contains("agent_operator_unread 1\n"));
        }
        let mut db = crate::db::open(&path, "root")?;
        let metrics = Metrics::new(&mut db);
        let text = metrics.render()?;
        for sample in [
            "queue_depth 1",
            "queue_rejections_total 0",
            "unread 1",
            "runs{state=\"unknown\"} 1",
            "runs{state=\"running\"} 0",
        ] {
            assert!(
                text.contains(&format!("agent_operator_{sample}\n")),
                "{text}"
            );
        }
        assert!(text.contains("agent_operator_events_total{state=\"Claim(true, true)\"} 0\n"));
        assert!(text.contains("agent_operator_gauge_recovery_success 1\n"));
        db.observe("job", Event::ConfirmedLoss)?;
        assert!(metrics
            .render()?
            .contains("agent_operator_runs{state=\"unknown\"} 0\n"));
        Ok(())
    }
}
