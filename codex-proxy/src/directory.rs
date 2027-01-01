//! Watch loss invalidates the affected snapshot.
use crate::policy::{Directory, Registration, User};
use anyhow::{Context, Result};
use futures_util::StreamExt;
use kube::{
    api::{ApiResource, DynamicObject, GroupVersionKind},
    runtime::watcher::{self, Event},
    Api, Client, Config, ResourceExt,
};
use std::{collections::BTreeMap, path::Path, time::Duration};
use tokio::sync::watch;

type Objects = BTreeMap<String, DynamicObject>;
type Snapshot = watch::Receiver<Option<Objects>>;

fn subscribe(client: Client, kind: &'static str, plural: &str, agent: Option<&str>) -> Snapshot {
    let resource = ApiResource::from_gvk_with_plural(
        &GroupVersionKind::gvk(
            if kind == "ConfigMap" {
                ""
            } else if kind == "CodexAccess" {
                "codex-proxy.grove"
            } else {
                "agents.grove"
            },
            if kind == "ConfigMap" {
                "v1"
            } else {
                "v1alpha1"
            },
            kind,
        ),
        plural,
    );
    let api = Api::<DynamicObject>::namespaced_with(
        client.clone(),
        client.default_namespace(),
        &resource,
    );
    let mut config = watcher::Config::default().timeout(60);
    if let Some(uid) = agent {
        config = config.fields(&format!("metadata.name={uid}"));
    }
    let (tx, rx) = watch::channel(None::<Objects>);
    tokio::spawn(async move {
        loop {
            let stream = watcher::watcher(api.clone(), config.clone());
            tokio::pin!(stream);
            loop {
                let event = tokio::select! {
                    _=tx.closed()=>return,
                    result=stream.next()=>result,
                };
                let Some(Ok(event)) = event else { break };
                tx.send_modify(|snapshot| match event {
                    Event::Restarted(items) => {
                        *snapshot = Some(
                            items
                                .into_iter()
                                .filter(|v| v.metadata.deletion_timestamp.is_none())
                                .map(|v| (v.name_any(), v))
                                .collect(),
                        )
                    }
                    Event::Applied(v) if v.metadata.deletion_timestamp.is_none() => {
                        if let Some(map) = snapshot {
                            map.insert(v.name_any(), v);
                        }
                    }
                    Event::Deleted(v) | Event::Applied(v) => {
                        if let Some(map) = snapshot {
                            map.remove(&v.name_any());
                        }
                    }
                });
            }
            tx.send_replace(None);
            eprintln!("{kind} watch unavailable, rebuilding directory");
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    });
    rx
}

use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use ring::signature::{UnparsedPublicKey, ED25519};
use serde_json::{json, Value};
use std::collections::HashMap;
const ROLE: &str = "codex-proxy.grove/participant";
pub struct Source {
    access: Snapshot,
    bindings: Snapshot,
    groups: Snapshot,
    accounts: Snapshot,
    trust: Snapshot,
    service: String,
    labels: BTreeMap<String, String>,
}
impl Source {
    pub fn in_cluster(agent: &str) -> Result<Self> {
        let client = Client::try_from(Config::incluster()?)?;
        Ok(Self {
            access: subscribe(client.clone(), "CodexAccess", "codexaccesses", Some(agent)),
            bindings: subscribe(
                client.clone(),
                "GroveRoleBinding",
                "groverolebindings",
                None,
            ),
            trust: subscribe(client.clone(), "AgentTrust", "agenttrusts", Some(agent)),
            accounts: subscribe(
                client.clone(),
                "ConfigMap",
                "configmaps",
                Some("grove-account-revisions"),
            ),
            groups: subscribe(client, "GroveGroup", "grovegroups", None),
            service: std::env::var("GROVE_COMPANION")?,
            labels: serde_json::from_str(&std::env::var("GROVE_AGENT_LABELS")?)?,
        })
    }
    // Subscribe before checking so changes during upstream connection setup
    // are covered. Coalesce notifications before rebuilding the directory.
    pub async fn revoked(&self, store: &Path, agent: &str, user: &User) {
        let mut access = self.access.clone();
        let mut bindings = self.bindings.clone();
        let mut groups = self.groups.clone();
        let mut trust = self.trust.clone();
        let mut accounts = self.accounts.clone();
        loop {
            access.mark_unchanged();
            bindings.mark_unchanged();
            groups.mark_unchanged();
            accounts.mark_unchanged();
            trust.mark_unchanged();
            if !self.read(store, agent).is_ok_and(|d| d.allows(user)) {
                return;
            }
            tokio::select! {
                _ = access.changed() => {},
                _ = bindings.changed() => {},
                _ = groups.changed() => {},
                _ = accounts.changed() => {},
                _ = trust.changed() => {},
            }
        }
    }

    pub fn read(&self, store: &Path, agent: &str) -> Result<Directory> {
        self.access.has_changed()?;
        self.bindings.has_changed()?;
        self.groups.has_changed()?;
        self.accounts.has_changed()?;
        self.trust.has_changed()?;
        let access = self.access.borrow();
        let record = access
            .as_ref()
            .and_then(|v| v.get(agent))
            .context("registration unavailable")?;
        let registration: Registration = serde_json::from_value(record.data["spec"].clone())?;
        let mut revisions = HashMap::new();
        for (name, b) in self
            .bindings
            .borrow()
            .as_ref()
            .context("grants unavailable")?
        {
            let spec = &b.data["spec"];
            if spec["role"] == ROLE
                && spec["selector"]["matchLabels"]
                    .as_object()
                    .is_some_and(|m| {
                        m.iter()
                            .all(|(k, v)| self.labels.get(k).is_some_and(|l| v == l))
                    })
            {
                revisions.insert(
                    name.clone(),
                    b.resource_version().context("unversioned grant")?,
                );
            }
        }
        let mut dir = Directory::new(agent, revisions, &std::fs::read(store.join("signing.key"))?)?
            .restrict(&registration)?;
        for (name, g) in self
            .groups
            .borrow()
            .as_ref()
            .context("groups unavailable")?
        {
            dir.groups.insert(
                name.clone(),
                g.resource_version().context("unversioned group")?,
            );
        }
        let revisions = self.accounts.borrow();
        let map = revisions
            .as_ref()
            .and_then(|m| m.get("grove-account-revisions"))
            .context("missing account revisions")?;
        dir.accounts = serde_json::from_str(
            map.data["data"]["revisions"]
                .as_str()
                .context("uninitialized account revisions")?,
        )?;
        let trust = self.trust.borrow();
        let obj = trust
            .as_ref()
            .and_then(|m| m.get(agent))
            .context("missing AgentTrust")?;
        let spec = &obj.data["spec"];
        anyhow::ensure!(
            obj.name_any() == agent
                && obj.metadata.deletion_timestamp.is_none()
                && obj
                    .owner_references()
                    .iter()
                    .any(|o| o.controller == Some(true)
                        && o.kind == "Agent"
                        && o.api_version == "agents.grove/v1alpha1"
                        && o.uid == agent)
                && spec["agentUID"] == agent
                && spec["keys"].is_array()
                && spec["revoked"].is_object(),
            "invalid AgentTrust"
        );
        dir.jwks = spec.clone();
        Ok(dir)
    }
    pub fn authenticate(&self, dir: &Directory, token: &str) -> Option<User> {
        if token.len() > 16384 {
            return None;
        }
        let (input, sig) = token.rsplit_once('.')?;
        let (h, c) = input.split_once('.')?;
        let header: Value = serde_json::from_slice(&B64.decode(h).ok()?).ok()?;
        let kid = header["kid"].as_str()?;
        let jwk = dir.jwks["keys"]
            .as_array()?
            .iter()
            .find(|k| k["kid"] == kid)?;
        if jwk["alg"] != "EdDSA" || jwk["crv"] != "Ed25519" || jwk["kty"] != "OKP" {
            return None;
        }
        let public = B64.decode(jwk["x"].as_str()?).ok()?;
        UnparsedPublicKey::new(&ED25519, public)
            .verify(input.as_bytes(), &B64.decode(sig).ok()?)
            .ok()?;
        let claims: Value = serde_json::from_slice(&B64.decode(c).ok()?).ok()?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs();
        if jwk["use"] != "sig" || (!jwk["expiresAt"].is_null() && jwk["expiresAt"].as_u64()? <= now)
        {
            return None;
        }
        let iat = claims["iat"].as_u64()?;
        let exp = claims["exp"].as_u64()?;
        let grant = &claims["grant"];
        if header != json!({"alg":"EdDSA","typ":"grove-agent+jwt","kid":kid})
            || claims["iss"] != "grove"
            || claims["aud"] != "grove-agent"
            || claims["agent_uid"] != dir.agent
            || claims["service"] != self.service
            || grant["role"] != ROLE
            || iat > now + 5
            || exp <= now
            || exp <= iat
            || exp - iat > 86400
        {
            return None;
        }
        let id = claims["sub"].as_str()?.strip_prefix("human:")?;
        let provider = &grant["metadata"]["provider"];
        if id.is_empty()
            || id.len() > 64
            || !id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-._".contains(&b))
            || !provider.is_object()
        {
            return None;
        }
        let group = &grant["group"];
        let user = User {
            kid: kid.into(),
            jti: claims["jti"].as_str()?.into(),
            id: id.into(),
            account_revision: grant["accountRevision"].as_u64()?,
            binding: grant["binding"].as_str()?.into(),
            revision: grant["revision"].as_str()?.into(),
            provider: provider.clone(),
            group: if group.is_null() {
                None
            } else {
                Some((
                    group["name"].as_str()?.into(),
                    group["revision"].as_str()?.into(),
                ))
            },
        };
        dir.allows(&user).then_some(user)
    }
}

#[cfg(test)]
type Updates = watch::Sender<Option<Objects>>;
#[cfg(test)]
pub fn register_test_user(
    store: &Path,
    agent: &str,
    user: &str,
    seed: [u8; 32],
) -> Result<(Source, Updates, Updates, Updates, Updates, Updates, String)> {
    use ring::signature::{Ed25519KeyPair, KeyPair};
    let key = Ed25519KeyPair::from_seed_unchecked(&seed).unwrap();
    let issuer = Ed25519KeyPair::from_seed_unchecked(&[88; 32]).unwrap();
    std::fs::write(store.join("signing.key"), seed)?;
    let public = base64::engine::general_purpose::STANDARD.encode(key.public_key());
    let (a, access) = watch::channel(Some(serde_json::from_value(
        json!({(agent):{"metadata":{"name":agent},"spec":{"agent":agent,"publicKey":public}}}),
    )?));
    let (b, bindings) = watch::channel(Some(serde_json::from_value(
        json!({(user):{"metadata":{"name":user,"resourceVersion":"5"},"spec":{"role":ROLE,"selector":{"matchLabels":{"team":"dev"}}}}}),
    )?));
    let kid = "test";
    let (trust_tx, trust) = watch::channel(Some(serde_json::from_value(json!({(agent):{
        "metadata":{"name":agent,"ownerReferences":[{"controller":true,"apiVersion":"agents.grove/v1alpha1","kind":"Agent","name":"test","uid":agent}]},
        "spec":{"agentUID":agent,"keys":[{"kid":kid,"use":"sig","alg":"EdDSA","kty":"OKP","crv":"Ed25519","x":B64.encode(issuer.public_key())}],"revoked":{}}
    }}))?));
    let (r, accounts) = watch::channel(Some(serde_json::from_value(
        json!({"grove-account-revisions":{"metadata":{"name":"grove-account-revisions"},"data":{"revisions":"{}"}}}),
    )?));
    let (g, groups) = watch::channel(Some(BTreeMap::new()));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let body = json!({"iss":"grove","aud":"grove-agent","agent_uid":agent,"service":"multiplayer","jti":"id","iat":now,"exp":now+86400,"sub":format!("human:{user}"),"grant":{"accountRevision":0,"role":ROLE,"binding":user,"revision":"5","metadata":{"provider":{"host":"inference.example.invalid","model":"shared-test"}}}});
    let input = format!(
        "{}.{}",
        B64.encode(json!({"alg":"EdDSA","typ":"grove-agent+jwt","kid":kid}).to_string()),
        B64.encode(body.to_string())
    );
    let token = format!("{input}.{}", B64.encode(issuer.sign(input.as_bytes())));
    Ok((
        Source {
            access,
            bindings,
            groups,
            accounts,
            trust,
            service: "multiplayer".into(),
            labels: BTreeMap::from([("team".into(), "dev".into())]),
        },
        a,
        b,
        g,
        r,
        trust_tx,
        token,
    ))
}
#[tokio::test]
async fn idle_stream_checks_current_access_and_fails_closed_on_watch_loss() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (source, access, bindings, _groups, accounts, _trust, token) =
        register_test_user(dir.path(), "target", "alice", [4; 32])?;
    let user = source
        .authenticate(&source.read(dir.path(), "target")?, &token)
        .unwrap();
    let revoked = source.revoked(dir.path(), "target", &user);
    tokio::pin!(revoked);
    assert!(futures_util::poll!(&mut revoked).is_pending());
    accounts.send_modify(|m| {
        m.as_mut()
            .unwrap()
            .get_mut("grove-account-revisions")
            .unwrap()
            .data["data"]["revisions"] = json!(json!({"human:bob": 1}).to_string());
    });
    assert!(futures_util::poll!(&mut revoked).is_pending());
    let original = bindings.borrow().clone();
    bindings.send_modify(|m| {
        m.as_mut().unwrap().remove("alice");
    });
    assert!(futures_util::poll!(&mut revoked).is_ready());
    // A connection completing setup after the same change is denied too.
    let late = source.revoked(dir.path(), "target", &user);
    tokio::pin!(late);
    assert!(futures_util::poll!(&mut late).is_ready());
    bindings.send_replace(original);
    let idle = source.revoked(dir.path(), "target", &user);
    tokio::pin!(idle);
    assert!(futures_util::poll!(&mut idle).is_pending());
    drop(access);
    assert!(futures_util::poll!(&mut idle).is_ready());
    Ok(())
}

