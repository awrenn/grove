//! Durable runtime handoffs. The sandbox holds no operator filesystem mounts.
use crate::{db, reconcile::now};
use agent_operator::{
    lifecycle::Outcome,
    status::{self, Instance, Invocation, Mode, Progress, Receipt, Runtime},
    store::{Activity, Store},
};
use anyhow::{ensure, Context, Result};
use rusqlite::params;
use rusqlite::OptionalExtension;
use serde_json::{json, Value};
use uuid::Uuid;
pub fn uuid(id: &str) -> Result<u128> {
    Ok(Uuid::parse_str(id)?.as_u128())
}
pub fn instance(sandbox: &str, process: &str) -> Result<Instance> {
    Ok(Instance {
        sandbox: uuid(sandbox)?,
        process: uuid(process)?,
    })
}
pub fn mail(db: &Store, agent: &str, high: i64) -> Result<Value> {
    let mut input = json!({"message":high});
    if let Some(letter) = db::letter(db, agent, high)? {
        input["source"] = json!(letter.human);
        input["body"] = json!(letter.body);
        input["thread"] = json!(letter.thread);
    }
    Ok(input)
}
fn acknowledge(db: &Store, agent: &str, run: &str, high: i64, ack: &Value) -> Result<usize> {
    if let Some(letter) = db::letter(db, agent, high)? {
        let thread = ack["thread"].as_str().context("missing conversation")?;
        ensure!(
            !thread.is_empty()
                && thread.len() <= 128
                && letter.thread.as_deref().is_none_or(|t| t == thread),
            "wrong conversation"
        );
        db.connection().execute("INSERT INTO human_threads(agent,human,thread) VALUES(?,?,?) ON CONFLICT(agent,human) DO NOTHING",params![agent,letter.human,thread])?;
        return db::accepted(db, agent, run, high);
    }
    Ok(0)
}

pub fn inbox(
    db: &Store,
    agent: &str,
    run: &str,
    current: Option<Instance>,
    drain: bool,
) -> Result<bool> {
    let conn = db.connection();
    let mut stmt=conn.prepare("SELECT id,message,sandbox,process,accepted,phase FROM deliveries WHERE run=? AND phase IN ('running','unknown')")?;
    let mut busy = false;
    let mut unaccepted = false;
    for row in stmt.query_map([run], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, bool>(4)?,
            r.get::<_, String>(5)?,
        ))
    })? {
        let (id, high, sandbox, process, accepted, phase) = row?;
        let inv = Invocation {
            agent: uuid(agent)?,
            run: uuid(&id)?,
            instance: instance(&sandbox, &process)?,
            mode: Mode::Persistent,
        };
        let result = conn
            .query_row("SELECT result FROM handoffs WHERE id=?", [&id], |r| {
                r.get::<_, Option<String>>(0)
            })
            .optional()?
            .flatten()
            .map(|v| serde_json::from_str::<Value>(&v))
            .transpose()?;
        let receipt = if let Some(v) = result {
            ensure!(v["run"] == run && v["message"] == high, "wrong delivery");
            let field = |key: &str| v[key].as_str().context("missing identity");
            Some(Receipt {
                agent: uuid(field("agent")?)?,
                run: uuid(field("id")?)?,
                instance: instance(field("sandbox")?, field("process")?)?,
                outcome: if v["success"] == true {
                    Outcome::Succeeded
                } else {
                    Outcome::Failed
                },
            })
        } else {
            None
        };
        let observed = if current == Some(inv.instance) {
            Runtime::Ready(inv.instance)
        } else {
            Runtime::Lost(inv.instance)
        };
        let prior = if phase == "unknown" {
            Progress::Unknown
        } else {
            Progress::InFlight
        };
        let next = status::observe(inv, prior, observed, receipt);
        let state = match next {
            Progress::InFlight => {
                busy = true;
                unaccepted |= !accepted;
                continue;
            }
            Progress::Unknown => "unknown",
            Progress::Finished(Outcome::Succeeded) => "succeeded",
            Progress::Finished(_) => "failed",
        };
        conn.execute(
            "UPDATE deliveries SET phase=?,ended=coalesce(ended,unixepoch()) WHERE id=?",
            params![state, id],
        )?;
        db.record(Activity::Delivery(Some(&phase), state));
    }
    drop(stmt);
    if let Some(instance) = current.filter(|_| !drain && !unaccepted) {
        if let Some((high, hops)) = db::pending(db, agent, now())? {
            let id = Uuid::new_v4().to_string();
            let tx = conn.unchecked_transaction()?;
            tx.execute(
                "INSERT INTO deliveries(id,run,message,sandbox,process) VALUES(?,?,?,?,?)",
                params![
                    id,
                    run,
                    high,
                    Uuid::from_u128(instance.sandbox).to_string(),
                    Uuid::from_u128(instance.process).to_string()
                ],
            )?;
            tx.execute(
                "UPDATE runs SET hops=min(hops,?) WHERE uid=?",
                params![hops, run],
            )?;
            db::notified(db, agent, high, now())?;
            tx.commit()?;
            db.record(Activity::Delivery(None, "running"));
            notify(run);
            return inbox(db, agent, run, current, true);
        }
    }
    Ok(busy)
}

