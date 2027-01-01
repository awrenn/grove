//! The authenticated stream owns live rows. A history page is a separate,
//! explicitly requested overlay that cannot outlive a stream reset.
use super::*;
use crate::fleet_view::{Change, Item};
use serde::Deserialize;

#[derive(Default, Deserialize)]
pub struct History {
    runs: Vec<Item>,
    #[serde(rename = "continue")]
    next: Option<String>,
}
pub enum PageData {
    Snapshot(Fleet),
    History(History),
}
impl PageData {
    pub fn load(ctx: &str, ns: &str, enrolled: bool, cursor: Option<&str>) -> Result<Self> {
        if !enrolled {
            ensure!(!Fleet::enrolled()?, "Device identity changed, reopen Grove");
            return Fleet::load_page(ctx, ns, cursor).map(Self::Snapshot);
        }
        let cursor = cursor.ok_or_else(|| anyhow::anyhow!("Missing history cursor"))?;
        let reply = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let pods = crate::events::operator_connection(ctx, ns).await?;
                crate::chat::identity_rpc(
                    &pods,
                    serde_json::json!({"identity":"agent","action":"history","cursor":cursor}),
                )
                .await
            })?;
        Ok(Self::History(serde_json::from_value(reply)?))
    }
}
use std::collections::BTreeSet;

