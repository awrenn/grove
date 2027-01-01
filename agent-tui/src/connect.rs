//! Authenticated byte streams to a named agent service.
use crate::network::{Io, tls_stream};
use anyhow::{Context, Result, ensure};
use kube::api::Portforwarder;
use serde_json::json;
use std::time::Duration;

#[derive(Default)]
pub struct Tunnel(Option<Portforwarder>);
impl Tunnel {
    pub fn abort(self) {
        drop(self);
    }
}
impl Drop for Tunnel {
    fn drop(&mut self) {
        if let Some(pf) = &self.0 {
            pf.abort();
        }
    }
}
pub(crate) async fn service_token(
    ctx: &str,
    ns: &str,
    agent: &str,
    uid: &str,
    service: &str,
) -> Result<String> {
    let pods = crate::events::operator_connection(ctx, ns).await?;
    let grant = crate::chat::identity_rpc(
        &pods,
        json!({"identity":"agent","action":"token","name":agent,"uid":uid,"service":service}),
    )
    .await?;
    ensure!(
        grant["agent"] == uid && grant["service"] == service,
        "wrong service"
    );
    Ok(grant["token"].as_str().context("missing grant")?.into())
}
pub async fn open(
    ctx: &str,
    ns: &str,
    agent: &str,
    uid: &str,
    service: &str,
) -> Result<(Tunnel, Io, String)> {
    tokio::time::timeout(Duration::from_secs(120), async {
        let token = service_token(ctx, ns, agent, uid, service).await?;
        open_gateway(ctx, ns, &token).await
    })
    .await
    .context("Service connection timed out")?
}

// Retry only through the TLS handshake. Once the grant is sent the gateway
// may have acquired demand, even if the client never sees its reply.
async fn dial_gateway<T>(
    targets: Vec<String>,
    mut dial: impl AsyncFnMut(&str) -> Result<T>,
) -> Result<T> {
    use std::time::Duration;
    let mut last = None;
    for name in targets {
        let result = tokio::time::timeout(Duration::from_secs(5), dial(&name))
            .await
            .context("gateway tunnel timed out")
            .and_then(|r| r);
        match result {
            Ok(stream) => return Ok(stream),
            Err(e) => last = Some(e.context(format!("Gateway pod {name}"))),
        }
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!("No ready gateway pods")))
}

pub(crate) async fn open_gateway(ctx: &str, ns: &str, token: &str) -> Result<(Tunnel, Io, String)> {
    if let Some(endpoint) = crate::network::endpoint(ctx) {
        let stream = crate::network::connect(endpoint, crate::transport::Channel::Service).await?;
        return admit_stream(Tunnel(None), stream, token).await;
    }
    let pods = kube::Api::namespaced(crate::events::kube_client(ctx).await?, ns);
    let cm = kube::Api::<k8s_openapi::api::core::v1::ConfigMap>::namespaced(
        pods.clone().into_client(),
        ns,
    )
    .get("grove-gateway")
    .await?
    .data
    .context("missing gateway configuration")?;
    let host = cm.get("host").context("missing host")?;
    let ca = cm.get("ca.crt").context("missing CA")?;
    let targets = crate::events::gateway_pods(&pods).await?;
    admit_gateway(targets, token, async |name: &str| {
        let mut tunnel = Tunnel(Some(pods.portforward(name, &[9443]).await?));
        let io = tunnel
            .0
            .as_mut()
            .and_then(|pf| pf.take_stream(9443))
            .context("Missing gateway stream")?;
        let stream = tls_stream(io, host, Some(ca.as_bytes())).await?;
        Ok((tunnel, stream))
    })
    .await
}

async fn admit_gateway(
    targets: Vec<String>,
    token: &str,
    dial: impl AsyncFnMut(&str) -> Result<(Tunnel, Io)>,
) -> Result<(Tunnel, Io, String)> {
    let (tunnel, stream) = dial_gateway(targets, dial).await?;
    admit_stream(tunnel, stream, token).await
}
async fn admit_stream(tunnel: Tunnel, mut stream: Io, token: &str) -> Result<(Tunnel, Io, String)> {
    crate::transport::open(&mut stream, token, false).await?;
    use tokio::io::AsyncReadExt;
    let length = stream.read_u16().await? as usize;
    ensure!((1..=320).contains(&length), "Invalid authority");
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes).await?;
    let authority = String::from_utf8(bytes)?;
    ensure!(
        authority
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-:".contains(&b)),
        "Invalid authority"
    );
    Ok((tunnel, stream, authority))
}

/// The transport carries arbitrary bytes. Diagnostics belong on stderr only.
pub async fn stdio(ctx: &str, ns: &str, agent: &str, uid: &str, service: &str) -> Result<()> {
    use std::io::{Read, Write};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (_tunnel, io, _) = open(ctx, ns, agent, uid, service).await?;
    let (mut read, mut write) = tokio::io::split(io);
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    // A blocked terminal read must not hold the process open after revocation.
    std::thread::spawn(move || {
        let mut input = std::io::stdin().lock();
        loop {
            let mut data = vec![0; 16384];
            match input.read(&mut data) {
                Ok(0) => break,
                Ok(n) => data.truncate(n),
                Err(e) => {
                    let _ = tx.blocking_send(Err(e));
                    break;
                }
            }
            if tx.blocking_send(Ok(data)).is_err() {
                break;
            }
        }
    });
    let upload = async {
        while let Some(data) = rx.recv().await {
            write.write_all(&data?).await?;
            write.flush().await?;
        }
        write.shutdown().await?;
        std::future::pending::<std::io::Result<()>>().await
    };
    let download = async {
        let mut buf = [0; 16384];
        loop {
            let n = read.read(&mut buf).await?;
            if n == 0 {
                return Ok::<_, std::io::Error>(());
            }
            let mut out = std::io::stdout().lock();
            out.write_all(&buf[..n])?;
            out.flush()?;
        }
    };
    tokio::select! {r=upload=>r?,r=download=>r?}
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn gateway_retries_transport_only_until_first_success() {
        let mut attempts = Vec::new();
        let names = ["gone", "bad-tls", "ready", "unused"].map(String::from);
        let selected = dial_gateway(names.into(), async |name: &str| {
            attempts.push(name.to_owned());
            ensure!(name == "ready", "failed tunnel");
            Ok(name.to_owned())
        })
        .await
        .unwrap();
        assert_eq!(selected, "ready");
        assert_eq!(attempts, ["gone", "bad-tls", "ready"]);
    }

    #[tokio::test]
    async fn lost_admission_reply_never_replays_grant() {
        let mut attempts = Vec::new();
        let token = "a".repeat(32);
        let (client, mut server) = tokio::io::duplex(128);
        let mut client = Some(client);
        let connect = admit_gateway(
            vec!["one".into(), "two".into()],
            &token,
            async |name: &str| {
                attempts.push(name.to_owned());
                let stream: Io = Box::new(client.take().context("second dial")?);
                Ok((Tunnel(None), stream))
            },
        );
        let receive = async move {
            let frame = crate::transport::read(&mut server).await.unwrap();
            drop(server);
            frame
        };
        let (result, frame) = tokio::join!(connect, receive);
        assert_eq!(frame, (token, false));
        assert!(result.is_err());
        assert_eq!(attempts, ["one"]);
    }
}
