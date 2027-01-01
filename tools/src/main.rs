mod adapter;
mod audit;
mod memory;
mod metrics;
use agent_operator::tools::allowed;
use anyhow::{ensure, Context, Result};
use axum::{
    body::{to_bytes, Body},
    extract::{Path, State},
    http::{HeaderMap, Request, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{io::AsyncWriteExt, sync::Mutex, time::timeout};

struct Tools {
    authority: String,
    catalog: BTreeMap<String, Value>,
    permissions: Value,
    extensions: BTreeMap<String, String>,
    memory: Option<Mutex<memory::Memory>>,
    adapter: Option<Mutex<Option<adapter::Adapter>>>,
    metrics: metrics::Metrics,
}
async fn operator(name: &str, mut args: Value) -> Result<Value> {
    args["action"] = json!(name);
    let req = Request::post(env::var("GROVE_OPERATOR_URL")?)
        .header(
            "Authorization",
            format!("Bearer {}", env::var("AGENT_OPERATOR_TOKEN")?),
        )
        .header("Content-Type", "application/json")
        .body(Body::from(args.to_string()))?;
    let client = Client::builder(TokioExecutor::new()).build_http();
    timeout(Duration::from_secs(25), async {
        let resp = client.request(req).await?;
        let status = resp.status();
        let bytes = to_bytes(Body::new(resp.into_body()), 2 << 20)
            .await
            .map_err(|_| anyhow::anyhow!("Response too large"))?;
        operator_response(status, &bytes)
    })
    .await?
}
fn operator_response(status: StatusCode, bytes: &[u8]) -> Result<Value> {
    if status.is_success() {
        return Ok(serde_json::from_slice(bytes)?);
    }
    // Only allow deliberately public operator diagnostics through to the model.
    ensure!(
        matches!(status.as_u16(), 422 | 429),
        "Operator refused request"
    );
    let data: Value = serde_json::from_slice(bytes)?;
    ensure!(
        matches!(
            (status.as_u16(), data["diagnostic"].as_str()),
            (
                422,
                Some(
                    "invalid_input"
                        | "invalid_bitmap"
                        | "run_hops_exhausted"
                        | "message_hops_exhausted"
                )
            ) | (429, Some("rate_limit"))
        ),
        "Operator refused request"
    );
    let message = data["message"]
        .as_str()
        .context("Missing diagnostic message")?;
    Ok(json!({"ok":false,"message":message,"diagnostic":data["diagnostic"]}))
}

fn tool_result(data: Value) -> Value {
    let mut value =
        json!({"content":[{"type":"text","text":data.to_string()}],"isError":data["ok"]==false});
    if data.is_object() {
        value["structuredContent"] = data;
    }
    value
}

fn authorized(key: &str, tool: &Value, p: &Value) -> bool {
    let Some((_, name)) = key.split_once('.') else {
        return false;
    };
    allowed(
        tool["schema"]["name"] == name,
        tool["privileged"] != false,
        p["actions"]
            .as_array()
            .is_some_and(|a| a.iter().any(|v| v == name)),
        !p["tools"].is_null(),
        p["tools"]
            .as_array()
            .is_some_and(|a| a.iter().any(|v| v == key)),
    )
}
fn valid(s: &Tools, h: &HeaderMap) -> bool {
    h.get("host").is_some_and(|v| v == s.authority.as_str()) && !h.contains_key("origin")
}
async fn inventory(State(s): State<Arc<Tools>>, h: HeaderMap) -> Response {
    if !valid(&s, &h) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let servers: BTreeSet<_> = s
        .catalog
        .keys()
        .map(|n| n.split_once('.').unwrap().0)
        .collect();
    Json(json!({"servers":servers})).into_response()
}
fn arguments(schema: &Value, mut args: Value) -> Result<Value> {
    let p = &schema["inputSchema"];
    let fields = p["properties"].as_object().context("Invalid schema")?;
    let a = args.as_object_mut().context("Expected arguments")?;
    for (name, v) in a.iter() {
        let f = fields.get(name).context("Unknown field")?;
        ensure!(
            match f["type"].as_str() {
                Some("string") => v.is_string(),
                Some("integer") => v.is_i64(),
                Some("object") => v.is_object(),
                Some("boolean") => v.is_boolean(),
                Some("array") => v.as_array().is_some_and(|l| l.iter().all(Value::is_string)),
                _ => false,
            } && f["enum"].as_array().is_none_or(|opts| opts.contains(v)),
            "Invalid field"
        );
    }
    for (k, f) in fields {
        if let Some(d) = f.get("default") {
            a.entry(k.clone()).or_insert(d.clone());
        }
    }
    for k in p["required"].as_array().into_iter().flatten() {
        ensure!(a.contains_key(k.as_str().unwrap_or("")), "Missing field");
    }
    Ok(args)
}
async fn extension(path: &str, name: &str, args: Value) -> Result<Value> {
    let mut child = tokio::process::Command::new(path)
        .env_remove("AGENT_OPERATOR_TOKEN")
        .env_remove("GROVE_AUDIT_SINK")
        .env_remove("ARCHIVE_AUTH")
        .env_remove("MEMORY_REMOTE")
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(json!({"name":name,"arguments":args}).to_string().as_bytes())
        .await?;
    let output = child.wait_with_output().await?;
    ensure!(
        output.status.success() && output.stdout.len() <= 2 << 20,
        "Extension failure"
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}
// Per-request context narrows the resident catalog. It never grants permissions.
#[derive(Default)]
struct Scope {
    run: Option<uuid::Uuid>,
    task: Option<String>,
    tools: Option<BTreeSet<String>>,
}
impl Scope {
    fn parse(h: &HeaderMap) -> Result<Self> {
        let run = h
            .get("x-grove-run")
            .map(|v| uuid::Uuid::parse_str(v.to_str().unwrap_or("")))
            .transpose()?;
        let task = h
            .get("x-grove-task")
            .map(|v| v.to_str().map(str::to_owned))
            .transpose()?;
        let tools = h
            .get("x-grove-tools")
            .map(|v| serde_json::from_slice(v.as_bytes()))
            .transpose()?;
        ensure!(
            run.is_some() || (tools.is_none() && task.is_none()),
            "Missing invocation"
        );
        if let Some(t) = &task {
            ensure!(
                !t.is_empty()
                    && t.len() <= 63
                    && !t.starts_with('-')
                    && !t.ends_with('-')
                    && t.bytes()
                        .all(|x| x.is_ascii_lowercase() || x.is_ascii_digit() || x == b'-'),
                "Invalid task"
            );
        }
        Ok(Self { run, task, tools })
    }
    fn includes(&self, name: &str) -> bool {
        self.tools.as_ref().is_none_or(|names| names.contains(name))
    }
}
async fn execute(
    s: &Arc<Tools>,
    group: &str,
    name: &str,
    args: Value,
    scope: Scope,
) -> Result<Value> {
    ensure!(!group.contains('.') && !name.contains('.'), "Invalid tool");
    ensure!(scope.includes(name), "Tool unavailable");
    let key = format!("{group}.{name}");
    let item = s.catalog.get(&key).context("Tool unavailable")?;
    ensure!(authorized(&key, item, &s.permissions), "Permission denied");
    if !matches!(group, "memory" | "agents") && s.adapter.is_some() {
        ensure!(args.is_object(), "Expected arguments");
        // Drain a submitted call even when an HTTP client disconnects.
        let state = s.clone();
        let (group, name) = (group.to_owned(), name.to_owned());
        return tokio::spawn(async move {
            adapter::Adapter::call(
                state.adapter.as_ref().unwrap(),
                &group,
                &name,
                args,
                scope.run,
            )
            .await
        })
        .await?;
    }
    let args = arguments(&item["schema"], args)?;
    match group {
        "agents" => operator(name, args).await,
        "memory" => {
            let state = s.clone();
            let name = name.to_owned();
            tokio::task::spawn_blocking(move || {
                state
                    .memory
                    .as_ref()
                    .context("No memory")?
                    .blocking_lock()
                    .call_scoped(&name, &args, scope.task.as_deref())
            })
            .await?
        }
        _ => {
            timeout(
                Duration::from_secs(30),
                extension(&s.extensions[group], name, args),
            )
            .await?
        }
    }
}
async fn rpc(
    State(s): State<Arc<Tools>>,
    axum::Extension(log): axum::Extension<Option<audit::Audit>>,
    Path(group): Path<String>,
    h: HeaderMap,
    Json(req): Json<Value>,
) -> Response {
    if !valid(&s, &h) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !req
        .get("id")
        .is_some_and(|id| id.is_string() || id.is_number())
    {
        return StatusCode::ACCEPTED.into_response();
    }
    let Ok(scope) = Scope::parse(&h) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let mut reply = json!({"jsonrpc":"2.0","id":req["id"]});
    let params = &req["params"];
    let method = req["method"].as_str().unwrap_or("");
    let result = match method {
        "initialize" => {
            json!({"protocolVersion":params["protocolVersion"].as_str().filter(|v|matches!(*v,"2025-03-26"|"2025-06-18"|"2025-11-25")).unwrap_or("2025-06-18"),
            "capabilities":{"tools":{}},"serverInfo":{"name":group,"version":env!("CARGO_PKG_VERSION")}})
        }
        "ping" => json!({}),
        "tools/list" => {
            json!({"tools":s.catalog.iter().filter(|(k,_)|k.split_once('.').is_some_and(|(g,n)|g==group && scope.includes(n))).map(|(_,v)|&v["schema"]).collect::<Vec<_>>()})
        }
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            let known = s.catalog.contains_key(&format!("{group}.{name}"));
            let mut timer = s.metrics.start(if known { name } else { "unknown" });
            let call = if let Some(log) = &log {
                match log.start_scoped(&group, name, &args, scope.run).await {
                    Ok(call) => Some((log, call)),
                    Err(_) => {
                        eprintln!("tool audit unavailable before dispatch");
                        None
                    }
                }
            } else {
                None
            };
            let data=execute(&s,&group,name,args,scope).await.unwrap_or_else(|e|{
                if let Some(memory::Problem(code,message))=e.downcast_ref::<memory::Problem>(){
                    return json!({"ok":false,"diagnostic":code,"message":message});
                }
                let validation=matches!(e.to_string().as_str(),"Unknown field"|"Missing field"|"Expected arguments"|"Invalid field");
                json!({"ok":false,"diagnostic":if validation{"invalid_input"}else{"tool_error"},"message":if validation{"Check field names and types with tools/list."}else{"Check tool availability and the current revision before retrying."}})
            });
            timer.outcome = if data["ok"] != false {
                "ok"
            } else {
                match data["diagnostic"].as_str() {
                    Some("invalid_input") => "invalid_input",
                    Some("timeout") => "timeout",
                    Some("auth") => "auth",
                    Some("rate_limit") => "rate_limit",
                    Some("run_hops_exhausted" | "message_hops_exhausted") => "hops_exhausted",
                    Some("revision_conflict") => "revision_conflict",
                    _ => "error",
                }
            };
            if let Some((log, call)) = call {
                if log.finish(call, timer.outcome).await.is_err() {
                    // The side effect may already have occurred. Preserve the actual response.
                    eprintln!("tool audit completion unavailable");
                }
            }
            tool_result(data)
        }
        _ => {
            reply["error"] = json!({"code":-32601,"message":"Method not found"});
            return Json(reply).into_response();
        }
    };
    reply["result"] = result;
    Json(reply).into_response()
}
fn app(state: Tools, log: Option<audit::Audit>) -> Router {
    Router::new()
        .route("/statistics", get(metrics::statistics))
        .route("/inventory", get(inventory))
        .route("/mcp/{group}", post(rpc))
        .layer(axum::Extension(log))
        .with_state(Arc::new(state))
}
async fn initialize_memory(seed: bool) -> Result<memory::Memory> {
    let memory = memory::Memory::configured()?;
    let memory = tokio::task::spawn_blocking(move || {
        memory.initialize()?;
        Ok::<_, anyhow::Error>(memory)
    })
    .await??;
    if seed && !memory.preview() {
        let docs = operator("seed", json!({})).await?;
        for (path, text) in docs.as_object().context("Invalid seed")? {
            ensure!(text.is_string(), "Invalid seed text");
            let doc = json!({"path":path,"text":text});
            let prior = memory.call("memory_read", &doc)?;
            if prior["found"] == false {
                memory.call("memory_write", &doc)?;
            } else {
                ensure!(prior["text"] == *text, "Seed conflict");
            }
        }
        operator("seed_applied", json!({})).await?;
    }
    memory::mirror::start(&memory)?;
    Ok(memory)
}

fn attach_memory(state: &mut Tools, memory: memory::Memory) -> Result<()> {
    let builtin: BTreeMap<String, Value> = serde_json::from_str(include_str!("catalog.json"))?;
    for (key, item) in builtin {
        if key.starts_with("memory.")
            && authorized(&key, &item, &state.permissions)
            && (!memory.preview()
                || matches!(
                    key.as_str(),
                    "memory.memory_read" | "memory.memory_list" | "memory.memory_search"
                ))
        {
            ensure!(
                state.catalog.insert(key, item).is_none(),
                "Memory is reserved"
            );
        }
    }
    state.memory = Some(Mutex::new(memory));
    Ok(())
}

async fn run_permissions() -> Result<Value> {
    let permissions = operator("permissions", json!({})).await?;
    ensure!(
        permissions["actions"].is_array()
            && (permissions["tools"].is_array() || permissions.get("tools") == Some(&Value::Null)),
        "Missing permissions"
    );
    Ok(permissions)
}
async fn native() -> Result<Tools> {
    let permissions = run_permissions().await?;
    let mut catalog: BTreeMap<String, Value> = serde_json::from_str(include_str!("catalog.json"))?;
    let mut extensions = BTreeMap::new();
    let plugins: BTreeMap<String, Value> =
        serde_json::from_str(&env::var("GROVE_EXTENSIONS").unwrap_or("{}".into()))?;
    for (group, plugin) in plugins {
        ensure!(
            !matches!(group.as_str(), "agents" | "memory")
                && !group.is_empty()
                && group.bytes().all(|x| x.is_ascii_lowercase()),
            "Invalid extension"
        );
        let path = plugin["executable"]
            .as_str()
            .context("Missing executable")?;
        ensure!(
            path.starts_with("/opt/grove/") && !path.contains(".."),
            "Invalid executable"
        );
        extensions.insert(group.clone(), path.into());
        for schema in plugin["tools"].as_array().context("Missing tools")? {
            let name = schema["name"].as_str().context("Missing tool name")?;
            ensure!(
                !name.contains('.')
                    && catalog
                        .insert(
                            format!("{group}.{name}"),
                            json!({"schema":schema,"privileged":false})
                        )
                        .is_none(),
                "Duplicate tool"
            );
        }
    }
    catalog.retain(|key, item| authorized(key, item, &permissions));
    let memory = initialize_memory(true).await?;
    Ok(Tools {
        authority: env::var("MCP_AUTHORITY")?,
        catalog,
        permissions,
        extensions,
        memory: Some(Mutex::new(memory)),
        adapter: None,
        metrics: Default::default(),
    })
}
#[tokio::main]
async fn main() -> Result<()> {
    unsafe {
        libc::umask(0o077);
    }
    match env::args().skip(1).collect::<Vec<_>>().as_slice() {
        [] => serve(native().await?).await,
        [flag] if flag == "--adapter" => {
            let mut groups: BTreeSet<String> = serde_json::from_str(&env::var("MCP_TOOLS")?)?;
            let owns_memory = groups.remove("memory");
            let agents = groups.remove("agents");
            let permissions = if agents {
                Some(run_permissions().await?)
            } else {
                None
            };
            let (mut state, mut child) = adapter::Adapter::connect(
                &mut tokio::process::Command::new("/opt/grove/adapter"),
                groups,
                permissions,
                env::var("MCP_AUTHORITY")?,
            )
            .await?;
            if owns_memory {
                attach_memory(&mut state, initialize_memory(agents).await?)?;
            }
            tokio::select! {
                result=serve(state)=>result,
                _=child.wait()=>anyhow::bail!("Adapter exited"),
            }
        }
        [op] if matches!(op.as_str(), "history" | "status") => memory::admin(op, ""),
        [op, id] if matches!(op.as_str(), "restore" | "diff") => memory::admin(op, id),
        _ => anyhow::bail!("Invalid Grove tools command"),
    }
}
async fn serve(state: Tools) -> Result<()> {
    axum::serve(
        tokio::net::TcpListener::bind("127.0.0.1:8787").await?,
        app(state, audit::Audit::configured()?),
    )
    .await?;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hop_diagnostics_reach_both_mcp_representations() -> Result<()> {
        for code in ["message_hops_exhausted", "run_hops_exhausted"] {
            let message = "Do not retry.";
            let body = json!({"diagnostic":code, "message":message,"extra":"private"}).to_string();
            let reply = tool_result(operator_response(
                StatusCode::UNPROCESSABLE_ENTITY,
                body.as_bytes(),
            )?);
            let expected = json!({"diagnostic":code, "message":message, "ok":false});
            assert_eq!(reply["isError"], true);
            assert_eq!(reply["structuredContent"], expected);
            assert_eq!(
                serde_json::from_str::<Value>(reply["content"][0]["text"].as_str().unwrap())?,
                expected
            );
            assert!(operator_response(StatusCode::FORBIDDEN, body.as_bytes()).is_err());
        }
        assert!(operator_response(StatusCode::FORBIDDEN, b"").is_err());
        assert!(operator_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            br#"{"diagnostic":"unknown","message":"private"}"#
        )
        .is_err());
        Ok(())
    }

    #[test]
    fn ancestor_lookup_is_scoped_to_the_run_selection() -> Result<()> {
        let catalog: Value = serde_json::from_str(include_str!("catalog.json"))?;
        let key = "agents.find_ancestor";
        let item = &catalog[key];
        assert!(authorized(key, item, &json!({"actions":[],"tools":[key]})));
        assert!(!authorized(key, item, &json!({"actions":[],"tools":[]})));
        let schema = &item["schema"];
        let args = arguments(schema, json!({"capabilities":["message.send"]}))?;
        assert_eq!(args["delegatable"], false);
        assert!(arguments(schema, json!({"target":"peer","capabilities":[]})).is_err());
        assert!(arguments(schema, json!({"capabilities":[0]})).is_err());
        Ok(())
    }

    #[test]
    fn temporary_is_only_available_for_spawn() -> Result<()> {
        let catalog: Value = serde_json::from_str(include_str!("catalog.json"))?;
        let create = &catalog["agents.create_agent"]["schema"];
        let spawn = &catalog["agents.spawn"]["schema"];
        arguments(
            spawn,
            json!({"definition":{},"task":"review","temporary":true,"tools":[]}),
        )?;
        assert!(arguments(create, json!({"definition":{},"temporary":true})).is_err());
        assert!(arguments(
            spawn,
            json!({"definition":{},"task":"review","temporary":"true"})
        )
        .is_err());
        Ok(())
    }

    #[test]
    fn sharing_and_forwarding_are_scoped_to_their_actions() -> Result<()> {
        let catalog: Value = serde_json::from_str(include_str!("catalog.json"))?;
        let create = &catalog["agents.create_agent"]["schema"];
        let spawn = &catalog["agents.spawn"]["schema"];
        let send = &catalog["agents.send_message"]["schema"];
        arguments(
            create,
            json!({"name":"owl","definition":{"instructions":"review"},"access":{"message":5,"role":"user"}}),
        )?;
        arguments(
            send,
            json!({"target":"uid","subject":"review","body":"advice","forward":5}),
        )?;
        assert!(arguments(spawn, json!({"definition":{},"task":"review","access":{}})).is_err());
        Ok(())
    }

    #[test]
    fn intersection() {
        let catalog: Value = serde_json::from_str(include_str!("catalog.json")).unwrap();
        let k = "agents.spawn";
        let p = json!({"actions":["spawn"],"tools":[k]});
        assert!(authorized(k, &catalog[k], &p));
        assert!(!authorized(
            k,
            &catalog[k],
            &json!({"actions":[],"tools":[k]})
        ));
        assert!(!authorized(
            k,
            &catalog[k],
            &json!({"actions":["spawn"],"tools":[]})
        ));
        assert!(arguments(&catalog[k]["schema"], json!({"action":"cancel_run"})).is_err());
    }

    #[tokio::test]
    async fn shared_mcp_server_keeps_scheduled_catalogs_and_chat_independent() -> Result<()> {
        use tower::ServiceExt;
        let root = tempfile::tempdir()?;
        let archive = tempfile::tempdir()?;
        let permissions =
            json!({"actions":[],"tools":["memory.memory_append","memory.memory_read"]});
        let mut catalog: BTreeMap<String, Value> =
            serde_json::from_str(include_str!("catalog.json"))?;
        catalog.retain(|k, v| authorized(k, v, &permissions));
        let router = app(
            Tools {
                authority: "test:12345".into(),
                catalog,
                permissions,
                extensions: BTreeMap::new(),
                memory: Some(Mutex::new(memory::Memory {
                    root: root.path().into(),
                    archive: archive.path().into(),
                    task: "chat".into(),
                })),
                adapter: None,
                metrics: Default::default(),
            },
            None,
        );
        let request = |scope: Option<(uuid::Uuid, &str)>, params: Value| {
            let mut req = Request::post("/mcp/memory")
                .header("Content-Type", "application/json")
                .header("Host", "test:12345");
            if let Some((id, tool)) = scope {
                req = req
                    .header("X-Grove-Run", id.to_string())
                    .header("X-Grove-Tools", json!([tool]).to_string());
            }
            let method = if params.is_null() {
                "tools/list"
            } else {
                "tools/call"
            };
            let req = req
                .body(Body::from(
                    json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}).to_string(),
                ))
                .unwrap();
            let service = router.clone();
            async move {
                let r = service.oneshot(req).await.unwrap();
                let body: Value =
                    serde_json::from_slice(&to_bytes(r.into_body(), 100000).await.unwrap())
                        .unwrap();
                body["result"].clone()
            }
        };
        let writer = Some((uuid::Uuid::new_v4(), "memory_append"));
        let reader = Some((uuid::Uuid::new_v4(), "memory_read"));
        let (a, b, chat) = tokio::join!(
            request(writer, Value::Null),
            request(reader, Value::Null),
            request(None, Value::Null)
        );
        for (list, want) in [
            (a, vec!["memory_append"]),
            (b, vec!["memory_read"]),
            (chat, vec!["memory_append", "memory_read"]),
        ] {
            let names: Vec<_> = list["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v["name"].as_str().unwrap())
                .collect();
            assert_eq!(names, want);
        }
        let append = json!({"name":"memory_append","arguments":{"path":"test.md","text":"once"}});
        let read = json!({"name":"memory_read","arguments":{"path":"test.md"}});
        assert_eq!(request(writer, append.clone()).await["isError"], false);
        assert_eq!(request(reader, append).await["isError"], true);
        assert_eq!(request(writer, read.clone()).await["isError"], true);
        assert_eq!(request(reader, read.clone()).await["isError"], false);
        assert_eq!(request(None, read).await["isError"], false);
        assert_eq!(
            std::fs::read_to_string(root.path().join("test.md"))?,
            "once"
        );
        Ok(())
    }

    #[tokio::test]
    async fn dispatch_matches_discovery() -> Result<()> {
        use tower::ServiceExt;
        let tmp = tempfile::tempdir()?;
        let permissions = json!({"actions":["spawn"],"tools":["memory.memory_append"]});
        let mut catalog: BTreeMap<String, Value> =
            serde_json::from_str(include_str!("catalog.json"))?;
        catalog.retain(|k, v| authorized(k, v, &permissions));
        let history_dir = tempfile::tempdir()?;
        let m = memory::Memory {
            root: tmp.path().into(),
            archive: history_dir.path().into(),
            task: "testing".into(),
        };
        let log_dir = tempfile::tempdir()?;
        let log = audit::Audit::open(
            log_dir.path(),
            "alice",
            &uuid::Uuid::new_v4().to_string(),
            "core",
        )?;
        let router = app(
            Tools {
                authority: "test:12345".into(),
                catalog,
                permissions,
                extensions: BTreeMap::new(),
                memory: Some(Mutex::new(m)),
                adapter: None,
                metrics: Default::default(),
            },
            Some(log.clone()),
        );
        let query = |host: &str, method: &str, params: Value| {
            let req = Request::post("/mcp/memory")
                .header("Content-Type", "application/json")
                .header("Host", host)
                .body(Body::from(
                    json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}).to_string(),
                ))
                .unwrap();
            router.clone().oneshot(req)
        };
        assert_eq!(
            query("other:12345", "tools/list", json!({}))
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        let invoke = |name: &str| {
            query(
                "test:12345",
                "tools/call",
                json!({"name":name,"arguments":{"path":"test.md","text":"hello"}}),
            )
        };
        let decode = |r: Response| async move {
            serde_json::from_slice::<Value>(&to_bytes(r.into_body(), 10000).await.unwrap()).unwrap()
        };
        let invocation = uuid::Uuid::new_v4().to_string();
        let scoped = |selection: &str, method: &str| {
            let req=Request::post("/mcp/memory").header("Content-Type","application/json")
                .header("Host","test:12345").header("X-Grove-Run",&invocation)
                .header("X-Grove-Tools", selection)
                .body(Body::from(json!({"id":2,"method":method,"params":{"name":"memory_append","arguments":{"path":"test.md","text":"hidden"}}}).to_string())).unwrap();
            router.clone().oneshot(req)
        };
        assert_eq!(
            decode(scoped("[]", "tools/list").await?).await["result"]["tools"],
            json!([])
        );
        assert_eq!(
            decode(scoped(r#"["memory_append","memory_write"]"#, "tools/list").await?).await
                ["result"]["tools"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let list = decode(query("test:12345", "tools/list", json!({})).await?).await;
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 1);
        assert_eq!(
            decode(invoke("memory_write").await?).await["result"]["isError"],
            true
        );
        assert!(!tmp.path().join("test.md").exists());
        assert_eq!(
            decode(invoke("memory_append").await?).await["result"]["isError"],
            false
        );
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("test.md"))?,
            "hello"
        );
        assert_eq!(
            decode(scoped("[]", "tools/call").await?).await["result"]["isError"],
            true
        );
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("test.md"))?,
            "hello"
        );
        let raw =
            std::fs::read_to_string(std::fs::read_dir(log_dir.path())?.next().unwrap()?.path())?;
        let events: Vec<Value> = raw
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(events.len(), 6);
        assert_eq!(events[4]["invocationUid"], invocation);
        assert_eq!(events[5]["invocationUid"], invocation);
        assert_eq!(events[5]["status"], "failed");
        assert_eq!(events[0]["tool"], "memory_write");
        assert_eq!(events[1]["status"], "failed");
        assert_eq!(events[2]["arguments"]["path"], "test.md");
        assert_eq!(events[3]["status"], "completed");
        log.make_read_only(log_dir.path())?;
        assert_eq!(
            decode(invoke("memory_append").await?).await["result"]["isError"],
            false
        );
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("test.md"))?,
            "hellohello"
        );
        assert_eq!(log.statistics()["dropped_events_total"], 1);
        Ok(())
    }
}
