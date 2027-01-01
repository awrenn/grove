use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use codex_proxy::{billing, decide, Action, Decision};
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde::Deserialize;
use serde_json::{json, Value};

use std::collections::HashMap;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct User {
    pub kid: String,
    pub jti: String,
    pub id: String,
    pub account_revision: u64,
    pub binding: String,
    pub revision: String,
    pub group: Option<(String, String)>,
    pub provider: Value,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Registration {
    pub agent: String,
    pub public_key: String,
}
pub struct Directory {
    pub jwks: Value,
    pub grants: HashMap<String, String>,
    pub accounts: HashMap<String, u64>,
    pub groups: HashMap<String, String>,
    pub agent: String,
    key: Ed25519KeyPair,
}
impl Directory {
    pub fn new(agent: &str, grants: HashMap<String, String>, secret: &[u8]) -> Result<Self> {
        Ok(Self {
            agent: agent.into(),
            #[cfg(not(test))]
            jwks: Value::Null,
            #[cfg(test)]
            jwks: json!({"keys":[{"kid":"test"}],"revoked":{}}),
            grants,
            groups: HashMap::new(),
            accounts: HashMap::new(),
            key: Ed25519KeyPair::from_seed_unchecked(secret)
                .map_err(|_| anyhow::anyhow!("invalid signing seed"))?,
        })
    }
    pub fn restrict(self, record: &Registration) -> Result<Self> {
        ensure!(record.agent == self.agent, "registration for another agent");
        ensure!(
            base64::engine::general_purpose::STANDARD.encode(self.key.public_key())
                == record.public_key,
            "signing key mismatch"
        );
        Ok(self)
    }
    pub fn allows(&self, user: &User) -> bool {
        self.jwks["keys"]
            .as_array()
            .is_some_and(|keys| keys.iter().any(|key| key["kid"] == user.kid))
            && self.jwks["revoked"].get(&user.jti).is_none()
            && self
                .accounts
                .get(&format!("human:{}", user.id))
                .copied()
                .unwrap_or_default()
                == user.account_revision
            && self.grants.get(&user.binding) == Some(&user.revision)
            && user
                .group
                .as_ref()
                .is_none_or(|(g, v)| self.groups.get(g) == Some(v))
    }
    fn grant(&self, user: &User, thread: &str) -> Result<String> {
        let body = serde_json::to_vec(&json!({"agent":self.agent,"user":user.id,"thread":thread,
            "provider":user.provider,"nonce":Uuid::new_v4().to_string()}))?;
        Ok(format!(
            "{}.{}",
            B64.encode(&body),
            B64.encode(self.key.sign(&body))
        ))
    }
}

struct Turn {
    owner: String,
    connection: Uuid,
    request: Value,
    id: Option<String>,
    grant: String,
}
#[derive(Default)]
pub struct Turns(HashMap<String, Turn>);

fn only(params: &Value, fields: &[&str]) -> Value {
    let mut out = json!({});
    for &key in fields {
        if !params[key].is_null() {
            out[key] = params[key].clone();
        }
    }
    out
}
fn attributed(input: &Value, actor: &str) -> Result<Value> {
    let mut items = input.as_array().context("missing input")?.clone();
    ensure!(
        !items.is_empty()
            && items
                .iter()
                .all(|v| v["type"] == "text" && v["text"].is_string()),
        "text input required"
    );
    // A separate text item preserves the native UTF-8 offsets of text elements.
    items.insert(
        0,
        json!({"type":"text","text":format!("[Multiplayer teammate: {actor}]\n")}),
    );
    Ok(Value::Array(items))
}

impl Turns {
    pub fn request(
        &mut self,
        directory: &Directory,
        user: &User,
        conn: Uuid,
        msg: &Value,
    ) -> Result<Value> {
        let method = msg["method"].as_str().context("not a request")?;
        let id = &msg["id"];
        if method == "initialized" && id.is_null() {
            return Ok(json!({"method":"initialized"}));
        }
        ensure!(id.is_string() || id.is_i64(), "request id required");
        ensure!(
            !self
                .0
                .values()
                .any(|t| t.connection == conn && t.id.is_none() && t.request == *id),
            "pending id"
        );
        let p = &msg["params"];
        let thread = p["threadId"].as_str().unwrap_or("");
        let current = self.0.get(thread);
        let action = match method {
            "turn/start" => Action::Start,
            "turn/steer" => Action::Steer,
            "turn/interrupt" => Action::Interrupt,
            "initialize"
            | "thread/list"
            | "thread/loaded/list"
            | "thread/read"
            | "thread/turns/list"
            | "thread/items/list"
            | "model/list"
            | "getAuthStatus"
            | "account/read"
            | "config/read"
            | "configRequirements/read"
            | "thread/resume"
            | "mcpServerStatus/list"
            | "skills/list"
            | "experimentalFeature/list"
            | "app/list" => Action::Standard,
            "thread/unsubscribe" if current.is_none_or(|t| t.connection != conn) => {
                Action::Standard
            }
            "thread/start" => Action::Standard,
            _ => Action::Denied,
        };
        let expected = if method == "turn/steer" {
            &p["expectedTurnId"]
        } else {
            &p["turnId"]
        };
        let matching = current
            .and_then(|t| t.id.as_deref())
            .is_some_and(|id| Some(id) == expected.as_str());
        let decision = decide(
            directory.allows(user),
            action,
            current.is_some(),
            matching,
            current.is_some_and(|t| t.owner == user.id),
        );
        let params = match decision {
            Decision::Reject => bail!("not authorized or thread busy"),
            Decision::Forward => match method {
                "initialize" => {
                    let mut init = only(p, &["clientInfo", "capabilities"]);
                    init["capabilities"] =
                        only(&init["capabilities"], &["optOutNotificationMethods"]);
                    if let Some(list) =
                        init["capabilities"]["optOutNotificationMethods"].as_array_mut()
                    {
                        list.retain(|m| m != "turn/completed");
                    }
                    init["capabilities"]["experimentalApi"] = json!(true);
                    init
                }
                "thread/start" => only(p, &["ephemeral"]),
                "thread/resume" => {
                    ensure!(!thread.is_empty(), "thread required");
                    only(p, &["threadId", "excludeTurns", "initialTurnsPage"])
                }
                "thread/items/list" => only(
                    p,
                    &[
                        "threadId",
                        "turnId",
                        "cursor",
                        "limit",
                        "sortDirection",
                        "deferOutput",
                    ],
                ),
                "thread/turns/list" => only(
                    p,
                    &["threadId", "cursor", "limit", "sortDirection", "itemsView"],
                ),
                "thread/read" => only(p, &["threadId", "includeTurns"]),
                "turn/interrupt" => only(p, &["threadId", "turnId"]),
                "getAuthStatus" => json!({"includeToken":false,"refreshToken":false}),
                "account/read" => json!({"refreshToken":false}),
                "config/read" | "skills/list" => json!({}),
                _ => p.clone(),
            },
            Decision::Begin | Decision::Continue => {
                ensure!(!thread.is_empty() && thread.len() <= 128, "bad thread");
                let mut out = only(p, &["threadId", "clientUserMessageId"]);
                out["input"] = attributed(&p["input"], &user.id)?;
                let fresh = if decision == Decision::Begin {
                    out["model"] = json!("codex-shared");
                    directory.grant(user, thread)?
                } else {
                    out["expectedTurnId"] = expected.clone();
                    String::new()
                };
                let grant = billing(decision, current.map_or("", |t| &t.grant), &fresh).to_owned();
                out["responsesapiClientMetadata"] = json!({"codex_proxy_identity":grant});
                if decision == Decision::Begin {
                    self.0.insert(
                        thread.into(),
                        Turn {
                            owner: user.id.clone(),
                            connection: conn,
                            request: id.clone(),
                            id: None,
                            grant,
                        },
                    );
                }
                eprintln!("actor={} method={} thread={:?}", user.id, method, thread);
                out
            }
        };
        Ok(json!({"method":method,"id":id,"params":params}))
    }

    pub fn observe(&mut self, conn: Uuid, msg: &Value) {
        if msg["method"] == "turn/completed" {
            let p = &msg["params"];
            if let (Some(thread), Some(id)) = (p["threadId"].as_str(), p["turn"]["id"].as_str()) {
                if self
                    .0
                    .get(thread)
                    .is_some_and(|t| t.id.as_deref() == Some(id))
                {
                    self.0.remove(thread);
                }
            }
        } else if msg.get("method").is_none() && msg.get("id").is_some() {
            self.0.retain(|_, t| {
                if t.connection == conn && t.id.is_none() && t.request == msg["id"] {
                    t.id = msg["result"]["turn"]["id"].as_str().map(String::from);
                    return t.id.is_some();
                }
                true
            });
        }
    }
    pub fn owns(&self, conn: Uuid) -> bool {
        self.0.values().any(|t| t.connection == conn)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn grants() -> HashMap<String, String> {
        HashMap::from([("alice".into(), "1".into()), ("bob".into(), "1".into())])
    }
    fn user(id: &str) -> User {
        User {
            kid: "test".into(),
            jti: "id".into(),
            id: id.into(),
            account_revision: 0,
            binding: id.into(),
            revision: "1".into(),
            group: None,
            provider: json!({"host":"mock.invalid","model":"test"}),
        }
    }
    #[test]
    #[ignore = "requires the OpenShell inference router source and Python"]
    fn router_accepts_native_turn_grant() -> Result<()> {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let alice = user("alice");
        let dir = Directory::new("00000000-0000-0000-0000-000000000001", grants(), &[3; 32])?;
        let msg = json!({"method":"turn/start","id":5,"params":{"threadId":"thread",
            "input":[{"type":"text","text":"Hello"}]}});
        let mut turns = Turns::default();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let bob = user("bob");
        let first = turns.request(&dir, &alice, a, &msg)?;
        turns.observe(a, &json!({"id":5,"result":{"turn":{"id":"one"}}}));
        let steer = json!({"id":6,"method":"turn/steer","params":{
            "threadId":"thread","expectedTurnId":"one","input":msg["params"]["input"]
        }});
        let steered = turns.request(&dir, &bob, b, &steer)?;
        turns.observe(
            a,
            &json!({"method":"turn/completed","params":{
                "threadId":"thread","turn":{"id":"one"}
            }}),
        );
        let second = turns.request(&dir, &bob, b, &msg)?;
        let sequence = json!([first["params"], steered["params"], second["params"]]);
        let mut child = Command::new("python3")
            .current_dir(std::env::var("CODEX_ROUTER_SOURCE")?)
            .args([
                "-B",
                "-c",
                r#"
import base64, json, sys, router, inference, os
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
from cryptography.hazmat.primitives.serialization import Encoding, PublicFormat
first, steer, second = json.load(sys.stdin)
public = Ed25519PrivateKey.from_private_bytes(bytes([3])*32).public_key()
uid = "00000000-0000-0000-0000-000000000001"
users = ["alice", "bob"]
agent = {"publicKey": base64.b64encode(public.public_bytes(Encoding.Raw, PublicFormat.Raw)).decode(),
         "users": users}
os.environ[inference.CONFIG] = json.dumps({
    "agents": {uid: agent},
    "users": {name: {"host": "mock.invalid", "model": "test"} for name in users},
})
tokens = {"alice": "openshell:resolve:env:v7_CODEX_INFERENCE_ALICE",
          "bob": "openshell:resolve:env:v7_CODEX_INFERENCE_BOB"}
for name, token in tokens.items():
    os.environ[inference.credential(name)] = token
router.DIRECTORY = router.load_directory()
assert steer["responsesapiClientMetadata"] == first["responsesapiClientMetadata"]
for start, continuation, turn, owner in [(first, steer, "one", "alice"),
                                          (second, second, "two", "bob")]:
    for params, via_header in [(start, False), (continuation, True)]:
        meta = dict(params["responsesapiClientMetadata"], thread_id=params["threadId"], turn_id=turn)
        metadata = {"x-codex-turn-metadata": json.dumps(meta)}
        request = {"model": start["model"]}
        if not via_header:
            request["client_metadata"] = metadata
        selected = router.inference_user(request, metadata if via_header else {})
        assert selected == ("mock.invalid", tokens[owner])
        assert request == {"model": "test"}
"#,
            ])
            .stdin(Stdio::piped())
            .spawn()?;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(sequence.to_string().as_bytes())?;
        ensure!(child.wait()?.success(), "router rejected signed turn");
        Ok(())
    }

    #[test]
    fn intersection_of_login_and_provider_access() -> Result<()> {
        let directory = || Directory::new("agent", grants(), &[3; 32]);
        let mut record = Registration {
            agent: "agent".into(),
            public_key: base64::engine::general_purpose::STANDARD
                .encode(directory()?.key.public_key()),
        };
        let mut allowed = directory()?.restrict(&record)?;
        allowed.grants.remove("bob");
        assert!(allowed.allows(&user("alice")));
        assert!(!allowed.allows(&user("bob")));

        let start = json!({"id":1,"method":"thread/start","params":{}});
        let mut turns = Turns::default();
        assert!(turns
            .request(&allowed, &user("alice"), Uuid::new_v4(), &start)
            .is_ok());
        let auth = json!({"id":10,"method":"getAuthStatus","params":{"includeToken":true,"refreshToken":true}});
        let sanitized = turns.request(&allowed, &user("alice"), Uuid::new_v4(), &auth)?;
        assert_eq!(
            sanitized["params"],
            json!({"includeToken":false,"refreshToken":false})
        );
        let history = json!({"id":3,"method":"thread/turns/list","params":{"threadId":"session","cursor":"c","limit":8,"sortDirection":"desc","cwd":"/tmp"}});
        let read = turns.request(&allowed, &user("alice"), Uuid::new_v4(), &history)?;
        assert_eq!(
            read["params"],
            json!({"threadId":"session","cursor":"c","limit":8,"sortDirection":"desc"})
        );
        let items = json!({"id":4,"method":"thread/items/list","params":{"threadId":"session","turnId":"t","limit":8,"deferOutput":true,"cwd":"/tmp"}});
        let page = turns.request(&allowed, &user("alice"), Uuid::new_v4(), &items)?;
        assert_eq!(
            page["params"],
            json!({"threadId":"session","turnId":"t","limit":8,"deferOutput":true})
        );
        let helper = json!({"id":5,"method":"thread/start","params":{"ephemeral":true,"model":"override","sandbox":"danger-full-access"}});
        let reply = turns.request(&allowed, &user("alice"), Uuid::new_v4(), &helper)?;
        assert_eq!(reply["params"], json!({"ephemeral":true}));
        for method in [
            "thread/list",
            "thread/start",
            "thread/turns/list",
            "thread/items/list",
        ] {
            let msg = json!({"id":2,"method":method,"params":{}});
            assert!(turns
                .request(&allowed, &user("bob"), Uuid::new_v4(), &msg)
                .is_err());
        }
        record.agent = "another".into();
        assert!(directory()?.restrict(&record).is_err());
        record.agent = "agent".into();
        record.public_key.clear();
        assert!(directory()?.restrict(&record).is_err());
        Ok(())
    }
    #[test]
    fn initiating_grant_survives_steering_and_spoof_attempts() {
        let alice = user("alice");
        let bob = user("bob");
        let dir = Directory::new("agent", grants(), &[3; 32]).unwrap();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let mut state = Turns::default();
        let mut msg = json!({"method":"turn/start","id":1,"params":{"threadId":"a","input":[{"type":"text","text":"Hi"}],
            "sandboxPolicy":{"type":"dangerFullAccess"},"model":"evil","responsesapiClientMetadataPatch":{"codex_proxy_identity":"bad"}}});
        let mut attachment = msg.clone();
        attachment["params"]["input"] = json!([{"type":"localImage","path":"/private"}]);
        assert!(state.request(&dir, &alice, a, &attachment).is_err());
        let out = state.request(&dir, &alice, a, &msg).unwrap();
        assert!(out["params"]["sandboxPolicy"].is_null());
        assert_eq!(out["params"]["model"], "codex-shared");
        assert!(out["params"]["responsesapiClientMetadataPatch"].is_null());
        assert!(state.request(&dir, &bob, b, &msg).is_err());
        state.observe(b, &json!({"id":1,"error":{"code":-1}}));
        assert!(state.owns(a));
        state.observe(a, &json!({"id":1,"result":{"turn":{"id":"t"}}}));
        msg["params"]["threadId"] = json!("b");
        let other = state.request(&dir, &bob, b, &msg).unwrap();
        let metadata = "responsesapiClientMetadata";
        assert_ne!(out["params"][metadata], other["params"][metadata]);
        state.observe(b, &json!({"id":1,"error":{"code":-1}}));
        assert!(!state.owns(b));
        msg["params"]["threadId"] = json!("a");
        msg["method"] = json!("turn/steer");
        msg["params"]["expectedTurnId"] = json!("stale");
        assert!(state.request(&dir, &bob, b, &msg).is_err());
        msg["params"]["expectedTurnId"] = json!("t");
        let steer = state.request(&dir, &bob, b, &msg).unwrap();
        assert_eq!(steer["params"][metadata], out["params"][metadata]);
        assert_eq!(
            steer["params"]["input"][0]["text"],
            "[Multiplayer teammate: bob]\n"
        );
        msg["method"] = json!("turn/interrupt");
        msg["params"]["turnId"] = json!("t");
        assert!(state.request(&dir, &bob, b, &msg).is_err());
        assert!(state.request(&dir, &alice, a, &msg).is_ok());
        state.observe(
            a,
            &json!({"method":"turn/completed","params":{"threadId":"a","turn":{"id":"stale"}}}),
        );
        assert!(state.owns(a));
        state.observe(
            a,
            &json!({"method":"turn/completed","params":{"threadId":"a","turn":{"id":"t"}}}),
        );
        assert!(!state.owns(a));
        for method in [
            "command/exec",
            "account/login/start",
            "config/value/write",
            "fs/readFile",
            "unknown",
        ] {
            msg["method"] = json!(method);
            assert!(state.request(&dir, &alice, a, &msg).is_err());
        }
    }
}
