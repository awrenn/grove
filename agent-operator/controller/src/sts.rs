//! Workload token exchange behind the existing OpenShell provider channels.
//! A member cannot exchange another member's credentials, even in the same run.
mod keys;
use crate::{resources::hash, App};
use anyhow::{ensure, Context, Result};
use axum::{
    extract::{Path, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use kube::ResourceExt;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::BTreeSet, sync::Arc};
use uuid::Uuid;

const GLOBAL: &str = "federation";
const IDENTITY_TYPE: &str = "grove-identity+jwt";
const IDENTITY_TTL: i64 = 600;
const EXTERNAL_TTL: i64 = 300;

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Grant {
    agent_uid: String,
    member: Member,
    audience: String,
    scopes: BTreeSet<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Member {
    Agent,
    Tools,
}
impl Member {
    fn name(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Tools => "tools",
        }
    }
}

pub struct Issuer {
    base: String,
    grants: Vec<Grant>,
}

fn valid_scope(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".:_/-".contains(&b))
}

impl Issuer {
    pub fn load(db: &Connection) -> Result<Option<Arc<Self>>> {
        let policy = std::env::var("GROVE_FEDERATION_GRANTS").unwrap_or_else(|_| "[]".into());
        let Some(local) = std::env::var("GROVE_ISSUER").ok() else {
            ensure!(
                serde_json::from_str::<Vec<Grant>>(&policy)?.is_empty(),
                "federation requires discovery"
            );
            return Ok(None);
        };
        let base = std::env::var("GROVE_FEDERATION_BASE").unwrap_or(local);
        Ok(Some(Arc::new(Self::new(db, base, &policy)?)))
    }
    pub(crate) fn new(db: &Connection, base: String, policy: &str) -> Result<Self> {
        let uri = base.parse::<axum::http::Uri>()?;
        ensure!(
            uri.scheme_str() == Some("https")
                && uri.host().is_some()
                && !base.ends_with('/')
                && !base.contains(['@', '?', '#'])
                && uri.path() == "/",
            "invalid federation base URL"
        );
        let grants: Vec<Grant> = serde_json::from_str(policy)?;
        for g in &grants {
            ensure!(
                Uuid::parse_str(&g.agent_uid)
                    .is_ok_and(|id| !id.is_nil() && id.to_string() == g.agent_uid)
                    && !g.audience.is_empty()
                    && g.audience.len() <= 512
                    && g.audience
                        .bytes()
                        .all(|b| b.is_ascii_graphic() && b != b'*')
                    && !g.scopes.is_empty()
                    && g.scopes.len() <= 64
                    && g.scopes.iter().all(|s| valid_scope(s)),
                "invalid federation grant"
            );
        }
        db.execute_batch("
      CREATE TABLE IF NOT EXISTS sts_principals(agent TEXT PRIMARY KEY,name TEXT NOT NULL);
      CREATE TABLE IF NOT EXISTS sts_keys(owner TEXT NOT NULL,kid TEXT PRIMARY KEY,secret BLOB,public BLOB NOT NULL,jwk TEXT NOT NULL,until INTEGER);
      CREATE UNIQUE INDEX IF NOT EXISTS sts_current ON sts_keys(owner) WHERE until IS NULL;
      CREATE TABLE IF NOT EXISTS sts_key_events(at INTEGER DEFAULT(unixepoch()),actor TEXT,owner TEXT,active TEXT,revoked TEXT);
      CREATE TABLE IF NOT EXISTS sts_events(at INTEGER DEFAULT(unixepoch()),agent TEXT,run TEXT,revision TEXT,member TEXT,audience TEXT,scope TEXT,result TEXT,jti TEXT);
    ")?;
        keys::provision(db, GLOBAL)?;
        Ok(Self { base, grants })
    }
    pub fn register(&self, db: &Connection, agent: &crate::resources::Agent) -> Result<()> {
        let uid = agent.id();
        let name = agent.name_any();
        let tx = db.unchecked_transaction()?;
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO sts_principals(agent,name) VALUES(?,?)",
            params![uid, name],
        )?;
        if inserted == 1 {
            keys::provision(&tx, &uid)?;
        } else {
            ensure!(
                tx.prepare("SELECT 1 FROM sts_principals WHERE agent=? AND name=?")?
                    .exists(params![uid, name])?,
                "principal mismatch"
            );
        }
        tx.commit()?;
        Ok(())
    }
    pub fn retire(&self, db: &Connection, uid: &str) -> Result<()> {
        let tx = db.unchecked_transaction()?;
        tx.execute("DELETE FROM sts_principals WHERE agent=?", [uid])?;
        tx.execute("DELETE FROM sts_keys WHERE owner=?", [uid])?;
        tx.commit()?;
        Ok(())
    }
    fn url(&self, owner: &str) -> String {
        if owner == GLOBAL {
            format!("{}/federation", self.base)
        } else {
            format!("{}/identities/{owner}", self.base)
        }
    }
    fn identity(&self, db: &Connection, source: &Source, now: i64) -> Result<String> {
        let claims = source.claims(
            self.url(&source.agent_uid),
            self.url(GLOBAL),
            now,
            IDENTITY_TTL,
        );
        keys::sign(db, &source.agent_uid, IDENTITY_TYPE, &json!(claims))
    }
    fn exchange(
        &self,
        db: &Connection,
        source: &Source,
        request: Exchange,
        now: i64,
    ) -> Result<Value> {
        let Exchange {
            audience,
            scope,
            subject_token,
        } = request;
        ensure!(
            scope.len() <= 4096 && audience.len() <= 512,
            "oversized request"
        );
        let granted = (|| -> Result<Value> {
            let jwt = match subject_token {
                Some(jwt) => jwt,
                None => self.identity(db, source, now)?,
            };
            let proof = keys::verify(db, &source.agent_uid, &jwt)?;
            ensure!(
                proof.iss == self.url(&source.agent_uid)
                    && proof.aud == self.url(GLOBAL)
                    && proof.source == *source
                    && proof.sub == source.subject()
                    && proof.iat <= now
                    && proof.exp > now
                    && proof.iat.checked_add(IDENTITY_TTL) == Some(proof.exp),
                "invalid source"
            );
            let requested = scope.split(' ').collect::<BTreeSet<_>>();
            ensure!(
                requested.iter().all(|s| valid_scope(s))
                    && self.grants.iter().any(|g| g.agent_uid == source.agent_uid
                        && g.member == source.member
                        && g.audience == audience
                        && requested.iter().all(|s| g.scopes.contains(*s))),
                "not granted"
            );
            let claims = source.claims(self.url(GLOBAL), audience.clone(), now, EXTERNAL_TTL);
            let mut body = json!(claims);
            body["scope"] = json!(scope);
            let token = keys::sign(db, GLOBAL, "grove-federation+jwt", &body)?;
            Ok(
                json!({"access_token":token,"token_type":"Bearer","expires_in":EXTERNAL_TTL,"scope":scope,"jti":claims.jti}),
            )
        })();
        let jti = granted.as_ref().ok().and_then(|v| v["jti"].as_str());
        db.execute("INSERT INTO sts_events(agent,run,revision,member,audience,scope,result,jti) VALUES(?,?,?,?,?,?,?,?)",
       params![source.agent_uid,source.run_uid,source.revision_uid,source.member.name(),audience,scope,if granted.is_ok(){"issued"}else{"denied"},jti])?;
        granted
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Source {
    agent_uid: String,
    run_uid: String,
    revision_uid: String,
    member: Member,
}
#[derive(Serialize, Deserialize)]
struct Claims {
    iss: String,
    sub: String,
    aud: String,
    iat: i64,
    exp: i64,
    jti: String,
    #[serde(flatten)]
    source: Source,
}
impl Source {
    fn subject(&self) -> String {
        format!("agent:{}", self.agent_uid)
    }
    fn claims(&self, iss: String, aud: String, iat: i64, ttl: i64) -> Claims {
        Claims {
            iss,
            sub: self.subject(),
            aud,
            iat,
            exp: iat + ttl,
            jti: Uuid::new_v4().to_string(),
            source: self.clone(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Exchange {
    audience: String,
    scope: String,
    subject_token: Option<String>,
}

fn authenticate(
    db: &Connection,
    member: Member,
    token: &str,
    run: &str,
) -> Result<(String, String)> {
    let (prefix, column) = match member {
        Member::Agent => ("rt1.", "s.digest"),
        Member::Tools => ("op1.", "t.digest"),
    };
    ensure!(
        token.starts_with(prefix) && token.len() == 68,
        "provider required"
    );
    let sql = format!(
        "SELECT r.agent,t.grant_hash FROM runs r JOIN runtime t ON r.uid=t.run
    JOIN runtime_sessions s ON s.run=r.uid JOIN workloads w ON w.run=r.uid
    WHERE r.uid=? AND {column}=? AND r.phase='running' AND t.expires>unixepoch()
    AND s.claimed=1 AND w.lost=0 AND w.sandbox IS NOT NULL AND w.process IS NOT NULL"
    );
    Ok(db.query_row(&sql, params![run, hash(token)], |row| {
        Ok((row.get(0)?, row.get(1)?))
    })?)
}

async fn handle(app: &App, member: Member, token: &str, mut request: Value) -> Result<Value> {
    let issuer = app.sts.as_ref().context("no identity issuer")?;
    let obj = request.as_object_mut().context("request")?;
    let run = obj.remove("run").context("run")?;
    let run = run.as_str().context("run")?;
    let action = obj
        .remove(match member {
            Member::Agent => "op",
            Member::Tools => "action",
        })
        .context("action")?;
    let (uid, name) = {
        let store = app.db.lock().await;
        let db = store.connection();
        let uid = authenticate(db, member, token, run)?.0;
        let name: String = db.query_row(
            "SELECT name FROM sts_principals WHERE agent=?",
            [&uid],
            |r| r.get(0),
        )?;
        (uid, name)
    };
    let mut agent = app.agents.get(&name).await?;
    ensure!(
        agent.id() == uid && !agent.spec.suspended && agent.metadata.deletion_timestamp.is_none(),
        "inactive principal"
    );
    let store = app.db.lock().await;
    let db = store.connection();
    let (live, grant) = authenticate(db, member, token, run)?;
    let revision = crate::revision::for_run(db, run)?.context("missing provenance")?;
    revision.apply(&mut agent)?;
    ensure!(
        live == uid && grant == agent.fingerprint(),
        "withdrawn authorization"
    );
    let source = Source {
        agent_uid: uid,
        run_uid: run.into(),
        revision_uid: revision.uid().context("revision uid")?,
        member,
    };
    let now = crate::reconcile::now();
    match action.as_str() {
        Some("identity") if obj.is_empty() => {
            Ok(json!({"subject_token":issuer.identity(db,&source,now)?,"expires_in":IDENTITY_TTL}))
        }
        Some("exchange") => issuer.exchange(db, &source, serde_json::from_value(request)?, now),
        _ => anyhow::bail!("invalid token request"),
    }
}

pub async fn launch(app: &App, token: &str, initial: &Value) -> Result<Value> {
    handle(
        app,
        Member::Agent,
        token,
        json!({"op":"identity","run":initial["run"]}),
    )
    .await
}

pub async fn endpoint(app: &App, member: Member, token: &str, body: Value) -> Response {
    let mut res = match handle(app, member, token, body).await {
        Ok(reply) => Json(reply).into_response(),
        Err(_) => StatusCode::FORBIDDEN.into_response(),
    };
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    res
}

pub fn manage(
    db: &Connection,
    actor: &str,
    owner: &str,
    action: &str,
    request: &Value,
) -> Result<Value> {
    let revoke = match action {
        "rotate-federation-key" | "rotate-identity-key" => None,
        "revoke-federation-key" | "revoke-identity-key" => {
            Some(request["kid"].as_str().context("kid")?)
        }
        _ => anyhow::bail!("invalid action"),
    };
    keys::rotate(db, owner, revoke, actor)
}

async fn discovery(app: App, owner: &str, metadata: bool) -> Result<Response, StatusCode> {
    let issuer = app.sts.as_ref().ok_or(StatusCode::NOT_FOUND)?;
    let db = app.db.lock().await;
    let keys = keys::public(db.connection(), owner).map_err(|_| StatusCode::NOT_FOUND)?;
    let url = issuer.url(owner);
    let body = if metadata {
        json!({"issuer":url,"jwks_uri":format!("{url}/jwks"),"id_token_signing_alg_values_supported":["ES256"]})
    } else {
        keys
    };
    Ok(([(header::CACHE_CONTROL, "public, max-age=30")], Json(body)).into_response())
}

pub fn routes(app: App) -> Router {
    Router::new()
        .route(
            "/federation/.well-known/openid-configuration",
            get(|State(app): State<App>| async move { discovery(app, GLOBAL, true).await }),
        )
        .route(
            "/federation/jwks",
            get(|State(app): State<App>| async move { discovery(app, GLOBAL, false).await }),
        )
        .route(
            "/identities/{uid}/.well-known/openid-configuration",
            get(
                |State(app): State<App>, Path(uid): Path<String>| async move {
                    Uuid::parse_str(&uid).map_err(|_| StatusCode::NOT_FOUND)?;
                    discovery(app, &uid, true).await
                },
            ),
        )
        .route(
            "/identities/{uid}/jwks",
            get(
                |State(app): State<App>, Path(uid): Path<String>| async move {
                    Uuid::parse_str(&uid).map_err(|_| StatusCode::NOT_FOUND)?;
                    discovery(app, &uid, false).await
                },
            ),
        )
        .with_state(app)
}

#[cfg(test)]
mod tests;
