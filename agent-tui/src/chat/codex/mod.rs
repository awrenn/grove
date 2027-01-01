mod attach;
mod live_identity;
#[cfg(unix)]
mod native;
use super::{
    Action, Author, Backend, Capabilities, Commands, Message as ChatMessage, Target, Thread,
    Update, Updates, clean,
};
use attach::Connection;
pub use live_identity::Identity;
pub use live_identity::Route;
#[cfg(unix)]
pub use native::launch;
#[cfg(not(unix))]
pub fn launch(
    _ctx: &str,
    _ns: &str,
    _name: &str,
    _uid: &str,
    _route: &Route,
    _options: &Options,
) -> Result<()> {
    bail!("The native TUI requires Unix sockets. Desktop SSH uses grove connect.")
}

use anyhow::{Context, Result, bail, ensure};
#[cfg(test)]
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
#[cfg(test)]
use std::sync::mpsc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::timeout;
#[cfg(test)]
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

pub fn open(target: Target, route: Result<Route>) -> super::Session {
    super::Session::start(target, Codex(route, Options::default()))
}
#[derive(Default)]
pub struct Options {
    pub thread: Option<String>,
    pub model: Option<String>,
}
pub fn open_thread(target: Target, route: Route, options: Options) -> super::Session {
    super::Session::start(target, Codex(Ok(route), options))
}
struct Codex(Result<Route>, Options);
impl Backend for Codex {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            create: true,
            switch: true,
            ..Default::default()
        }
    }
    fn label(&self) -> String {
        self.0.as_ref().map(Route::label).unwrap_or_default()
    }
    async fn run(self, target: Target, commands: Commands, updates: &Updates) -> Result<()> {
        let Ok(route) = self.0 else {
            updates.send(Update::Failed(
                "No matching live route · check identity and active run",
            ))?;
            return Ok(());
        };
        updates.send(Update::Waking)?;
        let Ok((tunnel, (rpc, ids))) = attach::connect(
            &target.context,
            &target.namespace,
            &target.name,
            &target.uid,
            &route,
            initialize,
        )
        .await
        else {
            updates.send(Update::Failed(route.connection_hint()))?;
            return Ok(());
        };
        let result = connected(rpc, ids, commands, updates, self.1).await;
        tunnel.abort();
        result
    }
}
fn transcript(thread: &Value) -> Vec<ChatMessage> {
    let mut lines = vec![];
    for item in thread["turns"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|turn| turn["items"].as_array().into_iter().flatten())
    {
        match item["type"].as_str() {
            Some("userMessage") => {
                let text = item["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|p| p["type"] == "text")
                    .filter_map(|p| p["text"].as_str())
                    .collect::<String>();
                let label = text
                    .strip_prefix("[Multiplayer teammate: ")
                    .and_then(|s| s.split_once("]\n"))
                    .filter(|(id, _)| live_identity::valid_id(id));
                if let Some((actor, body)) = label {
                    lines.push(ChatMessage::new(Author::Named(actor.into()), body));
                } else if !text.is_empty() {
                    lines.push(ChatMessage::new(Author::You, &text));
                }
            }
            Some("agentMessage") => {
                if let Some(s) = item["text"].as_str() {
                    lines.push(ChatMessage::new(Author::Agent, s))
                }
            }
            _ => {}
        }
    }
    lines
}

struct Rpc<S> {
    ws: Connection<S>,
    seq: u64,
    model: Option<String>,
    watching: Option<String>,
    dirty: bool,
}
impl<S: AsyncRead + AsyncWrite + Unpin> Rpc<S> {
    fn new(ws: Connection<S>) -> Self {
        Self {
            ws,
            seq: 0,
            model: None,
            watching: None,
            dirty: false,
        }
    }

    // Preserve history invalidations even when they race an RPC receipt.
    fn observe(&mut self, event: &Value) {
        let Some(id) = self.watching.as_deref() else {
            return;
        };
        let p = &event["params"];
        if p["threadId"] != id {
            return;
        }
        self.dirty |= match event["method"].as_str() {
            Some("turn/started" | "turn/completed" | "thread/status/changed" | "thread/closed") => {
                true
            }
            Some("item/completed") => matches!(
                p["item"]["type"].as_str(),
                Some("userMessage" | "agentMessage")
            ),
            _ => false,
        };
    }
    async fn next_action(&mut self, rx: &mut Commands, tx: &Updates) -> Result<Option<Action>> {
        loop {
            if self.dirty {
                if let Some(id) = &self.watching {
                    tx.send(Update::Changed(id.clone()))?;
                }
                self.dirty = false;
            }
            tokio::select! {
                biased;
                action=rx.recv()=>return Ok(action),
                frame=self.ws.next()=>{
                    let Some(frame)=frame else{return Ok(None)};
                    if let Message::Text(text)=frame? {self.observe(&serde_json::from_str(&text)?);}
                }
            }
        }
    }
    async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let reply = self.request(method, params).await?;
        ensure!(reply.get("error").is_none(), "app-server rejected {method}");
        reply.get("result").cloned().context("missing result")
    }
    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.seq += 1;
        let id = self.seq;
        self.ws
            .send(Message::Text(
                json!({"id":id,"method":method,"params":params}).to_string(),
            ))
            .await?;
        while let Some(msg) = self.ws.next().await {
            let Message::Text(text) = msg? else { continue };
            let reply: Value = serde_json::from_str(&text)?;
            if reply.get("method").is_some() {
                self.observe(&reply);
                continue;
            }
            if reply["id"] != id {
                continue;
            }
            return Ok(reply);
        }
        bail!("app-server disconnected")
    }
    async fn loaded(&mut self) -> Result<Vec<String>> {
        self.call("initialize",json!({"clientInfo":{"name":"grove","title":"Grove","version":env!("CARGO_PKG_VERSION")}})).await?;
        self.ws
            .send(Message::Text(json!({"method":"initialized"}).to_string()))
            .await?;
        let mut ids = vec![];
        let mut params = json!({});
        loop {
            let page = self.call("thread/loaded/list", params).await?;
            for tid in page["data"].as_array().context("missing threads")? {
                let id = tid.as_str().context("invalid thread")?.to_owned();
                ensure!(!id.is_empty() && !ids.contains(&id), "ambiguous thread");
                ids.push(id)
            }
            let Some(cursor) = page["nextCursor"].as_str() else {
                break;
            };
            params = json!({"cursor":cursor});
        }
        ids.sort();
        Ok(ids)
    }
    async fn read(&mut self, id: &str) -> Result<Value> {
        let reply = self
            .request("thread/read", json!({"threadId":id,"includeTurns":true}))
            .await?;
        // Codex 0.160 cannot list turns or resume a newly loaded thread
        // before its first turn. Do not mask unrelated RPC errors.
        let deferred = reply["error"]["code"] == -32601
            && reply["error"]["message"] == "list_turns is not supported yet";
        let result = if deferred || reply["error"]["code"] == -32600 {
            // Ephemeral threads support metadata only. Require positive confirmation
            // before accepting a response without history.
            let summary = self
                .call("thread/read", json!({"threadId":id,"includeTurns":false}))
                .await?;
            ensure!(
                summary["thread"]["ephemeral"] == true
                    || (deferred
                        && summary["thread"]["ephemeral"] == false
                        && matches!(
                            summary["thread"]["status"]["type"].as_str(),
                            Some("idle" | "active")
                        )
                        && summary["thread"]["turns"]
                            .as_array()
                            .is_some_and(Vec::is_empty)),
                "thread history rejected"
            );
            summary
        } else {
            ensure!(
                reply.get("error").is_none(),
                "app-server rejected thread/read"
            );
            reply
                .get("result")
                .cloned()
                .context("missing thread result")?
        };
        let t = &result["thread"];
        ensure!(
            t["id"] == id && t["status"]["type"] != "notLoaded",
            "thread changed"
        );
        let mut thread = t.clone();
        if deferred {
            // Metadata contains an empty placeholder even if history is unknown.
            thread["turns"] = Value::Null;
        } else if thread["ephemeral"] != true {
            ensure!(thread["turns"].is_array(), "missing turns");
        }
        Ok(thread)
    }
    async fn send(&mut self, id: &str, text: &str) -> Result<()> {
        let t = self.read(id).await?;
        ensure!(
            t["ephemeral"] != true
                && t["status"]["type"] == "idle"
                && !t["turns"]
                    .as_array()
                    .is_some_and(|turns| turns.iter().any(|turn| turn["status"] == "inProgress")),
            "thread busy"
        );
        self.start_turn(id, text).await
    }
    async fn create(&mut self) -> Result<String> {
        let result = self.call("thread/start", json!({})).await?;
        let thread = &result["thread"];
        ensure!(
            thread["ephemeral"] != true
                && matches!(
                    thread["status"]["type"].as_str(),
                    Some("idle" | "notLoaded")
                ),
            "unexpected new thread"
        );
        Ok(thread["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("missing new thread ID")?
            .to_owned())
    }
    async fn start_turn(&mut self, id: &str, text: &str) -> Result<()> {
        let input = vec![json!({"type":"text","text":text})];
        let mut params = json!({"threadId":id,"input":input});
        if let Some(model) = &self.model {
            params["model"] = json!(model)
        }
        let result = self.call("turn/start", params).await?;
        ensure!(
            result["turn"]["id"]
                .as_str()
                .is_some_and(|id| !id.is_empty()),
            "missing receipt"
        );
        Ok(())
    }
}

