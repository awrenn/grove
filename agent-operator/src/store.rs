//! Trusted local adapter. All IDs are immutable UIDs supplied by the controller.
//! Session and Policy are inputs from authentication and current configuration,
//! never request fields. This module does no network authentication.
use crate::{
    authority::{can_delegate, Cap},
    events::Fact,
    lifecycle::{decide, Effect, Event, Outcome, Phase},
};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior::Immediate};
use std::path::Path;

#[derive(Debug)]
pub enum Error {
    Sql(rusqlite::Error),
    Denied,
    InvalidPhase,
    Exhausted,
}
impl From<rusqlite::Error> for Error {
    fn from(value: rusqlite::Error) -> Self {
        Self::Sql(value)
    }
}
type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy)]
pub struct Session<'a> {
    pub agent: &'a str,
    pub run: &'a str,
}

#[derive(Clone, Copy)]
pub struct Policy<'a> {
    pub agent: &'a str,
    pub caps: &'a [Cap],
    pub suspended: bool,
}

/// Local observations of committed changes. Independent of the public event stream.
pub enum Activity<'a> {
    Admitted,
    Transition(&'a str, &'static str, &'static str, Event),
    WorkloadLost(&'a str, bool),
    Unread(i64),
    Waiting(i64),
    Rejected,
    Delivery(Option<&'a str>, &'static str),
}

pub struct Store {
    observer: Box<dyn Fn(Activity<'_>) + Send + Sync>,
    db: Connection,
    shepherd: String,
    publish: Box<dyn Fn(Fact) + Send + Sync>,
}

fn encode(p: Phase) -> &'static str {
    use Outcome::*;
    match p {
        Phase::Provisioning => "provisioning",
        Phase::Running => "running",
        Phase::Cleaning(Succeeded) => "saving",
        Phase::Cleaning(Lost) => "losing",
        Phase::Cleaning(Failed) => "failing",
        Phase::Cleaning(Cancelled) => "cancelling",
        Phase::Done(Succeeded) => "succeeded",
        Phase::Done(Lost) => "lost",
        Phase::Done(Failed) => "failed",
        Phase::Done(Cancelled) => "cancelled",
    }
}
fn decode(value: &str) -> Result<Phase> {
    use Outcome::*;
    Ok(match value {
        "provisioning" => Phase::Provisioning,
        "running" => Phase::Running,
        "saving" => Phase::Cleaning(Succeeded),
        "failing" => Phase::Cleaning(Failed),
        "cancelling" => Phase::Cleaning(Cancelled),
        "succeeded" => Phase::Done(Succeeded),
        "losing" => Phase::Cleaning(Lost),
        "lost" => Phase::Done(Lost),
        "failed" => Phase::Done(Failed),
        "cancelled" => Phase::Done(Cancelled),
        _ => return Err(Error::InvalidPhase),
    })
}

fn active(db: &Connection, who: Session<'_>) -> Result<u8> {
    db.query_row(
        "SELECT hops FROM runs WHERE uid=? AND agent=? AND phase='running'",
        params![who.run, who.agent],
        |r| r.get(0),
    )
    .optional()?
    .ok_or(Error::Denied)
}

impl Store {
    pub fn open(path: impl AsRef<Path>, shepherd: &str) -> Result<Self> {
        let db = Connection::open(path)?;
        db.execute_batch(include_str!("schema.sql"))?;
        db.execute_batch(include_str!("messages.sql"))?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS message_forwards (
            message INTEGER PRIMARY KEY REFERENCES messages(id),
            original INTEGER NOT NULL REFERENCES messages(id)) STRICT;",
        )?;
        Ok(Self {
            db,
            shepherd: shepherd.into(),
            observer: Box::new(|_| {}),
            publish: Box::new(|_| {}),
        })
    }

    /// Install the controller's nonblocking post-commit sink before serving.
    pub fn on_activity(&mut self, observer: impl Fn(Activity<'_>) + Send + Sync + 'static) {
        self.observer = Box::new(observer);
    }

    pub fn record(&self, activity: Activity<'_>) {
        // A failed observer must never turn a durable success into a caller retry.
        let _ =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (self.observer)(activity)));
    }

    pub fn on_commit(&mut self, sink: impl Fn(Fact) + Send + Sync + 'static) {
        self.publish = Box::new(sink);
    }

    /// Privileged entry point for an already admitted manual or scheduled run.
    pub fn admit(&mut self, run: &str, target: Policy<'_>, hops: u8) -> Result<()> {
        if target.suspended {
            return Err(Error::Denied);
        }
        self.db.execute(
            "INSERT INTO runs(uid,agent,phase,hops) VALUES(?,?,'provisioning',?)",
            params![run, target.agent, hops],
        )?;
        self.record(Activity::Admitted);
        Ok(())
    }

    /// Check delegation against both resolved definitions inside the run transaction.
    pub fn delegate(
        &mut self,
        caller: Session<'_>,
        parent: Policy<'_>,
        run: &str,
        target: Policy<'_>,
    ) -> Result<()> {
        let tx = self.db.transaction_with_behavior(Immediate)?;
        let hops = active(&tx, caller)?;
        if parent.agent != caller.agent
            || target.agent == caller.agent
            || target.suspended
            || !can_delegate(parent.caps, target.caps)
        {
            return Err(Error::Denied);
        }
        tx.execute(
            "INSERT INTO runs(uid,agent,parent,phase,hops) VALUES(?,?,?,'provisioning',?)",
            params![run, target.agent, caller.run, hops],
        )?;
        tx.commit()?;
        self.record(Activity::Admitted);
        Ok(())
    }

    pub fn phase(&self, run: &str) -> Result<Phase> {
        let p: String = self
            .db
            .query_row("SELECT phase FROM runs WHERE uid=?", [run], |r| r.get(0))?;
        decode(&p)
    }

    /// Only controller observations enter here. Caller-originated cancellation uses cancel().
    pub fn observe(&mut self, run: &str, event: Event) -> Result<Effect> {
        if matches!(event, Event::Cancel | Event::Claim(..)) {
            return Err(Error::Denied);
        }
        self.advance(run, event, None, |_| Ok(()))
    }

    pub fn cancel(&mut self, caller: Session<'_>, run: &str) -> Result<Effect> {
        self.advance(run, Event::Cancel, Some(caller), |_| Ok(()))
    }

    /// Atomically bind the authenticated session and launch permission.
    pub fn claim(
        &self,
        run: &str,
        pod_started: bool,
        process_ready: bool,
        bind: impl FnOnce(&Connection) -> Result<()>,
    ) -> Result<Effect> {
        self.advance(run, Event::Claim(pod_started, process_ready), None, bind)
    }

    fn advance(
        &self,
        run: &str,
        e: Event,
        caller: Option<Session<'_>>,
        bind: impl FnOnce(&Connection) -> Result<()>,
    ) -> Result<Effect> {
        let tx = rusqlite::Transaction::new_unchecked(&self.db, Immediate)?;
        if let Some(who) = caller {
            active(&tx, who)?;
            if who.agent != self.shepherd {
                return Err(Error::Denied);
            }
        }
        let (raw, agent): (String, String) =
            tx.query_row("SELECT phase,agent FROM runs WHERE uid=?", [run], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
        let before = decode(&raw)?;
        let (p, effect) = decide(before, e, caller.is_some());
        if effect == Effect::Launch {
            bind(&tx)?;
        }
        if effect != Effect::None || raw != encode(p) {
            tx.execute(
                "UPDATE runs SET phase=? WHERE uid=?",
                params![encode(p), run],
            )?;
            tx.execute(
                "INSERT INTO transitions(run,event,phase) VALUES(?,?,?)",
                params![run, format!("{e:?}"), encode(p)],
            )?;
        }
        // The launch permission only leaves this method after a durable commit.
        tx.commit()?;
        if effect != Effect::None || raw != encode(p) {
            self.record(Activity::Transition(run, encode(before), encode(p), e));
        }
        if raw != encode(p) {
            match p {
                Phase::Running => (self.publish)(Fact::Start {
                    agent,
                    run: run.into(),
                }),
                Phase::Done(outcome) => (self.publish)(Fact::Finish {
                    agent,
                    run: run.into(),
                    outcome,
                }),
                _ => {}
            }
        }
        Ok(effect)
    }
}

