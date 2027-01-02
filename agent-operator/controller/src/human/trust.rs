//! SQLite owns private keys. AgentTrust is a replaceable public projection.
//! Read the Kubernetes version before taking the SQLite snapshot, then use
//! optimistic concurrency so an older write cannot undo a revocation.
use super::*;
use crate::{
    reconcile::now,
    resources::{Agent, AgentTrust, AgentTrustSpec},
};
use futures_util::StreamExt;
use kube::{
    api::PostParams,
    runtime::{
        metadata_watcher,
        watcher::{Config, Event},
        WatchStreamExt,
    },
    Api, Resource, ResourceExt,
};
use rusqlite::OptionalExtension;
use std::collections::HashMap;

pub(crate) fn owned(trust: &AgentTrust, uid: &str, name: &str) -> bool {
    trust.metadata.deletion_timestamp.is_none()
        && trust.name_any() == uid
        && trust.spec.agent_uid == uid
        && trust
            .owner_references()
            .iter()
            .find(|o| o.controller == Some(true))
            .is_some_and(|o| {
                o.kind == "Agent"
                    && o.api_version == "agents.grove/v1alpha1"
                    && o.uid == uid
                    && o.name == name
            })
}
fn deadline(spec: &AgentTrustSpec) -> Option<i64> {
    spec.keys
        .iter()
        .filter_map(|k| k.expires_at)
        .chain(spec.revoked.values().copied())
        .min()
}
pub(crate) async fn sync(app: &App, agent: &Agent) -> Result<Option<i64>> {
    let uid = agent.id();
    if agent.spec.retired || agent.metadata.deletion_timestamp.is_some() {
        return Ok(None);
    }
    // An observed change (including deletion) can precede the HTTP response.
    // Fence the in-flight request so it cannot restore invalidated readiness.
    for retry in 0..3 {
        if retry > 0 {
            let live = app.agents.get(&agent.name_any()).await?;
            ensure!(
                live.id() == uid && live.metadata.deletion_timestamp.is_none(),
                "agent replaced"
            );
        }
        let attempt = {
            let store = app.db.lock().await;
            let db = store.connection();
            let published: Option<Option<i64>> = db
                .query_row(
                    "SELECT deadline FROM published_trust WHERE agent=? AND rv IS NOT NULL",
                    [&uid],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(due) = published {
                if due.is_none_or(|t| t > now()) {
                    return Ok(due);
                }
            }
            db.execute("INSERT INTO published_trust(agent,attempt) VALUES(?,hex(randomblob(16)))
                ON CONFLICT(agent) DO UPDATE SET rv=NULL,attempt=excluded.attempt WHERE rv IS NOT NULL", [&uid])?;
            db.query_row(
                "SELECT attempt FROM published_trust WHERE agent=?",
                [&uid],
                |r| r.get::<_, String>(0),
            )?
        };
        match publish(app, agent, &attempt).await {
            Ok(Some(due)) => return Ok(due),
            Ok(None) => continue,
            Err(e) if matches!(e.downcast_ref::<kube::Error>(),Some(kube::Error::Api(r)) if r.code==409) => {
                continue
            }
            Err(e) => return Err(e),
        }
    }
    anyhow::bail!("trust changed repeatedly during publication")
}

async fn publish(app: &App, agent: &Agent, attempt: &str) -> Result<Option<Option<i64>>> {
    let uid = agent.id();
    let api = Api::<AgentTrust>::default_namespaced(app.client.clone());
    let current = api.get_opt(&uid).await?;
    if let Some(obj) = &current {
        ensure!(
            owned(obj, &uid, &agent.name_any()),
            "foreign or terminating AgentTrust"
        );
    }
    let spec = {
        let store = app.db.lock().await;
        let db = store.connection();
        if !db
            .prepare("SELECT 1 FROM published_trust WHERE agent=? AND attempt=?")?
            .exists(params![uid, attempt])?
        {
            return Ok(None);
        }
        db.execute(
            "DELETE FROM agent_keys WHERE agent=? AND until<=unixepoch()",
            [&uid],
        )?;
        db.execute(
            "DELETE FROM revoked_tokens WHERE agent=? AND until<=unixepoch()",
            [&uid],
        )?;
        tokens::active(db, &uid)?;
        tokens::snapshot(db, &uid)?
    };
    let params = PostParams::default();
    let saved = match current {
        Some(obj) if obj.spec == spec => obj,
        Some(mut obj) => {
            obj.resource_version().context("unversioned trust")?;
            obj.spec = spec.clone();
            api.replace(&uid, &params, &obj).await?
        }
        None => {
            let mut obj = AgentTrust::new(&uid, spec.clone());
            obj.metadata.owner_references = Some(vec![agent
                .controller_owner_ref(&())
                .context("agent owner")?]);
            api.create(&params, &obj).await?
        }
    };
    ensure!(
        owned(&saved, &uid, &agent.name_any()) && saved.spec == spec,
        "invalid trust publication"
    );
    let rv = saved.resource_version().context("missing trust version")?;
    let due = deadline(&spec);
    let store = app.db.lock().await;
    let db = store.connection();
    ensure!(
        tokens::snapshot(db, &uid)? == spec,
        "trust changed while publishing"
    );
    let ready = db.execute(
        "UPDATE published_trust SET rv=?,deadline=?,attempt=NULL WHERE agent=? AND attempt=?",
        params![rv, due, uid, attempt],
    )?;
    Ok((ready == 1).then_some(due))
}

async fn invalidate(app: &App, uid: &str, version: Option<String>) -> Result<()> {
    let changed = app.db.lock().await.connection().execute(
        "DELETE FROM published_trust WHERE agent=? AND (rv IS NULL OR rv IS NOT ?)",
        params![uid, version],
    )?;
    if changed > 0 {
        app.inventory.queue_trust(uid);
    }
    Ok(())
}
pub(crate) async fn monitor(app: &App) -> Result<()> {
    let stream = metadata_watcher(
        Api::<AgentTrust>::default_namespaced(app.client.clone()),
        Config::default().page_size(500),
    )
    .default_backoff();
    tokio::pin!(stream);
    while let Some(event) = stream.next().await {
        match event {
            Ok(Event::Applied(obj)) => {
                invalidate(app, &obj.name_any(), obj.resource_version()).await?
            }
            Ok(Event::Deleted(obj)) => invalidate(app, &obj.name_any(), None).await?,
            Ok(Event::Restarted(items)) => {
                let versions: HashMap<_, _> = items
                    .into_iter()
                    .map(|obj| (obj.name_any(), obj.resource_version()))
                    .collect();
                let published = {
                    let store = app.db.lock().await;
                    let mut q = store
                        .connection()
                        .prepare("SELECT agent,coalesce(rv,'') FROM published_trust")?;
                    let rows = q
                        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    rows
                };
                for (uid, rv) in published {
                    let version = versions.get(&uid).cloned().flatten();
                    if version.as_ref() != Some(&rv) {
                        invalidate(app, &uid, version).await?;
                    }
                }
            }
            Err(e) => eprintln!("AgentTrust watch interrupted: {e}"),
        }
    }
    anyhow::bail!("AgentTrust watch stopped")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{fixture, serve};
    use kube::runtime::watcher::Event::Restarted;
    use std::sync::Mutex;

    #[tokio::test]
    async fn invalidated_publication_cannot_restore_a_retired_key() -> Result<()> {
        let (app, objects, _) = fixture().await;
        let a = app.agents.get("shepherd").await?;
        let uid = a.id();
        sync(&app, &a).await?;
        let path = format!("agenttrusts/{uid}");
        objects.lock().await.remove(&path);
        let retire = || async { tokens::retire(app.db.lock().await.connection(), &uid) };
        retire().await?;
        assert!(publish(&app, &a, "stale").await?.is_none());
        assert!(!objects.lock().await.contains_key(&path));
        assert!(tokens::snapshot(app.db.lock().await.connection(), &uid)?
            .keys
            .is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn recovery_preserves_identity_and_never_overwrites_foreign_trust() -> Result<()> {
        let (app, objects, _) = fixture().await;
        let a = app.agents.get("shepherd").await?;
        let uid = a.id();
        let path = format!("agenttrusts/{uid}");
        let (_, device) = super::super::tests::enroll(app.db.lock().await.connection(), "alice")?;
        let issue = || async {
            tokens::issue(
                app.db.lock().await.connection(),
                sessions::Caller::Device(&device),
                &a,
                "viewer",
                json!({}),
            )
        };
        assert!(issue().await.is_err());
        sync(&app, &a).await?;
        let original = issue().await?;
        let id = original["jti"].as_str().unwrap();
        tokens::manage(app.db.lock().await.connection(), &uid, "revoke-token", id)?;
        assert!(issue().await.is_err());
        sync(&app, &a).await?;
        let saved = objects.lock().await.remove(&path).unwrap();
        assert_eq!(saved["spec"]["keys"][0]["kid"], original["kid"]);
        assert!(saved["spec"]["revoked"][id].is_number());
        assert!(!saved.to_string().contains("secret"));
        invalidate(&app, &uid, None).await?;
        assert!(issue().await.is_err());
        sync(&app, &a).await?;
        assert_eq!(objects.lock().await[&path]["spec"], saved["spec"]);
        assert_eq!(issue().await?["kid"], original["kid"]);
        // Loss of the ephemeral publication table simulates an operator restart.
        app.db
            .lock()
            .await
            .connection()
            .execute("DELETE FROM published_trust", [])?;
        let before = objects.lock().await[&path].clone();
        sync(&app, &a).await?;
        assert_eq!(objects.lock().await[&path], before);
        objects.lock().await.get_mut(&path).unwrap()["metadata"]["ownerReferences"][0]["uid"] =
            json!("other");
        invalidate(&app, &uid, Some("foreign".into())).await?;
        assert!(sync(&app, &a).await.is_err());
        assert!(issue().await.is_err());
        assert_eq!(
            objects.lock().await[&path]["metadata"]["ownerReferences"][0]["uid"],
            "other"
        );
        Ok(())
    }

    #[tokio::test]
    async fn issuance_reads_only_the_requested_agent_and_rotation_only_writes_its_trust(
    ) -> Result<()> {
        let (mut app, objects, _) = fixture().await;
        let (_, device) = super::super::tests::enroll(app.db.lock().await.connection(), "alice")?;
        let grant = json!({"metadata":{"name":"read","resourceVersion":"8"},"spec":{"selector":{"matchLabels":{}},"subjects":[{"user":"alice"}],"role":"sample.test/read"}});
        app.policy
            .seed(vec![], vec![serde_json::from_value(grant)?]);
        objects.lock().await.get_mut("agents/shepherd").unwrap()["spec"]["services"] =
            json!(["viewer"]);
        let a = app.agents.get("shepherd").await?;
        let mut neighbor = a.clone();
        neighbor.metadata.uid = Some(uuid::Uuid::new_v4().to_string());
        neighbor.metadata.name = Some("neighbor".into());
        app.inventory
            .agents(Restarted(vec![a.clone(), neighbor.clone()]));
        sync(&app, &a).await?;
        sync(&app, &neighbor).await?;
        let peer = format!("agenttrusts/{}", neighbor.id());
        let before = objects.lock().await[&peer].clone();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let calls = seen.clone();
        let db = app.db.clone();
        let store = objects.clone();
        app.client = kube::Client::new(
            tower::service_fn(move |req: axum::http::Request<kube::client::Body>| {
                assert!(db.try_lock().is_ok());
                calls.lock().unwrap().push(format!(
                    "{} {}",
                    req.method(),
                    req.uri().path().rsplit("/test-namespace/").next().unwrap()
                ));
                serve(store.clone(), req)
            }),
            "test-namespace",
        );
        app.agents = Api::default_namespaced(app.client.clone());
        let request = json!({"action":"token","name":"shepherd","uid":a.id(),"service":"viewer"});
        for count in [0, 1024] {
            {
                let guard = app.db.lock().await;
                let db = guard.connection();
                for i in 0..count {
                    let n = format!("idle-{i}");
                    db.execute(
                        "INSERT INTO agent_keys(agent,kid,public) VALUES(?1,?1,'public')",
                        [&n],
                    )?;
                    db.execute(
                        "INSERT INTO revoked_tokens VALUES(?1,?1,unixepoch()+100)",
                        [&n],
                    )?;
                }
                let spec = tokens::snapshot(db, &a.id())?;
                assert_eq!(spec.keys.len(), 1);
                assert!(spec.revoked.is_empty());
            }
            let issued = access::handle(&app, sessions::Caller::Device(&device), &request).await?;
            assert_eq!(issued["agent"], a.id());
            assert_eq!(
                std::mem::take(&mut *seen.lock().unwrap()),
                ["GET agents/shepherd"]
            );
        }
        tokens::manage(app.db.lock().await.connection(), &a.id(), "rotate-key", "")?;
        assert!(sync(&app, &a).await?.is_some());
        let path = format!("agenttrusts/{}", a.id());
        assert_eq!(
            std::mem::take(&mut *seen.lock().unwrap()),
            [format!("GET {path}"), format!("PUT {path}")]
        );
        assert_eq!(objects.lock().await[&peer], before);
        assert_eq!(
            objects.lock().await[&path]["spec"]["keys"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        Ok(())
    }
}
