//! One writer per private tools mount. Scans are limited to startup and
//! recovery from an interrupted write. Scrapes only read counters.
use super::*;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

pub(super) const MAX_FILES: u64 = 4096;
pub(super) const MAX_BYTES: u64 = 64 * 1024 * 1024;
const SEGMENT: u64 = 1024 * 1024;
pub(super) const GROUP: usize = 32;

#[derive(Default)]
pub(super) struct Stats {
    pub bytes: AtomicU64,
    pub files: AtomicU64,
    pub invalid: AtomicU64,
    pub dropped: AtomicU64,
    pub failures: AtomicU64,
    pub delivered: AtomicU64,
    pub flushes: AtomicU64,
}

pub(super) type Pending = (
    Vec<u8>,
    tokio::sync::oneshot::Sender<bool>,
    tokio::sync::OwnedSemaphorePermit,
);

impl Audit {
    pub fn statistics(&self) -> Value {
        let s = &self.stats;
        json!({
            "spool_bytes": s.bytes.load(Relaxed),
            "spool_files": s.files.load(Relaxed),
            "invalid_files": s.invalid.load(Relaxed),
            "dropped_events_total": s.dropped.load(Relaxed),
            "publish_failures_total": s.failures.load(Relaxed),
            "delivered_batches_total": s.delivered.load(Relaxed),
            "flushes_total": s.flushes.load(Relaxed),
        })
    }

    pub(super) fn inventory(&self) -> Result<()> {
        let (mut bytes, mut files, mut invalid) = (0u64, 0, 0);
        for item in std::fs::read_dir(&self.root)? {
            let item = item?;
            let path = item.path();
            match path.extension().and_then(|e| e.to_str()) {
                Some("jsonl") => (),
                Some("invalid") => invalid += 1,
                _ => continue,
            }
            bytes = bytes.saturating_add(item.metadata()?.len());
            files += 1;
            if files > MAX_FILES {
                break;
            }
        }
        self.stats.bytes.store(bytes, Relaxed);
        self.stats.files.store(files, Relaxed);
        self.stats.invalid.store(invalid, Relaxed);
        Ok(())
    }

    // Caller holds the writer lock. Keep the original bytes and quota charge.
    pub(super) fn quarantine(&self, path: &Path) -> Result<()> {
        let dest = self.root.join(format!("{}.invalid", Uuid::new_v4()));
        std::fs::rename(path, dest)?;
        self.stats.invalid.fetch_add(1, Relaxed);
        Ok(())
    }

    pub(super) fn retire(&self, path: &Path, len: u64, invalid: bool) -> Result<()> {
        let _guard = self
            .file
            .lock()
            .map_err(|_| anyhow::anyhow!("audit unavailable"))?;
        if invalid {
            self.quarantine(path)?;
            File::open(&self.root)?.sync_all()?;
        } else {
            std::fs::remove_file(path)?;
            if self.stats.files.load(Relaxed) > MAX_FILES {
                self.inventory()?;
            } else {
                self.stats.files.fetch_sub(1, Relaxed);
                self.stats.bytes.fetch_sub(len, Relaxed);
            }
        }
        Ok(())
    }

    // No timer on the request path. Calls queued behind an in-flight sync
    // share the next sync, including its failure.
    pub(super) async fn enqueue(&self, bytes: Vec<u8>) -> Result<()> {
        let permit = self.slots.clone().acquire_owned().await?;
        let (tx, rx) = tokio::sync::oneshot::channel();
        let first = {
            let mut queue = self
                .queue
                .lock()
                .map_err(|_| anyhow::anyhow!("audit queue"))?;
            queue.push((bytes, tx, permit));
            queue.len() == 1
        };
        if first {
            let log = self.clone();
            tokio::task::spawn_blocking(move || {
                let mut guard = log.file.lock().unwrap_or_else(|e| e.into_inner());
                let pending =
                    std::mem::take(&mut *log.queue.lock().unwrap_or_else(|e| e.into_inner()));
                let written = log.commit(&mut guard, &pending).unwrap_or(0);
                for (i, (_, reply, _)) in pending.into_iter().enumerate() {
                    let _ = reply.send(i < written);
                }
            });
        }
        ensure!(rx.await?, "audit write unavailable");
        Ok(())
    }

    fn commit(&self, guard: &mut Option<File>, pending: &[Pending]) -> Result<usize> {
        let files = self.stats.files.load(Relaxed);
        if files > MAX_FILES
            || (files == MAX_FILES && guard.is_none() && !self.active().try_exists()?)
        {
            return Ok(0);
        }
        let room = self.limit.saturating_sub(self.stats.bytes.load(Relaxed));
        let mut data = Vec::new();
        let mut count = 0;
        for (line, _, _) in pending {
            if (data.len() + line.len()) as u64 > room {
                break;
            }
            data.extend_from_slice(line);
            count += 1;
        }
        if count == 0 {
            return Ok(0);
        }
        let result = self.append(guard, &data);
        if result.is_err() {
            guard.take();
            self.stats.files.store(MAX_FILES + 1, Relaxed);
            let _ = self.inventory();
        }
        result?;
        self.changed.notify_one();
        Ok(count)
    }

