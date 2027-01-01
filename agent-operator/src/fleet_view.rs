//! Grove display protocol. No resource metadata, launch specs or message bodies.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Item {
    Agent {
        uid: String,
        name: String,
        owner: Option<String>,
        state: String,
        profiles: Vec<String>,
        runtime: String,
        created: Option<i64>,
        last_run: Option<i64>,
        appearance: Option<String>,
        doodles: BTreeMap<String, String>,
    },
    Run {
        uid: String,
        name: String,
        agent: String,
        phase: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        activity: Option<String>,
        started: String,
    },
    Schedule {
        uid: String,
        agent: String,
        cron: String,
        timezone: String,
        paused: bool,
    },
}
impl Item {
    pub fn uid(&self) -> &str {
        match self {
            Self::Agent { uid, .. } | Self::Run { uid, .. } | Self::Schedule { uid, .. } => uid,
        }
    }
}
#[derive(Default, Debug, Serialize, Deserialize)]
pub struct Change {
    pub updated: Vec<Item>,
    pub removed: Vec<String>,
}
