#[path = "model_live.rs"]
mod live;
use anyhow::{Result, bail, ensure};
pub use live::{Live, PageData};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    process::Command,
};

#[derive(Default)]
pub struct Fleet {
    pub next: Option<String>,
    pub agents: Vec<Agent>,
    pub runs: Vec<Run>,
    pub schedules: HashMap<String, Vec<String>>,
}

pub struct Agent {
    pub appearance: Value,
    pub doodles: std::collections::BTreeMap<String, String>,
    pub uid: String,
    pub name: String,
    pub owner: String,
    pub state: String,
    pub profiles: String,
    pub runtime: String,
    pub inactive: bool,
}

impl Agent {
    pub fn retired(&self) -> bool {
        matches!(self.state.as_str(), "Retiring" | "Retired")
    }
    pub(crate) fn visible(&self, show_suspended: bool) -> bool {
        show_suspended || (self.state != "Suspended" && !self.retired())
    }

    pub fn sleeping(&self) -> bool {
        self.retired() || self.state == "Suspended" || self.inactive
    }
}

fn timestamp(value: &Value) -> Option<i64> {
    Some(
        chrono::DateTime::parse_from_rfc3339(value.as_str()?)
            .ok()?
            .timestamp(),
    )
}

#[derive(Clone)]
pub struct Run {
    pub uid: String,
    pub name: String,
    pub agent: String,
    pub phase: String,
    pub activity: Option<String>,
    pub started: String,
}

impl Run {
    fn order(&self, b: &Self) -> std::cmp::Ordering {
        b.active()
            .cmp(&self.active())
            .then(b.started.cmp(&self.started))
            .then(self.name.cmp(&b.name))
            .then(self.uid.cmp(&b.uid))
    }
    pub fn active(&self) -> bool {
        !matches!(
            self.phase.as_str(),
            "Succeeded" | "Cancelled" | "Failed" | "Lost" | "Rejected"
        )
    }
}

fn field(v: &Value, path: &str) -> String {
    v.pointer(path)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control())
        .collect()
}

