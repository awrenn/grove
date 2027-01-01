//! EndpointSlice events only shorten the wait. Always route using a freshly
//! validated Agent, revision, Service and AgentRun, never an endpoint address.
use futures_util::StreamExt;
use k8s_openapi::api::discovery::v1::EndpointSlice;
use kube::{
    runtime::{watcher, WatchStreamExt},
    Api, Client, ResourceExt,
};
use tokio::{
    sync::broadcast,
    time::{timeout, Duration},
};

// Watch only the owner, starting at the exact read which failed admission.
// A change is a hint. The caller revalidates ownership, revision and status.
pub(super) async fn run_changed(client: Client, name: &str, version: &str) -> bool {
    use kube::api::{WatchEvent, WatchParams};
    let api = Api::<super::AgentRun>::default_namespaced(client);
    let params = WatchParams::default()
        .fields(&format!("metadata.name={name}"))
        .timeout(5);
    let change = async {
        let Ok(events) = api.watch(&params, version).await else {
            return false;
        };
        tokio::pin!(events);
        while let Some(Ok(event)) = events.next().await {
            match event {
                WatchEvent::Bookmark(_) => continue,
                WatchEvent::Error(_) => return false,
                _ => return true,
            }
        }
        false
    };
    timeout(Duration::from_secs(5), change)
        .await
        .unwrap_or(true)
}

#[derive(Clone)]
pub(super) struct Readiness(broadcast::Sender<String>);

fn ready_service(slice: &EndpointSlice) -> Option<&str> {
    if slice.metadata.deletion_timestamp.is_some()
        || !slice.labels().contains_key("workloads.grove/run")
        || !slice.endpoints.iter().any(|ep| {
            !ep.addresses.is_empty()
                && ep.conditions.as_ref().is_some_and(|c| {
                    c.ready == Some(true) && c.terminating != Some(true) && c.serving != Some(false)
                })
        })
    {
        return None;
    }
    slice
        .labels()
        .get("kubernetes.io/service-name")
        .map(String::as_str)
}

impl Readiness {
    pub(super) fn new() -> Self {
        Self(broadcast::channel(256).0)
    }

    pub(super) async fn watch(self, client: Client) {
        let api = Api::<EndpointSlice>::default_namespaced(client);
        let changes = watcher(
            api,
            watcher::Config::default().labels("workloads.grove/run"),
        )
        .default_backoff()
        .applied_objects();
        tokio::pin!(changes);
        while let Some(event) = changes.next().await {
            match event {
                Ok(slice) => {
                    if let Some(name) = ready_service(&slice) {
                        let _ = self.0.send(name.to_owned());
                    }
                }
                Err(e) => eprintln!("gateway endpoint watch: {e}"),
            }
        }
    }

    pub(super) fn subscribe(&self) -> broadcast::Receiver<String> {
        self.0.subscribe()
    }
}

// Subscribe before the first lookup so a publication racing it isn't lost.
// A lagged receiver rechecks the live route. Unrelated traffic cannot extend
// the deadline or trigger a stream of Kubernetes reads.
pub(super) async fn wait(rx: &mut broadcast::Receiver<String>, names: &[String], delay: Duration) {
    let _ = timeout(delay, async {
        while let Ok(service) = rx.recv().await {
            if names.contains(&service) {
                break;
            }
        }
    })
    .await;
}

// Endpoint publication can precede ClusterIP programming. A SYN sent in
// that window can be dropped. Bound only the TCP connect, then re-plan.
// Never cancel an established TLS session or replay a preamble on a hint.
pub(super) struct ConnectBudget(Duration);

impl ConnectBudget {
    pub(super) fn new() -> Self {
        Self(Duration::from_millis(200))
    }