use agent_operator::identity::{advance, Delivery};
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    Json,
};
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
};
use tokio::sync::watch;

// One wake source per connected runtime. Subscribe before reading its durable queue.
static CHANGES: LazyLock<Mutex<HashMap<String, watch::Sender<()>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

struct Subscription(String, watch::Receiver<()>);
impl Subscription {
    fn open(run: &str) -> Self {
        let mut sources = CHANGES.lock().unwrap();
        Self(
            run.into(),
            sources
                .entry(run.into())
                .or_insert_with(|| watch::channel(()).0)
                .subscribe(),
        )
    }
}
impl Drop for Subscription {
    fn drop(&mut self) {
        let mut sources = CHANGES.lock().unwrap();
        if sources
            .get(&self.0)
            .is_some_and(|tx| tx.receiver_count() == 1)
        {
            sources.remove(&self.0);
        } else {
            // Drop the receiver under the same lock as the count check.
            self.1 = watch::channel(()).1;
        }
    }
}
pub(crate) fn notify(run: &str) {
    if let Some(tx) = CHANGES.lock().unwrap().get(run) {
        tx.send_replace(());
    }
}

pub(crate) fn session(db: &Store, token: &str, b: &Value) -> Result<Value> {
    ensure!(
        token.starts_with("rt1.") && token.len() == 68,
        "runtime credential required"
    );
    let conn = db.connection();
    let run = b["run"].as_str().context("run")?;
    let op = b["op"].as_str().context("operation")?;
    let (agent,launch,claimed,sandbox,process,pod):(String,String,bool,Option<String>,Option<String>,Option<String>)=conn.query_row(
        "SELECT agent,launch,claimed,sandbox,process,b.pod FROM runtime_sessions s JOIN runs r ON r.uid=s.run JOIN runtime t ON t.run=s.run JOIN workloads w ON w.run=s.run LEFT JOIN bootstrap b ON b.run=s.run
         WHERE s.run=? AND s.digest=? AND w.lost=0 AND
         ((r.phase='provisioning' AND s.claimed=0 AND ?='launch' AND b.deadline>unixepoch()) OR
          (r.phase='running' AND t.expires>unixepoch()))",
        params![run,crate::resources::hash(token),op],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?)))?;
    let mut launch: Value = serde_json::from_str(&launch)?;
    ensure!(
        launch["run"] == run && launch["agent"] == agent,
        "invalid launch"
    );
    if op == "launch" {
        ensure!(!claimed, "already launched");
        let high = launch["wake"]["message"].as_i64();
        let effect = db.claim(
            run,
            pod.is_some(),
            sandbox.is_some() && process.is_some(),
            |tx| {
                // Recheck the attempt and its deadline inside the write transaction.
                let changed = tx.execute(
                    "UPDATE runtime_sessions SET claimed=1
                     WHERE run=?1 AND digest=?2 AND claimed=0 AND EXISTS (
                       SELECT 1 FROM bootstrap b JOIN workloads w ON b.run=w.run
                       WHERE b.run=?1 AND b.deadline>unixepoch() AND b.pod=?3
                       AND w.sandbox=?4 AND w.process=?5 AND w.lost=0)",
                    params![run, crate::resources::hash(token), pod, sandbox, process],
                )?;
                if changed != 1 {
                    return Err(agent_operator::store::Error::Denied);
                }
                tx.execute(
                    "UPDATE runtime SET expires=unixepoch()+300,retry=0 WHERE run=?",
                    [run],
                )?;
                tx.execute("DELETE FROM bootstrap WHERE run=?", [run])?;
                if let Some(high) = high {
                    tx.execute(
                        "INSERT INTO wakes VALUES(?,?,unixepoch()) ON CONFLICT(agent)
                         DO UPDATE SET high=excluded.high,at=excluded.at WHERE excluded.high>high",
                        params![agent, high],
                    )?;
                }
                Ok(())
            },
        )?;
        if effect != agent_operator::lifecycle::Effect::Launch {
            return Ok(json!({"starting":true}));
        }
        launch["sandbox"] = json!(sandbox);
        launch["process"] = json!(process);
        return Ok(launch);
    }
    let (Some(sandbox), Some(process)) = (sandbox, process) else {
        anyhow::bail!("missing process")
    };
    ensure!(
        claimed && b["agent"] == agent && b["sandbox"] == sandbox && b["process"] == process,
        "foreign instance"
    );
    if launch["persistent"] == true {
        if let Some(reply) = crate::hosted::request(db, run, b)? {
            return Ok(reply);
        }
    }
    let tx = conn.unchecked_transaction()?;
    let mut receipts = 0;
    let persistent = launch["persistent"] == true;
    let id = b["id"].as_str();
    // Only persist protocol fields. Workload-supplied evidence cannot stand in
    // for execution history, including on persistent delivery handoffs.
    let body = if matches!(op, "result" | "accept") {
        let mut receipt = json!({});
        for key in [
            "op",
            "agent",
            "run",
            "sandbox",
            "process",
            "id",
            "message",
            "thread",
            "success",
            "answer",
            "failure",
            "memory_changes",
            "journal_today",
        ] {
            if let Some(value) = b.get(key) {
                ensure!(
                    !value.is_array() && !value.is_object(),
                    "invalid receipt field"
                );
                receipt[key] = value.clone();
            }
        }
        receipt.to_string()
    } else {
        b.to_string()
    };
    // A persistent runtime can subscribe only after proving the exact live
    // sandbox and process. Opted-in services use the first subscription as
    // their readiness barrier, including across an operator restart.
    let mut readiness_changed = op == "events"
        && persistent
        && tx.execute(
            "INSERT OR IGNORE INTO runtime_ready(run,sandbox,process) VALUES(?,?,?)",
            params![run, sandbox, process],
        )? == 1;
    let out = match op {
        "activity" if persistent && launch["sleepPolicy"] == "Inactive" => {
            let busy = b["busy"].as_bool().context("missing activity")?;
            let seconds = launch["idleSeconds"]
                .as_i64()
                .context("missing idle interval")?;
            let deadline = (!busy).then(|| now() + seconds);
            // Duplicate reports (including retries after a lost reply) never extend the timer.
            readiness_changed = tx.execute(
                "INSERT INTO runtime_activity(run,agent,idle_until) VALUES(?,?,?)
                 ON CONFLICT(run) DO UPDATE SET idle_until=excluded.idle_until
                 WHERE (runtime_activity.idle_until IS NULL) <> (excluded.idle_until IS NULL)",
                params![run, agent, deadline],
            )? == 1;
            json!({})
        }
        "ready" | "unready" if persistent => {
            let service = b["service"].as_str().context("missing service")?;
            ensure!(
                launch["reportedServices"]
                    .as_array()
                    .is_some_and(|names| names.iter().any(|name| name == service)),
                "unassigned service"
            );
            readiness_changed = if op == "ready" {
                tx.execute(
                    "INSERT INTO service_readiness(run,service,sandbox,process)
                    VALUES(?1,?2,?3,?4) ON CONFLICT(run,service) DO UPDATE SET
                    sandbox=?3,process=?4 WHERE sandbox<>?3 OR process<>?4",
                    params![run, service, sandbox, process],
                )? == 1
            } else {
                tx.execute("DELETE FROM service_readiness WHERE run=? AND service=? AND sandbox=? AND process=?",
                    params![run, service, sandbox, process])? == 1
            };
            json!({})
        }
        "events" if persistent => {
            if b["schedules"] == true {
                readiness_changed |=
                    tx.execute("INSERT OR IGNORE INTO resident_schedules VALUES(?)", [run])? == 1;
            }
            let next=tx.query_row("SELECT d.id FROM deliveries d LEFT JOIN handoffs h ON h.id=d.id WHERE d.run=? AND sandbox=? AND process=? AND phase='running' AND h.id IS NULL ORDER BY started LIMIT 1",params![run,sandbox,process],|r|r.get::<_,String>(0)).optional()?;
            json!({"id":crate::hosted::next(&tx,run)?.or(next)})
        }
        "accept" if !persistent => {
            let message = launch["wake"]["message"].as_i64().context("no wake")?;
            ensure!(b["message"] == message, "wrong wake");
            ensure!(tx.execute("UPDATE runtime_sessions SET wake_ack=? WHERE run=? AND (wake_ack IS NULL OR wake_ack=?1)",params![body,run])?==1,"conflicting ack");
            receipts = acknowledge(db, &agent, run, message, b)?;
            json!({})
        }
        "result" if !persistent => {
            ensure!(
                launch["wake"].is_null()
                    || tx
                        .prepare(
                            "SELECT 1 FROM runtime_sessions WHERE run=? AND wake_ack IS NOT NULL"
                        )?
                        .exists([run])?
                    || b["failure"].is_string(),
                "missing acceptance"
            );
            ensure!(
                tx.execute(
                    "UPDATE runtime SET receipt=? WHERE run=? AND (receipt IS NULL OR receipt=?1)",
                    params![body, run]
                )? == 1,
                "conflicting result"
            );
            json!({})
        }
        _ if persistent => {
            let id = id.context("missing delivery")?;
            let (high,phase):(i64,String)=tx.query_row("SELECT message,phase FROM deliveries WHERE id=? AND run=? AND sandbox=? AND process=?",params![id,run,sandbox,process],|r|Ok((r.get(0)?,r.get(1)?)))?;
            let prior = tx
                .query_row(
                    "SELECT accepted,result FROM handoffs WHERE id=?",
                    [id],
                    |r| {
                        Ok((
                            r.get::<_, Option<String>>(0)?,
                            r.get::<_, Option<String>>(1)?,
                        ))
                    },
                )
                .optional()?;
            let state = match &prior {
                None => Delivery::Offered,
                Some((None, _)) => Delivery::Claimed,
                Some((_, None)) => Delivery::Accepted,
                _ => Delivery::Finished,
            };
            if op != "claim" {
                ensure!(b["message"] == high, "wrong message");
            }
            match op {
                "claim" => {
                    ensure!(
                        phase == "running"
                            && state == Delivery::Offered
                            && advance(state, Delivery::Claimed, true) == Delivery::Claimed,
                        "already claimed"
                    );
                    tx.execute("INSERT INTO handoffs(id) VALUES(?)", [id])?;
                    let mut v = mail(db, &agent, high)?;
                    for k in ["id", "agent", "run", "sandbox", "process"] {
                        v[k] = b[k].clone();
                    }
                    v
                }
                "accept" => {
                    if state == Delivery::Claimed
                        && advance(state, Delivery::Accepted, true) == Delivery::Accepted
                    {
                        receipts = acknowledge(db, &agent, run, high, b)?;
                        tx.execute(
                            "UPDATE handoffs SET accepted=? WHERE id=?",
                            params![body, id],
                        )?;
                        tx.execute("UPDATE deliveries SET accepted=1 WHERE id=?", [id])?;
                    } else {
                        ensure!(prior.and_then(|p| p.0) == Some(body), "conflicting ack");
                    }
                    json!({})
                }
                "result" => {
                    ensure!(b["success"].is_boolean(), "invalid outcome");
                    if state == Delivery::Accepted
                        && advance(state, Delivery::Finished, true) == Delivery::Finished
                    {
                        tx.execute("UPDATE handoffs SET result=? WHERE id=?", params![body, id])?;
                    } else {
                        ensure!(prior.and_then(|p| p.1) == Some(body), "conflicting result");
                    }
                    json!({})
                }
                _ => anyhow::bail!("invalid operation"),
            }
        }
        _ => anyhow::bail!("invalid operation"),
    };
    tx.commit()?;
    db.record(Activity::Unread(-(receipts as i64)));
    if readiness_changed || matches!(op, "accept" | "result") {
        let _ = crate::watch::AGENT_CHANGES.send(agent);
    }
    Ok(out)
}

