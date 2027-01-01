//! Append-only from the MCP dispatcher's perspective. Each mount belongs to a single
//! agent and peer. An unmatched start is an unknown outcome, never evidence of failure.
mod publisher;
mod s3;
mod storage;
use anyhow::{ensure, Result};
use serde_json::{json, Value};
use std::sync::atomic::Ordering::Relaxed;
use std::{
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    sync::{Arc, Mutex},
    time::Instant,
};
use uuid::Uuid;

#[derive(Clone)]
pub struct Audit {
    limit: u64,
    stats: Arc<storage::Stats>,
    queue: Arc<Mutex<Vec<storage::Pending>>>,
    slots: Arc<tokio::sync::Semaphore>,
    file: Arc<Mutex<Option<File>>>,
    root: std::path::PathBuf,
    changed: Arc<tokio::sync::Notify>,
    identity: Arc<Value>,
}
pub struct Call {
    invocation: Option<Uuid>,
    id: Uuid,
    start: Instant,
}

fn redact(v: &mut Value) {
    match v {
        Value::Object(map) => {
            for (name, value) in map {
                let key: String = name
                    .chars()
                    .filter(char::is_ascii_alphanumeric)
                    .map(|c| c.to_ascii_lowercase())
                    .collect();
                if [
                    "password",
                    "passwd",
                    "token",
                    "apikey",
                    "secret",
                    "authorization",
                    "cookie",
                    "privatekey",
                    "credential",
                    "passphrase",
                    "accesskey",
                    "bearer",
                ]
                .iter()
                .any(|part| key.contains(part))
                    || matches!(
                        key.as_str(),
                        "body"
                            | "text"
                            | "content"
                            | "message"
                            | "prompt"
                            | "instructions"
                            | "input"
                            | "query"
                            | "command"
                            | "headers"
                            | "url"
                            | "sessionid"
                            | "auth"
                            | "notes"
                            | "note"
                            | "description"
                            | "payload"
                            | "email"
                            | "subject"
                            | "patch"
                            | "markdown"
                            | "html"
                    )
                {
                    *value = json!("[redacted]");
                } else {
                    redact(value);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(redact),
        Value::String(s)
            if s.len() > 256
                || !s
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._:/-".contains(&b))
                || s.contains("://") =>
        {
            *s = "[redacted]".into();
        }
        _ => {}
    }
}

impl Audit {
    #[cfg(test)]
    pub fn make_read_only(&self, path: &Path) -> Result<()> {
        *self.file.lock().unwrap() = Some(File::open(path)?);
        Ok(())
    }

    pub fn configured() -> Result<Option<Self>> {
        if std::env::var("GROVE_AUDIT_ENABLED").as_deref() == Ok("false") {
            return Ok(None);
        }
        let log = Self::new(
            Path::new("/audit"),
            &std::env::var("GROVE_AUDIT_AGENT")?,
            &std::env::var("RUN_ID")?,
            &std::env::var("GROVE_AUDIT_PEER")?,
        )?;
        if publisher::start(log.clone()).is_err() {
            log.stats.failures.fetch_add(1, Relaxed);
            eprintln!("Audit publication unavailable. Retaining local records.");
        }
        Ok(Some(log))
    }

    #[cfg(test)]
    pub fn open(root: &Path, agent: &str, run: &str, peer: &str) -> Result<Self> {
        let log = Self::new(root, agent, run, peer)?;
        if log.active().try_exists()? {
            *log.file.lock().unwrap() = Some(log.open_file()?);
        }
        Ok(log)
    }

    fn new(root: &Path, agent: &str, run: &str, peer: &str) -> Result<Self> {
        ensure!(
            !agent.is_empty() && matches!(peer, "core" | "site"),
            "invalid audit identity"
        );
        let run = Uuid::parse_str(run)?;
        let log = Self {
            limit: storage::MAX_BYTES,
            stats: Default::default(),
            queue: Default::default(),
            slots: Arc::new(tokio::sync::Semaphore::new(storage::GROUP)),
            file: Arc::new(Mutex::new(None)),
            root: root.into(),
            changed: Default::default(),
            identity: Arc::new(json!({
                "agentUid":agent,"runUid":run.to_string(),"peer":peer
            })),
        };
        if log.inventory().is_err() {
            log.stats.files.store(storage::MAX_FILES + 1, Relaxed);
            eprintln!("Cannot account for audit storage");
        }
        Ok(log)
    }

    fn active(&self) -> std::path::PathBuf {
        self.root.join(format!(
            "{}.jsonl",
            self.identity["runUid"].as_str().unwrap()
        ))
    }
    fn open_file(&self) -> Result<File> {
        let mut file = OpenOptions::new()
            .read(true)
            .create(true)
            .append(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.active())?;
        ensure!(
            file.metadata()?.is_file() && file.metadata()?.nlink() == 1,
            "invalid audit file"
        );
        // Preserve a partial record after an abrupt stop, but never join it to a new event.
        if file.metadata()?.len() > 0 {
            file.seek(SeekFrom::End(-1))?;
            let mut last = [0];
            file.read_exact(&mut last)?;
            if last != [b'\n'] {
                ensure!(self.stats.bytes.load(Relaxed) < self.limit, "audit quota");
                file.write_all(b"\n")?;
                self.stats.bytes.fetch_add(1, Relaxed);
            }
        }

        Ok(file)
    }

    async fn record(&self, id: Uuid, mut event: Value) -> Result<()> {
        if event["invocationUid"].is_null() {
            event.as_object_mut().unwrap().remove("invocationUid");
        }
        event["identity"] = (*self.identity).clone();
        event["id"] = json!(id.to_string());
        event["at"] = json!(chrono::Utc::now().to_rfc3339());
        let mut bytes = serde_json::to_vec(&event)?;
        bytes.push(b'\n');
        let result = self.enqueue(bytes).await;
        if result.is_err() {
            self.stats.dropped.fetch_add(1, Relaxed);
        }
        result
    }
    #[cfg(test)]
    pub async fn start(&self, server: &str, tool: &str, args: &Value) -> Result<Call> {
        self.start_scoped(server, tool, args, None).await
    }
    pub async fn start_scoped(
        &self,
        server: &str,
        tool: &str,
        args: &Value,
        invocation: Option<Uuid>,
    ) -> Result<Call> {
        let id = Uuid::new_v4();
        let size = serde_json::to_vec(args)?.len();
        let mut arguments = if size <= 16_384 {
            let mut value = args.clone();
            redact(&mut value);
            value
        } else {
            json!({"omittedBytes":size})
        };
        if serde_json::to_vec(&arguments)?.len() > 16_384 {
            arguments = json!({"omittedBytes":size});
        }
        let server = server.chars().take(128).collect::<String>();
        let tool = tool.chars().take(128).collect::<String>();
        self.record(
            id,
            json!({"status":"started","invocationUid":invocation.map(|v|v.to_string()),"server":server,"tool":tool,"arguments":arguments}),
        )
        .await?;
        Ok(Call {
            invocation,
            id,
            start: Instant::now(),
        })
    }
    pub async fn finish(&self, call: Call, outcome: &str) -> Result<()> {
        self.record(
            call.id,
            json!({"invocationUid":call.invocation.map(|v|v.to_string()),"status":if outcome=="ok" {"completed"} else {"failed"},
            "outcome":outcome,"durationUs":call.start.elapsed().as_micros() as u64}),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn free_text_and_nested_credentials_are_masked_before_persistence() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let log = Audit::new(dir.path(), "one", &Uuid::new_v4().to_string(), "core")?;
        let args = json!({
            "target": "device.lamp", "enabled": true, "level": 10,
            "nested": [{"Api.Key":"hidden1","message":"hidden2","headers":{"X":"hidden3"}}],
            "values": ["Bearer hidden4", "https://example.invalid/hidden5", "hidden6@example.org"],
            "text":"hidden7","patch":"hidden8","notes":"hidden9"
        });
        log.start("group", "change", &args).await?;
        let raw = std::fs::read_to_string(log.active())?;
        assert!(!raw.contains("hidden"));
        let event: Value = serde_json::from_str(&raw)?;
        assert_eq!(event["arguments"]["target"], "device.lamp");
        assert_eq!(event["arguments"]["enabled"], true);
        assert_eq!(event["arguments"]["level"], 10);
        assert_eq!(args["text"], "hidden7");
        Ok(())
    }

    #[tokio::test]
    async fn rejects_links_and_bounds_large_inputs() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let run = Uuid::new_v4().to_string();
        let path = dir.path().join(format!("{run}.jsonl"));
        let open = || Audit::open(dir.path(), "alice", &run, "core");
        open()?
            .start("s", "t", &json!({"text":"a".repeat(20000)}))
            .await?;
        assert!(std::fs::read_to_string(&path)?.contains("omittedBytes"));
        std::fs::hard_link(&path, dir.path().join("alias"))?;
        assert!(open().is_err());
        std::fs::remove_file(&path)?;
        std::os::unix::fs::symlink(dir.path().join("alias"), &path)?;
        assert!(open().is_err());
        Ok(())
    }
    #[tokio::test]
    async fn restart_preserves_uncertain_outcomes_and_filters_credentials() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let run = Uuid::new_v4().to_string();
        let open = || Audit::open(dir.path(), "alice", &run, "site");
        let first = open()?;
        first
            .start(
                "test",
                "write",
                &json!({"items":[{"api_key":"sensitive","name":"x"}]}),
            )
            .await?;
        drop(first);
        let next = open()?;
        let call = next.start("test", "read", &json!({})).await?;
        next.finish(call, "error").await?;
        let raw = std::fs::read_to_string(dir.path().join(format!("{run}.jsonl")))?;
        assert!(!raw.contains("sensitive"));
        let events: Vec<Value> = raw
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        assert_eq!(events.len(), 3);
        assert_eq!(events[0]["arguments"]["items"][0]["name"], "x");
        assert_ne!(events[0]["id"], events[1]["id"]);
        assert_eq!(events[1]["id"], events[2]["id"]);
        assert_eq!(events[2]["status"], "failed");
        assert_eq!(events[2]["identity"]["runUid"], run);
        Ok(())
    }
}
