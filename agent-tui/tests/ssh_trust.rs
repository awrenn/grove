#![cfg(all(unix, feature = "proxy"))]
//! Use the real CLI and OpenSSH against a disposable, loopback-only Grove service.
use anyhow::{Result, ensure};
use russh::{
    Channel, ChannelId,
    keys::{PrivateKey, ssh_key::private::Ed25519Keypair},
    server,
};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    process::Command,
};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{
        ServerConfig,
        crypto::ring,
        pki_types::{PrivateKeyDer, pem::PemObject},
    },
};

struct Host(Option<Channel<server::Msg>>);
impl server::Handler for Host {
    type Error = russh::Error;
    async fn auth_none(&mut self, user: &str) -> Result<server::Auth, Self::Error> {
        assert_eq!(user, "grove");
        Ok(server::Auth::Accept)
    }
    async fn channel_open_session(
        &mut self,
        channel: Channel<server::Msg>,
        reply: server::ChannelOpenHandle,
        _: &mut server::Session,
    ) -> Result<(), Self::Error> {
        self.0 = Some(channel);
        reply.accept().await;
        Ok(())
    }
    async fn exec_request(
        &mut self,
        id: ChannelId,
        data: &[u8],
        s: &mut server::Session,
    ) -> Result<(), Self::Error> {
        assert_eq!(data, b"codex --version");
        s.channel_success(id)?;
        s.exit_status_request(id, 0)?;
        s.eof(id)?;
        s.close(id)
    }
}

async fn serve(listener: &TcpListener, tls: &TlsAcceptor, seed: u8) -> Result<()> {
    for action in ["resolve", "token", "connect"] {
        let mut io = tls.accept(listener.accept().await?.0).await?;
        if action != "connect" {
            ensure!(io.read_u32().await? == u32::from_be_bytes(*b"GRE1"));
            let mut buf = vec![0; io.read_u32().await? as usize];
            io.read_exact(&mut buf).await?;
            let req: Value = serde_json::from_slice(&buf)?;
            ensure!(
                req["action"] == action && req["name"] == "assistant" && req["bearer"] == "fixture"
            );
            let reply = if action == "resolve" {
                json!({"uid":"uid"})
            } else {
                ensure!(req["uid"] == "uid" && req["service"] == "multiplayer");
                json!({"agent":"uid","service":"multiplayer","token":"a".repeat(32)})
            }
            .to_string();
            io.write_u32(reply.len() as u32).await?;
            io.write_all(reply.as_bytes()).await?;
            io.shutdown().await?;
        } else {
            ensure!(io.read_u32().await? == u32::from_be_bytes(*b"GRS1"));
            ensure!(grove::transport::read(&mut io).await? == ("a".repeat(32), false));
            io.write_all(b"\x01\x00\x04test").await?;
            let mut config = server::Config::default();
            config
                .keys
                .push(PrivateKey::from(Ed25519Keypair::from_seed(&[seed; 32])));
            let (_handle, session) = server::start_stream(Arc::new(config), io, Host(None)).await?;
            let _ = session.await;
        }
    }
    Ok(())
}

#[tokio::test]
async fn trust_pins_once_and_refuses_changes() -> Result<()> {
    let home = tempfile::tempdir()?;
    let root = home.path();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = listener.local_addr()?.to_string();
    let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()])?;
    #[allow(deprecated)]
    let config = ServerConfig::builder_with_provider(ring::default_provider().into())
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.cert.der().clone()],
            PrivateKeyDer::from_pem_slice(cert.signing_key.serialize_pem().as_bytes())?,
        )?;
    let tls = TlsAcceptor::from(Arc::new(config));
    std::fs::write(root.join("ca"), cert.cert.pem())?;
    std::fs::create_dir(root.join("grove"))?;
    std::fs::write(
        root.join("grove/session.json"),
        json!({"target":format!("tls://{endpoint}"),"session":"fixture","expires":4102444800_i64})
            .to_string(),
    )?;
    let file = root.join(".ssh/known_hosts");
    let mut pin = None;
    for (first, second, ok) in [(1, 2, false), (1, 1, true), (1, 1, true), (2, 2, false)] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_grove"));
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", root)
            .env("XDG_CONFIG_HOME", root)
            .env("GROVE_GATEWAY_CA", root.join("ca"))
            .args([
                "--gateway",
                &endpoint,
                "plugin",
                "mpai",
                "ssh-trust",
                "assistant",
            ])
            .kill_on_drop(true);
        let fixture = async {
            serve(&listener, &tls, first).await?;
            serve(&listener, &tls, second).await
        };
        let output = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::pin!(fixture);
            let out = cmd.output();
            tokio::pin!(out);
            tokio::select! {
                result=&mut out=>Ok::<_,anyhow::Error>(result?),
                result=&mut fixture=>{result?;Ok(out.await?)}
            }
        })
        .await??;
        assert_eq!(
            output.status.success(),
            ok,
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        if ok && pin.is_none() {
            let saved = std::fs::read_to_string(&file)?;
            assert!(saved.starts_with("assistant.grove.invalid ssh-ed25519 "));
            pin = Some(saved);
        }
        assert_eq!(std::fs::read_to_string(&file).ok(), pin);
    }
    Ok(())
}
