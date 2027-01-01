use crate::resources::*;
use agent_operator::store::{Session, Store};
use anyhow::{ensure, Result};
use rusqlite::{params, OptionalExtension};
use std::path::Path;

pub(crate) const ACTIVE_RUNS: &str = "
 SELECT uid,agent,phase,unixepoch()-(SELECT min(at) FROM transitions WHERE run=r.uid)
 FROM runs r INDEXED BY active_runs_by_uid
 WHERE phase IN ('running','provisioning') ORDER BY uid LIMIT 50 OFFSET ?";

pub(crate) fn remember_agent(db: &rusqlite::Connection, a: &Agent) -> Result<()> {
    use kube::ResourceExt;
    db.execute(
        "INSERT OR IGNORE INTO agent_locations(uid,name) VALUES(?,?)",
        params![a.id(), a.name_any()],
    )?;
    Ok(())
}

pub fn open(path: impl AsRef<Path>, root: &str) -> Result<Store> {
    let db = Store::open(path, root)?;
    let c = db.connection();
    c.execute_batch(crate::identity::SCHEMA)?;
    c.execute_batch("
 CREATE TABLE IF NOT EXISTS backup_holds(
    agent TEXT PRIMARY KEY, owner TEXT NOT NULL UNIQUE, expires INTEGER NOT NULL);
 CREATE TABLE IF NOT EXISTS pending_revision(
   agent TEXT PRIMARY KEY, run TEXT NOT NULL UNIQUE, invocation TEXT NOT NULL, candidate TEXT NOT NULL);
 CREATE TABLE IF NOT EXISTS agent_revisions(
   agent TEXT NOT NULL, number INTEGER NOT NULL, name TEXT NOT NULL UNIQUE,
   snapshot TEXT NOT NULL, superseded INTEGER, PRIMARY KEY(agent,number));
 CREATE TABLE IF NOT EXISTS run_revisions(
   run TEXT PRIMARY KEY, revision TEXT NOT NULL REFERENCES agent_revisions(name), invocation TEXT NOT NULL);
 CREATE INDEX IF NOT EXISTS revision_runs ON run_revisions(revision);
 CREATE TABLE IF NOT EXISTS root(id INTEGER PRIMARY KEY CHECK(id=1), uid TEXT NOT NULL);
 CREATE TABLE IF NOT EXISTS runtime(run TEXT PRIMARY KEY REFERENCES runs(uid),grant_hash TEXT NOT NULL,
 digest TEXT UNIQUE,expires INTEGER,receipt TEXT,attempt INTEGER DEFAULT 0,retry INTEGER DEFAULT 0);
 CREATE TABLE IF NOT EXISTS runtime_sessions(run TEXT PRIMARY KEY REFERENCES runs(uid), digest TEXT UNIQUE NOT NULL, launch TEXT, claimed INTEGER DEFAULT 0, wake_ack TEXT);
 CREATE TABLE IF NOT EXISTS resident_schedules(run TEXT PRIMARY KEY REFERENCES runtime_sessions(run) ON DELETE CASCADE);
 CREATE TABLE IF NOT EXISTS hosted(task TEXT PRIMARY KEY REFERENCES runs(uid),host TEXT NOT NULL UNIQUE REFERENCES runs(uid),
    claimed INTEGER NOT NULL DEFAULT 0, cancel INTEGER NOT NULL DEFAULT 0, notified INTEGER NOT NULL DEFAULT 0);
 CREATE TABLE IF NOT EXISTS runtime_status(
   run TEXT PRIMARY KEY REFERENCES runtime_sessions(run) ON DELETE CASCADE,
   agent TEXT NOT NULL,sandbox TEXT NOT NULL,process TEXT NOT NULL,services TEXT NOT NULL,
   activity TEXT NOT NULL,reported INTEGER NOT NULL,expires INTEGER NOT NULL,idle_until INTEGER);
 CREATE INDEX IF NOT EXISTS status_idle ON runtime_status(agent,idle_until);
 CREATE INDEX IF NOT EXISTS status_expiry ON runtime_status(agent,expires);
 CREATE TABLE IF NOT EXISTS workload_signers(run TEXT PRIMARY KEY REFERENCES runtime_sessions(run) ON DELETE CASCADE,secret BLOB NOT NULL,issued INTEGER NOT NULL);
 CREATE TABLE IF NOT EXISTS handoffs(id TEXT PRIMARY KEY REFERENCES deliveries(id),accepted TEXT,result TEXT);
 CREATE TABLE IF NOT EXISTS run_tools(run TEXT PRIMARY KEY REFERENCES runs(uid), tools TEXT NOT NULL);
 CREATE TABLE IF NOT EXISTS companions(run TEXT REFERENCES runs(uid), name TEXT, PRIMARY KEY(run,name));
 CREATE TABLE IF NOT EXISTS absence(run TEXT PRIMARY KEY REFERENCES runs(uid), since INTEGER NOT NULL);
 CREATE TABLE IF NOT EXISTS waiting(seq INTEGER PRIMARY KEY, run TEXT UNIQUE NOT NULL, agent TEXT NOT NULL);
 CREATE INDEX IF NOT EXISTS waiting_agent ON waiting(agent,seq);
 CREATE TABLE IF NOT EXISTS queue_rejections(run TEXT PRIMARY KEY, agent TEXT NOT NULL, depth INTEGER NOT NULL, capacity INTEGER NOT NULL, at INTEGER DEFAULT(unixepoch()));
 CREATE INDEX IF NOT EXISTS rejected_agent ON queue_rejections(agent);
 CREATE TABLE IF NOT EXISTS bootstrap(run TEXT PRIMARY KEY REFERENCES runtime_sessions(run) ON DELETE CASCADE,
   attempt TEXT NOT NULL, deadline INTEGER NOT NULL, pod TEXT);
 CREATE TABLE IF NOT EXISTS launcher_settings(
    run TEXT PRIMARY KEY REFERENCES bootstrap(run) ON DELETE CASCADE,settings TEXT NOT NULL);
 CREATE TABLE IF NOT EXISTS workloads(run TEXT PRIMARY KEY REFERENCES runs(uid), sandbox TEXT, process TEXT, lost INTEGER DEFAULT 0);
 CREATE TABLE IF NOT EXISTS deliveries(id TEXT PRIMARY KEY,run TEXT NOT NULL REFERENCES runs(uid),message INTEGER NOT NULL UNIQUE,
 sandbox TEXT NOT NULL,process TEXT NOT NULL,accepted INTEGER DEFAULT 0,phase TEXT DEFAULT 'running',started INTEGER DEFAULT(unixepoch()),ended INTEGER);
 CREATE INDEX IF NOT EXISTS by_runtime ON deliveries(run,phase);
 CREATE TABLE IF NOT EXISTS audit(id INTEGER PRIMARY KEY,at INTEGER DEFAULT(unixepoch()),actor TEXT,run TEXT,action TEXT,target TEXT);
 CREATE TABLE IF NOT EXISTS seeds(key TEXT PRIMARY KEY, docs TEXT NOT NULL);
 CREATE TABLE IF NOT EXISTS human_threads(agent TEXT NOT NULL,human TEXT NOT NULL,thread TEXT NOT NULL UNIQUE,
 PRIMARY KEY(agent,human));
 CREATE TABLE IF NOT EXISTS wakes(agent TEXT PRIMARY KEY, high INTEGER NOT NULL,at INTEGER NOT NULL);
 CREATE TABLE IF NOT EXISTS provenance(run TEXT PRIMARY KEY REFERENCES runs(uid),trigger TEXT NOT NULL,
 admitted INTEGER NOT NULL DEFAULT(unixepoch()),schedule TEXT);
 CREATE TABLE IF NOT EXISTS owners(uid TEXT PRIMARY KEY,owner TEXT NOT NULL);
 CREATE INDEX IF NOT EXISTS active_runs_by_uid ON runs(uid) WHERE phase IN ('running','provisioning');
 CREATE INDEX IF NOT EXISTS transition_run_time ON transitions(run,at);
 CREATE INDEX IF NOT EXISTS superseded_revisions ON agent_revisions(superseded,name) WHERE superseded IS NOT NULL;
 CREATE TEMP TABLE live_pins(run TEXT PRIMARY KEY, name TEXT NOT NULL, revision TEXT);
 CREATE INDEX temp.live_pins_by_revision ON live_pins(revision);
 CREATE TABLE IF NOT EXISTS agent_locations(uid TEXT PRIMARY KEY, name TEXT NOT NULL);
 CREATE INDEX IF NOT EXISTS by_agent ON runs(agent,phase);")?;
    c.execute("INSERT OR IGNORE INTO root VALUES(1,?)", [root])?;
    ensure!(
        c.query_row("SELECT uid FROM root", [], |r| r.get::<_, String>(0))? == root,
        "root UID changed"
    );
    crate::human::tokens::init(c)?;
    Ok(db)
}
pub fn audit(db: &Store, who: Session, action: &str, target: &str) -> Result<()> {
    db.connection().execute(
        "INSERT INTO audit(actor,run,action,target) VALUES(?,?,?,?)",
        params![who.agent, who.run, action, target],
    )?;
    Ok(())
}
pub fn bind(db: &Store, run: &str, grant: &str, token: &str) -> Result<()> {
    let changed=db.connection().execute("INSERT INTO runtime(run,grant_hash,digest,expires)
 VALUES(?,?,?,unixepoch()+300) ON CONFLICT(run) DO UPDATE SET digest=excluded.digest,expires=excluded.expires
 WHERE grant_hash=excluded.grant_hash",params![run,grant,hash(token)])?;
    ensure!(changed == 1, "grant changed");
    Ok(())
}
pub struct Identity {
    pub agent: String,
    pub run: String,
    pub grant: String,
}
impl Identity {
    pub fn session(&self) -> Session<'_> {
        Session {
            agent: &self.agent,
            run: &self.run,
        }
    }
}
pub fn authenticate(db: &Store, token: &str, bootstrap: bool) -> Result<Identity> {
    ensure!(
        token.starts_with("op1.") && token.len() == 68,
        "invalid credential"
    );
    Ok(db.connection().query_row(
        "SELECT agent,uid,grant_hash FROM runs JOIN runtime ON run=uid
 WHERE digest=?1 AND expires>unixepoch() AND (phase='running' OR (?2 AND phase='provisioning'))",
        params![hash(token), bootstrap],
        |r| {
            Ok(Identity {
                agent: r.get(0)?,
                run: r.get(1)?,
                grant: r.get(2)?,
            })
        },
    )?)
}
pub fn busy(db: &Store, id: &str) -> Result<bool> {
    Ok(db.connection().query_row(
        "SELECT EXISTS(SELECT 1 FROM runs WHERE agent=?
         AND phase NOT IN ('succeeded','failed','cancelled','lost'))",
        [id],
        |row| row.get(0),
    )?)
}

