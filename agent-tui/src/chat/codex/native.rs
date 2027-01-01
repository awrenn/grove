//! A private, short-lived Unix endpoint for the native Codex TUI.
use super::{attach, live_identity::Route};

use anyhow::{Context, Result, ensure};
use futures_util::{SinkExt, StreamExt};
use tokio::{
    net::UnixListener,
    process::Command,
    time::{Duration, timeout},
};
use tokio_tungstenite::{WebSocketStream, accept_async};

async fn relay<A: attach::Stream, B: attach::Stream>(
    mut local: WebSocketStream<A>,
    mut upstream: attach::Connection<B>,
) -> Result<()> {
    loop {
        tokio::select! {
            msg=local.next()=>match msg.transpose()?{
                Some(frame) if !frame.is_close()=>upstream.send(frame).await?,
                _=>return Ok(()),
            },
            msg=upstream.next()=>match msg.transpose()?{
                Some(frame) if !frame.is_close()=>local.send(frame).await?,
                _=>return Ok(()),
            }
        }
    }
}

pub fn launch(
    ctx: &str,
    ns: &str,
    name: &str,
    uid: &str,
    route: &Route,
    options: &super::Options,
) -> Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let dir = tempfile::Builder::new()
                .prefix("grove-")
                .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
                .tempdir()?;
            let path = dir.path().join("app.sock");
            let listener = UnixListener::bind(&path)?;
            eprintln!("Waking agent…");
            let (tunnel, ws) =
                attach::connect(ctx, ns, name, uid, route, async |ws| Ok(ws)).await?;
            let mut cmd = Command::new("codex");
            ws.prepare_child(&mut cmd);
            cmd.arg("--remote")
                .arg(format!("unix://{}", path.display()));
            if let Some(model) = &options.model {
                cmd.args(["--model", model]);
            }
            if let Some(id) = options.thread.as_deref().filter(|s| *s != "new") {
                cmd.args(["resume", id]);
            }
            let mut child = cmd.kill_on_drop(true).spawn().context("Start Codex TUI")?;
            let session = async {
                let (socket, _) = timeout(Duration::from_secs(30), listener.accept()).await??;
                drop(listener);
                let local = timeout(Duration::from_secs(10), accept_async(socket)).await??;
                relay(local, ws).await
            };
            let status = tokio::select! {
                status=child.wait()=>status?,
                result=session=>{
                    result?;
                    timeout(Duration::from_secs(5),child.wait()).await??
                }
            };
            tunnel.abort();
            ensure!(status.success(), "Codex exited with {status}");
            Ok(())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use tokio_tungstenite::tungstenite::{Message, protocol::Role};

    #[tokio::test]
    #[ignore = "requires Linux script and the Codex TUI"]
    async fn native_unix_client_handshake() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("app.sock");
        let listener = UnixListener::bind(&path)?;
        std::fs::write(
            dir.path().join("config.toml"),
            "check_for_update_on_startup = false\n",
        )?;
        let mut child = Command::new("script")
            .args([
                "-qec",
                "exec codex --remote \"unix://$HOME/app.sock\" --model fixture --no-alt-screen",
                "/dev/null",
            ])
            .current_dir(dir.path())
            .env_clear()
            .env("PATH", std::env::var("PATH")?)
            .env("HOME", dir.path())
            .env("CODEX_HOME", dir.path())
            .env("TERM", "xterm-256color")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let result=timeout(Duration::from_secs(10),async {
            let local=accept_async(listener.accept().await?.0).await?;
            let (a,b)=tokio::io::duplex(16384);
            let upstream=WebSocketStream::from_raw_socket(a,Role::Client,None).await;
            let mut server=WebSocketStream::from_raw_socket(b,Role::Server,None).await;
            let task=tokio::spawn(relay(local,attach::Connection::fixture(upstream,Some("alice"))));
            let init:Value=serde_json::from_str(server.next().await.context("initialize missing")??.to_text()?)?;
            ensure!(init["method"]=="initialize","unexpected request");
            server.send(Message::Text(json!({"id":init["id"],"result":{"userAgent":"test","platformFamily":"unix","platformOs":"linux","codexHome":dir.path()}}).to_string())).await?;
            let msg:Value=serde_json::from_str(server.next().await.context("initialized missing")??.to_text()?)?;
            ensure!(msg["method"]=="initialized","unexpected acknowledgement");
            task.abort();
            Ok::<(),anyhow::Error>(())
        }).await;
        let _ = child.kill().await;
        result?
    }
}
