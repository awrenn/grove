//! Sealed batches stay on disk until the backend acknowledges them.
use super::*;
use std::{env, fs, path::PathBuf, time::Duration};
use tokio::time::sleep;

pub(super) trait Sink: Send + Sync {
    fn submit(
        &self,
        batch: &str,
        bytes: &[u8],
    ) -> impl std::future::Future<Output = Result<()>> + Send;
}

fn batch_name(path: &Path) -> Option<(&str, Option<&str>)> {
    let stem = path.file_stem()?.to_str()?;
    let (run, batch) = stem
        .split_once('.')
        .map_or((stem, None), |(r, b)| (r, Some(b)));
    if Uuid::parse_str(run).ok()?.to_string() != run {
        return None;
    }
    if let Some(b) = batch {
        Uuid::parse_str(b).ok()?;
    }
    Some((run, batch))
}

fn seal(log: &Audit) -> Result<(Vec<PathBuf>, bool)> {
    let mut writer = log
        .file
        .lock()
        .map_err(|_| anyhow::anyhow!("audit unavailable"))?;
    // Finish enumeration before rotating files. Some filesystems expose the
    // new name a second time if renamed while the directory cursor is open.
    let mut paths = Vec::new();
    for item in fs::read_dir(&log.root)? {
        let path = item?.path();
        if path.extension().is_some_and(|e| e == "jsonl") {
            paths.push(path);
            if paths.len() == 32 {
                break;
            }
        }
    }
    // Count scanned entries, including quarantines, so a full page of bad
    // files never leaves valid work waiting for another incoming call.
    let more = paths.len() == 32;
    let changed = !paths.is_empty();
    let mut files = vec![];
    for path in paths {
        let name = batch_name(&path);
        let meta = fs::symlink_metadata(&path)?;
        if path == log.active() {
            writer.take();
        }
        let Some((run, sealed)) =
            name.filter(|_| meta.is_file() && meta.nlink() == 1 && meta.len() <= 2 * 1024 * 1024)
        else {
            log.quarantine(&path)?;
            continue;
        };
        if sealed.is_some() {
            files.push(path);
        } else {
            let dest = log.root.join(format!("{run}.{}.jsonl", Uuid::new_v4()));
            fs::rename(&path, &dest)?;
            files.push(dest);
        }
    }
    if changed {
        File::open(&log.root)?.sync_all()?;
    }
    Ok((files, more))
}

async fn publish(log: Audit, sink: &impl Sink) -> Result<bool> {
    let result = publish_pending(log.clone(), sink).await;
    if result.is_err() {
        log.stats.failures.fetch_add(1, Relaxed);
    }
    result
}

async fn publish_pending(log: Audit, sink: &impl Sink) -> Result<bool> {
    let current = log.clone();
    let (files, more) = tokio::task::spawn_blocking(move || seal(&current)).await??;
    for path in files {
        let stem = path.file_stem().unwrap().to_str().unwrap();
        let (run, batch) = stem.split_once('.').unwrap();
        let mut f = tokio::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
            .await?;
        let meta = f.metadata().await?;
        ensure!(
            meta.is_file() && meta.nlink() == 1 && meta.len() <= 2 * 1024 * 1024,
            "invalid audit batch"
        );
        let mut buf = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut f, &mut buf).await?;
        let mut identity = (*log.identity).clone();
        identity["runUid"] = json!(run);
        let mut valid = Vec::new();
        for line in buf.split_inclusive(|b| *b == b'\n') {
            let Ok(event) = serde_json::from_slice::<Value>(line) else {
                continue;
            };
            let id = &event["identity"];
            if event["at"]
                .as_str()
                .is_some_and(|at| chrono::DateTime::parse_from_rfc3339(at).is_ok())
                && id == &identity
            {
                valid.extend_from_slice(line);
            }
        }
        if !valid.is_empty() {
            sink.submit(batch, &valid).await?;
        }
        let invalid = valid.len() != buf.len();
        let current = log.clone();
        tokio::task::spawn_blocking(move || current.retire(&path, meta.len(), invalid)).await??;
        if invalid {
            eprintln!("Audit batch contained invalid records. Original retained locally.");
        }
        if !valid.is_empty() {
            log.stats.delivered.fetch_add(1, Relaxed);
        }
    }
    Ok(more)
}
pub(super) fn start(log: Audit) -> Result<()> {
    let Ok(raw) = env::var("GROVE_AUDIT_SINK") else {
        return Ok(());
    };
    let v: Value = serde_json::from_str(&raw)?;
    let sink = match v["type"].as_str() {
        Some("s3") => super::s3::S3::new(&v)?,
        _ => anyhow::bail!("unknown audit backend"),
    };
    run(log, sink);
    Ok(())
}

