//! One named watch per replica. Account revisions are durable disconnect
//! boundaries. A relist after a watch gap also covers commands missed in flight.
use anyhow::{Context, Result};
use futures_util::StreamExt;
use k8s_openapi::api::core::v1::ConfigMap;
use kube::{
    runtime::{watcher, WatchStreamExt},
    Api, Client,
};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::sync::watch;

#[derive(Clone, Default)]
pub(super) struct Disconnects(Arc<Mutex<State>>);
#[derive(Default)]
struct State {
    users: HashMap<String, watch::Sender<i64>>,
    version: Option<String>,
}

impl Disconnects {
    // A metadata GET fences a stalled or reconnecting account watch.
    pub(super) fn revision(&self, subject: &str, version: &str) -> Result<i64> {
        let state = self.0.lock().unwrap();
        anyhow::ensure!(
            state.version.as_deref() == Some(version),
            "account watch behind"
        );
        Ok(state.users.get(subject).map_or(0, |tx| *tx.borrow()))
    }
    pub(super) async fn wait(&self, subject: &str, admitted: i64) {
        let mut rx = self
            .0
            .lock()
            .unwrap()
            .users
            .entry(subject.into())
            .or_insert_with(|| watch::channel(0).0)
            .subscribe();
        // wait_for checks the current value too, including a command delivered
        // between admission and registering this connection.
        let _ = rx.wait_for(|&current| current > admitted).await;
    }

    pub(super) fn apply(&self, cm: ConfigMap) -> Result<()> {
        let data = cm.data.context("missing account directory")?;
        let revisions: HashMap<String, i64> =
            serde_json::from_str(data.get("revisions").context("missing account revisions")?)?;
        let mut state = self.0.lock().unwrap();
        state.version = cm.metadata.resource_version;
        for (subject, revision) in revisions {
            let tx = state
                .users
                .entry(subject)
                .or_insert_with(|| watch::channel(0).0);
            tx.send_if_modified(|old| {
                if revision <= *old {
                    return false;
                }
                *old = revision;
                true
            });
        }
        Ok(())
    }

    pub(super) async fn watch(self, client: Client) {
        let changes = watcher(
            Api::<ConfigMap>::default_namespaced(client),
            watcher::Config::default().fields("metadata.name=grove-account-revisions"),
        )
        .default_backoff()
        .applied_objects();
        tokio::pin!(changes);
        while let Some(event) = changes.next().await {
            if let Err(e) = event
                .map_err(anyhow::Error::from)
                .and_then(|cm| self.apply(cm))
            {
                eprintln!("gateway disconnect watch: {e}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Body,
        http::{Request, Response},
    };
    use serde_json::json;
    use std::{convert::Infallible, time::Duration};
    use tokio::{
        sync::{mpsc, oneshot},
        time::timeout,
    };

    #[tokio::test]
    async fn one_named_watch_disconnects_only_older_streams_of_target_user() {
        let (tx, mut requests) = mpsc::unbounded_channel();
        let client = Client::new(
            tower::service_fn(move |req: Request<kube::client::Body>| {
                let (send, recv) = oneshot::channel::<String>();
                tx.send((req.uri().to_string(), send)).unwrap();
                async move { Ok::<_, Infallible>(Response::new(Body::from(recv.await.unwrap()))) }
            }),
            "test",
        );
        let d = Disconnects::default();
        let watcher = tokio::spawn(d.clone().watch(client));
        let cm = |rv: &str, revision: i64| {
            json!({
                "metadata":{"name":"grove-account-revisions","resourceVersion":rv},
                "data":{"revisions": json!({"human:alice":revision}).to_string()}
            })
        };
        let next = |url: String| {
            assert!(
                url.contains("fieldSelector=metadata.name%3Dgrove-account-revisions"),
                "{url}"
            );
            url.contains("watch=true")
        };
        timeout(Duration::from_secs(5), async {
            assert!(d.revision("human:alice", "1").is_err());
            let (url, reply) = requests.recv().await.unwrap();
            assert!(!next(url));
            reply
                .send(json!({"metadata":{"resourceVersion":"1"},"items":[cm("1",4)]}).to_string())
                .unwrap();
            let (url, reply) = requests.recv().await.unwrap();
            assert!(next(url));
            // Initial list catches up a missed command. A fresh token is valid.
            d.wait("human:alice", 3).await;
            assert_eq!(d.revision("human:alice", "1").unwrap(), 4);
            assert!(d.revision("human:alice", "2").is_err());
            let alice = d.wait("human:alice", 4);
            let other = d.wait("human:bob", 0);
            tokio::pin!(alice, other);
            assert!(futures_util::poll!(&mut alice).is_pending());
            assert!(futures_util::poll!(&mut other).is_pending());
            reply
                .send(format!(
                    "{}\n",
                    json!({"type":"MODIFIED","object":cm("2",5)})
                ))
                .unwrap();
            alice.await;
            assert_eq!(d.revision("human:alice", "2").unwrap(), 5);
            // An out-of-order snapshot cannot resurrect a stale session.
            d.apply(serde_json::from_value(cm("1", 4)).unwrap())
                .unwrap();
            d.wait("human:alice", 4).await;
            assert!(futures_util::poll!(&mut other).is_pending());
            assert!(futures_util::poll!(Box::pin(d.wait("human:alice", 5))).is_pending());
        })
        .await
        .unwrap();
        watcher.abort();
    }
}
