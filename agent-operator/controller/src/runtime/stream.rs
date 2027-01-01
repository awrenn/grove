//! OpenShell v0.1.14 WatchSandbox, status only. Treat each snapshot as an
//! invalidation and use the same identity-checked read as startup/recovery.
//! Unknown protobuf fields (including the workload spec) are skipped.
use anyhow::{ensure, Result};
use std::{collections::HashMap, time::Duration};
use tokio::{sync::broadcast, task::JoinHandle};
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint, Identity};

#[derive(Clone, PartialEq, prost::Message)]
struct Workspace {
    #[prost(string, tag = "1")]
    workspace: String,
}
#[derive(Clone, PartialEq, prost::Message)]
struct Request {
    #[prost(string, tag = "1")]
    sandbox: String,
    #[prost(bool, tag = "2")]
    follow_status: bool,
    #[prost(message, optional, tag = "11")]
    workspace_scope: Option<Workspace>,
}
#[derive(Clone, PartialEq, prost::Message)]
struct Event {
    #[prost(message, optional, tag = "1")]
    sandbox: Option<Snapshot>,
    #[prost(message, optional, tag = "4")]
    warning: Option<Warning>,
}
#[derive(Clone, PartialEq, prost::Message)]
struct Warning {}
#[derive(Clone, PartialEq, prost::Message)]
struct Snapshot {
    #[prost(message, optional, tag = "3")]
    status: Option<Status>,
}
#[derive(Clone, PartialEq, prost::Message)]
struct Status {
    #[prost(int32, tag = "6")]
    phase: i32,
    #[prost(string, tag = "8")]
    process: String,
    #[prost(int32, optional, tag = "9")]
    exit: Option<i32>,
}

async fn follow(
    channel: Channel,
    request: Request,
    changes: &broadcast::Sender<String>,
) -> Result<()> {
    let name = request.sandbox.clone();
    let mut client = tonic::client::Grpc::new(channel);
    client.ready().await?;
    let mut stream: tonic::Streaming<Event> = client
        .server_streaming(
            tonic::Request::new(request),
            tonic::codegen::http::uri::PathAndQuery::from_static(
                "/openshell.v1.OpenShell/WatchSandbox",
            ),
            tonic::codec::ProstCodec::default(),
        )
        .await?
        .into_inner();
    let mut previous = None;
    while let Some(event) = stream.message().await? {
        let current = event.sandbox.and_then(|s| s.status);
        if event.warning.is_some() || previous.is_none() || previous != current {
            let _ = changes.send(name.clone());
            previous = current;
        }
    }
    Ok(())
}

pub(super) struct Streams {
    channel: Channel,
    tasks: HashMap<String, JoinHandle<()>>,
}
impl Streams {
    pub fn new() -> Result<Self> {
        let endpoint = Endpoint::from_shared(std::env::var("GATEWAY")?)?;
        ensure!(
            endpoint.uri().scheme_str() == Some("https"),
            "OpenShell requires TLS"
        );
        let tls = ClientTlsConfig::new()
            .ca_certificate(Certificate::from_pem(std::fs::read("/tls/ca.crt")?))
            .identity(Identity::from_pem(
                std::fs::read("/tls/tls.crt")?,
                std::fs::read("/tls/tls.key")?,
            ));
        let channel = endpoint
            .tls_config(tls)?
            .connect_timeout(Duration::from_secs(10))
            .http2_keep_alive_interval(Duration::from_secs(30))
            .keep_alive_timeout(Duration::from_secs(10))
            .connect_lazy();
        Ok(Self {
            channel,
            tasks: HashMap::new(),
        })
    }
    pub fn sync(
        &mut self,
        workspace: &str,
        items: &HashMap<String, (String, String)>,
        changes: &broadcast::Sender<String>,
    ) {
        self.tasks.retain(|id, task| {
            if items.contains_key(id) && !task.is_finished() {
                true
            } else {
                task.abort();
                false
            }
        });
        for (id, (name, _)) in items {
            if !name.starts_with("t-") || self.tasks.contains_key(id) {
                continue;
            }
            let request = Request {
                sandbox: name.clone(),
                follow_status: true,
                workspace_scope: Some(Workspace {
                    workspace: workspace.into(),
                }),
            };
            let changes = changes.clone();
            let channel = self.channel.clone();
            self.tasks.insert(
                id.clone(),
                tokio::spawn(async move {
                    let mut delay = 1;
                    loop {
                        let since = tokio::time::Instant::now();
                        if let Err(e) = follow(channel.clone(), request.clone(), &changes).await {
                            eprintln!("OpenShell watch {} interrupted: {e}", request.sandbox);
                        }
                        let _ = changes.send(request.sandbox.clone());
                        if since.elapsed() >= Duration::from_secs(30) {
                            delay = 1;
                        }
                        tokio::time::sleep(Duration::from_secs(delay)).await;
                        delay = (delay * 2).min(30);
                    }
                }),
            );
        }
    }
}
impl Drop for Streams {
    fn drop(&mut self) {
        for task in self.tasks.values() {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Bytes, routing::post, Router};
    use prost::Message;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    // Independent wire frames from the OpenShell proto tags. Drop the
    // connection after Ready and return Completed on the next subscription.
    #[tokio::test]
    async fn status_stream_recovers_an_exit_while_disconnected() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let requests = count.clone();
        let service = Router::new().route(
            "/openshell.v1.OpenShell/WatchSandbox",
            post(move |body: Bytes| {
                let n = requests.fetch_add(1, Ordering::SeqCst);
                async move {
                    let request = Request::decode(&body[5..]).unwrap();
                    assert_eq!(request.sandbox, "t-example");
                    assert_eq!(request.workspace_scope.unwrap().workspace, "test");
                    assert!(request.follow_status);
                    let phase = if n == 0 { 2u8 } else { 5 };
                    let frame = vec![0, 0, 0, 0, 6, 0x0a, 4, 0x1a, 2, 0x30, phase];
                    let mut frames = frame.clone();
                    frames.extend(frame);
                    ([("content-type", "application/grpc")], frames)
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, service).await.unwrap() });
        let mut streams = Streams {
            channel: Endpoint::from_shared(format!("http://{addr}"))
                .unwrap()
                .connect_lazy(),
            tasks: HashMap::new(),
        };
        let (changes, mut rx) = broadcast::channel(8);
        streams.sync(
            "test",
            &HashMap::from([("one".into(), ("t-example".into(), "1".into()))]),
            &changes,
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            for _ in 0..3 {
                assert_eq!(rx.recv().await.unwrap(), "t-example");
            }
        })
        .await
        .unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 2);
        streams.sync("test", &HashMap::new(), &changes);
        assert!(streams.tasks.is_empty());
        server.abort();
    }
}