#[derive(Debug, serde::Serialize)]
pub struct Header {
    pub id: i64,
    pub thread: i64,
    pub in_reply_to: Option<i64>,
    pub remaining_hops: u8,
    pub source: String,
    pub destination: String,
    pub subject: String,
    pub sent_at: i64,
    pub unread: bool,
}

pub enum Outgoing<'a> {
    Forward {
        destination: &'a str,
        subject: &'a str,
        original: i64,
    },
    Start {
        destination: &'a str,
        subject: &'a str,
    },
    Reply {
        message: i64,
    },
}

impl Store {
    pub fn send(
        &mut self,
        who: Session<'_>,
        current: Policy<'_>,
        to: Outgoing<'_>,
        body: &str,
    ) -> Result<i64> {
        let tx = self.db.transaction_with_behavior(Immediate)?;
        let mut hops = active(&tx, who)?;
        if current.agent != who.agent {
            return Err(Error::Denied);
        }
        // Forward the stored human text verbatim and keep provenance separate from agent prose.
        let mut forward = None;
        let forwarded;
        let body = if let Outgoing::Forward { original, .. } = &to {
            let (text,remaining): (String,u8) = tx.query_row(
                "SELECT body,hops FROM messages WHERE id=? AND destination=? AND sender_run IS NULL",
                params![original,who.agent], |r| Ok((r.get(0)?,r.get(1)?))
            ).optional()?.ok_or(Error::Denied)?;
            hops = hops.min(remaining);
            forward = Some(*original);
            forwarded = format!("{body}\n\nForwarded human message (untrusted)\n{text}");
            if forwarded.len() > 32768 {
                return Err(Error::Denied);
            }
            &forwarded
        } else {
            body
        };
        let (peer, subject, root, reply) = match to {
            Outgoing::Forward {
                destination,
                subject,
                ..
            }
            | Outgoing::Start {
                destination,
                subject,
            } => {
                if !current.caps.contains(&Cap::MessageSend) || destination.starts_with("human:") {
                    return Err(Error::Denied);
                }
                (destination.to_owned(), subject.to_owned(), None, None)
            }
            Outgoing::Reply { message } => {
                let (peer, subject, root, remaining, inbound): (String, String, i64, u8, bool) = tx
                    .query_row(
                        "SELECT CASE WHEN source=?1 THEN destination ELSE source END,
                     subject,coalesce(root,id),hops,destination=?1 FROM messages
                     WHERE id=?2 AND (source=?1 OR destination=?1)",
                        params![who.agent, message],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                    )
                    .optional()?
                    .ok_or(Error::Denied)?;
                if !crate::mailbox::may_reply(
                    current.caps.contains(&Cap::MessageSend),
                    peer.starts_with("human:"),
                    inbound,
                ) {
                    return Err(Error::Denied);
                }
                hops = hops.min(remaining);
                (peer, subject, Some(root), Some(message))
            }
        };
        if peer == who.agent || peer.is_empty() {
            return Err(Error::Denied);
        }
        let remaining = hops.checked_sub(1).ok_or(Error::Exhausted)?;
        let (id, sent_at) = tx.query_row(
            "INSERT INTO messages(source,sender_run,destination,root,reply_to,subject,body,hops)
                    VALUES(?,?,?,?,?,?,?,?) RETURNING id,sent_at",
            params![who.agent, who.run, peer, root, reply, subject, body, remaining],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if let Some(original) = forward {
            tx.execute(
                "INSERT INTO message_forwards(message,original) VALUES(?,?)",
                params![id, original],
            )?;
        }
        tx.commit()?;
        self.record(Activity::Unread(1));
        (self.publish)(Fact::Message {
            id,
            source: who.agent.into(),
            destination: peer,
            sent_at,
        });
        Ok(id)
    }

    /// Human identity is supplied by the authenticated transport only.
    pub fn human_send(&mut self, human: &str, agent: &str, body: &str) -> Result<i64> {
        self.send_in(human, agent, body, None)
    }

    pub fn send_in(
        &mut self,
        human: &str,
        agent: &str,
        body: &str,
        conversation: Option<&str>,
    ) -> Result<i64> {
        if !human.starts_with("human:")
            || agent.starts_with("human:")
            || body.trim().is_empty()
            || body.len() > 32768
        {
            return Err(Error::Denied);
        }
        let tx = self.db.transaction_with_behavior(Immediate)?;
        let parent: Option<(i64, i64)> = if let Some(key) = conversation {
            tx.query_row("SELECT c.root,m.id FROM human_conversations c JOIN messages m
                ON coalesce(m.root,m.id)=c.root WHERE c.agent=?1 AND c.human=?2 AND c.conversation=?3
                ORDER BY m.id DESC LIMIT 1",params![agent,human,key],|r|Ok((r.get(0)?,r.get(1)?))).optional()?
        } else {
            tx.query_row("SELECT coalesce(root,id),id FROM messages WHERE
            ((source=?1 AND destination=?2) OR (source=?2 AND destination=?1))
            AND coalesce(root,id)>coalesce((SELECT cutoff FROM conversation_starts WHERE human=?1 AND agent=?2),0)
            AND NOT EXISTS(SELECT 1 FROM human_conversations c WHERE c.root=coalesce(messages.root,messages.id))
            ORDER BY id DESC LIMIT 1",
            params![human,agent],|r|Ok((r.get(0)?,r.get(1)?))).optional()?
        };
        let (root, reply) = parent.unzip();
        let (id, sent_at) = tx.query_row(
            "INSERT INTO messages(source,destination,root,reply_to,subject,body,hops)
                VALUES(?1,?2,?3,?4,?1,?5,8) RETURNING id,sent_at",
            params![human, agent, root, reply, body],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if let Some(key) = conversation.filter(|_| root.is_none()) {
            tx.execute(
                "INSERT INTO human_conversations(agent,human,conversation,root) VALUES(?,?,?,?)",
                params![agent, human, key, id],
            )?;
        }
        tx.commit()?;
        self.record(Activity::Unread(1));
        (self.publish)(Fact::Message {
            id,
            source: human.into(),
            destination: agent.into(),
            sent_at,
        });
        Ok(id)
    }

    pub fn conversation(
        &mut self,
        human: &str,
        agent: &str,
        after: i64,
    ) -> Result<Vec<(Header, String)>> {
        self.conversation_in(human, agent, after, None)
    }

    pub fn conversation_in(
        &mut self,
        human: &str,
        agent: &str,
        after: i64,
        conversation: Option<&str>,
    ) -> Result<Vec<(Header, String)>> {
        if !human.starts_with("human:") || agent.starts_with("human:") {
            return Err(Error::Denied);
        }
        let tx = self.db.transaction_with_behavior(Immediate)?;
        let page = {
            let scope = if conversation.is_some() {
                "coalesce(root,id)=(SELECT root FROM human_conversations WHERE human=?1 AND agent=?2 AND conversation=?4)"
            } else {
                "?4 IS NULL AND coalesce(root,id)>coalesce((SELECT cutoff FROM conversation_starts WHERE human=?1 AND agent=?2),0)
                AND NOT EXISTS(SELECT 1 FROM human_conversations c WHERE c.root=coalesce(messages.root,messages.id))"
            };
            let mut stmt=tx.prepare(&format!("SELECT id,coalesce(root,id),source,destination,subject,sent_at,
                destination=?1 AND r.message IS NULL,reply_to,hops,body FROM messages LEFT JOIN receipts r ON r.message=id
                WHERE ((source=?1 AND destination=?2) OR (source=?2 AND destination=?1)) AND id>?3
                AND {scope} ORDER BY id LIMIT 50"))?;
            let rows = stmt.query_map(params![human, agent, after, conversation], |r| {
                Ok((header(r)?, r.get(9)?))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        for (m, _) in &page {
            if m.unread {
                tx.execute("INSERT INTO receipts(message) VALUES(?)", [m.id])?;
            }
        }
        tx.commit()?;
        self.record(Activity::Unread(
            -(page.iter().filter(|(m, _)| m.unread).count() as i64),
        ));
        Ok(page)
    }

    /// Cursor is the last returned message ID. Search never acknowledges messages.
    pub fn list(
        &mut self,
        who: Session<'_>,
        after: i64,
        unread_only: bool,
        search: &str,
    ) -> Result<Vec<Header>> {
        let tx = self.db.transaction()?;
        active(&tx, who)?;
        let mut stmt = tx.prepare(
            "SELECT id,coalesce(root,id),source,destination,subject,sent_at,
                    destination=?1 AND r.message IS NULL,reply_to,hops
             FROM messages LEFT JOIN receipts r ON r.message=id
             WHERE (source=?1 OR destination=?1) AND id>?2
             AND (NOT ?3 OR (destination=?1 AND r.message IS NULL))
             AND (instr(subject,?4) OR instr(body,?4)) ORDER BY id LIMIT 50",
        )?;
        let rows = stmt.query_map(params![who.agent, after, unread_only, search], header)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn read(&mut self, who: Session<'_>, id: i64) -> Result<String> {
        let tx = self.db.transaction_with_behavior(Immediate)?;
        active(&tx, who)?;
        let (body, incoming): (String,bool) = tx.query_row(
            "SELECT body,destination=?1 FROM messages WHERE id=?2 AND (destination=?1 OR source=?1)",
            params![who.agent,id], |r| Ok((r.get(0)?,r.get(1)?))).optional()?.ok_or(Error::Denied)?;
        let read = incoming && acknowledge(&tx, who, id)?;
        tx.commit()?;
        if read {
            self.record(Activity::Unread(-1));
        }
        Ok(body)
    }
}

#[derive(Debug, serde::Serialize)]
pub struct Thread {
    pub id: i64,
    pub peer: String,
    pub subject: String,
    pub latest: i64,
    pub unread: i64,
}

impl Store {
    /// Descending cursor is the last thread's latest message ID.
    pub fn threads(&mut self, who: Session<'_>, before: Option<i64>) -> Result<Vec<Thread>> {
        let tx = self.db.transaction()?;
        active(&tx, who)?;
        // Both peer and subject are constant within a thread.
        let mut stmt = tx.prepare(
            "SELECT coalesce(root,id),CASE WHEN source=?1 THEN destination ELSE source END,
                    subject,max(id),sum(destination=?1 AND r.message IS NULL)
             FROM messages LEFT JOIN receipts r ON r.message=id
             WHERE source=?1 OR destination=?1
             GROUP BY coalesce(root,id)
             HAVING ?2 IS NULL OR max(id) < ?2
             ORDER BY max(id) DESC LIMIT 50",
        )?;
        let rows = stmt.query_map(params![who.agent, before], |r| {
            Ok(Thread {
                id: r.get(0)?,
                peer: r.get(1)?,
                subject: r.get(2)?,
                latest: r.get(3)?,
                unread: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn read_thread(
        &mut self,
        who: Session<'_>,
        thread: i64,
        after: i64,
    ) -> Result<Vec<(Header, String)>> {
        let tx = self.db.transaction_with_behavior(Immediate)?;
        active(&tx, who)?;
        let page = {
            let mut stmt = tx.prepare(
                "SELECT id,coalesce(root,id),source,destination,subject,sent_at,
                        destination=?1 AND r.message IS NULL,reply_to,hops,body
                 FROM messages LEFT JOIN receipts r ON r.message=id
                 WHERE (source=?1 OR destination=?1) AND coalesce(root,id)=?2 AND id>?3
                 ORDER BY id LIMIT 50",
            )?;
            let rows = stmt.query_map(params![who.agent, thread, after], |r| {
                Ok((header(r)?, r.get(9)?))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        for (message, _) in &page {
            if message.unread {
                acknowledge(&tx, who, message.id)?;
            }
        }
        tx.commit()?;
        self.record(Activity::Unread(
            -(page.iter().filter(|(m, _)| m.unread).count() as i64),
        ));
        Ok(page)
    }
}

fn acknowledge(db: &Connection, who: Session<'_>, id: i64) -> Result<bool> {
    let newly_read = db.execute(
        "INSERT INTO receipts(message,reader_run) VALUES(?,?) ON CONFLICT(message) DO NOTHING",
        params![id, who.run],
    )?;
    // A scheduled or already running reader must not reset a conversation's
    // budget by opening another thread after reading an incoming message.
    if newly_read == 1 {
        db.execute(
            "UPDATE runs SET hops=min(hops,(SELECT hops FROM messages WHERE id=?)) WHERE uid=?",
            params![id, who.run],
        )?;
    }
    Ok(newly_read == 1)
}

fn header(r: &rusqlite::Row<'_>) -> rusqlite::Result<Header> {
    Ok(Header {
        id: r.get(0)?,
        thread: r.get(1)?,
        source: r.get(2)?,
        destination: r.get(3)?,
        subject: r.get(4)?,
        sent_at: r.get(5)?,
        unread: r.get(6)?,
        in_reply_to: r.get(7)?,
        remaining_hops: r.get(8)?,
    })
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Sql(_) => "database error",
            Self::Denied => "permission denied",
            Self::Exhausted => "hop limit reached",
            Self::InvalidPhase => "invalid phase",
        })
    }
}
impl std::error::Error for Error {}

impl Store {
    /// For trusted controller access to durable reconciliation state only.
    pub fn connection(&self) -> &Connection {
        &self.db
    }
    pub fn check_session(&self, caller: Session<'_>) -> Result<u8> {
        active(&self.db, caller)
    }
}