// Subscribe before checking the claim. The signal carries no authority. An old
// request racing a replacement still has to pass the token and attempt checks.
pub(crate) async fn initial_response(app: &crate::App, token: &str, body: &Value) -> Result<Value> {
    let mut bound = (body["op"] == "launch").then(|| crate::runtime::bootstrap::BOUND.subscribe());
    let first = session(&*app.db.lock().await, token, body)?;
    if first["starting"] != true {
        return Ok(first);
    }
    let Some(rx) = &mut bound else {
        return Ok(first);
    };
    let wait = async {
        while let Ok(run) = rx.recv().await {
            if body["run"] == run {
                break;
            }
        }
    };
    if tokio::time::timeout(std::time::Duration::from_secs(4), wait)
        .await
        .is_err()
    {
        return Ok(first);
    }
    session(&*app.db.lock().await, token, body)
}

pub async fn endpoint(
    State(app): State<crate::App>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let Some(token) = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .map(str::to_owned)
    else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if body["op"] == "handoff" {
        let response = match crate::runtime::handoff::resolve(&*app.db.lock().await, &token, &body)
        {
            Ok(Some(v)) => Json(v).into_response(),
            Ok(None) => StatusCode::ACCEPTED.into_response(),
            Err(_) => StatusCode::FORBIDDEN.into_response(),
        };
        return ([(axum::http::header::CACHE_CONTROL, "no-store")], response).into_response();
    }
    if matches!(body["op"].as_str(), Some("identity" | "exchange")) {
        return crate::sts::endpoint(&app, crate::sts::Member::Agent, &token, body).await;
    }
    // Subscribe before reading SQLite to close the commit/subscribe race.
    let rx = (body["op"] == "events")
        .then(|| Subscription::open(body["run"].as_str().unwrap_or_default()));
    let Ok(mut initial) = initial_response(&app, &token, &body).await else {
        return StatusCode::FORBIDDEN.into_response();
    };
    // Add only to the authenticated response, never the persisted launch or receipt.
    // A transient signing failure must not lose an already claimed launch.
    if body["op"] == "launch" && initial.get("sandbox").is_some() && app.sts.is_some() {
        match crate::sts::launch(&app, &token, &initial).await {
            Ok(proof) => initial["identity"] = proof,
            Err(_) => eprintln!("workload identity unavailable at launch; renew via runtime"),
        }
        return (
            [(axum::http::header::CACHE_CONTROL, "no-store")],
            Json(initial),
        )
            .into_response();
    }
    let Some(rx) = rx else {
        return Json(initial).into_response();
    };
    let stream = futures_util::stream::unfold(
        (rx, Some(initial), app, body, token),
        |(mut rx, mut first, app, b, t)| async move {
            loop {
                let v = if let Some(v) = first.take() {
                    v
                } else {
                    rx.1.changed().await.ok()?;
                    session(&*app.db.lock().await, &t, &b).ok()?
                };
                if let Some(id) = v["id"].as_str() {
                    return Some((
                        Ok::<_, std::convert::Infallible>(Event::default().data(id)),
                        (rx, None, app, b, t),
                    ));
                }
            }
        },
    );
    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}