pub fn pending(db: &Store, agent: &str, now: i64) -> Result<Option<(i64, u8)>> {
    // Never coalesce across a human message. Deliver one human at a time
    // and preserve the agent-only cooldown when no human is waiting.
    Ok(db
        .connection()
        .query_row(
            "WITH queue AS (
           SELECT id,hops,sender_run IS NULL AS human,coalesce(w.at,0) AS last
           FROM messages m LEFT JOIN receipts r ON m.id=r.message
           LEFT JOIN wakes w ON m.destination=w.agent
           WHERE destination=?1 AND r.message IS NULL AND m.id>coalesce(w.high,0)
         ), first AS (SELECT min(id) AS boundary FROM queue WHERE human)
         SELECT max(id),min(hops) FROM queue,first
         WHERE (boundary IS NULL AND last<=?2-60) OR id<boundary
            OR (id=boundary AND id=(SELECT min(id) FROM queue))
         HAVING count(*)>0",
            params![agent, now],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

pub struct Letter {
    pub conversation: Option<String>,
    pub human: String,
    pub body: String,
    pub thread: Option<String>,
}
pub fn letter(db: &Store, agent: &str, id: i64) -> Result<Option<Letter>> {
    Ok(db
        .connection()
        .query_row(
            "SELECT source,body,CASE WHEN c.root IS NULL THEN t.thread ELSE c.thread END,c.conversation
         FROM messages m LEFT JOIN human_conversations c ON c.root=coalesce(m.root,m.id)
         LEFT JOIN human_threads t
         ON t.agent=m.destination AND t.human=m.source
         WHERE m.id=? AND destination=? AND sender_run IS NULL",
            params![id, agent],
            |r| {
                Ok(Letter {
                    human: r.get(0)?,
                    body: r.get(1)?,
                    thread: r.get(2)?,
                    conversation: r.get(3)?,
                })
            },
        )
        .optional()?)
}
pub fn accepted(db: &Store, agent: &str, run: &str, id: i64) -> Result<usize> {
    Ok(db.connection().execute(
        "INSERT OR IGNORE INTO receipts(message,reader_run)
      SELECT id,? FROM messages WHERE id=? AND destination=? AND sender_run IS NULL",
        params![run, id, agent],
    )?)
}
pub fn notified(db: &Store, agent: &str, high: i64, at: i64) -> Result<()> {
    db.connection().execute("INSERT INTO wakes VALUES(?,?,?) ON CONFLICT(agent) DO UPDATE SET high=excluded.high,at=excluded.at WHERE excluded.high>high",params![agent,high,at])?;
    Ok(())
}
pub fn seed(db: &Store, key: &str, docs: &Documents) -> Result<()> {
    let data = serde_json::to_string(docs)?;
    ensure!(
        data.len() <= 524288,
        crate::feedback::Invalid::Input("Keep the encoded initial memory within 524288 bytes.")
    );
    for (p, v) in docs {
        ensure!(
            !v.contains('\0')
                && !p.contains(".md/")
                && p.ends_with(".md")
                && !p.starts_with("tasks/")
                && !p.starts_with("task/")
                && p.split('/').all(|s| !s.is_empty()
                    && !s.starts_with('.')
                    && !s.contains('\\')
                    && s.len() <= 255
                    && !s.chars().any(char::is_control))
                && v.chars().count()
                    <= match p.as_str() {
                        "MEMORY.md" => 4096,
                        "PERSONALITY.md" => 1024,
                        _ => 32768,
                    },
            crate::feedback::Invalid::Input("Use relative .md paths outside tasks and omit NUL characters. Limit PERSONALITY.md to 1024 characters, MEMORY.md to 4096 and other files to 32768.")
        );
    }
    db.connection()
        .execute("INSERT INTO seeds VALUES(?,?)", params![key, data])?;
    Ok(())
}