impl Fleet {
    pub fn enrolled() -> Result<bool> {
        let dir = crate::chat::directory()?;
        Ok(dir.join("identity.json").try_exists()? || dir.join("session.json").try_exists()?)
    }
    pub fn connected(context: &str) -> Result<bool> {
        let enrolled = Self::enrolled()?;
        ensure!(
            enrolled || crate::network::endpoint(context).is_none(),
            "Gateway requires enrollment. Run grove identity init --username NAME"
        );
        Ok(enrolled)
    }
    pub fn resolve(context: &str, namespace: &str, name: &str) -> Result<String> {
        ensure!(
            !name.is_empty()
                && name.len() <= 253
                && name.bytes().all(|b| b.is_ascii_lowercase()
                    || b.is_ascii_digit()
                    || matches!(b, b'-' | b'.')),
            "Invalid agent name"
        );
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                if Self::connected(context)? {
                    let pods = crate::events::operator_connection(context, namespace).await?;
                    let reply = crate::chat::identity_rpc(
                        &pods,
                        serde_json::json!({"identity":"agent","action":"resolve","name":name}),
                    )
                    .await?;
                    return reply["uid"]
                        .as_str()
                        .filter(|v| !v.is_empty())
                        .map(str::to_owned)
                        .ok_or_else(|| anyhow::anyhow!("Missing agent UID"));
                }
                use kube::{
                    Api,
                    core::{ApiResource, DynamicObject, GroupVersionKind},
                };
                let resource = ApiResource::from_gvk(&GroupVersionKind::gvk(
                    "agents.grove",
                    "v1alpha1",
                    "Agent",
                ));
                let api = Api::<DynamicObject>::namespaced_with(
                    crate::events::kube_client(context).await?,
                    namespace,
                    &resource,
                );
                let a = api.get_metadata(name).await?;
                ensure!(a.metadata.deletion_timestamp.is_none(), "Agent deleting");
                a.metadata
                    .uid
                    .ok_or_else(|| anyhow::anyhow!("Missing agent UID"))
            })
    }
    pub fn load(context: &str, namespace: &str) -> Result<Self> {
        Self::load_page(context, namespace, None)
    }
    pub fn load_page(context: &str, namespace: &str, history: Option<&str>) -> Result<Self> {
        if Self::connected(context)? {
            let reply = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(async {
                    let pods = crate::events::operator_connection(context, namespace).await?;
                    crate::chat::identity_rpc(
                        &pods,
                        serde_json::json!({"identity":"agent","action":"fleet","history":history}),
                    )
                    .await
                })?;
            return Self::parse(reply);
        }
        let output = Command::new("kubectl")
            .args([
                "--context",
                context,
                "--namespace",
                namespace,
                "--request-timeout=8s",
                "get",
                "--show-managed-fields",
                "-l",
                "agents.grove/archived!=true",
                "agents.agents.grove,agentruns.agents.grove,agentschedules.agents.grove",
                "-o",
                "json",
            ])
            .output()?;
        if !output.status.success() {
            let msg = String::from_utf8_lossy(&output.stderr);
            bail!(
                "kubectl {} · {}",
                output.status,
                msg.lines()
                    .last()
                    .unwrap_or_default()
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(180)
                    .collect::<String>()
            );
        }
        let mut data: Value = serde_json::from_slice(&output.stdout)?;
        if let Some(cursor) = history {
            use kube::{
                Api,
                api::ListParams,
                core::{ApiResource, DynamicObject, GroupVersionKind},
            };
            let page = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(async {
                    let resource = ApiResource::from_gvk(&GroupVersionKind::gvk(
                        "agents.grove",
                        "v1alpha1",
                        "AgentRun",
                    ));
                    let api = Api::<DynamicObject>::namespaced_with(
                        crate::events::kube_client(context).await?,
                        namespace,
                        &resource,
                    );
                    let mut params = ListParams::default()
                        .labels("agents.grove/archived=true")
                        .limit(50);
                    if !cursor.is_empty() {
                        params = params.continue_token(cursor);
                    }
                    Ok::<_, anyhow::Error>(api.list(&params).await?)
                })?;
            data["continue"] = serde_json::json!(page.metadata.continue_);
            let items = data["items"]
                .as_array_mut()
                .ok_or_else(|| anyhow::anyhow!("Expected resource list"))?;
            items.extend(page.items.into_iter().map(|r| serde_json::json!(r)));
        }
        Self::parse(data)
    }

    fn parse(data: Value) -> Result<Self> {
        Self::parse_at(data, chrono::Utc::now().timestamp())
    }

    fn parse_at(data: Value, now: i64) -> Result<Self> {
        let mut f = Self {
            next: data["continue"]
                .as_str()
                .filter(|c| !c.is_empty())
                .map(str::to_owned),
            ..Default::default()
        };
        let mut recent = HashSet::new();
        let cutoff = now - 30 * 60;
        for item in data["items"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("Expected resource list"))?
        {
            let uid = field(item, "/metadata/uid");
            let name = field(item, "/metadata/name");
            ensure!(
                !uid.is_empty() && !name.is_empty(),
                "Missing resource identity"
            );
            let phase = field(item, "/status/phase");
            let paused = item["spec"]["suspended"] == true;
            let target = field(item, "/spec/invocation/agentUid");
            match item["kind"].as_str() {
                Some("Agent") => {
                    let profiles = item["spec"]["definition"]["profiles"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|v| field(v, ""))
                        .collect::<Vec<_>>()
                        .join(" + ");
                    let state = if !item["metadata"]["deletionTimestamp"].is_null() {
                        "Deleting".into()
                    } else if item["spec"]["retired"] == true {
                        if phase == "Retired" {
                            "Retired".into()
                        } else {
                            "Retiring".into()
                        }
                    } else if paused {
                        "Suspended".into()
                    } else if phase.is_empty() {
                        "Pending".into()
                    } else {
                        phase
                    };
                    f.agents.push(Agent {
                        doodles: crate::appearance::doodle::collect(
                            item["metadata"]["annotations"]
                                .as_object()
                                .into_iter()
                                .flatten()
                                .filter_map(|(k, v)| v.as_str().map(|s| (k, s))),
                        ),
                        appearance: item["metadata"]["annotations"][crate::appearance::ANNOTATION]
                            .as_str()
                            .and_then(|s| serde_json::from_str(s).ok())
                            .unwrap_or_default(),
                        uid,
                        name,
                        owner: field(item, "/spec/owner"),
                        inactive: state != "Deleting"
                            && item["status"]["lastRunAt"]
                                .as_i64()
                                .is_none_or(|t| t <= cutoff)
                            && timestamp(&item["metadata"]["creationTimestamp"])
                                .is_some_and(|created| created <= cutoff),
                        profiles,
                        runtime: field(item, "/spec/runtime/mode"),
                        state,
                    });
                }
                Some("AgentRun") => {
                    let resolved = field(item, "/status/agentUid");
                    let run = Run {
                        uid,
                        name,
                        agent: if resolved.is_empty() {
                            target
                        } else {
                            resolved
                        },
                        phase: if phase.is_empty() {
                            "Pending".into()
                        } else {
                            phase
                        },
                        activity: item["status"]["activity"].as_str().map(str::to_owned),
                        started: field(item, "/metadata/creationTimestamp"),
                    };
                    // AgentRun has no completion field. The most recent status
                    // write approximates completion even for long-running jobs.
                    let last = item["metadata"]["managedFields"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|m| m["subresource"] == "status")
                        .filter_map(|m| timestamp(&m["time"]))
                        .chain(timestamp(&item["metadata"]["creationTimestamp"]))
                        .max();
                    if run.active() || last.is_none_or(|t| t > cutoff) {
                        recent.insert(run.agent.clone());
                    }
                    f.runs.push(run);
                }
                Some("AgentSchedule") => {
                    let label = format!(
                        "{}  {}{}",
                        field(item, "/spec/cron"),
                        field(item, "/spec/timezone"),
                        if paused { " (paused)" } else { "" }
                    );
                    f.schedules.entry(target).or_default().push(label);
                }
                _ => bail!("Unexpected resource kind"),
            }
        }
        // A run can finish between the two list requests.
        let mut seen = HashSet::new();
        f.runs.reverse();
        f.runs.retain(|r| seen.insert(r.uid.clone()));
        f.finish(&recent);
        Ok(f)
    }
    fn finish(&mut self, recent: &HashSet<String>) {
        for agent in &mut self.agents {
            agent.inactive &= !recent.contains(&agent.uid);
        }
        self.agents.sort_by(|a, b| a.name.cmp(&b.name));
        self.runs.sort_by(Run::order);
    }

    pub fn agent(&self, uid: &str) -> Option<&Agent> {
        self.agents.iter().find(|a| a.uid == uid)
    }

    pub fn tree(&self, folded: &HashSet<String>) -> Vec<Row<'_>> {
        self.filtered_tree(folded, true)
    }
    pub(crate) fn filtered_tree(
        &self,
        folded: &HashSet<String>,
        show_suspended: bool,
    ) -> Vec<Row<'_>> {
        let agents = self.agents.iter().filter(|a| a.visible(show_suspended));
        let mut children: HashMap<&str, Vec<&Agent>> = HashMap::new();
        let ids: HashSet<_> = agents.clone().map(|a| a.uid.as_str()).collect();
        let mut roots = vec![];
        for a in agents.clone() {
            if !ids.contains(a.owner.as_str()) {
                roots.push(a);
            } else {
                children.entry(&a.owner).or_default().push(a);
            }
        }
        let mut rows = vec![];
        let mut seen = HashSet::new();
        // Also visit disconnected cycles. Folded descendants stay visited but hidden.
        for root in roots.into_iter().chain(agents) {
            let mut stack = vec![(root, String::new(), true, true)];
            while let Some((a, prefix, last, visible)) = stack.pop() {
                if !seen.insert(&a.uid) {
                    continue;
                }
                let kids = children.get(a.uid.as_str());
                let is_root = prefix.is_empty();
                if visible {
                    let branch = if is_root {
                        String::new()
                    } else {
                        format!("{}{}", prefix, if last { "└─" } else { "├─" })
                    };
                    rows.push(Row {
                        agent: a,
                        branch,
                        has_children: kids.is_some(),
                    });
                }
                if let Some(kids) = kids {
                    let visible = visible && !folded.contains(&a.uid);
                    let next = if is_root {
                        " ".into()
                    } else {
                        format!("{}{}", prefix, if last { "  " } else { "│ " })
                    };
                    for (i, kid) in kids.iter().enumerate().rev() {
                        stack.push((kid, next.clone(), i + 1 == kids.len(), visible));
                    }
                }
            }
        }
        rows
    }
}