fn run(log: Audit, sink: impl Sink + 'static) {
    tokio::spawn(async move {
        let mut retry = 1;
        loop {
            match publish(log.clone(), &sink).await {
                Ok(more) => {
                    retry = 1;
                    if !more {
                        log.changed.notified().await;
                        sleep(Duration::from_millis(500)).await;
                    }
                }
                Err(_) => {
                    if retry == 1 {
                        eprintln!("Audit publication pending. Local records retained.");
                    }
                    sleep(Duration::from_secs(retry)).await;
                    retry = (retry * 2).min(60);
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn quarantine_bad_batches_and_drain_across_restarts() -> Result<()> {
        struct Healthy;
        impl Sink for Healthy {
            async fn submit(&self, _: &str, bytes: &[u8]) -> Result<()> {
                assert_eq!(
                    bytes
                        .split(|b| *b == b'\n')
                        .filter(|l| !l.is_empty())
                        .count(),
                    1
                );
                Ok(())
            }
        }
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        for n in 0..32 {
            fs::write(root.join(format!("bad-{n}.jsonl")), b"bad")?;
        }
        let run = Uuid::new_v4().to_string();
        fs::write(root.join(format!("{run}.bad.jsonl")), b"bad")?;
        fs::write(root.join("bad-0.invalid"), b"existing")?;
        let first = Audit::new(root, "alice", &run, "core")?;
        while publish(first.clone(), &Healthy).await? {}
        assert_eq!(first.statistics()["invalid_files"], 34);
        assert_eq!(fs::read(root.join("bad-0.invalid"))?, b"existing");
        first.start("memory", "read", &json!({})).await?;
        drop(first);

        fs::write(root.join("other.jsonl"), b"bad")?;
        let second = Audit::new(root, "alice", &Uuid::new_v4().to_string(), "core")?;
        second.start("memory", "read", &json!({})).await?;
        while publish(second.clone(), &Healthy).await? {}
        let stats = second.statistics();
        assert_eq!(stats["delivered_batches_total"], 2);
        assert_eq!(stats["invalid_files"], 35);
        assert_eq!(stats["spool_files"], 35);
        assert_eq!(stats["spool_bytes"], 34 * 3 + 8);
        assert_eq!(stats["publish_failures_total"], 0);
        Ok(())
    }

    #[tokio::test]
    async fn retry_preserves_batch_identity_and_filters_foreign_records() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let run = Uuid::new_v4().to_string();
        let log = Audit::open(root, "alice", &run, "site")?;
        let call = log.start("light", "set", &json!({"state":"on"})).await?;
        log.finish(call, "ok").await?;
        let mut f = OpenOptions::new().append(true).open(log.active())?;
        writeln!(
            f,
            "{}",
            json!({"identity":{"agentUid":"bob","runUid":run,"peer":"site"}})
        )?;
        writeln!(f, "{}", json!({"identity": *log.identity, "at":"invalid"}))?;
        f.write_all(b"{")?;
        drop(f);
        #[derive(Default)]
        struct Retry(Mutex<Vec<(String, Vec<u8>)>>);
        impl Sink for Retry {
            async fn submit(&self, batch: &str, bytes: &[u8]) -> Result<()> {
                let mut attempts = self.0.lock().unwrap();
                attempts.push((batch.to_string(), bytes.to_vec()));
                ensure!(attempts.len() > 1, "unavailable");
                Ok(())
            }
        }
        let sink = Retry::default();
        assert!(publish(log.clone(), &sink).await.is_err());
        assert_eq!(log.statistics()["publish_failures_total"], 1);
        assert_eq!(log.statistics()["delivered_batches_total"], 0);
        assert_eq!(log.statistics()["spool_files"], 1);
        drop(log);

        let next = Audit::new(root, "alice", &Uuid::new_v4().to_string(), "site")?;
        publish(next.clone(), &sink).await?;
        assert_eq!(next.statistics()["invalid_files"], 1);
        assert_eq!(next.statistics()["delivered_batches_total"], 1);
        let retained = next.statistics()["spool_bytes"].clone();
        {
            let attempts = sink.0.lock().unwrap();
            assert_eq!(attempts.len(), 2);
            assert_eq!(attempts[0], attempts[1]);
            let payload = std::str::from_utf8(&attempts[1].1)?;
            assert_eq!(payload.lines().count(), 2);
            assert!(payload.contains(&run) && !payload.contains("bob"));
        }
        assert!(fs::read_dir(root)?.any(|e| e
            .unwrap()
            .path()
            .extension()
            .is_some_and(|s| s == "invalid")));
        next.start("agent", "read", &json!({})).await?;
        publish(next.clone(), &sink).await?;
        assert!(seal(&next)?.0.is_empty());
        assert_eq!(next.statistics()["spool_bytes"], retained);
        assert_eq!(next.statistics()["spool_files"], 1);
        assert_eq!(next.statistics()["delivered_batches_total"], 2);
        Ok(())
    }
}
