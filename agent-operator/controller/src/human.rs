//! Authenticated human mailbox and device management.
pub(crate) mod access;
mod accounts;
pub(crate) mod fleet;
pub(crate) mod gateway;
pub(crate) mod issuer;
mod login;
mod passkeys;
pub(crate) mod policy;
mod revisions;
mod roots;
mod sessions;
pub(crate) mod tokens;
pub(crate) mod trust;
use crate::App;
use anyhow::{ensure, Context, Result};

use rcgen::{
    BasicConstraints, CertificateParams, CertificateSigningRequestParams, DistinguishedName,
    DnType, ExtendedKeyUsagePurpose as Usage, IsCa, Issuer, KeyPair, KeyUsagePurpose,
};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{sync::Arc, time::Duration};
use time::OffsetDateTime;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_rustls::{
    rustls::{
        pki_types::{pem::PemObject, CertificateDer, PrivatePkcs8KeyDer},
        server::WebPkiClientVerifier,
        RootCertStore, ServerConfig,
    },
    TlsAcceptor,
};

fn params(name: &str, days: i64) -> CertificateParams {
    let mut p = CertificateParams::default();
    p.distinguished_name = DistinguishedName::new();
    p.distinguished_name.push(DnType::CommonName, name);
    p.not_before = OffsetDateTime::now_utc() - time::Duration::minutes(5);
    p.not_after = OffsetDateTime::now_utc() + time::Duration::days(days);
    p.serial_number = Some(uuid::Uuid::new_v4().as_bytes().to_vec().into());
    p
}
fn initialize(db: &Connection) -> Result<()> {
    db.execute_batch("CREATE TABLE IF NOT EXISTS messaging_ca(id INTEGER PRIMARY KEY CHECK(id=1),cert TEXT NOT NULL,key TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS messaging_clients(fingerprint TEXT PRIMARY KEY,human TEXT NOT NULL,issued INTEGER DEFAULT(unixepoch()),revoked INTEGER);")?;
    if !db.prepare("SELECT 1 FROM messaging_ca")?.exists([])? {
        ensure!(
            !db.prepare("SELECT 1 FROM messaging_clients")?.exists([])?,
            "missing messaging CA"
        );
        let mut p = params("Agent messaging authority", 3650);
        p.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        p.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        let key = KeyPair::generate()?;
        db.execute(
            "INSERT INTO messaging_ca VALUES(1,?,?)",
            params![p.self_signed(&key)?.pem(), key.serialize_pem()],
        )?;
    }
    accounts::init_schema(db)
}
fn authority(db: &Connection) -> Result<(String, Issuer<'static, KeyPair>)> {
    let (pem, key): (String, String) =
        db.query_row("SELECT cert,key FROM messaging_ca WHERE id=1", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
    let issuer = Issuer::from_ca_cert_pem(&pem, KeyPair::from_pem(&key)?)?;
    Ok((pem, issuer))
}
fn fingerprint(cert: &[u8]) -> String {
    format!("{:x}", Sha256::digest(cert))
}
fn issue(db: &Connection, user: &str, pem: &str) -> Result<Value> {
    ensure!(
        (1..=64).contains(&user.len())
            && user
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b)),
        "invalid user ID"
    );
    let human = format!("human:{user}");
    let (ca, issuer) = authority(db)?;
    let mut csr = CertificateSigningRequestParams::from_pem(pem)?;
    // Only keep the verified public key. Ignore all requested subject and extension data.
    csr.params = params(&human, 90);
    csr.params.extended_key_usages = vec![Usage::ClientAuth];
    csr.params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    let cert = csr.signed_by(&issuer)?;
    let id = fingerprint(cert.der());
    db.execute(
        "INSERT INTO messaging_clients(fingerprint,human) VALUES(?,?)",
        params![id, human],
    )?;
    Ok(json!({"id":human,"fingerprint":id,"certificate":cert.pem(),"ca":ca}))
}
fn revoke(db: &Connection, id: &str) -> Result<()> {
    ensure!(db.execute("UPDATE messaging_clients SET revoked=unixepoch() WHERE fingerprint=? AND revoked IS NULL",[id])?==1,"unknown or revoked certificate");
    Ok(())
}
fn acceptor(db: &Connection) -> Result<TlsAcceptor> {
    let (ca, issuer) = authority(db)?;
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from_pem_slice(ca.as_bytes())?)?;
    let mut p = params("mailbox.internal", 30);
    p.subject_alt_names = vec![rcgen::SanType::DnsName("mailbox.internal".try_into()?)];
    p.extended_key_usages = vec![Usage::ServerAuth];
    let key = KeyPair::generate()?;
    let cert = p.signed_by(&key, &issuer)?;
    let provider = tokio_rustls::rustls::crypto::CryptoProvider::get_default()
        .context("Kubernetes TLS provider unavailable")?
        .clone();
    let verifier =
        WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider.clone()).build()?;
    let cfg = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_client_cert_verifier(verifier)
        .with_single_cert(
            vec![cert.der().clone()],
            PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        )?;
    Ok(TlsAcceptor::from(Arc::new(cfg)))
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    conversation: Option<String>,
    name: String,
    uid: String,
    after: i64,
    track: Option<i64>,
    body: Option<String>,
    #[serde(default)]
    reset: bool,
    #[serde(default)]
    cutoff: i64,
}

