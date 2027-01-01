//! Bounded Prometheus series. A peer cannot invent agent, tool or outcome labels.
use super::*;
use k8s_openapi::api::core::v1::ConfigMap;
use std::sync::Mutex;
type Samples = BTreeMap<String, f64>;
use futures_util::StreamExt;
use kube::Client;
use plan::field;
use std::collections::BTreeMap;

#[derive(Default)]
pub(crate) struct Statistics {
    active: Mutex<BTreeMap<String, (String, String)>>,
    body: Mutex<String>,
}
impl Statistics {
    pub(crate) fn append(&self, text: &mut String) {
        text.push_str(&self.body.lock().unwrap());
    }
    pub(super) fn remove(&self, run: &str) {
        let mut state = self.active.lock().unwrap();
        state.remove(run);
        state.remove(&format!("{run}/site"));
    }
    pub(super) fn register(&self, run: &str, row: &Value, cfg: &Value) -> Result<()> {
        if cfg["metrics"].is_null() {
            return Ok(());
        }
        let task = label(field(&row["labels"], "runtime.grove/task")?).to_owned();
        let mut state = self.active.lock().unwrap();
        state.insert(run.into(), (task.clone(), direct::endpoint(cfg, run)?));
        if direct::split(row) && cfg["additionalServer"]["inventory"] == true {
            state.insert(
                format!("{run}/site"),
                (task, direct::site_endpoint(cfg, run)?),
            );
        }
        Ok(())
    }
}
pub(super) fn label(id: &str) -> &str {
    if id.len() == 17 && id.starts_with('o') && id[1..].bytes().all(|b| b.is_ascii_hexdigit()) {
        "operator"
    } else if id.starts_with("ag-") {
        "managed-chat"
    } else if id.starts_with("standalone.") {
        "standalone-chat"
    } else {
        id
    }
}
fn add(m: &mut Samples, key: &str, labels: &str, value: f64) {
    if value.is_finite() {
        *m.entry(if labels.is_empty() {
            key.into()
        } else {
            format!("{key}{{{labels}}}")
        })
        .or_default() += value;
    }
}
fn allowed(cfg: &Value, list: &str, v: &str) -> bool {
    cfg["metrics"][list]
        .as_array()
        .is_some_and(|items| items.iter().any(|k| k == v))
}
// The peer is derived from the registered endpoint, never from a report.
fn audit_samples(
    value: &Value,
    peer: &str,
    totals: &mut Samples,
    gauges: &mut Samples,
) -> Result<()> {
    if value.is_null() {
        return Ok(());
    }
    for field in [
        "spool_bytes",
        "spool_files",
        "invalid_files",
        "dropped_events_total",
        "publish_failures_total",
        "delivered_batches_total",
        "flushes_total",
    ] {
        let n = value[field]
            .as_u64()
            .filter(|v| *v <= (1u64 << 53))
            .context("audit sample")?;
        if field.ends_with("_total") {
            totals.insert(format!("audit_{field}{{peer=\"{peer}\""), n as f64);
        } else {
            gauges.insert(format!("audit_{field}"), n as f64);
        }
    }
    Ok(())
}

