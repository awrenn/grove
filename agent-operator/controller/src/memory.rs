//! Markdown snapshots. Private archive readers never get a write handle.
//! Each directory has one writer. Readers use immutable Git snapshots.
use crate::resources::{hash, Documents};
use anyhow::{ensure, Context, Result};
use git2::{ObjectType, Oid, Repository, Signature};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use uuid::Uuid;

const MAIN: &str = "refs/heads/main";

pub struct MemoryStore(Repository);
impl MemoryStore {
    pub fn open(path: &Path) -> Result<Self> {
        ensure!(!path.is_symlink(), "invalid store");
        Ok(Self(Repository::open_bare(path)?))
    }
    fn head(&self) -> Result<git2::Commit<'_>> {
        Ok(self.0.find_reference(MAIN)?.peel_to_commit()?)
    }
    pub fn snapshot(&self) -> Result<Documents> {
        let tree = self.head()?.tree()?;
        let mut docs = Documents::new();
        let mut valid = true;
        tree.walk(git2::TreeWalkMode::PreOrder, |prefix, entry| {
            if entry.kind() == Some(ObjectType::Tree) {
                return git2::TreeWalkResult::Ok;
            }
            if entry.filemode() == 0o100644 {
                if let Some((name, blob)) = entry.name().zip(self.0.find_blob(entry.id()).ok()) {
                    if name.ends_with(".md") {
                        if let Ok(body) = std::str::from_utf8(blob.content()) {
                            docs.insert(format!("{prefix}{name}"), body.to_owned());
                            return git2::TreeWalkResult::Ok;
                        }
                    }
                }
            }
            valid = false;
            git2::TreeWalkResult::Abort
        })?;
        ensure!(valid, "invalid Markdown archive");
        Ok(docs)
    }
    fn read(&self, tree: &git2::Tree<'_>, path: &str) -> Result<Option<String>> {
        let Some(entry) = tree.get_name(path) else {
            return Ok(None);
        };
        ensure!(entry.filemode() == 0o100644, "expected document");
        Ok(Some(
            std::str::from_utf8(self.0.find_blob(entry.id())?.content())?.to_owned(),
        ))
    }
}

