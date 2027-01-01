//! A single session channel on a previously authenticated Grove stream.
//! Exec requests select fixed operations. No client string is run by a shell.
use super::*;
use russh::{
    server::{self, Msg, Session},
    Channel, ChannelId,
};
use tokio::sync::oneshot;

#[derive(PartialEq, Debug)]
enum Op {
    Version,
    Bootstrap,
    Proxy,
    Deny,
}
// Desktop wraps each operation in a login-shell command prefixed by a
// random eight-byte synchronization marker. Decode only that fixed field.
fn operation(command: &str) -> (Op, Vec<u8>) {
    if command == "codex app-server proxy" {
        return (Op::Proxy, vec![]);
    }
    if command == "codex --version" {
        return (Op::Version, vec![]);
    }
    desktop(command).unwrap_or((Op::Deny, vec![]))
}

fn desktop(command: &str) -> Option<(Op, Vec<u8>)> {
    let (_, payload) = command
        .strip_prefix("sh -c '")?
        .strip_suffix('\'')?
        .split_once(";; esac' sh '")?;
    let unquoted = payload.replace("'\\''", "'");
    let (marker, payload) = unquoted
        .strip_prefix("printf '%b' '")?
        .split_once("'; PATH=\"${CODEX_INSTALL_DIR:-$HOME/.local/bin}:$PATH\"; export PATH; ")?;
    if marker.len() != 32 {
        return None;
    }
    let bytes = marker
        .as_bytes()
        .chunks_exact(4)
        .map(|octal| {
            if octal[0] != b'\\' {
                return None;
            }
            u8::from_str_radix(std::str::from_utf8(&octal[1..]).ok()?, 8).ok()
        })
        .collect::<Option<Vec<u8>>>()?;
    let op = if payload.ends_with("&& exec codex app-server proxy") {
        Op::Proxy
    } else if payload == "command -v codex >/dev/null 2>&1 || exit 86; codex --version || exit 87" {
        Op::Version
    } else if payload.starts_with("uid=$(id -u)")
        && payload.contains("CODEX_SSH_SKIP_APP_SERVER_BOOT")
        && payload.contains("app-server --listen unix://")
    {
        Op::Bootstrap
    } else {
        return None;
    };
    Some((op, bytes))
}
struct Handler {
    channel: Option<Channel<Msg>>,
    send: Option<oneshot::Sender<Channel<Msg>>>,
    version: String,
}
impl server::Handler for Handler {
    type Error = russh::Error;
    async fn auth_none(&mut self, user: &str) -> Result<server::Auth, Self::Error> {
        Ok(if user == "grove" {
            server::Auth::Accept
        } else {
            server::Auth::reject()
        })
    }
    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: server::ChannelOpenHandle,
        _: &mut Session,
    ) -> Result<(), Self::Error> {
        if self.send.is_none() || self.channel.is_some() {
            reply
                .reject(russh::ChannelOpenFailure::AdministrativelyProhibited)
                .await;
        } else {
            self.channel = Some(channel);
            reply.accept().await;
        }
        Ok(())
    }
    async fn exec_request(
        &mut self,
        id: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let Some(channel) = self.channel.take().filter(|c| c.id() == id) else {
            return session.channel_failure(id);
        };
        let (op, marker) = operation(std::str::from_utf8(data).unwrap_or_default());
        if op == Op::Deny {
            return session.channel_failure(id);
        }
        session.channel_success(id)?;
        if !marker.is_empty() {
            session.data(id, marker)?;
        }
        if op == Op::Proxy {
            self.send
                .take()
                .ok_or(russh::Error::Disconnect)?
                .send(channel)
                .map_err(|_| russh::Error::Disconnect)?;
        } else {
            let response = if op == Op::Version {
                format!("codex-cli {}\n", self.version)
            } else {
                "10001\n".to_string()
            };
            session.data(id, response.into_bytes())?;
            session.exit_status_request(id, 0)?;
            session.eof(id)?;
            session.close(id)?;
        }
        Ok(())
    }
}

impl Proxy {
    pub(super) async fn ssh(&self, io: super::Socket, user: User, server: Upstream) -> Result<()> {
        let key = russh::keys::load_secret_key(self.store.join("ssh_host_ed25519_key"), None)?;
        let opts: Options = serde_json::from_str(&env::var("GROVE_OPTIONS")?)?;
        let version = opts.codex_version.context("SSH disabled")?;
        let mut config = server::Config::default();
        config.keys.push(key);
        config.inactivity_timeout = Some(Duration::from_secs(120));
        let (send, rx) = oneshot::channel();
        let handler = Handler {
            send: Some(send),
            channel: None,
            version,
        };
        let (_handle, session) = timeout(
            Duration::from_secs(10),
            server::start_stream(Arc::new(config), io, handler),
        )
        .await??;
        tokio::pin!(session);
        let ch = tokio::select! {
            result=&mut session=>return result.map_err(Into::into),
            ch=timeout(Duration::from_secs(25),rx)=>ch??,
        };
        let forward = async {
            let ws = timeout(
                Duration::from_secs(15),
                tokio_tungstenite::accept_async(ch.into_stream()),
            )
            .await??;
            self.relay(ws, server, user).await
        };
        tokio::pin!(forward);
        tokio::select! {
            result=&mut session=>{result?;forward.await},
            result=&mut forward=>result,
        }
    }
}
#[test]
fn no_shell() {
    for cmd in [
        "",
        "bash",
        "cat /etc/passwd",
        "sftp",
        "ssh",
        "codex exec hi",
    ] {
        assert_eq!(operation(cmd).0, Op::Deny)
    }
}