async fn initialize<S: AsyncRead + AsyncWrite + Unpin>(
    ws: Connection<S>,
) -> Result<(Rpc<S>, Vec<String>)> {
    let mut rpc = Rpc::new(ws);
    let ids = timeout(Duration::from_secs(15), rpc.loaded()).await??;
    Ok((rpc, ids))
}

#[cfg(test)]
async fn session<S: AsyncRead + AsyncWrite + Unpin>(
    ws: Connection<S>,
    rx: Commands,
    tx: &Updates,
    options: Options,
) -> Result<()> {
    let (rpc, ids) = initialize(ws).await?;
    connected(rpc, ids, rx, tx, options).await
}

async fn connected<S: AsyncRead + AsyncWrite + Unpin>(
    mut rpc: Rpc<S>,
    mut ids: Vec<String>,
    mut rx: Commands,
    tx: &Updates,
    options: Options,
) -> Result<()> {
    let limit = Duration::from_secs(15);
    rpc.model = options.model;
    if let Some(id) = options.thread {
        if id == "new" {
            ids.clear()
        } else {
            ensure!(ids.contains(&id), "requested thread is not loaded");
            ids = vec![id];
        }
    }
    tx.send(Update::Threads(ids.clone()))?;
    let mut subscribed = std::collections::HashSet::new();
    while let Some(action) = rpc.next_action(&mut rx, tx).await? {
        let (id, submission) = match action {
            Action::Start(text) => {
                ensure!(
                    ids.is_empty() && !text.trim().is_empty(),
                    "unexpected thread creation"
                );
                let Ok(Ok(id)) = timeout(limit, rpc.create()).await else {
                    tx.send(Update::Failed(
                        "Could not confirm thread creation · message unsent",
                    ))?;
                    return Ok(());
                };
                ids.push(id.clone());
                subscribed.insert(id.clone());
                tx.send(Update::Created(id.clone()))?;
                // New threads may have no readable history until the first turn.
                let sent = timeout(limit, rpc.start_turn(&id, &text)).await;
                (id, Some(sent))
            }
            Action::Read(id) => {
                ensure!(ids.contains(&id), "unknown thread");
                (id, None)
            }
            Action::Send(id, text) => {
                ensure!(ids.contains(&id), "unknown thread");
                let sent = timeout(limit, rpc.send(&id, &text)).await;
                (id, Some(sent))
            }
            Action::Reset => bail!("unsupported thread reset"),
        };
        if let Some(result) = submission {
            if !matches!(result, Ok(Ok(()))) {
                tx.send(Update::Failed(
                    "Send unconfirmed · check history before retrying",
                ))?;
                return Ok(());
            }
            tx.send(Update::Sent)?;
        }
        rpc.watching = Some(id.clone());
        let result = timeout(limit, async {
            let t = rpc.read(&id).await?;
            if t["ephemeral"] == true || t["turns"].is_null() || subscribed.contains(&id) {
                return Ok(t);
            }
            // A read is a snapshot. Attach only to the selected, already loaded
            // thread and close the snapshot/subscription gap with another read.
            let attached = rpc.call("thread/resume", json!({"threadId":id})).await?;
            ensure!(attached["thread"]["id"] == id, "resumed another thread");
            subscribed.insert(id.clone());
            rpc.read(&id).await
        })
        .await?;
        let mut thread = Thread {
            id,
            messages: vec![],
            can_send: false,
            busy: false,
            status: "Thread unavailable · Tab to switch",
            cursor: 0,
            delivery: Default::default(),
        };
        if let Ok(t) = result {
            thread.busy = t["status"]["type"] == "active"
                || t["turns"]
                    .as_array()
                    .is_some_and(|ts| ts.iter().any(|t| t["status"] == "inProgress"));
            if t["ephemeral"] == true {
                thread.status = if thread.busy {
                    "Ephemeral · active"
                } else {
                    "Ephemeral · read only"
                };
                thread.messages.push(ChatMessage::new(
                    Author::System,
                    "Codex does not retain history for this thread.",
                ));
            } else {
                thread.messages = transcript(&t);
                thread.can_send = !thread.busy && t["status"]["type"] == "idle";
                thread.status = if t["turns"].is_null() {
                    if thread.can_send {
                        "Idle · history unavailable"
                    } else {
                        "Busy · history unavailable"
                    }
                } else if thread.can_send {
                    "Idle"
                } else {
                    "Busy"
                };
            }
        }
        tx.send(Update::History(thread))?;
    }
    Ok(())
}

