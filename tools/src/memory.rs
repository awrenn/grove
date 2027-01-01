//! Grove owns the private working tree and its durable Git history.
use agent_operator::tools::change;
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value as V};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};
use std::{
    env,
    io::{Read, Write},
};
mod history;
pub(crate) mod mirror;
use history::admin as archive_admin;
type Docs = BTreeMap<String, String>;
const MEMORY: &str = "/sandbox/data/memory";
const HISTORY: &str = "/history";

pub struct Memory {
    pub root: PathBuf,
    pub archive: PathBuf,
    pub task: String,
}

fn matches(pattern: &str, v: &str) -> bool {
    regex::Regex::new(pattern).unwrap().is_match(v)
}
fn s(v: &V) -> &str {
    v.as_str().unwrap_or("")
}
fn i(v: &V) -> i64 {
    v.as_i64().unwrap_or(0)
}
#[derive(Debug)]
pub struct Problem(pub &'static str, pub String);
impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.1)
    }
}
impl std::error::Error for Problem {}
fn fail<T>(key: &'static str, message: &str) -> Result<T> {
    Err(Problem(key, message.into()).into())
}
fn check(ok: bool, message: &str) -> Result<()> {
    if !ok {
        return fail("invalid_input", message);
    }
    Ok(())
}
fn limit(path: &str) -> u64 {
    match path {
        "MEMORY.md" => 4096,
        "PERSONALITY.md" => 1024,
        "task" => 2048,
        _ => 32768,
    }
}
fn digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}
fn validate(path: &str, archive: bool, reading: bool) -> Result<()> {
    if archive && matches(r"^tasks/[a-z0-9][a-z0-9_-]{0,63}/MEMORY\.md$", path) {
        return Ok(());
    }
    if (matches!(path.split('/').next(), Some("tasks" | "task")))
        || (!reading && !path.ends_with(".md"))
        || path.contains(".md/")
        || path.split('/').any(|p| {
            p.is_empty()
                || p.len() > 255
                || p.starts_with('.')
                || p.contains('\\')
                || p.chars().any(char::is_control)
        })
    {
        return fail(
            "invalid_path",
            "Use a relative Markdown path. Use memory_list for private files.",
        );
    }
    Ok(())
}
fn dir(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(path)
}
fn fdpath(f: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", f.as_raw_fd()))
}
fn parent(root: &Path, path: &str, create: bool) -> std::io::Result<(File, PathBuf)> {
    let mut d = dir(root)?;
    let mut parts = path.split('/').peekable();
    while let Some(p) = parts.next() {
        let file = fdpath(&d).join(p);
        if parts.peek().is_none() {
            return Ok((d, file));
        }
        if create {
            match fs::create_dir(&file) {
                Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(e),
                Ok(()) => d.sync_all()?,
                _ => (),
            }
        }
        d = dir(&file)?;
    }
    unreachable!()
}
fn read(root: &Path, path: &str) -> Result<Option<(String, String)>> {
    let result = (|| -> std::io::Result<_> {
        let (_dir, file) = parent(root, path, false)?;
        let f = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(file)?;
        let meta = f.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 {
            return Err(std::io::Error::from_raw_os_error(libc::ELOOP));
        }
        Ok((f, meta.modified()?))
    })();
    match result {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => fail("invalid_path", "Expected a regular document."),
        Ok((f, when)) => {
            let mut text = String::new();
            f.take(1048577).read_to_string(&mut text)?;
            check(
                text.len() <= 1048576 && !text.contains('\0'),
                "Expected a UTF-8 document up to 1 MiB.",
            )?;
            Ok(Some((
                text,
                chrono::DateTime::<chrono::Utc>::from(when).to_rfc3339(),
            )))
        }
    }
}
fn replace(root: &Path, path: &str, old: Option<&String>, new: Option<&String>) -> Result<()> {
    let (d, target) = parent(root, path, true)?;
    let mut tmp = tempfile::NamedTempFile::new_in(fdpath(&d))?;
    if let Some(text) = new {
        tmp.write_all(text.as_bytes())?;
        tmp.as_file().sync_all()?
    }
    if read(root, path)?.as_ref().map(|v| &v.0) != old {
        return fail("revision_conflict", "Document changed. Read again.");
    }
    if new.is_none() {
        fs::remove_file(target)?
    } else if old.is_none() {
        tmp.persist_noclobber(target)?;
    } else {
        tmp.persist(target)?;
    }
    d.sync_all()?;
    Ok(())
}
fn snapshot(root: &Path, archive: bool) -> Result<Docs> {
    let mut docs = Docs::new();
    let mut pending = vec![String::new()];
    while let Some(prefix) = pending.pop() {
        let (d, _) = parent(root, &format!("{prefix}x"), false)?;
        for f in fs::read_dir(fdpath(&d))? {
            let f = f?;
            let name = f
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("filename"))?;
            if name.starts_with('.') || (prefix.is_empty() && (!archive && name == "tasks")) {
                continue;
            }
            let rel = format!("{prefix}{name}");
            let ty = f.file_type()?;
            if ty.is_symlink() {
                return fail("invalid_path", "Unexpected symbolic link.");
            }
            if ty.is_dir() {
                pending.push(format!("{rel}/"));
                continue;
            }
            if !name.ends_with(".md") {
                continue;
            }
            validate(&rel, archive, false)?;
            docs.insert(rel.clone(), read(root, &rel)?.context("changed")?.0);
        }
    }
    Ok(docs)
}
fn changes(a: &Docs, b: &Docs) -> BTreeSet<String> {
    a.keys()
        .chain(b.keys())
        .filter(|k| a.get(*k) != b.get(*k))
        .cloned()
        .collect()
}
fn apply(root: &Path, a: &Docs, b: &Docs) -> Result<()> {
    for k in changes(a, b) {
        replace(root, &k, a.get(&k), b.get(&k))?
    }
    Ok(())
}

