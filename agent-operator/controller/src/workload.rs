//! Run-local group identity. Keys and audiences are independent of gateway and
//! runtime authorization. Only the operator ever reads the private key.
use anyhow::{ensure, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use ring::{
    rand::SystemRandom,
    signature::{Ed25519KeyPair, KeyPair},
};
use rusqlite::Connection;
use serde_json::json;
use tokio::process::Command;

pub struct Group {
    key: Ed25519KeyPair,
    agent: String,
    run: String,
    issued: i64,
}

pub enum Member<'a> {
    Agent,
    Tools,
    SiteTools,
    Companion(&'a str),
}

pub const TOKEN: &str = "GROVE_WORKLOAD_TOKEN";
pub const PUBLIC: &str = "GROVE_IDENTITY_PUBLIC_KEY";
pub const AGENT: &str = "GROVE_AGENT_ID";
pub const RUN: &str = "GROVE_RUN_ID";

impl Group {
    // Only create during admission. A late tools or companion event must
    // never recreate a retired signing key.
    pub fn admit(db: &Connection, agent: &str, run: &str) -> Result<Self> {
        let key = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
            .map_err(|_| anyhow::anyhow!("workload key generation failed"))?;
        db.execute("INSERT OR IGNORE INTO workload_signers(run,secret,issued)
            SELECT uid,?3,unixepoch() FROM runs JOIN runtime_sessions ON runtime_sessions.run=runs.uid
            WHERE uid=?1 AND agent=?2",rusqlite::params![run,agent,key.as_ref()])?;
        Self::load(db, agent, run)
    }

    pub fn load(db: &Connection, agent: &str, run: &str) -> Result<Self> {
        let (bytes, issued): (Vec<u8>, i64) = db.query_row(
            "SELECT secret,issued FROM workload_signers JOIN runs ON runs.uid=workload_signers.run
             WHERE runs.uid=? AND runs.agent=?",
            [run, agent],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let key = Ed25519KeyPair::from_pkcs8(&bytes)
            .map_err(|_| anyhow::anyhow!("invalid workload signing key"))?;
        Ok(Self {
            key,
            agent: agent.into(),
            run: run.into(),
            issued,
        })
    }

    // Stable signatures prevent unnecessary companion restarts on reconcile.
    pub fn environment(&self, member: Member<'_>) -> [(&'static str, String); 4] {
        let subject = match member {
            Member::Agent => "agent".into(),
            Member::Tools => "tools".into(),
            Member::SiteTools => "tools/site".into(),
            Member::Companion(name) => format!("companion/{name}"),
        };
        let kid = crate::resources::hash(&B64.encode(self.key.public_key().as_ref()));
        let public = json!({"kty":"OKP","crv":"Ed25519","alg":"EdDSA","use":"sig","kid":kid,
            "x":B64.encode(self.key.public_key().as_ref())});
        let header = json!({"alg":"EdDSA","typ":"grove-workload+jwt","kid":kid});
        let claims = json!({"iss":"grove","aud":"grove-workload","sub":subject,"iat":self.issued,
            "agent_uid":self.agent,"run_uid":self.run,"version":1});
        let data = format!(
            "{}.{}",
            B64.encode(header.to_string()),
            B64.encode(claims.to_string())
        );
        let token = format!(
            "{data}.{}",
            B64.encode(self.key.sign(data.as_bytes()).as_ref())
        );
        [
            (AGENT, self.agent.clone()),
            (RUN, self.run.clone()),
            (PUBLIC, public.to_string()),
            (TOKEN, token),
        ]
    }

    pub fn sandbox(&self, cmd: &mut Command, member: Member<'_>) {
        for (name, value) in self.environment(member) {
            cmd.env(name, value).args(["--env-from", name]);
        }
    }

    pub fn check(&self, agent: &str, run: &str) -> Result<()> {
        ensure!(
            self.agent == agent && self.run == run,
            "workload group mismatch"
        );
        Ok(())
    }

    #[cfg(test)]
    pub fn fixture(agent: &str, run: &str) -> Self {
        Self {
            key: Ed25519KeyPair::from_seed_unchecked(&[7; 32]).unwrap(),
            agent: agent.into(),
            run: run.into(),
            issued: 1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{UnparsedPublicKey, ED25519};
    use serde_json::Value;
    use std::collections::BTreeMap;

    fn verify(token: &str, public: &str) -> Result<Value> {
        let key: Value = serde_json::from_str(public)?;
        let (input, sig) = token.rsplit_once('.').unwrap();
        let (header, claims) = input.split_once('.').unwrap();
        let header: Value = serde_json::from_slice(&B64.decode(header)?)?;
        ensure!(
            header["kid"] == key["kid"]
                && header["alg"] == "EdDSA"
                && header["typ"] == "grove-workload+jwt",
            "bad header"
        );
        UnparsedPublicKey::new(&ED25519, B64.decode(key["x"].as_str().unwrap())?)
            .verify(input.as_bytes(), &B64.decode(sig)?)
            .map_err(|_| anyhow::anyhow!("invalid signature"))?;
        Ok(serde_json::from_slice(&B64.decode(claims)?)?)
    }

    #[tokio::test]
    async fn signed_roles_survive_reconciliation_and_end_with_the_session() -> Result<()> {
        let (app, _, _) = crate::tests::fixture().await;
        let mut db = app.db.lock().await;
        let agent = &app.root;
        let conn = db.connection();
        assert!(Group::admit(conn, agent, "root").is_err());
        conn.execute(
            "INSERT INTO runtime_sessions(run,digest) VALUES('root','test')",
            [],
        )?;
        let group = Group::admit(conn, agent, "root")?;
        let restored = Group::admit(conn, agent, "root")?;
        assert!(Group::load(conn, "another", "root").is_err());
        let mut previous = Vec::new();
        for (member, subject) in [
            (Member::Agent, "agent"),
            (Member::Tools, "tools"),
            (Member::SiteTools, "tools/site"),
            (Member::Companion("proxy"), "companion/proxy"),
            (Member::Companion("kicker"), "companion/kicker"),
        ] {
            let env = BTreeMap::from(group.environment(member));
            let public = &env[PUBLIC];
            assert!(serde_json::from_str::<Value>(public)?.get("d").is_none());
            assert_eq!(
                *public,
                BTreeMap::from(restored.environment(Member::Agent))[PUBLIC]
            );
            let claims = verify(&env[TOKEN], public)?;
            assert_eq!(claims["sub"], subject);
            assert_eq!(claims["agent_uid"], env[AGENT]);
            assert_eq!(claims["run_uid"], env[RUN]);
            assert_eq!(claims["aud"], "grove-workload");
            assert!(!previous.contains(&env[TOKEN]));
            previous.push(env[TOKEN].clone());
        }
        let env = BTreeMap::from(group.environment(Member::Agent));
        assert_eq!(env, BTreeMap::from(restored.environment(Member::Agent)));
        assert!(crate::db::authenticate(&db, &env[TOKEN], false).is_err());
        let conn = db.connection();
        conn.execute("DELETE FROM runtime_sessions WHERE run='root'", [])?;
        assert!(Group::load(conn, agent, "root").is_err());
        assert!(Group::admit(conn, agent, "root").is_err());
        let a = app.agents.get("shepherd").await?;
        crate::tests::login(&mut db, &a, "next");
        let conn = db.connection();
        conn.execute(
            "INSERT INTO runtime_sessions(run,digest) VALUES('next','other')",
            [],
        )?;
        let next = Group::admit(conn, agent, "next")?;
        let replacement = BTreeMap::from(next.environment(Member::Agent));
        assert_ne!(env[PUBLIC], replacement[PUBLIC]);
        assert!(verify(&env[TOKEN], &replacement[PUBLIC]).is_err());
        Ok(())
    }

    #[test]
    fn sandbox_variables_are_not_command_arguments() {
        let group = Group::fixture("a", "r");
        let mut c = Command::new("openshell");
        group.sandbox(&mut c, Member::Agent);
        let args: Vec<_> = c.as_std().get_args().map(|s| s.to_str().unwrap()).collect();
        let values: BTreeMap<_, _> = c
            .as_std()
            .get_envs()
            .map(|(k, v)| (k.to_str().unwrap(), v.unwrap().to_str().unwrap()))
            .collect();
        for (name, value) in group.environment(Member::Agent) {
            assert_eq!(values[name], value);
            assert!(args.windows(2).any(|p| p == ["--env-from", name]));
            assert!(!args.contains(&value.as_str()));
        }
    }
}
