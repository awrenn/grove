//! Names select deployment bindings. A Kubernetes UID owns the binding until an
//! administrator explicitly transfers it on a stopped operator's database copy.
use crate::resources::{Agent, ROOT};
use anyhow::{ensure, Context, Result};
use kube::ResourceExt;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::OnceLock,
};
use uuid::Uuid;

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS named_agents(name TEXT PRIMARY KEY,uid TEXT NOT NULL UNIQUE);
CREATE TABLE IF NOT EXISTS agent_transfers(
 old_uid TEXT PRIMARY KEY,new_uid TEXT NOT NULL UNIQUE,name TEXT NOT NULL,
 storage_uid TEXT NOT NULL,at INTEGER NOT NULL DEFAULT(unixepoch())
);";
static STORAGE: OnceLock<BTreeMap<String, String>> = OnceLock::new();
pub fn initialize(db: &Connection) -> Result<()> {
    let map = storage_map(db)?;
    STORAGE
        .set(map)
        .map_err(|_| anyhow::anyhow!("storage already loaded"))
}
fn storage_map(db: &Connection) -> Result<BTreeMap<String, String>> {
    let mut q=db.prepare("SELECT new_uid,storage_uid FROM agent_transfers WHERE new_uid NOT IN (SELECT old_uid FROM agent_transfers)")?;
    let map = q
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(map)
}
pub fn storage(uid: &str) -> &str {
    STORAGE
        .get()
        .and_then(|m| m.get(uid))
        .map(String::as_str)
        .unwrap_or(uid)
}
pub fn current(key: &str) -> &str {
    STORAGE
        .get()
        .and_then(|m| m.iter().find(|(_, v)| *v == key))
        .map(|(k, _)| k.as_str())
        .unwrap_or(key)
}
pub fn bind(db: &Connection, agent: &Agent) -> Result<()> {
    let name = agent.name_any();
    if !crate::resources::reserved_name(&name) {
        let existing: Option<String> = db
            .query_row("SELECT uid FROM named_agents WHERE name=?", [&name], |r| {
                r.get(0)
            })
            .optional()?;
        ensure!(
            existing.is_none_or(|uid| uid == agent.id()),
            "identity mismatch"
        );
        return Ok(());
    }
    pin(db, &name, &agent.id())
}
fn pin(db: &Connection, name: &str, id: &str) -> Result<()> {
    db.execute(
        "INSERT INTO named_agents(name,uid) VALUES(?,?) ON CONFLICT(name) DO NOTHING",
        params![name, id],
    )?;
    let pinned: String =
        db.query_row("SELECT uid FROM named_agents WHERE name=?", [name], |r| {
            r.get(0)
        })?;
    ensure!(
        pinned == id,
        "{name} was replaced; explicit identity transfer required"
    );
    Ok(())
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Transfer {
    name: String,
    from: String,
    to: String,
}
fn transfer(db: &mut Connection, changes: &[Transfer]) -> Result<()> {
    ensure!(!changes.is_empty(), "empty transfer");
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Exclusive)?;
    tx.execute_batch(SCHEMA)?;
    let root: String = tx.query_row("SELECT uid FROM root WHERE id=1", [], |r| r.get(0))?;
    let mut ids = BTreeSet::new();
    let mut names = BTreeSet::new();
    for Transfer { name, from, to } in changes {
        ensure!(
            !name.is_empty() && names.insert(name),
            "missing or duplicate name"
        );
        for id in [from, to] {
            let uid = Uuid::parse_str(id)?;
            ensure!(
                !uid.is_nil() && uid.to_string() == *id && ids.insert(id),
                "invalid or overlapping UID"
            );
        }
        ensure!(
            (name == ROOT) == (from == &root) && to != &root,
            "incorrect root transfer"
        );
        let owner: Option<String> = tx
            .query_row("SELECT uid FROM named_agents WHERE name=?", [name], |r| {
                r.get(0)
            })
            .optional()?;
        ensure!(
            owner.as_ref().is_none_or(|v| v == from),
            "source pin mismatch"
        );
        ensure!(!tx.query_row("SELECT EXISTS(SELECT 1 FROM named_agents WHERE (uid=?1 AND name!=?2) OR uid=?3) OR EXISTS(SELECT 1 FROM agent_transfers WHERE old_uid IN (?1,?3) OR new_uid=?3)",params![from,name,to],|r|r.get::<_,bool>(0))?,"identity already used");
        ensure!(!tx.query_row("SELECT EXISTS(SELECT 1 FROM runs WHERE agent=?1 AND phase NOT IN ('succeeded','failed','lost','cancelled')) OR EXISTS(SELECT 1 FROM waiting WHERE agent IN (?1,?2))",params![from,to],|r|r.get::<_,bool>(0))?,"drain runs before transfer");
        // Keep historic run IDs, event evidence, message text and immutable Git commits intact.
        let refs = [
            ("root", "uid"),
            ("runs", "agent"),
            ("messages", "source"),
            ("messages", "destination"),
            ("conversation_starts", "agent"),
            ("human_threads", "agent"),
            ("human_conversations", "agent"),
            ("wakes", "agent"),
            ("owners", "owner"),
            ("queue_rejections", "agent"),
            ("named_agents", "uid"),
        ];
        for (table, col) in refs {
            ensure!(
                !tx.query_row(
                    &format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE {col}=?)"),
                    [to],
                    |r| r.get::<_, bool>(0)
                )?,
                "destination already has {table} state"
            );
            tx.execute(
                &format!("UPDATE {table} SET {col}=? WHERE {col}=?"),
                params![to, from],
            )?;
        }
        if owner.is_none() {
            pin(&tx, name, to)?;
        }
        tx.execute("INSERT INTO agent_transfers(old_uid,new_uid,name,storage_uid) VALUES(?1,?2,?3,coalesce((SELECT storage_uid FROM agent_transfers WHERE new_uid=?1),?1))",params![from,to,name])?;
    }
    ensure!(
        !tx.prepare("PRAGMA foreign_key_check")?.exists([])?,
        "foreign key mismatch"
    );
    tx.commit()?;
    Ok(())
}
pub fn offline() -> Result<()> {
    let args = std::env::args_os().skip(2).collect::<Vec<_>>();
    ensure!(
        args.len() == 2,
        "usage: agent-controller transfer SOURCE_DB NEW_DB < transfers.json"
    );
    let changes: Vec<Transfer> = serde_json::from_reader(std::io::stdin())?;
    copy_transfer(
        std::path::Path::new(&args[0]),
        std::path::Path::new(&args[1]),
        &changes,
    )
}
fn copy_transfer(
    source: &std::path::Path,
    dest: &std::path::Path,
    changes: &[Transfer],
) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let source = Connection::open_with_flags(source, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;

    let path = dest.to_str().context("output path")?;
    std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(dest)?;
    let result = (|| -> Result<()> {
        source.execute("VACUUM INTO ?", [path])?;
        let mut copy = Connection::open(dest)?;
        copy.execute_batch("PRAGMA foreign_keys=ON;")?;
        transfer(&mut copy, changes)?;
        ensure!(
            copy.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))? == "ok",
            "integrity check failed"
        );
        Ok(())
    })();
    if result.is_err() {
        std::fs::remove_file(dest)?;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reusing_a_name_requires_transfer() -> Result<()> {
        let c = Connection::open_in_memory()?;
        c.execute_batch(SCHEMA)?;
        pin(&c, "example", "first")?;
        pin(&c, "example", "first")?;
        assert!(pin(&c, "example", "second").is_err());
        assert!(pin(&c, "other", "first").is_err());
        Ok(())
    }
    #[test]
    fn transfer_offline_preserves_history_and_rejects_conflicts() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let original = dir.path().join("agent.db");
        let next = dir.path().join("next.db");
        let root = Uuid::new_v4().to_string();
        let old = Uuid::new_v4().to_string();
        let new = Uuid::new_v4().to_string();
        let from = crate::db::open(&original, &root)?;
        let c = from.connection();
        pin(c, "example", &old)?;
        c.execute(
            "INSERT INTO runs(uid,agent,phase,hops) VALUES('job',?,'running',0)",
            [&old],
        )?;
        c.execute("INSERT INTO messages(source,destination,subject,body,hops) VALUES('human:alice',?1,'test',?1,0)",[&old])?;
        c.execute(
            "INSERT INTO human_threads(agent,human,thread) VALUES(?,'alice','main')",
            [&old],
        )?;
        let change = Transfer {
            name: "example".into(),
            from: old.clone(),
            to: new.clone(),
        };
        let batch = std::slice::from_ref(&change);
        assert!(copy_transfer(&original, &next, batch).is_err());
        assert!(!next.exists());
        c.execute("UPDATE runs SET phase='succeeded'", [])?;
        c.execute("INSERT INTO wakes VALUES(?,1,1)", [&new])?;
        assert!(copy_transfer(&original, &next, batch).is_err());
        assert!(!next.exists());
        c.execute("DELETE FROM wakes", [])?;
        copy_transfer(&original, &next, batch)?;
        let mut result = Connection::open(&next)?;
        assert_eq!(storage_map(&result)?[&new], old);
        assert_eq!(
            result.query_row("SELECT destination,body FROM messages", [], |r| Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?
            )))?,
            (new.clone(), old.clone())
        );
        assert_eq!(
            result.query_row(
                "SELECT agent FROM human_threads WHERE thread='main'",
                [],
                |r| r.get::<_, String>(0)
            )?,
            new
        );
        assert_eq!(
            result.query_row("SELECT agent FROM runs WHERE uid='job'", [], |r| r
                .get::<_, String>(0))?,
            new
        );
        assert!(pin(&result, "example", &old).is_err());
        pin(&result, "example", &new)?;
        pin(c, "example", &old)?;
        assert!(copy_transfer(&original, &next, batch).is_err());
        assert!(transfer(&mut result, batch).is_err());
        let third = Uuid::new_v4().to_string();
        transfer(
            &mut result,
            &[Transfer {
                name: "example".into(),
                from: new,
                to: third.clone(),
            }],
        )?;
        assert_eq!(storage_map(&result)?[&third], old);
        Ok(())
    }
}