#[test]
fn checks_live_binding_service_and_revocation() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut s, _a, b, _g, _r, _trust, t) =
        register_test_user(dir.path(), "target", "alice", [4; 32])?;
    let d = s.read(dir.path(), "target")?;
    assert!(s.authenticate(&d, &t).is_some());
    assert!(s.authenticate(&d, &format!("{t}bad")).is_none());
    s.service = "other".into();
    assert!(s.authenticate(&d, &t).is_none());
    s.service = "multiplayer".into();
    let mut revoked = s.read(dir.path(), "target")?;
    revoked.jwks["revoked"]["id"] = json!(true);
    assert!(s.authenticate(&revoked, &t).is_none());
    s.labels.clear();
    assert!(s.authenticate(&s.read(dir.path(), "target")?, &t).is_none());
    s.labels.insert("team".into(), "dev".into());
    b.send_modify(|m| {
        m.as_mut()
            .unwrap()
            .get_mut("alice")
            .unwrap()
            .metadata
            .resource_version = Some("6".into())
    });
    assert!(s.authenticate(&s.read(dir.path(), "target")?, &t).is_none());
    b.send_replace(None);
    assert!(s.read(dir.path(), "target").is_err());
    Ok(())
}

#[tokio::test]
async fn watches_namespaced_grants_and_invalidates_on_loss() -> Result<()> {
    use kube::client::Body;
    use tokio::time::timeout;
    let (tx, rx) = tokio::sync::oneshot::channel();
    let rx = std::sync::Arc::new(std::sync::Mutex::new(Some(rx)));
    let client = Client::new(
        tower::service_fn(move |req: http::Request<Body>| {
            let rx = rx.clone();
            async move {
                assert_eq!(
                    req.uri().path(),
                    "/apis/agents.grove/v1alpha1/namespaces/lab/groverolebindings"
                );
                let watch = req.uri().query().unwrap_or_default().contains("watch=true");
                let data = if watch {
                    let rx = rx.lock().unwrap().take().unwrap();
                    rx.await.unwrap()
                } else {
                    json!({"metadata":{"resourceVersion":"1"},"items":[{"metadata":{"name":"allow","resourceVersion":"1"}},{"metadata":{"name":"gone","deletionTimestamp":"2026-12-20T01:00:00Z"}}]}).to_string()
                };
                Ok::<_, std::convert::Infallible>(http::Response::new(Body::from(
                    data.into_bytes(),
                )))
            }
        }),
        "lab",
    );
    let mut grants = subscribe(client, "GroveRoleBinding", "groverolebindings", None);
    timeout(Duration::from_secs(3), grants.changed()).await??;
    {
        let state = grants.borrow();
        let items = state.as_ref().unwrap();
        assert!(items.contains_key("allow"));
        assert!(!items.contains_key("gone"));
    }
    tx.send("invalid watch response".to_owned()).unwrap();
    timeout(Duration::from_secs(3), grants.changed()).await??;
    assert!(grants.borrow().is_none());
    Ok(())
}

#[tokio::test]
async fn trust_loss_or_wrong_owner_closes_access() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (source, _a, _b, _g, _r, trust, token) =
        register_test_user(dir.path(), "target", "alice", [4; 32])?;
    let read = || source.read(dir.path(), "target");
    let user = source.authenticate(&read()?, &token).unwrap();
    let idle = source.revoked(dir.path(), "target", &user);
    tokio::pin!(idle);
    assert!(futures_util::poll!(&mut idle).is_pending());
    let original = trust.send_replace(None);
    assert!(futures_util::poll!(&mut idle).is_ready());
    assert!(read().is_err());
    trust.send_replace(original);
    trust.send_modify(|s| {
        s.as_mut()
            .unwrap()
            .get_mut("target")
            .unwrap()
            .metadata
            .owner_references
            .as_mut()
            .unwrap()[0]
            .uid = "other".into()
    });
    assert!(read().is_err());
    Ok(())
}
