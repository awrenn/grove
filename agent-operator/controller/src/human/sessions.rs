//! Human sessions use a distinct JWT type and audience. Account revision
//! changes invalidate all sessions, including those from another credential.
use super::*;
use crate::reconcile::now;
use accounts::field;
use agent_operator::identity::{admit_session, may_issue, RootKind};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use ring::{
    rand::SystemRandom,
    signature::{KeyPair as _, UnparsedPublicKey, ECDSA_P256_SHA256_FIXED},
};

fn header(key: &ring::signature::EcdsaKeyPair) -> Value {
    json!({"typ":"grove-human+jwt","alg":"ES256","kid":issuer::jwk(key)["kid"]})
}
pub(super) fn issue(db: &Connection, id: &str, proof: RootKind) -> Result<Value> {
    let now = now();
    let (human,method,active,revoked,expires):(String,String,bool,bool,i64)=db.query_row(
        "SELECT human,kind,NOT suspended,revoked IS NOT NULL,expires FROM human_roots JOIN grove_users USING(human) WHERE id=?1
         UNION ALL SELECT human,'certificate',NOT suspended,revoked IS NOT NULL,issued+7776000 FROM messaging_clients JOIN grove_users USING(human) WHERE fingerprint=?1",
        [id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)))?;
    let registered = if method == "certificate" {
        RootKind::Certificate
    } else {
        roots::kind(&method)?
    };
    ensure!(
        may_issue(proof, registered, active, revoked, expires, now),
        "invalid credential"
    );
    let exp = if expires == 0 {
        now + 86400
    } else {
        expires.min(now + 86400)
    };
    let revision = revisions::current(db, &human)?;
    let key = issuer::signing_key(db)?;
    let claims = json!({"iss":"grove","aud":"grove-operator","sub":human,"credential":id,"revision":revision,
        "iat":now,"exp":exp,"jti":uuid::Uuid::new_v4().to_string()});
    let input = format!(
        "{}.{}",
        B64.encode(serde_json::to_vec(&header(&key))?),
        B64.encode(serde_json::to_vec(&claims)?)
    );
    let sig = key
        .sign(&SystemRandom::new(), input.as_bytes())
        .map_err(|_| anyhow::anyhow!("session signing failed"))?;
    db.execute(
        "UPDATE human_roots SET last_used=? WHERE id=?",
        params![now, id],
    )?;
    accounts::audit(db, &human, id, "login", field(&claims, "jti")?, &human)?;
    Ok(
        json!({"session":format!("{input}.{}",B64.encode(sig.as_ref())),"user":human,"expires":exp,"credential":id}),
    )
}

pub(super) struct Verified {
    pub(super) credential: String,
    revision: i64,
    issued: i64,
    expires: i64,
}

impl Verified {
    fn check(&self, revision: i64, now: i64) -> Result<()> {
        ensure!(
            admit_session(
                true,
                self.revision,
                revision,
                self.issued,
                self.expires,
                now
            ),
            "invalidated session"
        );
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(super) enum Caller<'a> {
    Device(&'a str),
    Session(&'a Verified),
}

impl<'a> Caller<'a> {
    pub(super) fn credential(self) -> &'a str {
        match self {
            Self::Device(id) => id,
            Self::Session(session) => &session.credential,
        }
    }

    // Agent and policy lookups can yield after admission. Recheck the parent
    // against the current account revision under the signing database lock.
    pub(super) fn grant_expiry(self, revision: i64, now: i64) -> Result<i64> {
        match self {
            Self::Device(_) => Ok(now + tokens::TTL),
            Self::Session(s) => {
                s.check(revision, now)?;
                Ok(s.expires)
            }
        }
    }
}

pub(super) fn verify(db: &Connection, token: &str) -> Result<Verified> {
    ensure!(token.len() < 4096, "invalid token");
    let (input, sig) = token.rsplit_once('.').context("signature")?;
    let (h, c) = input.split_once('.').context("claims")?;
    let key = issuer::signing_key(db)?;
    UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, key.public_key().as_ref())
        .verify(input.as_bytes(), &B64.decode(sig)?)
        .map_err(|_| anyhow::anyhow!("invalid session"))?;
    let claims: Value = serde_json::from_slice(&B64.decode(c)?)?;
    ensure!(
        serde_json::from_slice::<Value>(&B64.decode(h)?)? == header(&key)
            && claims["iss"] == "grove"
            && claims["aud"] == "grove-operator",
        "wrong session type"
    );
    let id = field(&claims, "credential")?;
    let human = principal(db, id)?;
    let number = |k: &str| claims[k].as_i64().context("invalid claim");
    ensure!(claims["sub"] == human, "invalidated session");
    let session = Verified {
        credential: id.to_owned(),
        revision: number("revision")?,
        issued: number("iat")?,
        expires: number("exp")?,
    };
    session.check(revisions::current(db, &human)?, now())?;
    Ok(session)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signing_respects_the_last_second_and_revision_of_the_parent() -> Result<()> {
        let parent = Verified {
            credential: "alice".into(),
            revision: 7,
            issued: 100,
            expires: 200,
        };
        let caller = Caller::Session(&parent);
        assert_eq!(caller.grant_expiry(7, 199)?, 200);
        assert!(caller.grant_expiry(7, 200).is_err());
        assert!(caller.grant_expiry(8, 199).is_err());
        Ok(())
    }
}