pub struct Row<'a> {
    pub agent: &'a Agent,
    pub branch: String,
    pub has_children: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::{View, draw};
    use ratatui::{Terminal, backend::TestBackend};
    use serde_json::json;

    fn agent(uid: &str, owner: &str) -> Value {
        json!({"kind":"Agent","metadata":{"uid":uid,"name":uid},"spec":{"owner":owner},"status":{"phase":"Enabled"}})
    }

    #[test]
    fn history_cursor_and_activity_survive_without_run_rows() {
        let mut a = agent("friend", "");
        a["metadata"]["creationTimestamp"] = json!("1970-01-01T00:00:00Z");
        a["status"]["lastRunAt"] = json!(2000);
        let list = json!({"items":[a],"continue":"opaque+cursor"});
        let fleet = Fleet::parse_at(list.clone(), 3799).unwrap();
        assert!(!fleet.agents[0].inactive);
        assert_eq!(fleet.next.as_deref(), Some("opaque+cursor"));
        assert!(Fleet::parse_at(list, 3800).unwrap().agents[0].inactive);
    }

    #[test]
    fn cave_art_is_validated_before_rendering() {
        let mut a = agent("artist", "");
        a["metadata"]["annotations"] = json!({("doodles.agents.grove/moon"):"yy/y.",("doodles.agents.grove/bad"):"rr/r",("doodles.agents.grove/escape"):"\u{001b}","unrelated/moon":"#"});
        let f = Fleet::parse(json!({"items":[a]})).unwrap();
        assert_eq!(f.agents[0].doodles.len(), 1);
        assert_eq!(f.agents[0].doodles["moon"], "yy/y.");
    }

    #[test]
    fn runtime_policy_is_independent_of_suspension() {
        let mut a = agent("a", "");
        a["spec"]["runtime"] = json!({"mode":"Persistent"});
        a["spec"]["suspended"] = json!(true);
        let fleet = Fleet::parse(json!({"items":[a]})).unwrap();
        assert_eq!(fleet.agents[0].runtime, "Persistent");
        assert!(fleet.agents[0].sleeping());
    }

    #[test]
    fn inactivity_uses_status_time_and_resets_on_launch() {
        let mut a = agent("a", "");
        a["metadata"]["creationTimestamp"] = json!("2026-12-24T10:00:00Z");
        let mut run = json!({"kind":"AgentRun","metadata":{"uid":"run","name":"job","creationTimestamp":"2026-12-24T11:00:00Z","managedFields":[{"subresource":"status","time":"2026-12-24T12:00:00Z"}]},"status":{"phase":"Succeeded","agentUid":"a"}});
        let noon = timestamp(&json!("2026-12-24T12:00:00Z")).unwrap();
        let asleep = |items: Value, elapsed| {
            Fleet::parse_at(json!({"items":items}), noon + elapsed)
                .unwrap()
                .agents[0]
                .sleeping()
        };
        assert!(!asleep(json!([a, run]), 1799));
        assert!(asleep(json!([run, a]), 1800));
        assert!(asleep(json!([a]), 1800));
        run["status"]["phase"] = json!("Lost");
        assert!(asleep(json!([run, a]), 1800));
        run["status"]["phase"] = json!("Running");
        assert!(!asleep(json!([a, run]), 7200));
        a["spec"]["suspended"] = json!(true);
        assert!(asleep(json!([a, run]), 7200));
        a["spec"]["suspended"] = json!(false);
        a["metadata"]["creationTimestamp"] = json!("2026-12-24T12:00:00Z");
        assert!(!asleep(json!([a]), 1799));
    }

    #[test]
    fn nested_tree_folding_and_run_selection() {
        let f=Fleet::parse(json!({"items":[agent("child","relay"),agent("shepherd",""),agent("relay","shepherd"),
            {"kind":"AgentRun","metadata":{"uid":"run1","name":"wake"},"spec":{"invocation":{"agentUid":"relay"}},"status":{"phase":"Succeeded"}},
            {"kind":"AgentRun","metadata":{"uid":"run2","name":"work"},"status":{"agentUid":"child","phase":"Running"}},
            {"kind":"AgentSchedule","metadata":{"uid":"schedule","name":"daily"},"spec":{"invocation":{"agentUid":"relay"},"cron":"0 6 * * *","timezone":"UTC"}}
        ]})).unwrap();
        let mut v = View::default();
        let rows = f.tree(&v.folded);
        assert_eq!(
            rows.iter()
                .map(|r| r.agent.name.as_str())
                .collect::<Vec<_>>(),
            ["shepherd", "relay", "child"]
        );
        assert_eq!(f.schedules["relay"], ["0 6 * * *  UTC"]);
        v.step(&f, 1);
        v.fold(&f, None);
        assert_eq!(f.tree(&v.folded).len(), 2);
        v.switch(&f);
        assert_eq!(v.selected, "run1");
        v.step(&f, -1);
        assert_eq!(v.selected, "run2");
        v.switch(&f);
        assert_eq!(v.selected, "child");
        v.switch(&f);
        assert_eq!(v.selected, "child");
        assert_eq!(f.tree(&v.folded).len(), 3);
    }

    #[test]
    fn missing_parent_and_cycle_do_not_lose_or_duplicate_agents() {
        let f = Fleet::parse(json!({"items":[agent("a","b"),agent("b","a"),agent("c","gone")]}))
            .unwrap();
        let rows = f.tree(&HashSet::new());
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].agent.uid, "c");
        assert_eq!(
            rows.iter()
                .map(|r| &r.agent.uid)
                .collect::<HashSet<_>>()
                .len(),
            3
        );
    }

    #[test]
    fn narrow_empty_and_scrolled_views() {
        let items = (0..80)
            .map(|i| agent(&format!("agent-{i:02}"), ""))
            .collect::<Vec<_>>();
        let f = Fleet::parse(json!({"items":items})).unwrap();
        let mut v = View::default();
        v.step(&f, isize::MAX);
        for (w, h) in [(48, 10), (80, 24), (120, 32)] {
            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
            term.draw(|frame| draw(frame, &f, &mut v, "cluster", "live", false))
                .unwrap();
            let text: String = term
                .backend()
                .buffer()
                .content
                .iter()
                .map(|c| c.symbol())
                .collect();
            assert!(text.contains("agent-79"));
        }
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        v.switch(&f);
        term.draw(|frame| draw(frame, &f, &mut v, "cluster", "offline", true))
            .unwrap();
    }
}