async fn fetch(
    client: &reqwest::Client,
    target: &str,
    peer: &str,
    cfg: &Value,
) -> Result<(String, Samples, Samples, Samples)> {
    let request = client.get(format!("https://{target}:{}/statistics", direct::PORT));
    let mut res = request.send().await?;
    ensure!(res.status() == 200, "statistics");
    let mut bytes = Vec::new();
    while let Some(data) = res.chunk().await? {
        ensure!(bytes.len() + data.len() <= 32768, "statistics size");
        bytes.extend(data);
    }
    let v: Value = serde_json::from_slice(&bytes)?;
    let generation = field(&v, "generation")?;
    ensure!(
        generation.len() == 32 && generation.bytes().all(|b| b.is_ascii_hexdigit()),
        "generation"
    );
    let mut totals = Samples::new();
    let mut active = Samples::new();
    for call in v["calls"].as_array().context("calls")? {
        let (tool, outcome, count, seconds): (String, String, u64, f64) =
            serde_json::from_value(call.clone())?;
        ensure!(
            allowed(cfg, "tools", &tool)
                && allowed(cfg, "outcomes", &outcome)
                && count <= 1_000_000_000_000
                && (0.0..=1e12).contains(&seconds),
            "invalid call"
        );
        for (k, v) in [
            ("tool_calls_total", count as f64),
            ("tool_duration_seconds_total", seconds),
        ] {
            ensure!(
                totals
                    .insert(format!("{k}{{tool=\"{tool}\",outcome=\"{outcome}\""), v)
                    .is_none(),
                "duplicate call"
            );
        }
    }
    for row in v["active"].as_array().context("active")? {
        let (tool, n): (String, u64) = serde_json::from_value(row.clone())?;
        ensure!(
            allowed(cfg, "tools", &tool) && n <= 10000 && active.insert(tool, n as f64).is_none(),
            "invalid active"
        );
    }
    let mut gauges = Samples::new();
    audit_samples(&v["audit"], peer, &mut totals, &mut gauges)?;
    Ok((generation.into(), totals, active, gauges))
}
fn history(agent: &str, cm: ConfigMap, scheduled: bool, now: f64) -> Result<Samples> {
    let mut m = Samples::new();
    let mut groups = BTreeMap::<String, Vec<(f64, Value)>>::new();
    let mut last = cm
        .metadata
        .creation_timestamp
        .context("created")?
        .0
        .timestamp() as f64;
    for raw in cm.data.unwrap_or_default().values() {
        let v: Value = serde_json::from_str(raw)?;
        let trigger = field(&v, "trigger")?;
        ensure!(matches!(trigger, "manual" | "cron"), "trigger");
        let mode = if v["preview"] == true {
            "preview"
        } else {
            "live"
        };
        let start = chrono::DateTime::parse_from_rfc3339(field(&v, "started")?)?.timestamp_millis()
            as f64
            / 1000.;
        if trigger == "cron" && mode == "live" {
            last = last.max(start);
        }
        groups
            .entry(format!(
                "agent=\"{agent}\",trigger=\"{trigger}\",mode=\"{mode}\""
            ))
            .or_default()
            .push((start, v));
    }
    for (l, mut group) in groups {
        group.sort_by(|a, b| b.0.total_cmp(&a.0));
        add(&mut m, "run_last_start_timestamp_seconds", &l, group[0].0);
        let mut oldest = 0.0_f64;
        let mut success = 0.0_f64;
        let mut finished = false;
        for s in ["running", "completed", "failed", "unfinished"] {
            add(&mut m, "history_runs", &format!("{l},status=\"{s}\""), 0.);
        }
        for (start, v) in group {
            let mut status = field(&v, "status")?;
            if status == "running" {
                if v["operator"] != true && now - start > 1350. {
                    status = "unfinished"
                } else {
                    oldest = oldest.max(now - start)
                }
            } else {
                ensure!(matches!(status, "completed" | "failed"), "status");
                let d = v["seconds"].as_f64().context("duration")?;
                ensure!(d >= 0., "negative duration");
                if status == "completed" {
                    success = success.max(start + d)
                } else {
                    let stage = v["stage"]
                        .as_str()
                        .filter(|s| {
                            matches!(
                                *s,
                                "gateway"
                                    | "sandbox"
                                    | "receipt"
                                    | "turn"
                                    | "evidence"
                                    | "finished"
                            )
                        })
                        .unwrap_or("unknown");
                    add(
                        &mut m,
                        "history_failures",
                        &format!("{l},stage=\"{stage}\""),
                        1.,
                    );
                }
                if !finished {
                    add(&mut m, "run_last_duration_seconds", &l, d);
                    add(&mut m, "run_last_failed", &l, f64::from(status == "failed"));
                    finished = true;
                }
            }
            add(
                &mut m,
                "history_runs",
                &format!("{l},status=\"{status}\""),
                1.,
            );
        }
        if success > 0. {
            add(&mut m, "run_last_success_timestamp_seconds", &l, success)
        }
        add(&mut m, "run_oldest_active_seconds", &l, oldest);
    }
    if scheduled {
        add(
            &mut m,
            "schedule_age_seconds",
            &format!("agent=\"{agent}\""),
            (now - last).max(0.),
        )
    }
    Ok(m)
}
pub(crate) async fn collect(client: Client, cfg: Value, stats: &Statistics) -> Result<()> {
    if cfg["metrics"].is_null() {
        return std::future::pending().await;
    }
    let mut builder = reqwest::Client::builder();
    if !cfg["directMcpDomain"].is_null() {
        builder = builder.add_root_certificate(reqwest::Certificate::from_pem(&std::fs::read(
            "/application/ca.crt",
        )?)?);
    }
    let http = builder
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_millis(1500))
        .build()?;
    let mut previous = BTreeMap::<String, (String, Samples)>::new();
    let mut counters = Samples::new();
    loop {
        let state = stats.active.lock().unwrap().clone();
        let mut m = Samples::new();
        previous.retain(|uid, _| state.contains_key(uid));
        let checks = futures_util::stream::iter(state.iter())
            .map(|(uid, (id, host))| {
                let peer = if uid.ends_with("/site") {
                    "site"
                } else {
                    "core"
                };
                let request = fetch(&http, host, peer, &cfg);
                async move { (uid, id, peer, request.await) }
            })
            .buffer_unordered(8);
        tokio::pin!(checks);
        while let Some((uid, agent, peer, res)) = checks.next().await {
            let l = format!("agent=\"{agent}\"");
            if !uid.ends_with("/site") {
                add(&mut m, "sandboxes_ready", &l, 1.);
                add(&mut m, "pairs_ready", &l, f64::from(res.is_ok()));
            }
            let l = format!("{l},mode=\"live\"");
            add(&mut m, "tool_collect_failed", &l, f64::from(res.is_err()));
            if let Ok((generation, totals, active, gauges)) = res {
                for (name, n) in gauges {
                    add(&mut m, &name, &format!("{l},peer=\"{peer}\""), n);
                }
                for (k, value) in &totals {
                    let old = previous
                        .get(uid)
                        .filter(|(g, _)| *g == generation)
                        .and_then(|(_, t)| t.get(k))
                        .filter(|n| *n <= value)
                        .copied()
                        .unwrap_or_default();
                    *counters.entry(format!("{k},{l}}}")).or_default() += value - old;
                }
                previous.insert(uid.clone(), (generation, totals));
                for (tool, n) in active {
                    add(&mut m, "tool_active", &format!("{l},tool=\"{tool}\""), n)
                }
            }
        }
        m.extend(counters.clone());
        let api = Api::<ConfigMap>::default_namespaced(client.clone());
        for (agent, spec) in cfg["tasks"].as_object().into_iter().flatten() {
            let res = async {
                history(
                    agent,
                    api.get(&format!("task-{agent}-history")).await?,
                    spec["scheduled"] == true,
                    chrono::Utc::now().timestamp() as f64,
                )
            }
            .await;
            add(
                &mut m,
                "history_read_success",
                &format!("agent=\"{agent}\""),
                f64::from(res.is_ok()),
            );
            if let Ok(rows) = res {
                m.extend(rows)
            }
        }
        add(
            &mut m,
            "collection_timestamp_seconds",
            "",
            chrono::Utc::now().timestamp() as f64,
        );
        let mut out = String::new();
        let mut prev = "";
        for (k, v) in &m {
            let name = k.split('{').next().unwrap();
            if name != prev {
                let kind = if name.ends_with("_total") {
                    "counter"
                } else {
                    "gauge"
                };
                out.push_str(&format!("# TYPE agent_{name} {kind}\n"));
                prev = name;
            }
            out.push_str(&format!("agent_{k} {v}\n"));
        }
        *stats.body.lock().unwrap() = out;
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn audit_series_use_only_fixed_keys_and_registered_peer() -> Result<()> {
        let mut counters = Samples::new();
        let mut gauges = Samples::new();
        let mut report = serde_json::json!({
            "spool_bytes":103, "spool_files":2, "invalid_files":1,
            "dropped_events_total":4, "publish_failures_total":3,
            "delivered_batches_total":5, "flushes_total":8,
            "peer":"untrusted", "untrusted_total":10
        });
        audit_samples(&Value::Null, "site", &mut counters, &mut gauges)?;
        assert!(counters.is_empty() && gauges.is_empty());
        audit_samples(&report, "core", &mut counters, &mut gauges)?;
        assert_eq!(counters.len(), 4);
        assert_eq!(gauges.len(), 3);
        assert_eq!(gauges["audit_spool_bytes"], 103.);
        assert_eq!(counters["audit_publish_failures_total{peer=\"core\""], 3.);
        report["spool_bytes"] = serde_json::json!(-1);
        assert!(audit_samples(&report, "core", &mut counters, &mut gauges).is_err());
        Ok(())
    }
}