// Indices refer to immutable names and UIDs, never vector positions. Inserts
// may shift displayed rows, but ordinary updates only parse the changed item.
#[derive(Default)]
pub struct Live {
    agents: HashMap<String, (String, Option<i64>)>,
    runs: HashMap<String, Run>,
    schedules: HashMap<String, (String, String)>,
    active: HashMap<String, usize>,
    deadlines: BTreeSet<(i64, String)>,
    archived: HashSet<String>,
    pub generation: u64,
}
fn text(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}
impl Live {
    pub fn reset(&mut self, f: &mut Fleet) {
        *self = Self {
            generation: self.generation + 1,
            ..Default::default()
        };
        *f = Fleet::default();
    }
    fn activity(&self, f: &mut Fleet, uid: &str, now: i64) {
        let Some((name, deadline)) = self.agents.get(uid) else {
            return;
        };
        if let Ok(i) = f.agents.binary_search_by(|a| a.name.cmp(name)) {
            let a = &mut f.agents[i];
            a.inactive = a.state != "Deleting"
                && deadline.is_some_and(|d| d <= now)
                && !self.active.contains_key(uid);
        }
    }
    pub fn tick(&mut self, f: &mut Fleet, now: i64) -> bool {
        let mut changed = false;
        while self.deadlines.first().is_some_and(|(d, _)| *d <= now) {
            let (_, id) = self.deadlines.pop_first().unwrap();
            self.activity(f, &id, now);
            changed = true;
        }
        changed
    }
    fn remove_run(&mut self, f: &mut Fleet, uid: &str, now: i64) {
        let Some(old) = self.runs.remove(uid) else {
            return;
        };
        if let Ok(i) = f.runs.binary_search_by(|r| r.order(&old)) {
            f.runs.remove(i);
        }
        if old.active() {
            let n = self.active.get_mut(&old.agent).unwrap();
            *n -= 1;
            if *n == 0 {
                self.active.remove(&old.agent);
                self.activity(f, &old.agent, now);
            }
        }
    }
    fn remove_schedule(&mut self, f: &mut Fleet, uid: &str) {
        if let Some((agent, label)) = self.schedules.remove(uid)
            && let Some(labels) = f.schedules.get_mut(&agent)
        {
            if let Ok(i) = labels.binary_search(&label) {
                labels.remove(i);
            }
            if labels.is_empty() {
                f.schedules.remove(&agent);
            }
        }
    }
    pub fn history(&mut self, f: &mut Fleet, page: History, now: i64) {
        for uid in std::mem::take(&mut self.archived) {
            self.remove_run(f, &uid, now);
        }
        f.next = page.next.filter(|s| !s.is_empty());
        for row in page.runs {
            if !matches!(row, Item::Run { .. }) || self.runs.contains_key(row.uid()) {
                continue;
            }
            self.archived.insert(row.uid().into());
            self.upsert(f, row, now, false);
        }
    }
    pub fn apply(&mut self, f: &mut Fleet, change: Change, now: i64, snapshot: bool) {
        if snapshot {
            self.reset(f);
        }
        for uid in change.removed {
            if let Some((name, deadline)) = self.agents.remove(&uid) {
                if let Some(t) = deadline {
                    self.deadlines.remove(&(t, uid.clone()));
                }
                if let Ok(i) = f.agents.binary_search_by(|a| a.name.cmp(&name)) {
                    f.agents.remove(i);
                }
                // Discard any history response authorized before this change.
                self.generation += 1;
                let stale: Vec<_> = self
                    .archived
                    .iter()
                    .filter(|k| self.runs[*k].agent == uid)
                    .cloned()
                    .collect();
                for key in stale {
                    self.archived.remove(&key);
                    self.remove_run(f, &key, now);
                }
            } else if !self.archived.contains(&uid) {
                self.remove_run(f, &uid, now);
                self.remove_schedule(f, &uid);
            }
        }
        for item in change.updated {
            self.archived.remove(item.uid());
            self.upsert(f, item, now, snapshot);
        }
        if snapshot {
            f.agents.sort_by(|a, b| a.name.cmp(&b.name));
            f.runs.sort_by(Run::order);
            for a in &mut f.agents {
                a.inactive &= !self.active.contains_key(&a.uid);
            }
        }
    }
    fn upsert(&mut self, f: &mut Fleet, row: Item, now: i64, snapshot: bool) {
        match row {
            Item::Agent {
                uid,
                name,
                owner,
                state,
                profiles,
                runtime,
                created,
                last_run,
                appearance,
                doodles,
            } => {
                let deadline = created.map(|t| t.max(last_run.unwrap_or(t)).saturating_add(1800));
                let name = text(&name);
                if let Some((_, Some(t))) =
                    self.agents.insert(uid.clone(), (name.clone(), deadline))
                {
                    self.deadlines.remove(&(t, uid.clone()));
                }
                if let Some(d) = deadline.filter(|d| *d > now) {
                    self.deadlines.insert((d, uid.clone()));
                }
                let inactive = state != "Deleting"
                    && deadline.is_some_and(|d| d <= now)
                    && !self.active.contains_key(&uid);
                let agent = Agent {
                    uid,
                    name,
                    owner: text(owner.as_deref().unwrap_or_default()),
                    state: text(&state),
                    profiles: text(&profiles.join(" + ")),
                    runtime: text(&runtime),
                    inactive,
                    appearance: appearance
                        .and_then(|a| serde_json::from_str(&a).ok())
                        .unwrap_or_default(),
                    doodles,
                };
                if snapshot {
                    f.agents.push(agent);
                } else {
                    match f.agents.binary_search_by(|v| v.name.cmp(&agent.name)) {
                        Ok(i) => f.agents[i] = agent,
                        Err(i) => f.agents.insert(i, agent),
                    }
                }
            }
            Item::Schedule {
                uid,
                agent,
                cron,
                timezone,
                paused,
            } => {
                self.remove_schedule(f, &uid);
                let label = format!(
                    "{}  {}{}",
                    text(&cron),
                    text(&timezone),
                    if paused { " (paused)" } else { "" }
                );
                let labels = f.schedules.entry(agent.clone()).or_default();
                let pos = labels.partition_point(|v| v < &label);
                labels.insert(pos, label.clone());
                self.schedules.insert(uid, (agent, label));
            }
            Item::Run {
                uid,
                name,
                agent,
                phase,
                activity,
                started,
            } => {
                self.remove_run(f, &uid, now);
                let run = Run {
                    uid: uid.clone(),
                    name: text(&name),
                    agent,
                    phase: text(&phase),
                    activity,
                    started: text(&started),
                };
                if run.active() {
                    *self.active.entry(run.agent.clone()).or_default() += 1;
                    if !snapshot {
                        self.activity(f, &run.agent, now);
                    }
                }
                let pos = if snapshot {
                    f.runs.len()
                } else {
                    f.runs.partition_point(|r| r.order(&run).is_lt())
                };
                f.runs.insert(pos, run.clone());
                self.runs.insert(uid, run);
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn run(uid: &str) -> Item {
        Item::Run {
            uid: uid.into(),
            name: "job".into(),
            phase: "Running".into(),
            activity: None,
            started: "2026-01-01".into(),
            agent: "a".into(),
        }
    }
    fn agent() -> Item {
        Item::Agent {
            uid: "a".into(),
            name: "worker".into(),
            owner: None,
            state: "Ready".into(),
            profiles: vec![],
            runtime: "OnDemand".into(),
            created: Some(0),
            last_run: Some(100),
            appearance: None,
            doodles: Default::default(),
        }
    }
    #[test]
    fn activity_deltas_replace_the_same_running_row() {
        let mut live = Live::default();
        let mut f = Fleet::default();
        for (i, state) in ["Idle", "Busy", "Idle"].into_iter().enumerate() {
            let mut row = run("resident");
            if let Item::Run { activity, .. } = &mut row {
                *activity = Some(state.into());
            }
            live.apply(
                &mut f,
                Change {
                    updated: vec![agent(), row],
                    removed: vec![],
                },
                100,
                i == 0,
            );
            assert_eq!(f.runs.len(), 1);
            assert_eq!(f.runs[0].activity.as_deref(), Some(state));
        }
    }
    #[test]
    fn time_and_deltas_update_without_reads_and_reset_discards_history() {
        let mut live = Live::default();
        let mut f = Fleet::default();
        let change = |updated| Change {
            updated,
            removed: vec![],
        };
        live.apply(&mut f, change(vec![agent()]), 1899, true);
        assert!(!f.agent("a").unwrap().sleeping());
        assert!(live.tick(&mut f, 1900));
        assert!(f.agent("a").unwrap().sleeping());
        live.apply(&mut f, change(vec![run("r")]), 1901, false);
        live.history(
            &mut f,
            History {
                runs: vec![run("r")],
                next: Some("cursor".into()),
            },
            1901,
        );
        assert_eq!(f.runs.len(), 1);
        assert!(!f.agent("a").unwrap().sleeping());
        let generation = live.generation;
        live.apply(
            &mut f,
            Change {
                updated: vec![],
                removed: vec!["a".into(), "r".into()],
            },
            1902,
            false,
        );
        assert_ne!(generation, live.generation);
        assert!(f.runs.is_empty());
        live.apply(&mut f, change(vec![]), 2000, true);
        assert!(f.next.is_none() && f.agents.is_empty());
    }
    #[test]
    fn update_preserves_idle_neighbor_rows() {
        let mut live = Live::default();
        let mut f = Fleet::default();
        let mut rows = vec![];
        for i in 0..1000 {
            let mut row = agent();
            if let Item::Agent { uid, name, .. } = &mut row {
                *uid = format!("a{i}");
                *name = format!("worker-{i}");
            }
            rows.push(row);
        }
        rows.push(agent());
        live.apply(
            &mut f,
            Change {
                updated: rows,
                removed: vec![],
            },
            2000,
            true,
        );
        let address = f.agent("a77").unwrap().name.as_ptr();
        live.apply(
            &mut f,
            Change {
                updated: vec![run("r")],
                removed: vec![],
            },
            2001,
            false,
        );
        assert_eq!(address, f.agent("a77").unwrap().name.as_ptr());
        assert!(f.agent("a77").unwrap().sleeping());
        assert!(!f.agent("a").unwrap().sleeping());
        live.apply(
            &mut f,
            Change {
                updated: vec![],
                removed: vec!["r".into()],
            },
            2002,
            false,
        );
        assert!(f.agent("a").unwrap().sleeping());
    }
}
