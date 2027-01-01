//! Black-box terminal tests for Grove + Codex with the optional multiplayer sidecar.
mod provider;
mod terminal;

use anyhow::{Context, Result, bail, ensure};
use grove::{
    chat::codex::{Identity, inspect},
    model::Fleet,
};
use portable_pty::CommandBuilder;
use serde::Deserialize;
use serde_json::Value;
use std::{
    env, fs,
    time::{Duration, Instant},
};
use terminal::Terminal;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Client {
    Codex,
    Grove,
}
use Client::*;
struct Case {
    name: &'static str,
    proxy: bool,
    clients: &'static [Client],
}
const CASES: [Case; 8] = [
    Case {
        name: "direct-codex",
        proxy: false,
        clients: &[Codex],
    },
    Case {
        name: "direct-grove",
        proxy: false,
        clients: &[Grove],
    },
    Case {
        name: "proxy-codex",
        proxy: true,
        clients: &[Codex],
    },
    Case {
        name: "proxy-grove",
        proxy: true,
        clients: &[Grove],
    },
    Case {
        name: "proxy-codex-codex",
        proxy: true,
        clients: &[Codex, Codex],
    },
    Case {
        name: "proxy-grove-grove",
        proxy: true,
        clients: &[Grove, Grove],
    },
    Case {
        name: "proxy-codex-grove",
        proxy: true,
        clients: &[Codex, Grove],
    },
    Case {
        name: "proxy-grove-codex",
        proxy: true,
        clients: &[Grove, Codex],
    },
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Deployment {
    context: String,
    namespace: String,
    agent: String,
    uid: String,
    grove: String,
    client_model: String,
    direct: Provider,
    #[serde(default)]
    users: Vec<User>,
    #[serde(skip)]
    login_vars: Vec<(String, String)>,
    probe_port: Option<u16>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Provider {
    model: String,
    key_env: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct User {
    profile: String,
    actor: String,
    provider: Provider,
}

impl Deployment {
    fn history(
        &self,
        user: Option<&User>,
        id: Option<&str>,
    ) -> Result<(Vec<String>, Option<Value>)> {
        ensure!(
            Fleet::resolve(&self.context, &self.namespace, &self.agent)? == self.uid,
            "agent name/UID mismatch"
        );
        let identity = Identity::load(
            user.map(|u| u.profile.clone()),
            &self.context,
            &self.namespace,
        )?;
        let route = identity.route(&self.uid)?;
        ensure!(
            route.proxy_token_env().is_some() == user.is_some(),
            "unexpected transport"
        );
        let transport = if user.is_some() { "proxy" } else { "direct" };
        inspect(
            &self.context,
            &self.namespace,
            &self.agent,
            &self.uid,
            &route,
            id,
        )
        .with_context(|| format!("{} {transport} history check failed", self.agent))
    }
    fn launch(
        &self,
        client: Client,
        user: Option<&User>,
        id: Option<&str>,
        prior: Option<&str>,
    ) -> Result<Terminal> {
        let mut cmd = CommandBuilder::new(&self.grove);
        cmd.cwd(env::current_dir()?);
        cmd.env_remove("GROVE_IDENTITY");
        for p in self.users.iter().map(|u| &u.provider).chain([&self.direct]) {
            cmd.env_remove(&p.key_env);
        }
        for (profile, name) in &self.login_vars {
            if user.is_none_or(|u| u.profile != *profile) {
                cmd.env_remove(name)
            }
        }
        cmd.args(["--context", &self.context, "-n", &self.namespace]);
        if let Some(u) = user {
            cmd.args(["--identity", &u.profile])
        }
        cmd.args([
            if client == Codex { "--codex" } else { "--chat" },
            &self.agent,
            "--model",
            &self.client_model,
            "--thread",
            id.unwrap_or("new"),
        ]);
        let mut term = Terminal::spawn(cmd)?;
        term.ready(client, prior)?;
        Ok(term)
    }
}
struct Turn {
    tag: String,
    prompt: String,
    actor: Option<String>,
    command: bool,
}
impl Turn {
    fn new(user: Option<&User>, command: bool) -> Self {
        let tag = Uuid::new_v4().simple().to_string()[..12].to_string();
        let action = if command {
            format!("Run exactly this shell command once: `printf '%s%s' sandbox- {tag}`. Then ")
        } else {
            String::new()
        };
        let prompt =
            format!("test-{tag} {action}Reply only with ack- followed immediately by {tag}");
        Self {
            tag,
            prompt,
            actor: user.map(|u| u.actor.clone()),
            command,
        }
    }
    fn reply(&self) -> String {
        format!("ack-{}", self.tag)
    }
    fn verify(&self, turn: &Value) -> Result<()> {
        ensure!(turn["status"] == "completed", "turn not completed");
        let items = turn["items"].as_array().context("missing items")?;
        let of_type = |kind: &str| {
            items
                .iter()
                .filter(|v| v["type"] == kind)
                .collect::<Vec<_>>()
        };
        let messages = of_type("userMessage");
        ensure!(messages.len() == 1, "missing or duplicate user message");
        let body = messages[0]["content"]
            .as_array()
            .context("missing content")?
            .iter()
            .filter_map(|v| v["text"].as_str())
            .collect::<String>();
        let prefix = self
            .actor
            .as_ref()
            .map(|s| format!("[Multiplayer teammate: {s}]\n"))
            .unwrap_or_default();
        ensure!(
            body == format!("{prefix}{}", self.prompt),
            "wrong sender, duplicate prefix or modified message"
        );
        ensure!(
            of_type("agentMessage")
                .last()
                .is_some_and(|v| v["text"].as_str().is_some_and(|t| t.trim() == self.reply())),
            "wrong reply"
        );
        let cmds = of_type("commandExecution");
        ensure!(
            cmds.len() == usize::from(self.command),
            "incorrect command count"
        );
        if self.command {
            let c = cmds[0];
            ensure!(
                c["status"] == "completed"
                    && c["exitCode"] == 0
                    && c["command"]
                        .as_str()
                        .is_some_and(|s| s.contains("printf") && s.contains(&self.tag))
                    && c["aggregatedOutput"]
                        .as_str()
                        .is_some_and(|s| s.contains(&format!("sandbox-{}", self.tag))),
                "missing successful sandbox command or output"
            )
        }
        Ok(())
    }
}
fn owns_prompt(thread: &Value, turn: &Turn) -> bool {
    thread["ephemeral"] != true
        && thread["turns"][0]["items"].as_array().is_some_and(|items| {
            items.iter().any(|v| {
                v["type"] == "userMessage"
                    && v["content"].as_array().is_some_and(|parts| {
                        parts
                            .iter()
                            .filter_map(|part| part["text"].as_str())
                            .collect::<String>()
                            .ends_with(&turn.prompt)
                    })
            })
        })
}
#[test]
fn distinguish_fresh_prompt_from_background_threads() {
    let turn = Turn::new(None, false);
    let mut thread = serde_json::json!({"turns":[{"items":[{"type":"userMessage","content":[{"text":turn.prompt}]}]}]});
    assert!(owns_prompt(&thread, &turn));
    assert!(!owns_prompt(&thread, &Turn::new(None, false)));
    thread["ephemeral"] = true.into();
    assert!(!owns_prompt(&thread, &turn));
}
fn scenario(cfg: &Deployment, case: &Case, probe: Option<&provider::Probe>) -> Result<()> {
    let user = |i: usize| case.proxy.then(|| &cfg.users[i]);
    let (before, _) = cfg.history(user(0), None)?;
    if case.clients.len() == 2 {
        cfg.history(user(1), None)?;
    }
    let mut clients = vec![cfg.launch(case.clients[0], user(0), None, None)?];
    let mut id = None::<String>;
    let mut turns = Vec::<Turn>::new();
    // Bootstrap one fresh conversation. Both clients then initiate a chat and a tool turn.
    let sequence: &[usize] = if case.clients.len() == 1 {
        &[0, 0]
    } else {
        &[0, 1, 0, 1, 0]
    };
    for (n, &actor) in sequence.iter().enumerate() {
        let kind = case.clients[actor];
        let u = user(actor);
        let turn = Turn::new(u, n >= sequence.len() - case.clients.len());
        println!(
            "  turn {} {kind:?} {} {}",
            n + 1,
            turn.actor.as_deref().unwrap_or("direct"),
            if turn.command { "printf" } else { "chat" }
        );
        if let Some(probe) = probe {
            let p = u.map(|u| &u.provider).unwrap_or(&cfg.direct);
            probe.arm(&turn.tag, env::var(&p.key_env)?, &p.model, turn.command);
        }
        clients[actor].send(kind, &turn.prompt)?;
        let reply = turn.reply();
        turns.push(turn);
        for (i, t) in clients.iter_mut().enumerate() {
            if i != actor {
                let tag = &turns[n].tag;
                t.until(Duration::from_secs(120), "incoming user message", |s| {
                    s.contains(&format!("test-{tag}"))
                })
                .with_context(|| format!("client {} missed peer input", i + 1))?;
            }
            t.until(Duration::from_secs(120), "visible reply", |s| {
                s.contains(&reply)
            })
            .with_context(|| format!("client {} did not see live reply", i + 1))?;
        }
        if id.is_none() {
            let (ids, _) = cfg.history(u, None)?;
            // Native clients also load ephemeral helper threads. Require the exact
            // first input on a fresh durable thread before attaching a second client.
            let mut fresh = vec![];
            for candidate in ids.into_iter().filter(|v| !before.contains(v)) {
                let (_, thread) = cfg.history(u, Some(&candidate))?;
                if thread.is_some_and(|t| owns_prompt(&t, &turns[0])) {
                    fresh.push(candidate)
                }
            }
            ensure!(
                fresh.len() == 1,
                "expected one new conversation containing the initial prompt"
            );
            Uuid::parse_str(&fresh[0])?;
            id = Some(fresh[0].clone());
        }
        for i in 0..clients.len() {
            let deadline = Instant::now() + Duration::from_secs(30);
            let t = loop {
                let (_, thread) = cfg.history(user(i), id.as_deref())?;
                let t = thread.context("shared thread missing")?;
                if t["status"]["type"] == "idle" {
                    break t;
                }
                ensure!(Instant::now() < deadline, "thread did not become idle");
                std::thread::sleep(Duration::from_millis(250));
            };
            let rows = t["turns"].as_array().context("missing turns")?;
            ensure!(rows.len() == turns.len(), "unexpected turn count");
            for (expected, row) in turns.iter().zip(rows) {
                expected.verify(row)?
            }
        }
        if let Some(p) = probe {
            p.verify()?
        }
        if n == 0 && case.clients.len() == 2 {
            clients.push(cfg.launch(case.clients[1], user(1), id.as_deref(), Some(&reply))?)
        }
    }
    Ok(())
}
fn main() -> Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    if args == ["list"] {
        for c in CASES {
            println!("{}", c.name)
        }
        return Ok(());
    }
    let [mode, file, filter] = args.as_slice() else {
        bail!("use list | (run|chat-only|check) deployment.json (all|direct|proxy|CASE)")
    };
    ensure!(
        matches!(mode.as_str(), "run" | "chat-only" | "check"),
        "unknown mode"
    );
    let mut cfg: Deployment = serde_json::from_slice(&fs::read(file)?)?;
    Uuid::parse_str(&cfg.uid)?;
    ensure!(!cfg.client_model.is_empty(), "missing client model");
    let cases = CASES
        .iter()
        .filter(|c| {
            filter == "all"
                || filter == c.name
                || filter == if c.proxy { "proxy" } else { "direct" }
        })
        .collect::<Vec<_>>();
    ensure!(!cases.is_empty(), "unknown matrix selection");
    let count = cases
        .iter()
        .filter(|c| c.proxy)
        .map(|c| c.clients.len())
        .max()
        .unwrap_or(0);
    ensure!(cfg.users.len() >= count, "need {count} proxy user(s)");
    let direct = cases.iter().any(|c| !c.proxy);
    let mut tokens = vec![];
    for (i, u) in cfg.users.iter().enumerate() {
        let route = Identity::load(Some(u.profile.clone()), &cfg.context, &cfg.namespace)
            .and_then(|identity| identity.route(&cfg.uid));
        if let Ok(r) = &route
            && let Some(name) = r.proxy_token_env()
        {
            cfg.login_vars.push((u.profile.clone(), name.into()))
        }
        if i >= count {
            continue;
        }
        let route = route?;
        let token = env::var(route.proxy_token_env().context("expected proxy")?)
            .context("missing proxy token")?;
        ensure!(
            !token.is_empty()
                && !tokens.contains(&token)
                && !u.actor.is_empty()
                && !cfg.users[..i].iter().any(|other| other.actor == u.actor),
            "expected independent proxy logins"
        );
        tokens.push(token);
        cfg.history(Some(u), None)?;
    }
    let users = &cfg.users[..count];
    if direct {
        cfg.history(None, None)?;
    }
    if mode == "check" {
        if cases.iter().any(|c| !c.proxy && c.clients.contains(&Grove)) {
            cfg.launch(Grove, None, None, None)?;
        }
        if cases.iter().any(|c| c.proxy && c.clients.contains(&Grove)) {
            for u in users {
                cfg.launch(Grove, Some(u), None, None)?;
            }
        }
        println!("routes reachable, no turns sent");
        return Ok(());
    }
    let fixture = if mode == "run" {
        let mut keys = vec![];
        let mut models = vec![];
        if count > 0 {
            ensure!(
                users.iter().all(|u| u.provider.model != cfg.client_model),
                "use proxy models different from the client selection"
            );
        }
        for p in users
            .iter()
            .map(|u| &u.provider)
            .chain(direct.then_some(&cfg.direct))
        {
            let key = env::var(&p.key_env).context("missing synthetic provider key")?;
            ensure!(
                key.starts_with("e2e-")
                    && key.len() >= 20
                    && !keys.contains(&key)
                    && !p.model.is_empty()
                    && !models.contains(&p.model),
                "supply distinct synthetic keys and models"
            );
            keys.push(key);
            models.push(p.model.clone());
        }
        Some(provider::Probe::serve(
            cfg.probe_port.context("run requires probe_port")?,
        )?)
    } else {
        println!("CHAT ONLY — inference credentials and model selection unverified");
        None
    };
    let mut failed = 0;
    for case in cases {
        println!("RUN {}", case.name);
        match scenario(&cfg, case, fixture.as_deref()) {
            Ok(()) => println!("PASS {}", case.name),
            Err(e) => {
                eprintln!("FAIL {}: {e:#}", case.name);
                failed += 1;
            }
        }
    }
    ensure!(failed == 0, "{failed} scenario(s) failed");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn requires_exactly_one_authenticated_prefix() {
        let mut turn = Turn::new(None, false);
        let mut row = json!({"status":"completed","items":[{"type":"userMessage","content":[{"type":"text","text":turn.prompt}]},{"type":"agentMessage","text":turn.reply()}]});
        turn.verify(&row).unwrap();
        turn.actor = Some("alice".into());
        for label in [
            "",
            "[Multiplayer teammate: bob]\n",
            "[Multiplayer teammate: alice]\n[Multiplayer teammate: alice]\n",
        ] {
            row["items"][0]["content"][0]["text"] = json!(format!("{label}{}", turn.prompt));
            assert!(turn.verify(&row).is_err());
        }
        row["items"][0]["content"] = json!([{"type":"text","text":"[Multiplayer teammate: alice]\n"},{"type":"text","text":turn.prompt}]);
        turn.verify(&row).unwrap();
    }
    #[test]
    fn a_reply_is_insufficient_command_evidence() {
        let turn = Turn::new(None, true);
        let mut row = json!({"status":"completed","items":[{"type":"userMessage","content":[{"type":"text","text":turn.prompt}]},{"type":"agentMessage","text":turn.reply()}]});
        assert!(turn.verify(&row).is_err());
        row["items"].as_array_mut().unwrap().insert(1,json!({"type":"commandExecution","command":format!("printf '%s%s' sandbox- {}",turn.tag),"status":"completed","exitCode":0,"aggregatedOutput":format!("sandbox-{}",turn.tag)}));
        turn.verify(&row).unwrap();
        row["items"][1]["exitCode"] = json!(1);
        assert!(turn.verify(&row).is_err());
    }
    #[test]
    fn matrix_covers_all_ordered_pairs_and_singles() {
        assert_eq!(CASES.len(), 8);
        for client in [Codex, Grove] {
            for proxy in [true, false] {
                assert!(
                    CASES
                        .iter()
                        .any(|c| c.proxy == proxy && c.clients == [client])
                );
            }
            for peer in [Codex, Grove] {
                assert!(CASES.iter().any(|c| c.proxy && c.clients == [client, peer]));
            }
        }
    }
}
