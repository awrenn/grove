//! Agent keys never leave the operator. Publish the same public snapshot via
//! discovery and Kubernetes so connections need no synchronous issuer RPC.
use super::*;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use ring::{
    rand::SystemRandom,
    signature::{Ed25519KeyPair, KeyPair},
};
use rusqlite::OptionalExtension;

pub const TTL: i64 = 86400;
pub(crate) fn init(db: &Connection) -> Result<()> {
    db.execute_batch("CREATE TABLE IF NOT EXISTS agent_keys(agent TEXT NOT NULL,kid TEXT PRIMARY KEY,secret BLOB,public TEXT NOT NULL,until INTEGER);
    CREATE UNIQUE INDEX IF NOT EXISTS agent_primary ON agent_keys(agent) WHERE until IS NULL;
    CREATE TABLE IF NOT EXISTS revoked_tokens(agent TEXT,jti TEXT,until INTEGER,PRIMARY KEY(agent,jti));
    CREATE INDEX IF NOT EXISTS agent_keys_by_uid ON agent_keys(agent,kid);
    CREATE TEMP TABLE IF NOT EXISTS published_trust(agent TEXT PRIMARY KEY,rv TEXT,deadline INTEGER,attempt TEXT);")?;
    Ok(())
}
pub(crate) fn retire(db: &Connection, uid: &str) -> Result<()> {
    let tx = db.unchecked_transaction()?;
    tx.execute("DELETE FROM published_trust WHERE agent=?", [uid])?;
    tx.execute("DELETE FROM agent_keys WHERE agent=?", [uid])?;
    tx.execute("DELETE FROM revoked_tokens WHERE agent=?", [uid])?;
    tx.commit()?;
    Ok(())
}
pub(super) fn active(db: &Connection, agent: &str) -> Result<(String, Ed25519KeyPair)> {
    let bytes: Option<Vec<u8>> = db
        .query_row(
            "SELECT secret FROM agent_keys WHERE agent=? AND until IS NULL",
            [agent],
            |r| r.get(0),
        )
        .optional()?;
    let create = bytes.is_none();
    let bytes = match bytes {
        Some(b) => b,
        None => Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
            .map_err(|_| anyhow::anyhow!("key generation"))?
            .as_ref()
            .to_vec(),
    };
    let key = Ed25519KeyPair::from_pkcs8(&bytes).map_err(|_| anyhow::anyhow!("key loading"))?;
    let public = key.public_key().as_ref();
    let kid = fingerprint(public);
    if create {
        db.execute(
            "INSERT INTO agent_keys(agent,kid,secret,public) VALUES(?,?,?,?)",
            params![agent, kid, bytes, B64.encode(public)],
        )?;
    }
    Ok((kid, key))
}
pub(super) fn snapshot(db: &Connection, agent: &str) -> Result<crate::resources::AgentTrustSpec> {
    use crate::resources::{AgentTrustSpec, ServicePublicKey};
    let mut q = db.prepare("SELECT kid,public,until FROM agent_keys WHERE agent=? AND (until IS NULL OR until>unixepoch()) ORDER BY kid")?;
    let keys = q
        .query_map([agent], |r| {
            Ok(ServicePublicKey {
                kid: r.get(0)?,
                x: r.get(1)?,
                expires_at: r.get(2)?,
                kty: "OKP".into(),
                crv: "Ed25519".into(),
                alg: "EdDSA".into(),
                usage: "sig".into(),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut q =
        db.prepare("SELECT jti,until FROM revoked_tokens WHERE agent=? AND until>unixepoch()")?;
    let revoked = q
        .query_map([agent], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(AgentTrustSpec {
        agent_uid: agent.into(),
        keys,
        revoked,
    })
}
pub(super) fn manage(db: &Connection, agent: &str, op: &str, id: &str) -> Result<Value> {
    let tx = db.unchecked_transaction()?;
    tx.execute("DELETE FROM published_trust WHERE agent=?", [agent])?;
    match op {
        "rotate-key" => {
            tx.execute("UPDATE agent_keys SET secret=NULL,until=unixepoch()+90000 WHERE agent=? AND until IS NULL",[agent])?;
        }
        "revoke-key" => {
            ensure!(
                tx.execute(
                    "DELETE FROM agent_keys WHERE agent=? AND kid=?",
                    [agent, id]
                )? == 1,
                "unknown key"
            );
        }
        "revoke-token" => {
            ensure!(
                uuid::Uuid::parse_str(id)?.to_string() == id,
                "invalid token ID"
            );
            tx.execute(
                "INSERT OR REPLACE INTO revoked_tokens VALUES(?,?,unixepoch()+90000)",
                [agent, id],
            )?;
        }
        _ => anyhow::bail!("unknown action"),
    }
    let (kid, _) = active(&tx, agent)?;
    tx.commit()?;
    Ok(json!({"agent":agent,"active":kid,"action":op}))
}
pub(super) fn issue(
    db: &Connection,
    caller: sessions::Caller<'_>,
    agent: &crate::resources::Agent,
    service: &str,
    mut grant: Value,
) -> Result<Value> {
    let device = caller.credential();
    let subject = principal(db, device)?;
    let revision = revisions::current(db, &subject)?;
    grant["accountRevision"] = json!(revision);
    let uid = agent.id();
    let (kid,bytes):(String,Vec<u8>)=db.query_row(
        "SELECT k.kid,k.secret FROM agent_keys k JOIN published_trust p ON p.agent=k.agent AND p.rv IS NOT NULL WHERE k.agent=? AND k.until IS NULL",
        [&uid],|r|Ok((r.get(0)?,r.get(1)?))).context("agent trust pending")?;
    let key = Ed25519KeyPair::from_pkcs8(&bytes).map_err(|_| anyhow::anyhow!("key loading"))?;
    let now = crate::reconcile::now();
    let expires = caller.grant_expiry(revision, now)?;
    let jti = uuid::Uuid::new_v4().to_string();
    let header = json!({"alg":"EdDSA","typ":"grove-agent+jwt","kid":kid});
    let claims = json!({"iss":"grove","aud":"grove-agent","agent_uid":uid,"agent":kube::ResourceExt::name_any(agent),"service":service,"sub":subject,"device":device,"iat":now,"exp":expires,"jti":jti,"grant":grant});
    let input = format!(
        "{}.{}",
        B64.encode(header.to_string()),
        B64.encode(claims.to_string())
    );
    let token = format!("{}.{}", input, B64.encode(key.sign(input.as_bytes())));
    ensure!(token.len() <= 8192, "grant too large");
    Ok(json!({"token":token,"agent":uid,"service":service,"kid":kid,"jti":jti,"expires":expires}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn key_overlap_and_emergency_removal() -> Result<()> {
        let db = Connection::open_in_memory()?;
        init(&db)?;
        let first = manage(&db, "one", "rotate-key", "")?;
        let kid = first["active"].as_str().unwrap();
        let next = manage(&db, "one", "rotate-key", "")?;
        assert_ne!(first, next);
        assert_eq!(snapshot(&db, "one")?.keys.len(), 2);
        assert!(manage(&db, "two", "revoke-key", kid).is_err());
        manage(&db, "one", "revoke-key", kid)?;
        assert_eq!(snapshot(&db, "one")?.keys[0].kid, next["active"]);
        let id = uuid::Uuid::new_v4().to_string();
        manage(&db, "one", "revoke-token", &id)?;
        assert!(snapshot(&db, "one")?.revoked.contains_key(&id));
        Ok(())
    }
}
