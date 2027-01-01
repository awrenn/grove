//! Scheduled invocations on an already running harness. The host owns the
//! physical pair. Each task retains its own revision, lifecycle and receipt.
use crate::{artifacts, resources::AgentRun};
use agent_operator::{
    lifecycle::{Effect, Event, Phase},
    store::Store,
};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Value};

pub fn available(db: &Store, agent: &str, task: &str, r: &AgentRun) -> Result<Option<String>> {
    if r.spec.persistent
        || r.spec.schedule_uid.is_none()
        || r.spec.parent_run.is_some()
        || r.spec.wake.is_some()
    {
        return Ok(None);
    }
    // A task cannot borrow another revision's capabilities or tools.
    Ok(db.connection().query_row(
        "SELECT h.uid FROM runs h JOIN resident_schedules s ON s.run=h.uid
         JOIN workloads w ON w.run=h.uid JOIN runtime t ON t.run=h.uid
         JOIN run_revisions a ON a.run=h.uid JOIN run_revisions b ON b.run=?2 AND b.revision=a.revision
         WHERE h.agent=?1 AND h.phase='running' AND w.lost=0 AND t.expires>unixepoch()
         AND NOT EXISTS(SELECT 1 FROM hosted WHERE host=h.uid)",
         params![agent,task], |row| row.get(0)).optional()?)
}

pub fn occupied(db: &Store, host: &str) -> Result<bool> {
    Ok(db
        .connection()
        .prepare("SELECT 1 FROM hosted WHERE host=?")?
        .exists([host])?)
}

pub fn next(c: &rusqlite::Connection, host: &str) -> Result<Option<String>> {
    Ok(c.query_row(
        "SELECT task FROM hosted JOIN runs ON uid=task
        WHERE host=? AND (phase='provisioning' OR (cancel=1 AND notified=0))",
        [host],
        |row| row.get(0),
    )
    .optional()?)
}

// Called only after validating the live runtime token, process and sandbox.
pub fn request(db: &Store, host: &str, body: &Value) -> Result<Option<Value>> {
    let Some(task) = body["id"].as_str() else {
        return Ok(None);
    };
    let c = db.connection();
    let result = body["op"] == "result" && body.get("message").is_none();
    let receipt = || {
        json!({"run":task,"host":host,"success":body["success"],"answer":body["answer"],
                            "failure":body["failure"]})
        .to_string()
    };
    let envelope = || {
        let mut out = json!({});
        for k in ["agent", "sandbox", "process", "run", "id"] {
            out[k] = body[k].clone();
        }
        out
    };
    let Some((invocation, cancel)) = c.query_row(
        "SELECT invocation,cancel FROM hosted JOIN run_revisions ON run=task WHERE task=? AND host=?",
        [task,host],|r|Ok((r.get::<_,String>(0)?,r.get::<_,bool>(1)?))).optional()? else {
        // The task may have finished between an SSE offer and the claim.
        if body["op"] == "claim" && c.prepare(
            "SELECT 1 FROM runs JOIN provenance ON uid=run WHERE uid=? AND agent=?
             AND trigger='schedule' AND phase IN ('cancelled','failed','succeeded','lost')")?
            .exists(params![task,body["agent"].as_str()])? {
            let mut out = envelope();
            out["cancel"] = json!(true);
            return Ok(Some(out));
        }
        // A response may be lost after the operator has already archived the run.
        if result && c.prepare("SELECT 1 FROM runtime WHERE run=? AND receipt=?")?
                .exists(params![task,receipt()])? { return Ok(Some(json!({}))); }
        return Ok(None);
    };
    let mut out = json!({});
    match body["op"].as_str() {
        Some("claim") => {
            out = envelope();
            if cancel || matches!(db.phase(task)?, Phase::Cleaning(_) | Phase::Done(_)) {
                c.execute("UPDATE hosted SET notified=1 WHERE task=?", [task])?;
                out["cancel"] = json!(true);
            } else {
                let spec: crate::resources::AgentRunSpec = serde_json::from_str(&invocation)?;
                out["invocation"] = serde_json::to_value(spec.invocation)?;
                ensure!(
                    db.claim(task, true, true, |tx| {
                        tx.execute("UPDATE hosted SET claimed=1 WHERE task=?", [task])?;
                        Ok(())
                    })? == Effect::Launch,
                    "already claimed"
                );
            }
        }
        Some("result") => {
            ensure!(
                body["success"].is_boolean()
                    && (body["answer"].is_null() || body["answer"].is_string())
                    && (body["failure"].is_null() || body["failure"].is_string()),
                "invalid task result"
            );
            let receipt = receipt();
            ensure!(
                c.execute(
                    "UPDATE runtime SET receipt=?1 WHERE run=?2 AND (receipt IS NULL OR receipt=?1)
                AND EXISTS(SELECT 1 FROM runs WHERE uid=?2 AND phase IN ('running','cancelling'))",
                    params![receipt, task]
                )? == 1,
                "invalid or conflicting task receipt"
            );
        }
        _ => anyhow::bail!("invalid hosted operation"),
    }
    let _ = crate::watch::AGENT_CHANGES.send(body["agent"].as_str().context("agent")?.to_owned());
    Ok(Some(out))
}

// No sandbox work or cleanup may be dispatched for a hosted invocation.
pub fn reconcile(db: &mut Store, task: &str, stop: bool) -> Result<Option<Phase>> {
    let Some((host, receipt, claimed)) = db
        .connection()
        .query_row(
            "SELECT host,receipt,claimed FROM hosted JOIN runtime ON run=task WHERE task=?",
            [task],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, bool>(2)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(None);
    };
    let host_phase = db.phase(&host)?;
    let live = host_phase == Phase::Running;
    let phase = db.phase(task)?;
    if phase == Phase::Provisioning && !live && !stop {
        if !matches!(host_phase, Phase::Done(_)) {
            return Ok(Some(phase));
        }
        // No claim was issued. Let normal provisioning retry with the pinned revision.
        db.connection()
            .execute("DELETE FROM hosted WHERE task=?", [task])?;
        return Ok(None);
    }
    match phase {
        Phase::Provisioning if stop => {
            db.observe(task, Event::Rejected)?;
        }
        Phase::Running if receipt.is_some() => {
            let value: Value =
                serde_json::from_str(receipt.as_deref().context("missing receipt")?)?;
            db.observe(
                task,
                if value["success"] == true {
                    Event::ModelSucceeded
                } else {
                    Event::ModelFailed
                },
            )?;
        }
        Phase::Running if !live => {
            db.observe(task, Event::ConfirmedLoss)?;
        }
        _ => {}
    }
    let phase = db.phase(task)?;
    if live
        && claimed
        && receipt.is_none()
        && (matches!(
            phase,
            Phase::Cleaning(agent_operator::lifecycle::Outcome::Cancelled)
        ) || (stop && phase == Phase::Running))
    {
        if db.connection().execute(
            "UPDATE hosted SET cancel=1 WHERE task=? AND cancel=0",
            [task],
        )? == 1
        {
            artifacts::notify(&host);
        }
        return Ok(Some(phase));
    }
    if matches!(phase, Phase::Cleaning(_)) {
        db.observe(task, Event::Cleaned)?;
    }
    let phase = db.phase(task)?;
    if matches!(phase, Phase::Done(_)) {
        db.connection()
            .execute("DELETE FROM hosted WHERE task=?", [task])?;
    }
    Ok(Some(phase))
}