#[derive(Clone)]
pub struct SharedStore {
    path: PathBuf,
    writer: tokio::sync::mpsc::Sender<Box<dyn FnOnce() + Send>>,
    #[cfg(test)]
    pub _temp: Option<std::sync::Arc<tempfile::TempDir>>,
}
impl SharedStore {
    fn commit(
        store: &MemoryStore,
        parent: Option<&git2::Commit<'_>>,
        tree: Oid,
        meta: Value,
    ) -> Result<Oid> {
        let author = Signature::now("memory-archive", "memory-archive@agents.invalid")?;
        let parents: Vec<_> = parent.into_iter().collect();
        Ok(store.0.commit(
            Some(MAIN),
            &author,
            &author,
            &meta.to_string(),
            &store.0.find_tree(tree)?,
            &parents,
        )?)
    }
    fn key(id: &str) -> Result<String> {
        ensure!(Uuid::parse_str(id)?.to_string() == id, "invalid identity");
        Ok(format!("{}.md", crate::identity::storage(id)))
    }
    /// Do not serve a newly initialized empty store after loss of an existing repository.
    pub fn directory(db: &Connection, path: PathBuf, root: &str) -> Result<Self> {
        let tx = db.unchecked_transaction()?;
        tx.execute_batch("CREATE TABLE IF NOT EXISTS memory_stores(name TEXT PRIMARY KEY, initial TEXT NOT NULL)")?;
        let initial: Option<String> = tx
            .query_row(
                "SELECT initial FROM memory_stores WHERE name='directory'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(initial) = initial {
            let store = MemoryStore::open(&path)?;
            let tip = store.head()?.id();
            let base = Oid::from_str(&initial)?;
            ensure!(
                tip == base || store.0.graph_descendant_of(tip, base)?,
                "directory ancestry changed"
            );
        } else {
            // The tools subPath mount can create the empty directory first.
            ensure!(!path.is_symlink(), "invalid directory store");
            let store = if !path.try_exists()? || path.read_dir()?.next().is_none() {
                MemoryStore(Repository::init_bare(&path)?)
            } else {
                MemoryStore::open(&path)?
            };
            let meta = json!({"action":"initialize","root":root});
            store.0.set_head(MAIN)?;
            if store.0.references()?.next().is_none() {
                let builder = store.0.treebuilder(None)?;
                Self::commit(&store, None, builder.write()?, meta.clone())?;
            }
            let head = store.head()?;
            ensure!(
                head.parent_count() == 0
                    && head.message() == Some(meta.to_string().as_str())
                    && store.snapshot()?.is_empty(),
                "unexpected initial directory state"
            );
            tx.execute(
                "INSERT INTO memory_stores VALUES('directory',?)",
                [head.id().to_string()],
            )?;
        }
        tx.commit()?;
        // All entries share one Git branch. A single writer orders changes
        // across agents, even if a client disconnects after admission.
        let (writer, mut jobs) = tokio::sync::mpsc::channel::<Box<dyn FnOnce() + Send>>(128);
        std::thread::Builder::new()
            .name("directory-writer".into())
            .spawn(move || {
                while let Some(job) = jobs.blocking_recv() {
                    job();
                }
            })?;
        Ok(Self {
            path,
            writer,
            #[cfg(test)]
            _temp: None,
        })
    }
    pub fn snapshot(&self) -> Result<Documents> {
        MemoryStore::open(&self.path)?.snapshot()
    }
    pub fn get(&self, id: &str) -> Result<Option<String>> {
        let store = MemoryStore::open(&self.path)?;
        let tree = store.head()?.tree()?;
        store.read(&tree, &Self::key(id)?)
    }
    pub fn enqueue(
        &self,
        id: &str,
        body: Option<&str>,
        expected: Option<&str>,
        actor: &str,
        run: &str,
    ) -> Result<tokio::sync::oneshot::Receiver<Result<Value>>> {
        let (reply, result) = tokio::sync::oneshot::channel();
        let store = self.clone();
        let (id, actor, run) = (id.to_owned(), actor.to_owned(), run.to_owned());
        let (body, expected) = (body.map(str::to_owned), expected.map(str::to_owned));
        self.writer
            .try_send(Box::new(move || {
                let _ = reply.send(store.change(
                    &id,
                    body.as_deref(),
                    expected.as_deref(),
                    &actor,
                    &run,
                ));
            }))
            .map_err(|_| anyhow::anyhow!("directory writer unavailable"))?;
        Ok(result)
    }
    fn change(
        &self,
        id: &str,
        body: Option<&str>,
        expected: Option<&str>,
        actor: &str,
        run: &str,
    ) -> Result<Value> {
        let key = Self::key(id)?;
        let store = MemoryStore::open(&self.path)?;
        let head = store.head()?;
        let tree = head.tree()?;
        let previous = store.read(&tree, &key)?;
        let revision = previous.as_deref().map(hash).unwrap_or_default();
        if expected.is_some_and(|v| v != revision) {
            return Ok(json!({"ok":false,"diagnostic":"revision_conflict","revision":revision}));
        }
        let mut builder = store.0.treebuilder(Some(&tree))?;
        if let Some(text) = body {
            ensure!(
                !text.trim().is_empty() && !text.contains('\0') && text.len() <= 8192,
                crate::feedback::Invalid::Input(
                    "Use nonempty directory text up to 8192 bytes without NUL characters."
                )
            );
            builder.insert(key, store.0.blob(text.as_bytes())?, 0o100644)?;
        } else if previous.is_some() {
            builder.remove(key)?;
        } else {
            return Ok(json!({"ok":true,"changed":false}));
        }
        let mut meta = json!({"actor":actor,"run":run,"id":id,"action":if body.is_some(){"publish"}else{"remove"}});
        if crate::identity::storage(id) != id {
            meta["storage"] = json!(crate::identity::storage(id));
        }
        Self::commit(&store, Some(&head), builder.write()?, meta)?;
        Ok(json!({"ok":true,"revision":body.map(hash),"changed":previous.as_deref()!=body}))
    }
    pub fn history(&self, before: &str, limit: usize) -> Result<Value> {
        ensure!(
            (1..=25).contains(&limit),
            crate::feedback::Invalid::Input("Use a history limit between 1 and 25.")
        );
        let store = MemoryStore::open(&self.path)?;
        let mut current = store.head()?;
        if !before.is_empty() {
            ensure!(
                before.len() == 40 && before.bytes().all(|b| b.is_ascii_hexdigit()),
                crate::feedback::Invalid::Input(
                    "Use the next_before cursor from directory_history."
                )
            );
            let oid = Oid::from_str(before)?;
            ensure!(
                current.id() == oid || store.0.graph_descendant_of(current.id(), oid)?,
                "unknown cursor"
            );
            current = store.0.find_commit(oid)?;
        }
        let mut entries = Vec::new();
        while current.parent_count() > 0 && entries.len() < limit {
            let mut meta: Value =
                serde_json::from_str(current.message().context("missing change")?)?;
            let key = Self::key(
                meta.as_object_mut()
                    .and_then(|m| m.remove("storage"))
                    .as_ref()
                    .unwrap_or(&meta["id"])
                    .as_str()
                    .context("missing owner")?,
            )?;
            let body = store.read(&current.tree()?, &key)?;
            meta["revision"] = json!(body.as_deref().map(hash));
            meta["body"] = json!(body);
            meta["at"] = json!(current.time().seconds());
            meta["cursor"] = json!(current.id().to_string());
            entries.push(meta);
            current = current.parent(0)?;
        }
        Ok(
            json!({"entries":entries,"next_before":(current.parent_count()>0).then(||current.id().to_string())}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{api::dispatch, resources::Definition};
    use tokio::time::{timeout, Duration};

    #[tokio::test]
    async fn stalled_directory_writer_releases_sqlite_and_agent_admission() -> Result<()> {
        let (app, _, root) = crate::tests::fixture().await;
        let neighbor = app
            .create_agent(
                "neighbor",
                Definition {
                    instructions: "work".into(),
                    ..Default::default()
                },
                &app.root,
                &app.root,
            )
            .await?;
        let token = crate::tests::login(&mut *app.db.lock().await, &neighbor, "other");
        let limit = Duration::from_secs(3);
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let writer = &app.directory.writer;
        writer
            .try_send(Box::new(move || {
                let _ = started.send(());
                let _ = wait.recv_timeout(Duration::from_secs(10));
            }))
            .unwrap();
        timeout(limit, ready).await??;
        let capacity = writer.capacity();
        let publish = |body: &'static str| {
            let app = app.clone();
            let root = root.clone();
            tokio::spawn(async move {
                dispatch(
                    &app,
                    &root,
                    json!({"action":"directory_publish","body":body}),
                )
                .await
            })
        };
        let queued = |count| async move {
            while writer.capacity() != capacity - count {
                tokio::task::yield_now().await;
            }
        };
        let first = publish("first");
        timeout(limit, queued(1)).await?;
        let second = publish("second");
        timeout(limit, queued(2)).await?;
        assert!(app.db.try_lock().is_ok());
        for (credential, uid) in [(&root, app.root.clone()), (&token, neighbor.id())] {
            let reply = timeout(
                limit,
                dispatch(&app, credential, json!({"action":"get_self"})),
            )
            .await??;
            assert_eq!(reply["id"], uid);
        }
        let read = timeout(
            limit,
            dispatch(&app, &root, json!({"action":"directory_read"})),
        )
        .await??;
        assert_eq!(read["found"], false);
        release.send(())?;
        assert_eq!(timeout(limit, first).await???["ok"], true);
        assert_eq!(
            timeout(limit, second).await???["diagnostic"],
            "revision_conflict"
        );
        assert_eq!(app.directory.get(&app.root)?.as_deref(), Some("first"));
        Ok(())
    }
}