impl Memory {
    pub fn configured() -> Result<Self> {
        let task = env::var("TASK_ID").unwrap_or_default();
        ensure!(
            task.is_empty() || matches("^[a-z0-9][a-z0-9_-]{0,63}$", &task),
            "Invalid task"
        );
        Ok(Self {
            root: MEMORY.into(),
            archive: HISTORY.into(),
            task,
        })
    }
    pub fn preview(&self) -> bool {
        env::var("PREVIEW").as_deref() == Ok("true")
    }
    pub fn initialize(&self) -> Result<()> {
        let lock = dir(&self.root)?;
        let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: lock owns the directory fd and fstatvfs initializes stat on success.
        let readonly = unsafe {
            ensure!(libc::fstatvfs(lock.as_raw_fd(), stat.as_mut_ptr()) == 0);
            stat.assume_init().f_flag & libc::ST_RDONLY != 0
        };
        ensure!(
            readonly == self.preview(),
            "Memory mount permissions disagree with mode"
        );
        if self.preview() {
            return Ok(());
        }
        lock.lock()?;
        for sub in ["notes", "journal", "tasks"] {
            parent(&self.root, &format!("{sub}/x"), true)?;
        }
        if !self.task.is_empty() {
            parent(&self.root, &format!("tasks/{}/x", self.task), true)?;
        }
        history::recover(&self.root, &self.archive)
    }
    pub fn call(&self, n: &str, a: &V) -> Result<V> {
        self.call_scoped(n, a, None)
    }
    pub fn call_scoped(&self, n: &str, a: &V, task: Option<&str>) -> Result<V> {
        let lock = dir(&self.root)?;
        lock.lock()?;
        let task = task.unwrap_or(&self.task);
        if !task.is_empty() && task != self.task {
            ensure!(matches("^[a-z0-9][a-z0-9_-]{0,63}$", task), "Invalid task");
            parent(&self.root, &format!("tasks/{task}/x"), true)?;
        }
        self.document(n, a, task)
    }
    fn document(&self, n: &str, a: &V, task: &str) -> Result<V> {
        let (root, history) = (&self.root, &self.archive);
        let active = format!("tasks/{task}/MEMORY.md");
        if matches!(n, "memory_list" | "memory_search") {
            let (count, skip) = (i(&a["limit"]), i(&a["offset"]));
            check(
                (1..=100).contains(&count) && skip >= 0,
                "Use limit 1–100 and nonnegative offset.",
            )?;
            let docs = snapshot(root, false)?;
            let mut names = vec!["MEMORY.md"];
            if !task.is_empty() {
                names.push("task")
            }
            names.extend(
                docs.keys()
                    .rev()
                    .map(String::as_str)
                    .filter(|k| *k != "MEMORY.md"),
            );
            let mut out = vec![];
            let mut skipped = 0;
            let search = n == "memory_search";
            let q = s(&a["query"]).to_lowercase();
            for name in names {
                let Some((text, time)) = read(root, if name == "task" { &active } else { name })?
                else {
                    continue;
                };
                let item = if search {
                    let lower = text.to_lowercase();
                    let idx = lower.find(&q);
                    if idx.is_none() && !name.to_lowercase().contains(&q) {
                        continue;
                    }
                    let start = lower[..idx.unwrap_or(0)].chars().count().saturating_sub(80);
                    json!({"path":name,"revision":digest(&text),"characters":text.chars().count(),"excerpt":text.chars().skip(start).take(240).collect::<String>()})
                } else {
                    json!({"path":name,"characters":text.chars().count(),"limit":limit(name),"revision":digest(&text),"modified":time})
                };
                if skipped < skip {
                    skipped += 1;
                    continue;
                }
                out.push(item);
                if out.len() > count as usize {
                    break;
                }
            }
            let more = out.len() > count as usize;
            out.truncate(count as usize);
            let mut result = json!({"files":out,"next_offset":more.then(||skip+count)});
            if search {
                result["matches"] = json!(out);
            }
            return Ok(result);
        }
        let name = if n == "memory_personality" {
            "PERSONALITY.md"
        } else {
            s(&a["path"])
        };
        let reading = n == "memory_read" || (n == "memory_personality" && a["text"].is_null());
        let path = if name == "task" && !task.is_empty() {
            &active
        } else {
            validate(name, false, reading)?;
            name
        };
        let current = if path.ends_with(".md") {
            read(root, path)?
        } else {
            None
        };
        let old = current.as_ref().map(|v| &v.0);
        let rev = old.map(|v| digest(v)).unwrap_or_default();
        if reading {
            return Ok(match current {
                Some((text, time)) => {
                    json!({"path":name,"found":true,"text":text,"revision":rev,"modified":time})
                }
                None => {
                    json!({"path":name,"found":false,"text":"","revision":"","hint":"Use memory_list() or memory_search(query) to discover files."})
                }
            });
        }
        ensure!(!self.preview());
        let append = n == "memory_append";
        let delete = n == "memory_forget";
        let revision = s(&a["revision"]);
        if !append && revision != rev {
            return fail(
                "revision_conflict",
                "Read the current memory revision before editing.",
            );
        }
        let text = s(&a["text"]);
        let before = old.map(String::as_str).unwrap_or("");
        let next = match n {
            "memory_append" => {
                check(!text.is_empty(), "Append nonempty text.")?;
                format!("{before}{text}")
            }
            "memory_patch" => {
                let needle = s(&a["old"]);
                if needle.is_empty() || before.matches(needle).count() != 1 {
                    return fail("patch_match_failed", "Expected exactly one match.");
                }
                before.replacen(needle, s(&a["new"]), 1)
            }
            "memory_write" | "memory_personality" => text.into(),
            "memory_forget" => {
                check(old.is_some(), "Read the file before forgetting it.")?;
                String::new()
            }
            _ => anyhow::bail!("unknown"),
        };
        if next.contains('\0') {
            return fail("invalid_text", "Use plain text without NUL.");
        }
        let size = next.chars().count() as u64;
        if !change(
            old.is_some(),
            append,
            revision.is_empty(),
            rev == revision,
            delete,
            size,
            limit(name),
        ) {
            return fail(
                "size_limit",
                &format!("Use at most {} characters.", limit(name)),
            );
        }
        history::prepare(root, history)?;
        replace(root, path, old, (!delete).then_some(&next))?;
        let mut result = if delete {
            json!({"forgotten":name,"path":name,"revision":""})
        } else {
            json!({"path":name,"revision":digest(&next),"characters":size})
        };
        result["saved"] = json!(true);
        result["removed"] = json!(delete);
        history::recover(root, history)?;
        mirror::CHANGED.notify_one();
        Ok(result)
    }
}
pub fn admin(action: &str, prefix: &str) -> Result<()> {
    let m = Memory::configured()?;
    ensure!(!m.preview());
    archive_admin(action, prefix)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_history_survives_restart_and_isolates_neighbors() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let make = |id: &str| Memory {
            root: dir.path().join(id).join("memory"),
            archive: dir.path().join(id).join("history"),
            task: "test".into(),
        };
        for id in ["first", "neighbor"] {
            let m = make(id);
            fs::create_dir_all(&m.root)?;
            fs::create_dir(&m.archive)?;
            m.initialize()?;
        }
        let revision = |m: &Memory| -> Result<_> {
            history::head(&git2::Repository::open_bare(&m.archive)?, history::MAIN)?.context("head")
        };
        let neighbor = make("neighbor");
        let other = revision(&neighbor)?;
        let m = make("first");
        let before = revision(&m)?;
        let write = m.call("memory_append", &json!({"path":"note.md","text":"keep"}))?;
        assert_eq!(write["saved"], true);
        let next = revision(&m)?;
        let repo = git2::Repository::open_bare(&m.archive)?;
        assert_eq!(repo.find_commit(next)?.parent_id(0)?, before);
        assert_eq!(history::tree(&repo, Some(next))?["note.md"], "keep");
        make("first").initialize()?;
        assert_eq!(revision(&m)?, next);
        assert_eq!(revision(&neighbor)?, other);
        assert!(!neighbor.root.join("note.md").exists());
        Ok(())
    }
    #[test]
    fn guards() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let history_dir = tempfile::tempdir()?;
        let m = Memory {
            root: dir.path().into(),
            archive: history_dir.path().into(),
            task: "test".into(),
        };
        for path in ["/etc/a.md", "x/../a.md", ".git/config.md"] {
            assert!(m
                .call("memory_append", &json!({"path":path,"text":"bad"}))
                .is_err());
        }
        std::os::unix::fs::symlink("/tmp", dir.path().join("escape"))?;
        assert!(m
            .call("memory_read", &json!({"path":"escape/test.md"}))
            .is_err());
        let v = json!({"path":"x/y.md","text":"ok"});
        assert!(m.call("memory_write", &v).is_err());
        assert!(!m.root.join("x/y.md").exists());
        fs::remove_file(m.root.join("escape"))?;
        let r = m.call("memory_write", &v)?;
        assert!(m.call("memory_write", &v).is_err());
        m.call("memory_append", &v)?;
        assert!(m
            .call(
                "memory_forget",
                &json!({"path":"x/y.md","revision":r["revision"]})
            )
            .is_err());
        assert_eq!(m.call("memory_read", &v)?["text"], "okok");
        assert!(m
            .call("memory_personality", &json!({"text":"x".repeat(1025)}))
            .is_err());
        Ok(())
    }
}
