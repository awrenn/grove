use super::{
    Action, Author, Backend, Capabilities, Commands, Delivery, Invalidate, Message, Target, Thread,
    Update, Updates,
};
use anyhow::{Context, Result, bail, ensure};
use rcgen::{CertificateParams, KeyPair};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_rustls::{
    TlsConnector,
    rustls::{
        ClientConfig, RootCertStore,
        pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    },
};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
#[cfg(windows)]
#[path = "windows_key.rs"]
mod windows_key;
#[cfg(windows)]
use windows_key::{initialize, load};

pub(crate) fn directory() -> Result<PathBuf> {
    Ok(std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            if cfg!(windows) {
                std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
            } else {
                None
            }
        })
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .context("missing config directory")?
        .join("grove"))
}
#[cfg(unix)]
fn load(dir: &Path) -> Result<Vec<u8>> {
    let path = dir.join("identity.key");
    ensure!(
        path.metadata()?.permissions().mode() & 0o077 == 0,
        "identity.key must be private"
    );
    Ok(fs::read(path)?)
}
pub(crate) fn device_tls() -> Result<TlsConnector> {
    let dir = directory()?;
    credentials(
        &dir,
        &serde_json::from_slice(&fs::read(dir.join("identity.json"))?)?,
    )
}
fn credentials(dir: &Path, bundle: &Value) -> Result<TlsConnector> {
    let pem = |k: &str| bundle[k].as_str().context("invalid identity bundle");
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from_pem_slice(pem("ca")?.as_bytes())?)?;
    let cert = CertificateDer::from_pem_slice(pem("certificate")?.as_bytes())?;
    let key = PrivateKeyDer::from_pem_slice(&load(dir)?)?;
    #[allow(deprecated)]
    let provider = tokio_rustls::rustls::crypto::ring::default_provider();
    let cfg = ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_client_auth_cert(vec![cert], key)?;
    Ok(TlsConnector::from(Arc::new(cfg)))
}
#[cfg(unix)]
fn initialize(dir: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let path = dir.join("identity.key");
    if !path.try_exists()? {
        let key = KeyPair::generate()?;
        fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(path)?
            .write_all(key.serialize_pem().as_bytes())?;
    }
    Ok(())
}
fn request(dir: &Path) -> Result<String> {
    initialize(dir)?;
    let key = KeyPair::from_pem(std::str::from_utf8(&load(dir)?)?)?;
    Ok(CertificateParams::default()
        .serialize_request(&key)?
        .pem()?)
}
#[path = "login.rs"]
mod login;
pub(crate) use login::session;
pub use login::{prepare_session, run as auth};
#[path = "enrollment.rs"]
mod enrollment;
pub use enrollment::identity;
pub use enrollment::rpc as identity_rpc;
#[derive(Default, Clone, Copy)]
struct Reply {
    id: i64,
    sent: i64,
    answered: Option<i64>,
}
impl Reply {
    fn observe(&mut self, header: &Value, own: bool) -> Result<()> {
        let at = header["sent_at"].as_i64().context("missing timestamp")?;
        if own {
            self.id = header["id"].as_i64().context("missing message ID")?;
            self.sent = at;
            self.answered = None;
        } else if header["in_reply_to"].as_i64() == Some(self.id) {
            self.answered.get_or_insert(at);
        }
        Ok(())
    }
    fn delivery(self) -> Delivery {
        Delivery {
            sent: (self.id != 0).then_some(self.sent),
            answered: self.answered,
        }
    }
}

