//! Native WSS -> one WebSocket per client on the workload's TLS endpoint.
mod directory;
mod ssh;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
type Upstream = WebSocketStream<tokio_rustls::client::TlsStream<TcpStream>>;
type Socket = BufReader<tokio_rustls::server::TlsStream<TcpStream>>;
mod policy;
use anyhow::{ensure, Context, Result};
use futures_util::{SinkExt, StreamExt};
use policy::{Directory, Turns, User};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    env,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::Semaphore,
    time::timeout,
};
use tokio_rustls::{rustls::ServerConfig, TlsAcceptor};
use tokio_tungstenite::{
    accept_hdr_async, client_async,
    tungstenite::{
        client::IntoClientRequest,
        handshake::server::{ErrorResponse, Request, Response},
        http::{HeaderValue, StatusCode},
        Message,
    },
    WebSocketStream,
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Options {
    #[serde(default = "default_limit")]
    max_clients: String,
    codex_version: Option<String>,
}
fn default_limit() -> String {
    "32".into()
}
const WORKLOAD: &str = "x-grove-workload-token";
const VERIFIED: &str = "x-grove-workload-verified";

fn workload_header(token: &str) -> Result<HeaderValue> {
    ensure!(
        !token.is_empty() && !token.contains(char::is_whitespace),
        "invalid workload token"
    );
    let mut header = HeaderValue::from_str(token)?;
    header.set_sensitive(true);
    Ok(header)
}
struct Proxy {
    workload: HeaderValue,
    agent: String,
    endpoint: String,
    trust: PathBuf,
    store: PathBuf,
    source: directory::Source,
    turns: Mutex<Turns>,
}
impl Proxy {
    fn directory(&self) -> Result<Directory> {
        self.source.read(&self.store, &self.agent)
    }
    #[allow(deprecated)]
    fn tls(&self) -> Result<TlsAcceptor> {
        let pem = std::fs::read(self.store.join("tls.crt"))?;
        let key = std::fs::read(self.store.join("tls.key"))?;
        let certs = rustls_pemfile::certs(&mut &pem[..]).collect::<std::io::Result<Vec<_>>>()?;
        let private = rustls_pemfile::private_key(&mut &key[..])?.context("missing TLS key")?;
        Ok(TlsAcceptor::from(Arc::new(
            ServerConfig::builder_with_provider(Arc::new(
                tokio_rustls::rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(certs, private)?,
        )))
    }
    async fn connect<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
        &self,
        tls: S,
    ) -> Result<(WebSocketStream<S>, User)> {
        let dir = self.directory()?;
        let mut who = None;
        let ws = accept_hdr_async(tls, |req: &Request, res: Response| {
            let auth = req.headers().get_all("authorization");
            if auth.iter().count() == 1
                && !req.headers().contains_key("origin")
                && req.uri().path() == "/"
                && req.uri().query().is_none()
            {
                who = auth
                    .iter()
                    .next()
                    .and_then(|h| h.to_str().ok())
                    .and_then(|s| s.strip_prefix("Bearer "))
                    .and_then(|s| self.source.authenticate(&dir, s));
            }
            if who.is_none() {
                let mut reply = ErrorResponse::new(None);
                *reply.status_mut() = StatusCode::UNAUTHORIZED;
                return Err(reply);
            }
            Ok(res)
        })
        .await?;
        Ok((ws, who.context("missing identity")?))
    }
    #[allow(deprecated)]
    async fn upstream(&self) -> Result<Upstream> {
        use tokio_rustls::{
            rustls::{ClientConfig, RootCertStore},
            TlsConnector,
        };
        let uri: tokio_tungstenite::tungstenite::http::Uri = self.endpoint.parse()?;
        ensure!(uri.scheme_str() == Some("wss"), "expected wss endpoint");
        let host = uri.host().context("missing endpoint host")?;
        let mut roots = RootCertStore::empty();
        let pem = std::fs::read(&self.trust)?;
        for cert in rustls_pemfile::certs(&mut &pem[..]) {
            roots.add(cert?)?;
        }
        ensure!(!roots.is_empty(), "empty application trust store");
        let config = ClientConfig::builder_with_provider(Arc::new(
            tokio_rustls::rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
        let tcp = TcpStream::connect((host, uri.port_u16().unwrap_or(443))).await?;
        let stream = TlsConnector::from(Arc::new(config))
            .connect(host.to_owned().try_into()?, tcp)
            .await?;
        // Build a fresh request. Client credentials terminate at the proxy.
        let mut request = self.endpoint.as_str().into_client_request()?;
        request
            .headers_mut()
            .insert(WORKLOAD, self.workload.clone());
        let (socket, response) = client_async(request, stream).await?;
        ensure!(
            response.headers().get(VERIFIED).is_some_and(|h| h == "1"),
            "agent did not confirm workload authentication"
        );
        Ok(socket)
    }
    async fn serve(&self, tcp: TcpStream) -> Result<()> {
        let (io, head) = timeout(Duration::from_secs(10), async {
            let mut io = BufReader::new(self.tls()?.accept(tcp).await?);
            let mut head = [0; 7];
            io.read_exact(&mut head).await?;
            Ok::<_, anyhow::Error>((io, head))
        })
        .await??;
        if &head[..4] == b"GET " {
            let (r, w) = tokio::io::split(io);
            let io = tokio::io::join(std::io::Cursor::new(head).chain(r), w);
            let (client, user) = timeout(Duration::from_secs(10), self.connect(io)).await??;
            let server = timeout(Duration::from_secs(25), self.upstream()).await??;
            return self.relay(client, server, user).await;
        }
        let mut io = io;
        let user = timeout(Duration::from_secs(10), async {
            let n = u16::from_be_bytes([head[5], head[6]]) as usize;
            ensure!(
                &head[..5] == b"GRV1\0" && (32..=8192).contains(&n),
                "invalid preamble"
            );
            let mut token = vec![0; n];
            io.read_exact(&mut token).await?;
            let user = self
                .source
                .authenticate(&self.directory()?, std::str::from_utf8(&token)?)
                .context("denied")?;
            Ok::<_, anyhow::Error>(user)
        })
        .await??;
        // The gateway retries a failed service handshake while retaining demand.
        // Only acknowledge after the workload accepts this session's WebSocket.
        let server = timeout(Duration::from_secs(5), self.upstream()).await??;
        ensure!(self.directory()?.allows(&user), "access changed");
        io.write_u8(1).await?;
        io.flush().await?;
        if timeout(Duration::from_secs(15), io.fill_buf())
            .await??
            .first()
            == Some(&b'S')
        {
            return self.ssh(io, user, server).await;
        }
        let ws = timeout(Duration::from_secs(10), tokio_tungstenite::accept_async(io)).await??;
        self.relay(ws, server, user).await
    }
    async fn relay<C, S>(
        &self,
        mut client: WebSocketStream<C>,
        mut server: WebSocketStream<S>,
        user: User,
    ) -> Result<()>
    where
        C: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        let conn = uuid::Uuid::new_v4();
        let mut connected = true;
        let revoked = self.source.revoked(&self.store, &self.agent, &user);
        tokio::pin!(revoked);
        loop {
            if !connected && !self.turns.lock().unwrap().owns(conn) {
                break;
            }
            tokio::select! {
                _ = &mut revoked, if connected => {
                    connected = false;
                    let _ = timeout(Duration::from_secs(1), client.close(None)).await;
                }
                raw = client.next(), if connected => {
                    let text = match raw {
                        Some(Ok(Message::Text(t))) => t,
                        Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                        _ => { connected = false; continue; }
                    };
                    let Ok(msg) = serde_json::from_str::<Value>(&text) else {
                        connected = false;
                        continue;
                    };
                    let Ok(dir) = self.directory() else { connected = false; continue; };
                    if !dir.allows(&user) { connected = false; continue; }
                    let result = self.turns.lock().unwrap().request(&dir, &user, conn, &msg);
                    match result {
                        Ok(v) => timeout(Duration::from_secs(15), server.send(Message::text(v.to_string()))).await??,
                        Err(_) => {
                            let err = json!({"id":msg["id"], "error":{
                                "code":-32001, "message":"Codex Proxy denied this request or the thread is busy"
                            }});
                            connected = matches!(timeout(Duration::from_secs(15),
                                client.send(Message::text(err.to_string()))).await, Ok(Ok(())));
                        }
                    }
                }
                raw = server.next() => {
                    let text = match raw {
                        Some(Ok(Message::Text(t))) => t,
                        Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                        _ => break,
                    };
                    let msg: Value = serde_json::from_str(&text)?;
                    self.turns.lock().unwrap().observe(conn, &msg);
                    if msg.get("method").is_some() && msg.get("id").is_some() {
                        // Interactive server approvals must never be delegated to guests.
                        let denied = json!({"id":msg["id"], "error":{
                            "code":-32601, "message":"No approval authority"
                        }});
                        timeout(Duration::from_secs(15), server.send(Message::text(denied.to_string()))).await??;
                    } else if connected {
                        connected = matches!(timeout(Duration::from_secs(15),
                            client.send(Message::Text(text))).await, Ok(Ok(())));
                    }
                }
            }
        }
        // A lost upstream is ambiguous. Do not silently replace an active payer.
        if self.turns.lock().unwrap().owns(conn) {
            eprintln!("lost upstream with an active turn; thread remains locked");
        }
        Ok(())
    }
}
#[tokio::main]
async fn main() -> Result<()> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut terminate = signal(SignalKind::terminate())?;
    tokio::select! {
        _ = terminate.recv() => Ok(()),
        result = listen() => result,
    }
}

async fn listen() -> Result<()> {
    let agent = env::var("GROVE_AGENT")?;
    let proxy = Arc::new(Proxy {
        workload: workload_header(&env::var("GROVE_WORKLOAD_TOKEN")?)?,
        source: directory::Source::in_cluster(&agent)?,
        agent,
        endpoint: env::var("GROVE_ENDPOINT")?,
        trust: env::var("GROVE_CA")?.into(),
        store: env::var("GROVE_STORE")?.into(),
        turns: Mutex::default(),
    });
    let opts: Options = serde_json::from_str(&env::var("GROVE_OPTIONS")?)?;
    let limit = opts.max_clients.parse::<usize>()?;
    ensure!((1..=256).contains(&limit), "invalid maxClients");
    let slots = Arc::new(Semaphore::new(limit));
    timeout(Duration::from_secs(45), async {
        while proxy.directory().is_err() {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .context("proxy directory unavailable or signing key mismatch")?;
    proxy.tls().context("invalid proxy TLS configuration")?;
    let listener = TcpListener::bind("0.0.0.0:8443").await?;
    loop {
        let (stream, _) = listener.accept().await?;
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            continue;
        };
        let proxy = proxy.clone();
        tokio::spawn(async move {
            let _slot = slot;
            // Handshake errors can carry headers. Never log raw transport errors.
            let _ = proxy.serve(stream).await;
        });
    }
}

#[cfg(test)]
async fn accept_async<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    stream: S,
) -> Result<WebSocketStream<S>> {
    Ok(
        accept_hdr_async(stream, |req: &Request, mut response: Response| {
            assert!(!req.headers().contains_key("authorization"));
            assert_eq!(req.headers().get_all(WORKLOAD).iter().count(), 1);
            assert_eq!(req.headers()[WORKLOAD], "fixture.workload.token");
            response
                .headers_mut()
                .insert(VERIFIED, HeaderValue::from_static("1"));
            Ok(response)
        })
        .await?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tokio_rustls::{
        rustls::{ClientConfig, RootCertStore},
        TlsConnector,
    };

    #[tokio::test]
    async fn native_wss_to_wss_auth_and_revocation() -> Result<()> {
        timeout(Duration::from_secs(10), shared_thread(false)).await?
    }

    #[tokio::test]
    #[ignore = "requires the OpenShell inference router and Python"]
    async fn two_clients_same_thread_distinct_credentials() -> Result<()> {
        timeout(Duration::from_secs(15), shared_thread(true)).await?
    }

    #[tokio::test]
    async fn rejects_untrusted_certificate_and_unverified_upgrade() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = dir.path();
        let server = rcgen::generate_simple_self_signed(vec!["localhost".into()])?;
        let other = rcgen::generate_simple_self_signed(vec!["localhost".into()])?;
        fs::write(store.join("tls.crt"), server.cert.pem())?;
        fs::write(store.join("tls.key"), server.signing_key.serialize_pem())?;
        fs::write(store.join("ca.crt"), other.cert.pem())?;
        let (source, _access, _bindings, _groups, _accounts, _trust, _token) =
            register_test_user(store, "test", "test", [2; 32])?;
        let backend = TcpListener::bind("127.0.0.1:0").await?;
        let proxy = Proxy {
            store: store.into(),
            source,
            workload: workload_header("fixture.workload.token")?,
            endpoint: format!("wss://localhost:{}/", backend.local_addr()?.port()),
            trust: store.join("ca.crt"),
            agent: "test".into(),
            turns: Mutex::default(),
        };
        let acceptor = proxy.tls()?;
        let (client, server) = timeout(Duration::from_secs(5), async {
            tokio::join!(proxy.upstream(), async {
                acceptor.accept(backend.accept().await.unwrap().0).await
            })
        })
        .await?;
        assert!(server.is_err());
        let error = client.unwrap_err();
        let tls = error
            .downcast_ref::<std::io::Error>()
            .and_then(|e| e.get_ref())
            .and_then(|e| e.downcast_ref::<tokio_rustls::rustls::Error>());
        assert!(
            matches!(
                tls,
                Some(tokio_rustls::rustls::Error::InvalidCertificate(_))
            ),
            "{error:?}"
        );

        // Even a trusted endpoint must explicitly acknowledge verification.
        fs::write(store.join("ca.crt"), fs::read(store.join("tls.crt"))?)?;
        let (client, server) = timeout(Duration::from_secs(5), async {
            tokio::join!(proxy.upstream(), async {
                let stream = acceptor.accept(backend.accept().await?.0).await?;
                tokio_tungstenite::accept_async(stream).await?;
                Ok::<_, anyhow::Error>(())
            })
        })
        .await?;
        server?;
        assert!(client.unwrap_err().to_string().contains("did not confirm"));
        Ok(())
    }

    #[tokio::test]
    #[allow(deprecated)]
    async fn preamble_waits_for_verified_upstream_and_reuses_it() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = dir.path();
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])?;
        fs::write(store.join("tls.crt"), cert.cert.pem())?;
        fs::write(store.join("tls.key"), cert.signing_key.serialize_pem())?;
        let (source, _a, _b, _g, _r, _t, token) =
            register_test_user(store, "test", "alice", [2; 32])?;
        let mut roots = RootCertStore::empty();
        roots.add(cert.cert.der().clone())?;
        let tls = TlsConnector::from(Arc::new(
            ClientConfig::builder_with_provider(Arc::new(
                tokio_rustls::rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_no_client_auth(),
        ));
        let backend = TcpListener::bind("127.0.0.1:0").await?;
        let proxy = Proxy {
            store: store.into(),
            source,
            workload: workload_header("fixture.workload.token")?,
            endpoint: format!("wss://localhost:{}/", backend.local_addr()?.port()),
            trust: store.join("tls.crt"),
            agent: "test".into(),
            turns: Mutex::default(),
        };
        let acceptor = proxy.tls()?;
        let tcp = TcpListener::bind("127.0.0.1:0").await?;
        let addr = tcp.local_addr()?;
        let task = tokio::spawn(async move { proxy.serve(tcp.accept().await?.0).await });
        timeout(Duration::from_secs(5), async {
            let mut client = tls
                .connect("localhost".try_into()?, TcpStream::connect(addr).await?)
                .await?;
            client.write_all(b"GRV1\0").await?;
            client.write_u16(token.len() as u16).await?;
            client.write_all(token.as_bytes()).await?;
            client.flush().await?;
            let upstream = acceptor.accept(backend.accept().await?.0).await?;
            assert!(timeout(Duration::from_millis(50), client.read_u8())
                .await
                .is_err());
            let mut server = accept_async(upstream).await?;
            assert_eq!(client.read_u8().await?, 1);
            let (mut ws, _) = client_async("wss://localhost/", client).await?;
            ws.send(Message::text(
                r#"{"method":"initialize","id":1,"params":{}}"#,
            ))
            .await?;
            let got = server.next().await.context("missing initialization")??;
            assert_eq!(
                serde_json::from_str::<Value>(got.to_text()?)?["method"],
                "initialize"
            );
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        task.abort();
        Ok(())
    }

    #[allow(deprecated)]
    async fn shared_thread(check_router: bool) -> Result<()> {
        const AGENT: &str = "00000000-0000-0000-0000-000000000001";
        let dir = tempfile::tempdir()?;
        let store = dir.path();
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])?;
        fs::write(store.join("tls.crt"), cert.cert.pem())?;
        fs::write(store.join("tls.key"), cert.signing_key.serialize_pem())?;
        let (source, _access, bindings, _groups, accounts, _trust, token) =
            register_test_user(store, AGENT, "alice", [9; 32])?;
        let (_, _, bob_bindings, _, _, _, bob_token) =
            register_test_user(store, AGENT, "bob", [9; 32])?;
        bindings.send_modify(|m| {
            m.as_mut()
                .unwrap()
                .extend(bob_bindings.borrow().clone().unwrap())
        });
        let mut roots = RootCertStore::empty();
        roots.add(cert.cert.der().clone())?;
        let provider = tokio_rustls::rustls::crypto::ring::default_provider();
        let cfg = ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_no_client_auth();
        let tls = TlsConnector::from(Arc::new(cfg));
        let backend = TcpListener::bind("127.0.0.1:0").await?;
        let proxy = Arc::new(Proxy {
            store: store.into(),
            source,
            workload: workload_header("fixture.workload.token")?,
            endpoint: format!("wss://localhost:{}/", backend.local_addr()?.port()),
            trust: store.join("tls.crt"),
            agent: AGENT.into(),
            turns: Mutex::default(),
        });
        let acceptor = proxy.tls()?;
        let tcp = TcpListener::bind("127.0.0.1:0").await?;
        let addr = tcp.local_addr()?;
        let gateway = tokio::spawn(async move {
            assert!(proxy.serve(tcp.accept().await.unwrap().0).await.is_err());
            let mut connections = tokio::task::JoinSet::new();
            for _ in 0..2 {
                let proxy = proxy.clone();
                let tcp = tcp.accept().await.unwrap().0;
                connections.spawn(async move { proxy.serve(tcp).await });
            }
            assert!(proxy.serve(tcp.accept().await.unwrap().0).await.is_err());
            assert!(proxy.serve(tcp.accept().await.unwrap().0).await.is_err());
            while let Some(session) = connections.join_next().await {
                session.unwrap().unwrap();
            }
        });
        let connect = |key: String| {
            let tls = tls.clone();
            async move {
                let stream = tls
                    .connect(
                        "localhost".try_into().unwrap(),
                        TcpStream::connect(addr).await.unwrap(),
                    )
                    .await
                    .unwrap();
                let mut req = "wss://localhost/".into_client_request().unwrap();
                req.headers_mut()
                    .insert("Authorization", format!("Bearer {key}").parse().unwrap());
                client_async(req, stream).await
            }
        };
        assert!(
            matches!(connect("wrong".repeat(12)).await,Err(tokio_tungstenite::tungstenite::Error::Http(r)) if r.status()==401)
        );
        let (mut client, _) = connect(token).await?;
        let mut upstream = accept_async(acceptor.accept(backend.accept().await?.0).await?).await?;
        client.send(Message::text(json!({"method":"initialize","id":1,"params":{"clientInfo":{"name":"codex-tui","version":"test"}}}).to_string())).await?;
        let init: Value = serde_json::from_str(upstream.next().await.unwrap()?.to_text()?)?;
        assert_eq!(init["params"]["capabilities"]["experimentalApi"], true);
        let result = Message::text(r#"{"id":1,"result":{"userAgent":"fixture"}}"#);
        upstream.send(result.clone()).await?;
        assert_eq!(client.next().await.unwrap()?, result);
        client
            .send(Message::text(
                r#"{"id":3,"method":"thread/start","params":{}}"#,
            ))
            .await?;
        let start: Value = serde_json::from_str(upstream.next().await.unwrap()?.to_text()?)?;
        assert_eq!(start["method"], "thread/start");
        let result = Message::text(r#"{"id":3,"result":{"thread":{"id":"new"}}}"#);
        upstream.send(result.clone()).await?;
        assert_eq!(client.next().await.unwrap()?, result);
        let (mut bob, _) = connect(bob_token.clone()).await?;
        let mut bob_upstream =
            accept_async(acceptor.accept(backend.accept().await?.0).await?).await?;
        bob.send(Message::text(
            r#"{"id":4,"method":"thread/resume","params":{"threadId":"new"}}"#,
        ))
        .await?;
        let msg: Value = serde_json::from_str(bob_upstream.next().await.unwrap()?.to_text()?)?;
        assert_eq!(msg["method"], "thread/resume");
        assert_eq!(msg["params"]["threadId"], "new");
        let resumed = Message::text(r#"{"id":4,"result":{"thread":{"id":"new"}}}"#);
        bob_upstream.send(resumed.clone()).await?;
        assert_eq!(bob.next().await.unwrap()?, resumed);

        let mut requests = vec![];
        for (actor, turn, client, server) in [
            ("alice", "one", &mut client, &mut upstream),
            ("bob", "two", &mut bob, &mut bob_upstream),
        ] {
            let input = json!({"type":"text","text":format!("message {turn}")});
            client
                .send(Message::text(
                    json!({"method":"turn/start","id":5,"params":{
                        "threadId":"new","input":[input]
                    }})
                    .to_string(),
                ))
                .await?;
            let req: Value = serde_json::from_str(server.next().await.unwrap()?.to_text()?)?;
            let params = &req["params"];
            assert_eq!(params["threadId"], "new");
            assert_eq!(
                params["input"],
                json!([{"type":"text","text":format!("[Multiplayer teammate: {actor}]\n")},input])
            );
            requests.push(params.clone());
            for event in [
                json!({"id":5,"result":{"turn":{"id":turn}}}),
                json!({"method":"turn/completed","params":{"threadId":"new","turn":{"id":turn,"status":"completed"}}}),
            ] {
                let frame = Message::text(event.to_string());
                server.send(frame.clone()).await?;
                assert_eq!(client.next().await.unwrap()?, frame);
            }
        }
        assert_ne!(
            requests[0]["responsesapiClientMetadata"],
            requests[1]["responsesapiClientMetadata"]
        );
        if check_router {
            use std::io::Write;
            let mut router = std::process::Command::new("python3")
                .args(["-B", "-c", include_str!("../tests/shared_turns.py")])
                .current_dir(std::env::var("CODEX_ROUTER_SOURCE")?)
                .stdin(std::process::Stdio::piped())
                .spawn()?;
            router
                .stdin
                .take()
                .unwrap()
                .write_all(&serde_json::to_vec(&requests)?)?;
            ensure!(router.wait()?.success(), "wrong upstream credential");
        }
        let revision = |epoch: u64| {
            accounts.send_modify(|m| {
                m.as_mut()
                    .unwrap()
                    .get_mut("grove-account-revisions")
                    .unwrap()
                    .data["data"]["revisions"] = json!(json!({"human:bob":epoch}).to_string());
            })
        };
        revision(1);
        assert!(matches!(
            timeout(Duration::from_secs(2), bob.next()).await?,
            Some(Ok(Message::Close(_)))
        ));
        assert!(
            matches!(connect(bob_token.clone()).await,Err(tokio_tungstenite::tungstenite::Error::Http(r)) if r.status()==401)
        );
        revision(2);
        assert!(
            matches!(connect(bob_token).await,Err(tokio_tungstenite::tungstenite::Error::Http(r)) if r.status()==401)
        );
        client
            .send(Message::text(
                r#"{"id":2,"method":"thread/list","params":{}}"#,
            ))
            .await?;
        let msg: Value = serde_json::from_str(upstream.next().await.unwrap()?.to_text()?)?;
        assert_eq!(msg["method"], "thread/list");
        bindings.send_replace(None);
        assert!(matches!(
            timeout(Duration::from_secs(2), client.next()).await?,
            Some(Ok(Message::Close(_)))
        ));
        timeout(Duration::from_secs(2), gateway).await??;
        assert!(!matches!(upstream.next().await, Some(Ok(Message::Text(_)))));
        Ok(())
    }
}

#[cfg(test)]
use directory::register_test_user;

// Native CLI compatibility check. Only the remote UI runs, with an empty
// CODEX_HOME and a mock TLS peer. No agent, model or cluster is involved.
#[cfg(test)]
#[tokio::test]
#[ignore = "requires the native Codex TUI and a Linux PTY"]
async fn native_tui_handshake() -> Result<()> {
    use std::fs;
    let dir = tempfile::tempdir()?;
    let store = dir.path();
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])?;
    let pem = store.join("tls.crt");
    fs::write(&pem, cert.cert.pem())?;
    fs::write(store.join("tls.key"), cert.signing_key.serialize_pem())?;

    let (source, _access, _bindings, _groups, _accounts, _trust, token) =
        register_test_user(store, "test", "test", [2; 32])?;
    fs::write(
        store.join("config.toml"),
        "check_for_update_on_startup = false\n",
    )?;
    let backend = TcpListener::bind("127.0.0.1:0").await?;
    let proxy = Proxy {
        store: store.into(),
        source,
        workload: workload_header("fixture.workload.token")?,
        endpoint: format!("wss://localhost:{}/", backend.local_addr()?.port()),
        trust: store.join("tls.crt"),
        agent: "test".into(),
        turns: Mutex::default(),
    };
    let acceptor = proxy.tls()?;
    let tcp = TcpListener::bind("127.0.0.1:0").await?;
    let port = tcp.local_addr()?.port();
    let mut client=tokio::process::Command::new("script").args(["-qec",
        &format!("exec codex --remote wss://localhost:{port} --remote-auth-token-env TEST_TOKEN --no-alt-screen"),"/dev/null"])
        .current_dir(store).env_clear().env("PATH",env::var("PATH")?).env("HOME",store)
        .env("TERM","xterm-256color").env("CODEX_HOME",store).env("CODEX_CA_CERTIFICATE",&pem)
        .env("SSL_CERT_FILE",&pem).env("TEST_TOKEN",token)
        .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped())
        .kill_on_drop(true).spawn()?;
    let gateway = tokio::spawn(async move { proxy.serve(tcp.accept().await?.0).await });
    let result=timeout(Duration::from_secs(10),async {
        let mut mock=accept_async(acceptor.accept(backend.accept().await?.0).await?).await?;
        let frame=mock.next().await.context("no initialize")??;
        let init:Value=serde_json::from_str(frame.to_text()?)?;
        ensure!(init["method"]=="initialize","expected initialize");
        ensure!(init["params"]["capabilities"]["experimentalApi"]==true,"missing metadata capability");
        let ack=json!({"id":init["id"],"result":{"userAgent":"mock","platformFamily":"unix","platformOs":"linux","codexHome":store}});
        mock.send(Message::text(ack.to_string())).await?;
        let frame=mock.next().await.context("client did not acknowledge initialize")??;
        let ready:Value=serde_json::from_str(frame.to_text()?)?;
        ensure!(ready["method"]=="initialized","expected initialized");
        Ok::<_,anyhow::Error>(())
    }).await;
    let _ = client.kill().await;
    if result.is_err() && gateway.is_finished() {
        gateway.await??;
    }
    result??;
    Ok(())
}
