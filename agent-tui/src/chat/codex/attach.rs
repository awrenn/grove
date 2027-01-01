//! Authenticate to a selected service independently of the current run.
use anyhow::{Context, Result, ensure};
use std::time::Duration;
use tokio::time::timeout;

use super::live_identity::Route;
use crate::connect::{Tunnel, open_gateway, service_token};
#[cfg(any(feature = "proxy", test))]
use crate::network::tls_stream;
pub use crate::network::{Io, Stream};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
#[cfg(any(feature = "proxy", test))]
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, http::HeaderValue};

#[cfg(test)]
const PORT: u16 = 8443;

#[cfg(any(feature = "proxy", test))]
async fn authenticated(
    io: impl Stream + 'static,
    server: &str,
    ca: &[u8],
    token: &str,
    port: u16,
) -> Result<WebSocketStream<Io>> {
    let tls = tls_stream(io, server, Some(ca)).await?;
    ensure!(
        (32..=8192).contains(&token.len()) && token.bytes().all(|c| c.is_ascii_graphic()),
        "Invalid bearer token"
    );
    let mut req = format!("wss://{server}:{port}/").into_client_request()?;
    let mut header = HeaderValue::from_str(&format!("Bearer {token}"))?;
    header.set_sensitive(true);
    req.headers_mut().insert("Authorization", header);
    let (ws, _) = tokio_tungstenite::client_async(req, tls)
        .await
        .context("Endpoint rejected WebSocket connection")?;
    Ok(ws)
}

/// Both Codex clients exchange ordinary app-server frames. Only a named
/// direct connection adds local attribution. An authenticated peer supplies
/// its own prefix and its credential must stay out of child environments.
pub struct Connection<S> {
    socket: WebSocketStream<S>,
    actor: Option<String>,
    #[cfg(any(unix, test))]
    private_env: Option<String>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Connection<S> {
    fn new(socket: WebSocketStream<S>, route: &Route) -> Self {
        Self {
            socket,
            actor: match route {
                Route::Direct { name, .. } => name.clone(),
                _ => None,
            },
            #[cfg(any(unix, test))]
            private_env: route.proxy_token_env().map(String::from),
        }
    }
    #[cfg(test)]
    pub fn fixture(socket: WebSocketStream<S>, actor: Option<&str>) -> Self {
        Self::new(
            socket,
            &Route::Direct {
                name: actor.map(String::from),
            },
        )
    }
    #[cfg(any(unix, test))]
    pub fn prepare_child(&self, cmd: &mut tokio::process::Command) {
        if let Some(key) = &self.private_env {
            cmd.env_remove(key);
        }
    }
    pub async fn send(&mut self, frame: Message) -> Result<()> {
        self.socket
            .send(outbound(frame, self.actor.as_deref())?)
            .await?;
        Ok(())
    }
    pub async fn next(&mut self) -> Option<tokio_tungstenite::tungstenite::Result<Message>> {
        self.socket.next().await
    }
}

fn attribute(input: &mut Vec<Value>, actor: &str) {
    input.insert(
        0,
        json!({"type":"text","text":format!("[Multiplayer teammate: {actor}]\n")}),
    );
}
fn outbound(frame: Message, actor: Option<&str>) -> Result<Message> {
    let (Message::Text(text), Some(actor)) = (&frame, actor) else {
        return Ok(frame);
    };
    let mut request: Value = serde_json::from_str(text)?;
    if request["method"] != "turn/start" {
        return Ok(frame);
    }
    let input = request["params"]["input"]
        .as_array_mut()
        .context("missing turn input")?;
    attribute(input, actor);
    Ok(Message::Text(serde_json::to_string(&request)?))
}

// Reject a valid grant accidentally copied from a different profile before
// opening a stream. The gateway independently verifies the signed claims.
fn check_destination(token: &str, uid: &str, service: &str) -> Result<()> {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    ensure!(token.len() <= 8192, "oversized service grant");
    let body = token.split('.').nth(1).context("missing service grant")?;
    let claims: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(body)?)?;
    ensure!(
        claims["agent_uid"] == uid && claims["service"] == service,
        "service grant does not match selected destination"
    );
    Ok(())
}

// A rejected upgrade or lost initialization can precede application readiness.
// An ambiguous gateway admission, protocol rejection, or RPC error is terminal.
fn transient(error: &anyhow::Error) -> bool {
    use tokio_tungstenite::tungstenite::{Error, error::ProtocolError};
    match error.downcast_ref::<Error>() {
        Some(Error::Http(r)) => matches!(r.status().as_u16(), 502..=504),
        Some(Error::Io(e)) => matches!(
            e.kind(),
            std::io::ErrorKind::UnexpectedEof
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::TimedOut
        ),
        Some(Error::Protocol(ProtocolError::ResetWithoutClosingHandshake)) => true,
        _ => false,
    }
}

