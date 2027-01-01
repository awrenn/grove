//! All decisions run under the operator store mutex. Kubernetes status can
//! lag a committed decision, so a rejected UID must never be reconsidered.
use crate::db;
use agent_operator::{
    queue::{decide, Decision},
    store::{Activity, Store},
};
use anyhow::{ensure, Result};
use rusqlite::{params, OptionalExtension};

pub fn depth(store: &Store, agent: &str) -> Result<u64> {
    Ok(store.connection().query_row(
        "SELECT count(*) FROM waiting WHERE agent=?",
        [agent],
        |r| r.get(0),
    )?)
}

pub fn admit(
    store: &Store,
    agent: &str,
    run: &str,
    limit: Option<u32>,
    enabled: bool,
) -> Result<Decision> {
    admit_slot(store, agent, run, limit, enabled, false)
}

pub fn admit_slot(
    store: &Store,
    agent: &str,
    run: &str,
    limit: Option<u32>,
    enabled: bool,
    shared: bool,
) -> Result<Decision> {
    let c = store.connection();
    if c.prepare("SELECT 1 FROM queue_rejections WHERE run=?")?
        .exists([run])?
    {
        return Ok(Decision::Reject);
    }
    let owner: Option<String> = c
        .query_row("SELECT agent FROM waiting WHERE run=?", [run], |r| r.get(0))
        .optional()?;
    ensure!(
        owner.as_deref().is_none_or(|a| a == agent),
        "queued agent changed"
    );
    let depth = depth(store, agent)?;
    let head = owner.is_some()
        && c.query_row(
            "SELECT run=? FROM waiting WHERE agent=? ORDER BY seq LIMIT 1",
            params![run, agent],
            |r| r.get::<_, bool>(0),
        )?;
    let limit = limit.map(u64::from).unwrap_or(u64::MAX);
    let decision = decide(
        depth,
        limit,
        !enabled || (!shared && db::busy(store, agent)?),
        owner.is_some(),
        head,
    );
    match decision {
        Decision::Enqueue => {
            c.execute(
                "INSERT INTO waiting(run,agent) VALUES(?,?)",
                params![run, agent],
            )?;
            store.record(Activity::Waiting(1));
        }
        Decision::Reject => {
            c.execute(
                "INSERT INTO queue_rejections(run,agent,depth,capacity) VALUES(?,?,?,?)",
                params![run, agent, depth, limit],
            )?;
            store.record(Activity::Rejected);
        }
        _ => {}
    }
    Ok(decision)
}

pub fn discard(store: &Store, run: &str) -> Result<()> {
    let removed = store
        .connection()
        .execute("DELETE FROM waiting WHERE run=?", [run])?;
    store.record(Activity::Waiting(-(removed as i64)));
    Ok(())
}
