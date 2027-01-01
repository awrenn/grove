//! SQLite is authoritative. Publish only the most recent account boundary per subject.
use super::*;
use k8s_openapi::api::core::v1::ConfigMap;
use kube::{
    api::{Patch, PatchParams},
    Api,
};

const EVENTS: &str = "action IN ('disconnect','suspend','resume','revoke')";
pub(super) fn current(db: &Connection, human: &str) -> Result<i64> {
    Ok(db.query_row(
        &format!("SELECT coalesce(max(id),0) FROM identity_events WHERE subject=? AND {EVENTS}"),
        [human],
        |r| r.get(0),
    )?)
}

use tokio::sync::{mpsc, oneshot};
type Reply = oneshot::Sender<Result<()>>;
pub(super) type Publisher = std::sync::OnceLock<mpsc::Sender<Reply>>;

async fn publish(db: &crate::database::Database, api: &Api<ConfigMap>) -> Result<()> {
    let mut revisions = std::collections::BTreeMap::new();
    {
        let guard = db.lock().await;
        let mut q = guard.connection().prepare(&format!(
            "SELECT subject,max(id) FROM identity_events WHERE {EVENTS} GROUP BY subject"
        ))?;
        let mut rows = q.query([])?;
        while let Some(row) = rows.next()? {
            let name: String = row.get(0)?;
            revisions.insert(name, row.get::<_, i64>(1)?);
        }
    }
    api.patch(
        "grove-account-revisions",
        &PatchParams::default(),
        &Patch::Merge(
            json!({"data":{"agents":null,"revisions":serde_json::to_string(&revisions)?}}),
        ),
    )
    .await?;
    Ok(())
}
// Only one writer publishes account boundaries for this operator. Take a
// fresh snapshot after draining the current batch so a late PATCH cannot
// overwrite a newer revocation. A client disconnect never cancels a PATCH.
async fn writer(
    db: Arc<crate::database::Database>,
    api: Api<ConfigMap>,
    mut requests: mpsc::Receiver<Reply>,
) {
    let mut batch = Vec::new();
    let mut retry = 0;
    loop {
        tokio::select! {
            n = requests.recv_many(&mut batch, 32) => if n == 0 { return },
            _ = tokio::time::sleep(Duration::from_secs(retry)), if retry > 0 => {}
        }
        let result = publish(&db, &api).await;
        retry = if result.is_ok() {
            0
        } else {
            (retry * 2).clamp(1, 60)
        };
        for reply in batch.drain(..) {
            let _ = reply.send(
                result
                    .as_ref()
                    .map(|_| ())
                    .map_err(|e| anyhow::anyhow!("{e:#}")),
            );
        }
    }
}
pub(super) async fn sync(app: &App) -> Result<()> {
    let requests = app.policy.publisher.get_or_init(|| {
        let (tx, rx) = mpsc::channel(32);
        tokio::spawn(writer(
            app.db.clone(),
            Api::default_namespaced(app.client.clone()),
            rx,
        ));
        tx
    });
    let (reply, result) = oneshot::channel();
    requests
        .send(reply)
        .await
        .map_err(|_| anyhow::anyhow!("revision publisher stopped"))?;
    result.await?
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::timeout;

    #[tokio::test]
    async fn delayed_publication_cannot_overwrite_newer_revocations() -> Result<()> {
        let (mut app, objects, _) = crate::tests::fixture().await;
        initialize(app.db.lock().await.connection())?;
        let key = "configmaps/grove-account-revisions";
        objects.lock().await.insert(
            key.into(),
            json!({"metadata":{"name":"grove-account-revisions"}}),
        );
        let store = objects.clone();
        let (tx, mut rx) = mpsc::unbounded_channel();
        app.client = kube::Client::new(
            tower::service_fn(move |req| {
                let (release, wait) = oneshot::channel::<()>();
                tx.send(release).unwrap();
                let objects = store.clone();
                async move {
                    wait.await.unwrap();
                    crate::tests::serve(objects, req).await
                }
            }),
            "test-namespace",
        );
        let start = || {
            let app = app.clone();
            tokio::spawn(async move { sync(&app).await })
        };
        let limit = Duration::from_secs(3);
        let first = start();
        let release = timeout(limit, rx.recv()).await?.unwrap();
        {
            let db = app.db.try_lock()?;
            db.connection().execute(
                "INSERT INTO identity_events(action,subject) VALUES('disconnect','human:alice')",
                [],
            )?;
        }
        first.abort();
        let second = start();
        let publisher = app.policy.publisher.get().unwrap();
        timeout(limit, async {
            while publisher.capacity() == publisher.max_capacity() {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        assert!(rx.try_recv().is_err());
        release.send(()).unwrap();
        timeout(limit, rx.recv()).await?.unwrap().send(()).unwrap();
        timeout(limit, second).await???;
        let revisions: Value = serde_json::from_str(
            objects.lock().await[key]["data"]["revisions"]
                .as_str()
                .unwrap(),
        )?;
        assert!(revisions["human:alice"].as_i64().unwrap() > 0);
        Ok(())
    }
}