/// Read the loaded thread IDs and, optionally, one exact transcript.
pub fn inspect(
    ctx: &str,
    ns: &str,
    name: &str,
    uid: &str,
    route: &Route,
    id: Option<&str>,
) -> Result<(Vec<String>, Option<Value>)> {
    with_rpc(ctx, ns, name, uid, route, |ids| {
        ids.iter()
            .filter(|s| Some(s.as_str()) == id)
            .cloned()
            .collect()
    })
    .map(|(ids, mut rows)| (ids, rows.pop().map(|(_, t)| t)))
}
type Snapshot = (Vec<String>, Vec<(String, Value)>);
fn with_rpc(
    ctx: &str,
    ns: &str,
    name: &str,
    uid: &str,
    route: &Route,
    pick: impl FnOnce(&[String]) -> Vec<String>,
) -> Result<Snapshot> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let (tunnel, (mut rpc, ids)) =
                attach::connect(ctx, ns, name, uid, route, initialize).await?;
            timeout(Duration::from_secs(35), async {
                let mut rows = vec![];
                for id in pick(&ids) {
                    let t = rpc.read(&id).await?;
                    rows.push((id, t));
                }
                tunnel.abort();
                Ok((ids, rows))
            })
            .await?
        })
}
pub fn check(ctx: &str, ns: &str, name: &str, uid: &str, route: &Route) -> Result<()> {
    let (_, rows) = with_rpc(ctx, ns, name, uid, route, |ids| ids.to_vec())?;
    println!("Connected via {}", route.label());
    if rows.is_empty() {
        println!("No loaded threads · first send creates a thread");
    }
    for (id, thread) in rows {
        if thread["ephemeral"] == true || thread["turns"].is_null() {
            println!(
                "{}  {}  {}{} · history unavailable",
                name,
                clean(&id).chars().take(8).collect::<String>(),
                if thread["ephemeral"] == true {
                    "ephemeral · "
                } else {
                    ""
                },
                clean(thread["status"]["type"].as_str().unwrap_or("unknown"))
            );
            continue;
        }
        println!(
            "{}  {}  {} visible messages",
            name,
            clean(&id).chars().take(8).collect::<String>(),
            transcript(&thread).len()
        );
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn visible_messages_only() {
        let t = json!({"turns":[{"items":[{"type":"userMessage","content":[{"type":"text","text":"hello"},{"type":"image","url":"hidden"}]},{"type":"reasoning","text":"hidden"},{"type":"commandExecution","text":"hidden"},{"type":"agentMessage","text":"hi\u{001b}"}]}]});
        assert_eq!(
            transcript(&t),
            [
                ChatMessage::new(Author::You, "hello"),
                ChatMessage::new(Author::Agent, "hi")
            ]
        );
    }
    #[tokio::test]
    async fn empty_server_defers_thread_creation_until_first_send() {
        new_conversation(false).await
    }
    #[tokio::test]
    async fn explicit_new_ignores_loaded_threads_and_sends_model() {
        new_conversation(true).await
    }
    async fn new_conversation(explicit: bool) {
        use tokio_tungstenite::tungstenite::protocol::Role;
        let (a, b) = tokio::io::duplex(8192);
        let client = WebSocketStream::from_raw_socket(a, Role::Client, None).await;
        let mut server = WebSocketStream::from_raw_socket(b, Role::Server, None).await;
        let (cmd, rx) = tokio::sync::mpsc::channel(1);
        let (tx, updates) = mpsc::channel();
        let peer = async move {
            for (method, result) in [
                ("initialize", json!({})),
                ("initialized", Value::Null),
                (
                    "thread/loaded/list",
                    if explicit {
                        json!({"data":["unrelated"]})
                    } else {
                        json!({"data":[]})
                    },
                ),
                (
                    "thread/start",
                    json!({"thread":{"id":"fresh","status":{"type":"idle"}}}),
                ),
                ("turn/start", json!({"turn":{"id":"one"}})),
                (
                    "thread/read",
                    json!({"thread":{"id":"fresh","status":{"type":"active"},"turns":[]}}),
                ),
            ] {
                if method == "thread/start" {
                    assert!(
                        timeout(Duration::from_millis(20), server.next())
                            .await
                            .is_err()
                    );
                    assert!(
                        matches!(updates.try_recv(),Ok(Update::Threads(ids)) if ids.is_empty())
                    );
                    cmd.send(Action::Start("hello".into())).await.unwrap();
                }
                let request: Value =
                    serde_json::from_str(server.next().await.unwrap().unwrap().to_text().unwrap())
                        .unwrap();
                assert_eq!(request["method"], method);
                if method == "turn/start" {
                    assert_eq!(request["params"]["threadId"], "fresh");
                    assert_eq!(
                        request["params"]["model"].as_str(),
                        explicit.then_some("fixture")
                    );
                    assert_eq!(
                        request["params"]["input"],
                        json!([{"type":"text","text":"[Multiplayer teammate: alice]\n"},{"type":"text","text":"hello"}])
                    );
                }
                if !result.is_null() {
                    server
                        .send(Message::Text(
                            json!({"id":request["id"],"result":result}).to_string(),
                        ))
                        .await
                        .unwrap();
                }
            }
            updates
        };
        let (done, updates) = tokio::join!(
            session(
                Connection::fixture(client, Some("alice")),
                rx,
                &tx,
                Options {
                    thread: explicit.then(|| "new".into()),
                    model: explicit.then(|| "fixture".into())
                }
            ),
            peer
        );
        done.unwrap();
        assert!(matches!(updates.try_recv(),Ok(Update::Created(id)) if id=="fresh"));
        assert!(matches!(updates.try_recv(), Ok(Update::Sent)));
        assert!(
            matches!(updates.try_recv(),Ok(Update::History(t)) if t.id=="fresh" && !t.can_send)
        );
    }

    #[tokio::test]
    async fn lost_receipt_never_replays_input() {
        use tokio_tungstenite::tungstenite::protocol::Role;
        let (a, b) = tokio::io::duplex(8192);
        let client = WebSocketStream::from_raw_socket(a, Role::Client, None).await;
        let mut server = WebSocketStream::from_raw_socket(b, Role::Server, None).await;
        let (cmd, rx) = tokio::sync::mpsc::channel(2);
        let (tx, updates) = mpsc::channel();
        for _ in 0..2 {
            cmd.try_send(Action::Send("selected".into(), "once".into()))
                .unwrap();
        }
        drop(cmd);
        let peer = async move {
            for (method, result) in [
                ("initialize", json!({})),
                ("initialized", Value::Null),
                (
                    "thread/loaded/list",
                    json!({"data":["other"],"nextCursor":"next"}),
                ),
                ("thread/loaded/list", json!({"data":["selected"]})),
                (
                    "thread/read",
                    json!({"thread":{"id":"selected","status":{"type":"idle"},"turns":[]}}),
                ),
                ("turn/start", Value::Null),
            ] {
                let msg = server.next().await.unwrap().unwrap();
                let q: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
                assert_eq!(q["method"], method);
                if method == "turn/start" {
                    assert_eq!(q["params"]["threadId"], "selected");
                    break;
                }
                if !result.is_null() {
                    server
                        .send(Message::Text(
                            json!({"id":q["id"],"result":result}).to_string(),
                        ))
                        .await
                        .unwrap();
                }
            }
        };
        let (outcome, _) = tokio::join!(
            session(
                Connection::fixture(client, None),
                rx,
                &tx,
                Options::default()
            ),
            peer
        );
        outcome.unwrap();
        assert!(matches!(updates.try_recv(),Ok(Update::Threads(ids)) if ids==["other","selected"]));
        assert!(matches!(updates.try_recv(), Ok(Update::Failed(_))));
        assert!(updates.try_recv().is_err());
    }

    #[tokio::test]
    async fn metadata_fallback_requires_matching_ephemeral_thread() {
        use tokio_tungstenite::tungstenite::protocol::Role;
        for (id, ephemeral, ok) in [
            ("chosen", true, true),
            ("wrong", true, false),
            ("chosen", false, false),
        ] {
            let (a, b) = tokio::io::duplex(4096);
            let mut rpc = Rpc {
                ws: Connection::fixture(
                    WebSocketStream::from_raw_socket(a, Role::Client, None).await,
                    None,
                ),
                seq: 0,
                model: None,
                watching: None,
                dirty: false,
            };
            let mut server = WebSocketStream::from_raw_socket(b, Role::Server, None).await;
            let peer = async {
                for (history, response) in [
                    (
                        true,
                        json!({"id":1,"error":{"code":-32600,"message":"ephemeral threads do not support includeTurns"}}),
                    ),
                    (
                        false,
                        json!({"id":2,"result":{"thread":{"id":id,"ephemeral":ephemeral,"status":{"type":"active"}}}}),
                    ),
                ] {
                    let req: Value = serde_json::from_str(
                        server.next().await.unwrap().unwrap().to_text().unwrap(),
                    )
                    .unwrap();
                    assert_eq!(req["method"], "thread/read");
                    assert_eq!(
                        req["params"],
                        json!({"threadId":"chosen","includeTurns":history})
                    );
                    server
                        .send(Message::Text(response.to_string()))
                        .await
                        .unwrap();
                }
            };
            let (result, _) = tokio::join!(rpc.read("chosen"), peer);
            assert_eq!(result.is_ok(), ok);
        }
    }

    #[tokio::test]
    async fn reconnect_before_first_turn_preserves_identity_and_restores_history() {
        use tokio_tungstenite::tungstenite::protocol::Role;
        for (id, status, allowed) in [
            ("chosen", "idle", true),
            ("other", "idle", false),
            ("chosen", "active", false),
            ("chosen", "notLoaded", false),
        ] {
            let (a, b) = tokio::io::duplex(8192);
            let mut rpc = Rpc::new(Connection::fixture(
                WebSocketStream::from_raw_socket(a, Role::Client, None).await,
                None,
            ));
            let mut server = WebSocketStream::from_raw_socket(b, Role::Server, None).await;
            let peer = async {
                let responses = [
                    json!({"error":{"code":-32601,"message":"list_turns is not supported yet"}}),
                    json!({"result":{"thread":{"id":id,"ephemeral":false,"status":{"type":status},"turns":[]}}}),
                    json!({"result":{"turn":{"id":"first"}}}),
                    json!({"result":{"thread":{"id":"chosen","status":{"type":"idle"},"turns":[{"items":[{"type":"agentMessage","text":"ok"}]}]}}}),
                ];
                for (i, mut response) in responses
                    .into_iter()
                    .take(if allowed { 4 } else { 2 })
                    .enumerate()
                {
                    let msg = server.next().await.unwrap().unwrap();
                    let req: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
                    assert_eq!(req["params"]["threadId"], "chosen");
                    if i == 2 {
                        assert_eq!(req["method"], "turn/start");
                    } else {
                        assert_eq!(req["method"], "thread/read");
                        assert_eq!(req["params"]["includeTurns"], i != 1);
                    }
                    response["id"] = req["id"].clone();
                    server
                        .send(Message::Text(response.to_string()))
                        .await
                        .unwrap();
                }
                drop(server);
            };
            let client = async {
                assert_eq!(rpc.send("chosen", "hello").await.is_ok(), allowed);
                if allowed {
                    assert_eq!(
                        transcript(&rpc.read("chosen").await.unwrap()),
                        [ChatMessage::new(Author::Agent, "ok")]
                    );
                } else {
                    assert_eq!(rpc.seq, 2);
                }
            };
            tokio::join!(peer, client);
        }
    }

    #[tokio::test]
    async fn submit_checks_identity_and_idle() {
        use tokio_tungstenite::tungstenite::protocol::Role;
        for (id, status, ok, actor) in [
            ("wrong", "idle", false, None),
            ("chosen", "active", false, None),
            ("chosen", "idle", true, None),
            ("chosen", "idle", true, Some("alice")),
        ] {
            let (a, b) = tokio::io::duplex(4096);
            let mut rpc = Rpc {
                ws: Connection::fixture(
                    WebSocketStream::from_raw_socket(a, Role::Client, None).await,
                    actor,
                ),
                seq: 0,
                model: None,
                watching: None,
                dirty: false,
            };
            let mut server = WebSocketStream::from_raw_socket(b, Role::Server, None).await;
            let peer = async {
                let msg = server.next().await.unwrap().unwrap();
                let q: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
                assert_eq!(q["method"], "thread/read");
                server.send(Message::Text(json!({"id":1,"result":{"thread":{"id":id,"status":{"type":status},"turns":[]}}}).to_string())).await.unwrap();
                if ok {
                    let msg = server.next().await.unwrap().unwrap();
                    let q: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
                    assert_eq!(q["method"], "turn/start");
                    assert_eq!(q["params"]["threadId"], "chosen");
                    let input = &q["params"]["input"];
                    if actor.is_some() {
                        assert_eq!(input[0]["text"], "[Multiplayer teammate: alice]\n");
                        assert_eq!(input[1]["text"], "hi");
                        assert_eq!(
                            transcript(
                                &json!({"turns":[{"items":[{"type":"userMessage","content":input}]}]})
                            ),
                            vec![ChatMessage::new(Author::Named("alice".into()), "hi")]
                        );
                    } else {
                        assert_eq!(input.as_array().unwrap().len(), 1);
                        assert_eq!(input[0]["text"], "hi");
                    }
                    server
                        .send(Message::Text(
                            json!({"id":2,"result":{"turn":{"id":"new"}}}).to_string(),
                        ))
                        .await
                        .unwrap();
                }
            };
            let (result, _) = tokio::join!(rpc.send("chosen", "hi"), peer);
            assert_eq!(result.is_ok(), ok);
            assert_eq!(rpc.seq, if ok { 2 } else { 1 });
        }
    }
}

#[cfg(test)]
mod notification_tests {
    use super::*;
    use tokio_tungstenite::tungstenite::protocol::Role;

    #[tokio::test]
    async fn selected_thread_refreshes_on_idle_and_in_flight_notifications() {
        let (a, b) = tokio::io::duplex(16384);
        let client = Connection::fixture(
            WebSocketStream::from_raw_socket(a, Role::Client, None).await,
            None,
        );
        let mut server = WebSocketStream::from_raw_socket(b, Role::Server, None).await;
        let (cmd, rx) = tokio::sync::mpsc::channel(1);
        let (tx, events) = mpsc::channel();
        let peer = async move {
            let receive = || async {
                loop {
                    match events.try_recv() {
                        Ok(update) => return update,
                        Err(mpsc::TryRecvError::Empty) => tokio::task::yield_now().await,
                        Err(e) => panic!("{e}"),
                    }
                }
            };
            let snapshot = json!({"thread":{"id":"shared","status":{"type":"idle"},"turns":[]}});
            for (index,(method,result)) in [
                ("initialize",json!({})),
                ("initialized",Value::Null),
                ("thread/loaded/list",json!({"data":["shared","other"]})),
                ("thread/read",snapshot.clone()),
                ("thread/resume",snapshot.clone()),
                ("thread/read",snapshot.clone()),
                ("thread/read",snapshot.clone()),
                ("thread/read",json!({"thread":{"id":"shared","status":{"type":"idle"},"turns":[{"items":[{"type":"agentMessage","text":"done"}]}]}}))
            ].into_iter().enumerate(){
                if index==3 {
                    assert!(matches!(receive().await,Update::Threads(_)));
                    cmd.send(Action::Read("shared".into())).await.unwrap();
                }
                if index==6 || index==7 {
                    assert!(matches!(receive().await,Update::History(t) if t.id=="shared"));
                    if index==6 {
                        for thread in ["other","shared"]{
                            server.send(Message::Text(json!({"method":"turn/started","params":{"threadId":thread}}).to_string())).await.unwrap();
                        }
                    }
                    assert!(matches!(receive().await,Update::Changed(id) if id=="shared"));
                    cmd.send(Action::Read("shared".into())).await.unwrap();
                }
                let frame=server.next().await.unwrap().unwrap();
                let req:Value=serde_json::from_str(frame.to_text().unwrap()).unwrap();
                assert_eq!(req["method"],method);
                if index>=3{assert_eq!(req["params"]["threadId"],"shared")}
                if index==6 {
                    server.send(Message::Text(json!({"method":"turn/completed","params":{"threadId":"shared"}}).to_string())).await.unwrap();
                }
                if !result.is_null(){
                    server.send(Message::Text(json!({"id":req["id"],"result":result}).to_string())).await.unwrap();
                }
            }
            assert!(
                matches!(receive().await,Update::History(t) if t.can_send && t.messages==[ChatMessage::new(Author::Agent,"done")])
            );
            assert!(events.try_recv().is_err());
            drop(cmd);
        };
        timeout(Duration::from_secs(3), async {
            let (result, ()) = tokio::join!(session(client, rx, &tx, Options::default()), peer);
            result.unwrap();
        })
        .await
        .unwrap()
    }
}
