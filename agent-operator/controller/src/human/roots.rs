//! Root credential registry. Proofs are verified before opening the transaction.
//! API secrets and login challenge handles are stored only as SHA-256 digests.
use super::*;
use crate::reconcile::now;
use accounts::{audit, field, user};
use agent_operator::identity::{approve, manage_root, Approval, RootKind};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use ring::rand::{SecureRandom, SystemRandom};
use rusqlite::OptionalExtension;
use ssh_key::{PublicKey, SshSig};

pub(super) fn initialize(db: &Connection) -> Result<()> {
    db.execute_batch("
    CREATE TABLE IF NOT EXISTS human_roots(id TEXT PRIMARY KEY,human TEXT NOT NULL,kind TEXT NOT NULL,lookup TEXT NOT NULL,created INTEGER DEFAULT(unixepoch()),expires INTEGER NOT NULL,last_used INTEGER,revoked INTEGER);
    CREATE TABLE IF NOT EXISTS passkey_handles(human TEXT PRIMARY KEY,handle TEXT UNIQUE NOT NULL);
    CREATE TABLE IF NOT EXISTS passkeys(root TEXT PRIMARY KEY,data TEXT NOT NULL);
    CREATE UNIQUE INDEX IF NOT EXISTS active_root ON human_roots(kind,lookup) WHERE revoked IS NULL;
    CREATE INDEX IF NOT EXISTS device_login ON identity_events(device,at) WHERE action='login';
    CREATE INDEX IF NOT EXISTS roots_by_owner ON human_roots(human,created);
    CREATE TABLE IF NOT EXISTS root_requests(id TEXT PRIMARY KEY,human TEXT NOT NULL,kind TEXT NOT NULL,lookup TEXT NOT NULL,created INTEGER DEFAULT(unixepoch()));
    CREATE INDEX IF NOT EXISTS requests_age ON root_requests(created);
    CREATE TABLE IF NOT EXISTS login_challenges(id TEXT PRIMARY KEY,data TEXT NOT NULL,expires INTEGER NOT NULL);
    CREATE INDEX IF NOT EXISTS challenge_age ON login_challenges(expires);")?;
    Ok(())
}
pub(super) fn random() -> Result<String> {
    let mut bytes = [0; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| anyhow::anyhow!("entropy unavailable"))?;
    Ok(B64.encode(bytes))
}
pub(super) fn challenge(db: &Connection, data: Value) -> Result<String> {
    let nonce = random()?;
    db.execute(
        "DELETE FROM login_challenges WHERE expires<=unixepoch()",
        [],
    )?;
    ensure!(db.execute("INSERT INTO login_challenges SELECT ?,?,unixepoch()+300 WHERE (SELECT count(*) FROM login_challenges)<1024",params![fingerprint(nonce.as_bytes()),data.to_string()])?==1,"challenge queue full");
    Ok(nonce)
}
pub(super) fn take(db: &Connection, nonce: &str) -> Result<Value> {
    let data: String = db.query_row(
        "DELETE FROM login_challenges WHERE id=? AND expires>unixepoch() RETURNING data",
        [fingerprint(nonce.as_bytes())],
        |r| r.get(0),
    )?;
    Ok(serde_json::from_str(&data)?)
}
fn key(s: &str) -> Result<PublicKey> {
    ensure!(s.len() < 16384, "key too large");
    Ok(PublicKey::from_openssh(s)?)
}
fn ssh_id(k: &PublicKey) -> String {
    k.fingerprint(ssh_key::HashAlg::Sha256).to_string()
}
fn api() -> Result<(String, String)> {
    let secret = format!("grove_{}", random()?);
    Ok((fingerprint(secret.as_bytes()), secret))
}
pub(super) fn kind(name: &str) -> Result<RootKind> {
    match name {
        "ssh" => Ok(RootKind::Ssh),
        "api" => Ok(RootKind::Api),
        "passkey" => Ok(RootKind::Passkey),
        "oidc" => Ok(RootKind::Oidc),
        _ => anyhow::bail!("invalid credential type"),
    }
}
pub(super) fn add(
    db: &Connection,
    actor: &str,
    device: &str,
    human: &str,
    method: &str,
    lookup: &str,
    expires: i64,
) -> Result<String> {
    ensure!(expires == 0 || expires > now(), "expired credential");
    let id = uuid::Uuid::new_v4().to_string();
    db.execute(
        "INSERT INTO human_roots(id,human,kind,lookup,expires) VALUES(?,?,?,?,?)",
        params![id, human, method, lookup, expires],
    )?;
    audit(db, actor, device, "credential-add", &id, human)?;
    Ok(id)
}
fn revoke_root(db: &Connection, actor: &str, device: &str, human: &str, id: &str) -> Result<()> {
    ensure!(
        db.execute(
            "UPDATE human_roots SET revoked=unixepoch() WHERE human=? AND id=? AND revoked IS NULL",
            [human, id]
        )? == 1,
        "missing credential"
    );
    audit(db, actor, device, "revoke", id, human)
}
fn rows(db: &Connection, sql: &str, human: &str) -> Result<Value> {
    let mut q = db.prepare(sql)?;
    let mut result = vec![];
    let mut list = q.query([human])?;
    while let Some(r) = list.next()? {
        result.push(serde_json::from_str::<Value>(&r.get::<_, String>(0)?)?);
    }
    Ok(Value::Array(result))
}

const PENDING: &str = "SELECT json_object('request',id,'user',human,'kind',kind,
    'identifier',CASE WHEN kind!='api' THEN lookup END) FROM root_requests
    WHERE created>unixepoch()-86400 AND ? IS NOT NULL ORDER BY created LIMIT 1024";
