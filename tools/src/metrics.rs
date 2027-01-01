use super::*;
use std::sync::Mutex as Lock;
use std::time::Instant;

pub struct Metrics {
    generation: String,
    calls: Lock<BTreeMap<(String, String), (u64, f64)>>,
    active: Lock<BTreeMap<String, u64>>,
}
impl Default for Metrics {
    fn default() -> Self {
        Self {
            generation: uuid::Uuid::new_v4().simple().to_string(),
            calls: Default::default(),
            active: Default::default(),
        }
    }
}
pub struct Timer<'a> {
    stats: &'a Metrics,
    name: String,
    started: Instant,
    pub outcome: &'static str,
}
impl Metrics {
    pub fn start(&self, name: &str) -> Timer<'_> {
        *self.active.lock().unwrap().entry(name.into()).or_default() += 1;
        Timer {
            stats: self,
            name: name.into(),
            started: Instant::now(),
            outcome: "error",
        }
    }
}
impl Drop for Timer<'_> {
    fn drop(&mut self) {
        *self
            .stats
            .active
            .lock()
            .unwrap()
            .get_mut(&self.name)
            .unwrap() -= 1;
        let mut calls = self.stats.calls.lock().unwrap();
        let entry = calls
            .entry((self.name.clone(), self.outcome.into()))
            .or_default();
        entry.0 += 1;
        entry.1 += self.started.elapsed().as_secs_f64();
    }
}
pub async fn statistics(
    axum::Extension(log): axum::Extension<Option<audit::Audit>>,
    State(s): State<Arc<Tools>>,
    h: HeaderMap,
) -> Response {
    if !valid(&s, &h) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let calls = s
        .metrics
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|((name, outcome), (n, secs))| json!([name, outcome, n, secs]))
        .collect::<Vec<_>>();
    let active = s
        .metrics
        .active
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, n)| **n > 0)
        .map(|(name, n)| json!([name, n]))
        .collect::<Vec<_>>();
    Json(json!({"audit":log.as_ref().map(audit::Audit::statistics),"generation":s.metrics.generation,"calls":calls,"active":active})).into_response()
}