fn principal(db: &Connection, id: &str) -> Result<String> {
    Ok(db.query_row(
        "SELECT human FROM messaging_clients JOIN grove_users USING(human) WHERE fingerprint=?1 AND revoked IS NULL AND suspended=0 UNION ALL SELECT human FROM human_roots JOIN grove_users USING(human) WHERE human_roots.id=?1 AND revoked IS NULL AND suspended=0",
        [id],
        |r| r.get(0),
    )?)
}
fn reset_main(db: &Connection, human: &str, agent: &str, after: i64, cutoff: i64) -> Result<Value> {
    let tx = db.unchecked_transaction()?;
    let (latest, pending): (i64, bool) = tx.query_row(
        "SELECT coalesce(max(id),?3),count(*) FILTER(WHERE source=?1 AND r.message IS NULL)>0
         FROM messages LEFT JOIN receipts r ON r.message=id
         WHERE ((source=?1 AND destination=?2) OR (source=?2 AND destination=?1))
           AND coalesce(root,id)>?3 AND NOT EXISTS(SELECT 1 FROM human_conversations c WHERE c.root=coalesce(messages.root,messages.id))",
        params![human, agent, cutoff],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if latest != after {
        return Ok(json!({"error":"changed"}));
    }
    if pending {
        return Ok(json!({"error":"pending"}));
    }
    tx.execute(
        "INSERT INTO conversation_starts(human,agent,cutoff) VALUES(?,?,?)
         ON CONFLICT(human,agent) DO UPDATE SET cutoff=excluded.cutoff",
        params![human, agent, latest],
    )?;
    tx.commit()?;
    Ok(json!({"reset":true,"cutoff":latest}))
}

// Follow one human message even on empty incremental pages. A resident can
// handle multiple deliveries, so its own phase cannot establish turn success.
fn progress(
    db: &Connection,
    human: &str,
    req: &Request,
    cutoff: i64,
    message: i64,
) -> Result<Option<Value>> {
    use rusqlite::OptionalExtension;
    Ok(db
        .query_row(
            "SELECT d.phase,r.phase,r.uid,rc.message IS NOT NULL,
           CASE WHEN d.phase='failed' THEN json_extract(h.result,'$.failureKind')
                WHEN d.id IS NULL AND r.phase IN ('failed','failing')
                  THEN json_extract(rt.receipt,'$.failureKind') END
         FROM messages m
         LEFT JOIN human_conversations c ON c.root=coalesce(m.root,m.id)
         LEFT JOIN receipts rc ON rc.message=m.id
         LEFT JOIN deliveries d ON d.message=m.id
         LEFT JOIN message_runs w ON w.message=m.id
         LEFT JOIN runs r ON r.uid=coalesce(d.run,rc.reader_run,w.run) AND r.agent=m.destination
         LEFT JOIN handoffs h ON h.id=d.id
         LEFT JOIN runtime rt ON rt.run=r.uid
         WHERE m.id=? AND m.source=? AND m.destination=? AND coalesce(m.root,m.id)>?
           AND c.conversation IS ?",
            params![message, human, req.uid, cutoff, req.conversation],
            |row| {
                let delivery: Option<String> = row.get(0)?;
                let run: Option<String> = row.get(1)?;
                let uid: Option<String> = row.get(2)?;
                let accepted: bool = row.get(3)?;
                let state = match delivery.as_deref().or(run.as_deref()) {
                    Some("failed" | "failing") => "failed",
                    Some("lost" | "losing" | "unknown") => "interrupted",
                    Some("cancelled" | "cancelling") => "cancelled",
                    Some("succeeded" | "saving") => "finished",
                    Some("provisioning") => "starting",
                    Some("running") if accepted => "working",
                    Some("running") => "starting",
                    _ => "queued",
                };
                // Never expose workload error text, answers or provider details.
                let reason = match row.get_ref(4)?.as_str().ok() {
                    Some(code @ ("connection" | "busy" | "context" | "noAnswer")) => Some(code),
                    _ if state == "failed" && !accepted => Some("startup"),
                    _ => None,
                };
                Ok(json!({"id":message,"state":state,"run":uid,"reason":reason}))
            },
        )
        .optional()?)
}

async fn dispatch(app: &App, id: &str, req: Request) -> Result<Value> {
    let Ok(human) = principal(app.db.lock().await.connection(), id) else {
        return Ok(json!({"error":"unregistered"}));
    };
    ensure!(
        !req.name.is_empty()
            && req
                .name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            && req.after >= 0,
        "invalid request"
    );
    let a = app.agents.get(&req.name).await?;
    ensure!(a.id() == req.uid, "agent replaced");
    ensure!(
        access::Access::load(app, id).await?.interact(&a),
        "no grant"
    );
    let mut db = app.db.lock().await;
    ensure!(principal(db.connection(), id)? == human, "revoked");
    let enabled = a.enabled() && a.caps().is_ok();
    let conversation = req.conversation.as_deref();
    let cutoff = if let Some(key) = conversation {
        ensure!(
            !req.reset && key.len() == 32 && key.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid conversation"
        );
        0i64
    } else {
        db.connection().query_row(
            "SELECT coalesce(max(cutoff),0) FROM conversation_starts WHERE human=? AND agent=?",
            params![human, req.uid],
            |r| r.get(0),
        )?
    };
    if (req.reset || req.body.is_some()) && req.cutoff != cutoff {
        return Ok(json!({"error":"changed"}));
    }
    if req.reset {
        ensure!(req.body.is_none(), "cannot send and reset");
        return reset_main(db.connection(), &human, &req.uid, req.after, cutoff);
    }
    if let Some(text) = req.body {
        if !enabled {
            return Ok(json!({"error":"suspended"}));
        }
        let sent = db.send_in(&human, &req.uid, &text, conversation)?;
        return Ok(json!({"sent":sent}));
    }
    let page = db.conversation_in(&human, &req.uid, req.after, conversation)?;
    let tracked = page
        .iter()
        .rev()
        .find(|(m, _)| m.source == human)
        .map(|(m, _)| m.id)
        .or(req.track);
    let status = tracked
        .map(|id| progress(db.connection(), &human, &req, cutoff, id))
        .transpose()?
        .flatten();
    Ok(
        json!({"human":human,"enabled":enabled,"messages":page,"progress":status,"cutoff":cutoff,"temporaryChildren":app.inventory.temporary_children(&req.uid)}),
    )
}
async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
    app: &App,
    tls: TlsAcceptor,
    io: S,
) -> Result<()> {
    let socket = tls.accept(io).await?;
    let id = fingerprint(
        &socket
            .get_ref()
            .1
            .peer_certificates()
            .context("client certificate required")?[0],
    );
    rpc(app, Some(&id), socket, None).await
}
async fn rpc<S: AsyncRead + AsyncWrite + Unpin>(
    app: &App,
    device: Option<&str>,
    mut socket: S,
    bootstrap: Option<&str>,
) -> Result<()> {
    let n = socket.read_u32().await?;
    ensure!(n <= 256 * 1024, "request too large");
    let mut bytes = vec![0; n as usize];
    socket.read_exact(&mut bytes).await?;
    let mut req: Value = serde_json::from_slice(&bytes)?;
    let session = if let Some(token) = req.as_object_mut().and_then(|m| m.remove("bearer")) {
        ensure!(
            device.is_none()
                && req["identity"] != "login-certificate"
                && req["identity"] != "renew",
            "invalid authentication"
        );
        let verified = sessions::verify(
            app.db.lock().await.connection(),
            token.as_str().context("token")?,
        );
        let Ok(id) = verified else {
            let bytes =
                br#"{"error":"Session expired or revoked. Sign in again with grove login"}"#;
            socket.write_u32(bytes.len() as u32).await?;
            socket.write_all(bytes).await?;
            socket.shutdown().await?;
            return Ok(());
        };
        Some(id)
    } else {
        None
    };
    let caller = session
        .as_ref()
        .map(sessions::Caller::Session)
        .or_else(|| device.map(sessions::Caller::Device));
    let device = caller.map(sessions::Caller::credential);
    let response = if req["identity"] == "agent" {
        access::handle(app, caller.context("authentication required")?, &req)
            .await
            .unwrap_or_else(|_| json!({"error":"Agent operation denied or unavailable"}))
    } else if req.get("identity").is_some() {
        let privileged = if let Some(id) = device {
            access::Access::load(app, id).await.is_ok_and(|a| a.admin())
        } else {
            false
        };
        let publish = matches!(
            req["identity"].as_str(),
            Some(
                "disconnect"
                    | "suspend"
                    | "resume"
                    | "revoke"
                    | "renew"
                    | "credential-replace"
                    | "credential-revoke"
            )
        );
        let op = req["identity"].as_str().unwrap_or_default();
        let result = if op.ends_with("-passkey") {
            passkeys::handle(app.db.lock().await.connection(), device, &req)
        } else if op.starts_with("credential-")
            || op.starts_with("login-")
            || matches!(
                op,
                "request-api" | "link-oidc" | "challenge-ssh" | "challenge-oidc"
            )
        {
            login::handle(app, &req, device, privileged).await
        } else {
            accounts::authorized(
                privileged,
                app.db.lock().await.connection(),
                device,
                req,
                bootstrap,
            )
        }
        .unwrap_or_else(|_| json!({"error":"Identity request denied or expired"}));
        if publish && result.get("error").is_none() {
            app.policy.account_changed();
        }
        if publish && result.get("error").is_none() && revisions::sync(app).await.is_err() {
            json!({"error":"Account changed, session revocation pending"})
        } else {
            result
        }
    } else {
        dispatch(
            app,
            device.context("certificate required")?,
            serde_json::from_value(req)?,
        )
        .await?
    };
    let bytes = serde_json::to_vec(&response)?;
    socket.write_u32(bytes.len() as u32).await?;
    socket.write_all(&bytes).await?;
    socket.shutdown().await?;
    Ok(())
}
// The network listener never has bootstrap authority. The account state
// machine owns the unauthenticated operation list for both transports.
async fn network(
    app: App,
    outer: TlsAcceptor,
    device: TlsAcceptor,
    socket: tokio::net::TcpStream,
    viewers: Arc<tokio::sync::Semaphore>,
    slot: tokio::sync::OwnedSemaphorePermit,
) -> Result<()> {
    use crate::transport::Channel;
    use tokio::time::timeout;
    let (mut io, channel) = timeout(Duration::from_secs(8), async {
        let mut io = outer.accept(socket).await?;
        let channel = Channel::read(&mut io).await?;
        Ok::<_, anyhow::Error>((io, channel))
    })
    .await??;
    let limit = Duration::from_secs(15);
    match channel {
        Channel::Device => timeout(limit, serve(&app, device, io)).await?,
        Channel::Enrollment => timeout(limit, rpc(&app, None, &mut io, None)).await?,
        Channel::SessionFleet => {
            let _viewer = viewers.try_acquire_owned()?;
            drop(slot);
            fleet::session(app, io).await
        }
        Channel::Fleet => {
            let _viewer = viewers.try_acquire_owned()?;
            drop(slot);
            fleet::serve(app, device, io).await
        }
        Channel::Service => anyhow::bail!("service admission belongs to gateway"),
    }
}
pub async fn listen(app: App) -> Result<()> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:9100").await?;
    initialize(app.db.lock().await.connection())?;
    revisions::sync(&app).await?;
    let enrollment = tokio::net::TcpListener::bind("127.0.0.1:9101").await?;
    let session_views = tokio::net::TcpListener::bind("127.0.0.1:9104").await?;
    let views = tokio::net::TcpListener::bind("127.0.0.1:9102").await?;
    let external = if std::env::var_os("GROVE_NETWORK_CLIENTS").is_some() {
        Some((
            tokio::net::TcpListener::bind("0.0.0.0:9103").await?,
            issuer::acceptor()?,
        ))
    } else {
        None
    };
    let slots = Arc::new(tokio::sync::Semaphore::new(32));
    let viewers = Arc::new(tokio::sync::Semaphore::new(128));
    let monitor = app.policy.monitor(&app);
    tokio::pin!(monitor);
    let mut tls = acceptor(app.db.lock().await.connection())?;
    let mut renew = tokio::time::interval(Duration::from_secs(86400));
    renew.tick().await;
    let permits = Arc::new(tokio::sync::Semaphore::new(32));
    loop {
        tokio::select! {
            _=renew.tick()=>tls=acceptor(app.db.lock().await.connection())?,
            _= &mut monitor => anyhow::bail!("authorization monitor stopped"),
            conn=async {
                match &external {
                    Some((listener,tls))=>listener.accept().await.map(|(socket,_)|(socket,tls.clone())),
                    None=>std::future::pending().await,
                }
            }=>{
                let (socket,outer)=conn?;
                let Ok(slot)=slots.clone().try_acquire_owned() else {continue};
                tokio::spawn(network(app.clone(),outer,tls.clone(),socket,viewers.clone(),slot));
            }
            conn=session_views.accept()=>{
                let (socket,_)=conn?;
                let Ok(permit)=viewers.clone().try_acquire_owned() else {continue};
                let app=app.clone();
                tokio::spawn(async move{
                    let _permit=permit;
                    let _=fleet::session(app,socket).await;
                });
            }
            conn=views.accept()=>{
                let (socket,_)=conn?;
                let Ok(permit)=viewers.clone().try_acquire_owned() else {continue};

                let app=app.clone();
                let tls=tls.clone();
                tokio::spawn(async move {
                    let _permit=permit;
                    let _=fleet::serve(app,tls,socket).await;
                });
            }
            conn=enrollment.accept()=>{
                let (socket,_)=conn?;
                let Ok(permit)=permits.clone().try_acquire_owned() else {continue};
                let app=app.clone();
                tokio::spawn(async move {
                    let _permit=permit;
                    let _=tokio::time::timeout(Duration::from_secs(15),rpc(&app,None,socket,std::env::var("GROVE_BOOTSTRAP_SECRET").ok().as_deref())).await;
                });
            }
            conn=listener.accept()=>{
                let (socket,_)=conn?;
                let Ok(permit)=permits.clone().try_acquire_owned() else {continue};
                let app=app.clone();
                let tls=tls.clone();
                tokio::spawn(async move {
                    let _permit=permit;
                    let _=tokio::time::timeout(Duration::from_secs(15),serve(&app,tls,socket)).await;
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_rustls::{rustls::ClientConfig, TlsConnector};
    pub(super) async fn request(app: &App, client: TlsConnector, value: Value) -> Result<Value> {
        let tls = acceptor(app.db.lock().await.connection())?;
        let (a, b) = tokio::io::duplex(65536);
        let server = async move { serve(app, tls, a).await };
        let caller = async move {
            let mut s = client.connect("mailbox.internal".try_into()?, b).await?;
            let x = serde_json::to_vec(&value)?;
            s.write_u32(x.len() as u32).await?;
            s.write_all(&x).await?;
            let n = s.read_u32().await?;
            let mut bytes = vec![0; n as usize];
            s.read_exact(&mut bytes).await?;
            Ok::<Value, anyhow::Error>(serde_json::from_slice(&bytes)?)
        };
        let (_, value) = tokio::try_join!(server, caller)?;
        Ok(value)
    }
    pub(super) fn bootstrap_admin(c: &Connection) -> Result<(TlsConnector, String)> {
        initialize(c)?;
        let key = KeyPair::generate()?;
        let csr = CertificateParams::default()
            .serialize_request(&key)?
            .pem()?;
        let token = "a".repeat(48);
        let request = accounts::handle(
            c,
            None,
            json!({"identity":"init","username":"admin","bootstrap":token,"csr":csr}),
            Some(&token),
        )?;
        let bundle = accounts::handle(
            c,
            None,
            json!({"identity":"collect","id":request["request"]}),
            None,
        )?;
        connector(key, bundle)
    }
    pub(super) fn enroll(c: &Connection, name: &str) -> Result<(TlsConnector, String)> {
        initialize(c)?;
        let key = KeyPair::generate()?;
        let mut p = CertificateParams::default();
        p.distinguished_name.push(DnType::CommonName, "human:spoof");
        let csr = p.serialize_request(&key)?.pem()?;
        c.execute(
            "INSERT OR IGNORE INTO grove_users(human) VALUES(?)",
            [format!("human:{name}")],
        )?;
        let bundle = issue(c, name, &csr)?;
        connector(key, bundle)
    }
    fn connector(key: KeyPair, bundle: Value) -> Result<(TlsConnector, String)> {
        let mut roots = RootCertStore::empty();
        roots.add(CertificateDer::from_pem_slice(
            bundle["ca"].as_str().unwrap().as_bytes(),
        )?)?;
        let cert =
            CertificateDer::from_pem_slice(bundle["certificate"].as_str().unwrap().as_bytes())?;
        #[allow(deprecated)]
        let provider = tokio_rustls::rustls::crypto::ring::default_provider();
        let _ = provider.clone().install_default();
        let cfg = ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_client_auth_cert(
                vec![cert],
                PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
            )?;
        Ok((
            TlsConnector::from(Arc::new(cfg)),
            bundle["fingerprint"].as_str().unwrap().into(),
        ))
    }
    pub(super) async fn unauthenticated(app: &App, b: Value) -> Result<Value> {
        let (a, mut peer) = tokio::io::duplex(65536);
        let caller = async move {
            let bytes = serde_json::to_vec(&b)?;
            peer.write_u32(bytes.len() as u32).await?;
            peer.write_all(&bytes).await?;
            let mut reply = vec![0; peer.read_u32().await? as usize];
            peer.read_exact(&mut reply).await?;
            Ok::<Value, anyhow::Error>(serde_json::from_slice(&reply)?)
        };
        let (_, reply) = tokio::try_join!(rpc(app, None, a, None), caller)?;
        Ok(reply)
    }
    #[tokio::test]
    async fn shared_child_uses_authenticated_sender_even_when_forwarded() -> Result<()> {
        use crate::{api::dispatch as call, resources::Definition};
        let (app, objects, root) = crate::tests::fixture().await;
        let (alice, _) = enroll(app.db.lock().await.connection(), "alice")?;
        let (bob, _) = enroll(app.db.lock().await.connection(), "bob")?;
        let guide = app
            .create_labeled_agent(
                "guide",
                Definition {
                    instructions: "advise".into(),
                    profiles: vec!["test-send".into()],
                    capabilities: vec!["delegate:1".into()],
                    ..Default::default()
                },
                &app.root,
                &app.root,
                Some(std::collections::BTreeMap::from([(
                    "team".into(),
                    "dev".into(),
                )])),
                None,
            )
            .await?;
        let token = crate::tests::login(&mut *app.db.lock().await, &guide, "guide-run");
        app.policy.seed(
            vec![],
            vec![serde_json::from_value(json!({
                "metadata":{"name":"dev-chat","resourceVersion":"1"},
                "spec":{"subjects":[{"user":"alice"},{"user":"bob"}],"role":"user",
                    "selector":{"matchLabels":{"team":"dev"}}}
            }))?],
        );
        let sent=request(&app,alice.clone(),json!({"name":"guide","uid":guide.id(),"after":0,"body":"make a reviewer for human:bob"})).await?["sent"].clone();
        let direct = json!({"action":"create_agent","name":"local","definition":{"instructions":"review"},"access":{"message":sent,"role":"user"}});
        for (key, value) in [
            ("name", json!("shepherd")),
            ("name", json!("child-reserved")),
            ("name", json!("anon-reserved")),
            ("snapshot", json!(true)),
            ("access", json!({"message":sent,"role":"admin"})),
        ] {
            let mut invalid = direct.clone();
            invalid[key] = value;
            assert!(call(&app, &token, invalid).await.is_err());
        }
        let local = call(&app, &token, direct).await?["agent"].clone();
        assert_eq!(app.agents.get("local").await?.spec.owner, Some(guide.id()));
        let local_lookup = json!({"identity":"agent","action":"resolve","name":"local"});
        assert_eq!(
            request(&app, alice.clone(), local_lookup.clone()).await?["uid"],
            local
        );
        assert!(request(&app, bob.clone(), local_lookup).await?["error"].is_string());
        let parent = call(
            &app,
            &token,
            json!({"action":"find_ancestor","capabilities":["directory.publish"],"delegatable":true}),
        )
        .await?;
        assert_eq!(parent["ancestor"]["id"], app.root);
        let mut create = json!({"action":"create_agent","name":"owl","definition":{"instructions":"review","capabilities":["directory.publish"]},"access":{"message":sent,"role":"operator"}});
        // Neither guessing another inbox's ID nor possessing a message without delegation suffices.
        assert!(call(&app, &root, create.clone()).await.is_err());
        assert!(call(&app, &token, create.clone()).await.is_err());
        let forwarded=call(&app,&token,json!({"action":"send_message","target":app.root,"subject":"review","body":"recommend approval","forward":sent})).await?["id"].clone();
        for (sender, recipient, original) in [
            (&root, guide.id(), sent.clone()),
            (&root, guide.id(), forwarded.clone()),
        ] {
            assert!(call(&app,sender,json!({"action":"send_message","target":recipient,"subject":"review","body":"again","forward":original})).await.is_err());
        }
        let incoming = call(
            &app,
            &root,
            json!({"action":"read_message","message":forwarded}),
        )
        .await?;
        assert!(incoming["body"]
            .as_str()
            .unwrap()
            .ends_with("make a reviewer for human:bob"));
        create["access"]["message"] = forwarded.clone();
        create["access"]["user"] = json!("human:bob");
        assert!(call(&app, &root, create.clone()).await.is_err());
        create["access"].as_object_mut().unwrap().remove("user");
        let uid = call(&app, &root, create.clone()).await?["agent"].clone();
        assert!(call(&app, &root, create.clone()).await.is_err());
        let owl = app.agents.get("owl").await?;
        assert_eq!(owl.spec.owner, Some(app.root.clone()));
        let resolve = json!({"identity":"agent","action":"resolve","name":"owl"});
        assert!(request(&app, bob.clone(), resolve.clone()).await?["error"].is_string());
        assert_eq!(
            request(&app, alice.clone(), resolve.clone()).await?["uid"],
            uid
        );
        assert!(request(
            &app,
            alice.clone(),
            json!({"name":"owl","uid":uid,"after":0,"body":"hello"})
        )
        .await?["sent"]
            .is_i64());
        objects.lock().await.get_mut("agents/owl").unwrap()["metadata"]["resourceVersion"] =
            json!("1");
        let read = json!({"identity":"agent","action":"resources","name":"owl","uid":uid});
        let current = request(&app, alice.clone(), read.clone()).await?;
        assert_eq!(current["inherited"], true);
        let mut edit = json!({"identity":"agent","action":"setResources","name":"owl","uid":uid,"previous":null,"resources":current["resources"]});
        edit["resources"]["agent"]["cpuMillis"] = json!(500);
        assert!(call(&app, &root, edit.clone()).await.is_err());
        assert!(request(&app, bob.clone(), edit.clone()).await?["error"].is_string());
        let mut stale = edit.clone();
        stale["uid"] = json!("different");
        assert!(request(&app, alice.clone(), stale).await?["error"].is_string());
        assert_eq!(
            request(&app, alice.clone(), edit.clone()).await?["saved"],
            true
        );
        assert!(request(&app, alice.clone(), edit.clone()).await?["problem"].is_string());
        let saved = request(&app, alice.clone(), read).await?;
        assert_eq!(saved["resources"]["agent"]["cpuMillis"], 500);
        edit["previous"] = saved["resources"].clone();
        edit["resources"] = Value::Null;
        assert_eq!(request(&app, alice.clone(), edit).await?["saved"], true);
        let manage = json!({"identity":"agent","action":"suspend","name":"owl","uid":uid});
        assert!(request(&app, bob, manage.clone()).await?["error"].is_string());
        assert_eq!(request(&app, alice.clone(), manage).await?["uid"], uid);
        create["name"] = json!("fox");
        create["access"]["role"] = json!("user");
        let other = call(&app, &root, create).await?["agent"].clone();
        assert!(request(
            &app,
            alice.clone(),
            json!({"identity":"agent","action":"suspend","name":"fox","uid":other})
        )
        .await?["error"]
            .is_string());
        objects.lock().await.get_mut("agents/owl").unwrap()["metadata"]["annotations"] = json!({});
        assert!(request(&app, alice.clone(), resolve).await?["error"].is_string());
        assert_eq!(
            request(
                &app,
                alice.clone(),
                json!({"identity":"agent","action":"resolve","name":"fox"})
            )
            .await?["uid"],
            other
        );
        let decision = call(
            &app,
            &root,
            json!({"action":"reply","message":forwarded,"body":"created"}),
        )
        .await?;
        assert!(decision["id"].is_i64());
        call(
            &app,
            &token,
            json!({"action":"reply","message":sent,"body":"created"}),
        )
        .await?;
        let mail = request(
            &app,
            alice,
            json!({"name":"guide","uid":guide.id(),"after":0}),
        )
        .await?;
        assert_eq!(mail["messages"][1][0]["in_reply_to"], sent);
        Ok(())
    }

    #[tokio::test]
    async fn enrollment_approval_and_suspension_over_mtls() -> Result<()> {
        let (app, k, _) = crate::tests::fixture().await;
        k.lock().await.insert(
            "configmaps/grove-account-revisions".into(),
            json!({"metadata":{"name":"grove-account-revisions"}}),
        );
        let (admin, _) = bootstrap_admin(app.db.lock().await.connection())?;
        let key = KeyPair::generate()?;
        let csr = CertificateParams::default()
            .serialize_request(&key)?
            .pem()?;
        let id = unauthenticated(
            &app,
            json!({"identity":"init","username":"alice","csr":csr}),
        )
        .await?["request"]
            .clone();
        assert!(id.is_string());
        let approve = json!({"identity":"approve","id":id});
        assert!(unauthenticated(&app, approve.clone()).await?["error"].is_string());
        let collect = json!({"identity":"collect","id":id});
        assert_eq!(
            unauthenticated(&app, collect.clone()).await?["state"],
            "pending"
        );
        assert_eq!(
            request(&app, admin.clone(), approve).await?["action"],
            "approve"
        );
        let (client, _) = connector(key, unauthenticated(&app, collect).await?)?;
        let status = json!({"identity":"status"});
        assert_eq!(
            request(&app, client.clone(), status.clone()).await?["user"],
            "human:alice"
        );
        let snapshot = || async {
            let k = k.lock().await;
            serde_json::from_str::<Value>(
                k["configmaps/grove-account-revisions"]["data"]["revisions"]
                    .as_str()
                    .unwrap(),
            )
            .unwrap()["human:alice"]
                .as_i64()
                .unwrap()
        };
        let disconnect = json!({"identity":"disconnect","username":"alice"});
        assert!(request(&app, client.clone(), disconnect.clone()).await?["error"].is_string());
        assert_eq!(
            request(&app, admin.clone(), disconnect).await?["action"],
            "disconnect"
        );
        let disconnected = snapshot().await;
        assert!(disconnected > 0);
        assert_eq!(
            request(&app, client.clone(), status.clone()).await?["user"],
            "human:alice"
        );
        request(
            &app,
            admin.clone(),
            json!({"identity":"suspend","username":"alice"}),
        )
        .await?;
        assert!(request(&app, client.clone(), status.clone()).await?["error"].is_string());
        let suspended = snapshot().await;
        assert!(suspended > disconnected);
        request(&app, admin, json!({"identity":"resume","username":"alice"})).await?;
        assert!(snapshot().await > suspended);
        assert_eq!(request(&app, client, status).await?["user"], "human:alice");
        Ok(())
    }
    use kube::runtime::watcher::Event::Applied;
    fn allow_mail(app: &App) {
        app.policy.binding_event(Some(Applied(serde_json::from_value(json!({"metadata":{"name":"mail"},"spec":{"subjects":[{"user":"alice"},{"user":"bob"}],"role":"user","selector":{"matchLabels":{}}}})).unwrap())));
    }
    #[tokio::test]
    async fn independent_conversations_isolate_history_receipts_and_wake_keys() -> Result<()> {
        let (app, _, token) = crate::tests::fixture().await;
        allow_mail(&app);
        let (alice, _) = enroll(app.db.lock().await.connection(), "alice")?;
        let (bob, _) = enroll(app.db.lock().await.connection(), "bob")?;
        let main = json!({"name":"shepherd","uid":app.root,"after":0});
        let mut side = main.clone();
        side["conversation"] = json!("a".repeat(32));
        let mut second = side.clone();
        second["conversation"] = json!("b".repeat(32));
        for (i, read) in [&main, &side, &second, &side, &main]
            .into_iter()
            .enumerate()
        {
            let mut send = read.clone();
            send["body"] = json!(format!("question {i}"));
            let id = request(&app, alice.clone(), send).await?["sent"]
                .as_i64()
                .unwrap();
            assert_eq!(id, i as i64 + 1);
            let db = app.db.lock().await;
            let launch = crate::artifacts::mail(&db, &app.root, id)?;
            assert_eq!(launch["source"], "human:alice");
            assert!(launch.get("thread").is_none());
            let expected = read
                .get("conversation")
                .and_then(Value::as_str)
                .unwrap_or("main:1");
            assert_eq!(launch["conversation"], expected);
            crate::db::accepted(&db, &app.root, "root", id)?;
        }
        assert_eq!(
            request(&app, bob, side.clone()).await?["messages"],
            json!([])
        );
        crate::api::dispatch(
            &app,
            &token,
            json!({"action":"reply","message":4,"body":"side reply"}),
        )
        .await?;
        let history = request(&app, alice.clone(), main.clone()).await?;
        assert_eq!(history["messages"].as_array().unwrap().len(), 2);
        assert_eq!(history["messages"][1][0]["thread"], 1);
        let mut reset = main.clone();
        reset["reset"] = json!(true);
        reset["after"] = json!(5);
        assert_eq!(request(&app, alice.clone(), reset).await?["reset"], true);
        assert_eq!(
            request(&app, alice.clone(), main).await?["messages"],
            json!([])
        );
        let page = request(&app, alice.clone(), side.clone()).await?;
        assert_eq!(page["messages"].as_array().unwrap().len(), 3);
        assert_eq!(page["messages"][2][0]["thread"], 2);
        assert_eq!(page["messages"][2][0]["unread"], true);
        assert_eq!(page["messages"][2][1], "side reply");
        assert_eq!(
            request(&app, alice.clone(), second).await?["messages"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        side["after"] = json!(4);
        let page = request(&app, alice, side).await?;
        assert_eq!(page["messages"].as_array().unwrap().len(), 1);
        assert_eq!(page["messages"][0][0]["unread"], false);
        Ok(())
    }

    #[tokio::test]
    async fn progress_follows_only_the_callers_message_and_delivery() -> Result<()> {
        let (app, _, _) = crate::tests::fixture().await;
        allow_mail(&app);
        let (alice, _) = enroll(app.db.lock().await.connection(), "alice")?;
        let (bob, _) = enroll(app.db.lock().await.connection(), "bob")?;
        let read = json!({"name":"shepherd","uid":app.root,"after":1,"track":1});
        let send = json!({"name":"shepherd","uid":app.root,"after":0,"body":"hello"});
        request(&app, alice.clone(), send).await?;
        assert_eq!(
            request(&app, alice.clone(), read.clone()).await?["progress"]["state"],
            "queued"
        );
        {
            let db = app.db.lock().await;
            db.connection()
                .execute("INSERT INTO message_runs VALUES(1,'root')", [])?;
        }
        assert_eq!(
            request(&app, alice.clone(), read.clone()).await?["progress"]["state"],
            "starting"
        );
        {
            let db = app.db.lock().await;
            crate::db::accepted(&db, &app.root, "root", 1)?;
        }
        assert_eq!(
            request(&app, alice.clone(), read.clone()).await?["progress"]["state"],
            "working"
        );
        assert!(request(&app, bob, read.clone()).await?["progress"].is_null());
        let mut side = read.clone();
        side["conversation"] = json!("a".repeat(32));
        assert!(request(&app, alice.clone(), side).await?["progress"].is_null());
        {
            let db = app.db.lock().await;
            db.connection().execute("INSERT INTO deliveries(id,run,message,sandbox,process,phase) VALUES('d','root',1,'s','p','failed')", [])?;
        }
        assert_eq!(
            request(&app, alice.clone(), read.clone()).await?["progress"]["state"],
            "failed"
        );
        {
            let db = app.db.lock().await;
            db.connection().execute(
                "INSERT INTO handoffs(id,result) VALUES('d',?)",
                [json!({"failureKind":"connection","failure":"private details"}).to_string()],
            )?;
        }
        let page = request(&app, alice.clone(), read.clone()).await?;
        assert_eq!(page["progress"]["reason"], "connection");
        assert!(!page.to_string().contains("private details"));
        {
            let db = app.db.lock().await;
            db.connection().execute(
                "UPDATE handoffs SET result=? WHERE id='d'",
                [json!({"failureKind":"private details"}).to_string()],
            )?;
        }
        assert!(request(&app, alice.clone(), read.clone()).await?["progress"]["reason"].is_null());
        {
            let db = app.db.lock().await;
            db.connection()
                .execute("DELETE FROM handoffs WHERE id='d'", [])?;
            db.connection()
                .execute("DELETE FROM deliveries WHERE id='d'", [])?;
            db.connection()
                .execute("UPDATE runs SET phase='lost' WHERE uid='root'", [])?;
        }
        assert_eq!(
            request(&app, alice, read).await?["progress"]["state"],
            "interrupted"
        );
        Ok(())
    }

    #[tokio::test]
    async fn reset_is_scoped_and_late_replies_stay_in_the_old_thread() -> Result<()> {
        let (app, _, token) = crate::tests::fixture().await;
        allow_mail(&app);
        let (alice, _) = enroll(app.db.lock().await.connection(), "alice")?;
        let (bob, _) = enroll(app.db.lock().await.connection(), "bob")?;
        let read = json!({"name":"shepherd","uid":app.root,"after":0});
        let mut send = read.clone();
        send["body"] = json!("old");
        let mut reset = read.clone();
        reset["reset"] = json!(true);
        assert_eq!(request(&app, alice.clone(), send.clone()).await?["sent"], 1);
        assert_eq!(request(&app, bob.clone(), send.clone()).await?["sent"], 2);
        assert_eq!(
            request(&app, alice.clone(), reset.clone()).await?["error"],
            "changed"
        );
        reset["after"] = json!(1);
        assert_eq!(
            request(&app, alice.clone(), reset.clone()).await?["error"],
            "pending"
        );
        {
            let db = app.db.lock().await;
            crate::db::accepted(&db, &app.root, "root", 1)?;
        }
        assert_eq!(request(&app, alice.clone(), reset).await?["reset"], true);
        crate::api::dispatch(
            &app,
            &token,
            json!({"action":"reply","message":1,"body":"late"}),
        )
        .await?;
        let history = request(&app, alice.clone(), read.clone()).await?;
        assert_eq!(history["messages"], json!([]));
        assert_eq!(history["cutoff"], 1);
        assert_eq!(
            request(&app, bob, read.clone()).await?["messages"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            request(&app, alice.clone(), send.clone()).await?["error"],
            "changed"
        );
        send["cutoff"] = json!(1);
        send["after"] = json!(1);
        send["body"] = json!("fresh");
        let id = request(&app, alice.clone(), send).await?["sent"]
            .as_i64()
            .unwrap();
        let page = request(&app, alice, read).await?;
        assert_eq!(page["messages"].as_array().unwrap().len(), 1);
        assert_eq!(page["messages"][0][0]["thread"], id);
        let db = app.db.lock().await;
        assert_eq!(
            crate::db::letter(&db, &app.root, id)?.unwrap().conversation,
            format!("main:{id}")
        );
        assert_eq!(
            crate::db::letter(&db, &app.root, 2)?.unwrap().conversation,
            "main:2"
        );
        assert_eq!(
            crate::db::letter(&db, &app.root, 1)?.unwrap().conversation,
            "main:1"
        );
        assert_eq!(crate::db::letter(&db, &app.root, 1)?.unwrap().body, "old");
        Ok(())
    }
    #[tokio::test]
    async fn human_wakes_and_receives_scoped_reply() -> Result<()> {
        let (app, _, _) = crate::tests::fixture().await;
        allow_mail(&app);
        let target = app
            .create_agent(
                "idle",
                crate::Definition {
                    instructions: "idle".into(),
                    ..Default::default()
                },
                &app.root,
                &app.root,
            )
            .await?;
        let (client, _) = enroll(app.db.lock().await.connection(), "alice")?;
        let send = json!({"name":"idle","uid":target.id(),"after":0,"body":"hello"});
        assert_eq!(request(&app, client.clone(), send).await?["sent"], 1);
        for _ in 0..2 {
            app.reconcile_agent(&target, &[], &[], &[]).await?;
        }
        let runs = app.runs.list(&Default::default()).await?.items;
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].spec.wake, Some(1));
        let token = crate::tests::login(&mut *app.db.lock().await, &target, "idle-run");
        let call = |body| crate::api::dispatch(&app, &token, body);
        let tools = call(json!({"action":"permissions"})).await?;
        let actions = tools["actions"].as_array().unwrap();
        assert!(actions.contains(&json!("reply")) && !actions.contains(&json!("send_message")));
        assert_eq!(
            call(json!({"action":"read_message","message":1})).await?["body"],
            "hello"
        );
        call(json!({"action":"reply","message":1,"body":"hi"})).await?;
        let page = request(
            &app,
            client,
            json!({"name":"idle","uid":target.id(),"after":1}),
        )
        .await?;
        assert_eq!(page["messages"][0][1], "hi");
        Ok(())
    }
    #[tokio::test]
    async fn authenticated_mailbox() -> Result<()> {
        let (app, k, _) = crate::tests::fixture().await;
        allow_mail(&app);
        let (a, id) = enroll(app.db.lock().await.connection(), "alice")?;
        let (b, _) = enroll(app.db.lock().await.connection(), "bob")?;
        let read = json!({"name":"shepherd","uid":app.root,"after":0});
        let mut send = read.clone();
        send["body"] = json!("hello");
        let mut spoof = send.clone();
        spoof["source"] = json!("human:bob");
        assert!(request(&app, a.clone(), spoof).await.is_err());
        let (foreign, _) = enroll(&Connection::open_in_memory()?, "alice")?;
        assert!(request(&app, foreign, send.clone()).await.is_err());
        assert_eq!(request(&app, a.clone(), send.clone()).await?["sent"], 1);
        assert_eq!(
            crate::db::pending(&*app.db.lock().await, &app.root, 100)?,
            Some((1, 8))
        );
        assert_eq!(request(&app, b, read.clone()).await?["messages"], json!([]));
        assert_eq!(
            request(&app, a.clone(), read.clone()).await?["messages"][0][0]["source"],
            "human:alice"
        );
        k.lock().await.get_mut("agents/shepherd").unwrap()["spec"]["suspended"] = json!(true);
        assert_eq!(
            request(&app, a.clone(), send.clone()).await?["error"],
            "suspended"
        );
        revoke(app.db.lock().await.connection(), &id)?;
        assert_eq!(request(&app, a, send).await?["error"], "unregistered");
        Ok(())
    }
}

#[cfg(test)]
mod scope_tests {
    use super::{tests::*, *};
    use kube::runtime::watcher::Event::{Applied, Deleted};
    use kube::ResourceExt;

    #[tokio::test]
    async fn retirement_is_permanent_uid_bound_and_requires_backups() -> Result<()> {
        let (mut app, objects, _) = crate::tests::fixture().await;
        let (admin, _) = bootstrap_admin(app.db.lock().await.connection())?;
        let (viewer, _) = enroll(app.db.lock().await.connection(), "visitor")?;
        let a = app
            .create_agent(
                "owl",
                crate::resources::Definition {
                    instructions: "test".into(),
                    ..Default::default()
                },
                &app.root,
                &app.root,
            )
            .await?;
        objects.lock().await.get_mut("agents/owl").unwrap()["metadata"]["resourceVersion"] =
            json!("4");
        let mut req = json!({"identity":"agent","name":"owl","action":"retire","uid":a.id()});
        assert!(request(&app, admin.clone(), req.clone()).await?["error"].is_string());
        app.backup_claim = Some("cold".into());
        assert!(request(&app, viewer, req.clone()).await?["error"].is_string());
        assert!(request(
            &app,
            admin.clone(),
            json!({"identity":"agent","action":"retire","name":"shepherd","uid":app.root})
        )
        .await?["error"]
            .is_string());
        req["uid"] = json!("different");
        assert!(request(&app, admin.clone(), req.clone()).await?["error"].is_string());
        req["uid"] = json!(a.id());
        for _ in 0..2 {
            assert_eq!(
                request(&app, admin.clone(), req.clone()).await?["uid"],
                a.id()
            );
        }
        let current = app.agents.get("owl").await?;
        assert!(current.spec.retired && !current.enabled());
        for op in ["resume", "run", "delete", "instructions"] {
            req["action"] = json!(op);
            assert!(request(&app, admin.clone(), req.clone()).await?["error"].is_string());
        }
        Ok(())
    }

    #[tokio::test]
    async fn issuer_keys_require_admin_and_match_agent_uid() -> Result<()> {
        let (mut app, _, _) = crate::tests::fixture().await;
        app.sts = Some(Arc::new(crate::sts::Issuer::new(
            app.db.lock().await.connection(),
            "https://identity.example.org".into(),
            "[]",
        )?));
        let agent = app.agents.get("shepherd").await?;
        app.reconcile_agent(&agent, &[], &[], &[]).await?;
        let (admin, _) = bootstrap_admin(app.db.lock().await.connection())?;
        let (alice, _) = enroll(app.db.lock().await.connection(), "alice")?;
        let call = |v| request(&app, alice.clone(), v);
        let global = json!({"identity":"agent","action":"rotate-federation-key"});
        let mut local = json!({"identity":"agent","action":"rotate-identity-key","name":"shepherd","uid":app.root});
        for body in [global.clone(), local.clone()] {
            assert!(call(body).await?["error"].is_string());
        }
        let call = |v| request(&app, admin.clone(), v);
        let kid = call(global).await?["kid"].clone();
        assert!(kid.is_string());
        let agent_key = call(local.clone()).await?["kid"].clone();
        assert!(agent_key.is_string());
        assert_ne!(kid, agent_key);
        local["action"] = json!("revoke-identity-key");
        local["kid"] = kid;
        assert!(call(local.clone()).await?["error"].is_string());
        local["kid"] = agent_key.clone();
        assert_eq!(call(local.clone()).await?["revoked"], agent_key);
        local["uid"] = json!("stale");
        local["action"] = json!("rotate-identity-key");
        assert!(call(local).await?["error"].is_string());
        let count: i64 = app.db.lock().await.connection().query_row(
            "SELECT count(*) FROM sts_key_events",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(count, 3);
        Ok(())
    }

    #[tokio::test]
    async fn service_tokens_are_scoped_to_live_group_role_and_agent() -> Result<()> {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
        use ring::signature::{UnparsedPublicKey, ED25519};
        let (app, k, _) = crate::tests::fixture().await;
        let (alice, id) = enroll(app.db.lock().await.connection(), "alice")?;
        let (bob, _) = enroll(app.db.lock().await.connection(), "bob")?;
        let grant = json!({"metadata":{"name":"read","resourceVersion":"8"},"spec":{"selector":{"matchLabels":{"team":"dev"}},"subjects":[{"group":"dev"}],"role":"sample.test/read","metadata":{"color":"red"}}});
        {
            let mut m = k.lock().await;
            let root = m.get_mut("agents/shepherd").unwrap();
            root["metadata"]["labels"] = json!({"team":"dev"});
            root["spec"]["services"] = json!(["viewer"]);
            m.insert(
                "configmaps/grove-account-revisions".into(),
                json!({"metadata":{"name":"grove-account-revisions"}}),
            );
        }
        let group: crate::GroveGroup = serde_json::from_value(
            json!({"metadata":{"name":"dev","resourceVersion":"9"},"spec":{"users":["alice"]}}),
        )?;
        app.policy.seed(
            vec![group.clone()],
            vec![serde_json::from_value(grant.clone())?],
        );
        let req = json!({"identity":"agent","action":"token","name":"shepherd","uid":app.root,"service":"viewer","user":"bob"});
        // A removed service stays in the resident's contract. All the live role
        // and group checks below must still apply to that pinned service.
        let a = app.agents.get("shepherd").await?;
        trust::sync(&app, &a).await?;
        let run = app
            .submit(
                "viewer-run",
                crate::resources::AgentRunSpec::new(crate::resources::Invocation::named(
                    a.id(),
                    "serve".into(),
                )),
                &a,
            )
            .await?;
        {
            let mut objects = k.lock().await;
            let root = objects.get_mut("agents/shepherd").unwrap();
            root["spec"]["services"] = json!([]);
            root["status"] = json!({"phase":"Enabled","activeRun":run.metadata.uid,"activeRevision":run.status.unwrap().revision_ref});
        }
        let reply = request(&app, alice.clone(), req.clone()).await?;
        let (input, sig) = reply["token"]
            .as_str()
            .context("expected token")?
            .rsplit_once('.')
            .unwrap();
        let public =
            k.lock().await[&format!("agenttrusts/{}", app.root)]["spec"]["keys"][0].clone();
        UnparsedPublicKey::new(&ED25519, B64.decode(public["x"].as_str().unwrap())?)
            .verify(input.as_bytes(), &B64.decode(sig)?)
            .unwrap();
        let (h, c) = input.split_once('.').unwrap();
        let claims: Value = serde_json::from_slice(&B64.decode(c)?)?;
        assert_eq!(
            serde_json::from_slice::<Value>(&B64.decode(h)?)?["typ"],
            "grove-agent+jwt"
        );
        assert_eq!(claims["sub"], "human:alice");
        assert_eq!(claims["grant"]["metadata"]["color"], "red");
        assert_eq!(claims["grant"]["group"]["revision"], "9");
        assert_eq!(claims["aud"], "grove-agent");
        assert_eq!(claims["agent_uid"], app.root);
        assert!(claims.get("run_uid").is_none());
        assert_eq!(claims["service"], "viewer");
        assert_eq!(
            claims["exp"].as_i64().unwrap() - claims["iat"].as_i64().unwrap(),
            86400
        );
        // A short-lived credential yields a short session. A caller cannot
        // extend the signed grant by supplying its own expiry in the request.
        let deadline = crate::reconcile::now() + 60;
        let key = request(
            &app,
            alice.clone(),
            json!({
                "identity":"credential-add","kind":"api","expires":deadline
            }),
        )
        .await?;
        let login = unauthenticated(
            &app,
            json!({
                "identity":"login-api","secret":key["secret"]
            }),
        )
        .await?;
        assert_eq!(login["expires"], deadline);
        let mut by_session = req.clone();
        by_session["bearer"] = login["session"].clone();
        by_session["expires"] = json!(deadline + 86400);
        let child = unauthenticated(&app, by_session).await?;
        assert_eq!(child["expires"], deadline);
        let (body, sig) = child["token"].as_str().unwrap().rsplit_once('.').unwrap();
        UnparsedPublicKey::new(&ED25519, B64.decode(public["x"].as_str().unwrap())?)
            .verify(body.as_bytes(), &B64.decode(sig)?)
            .unwrap();
        let payload: Value = serde_json::from_slice(&B64.decode(body.split_once('.').unwrap().1)?)?;
        assert_eq!(payload["exp"], deadline);
        let rights = access::Access::load(&app, &id).await?;

        assert!(!rights.interact(&app.agents.get("shepherd").await?));
        assert!(request(&app, bob, req.clone()).await?["error"].is_string());
        for key in ["uid", "service"] {
            let mut bad = req.clone();
            bad[key] = json!("other");
            assert!(request(&app, alice.clone(), bad).await?["error"].is_string());
        }
        let mut duplicate: crate::GroveRoleBinding = serde_json::from_value(grant)?;
        duplicate.metadata.name = Some("dup".into());
        app.policy.binding_event(Some(Applied(duplicate.clone())));
        assert!(request(&app, alice.clone(), req.clone()).await?["error"].is_string());
        app.policy.binding_event(Some(Deleted(duplicate)));
        app.policy.group_event(Some(Deleted(group)));
        assert!(request(&app, alice, req).await?["error"].is_string());
        Ok(())
    }
    #[tokio::test]
    async fn enforce_live_subject_scope_and_immutable_target_over_mtls() -> Result<()> {
        let (app, k, _) = crate::tests::fixture().await;
        let (alice, _) = enroll(app.db.lock().await.connection(), "alice")?;
        let team = app
            .create_agent(
                "team",
                crate::Definition {
                    instructions: "check".into(),
                    ..Default::default()
                },
                &app.root,
                &app.root,
            )
            .await?;
        let other = app
            .create_agent(
                "other",
                crate::Definition {
                    instructions: "check".into(),
                    ..Default::default()
                },
                &app.root,
                &app.root,
            )
            .await?;
        let action =
            json!({"identity":"agent","action":"run","name":"team","uid":team.id(),"task":"check"});
        let send = json!({"name":"team","uid":team.id(),"after":0,"body":"hello"});
        let call = |v| request(&app, alice.clone(), v);
        assert!(call(action.clone()).await?["error"].is_string());
        assert!(call(send.clone()).await.is_err());
        {
            let mut m = k.lock().await;
            m.get_mut("agents/team").unwrap()["metadata"]["labels"] = json!({"team":"dev"});
        }
        let mut team_binding: crate::GroveRoleBinding = serde_json::from_value(
            json!({"metadata":{"name":"team","resourceVersion":"2"},"spec":{"subjects":[{"group":"dev"}],"role":"user","selector":{"matchLabels":{"team":"dev"}}}}),
        )?;
        app.policy.seed(
            vec![serde_json::from_value(
                json!({"metadata":{"name":"dev","resourceVersion":"1"},"spec":{"users":["alice"]}}),
            )?],
            vec![team_binding.clone()],
        );
        let force =
            json!({"identity":"agent","action":"force-suspend","name":"team","uid":team.id()});
        assert!(call(force.clone()).await?["error"].is_string());
        // The first page belongs entirely to another agent. Its contents
        // must stay private while the next authorized page remains reachable.
        {
            let mut objects = k.lock().await;
            for n in 0..51 {
                let name = format!("archive-{n:02}");
                let owner = if n == 50 { team.id() } else { app.root.clone() };
                let mut run = crate::AgentRun::new(
                    &name,
                    crate::AgentRunSpec::new(crate::Invocation::named(owner, "sensitive".into())),
                );
                run.metadata.uid = Some(name.clone());
                run.labels_mut()
                    .insert(crate::ARCHIVED.into(), "true".into());
                objects.insert(format!("agentruns/{name}"), json!(run));
            }
        }
        let page = call(json!({"identity":"agent","action":"fleet","history":""})).await?;
        assert_eq!(page["items"].as_array().unwrap().len(), 1);
        assert_eq!(page["continue"], "50");
        let page =
            call(json!({"identity":"agent","action":"fleet","history":page["continue"]})).await?;
        assert_eq!(page["items"].as_array().unwrap().len(), 2);
        assert_eq!(page["items"][1]["metadata"]["name"], "archive-50");
        assert!(page["continue"].is_null());
        assert!(!page.to_string().contains("sensitive"));
        let list = call(json!({"identity":"agent","action":"fleet"})).await?;
        assert_eq!(list["items"].as_array().unwrap().len(), 1);
        assert_eq!(call(send.clone()).await?["sent"], 1);
        assert!(call(action.clone()).await?["error"].is_string());
        team_binding.spec.role = "operator".into();
        app.policy.binding_event(Some(Applied(team_binding)));
        k.lock().await.get_mut("agents/team").unwrap()["metadata"]["resourceVersion"] = json!("1");
        assert_eq!(call(force).await?["uid"], team.id());
        let stopped = app.agents.get("team").await?;
        assert!(
            stopped.spec.suspended
                && stopped
                    .annotations()
                    .contains_key(crate::resources::FORCE_SUSPEND)
        );
        assert_eq!(
            call(json!({"identity":"agent","action":"resume","name":"team","uid":team.id()}))
                .await?["uid"],
            team.id()
        );
        let resumed = app.agents.get("team").await?;
        assert!(
            !resumed.spec.suspended
                && !resumed
                    .annotations()
                    .contains_key(crate::resources::FORCE_SUSPEND)
        );
        let admitted = call(action.clone()).await?;
        assert!(admitted["uid"].is_string());
        let lookup = json!({"identity":"agent","action":"runStatus","name":"team",
            "uid":team.id(),"runName":admitted["name"],"runUid":admitted["uid"]});
        assert_eq!(call(lookup.clone()).await?["phase"], "Pending");
        let create = json!({"identity":"agent","action":"create","name":"fresh","labels":{"team":"dev"},"instructions":"work","runtime":{"companions":[{"name":"untrusted"}]}});
        let mut bad = create.clone();
        bad["labels"]["team"] = json!("other");
        assert!(call(bad).await?["error"].is_string());
        let created = call(create).await?;
        assert!(created["uid"].is_string());
        assert!(app.agents.get("fresh").await?.spec.runtime.is_none());
        let mut neighbor = lookup.clone();
        neighbor["name"] = json!("fresh");
        neighbor["uid"] = created["uid"].clone();
        assert!(call(neighbor).await?["error"].is_string());
        let schedule=call(json!({"identity":"agent","action":"schedule","name":"team","uid":team.id(),"task":"review","cron":"0 7 * * *","timezone":"UTC"})).await?;
        assert!(schedule["uid"].is_string());
        let mut remove = json!({"identity":"agent","action":"unschedule","name":"fresh","uid":created["uid"],"schedule":schedule["name"]});
        assert!(call(remove.clone()).await?["error"].is_string());
        remove["name"] = json!("team");
        remove["uid"] = json!(team.id());
        assert_eq!(call(remove).await?["uid"], team.id());
        for name in ["team", "other"] {
            assert!(call(
                json!({"identity":"agent","action":"run","name":name,"uid":other.id(),"task":"x"})
            )
            .await?["error"]
                .is_string());
        }
        k.lock().await.get_mut("agents/team").unwrap()["metadata"]["labels"] = json!({});
        assert!(call(action).await?["error"].is_string());
        assert!(call(lookup).await?["error"].is_string());
        assert!(call(send).await.is_err());
        Ok(())
    }
}