struct Mailbox<'a> {
    pods: crate::events::Operator,
    name: &'a str,
    uid: &'a str,
    conversation: Option<&'a str>,
    cutoff: i64,
}
impl Mailbox<'_> {
    async fn rpc(&self, after: i64, body: Option<&str>, reset: bool) -> Result<Value> {
        let mut req = json!({"name":self.name,"uid":self.uid,"after":after,"body":body});
        if let Some(key) = self.conversation {
            req["conversation"] = json!(key);
        }
        if self.cutoff > 0 {
            req["cutoff"] = json!(self.cutoff);
        }
        if reset {
            req["reset"] = json!(true);
        }
        identity_rpc(&self.pods, req).await
    }
    async fn call(&self, after: i64, body: Option<&str>, reset: bool) -> Result<Value> {
        tokio::time::timeout(Duration::from_secs(20), self.rpc(after, body, reset)).await?
    }
}
pub(super) struct Inbox(pub(super) Option<String>);
impl Backend for Inbox {
    fn label(&self) -> String {
        String::new()
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            reset: self.0.is_none(),
            ..Default::default()
        }
    }
    fn invalidation(&self) -> Option<Invalidate> {
        Some(invalidate)
    }
    async fn run(self, target: Target, mut rx: Commands, tx: &Updates) -> Result<()> {
        let Target {
            context: ctx,
            namespace: ns,
            name,
            uid,
        } = target;
        let (ctx, ns, name, uid) = (ctx.as_str(), ns.as_str(), name.as_str(), uid.as_str());
        let id = self.0.as_deref().unwrap_or("Main");
        let mut mail = Mailbox {
            conversation: self.0.as_deref(),
            cutoff: 0,
            pods: crate::events::operator_connection(ctx, ns).await?,
            name,
            uid,
        };
        let mut after = 0;
        let mut lines = Vec::new();
        let mut reply = Reply::default();
        tx.send(Update::Threads(vec![id.into()]))?;
        while let Some(action) = rx.recv().await {
            if matches!(action, Action::Reset) {
                let Ok(response) = mail.call(after, None, true).await else {
                    tx.send(Update::Failed("Reset unconfirmed · reopen Main"))?;
                    return Ok(());
                };
                if response["reset"] == true && response["cutoff"] == after {
                    lines.clear();
                    reply = Reply::default();
                    mail.cutoff = after;
                    tx.send(Update::Reset)?;
                } else {
                    tx.send(Update::Rejected(match response["error"].as_str() {
                        Some("changed") => "History changed · reopen Main",
                        Some("pending") => "Message awaiting delivery · try again later",
                        _ => "Reset rejected · reopen Main",
                    }))?;
                }
                continue;
            }
            if let Action::Send(_, body) = action {
                if body.len() > 32768 {
                    tx.send(Update::Failed("Message exceeds 32 KiB"))?;
                    break;
                }
                let response = mail.call(after, Some(&body), false).await?;
                if response["sent"].as_i64().is_none() {
                    tx.send(Update::Failed(if response["error"] == "changed" {
                        "Main changed · reopen before sending"
                    } else if response["error"] == "suspended" {
                        "Suspended · message blocked"
                    } else {
                        "Send rejected · check identity"
                    }))?;
                    break;
                }
                tx.send(Update::MailReceipt(
                    response["sent"].as_i64().context("missing receipt")?,
                ))?;
            }
            loop {
                let Ok(page) = mail.call(after, None, false).await else {
                    tx.send(Update::Failed(
                        "Mailbox unavailable · check operator and certificate",
                    ))?;
                    return Ok(());
                };
                if page["error"] == "unregistered" {
                    tx.send(Update::Failed("Certificate revoked or unregistered"))?;
                    return Ok(());
                }
                if let Some(cutoff) = page["cutoff"]
                    .as_i64()
                    .filter(|cutoff| *cutoff > mail.cutoff)
                {
                    mail.cutoff = cutoff;
                    after = cutoff;
                    lines.clear();
                    reply = Reply::default();
                }
                let rows = page["messages"].as_array().context("invalid response")?;
                for row in rows {
                    let id = row[0]["id"].as_i64().context("missing ID")?;
                    ensure!(id > after, "invalid cursor");
                    after = id;
                    let own = row[0]["source"] == page["human"];
                    reply.observe(&row[0], own)?;
                    let mut message = Message::new(
                        if own { Author::You } else { Author::Agent },
                        row[1].as_str().context("invalid message")?,
                    );
                    message.reply_to = row[0]["in_reply_to"].as_i64();
                    lines.push(message);
                }
                if rows.len() < 50 {
                    tx.send(Update::TemporaryChildren(
                        page["temporaryChildren"].as_u64().unwrap_or(0) as usize,
                    ))?;
                    let enabled = page["enabled"] == true;
                    tx.send(Update::History(Thread {
                        id: id.into(),
                        messages: lines.clone(),
                        can_send: enabled,
                        busy: false,
                        status: if enabled {
                            "Ready"
                        } else {
                            "Suspended · read only"
                        },
                        cursor: after,
                        delivery: reply.delivery(),
                    }))?;
                    break;
                }
            }
        }
        Ok(())
    }
}
pub(super) fn invalidate(uid: &str, event: Option<&crate::events::Link>) -> Option<i64> {
    match event {
        None => Some(0),
        Some(e)
            if (e.source == uid && e.destination.starts_with("human:"))
                || (e.destination == uid && e.source.starts_with("human:")) =>
        {
            Some(e.id)
        }
        _ => None,
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wait_follows_latest_message_across_late_replies() {
        let mut r = Reply::default();
        assert!(!r.delivery().waiting());
        r.observe(&json!({"id":1,"sent_at":100}), true).unwrap();
        assert_eq!(
            r.delivery().label(103, Some("Provisioning")),
            "Starting agent · 3s"
        );
        assert_eq!(
            r.delivery().label(110, Some("Unknown")),
            "Run status unknown · 10s"
        );
        assert_eq!(
            r.delivery().label(118, Some("Running")),
            "Waiting for reply · 18s"
        );
        r.observe(&json!({"id":2,"sent_at":120}), true).unwrap();
        r.observe(&json!({"id":3,"sent_at":123,"in_reply_to":1}), false)
            .unwrap();
        assert!(r.delivery().waiting());
        assert_eq!(r.delivery().label(185, None), "Waiting for reply · 1m 05s");
        r.observe(&json!({"id":4,"sent_at":190,"in_reply_to":2}), false)
            .unwrap();
        assert!(!r.delivery().waiting());
        assert_eq!(
            r.delivery().label(220, Some("Cleaning")),
            "Replied in 1m 10s"
        );
    }
}