const LIST:&str="SELECT json_object('id',id,'kind',kind,'created',created,'expires',expires,
    'last_used',last_used,'revoked',revoked,'identifier',identifier) FROM (
    SELECT id,kind,created,expires,last_used,revoked,CASE WHEN kind!='api' THEN lookup END AS identifier
        FROM human_roots WHERE human=?1
    UNION ALL
    SELECT fingerprint,'certificate',issued,issued+7776000,
        (SELECT max(at) FROM identity_events WHERE device=fingerprint AND action='login'),revoked,NULL
        FROM messaging_clients WHERE human=?1
    ) ORDER BY created DESC LIMIT 500";

pub(super) fn action(
    db: &Connection,
    device: Option<&str>,
    admin: bool,
    req: &Value,
    oidc: Option<String>,
) -> Result<Value> {
    let tx = db.unchecked_transaction()?;
    let op = field(req, "identity")?;
    let actor = device.map(|d| principal(&tx, d)).transpose()?;
    let who = actor.as_deref().unwrap_or("");
    let d = device.unwrap_or("");
    let admin = admin && actor.is_some();
    let owner = if req.get("username").is_some() {
        user(req)?
    } else {
        who.to_owned()
    };
    let target = || field(req, "id");
    let response = match op {
        "login-certificate" if actor.is_some() => sessions::issue(&tx, d, RootKind::Certificate)?,
        "challenge-ssh" => {
            let nonce = challenge(&tx, json!({"kind":"ssh"}))?;
            json!({"challenge":nonce})
        }
        "login-ssh" | "login-oidc" | "login-api" | "request-api" | "link-oidc" => {
            let mut show = None;
            let (method, lookup) = match op {
                "login-ssh" => {
                    let nonce = field(req, "challenge")?;
                    ensure!(take(&tx, nonce)?["kind"] == "ssh", "wrong proof");
                    let k = key(field(req, "key")?)?;
                    k.verify(
                        "grove-login",
                        nonce.as_bytes(),
                        &SshSig::from_pem(field(req, "signature")?)?,
                    )?;
                    ("ssh", ssh_id(&k))
                }
                "login-api" => ("api", fingerprint(field(req, "secret")?.as_bytes())),
                "request-api" => {
                    let (hash, secret) = api()?;
                    show = Some(secret);
                    ("api", hash)
                }
                _ => ("oidc", oidc.context("missing OIDC proof")?),
            };
            if op == "link-oidc" {
                ensure!(
                    manage_root(
                        actor.is_some(),
                        admin,
                        who == owner,
                        true,
                        RootKind::Oidc,
                        false
                    ),
                    "not owner"
                );
                json!({"id":add(&tx,who,d,who,method,&lookup,0)?})
            } else if req.get("username").is_some() && op != "login-api" {
                ensure!(
                    !tx.prepare("SELECT 1 FROM grove_users WHERE human=?")?
                        .exists([&owner])?,
                    "account exists"
                );
                ensure!(
                    !tx.prepare(
                        "SELECT 1 FROM human_roots WHERE kind=? AND lookup=? AND revoked IS NULL"
                    )?
                    .exists([method, &lookup])?,
                    "already enrolled"
                );
                tx.execute(
                    "DELETE FROM root_requests WHERE created<=unixepoch()-86400",
                    [],
                )?;
                let id = random()?;
                ensure!(tx.execute("INSERT INTO root_requests(id,human,kind,lookup) SELECT ?,?,?,? WHERE (SELECT count(*) FROM root_requests)<1024",params![id,owner,method,lookup])?==1,"queue full");
                audit(&tx, "applicant", "", "request", &id, &owner)?;
                json!({"request":id,"secret":show})
            } else {
                let id: String = tx.query_row(
                    "SELECT id FROM human_roots WHERE kind=? AND lookup=? AND revoked IS NULL",
                    [method, &lookup],
                    |r| r.get(0),
                )?;
                sessions::issue(&tx, &id, kind(method)?)?
            }
        }
        "credential-pending" if admin => rows(&tx, PENDING, who)?,
        "credential-approve" | "credential-reject" if admin => {
            let id = target()?;
            let (h,m,l):(String,String,String)=tx.query_row("DELETE FROM root_requests WHERE id=? AND created>unixepoch()-86400 RETURNING human,kind,lookup",[id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
            if op == "credential-approve" {
                ensure!(
                    approve(
                        tx.prepare("SELECT 1 FROM identity_bootstrap")?.exists([])?,
                        false,
                        true,
                        admin,
                        tx.prepare("SELECT 1 FROM grove_users WHERE human=?")?
                            .exists([&h])?,
                        false,
                        true,
                        Approval::NewUser
                    ),
                    "not approvable"
                );
                tx.execute("INSERT INTO grove_users(human) VALUES(?)", [&h])?;
                add(&tx, who, d, &h, &m, &l, 0)?;
                tx.execute("DELETE FROM root_requests WHERE human=?", [&h])?;
            }
            audit(&tx, who, d, op, id, &h)?;
            json!({"user":h,"action":op})
        }
        "credential-list" if actor.is_some() && (admin || owner == who) => rows(&tx, LIST, &owner)?,
        "credential-revoke" if actor.is_some() && owner == who => {
            let id = target()?;
            if tx
                .prepare("SELECT 1 FROM messaging_clients WHERE human=? AND fingerprint=?")?
                .exists([who, id])?
            {
                revoke(&tx, id)?;
                audit(&tx, who, d, "revoke", id, who)?;
            } else {
                revoke_root(&tx, who, d, &owner, id)?;
            }
            json!({"revoked":target()?})
        }
        "credential-add" | "credential-replace" if actor.is_some() => {
            let method = field(req, "kind")?;
            let replacing = op == "credential-replace";
            let exists = tx
                .query_row(
                    "SELECT suspended FROM grove_users WHERE human=?",
                    [&owner],
                    |r| r.get::<_, bool>(0),
                )
                .optional()?;
            ensure!(
                exists != Some(true)
                    && manage_root(
                        true,
                        admin,
                        owner == who,
                        exists.is_some(),
                        kind(method)?,
                        replacing
                    ),
                "unauthorized"
            );
            if exists.is_none() {
                ensure!(
                    tx.prepare("SELECT 1 FROM identity_bootstrap")?.exists([])?,
                    "bootstrap required"
                );
                tx.execute("INSERT INTO grove_users(human) VALUES(?)", [&owner])?;
                audit(&tx, who, d, "provision", &owner, &owner)?;
            }
            let mut show = None;
            let lookup = match method {
                "ssh" => ssh_id(&key(field(req, "key")?)?),
                "api" => {
                    let (hash, secret) = api()?;
                    show = Some(secret);
                    hash
                }
                "oidc" if admin && exists.is_none() => {
                    oidc.context("configured issuer required")?
                }
                _ => anyhow::bail!("proof required"),
            };
            if replacing {
                let id = target()?;
                ensure!(
                    tx.prepare(
                        "SELECT 1 FROM human_roots WHERE human=? AND id=? AND kind=? AND lookup!=?"
                    )?
                    .exists([&owner, id, method, &lookup])?,
                    "replacement must differ"
                );
                revoke_root(&tx, who, d, &owner, id)?;
            }
            let expires = req
                .get("expires")
                .map(|v| v.as_i64().context("invalid expiry"))
                .transpose()?
                .unwrap_or(0);
            json!({"id":add(&tx,who,d,&owner,method,&lookup,expires)?,"user":owner,"secret":show})
        }
        _ => anyhow::bail!("not authorized"),
    };
    tx.commit()?;
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::human::tests::{bootstrap_admin, enroll};

    #[test]
    fn explicit_approval_replacement_and_revision_fence() -> Result<()> {
        let db = Connection::open_in_memory()?;
        let (_, admin) = bootstrap_admin(&db)?;
        let (_, neighbor) = enroll(&db, "neighbor")?;
        let call =
            |device, req: Value| action(&db, device, device == Some(admin.as_str()), &req, None);
        let login =
            |key: &Value| call(None, json!({"identity":"login-api","secret":key["secret"]}));
        let pending = call(None, json!({"identity":"request-api","username":"alice"}))?;
        assert!(login(&pending).is_err());
        let approval = json!({"identity":"credential-approve","id":pending["request"]});
        assert!(call(Some(&neighbor), approval.clone()).is_err());
        call(Some(&admin), approval.clone())?;
        assert!(call(Some(&admin), approval).is_err());
        let first = login(&pending)?;
        let id = field(&first, "credential")?;
        let second = call(Some(id), json!({"identity":"credential-add","kind":"api"}))?;
        let other = login(&second)?;
        let neighbor_session = sessions::issue(&db, &neighbor, RootKind::Certificate)?;
        let verify = |v: &Value| sessions::verify(&db, field(v, "session")?);
        assert_eq!(verify(&first)?.credential, id);
        assert!(sessions::issue(&db, id, RootKind::Certificate).is_err());
        let expired = call(
            Some(id),
            json!({"identity":"credential-add","kind":"api","expires":now()+60}),
        )?;
        db.execute(
            "UPDATE human_roots SET expires=unixepoch() WHERE id=?",
            [field(&expired, "id")?],
        )?;
        assert!(login(&expired).is_err());
        assert!(sessions::verify(&db, &format!("{}a", field(&first, "session")?)).is_err());
        let replace =
            json!({"identity":"credential-replace","username":"alice","id":id,"kind":"api"});
        assert!(call(Some(&neighbor), replace.clone()).is_err());
        let mut bad = replace.clone();
        bad["expires"] = json!(1);
        assert!(call(Some(&admin), bad).is_err());
        assert_eq!(verify(&first)?.credential, id);
        let replacement = call(Some(&admin), replace)?;
        assert!(login(&pending).is_err());
        assert!(verify(&first).is_err());
        assert!(verify(&other).is_err());
        verify(&neighbor_session)?;
        verify(&login(&second)?)?;
        verify(&login(&replacement)?)?;
        assert!(call(
            Some(&neighbor),
            json!({"identity":"credential-add","username":"new","kind":"api"})
        )
        .is_err());
        let new = call(
            Some(&admin),
            json!({"identity":"credential-add","username":"new","kind":"api"}),
        )?;
        assert_eq!(login(&new)?["user"], "human:new");
        Ok(())
    }

    #[test]
    fn oidc_requires_an_explicit_binding_and_challenges_are_single_use() -> Result<()> {
        let db = Connection::open_in_memory()?;
        let (_, admin) = bootstrap_admin(&db)?;
        let nonce = challenge(&db, json!({"kind":"ssh"}))?;
        assert_eq!(take(&db, &nonce)?["kind"], "ssh");
        assert!(take(&db, &nonce).is_err());
        let login = |sub: &str| {
            action(
                &db,
                None,
                false,
                &json!({"identity":"login-oidc"}),
                Some(sub.into()),
            )
        };
        assert!(login("one").is_err());
        let pending = action(
            &db,
            None,
            false,
            &json!({"identity":"login-oidc","username":"user"}),
            Some("one".into()),
        )?;
        assert!(login("one").is_err());
        action(
            &db,
            Some(&admin),
            true,
            &json!({"identity":"credential-approve","id":pending["request"]}),
            None,
        )?;
        assert_eq!(login("one")?["user"], "human:user");
        assert!(login("two").is_err());
        Ok(())
    }
}
