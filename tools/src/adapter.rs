//! A fixed, image-supplied site implementation. Only the host owns MCP/HTTP.
use super::*;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout, Command};

pub struct Adapter {
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Adapter {
    async fn read(&mut self) -> Result<Value> {
        let mut frame = Vec::new();
        let mut reader = (&mut self.output).take(4 << 20);
        reader.read_until(b'\n', &mut frame).await?;
        ensure!(frame.last() == Some(&b'\n'), "Missing adapter response");
        Ok(serde_json::from_slice(&frame)?)
    }

    pub async fn connect(
        cmd: &mut Command,
        groups: BTreeSet<String>,
        run: Option<Value>,
        authority: String,
    ) -> Result<(Tools, tokio::process::Child)> {
        let selection = match env::var("GROVE_TOOL_SELECTION") {
            Ok(value) => value,
            Err(env::VarError::NotPresent) => "null".into(),
            Err(error) => return Err(error.into()),
        };
        Self::connect_selected(cmd, groups, run, authority, &selection).await
    }

    async fn connect_selected(
        cmd: &mut Command,
        groups: BTreeSet<String>,
        run: Option<Value>,
        authority: String,
        selection: &str,
    ) -> Result<(Tools, tokio::process::Child)> {
        ensure!(
            !groups.contains("memory") && !groups.contains("agents"),
            "Reserved adapter group"
        );
        let agents = run.is_some();
        let permissions = match run {
            Some(p) => p,
            None => {
                let selected: Option<Vec<String>> = serde_json::from_str(selection)?;
                json!({"actions":[],"tools":selected})
            }
        };
        let mut child = cmd
            .env_remove("AGENT_OPERATOR_TOKEN")
            .env_remove("GROVE_OPERATOR_URL")
            .env("GROVE_TOOL_SELECTION", permissions["tools"].to_string())
            .env("MCP_TOOLS", serde_json::to_string(&groups)?)
            .env_remove("GROVE_AUDIT_SINK")
            .env_remove("ARCHIVE_AUTH")
            .env_remove("MEMORY_REMOTE")
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        let mut adapter = Self { input, output };
        let hello = timeout(Duration::from_secs(120), adapter.read()).await??;
        let mut catalog = BTreeMap::new();
        if agents {
            catalog = serde_json::from_str(include_str!("catalog.json"))?;
            catalog.retain(|key: &String, item| {
                key.starts_with("agents.") && authorized(key, item, &permissions)
            });
        }
        for (group, schemas) in hello["groups"].as_object().context("Missing groups")? {
            ensure!(
                groups.contains(group)
                    && !group.is_empty()
                    && group.bytes().all(|b| b.is_ascii_lowercase()),
                "Unexpected group"
            );
            for schema in schemas.as_array().context("Expected tool list")? {
                let name = schema["name"].as_str().context("Missing tool name")?;
                ensure!(!name.is_empty() && !name.contains('.'), "Invalid tool name");
                let key = format!("{group}.{name}");
                let item = json!({"schema":schema,"privileged":false});
                if authorized(&key, &item, &permissions) {
                    ensure!(catalog.insert(key, item).is_none(), "Duplicate tool");
                }
            }
        }
        Ok((
            Tools {
                authority,
                permissions,
                catalog,
                extensions: BTreeMap::new(),
                memory: None,
                adapter: Some(Mutex::new(Some(adapter))),
                metrics: Default::default(),
            },
            child,
        ))
    }

    pub async fn call(
        slot: &Mutex<Option<Self>>,
        group: &str,
        name: &str,
        args: Value,
        run: Option<uuid::Uuid>,
    ) -> Result<Value> {
        let mut guard = slot.lock().await;
        // Drop the stream on timeout/cancellation so no later caller can receive this reply.
        let mut adapter = guard.take().context("Adapter stopped")?;
        let id = uuid::Uuid::new_v4().to_string();
        let result = timeout(Duration::from_secs(90), async {
            let mut request = json!({"id":id,"group":group,"name":name,"arguments":args});
            if let Some(run) = run {
                request["invocationUid"] = json!(run.to_string());
            }
            let mut frame = serde_json::to_vec(&request)?;
            frame.push(b'\n');
            adapter.input.write_all(&frame).await?;
            let response = adapter.read().await?;
            ensure!(response["id"] == id, "Adapter response mismatch");
            Ok::<_, anyhow::Error>(response.get("result").context("Missing result")?.clone())
        })
        .await??;
        *guard = Some(adapter);
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn isolated_site_filters_discovery_and_dispatch() -> Result<()> {
        let mut cmd = Command::new("python3");
        cmd.args([
            "-u",
            "-c",
            r#"
import json,os,sys
assert json.loads(os.environ["GROVE_TOOL_SELECTION"]) == ["site.ping"]
print(json.dumps({"groups":{"site":[{"name":"ping"},{"name":"write"}]}}))
for line in sys.stdin:
    request = json.loads(line)
    assert request["name"] == "ping"
    print(json.dumps({"id":request["id"],"result":"pong"}))
"#,
        ]);
        let (tools, _child) = Adapter::connect_selected(
            &mut cmd,
            BTreeSet::from(["site".into()]),
            None,
            "test".into(),
            r#"["site.ping"]"#,
        )
        .await?;
        let state = Arc::new(tools);
        assert_eq!(state.catalog.len(), 1);
        for (group, tool) in [
            ("site", "write"),
            ("agents", "get_self"),
            ("memory", "memory_read"),
        ] {
            assert_eq!(
                execute(&state, group, tool, json!({}), Scope::default())
                    .await
                    .unwrap_err()
                    .to_string(),
                "Tool unavailable"
            );
        }
        assert_eq!(
            execute(&state, "site", "ping", json!({}), Scope::default()).await?,
            "pong"
        );
        Ok(())
    }

    #[tokio::test]
    async fn native_memory_coexists_with_a_site_adapter() -> Result<()> {
        let mut cmd = Command::new("python3");
        cmd.env("AGENT_OPERATOR_TOKEN", "placeholder")
            .env("GROVE_AUDIT_SINK", "private")
            .env("ARCHIVE_AUTH", "placeholder")
            .env("MEMORY_REMOTE", "private")
            .env("KNOWLEDGE_REMOTE", "shared")
            .args([
                "-u",
                "-c",
                r#"
import json, os, sys
assert "AGENT_OPERATOR_TOKEN" not in os.environ
assert "GROVE_AUDIT_SINK" not in os.environ
assert "ARCHIVE_AUTH" not in os.environ and "MEMORY_REMOTE" not in os.environ
assert os.environ["KNOWLEDGE_REMOTE"] == "shared"
assert json.loads(os.environ["MCP_TOOLS"]) == ["site"]
assert "site.ping" in json.loads(os.environ["GROVE_TOOL_SELECTION"])
print(json.dumps({"permissions":{"actions":["spawn"],"tools":None},
                  "groups":{"site":[{"name":"ping"},{"name":"hidden"}]}}))
for line in sys.stdin:
    r=json.loads(line)
    assert r["group"] == "site"
    print(json.dumps({"id":r["id"],"result":{"ok":True}}))
"#,
            ]);
        let (mut tools, _child) =
            Adapter::connect(&mut cmd, BTreeSet::from(["site".into()]), Some(json!({"actions":[],"tools":["agents.get_self","agents.spawn","site.ping","memory.memory_append","memory.memory_read"]})), "test".into()).await?;
        let history_dir = tempfile::tempdir()?;
        let dir = tempfile::tempdir()?;
        attach_memory(
            &mut tools,
            memory::Memory {
                root: dir.path().into(),
                archive: history_dir.path().into(),
                task: "fixture".into(),
            },
        )?;
        let state = Arc::new(tools);
        assert_eq!(state.catalog.len(), 4);
        assert!(state.catalog.contains_key("agents.get_self"));
        for key in ["site.hidden", "agents.spawn", "agents.get_run"] {
            assert!(!state.catalog.contains_key(key));
        }
        execute(
            &state,
            "memory",
            "memory_append",
            json!({"path":"task","text":"test"}),
            Scope::default(),
        )
        .await?;
        assert_eq!(
            execute(
                &state,
                "memory",
                "memory_read",
                json!({"path":"task"}),
                Scope::default()
            )
            .await?["text"],
            "test"
        );
        let schedule = || Scope {
            task: Some("briefing".into()),
            run: Some(uuid::Uuid::new_v4()),
            ..Default::default()
        };
        execute(
            &state,
            "memory",
            "memory_append",
            json!({"path":"task","text":"separate"}),
            schedule(),
        )
        .await?;
        assert_eq!(
            execute(
                &state,
                "memory",
                "memory_read",
                json!({"path":"task"}),
                schedule()
            )
            .await?["text"],
            "separate"
        );
        assert_eq!(
            execute(
                &state,
                "memory",
                "memory_read",
                json!({"path":"task"}),
                Scope::default()
            )
            .await?["text"],
            "test"
        );
        assert!(execute(
            &state,
            "memory",
            "memory_write",
            json!({"path":"task","text":"overwritten"}),
            Scope::default()
        )
        .await
        .is_err());
        assert_eq!(
            execute(&state, "site", "ping", json!({}), Scope::default()).await?["ok"],
            true
        );
        Ok(())
    }

    #[tokio::test]
    async fn reserved_groups_cannot_be_injected() {
        for group in ["agents", "memory"] {
            let mut cmd = Command::new("echo");
            cmd.arg(json!({"groups":{group:[]}}).to_string());
            assert!(
                Adapter::connect(&mut cmd, BTreeSet::new(), None, "test".into())
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn adapter_stream_stops_on_mismatched_response() -> Result<()> {
        let mut cmd = Command::new("python3");
        cmd.args([
            "-u",
            "-c",
            r#"
import json,sys
print(json.dumps({"groups":{"site":[{"name":"ping"}]}}))
for line in sys.stdin:
    print(json.dumps({"id":"wrong","result":{}}))
"#,
        ]);
        let (tools, _child) = Adapter::connect(
            &mut cmd,
            BTreeSet::from(["site".into()]),
            None,
            "test".into(),
        )
        .await?;
        let state = Arc::new(tools);
        assert!(!state.catalog.contains_key("agents.get_self"));
        for expected in ["Adapter response mismatch", "Adapter stopped"] {
            assert_eq!(
                execute(&state, "site", "ping", json!({}), Scope::default())
                    .await
                    .unwrap_err()
                    .to_string(),
                expected
            );
        }
        Ok(())
    }
}