async fn retry<T>(mut attempt: impl AsyncFnMut() -> Result<T>) -> Result<T> {
    // Eight retries over roughly 20 seconds, inside the overall wake deadline.
    for n in 0..=8 {
        match attempt().await {
            Err(e) if n < 8 && transient(&e) => {
                let cap = 250u64 << n.min(4);
                let delay = cap / 2 + rand::random::<u64>() % (cap / 2 + 1);
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            result => return result,
        }
    }
    unreachable!()
}

// Only the WebSocket and read-only initialization belong in this boundary.
// Forwarding, thread creation and user input always start after it returns.
pub(super) async fn connect<T>(
    ctx: &str,
    ns: &str,
    agent: &str,
    uid: &str,
    route: &Route,
    mut prepare: impl AsyncFnMut(Connection<Io>) -> Result<T>,
) -> Result<(Tunnel, T)> {
    ensure!(!agent.is_empty() && !uid.is_empty(), "missing identity");
    timeout(Duration::from_secs(110), async {
        #[cfg(feature = "proxy")]
        if let Route::Published(i) = route {
            ensure!(
                uid == i.uid && agent == i.agent,
                "Invitation target mismatch"
            );
            let (host, port) = i.destination()?;
            let token = std::env::var("CODEX_PROXY_TOKEN").context("Set CODEX_PROXY_TOKEN")?;
            return retry(async || {
                let io = tokio::net::TcpStream::connect((host.as_str(), port)).await?;
                let ws = authenticated(io, &host, i.ca.as_bytes(), &token, port).await?;
                Ok((
                    Tunnel::default(),
                    prepare(Connection::new(ws, route)).await?,
                ))
            })
            .await;
        }
        let token = if let Route::Proxy {
            token_env,
            companion,
            ..
        } = route
        {
            let token = if token_env.is_empty() {
                service_token(ctx, ns, agent, uid, companion).await?
            } else {
                std::env::var(token_env).with_context(|| format!("Missing token in {token_env}"))?
            };
            check_destination(&token, uid, companion)?;
            token
        } else {
            service_token(ctx, ns, agent, uid, "app").await?
        };
        retry(async || {
            let (tunnel, io, authority) = open_gateway(ctx, ns, &token).await?;
            let (ws, _) = tokio_tungstenite::client_async(format!("wss://{authority}/"), io)
                .await
                .context("Codex WebSocket handshake failed after gateway admission")?;
            Ok((tunnel, prepare(Connection::new(ws, route)).await?))
        })
        .await
    })
    .await
    .context("Agent startup timed out")?
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio_rustls::rustls::pki_types::pem::PemObject;
    #[tokio::test]
    async fn cold_upgrade_and_initialization_retry_only_before_application_traffic() -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut attempts = 0;
        let ids = retry(async || {
            attempts += 1;
            let n = attempts;
            let (a, mut b) = tokio::io::duplex(8192);
            let server = async move {
                if n == 1 {
                    let mut request = [0; 4];
                    b.read_exact(&mut request).await.unwrap();
                    assert_eq!(&request, b"GET ");
                    b.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                        .await
                        .unwrap();
                    return;
                }
                let mut ws = tokio_tungstenite::accept_async(b).await.unwrap();
                for method in ["initialize", "initialized", "thread/loaded/list"] {
                    let frame = ws.next().await.unwrap().unwrap();
                    let m: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                    assert_eq!(m["method"], method);
                    if n == 2 {
                        return;
                    }
                    if method != "initialized" {
                        ws.send(Message::Text(
                            json!({"id":m["id"],"result":{"data":["one"]}}).to_string(),
                        ))
                        .await
                        .unwrap();
                    }
                }
            };
            let client = async move {
                let (ws, _) = tokio_tungstenite::client_async("ws://localhost/", a).await?;
                let (_, ids) = super::super::initialize(Connection::fixture(ws, None)).await?;
                Ok(ids)
            };
            tokio::join!(server, client).1
        })
        .await?;
        assert_eq!(attempts, 3);
        assert_eq!(ids, ["one"]);
        Ok(())
    }

    #[tokio::test]
    async fn rejection_is_terminal() {
        use tokio_tungstenite::tungstenite::{Error, http::Response};
        for status in [400, 401, 403, 404, 429] {
            let mut calls = 0;
            let result: Result<()> = retry(async || {
                calls += 1;
                Err(Error::Http(Response::builder().status(status).body(None).unwrap()).into())
            })
            .await;
            assert!(result.is_err());
            assert_eq!(calls, 1);
        }
        assert!(!transient(&anyhow::anyhow!(
            "app-server rejected initialize"
        )));
    }

    #[test]
    fn profile_grant_cannot_redirect_chat() {
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        let payload =
            URL_SAFE_NO_PAD.encode(json!({"agent_uid":"a","service":"shared"}).to_string());
        let token = format!("head.{payload}.sig");
        assert!(check_destination(&token, "a", "shared").is_ok());
        assert!(check_destination(&token, "b", "shared").is_err());
        assert!(check_destination(&token, "a", "app").is_err());
        assert!(check_destination("bad", "a", "shared").is_err());
    }

    #[tokio::test]
    async fn same_turn_preserves_native_input_and_has_one_attribution_source() {
        use tokio_tungstenite::tungstenite::protocol::Role;
        let original = json!({"id":7,"method":"turn/start","params":{
          "threadId":"shared","input":[{"type":"text","text":"hi 🪴","text_elements":[{"byteRange":{"start":3,"end":7}}]}],
          "model":"selected"
        }});
        let frame = Message::Text(original.to_string());
        let proxy = Route::Proxy {
            name: "alias".into(),
            server_name: "test".into(),
            ca_file: "/tmp/test".into(),
            token_env: "TOKEN".into(),
            companion: "plugin".into(),
        };
        let (a, b) = tokio::io::duplex(4096);
        let socket = WebSocketStream::from_raw_socket(a, Role::Client, None).await;
        let mut peer = WebSocketStream::from_raw_socket(b, Role::Server, None).await;
        let mut conn = Connection::new(socket, &proxy);
        let mut cmd = tokio::process::Command::new("codex");
        cmd.env("TOKEN", "fixture");
        conn.prepare_child(&mut cmd);
        assert!(
            cmd.as_std()
                .get_envs()
                .any(|(key, v)| key == "TOKEN" && v.is_none())
        );
        conn.send(frame.clone()).await.unwrap();
        assert_eq!(peer.next().await.unwrap().unwrap(), frame);
        let mut conn = Connection::fixture(conn.socket, Some("alice"));
        conn.send(frame).await.unwrap();
        let actual = peer.next().await.unwrap().unwrap();
        let mut parsed: Value = serde_json::from_str(actual.to_text().unwrap()).unwrap();
        let prefix = parsed["params"]["input"].as_array_mut().unwrap().remove(0);
        assert_eq!(
            prefix,
            json!({"type":"text","text":"[Multiplayer teammate: alice]\n"})
        );
        assert_eq!(parsed, original);
        let other = Message::Text(r#"{ "method": "thread/start", "params": {} }"#.into());
        assert_eq!(outbound(other.clone(), Some("alice")).unwrap(), other);
    }

    #[tokio::test]
    #[allow(deprecated, clippy::result_large_err)]
    async fn verifies_server_before_sending_bearer() {
        use tokio_rustls::{
            TlsAcceptor,
            rustls::{ServerConfig, crypto::ring, pki_types::PrivateKeyDer},
        };
        use tokio_tungstenite::{accept_hdr_async, tungstenite::handshake::server::Request};
        let cert = rcgen::generate_simple_self_signed(vec![
            "proxy.test".into(),
            "agent.openshell.localhost".into(),
        ])
        .unwrap();
        let ca = cert.cert.pem();
        let config = ServerConfig::builder_with_provider(ring::default_provider().into())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.cert.der().clone()],
                PrivateKeyDer::from_pem_slice(cert.signing_key.serialize_pem().as_bytes()).unwrap(),
            )
            .unwrap();
        let server = TlsAcceptor::from(std::sync::Arc::new(config));
        for (name, port) in [
            ("wrong.test", 8080),
            ("proxy.test", PORT),
            ("agent.openshell.localhost", 8080),
        ] {
            let token = "test".repeat(if port == 8080 { 190 } else { 10 });
            let (a, b) = tokio::io::duplex(16384);
            let peer = async {
                let Ok(io) = server.accept(b).await else {
                    return false;
                };
                let _ws = accept_hdr_async(io, |req: &Request, res| {
                    assert_eq!(req.headers()["host"], format!("{name}:{port}"));
                    assert_eq!(req.headers()["authorization"], format!("Bearer {token}"));
                    Ok(res)
                })
                .await
                .unwrap();
                true
            };
            let (result, accepted) =
                tokio::join!(authenticated(a, name, ca.as_bytes(), &token, port), peer);
            assert_eq!(result.is_ok(), name != "wrong.test");
            assert_eq!(accepted, name != "wrong.test");
        }
    }
}
