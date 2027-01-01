#![cfg(feature = "proxy")]
use anyhow::Result;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{fs, process::Stdio};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{ServerConfig, crypto::ring, pki_types::PrivatePkcs8KeyDer},
};
use tokio_tungstenite::{
    accept_hdr_async,
    tungstenite::{Message, handshake::server::Request},
};

#[tokio::test]
async fn guest_uses_only_published_tls_and_its_own_bearer() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()])?;
    #[allow(deprecated)]
    let config = ServerConfig::builder_with_provider(ring::default_provider().into())
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.cert.der().clone()],
            PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()).into(),
        )?;
    let server = TlsAcceptor::from(std::sync::Arc::new(config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let invitation = dir.path().join("invite.json");
    let token = "ab".repeat(32);
    fs::write(&invitation,json!({"user":"bob","agent":"test","uid":"uid","endpoint":format!("wss://{}",listener.local_addr()?),"ca":cert.cert.pem()}).to_string())?;
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_grove"));
    child
        .env_clear()
        .env("HOME", dir.path())
        .env("CODEX_PROXY_TOKEN", &token)
        .args(["proxy", "join"])
        .arg(&invitation)
        .arg("--check")
        .kill_on_drop(true)
        .stdout(Stdio::piped());
    let peer = async {
        let socket = server.accept(listener.accept().await?.0).await?;
        #[allow(clippy::result_large_err)]
        let mut ws = accept_hdr_async(socket, |req: &Request, res| {
            assert_eq!(req.headers()["authorization"], format!("Bearer {token}"));
            Ok(res)
        })
        .await?;
        for method in ["initialize", "initialized", "thread/loaded/list"] {
            let q: Value = serde_json::from_str(ws.next().await.unwrap()?.to_text()?)?;
            assert_eq!(q["method"], method);
            if method != "initialized" {
                ws.send(Message::Text(
                    json!({"id":q["id"],"result":{"data":[]}}).to_string(),
                ))
                .await?;
            }
        }
        Ok::<_, anyhow::Error>(())
    };
    let (out, result) = tokio::time::timeout(std::time::Duration::from_secs(8), async {
        tokio::join!(child.output(), peer)
    })
    .await?;
    result?;
    let out = out?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("No loaded threads"));
    assert!(!String::from_utf8_lossy(&out.stdout).contains(&token));
    Ok(())
}