    pub(super) async fn attempt<T>(
        &mut self,
        connect: impl std::future::Future<Output = T>,
        rx: &mut broadcast::Receiver<String>,
        names: &[String],
    ) -> Option<T> {
        tokio::select! {
            biased;
            result = connect => Some(result),
            _ = wait(rx, names, self.0) => {
                self.0 = (self.0 * 2).min(Duration::from_secs(6));
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn stalled_first_syn_is_abandoned_without_a_second_watch_event() {
        let signal = Readiness::new();
        let mut rx = signal.subscribe();
        let names = ["target".to_owned()];
        let mut budget = ConnectBudget::new();
        let connect = async {
            assert!(budget
                .attempt(std::future::pending::<()>(), &mut rx, &names)
                .await
                .is_none());
            assert_eq!(budget.0, Duration::from_millis(400));
            assert_eq!(
                budget
                    .attempt(std::future::ready(42), &mut rx, &names)
                    .await,
                Some(42)
            );
        };
        timeout(Duration::from_secs(1), connect).await.unwrap();
        signal.0.send("target".into()).unwrap();
        assert!(budget
            .attempt(std::future::pending::<()>(), &mut rx, &names)
            .await
            .is_none());
    }

    #[tokio::test]
    async fn endpoint_watch_releases_waiter_before_poll_fallback() {
        use axum::{
            body::Body,
            http::{Request, Response},
        };
        use std::convert::Infallible;
        use tokio::sync::{mpsc, oneshot};

        let (tx, mut requests) = mpsc::unbounded_channel();
        let client = Client::new(
            tower::service_fn(move |req: Request<kube::client::Body>| {
                let (send, recv) = oneshot::channel::<String>();
                tx.send((req.uri().to_string(), send)).unwrap();
                async move { Ok::<_, Infallible>(Response::new(Body::from(recv.await.unwrap()))) }
            }),
            "test-namespace",
        );
        let signal = Readiness::new();
        let mut rx = signal.subscribe();
        let check = async {
            let (list, respond) = requests.recv().await.unwrap();
            assert!(list.contains("/namespaces/test-namespace/endpointslices?"));
            assert!(list.contains("labelSelector=workloads.grove%2Frun"));
            respond
                .send(
                    json!({"apiVersion":"discovery.k8s.io/v1","kind":"EndpointSliceList",
                "metadata":{"resourceVersion":"1"},"items":[]})
                    .to_string(),
                )
                .unwrap();
            let (watch, respond) = requests.recv().await.unwrap();
            assert!(watch.contains("watch=true"));
            assert!(watch.contains("labelSelector=workloads.grove%2Frun"));
            let event = json!({"type":"ADDED","object":{
                "apiVersion":"discovery.k8s.io/v1","kind":"EndpointSlice",
                "metadata":{"name":"s","namespace":"test-namespace","resourceVersion":"2",
                    "labels":{"workloads.grove/run":"uid","kubernetes.io/service-name":"target"}},
                "addressType":"IPv4","endpoints":[{"addresses":["10.0.0.1"],"conditions":{"ready":true}}]
            }});
            respond.send(format!("{event}\n")).unwrap();
            wait(&mut rx, &["target".into()], Duration::from_secs(10)).await;
        };
        tokio::select! {
            _ = signal.watch(client) => panic!("watch ended"),
            result = timeout(Duration::from_secs(2),check) => result.unwrap(),
        }
    }

    #[tokio::test]
    async fn wake_only_for_a_matching_ready_service_even_before_wait() {
        let signal = Readiness::new();
        let mut rx = signal.subscribe();
        let names = ["target".to_string()];
        let mut slice: EndpointSlice = serde_json::from_value(json!({
            "metadata":{"labels":{"workloads.grove/run":"abc","kubernetes.io/service-name":"target"}},
            "addressType":"IPv4","endpoints":[{"addresses":["10.0.0.1"],"conditions":{"ready":false}}]
        })).unwrap();
        assert!(ready_service(&slice).is_none());
        let c = slice.endpoints[0].conditions.as_mut().unwrap();
        c.ready = Some(true);
        c.terminating = Some(true);
        assert!(ready_service(&slice).is_none());
        slice.endpoints[0].conditions.as_mut().unwrap().terminating = None;
        signal.0.send("other".into()).unwrap();
        let delay = Duration::from_secs(10);
        assert!(
            timeout(Duration::from_millis(20), wait(&mut rx, &names, delay))
                .await
                .is_err()
        );
        signal
            .0
            .send(ready_service(&slice).unwrap().into())
            .unwrap();
        timeout(Duration::from_millis(100), wait(&mut rx, &names, delay))
            .await
            .unwrap();
        timeout(
            Duration::from_millis(100),
            wait(&mut rx, &names, Duration::from_millis(5)),
        )
        .await
        .unwrap();
    }
}