    fn append(&self, guard: &mut Option<File>, data: &[u8]) -> Result<()> {
        let opening = guard.is_none();
        if opening {
            let existing = self.active().try_exists()?;
            ensure!(
                existing || self.stats.files.load(Relaxed) < MAX_FILES,
                "audit file limit"
            );
            *guard = Some(self.open_file()?);
            if !existing {
                self.stats.files.fetch_add(1, Relaxed);
            }
        }
        ensure!(
            self.stats.bytes.load(Relaxed) + data.len() as u64 <= self.limit,
            "audit quota"
        );
        let f = guard.as_mut().unwrap();
        let len = f.metadata()?.len();
        f.write_all(data)?;
        f.sync_data()?;
        self.stats.flushes.fetch_add(1, Relaxed);
        self.stats.bytes.fetch_add(data.len() as u64, Relaxed);
        if len + data.len() as u64 >= SEGMENT {
            let path = self.active();
            std::fs::rename(
                &path,
                path.with_extension(format!("{}.jsonl", Uuid::new_v4())),
            )?;
            guard.take();
        }
        if opening || guard.is_none() {
            File::open(&self.root)?.sync_all()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn full_spool_preserves_records_and_recovers_after_delivery() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let other = tempfile::tempdir()?;
        let run = Uuid::new_v4().to_string();
        let mut log = Audit::new(dir.path(), "one", &run, "core")?;
        log.limit = 512;
        let call = log.start("s", "t", &json!({})).await?;
        let saved = std::fs::read(log.active())?;
        let other_log = Audit::new(other.path(), "two", &run, "core")?;
        assert!(log
            .start("s", "t", &json!({"arg":"x".repeat(240)}))
            .await
            .is_err());
        assert_eq!(saved, std::fs::read(log.active())?);
        assert_eq!(log.statistics()["dropped_events_total"], 1);
        assert_eq!(log.statistics()["spool_bytes"], saved.len());
        other_log.start("s", "t", &json!({})).await?;
        let neighbor = std::fs::read(other_log.active())?;
        log.finish(call, "ok").await?;
        let size = log.active().metadata()?.len();
        assert!(size <= log.limit);
        drop(log);
        let mut next = Audit::new(dir.path(), "one", &Uuid::new_v4().to_string(), "core")?;
        next.limit = 512;
        assert_eq!(next.statistics()["spool_bytes"], size);
        assert!(next.start("s", "t", &json!({})).await.is_err());
        assert!(!next.active().exists());
        next.retire(&dir.path().join(format!("{run}.jsonl")), size, false)?;
        next.start("s", "t", &json!({})).await?;
        assert_eq!(next.statistics()["spool_files"], 1);
        assert_eq!(std::fs::read(other_log.active())?, neighbor);
        Ok(())
    }

    #[tokio::test]
    async fn quarantined_files_count_toward_file_limit_even_when_small() -> Result<()> {
        let dir = tempfile::tempdir()?;
        for i in 0..MAX_FILES {
            File::create(dir.path().join(format!("{i}.invalid")))?;
        }
        let log = Audit::new(dir.path(), "one", &Uuid::new_v4().to_string(), "core")?;
        assert_eq!(log.statistics()["invalid_files"], MAX_FILES);
        assert_eq!(log.statistics()["spool_bytes"], 0);
        assert!(log.start("s", "t", &json!({})).await.is_err());
        assert!(!log.active().exists());
        assert_eq!(log.statistics()["dropped_events_total"], 1);
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_records_share_a_flush_before_acknowledgement() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let log = Audit::new(dir.path(), "one", &Uuid::new_v4().to_string(), "core")?;
        // Pause the blocking writer until the entire burst is queued.
        let (ready, wait) = tokio::sync::oneshot::channel();
        let (release, go) = std::sync::mpsc::channel();
        let lock = log.file.clone();
        let blocker = tokio::task::spawn_blocking(move || {
            let _guard = lock.lock().unwrap();
            ready.send(()).unwrap();
            go.recv().unwrap();
        });
        wait.await?;
        let mut tasks = tokio::task::JoinSet::new();
        for i in 0..GROUP {
            let copy = log.clone();
            tasks.spawn(async move { copy.start("s", "t", &json!({"i":i})).await });
        }
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while log.queue.lock().unwrap().len() < GROUP {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        assert!(tasks.try_join_next().is_none());
        release.send(())?;
        blocker.await?;
        while let Some(result) = tasks.join_next().await {
            result??;
        }
        assert_eq!(log.statistics()["flushes_total"], 1);
        let lines = std::fs::read_to_string(log.active())?;
        assert_eq!(lines.lines().count(), GROUP);
        assert_eq!(log.statistics()["spool_bytes"], lines.len());
        Ok(())
    }
}
