//! One complete report per authenticated resident process.
use crate::resources::Status;
use anyhow::{ensure, Context, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;

const TTL: i64 = 180;

pub fn fresh(timestamp: Option<&str>, at: i64) -> bool {
    timestamp
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .is_some_and(|t| t.timestamp() + TTL > at)
}

pub fn record(c: &Connection, launch: &Value, report: &Value, at: i64) -> Result<()> {
    let activity = report["activity"].as_str().context("missing activity")?;
    ensure!(
        matches!(activity, "Busy" | "Idle" | "Unknown"),
        "invalid activity"
    );
    let mut services: Vec<String> = serde_json::from_value(report["readyServices"].clone())?;
    services.sort();
    ensure!(
        services.windows(2).all(|w| w[0] != w[1])
            && services.iter().all(|s| launch["reportedServices"]
                .as_array()
                .is_some_and(|names| names.iter().any(|n| n == s))),
        "invalid service list"
    );
    let idle = if activity == "Idle" && launch["sleepPolicy"] == "Inactive" {
        Some(
            at + launch["idleSeconds"]
                .as_i64()
                .context("missing idle interval")?,
        )
    } else {
        None
    };
    // Preserve a continuous idle interval across heartbeats, never across a
    // reporting gap or a replacement process.
    c.execute("INSERT INTO runtime_status(run,agent,sandbox,process,services,activity,reported,expires,idle_until)
        VALUES(?,?,?,?,?,?,?,?,?)
        ON CONFLICT(run) DO UPDATE SET
          sandbox=excluded.sandbox,process=excluded.process,services=excluded.services,
          activity=excluded.activity,reported=excluded.reported,expires=excluded.expires,
          idle_until=CASE WHEN excluded.idle_until IS NOT NULL
            AND runtime_status.expires>excluded.reported
            AND runtime_status.sandbox=excluded.sandbox AND runtime_status.process=excluded.process
            THEN coalesce(runtime_status.idle_until,excluded.idle_until)
            ELSE excluded.idle_until END",
        params![report["run"].as_str(),report["agent"].as_str(),report["sandbox"].as_str(),
            report["process"].as_str(),serde_json::to_string(&services)?,activity,at,at+TTL,idle])?;
    Ok(())
}

pub fn project(c: &Connection, run: &str, at: i64, status: &mut Status) -> Result<()> {
    let row = c
        .query_row(
            "SELECT s.services,s.activity,s.reported,s.expires FROM runtime_status s
        JOIN workloads w USING(run) WHERE s.run=? AND w.lost=0
        AND w.sandbox=s.sandbox AND w.process=s.process",
            [run],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            },
        )
        .optional()?;
    status.ready_services = Some(vec![]);
    status.activity = Some("Unknown".into());
    status.last_reported_at = None;
    if let Some((services, activity, reported, expires)) = row {
        status.last_reported_at = Some(
            DateTime::<Utc>::from_timestamp(reported, 0)
                .context("invalid timestamp")?
                .to_rfc3339_opts(SecondsFormat::Secs, true),
        );
        if at < expires {
            status.ready_services = Some(serde_json::from_str(&services)?);
            status.activity = Some(activity);
        }
    }
    Ok(())
}
