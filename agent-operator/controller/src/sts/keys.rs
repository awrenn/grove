//! Dedicated ES256 keys. Neither OpenShell's signer nor inbound service grant
//! keys are in these trust sets. Retired keys have no private material.
use super::*;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use ring::{
    rand::SystemRandom,
    signature::{
        EcdsaKeyPair, KeyPair, UnparsedPublicKey, ECDSA_P256_SHA256_FIXED,
        ECDSA_P256_SHA256_FIXED_SIGNING,
    },
};
use rusqlite::OptionalExtension;

const ALG: &ring::signature::EcdsaSigningAlgorithm = &ECDSA_P256_SHA256_FIXED_SIGNING;
fn active(db: &Connection, owner: &str) -> Result<(String, EcdsaKeyPair)> {
    let rng = SystemRandom::new();
    let row: Option<(String, Vec<u8>)> = db
        .query_row(
            "SELECT kid,secret FROM sts_keys WHERE owner=? AND until IS NULL",
            [owner],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let decode = |bytes: &[u8]| {
        EcdsaKeyPair::from_pkcs8(ALG, bytes, &rng)
            .map_err(|_| anyhow::anyhow!("invalid STS signing key"))
    };
    if let Some((kid, bytes)) = row {
        return Ok((kid, decode(&bytes)?));
    }
    let secret = EcdsaKeyPair::generate_pkcs8(ALG, &rng)
        .map_err(|_| anyhow::anyhow!("STS key generation"))?;
    let key = decode(secret.as_ref())?;
    let jwk = crate::human::issuer::jwk(&key);
    let kid = jwk["kid"].as_str().context("key id")?.to_owned();
    db.execute(
        "INSERT INTO sts_keys(owner,kid,secret,public,jwk) VALUES(?,?,?,?,?)",
        params![
            owner,
            kid,
            secret.as_ref(),
            key.public_key().as_ref(),
            jwk.to_string()
        ],
    )?;
    Ok((kid, key))
}

pub(super) fn public(db: &Connection, owner: &str) -> Result<Value> {
    let mut stmt=db.prepare("SELECT jwk FROM sts_keys WHERE owner=? AND (until IS NULL OR until>unixepoch()) ORDER BY kid")?;
    let mut keys = vec![];
    for row in stmt.query_map([owner], |r| r.get::<_, String>(0))? {
        keys.push(serde_json::from_str::<Value>(&row?)?);
    }
    ensure!(!keys.is_empty(), "unknown issuer");
    Ok(json!({"keys":keys}))
}

pub(super) fn rotate(
    db: &Connection,
    owner: &str,
    revoke: Option<&str>,
    actor: &str,
) -> Result<Value> {
    let tx = db.unchecked_transaction()?;
    tx.execute("DELETE FROM sts_keys WHERE until<=unixepoch()", [])?;
    if let Some(kid) = revoke {
        ensure!(
            tx.execute(
                "DELETE FROM sts_keys WHERE owner=? AND kid=?",
                params![owner, kid]
            )? == 1,
            "unknown key"
        );
    } else {
        tx.execute(
            "UPDATE sts_keys SET secret=NULL,until=unixepoch()+? WHERE owner=? AND until IS NULL",
            params![IDENTITY_TTL + 60, owner],
        )?;
    }
    let (kid, _) = active(&tx, owner)?;
    tx.execute(
        "INSERT INTO sts_key_events(actor,owner,active,revoked) VALUES(?,?,?,?)",
        params![actor, owner, kid, revoke],
    )?;
    tx.commit()?;
    Ok(json!({"issuerKey":owner,"kid":kid,"revoked":revoke}))
}

pub(super) fn sign(db: &Connection, owner: &str, typ: &str, claims: &Value) -> Result<String> {
    let (kid, key) = active(db, owner)?;
    let header = json!({"alg":"ES256","typ":typ,"kid":kid});
    let input = format!(
        "{}.{}",
        B64.encode(header.to_string()),
        B64.encode(claims.to_string())
    );
    let sig = key
        .sign(&SystemRandom::new(), input.as_bytes())
        .map_err(|_| anyhow::anyhow!("STS signature"))?;
    Ok(format!("{input}.{}", B64.encode(sig.as_ref())))
}

// The authenticated session chooses the key set, never the presented token.
pub(super) fn verify(db: &Connection, owner: &str, token: &str) -> Result<Claims> {
    ensure!(token.len() <= 8192, "identity too large");
    let (input, sig) = token.rsplit_once('.').context("signature")?;
    let (h, p) = input.split_once('.').context("header")?;
    let header: Value = serde_json::from_slice(&B64.decode(h)?)?;
    let kid = header["kid"].as_str().context("kid")?;
    ensure!(
        header == json!({"alg":"ES256","typ":IDENTITY_TYPE,"kid":kid}),
        "wrong token type"
    );
    let public:Vec<u8>=db.query_row("SELECT public FROM sts_keys WHERE owner=? AND kid=? AND (until IS NULL OR until>unixepoch())",params![owner,kid],|r|r.get(0))?;
    UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, public)
        .verify(input.as_bytes(), &B64.decode(sig)?)
        .map_err(|_| anyhow::anyhow!("invalid identity signature"))?;
    Ok(serde_json::from_slice(&B64.decode(p)?)?)
}

pub(super) fn provision(db: &Connection, owner: &str) -> Result<()> {
    active(db, owner).map(|_| ())
}
