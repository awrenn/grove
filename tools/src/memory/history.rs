use super::*;
use git2::{Oid, Repository as Repo};
pub(super) const MAIN: &str = "refs/heads/main";
pub(super) fn head(repo: &Repo, name: &str) -> Result<Option<Oid>> {
    match repo.refname_to_id(name) {
        Ok(o) => Ok(Some(o)),
        Err(e) if e.code() == git2::ErrorCode::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}
pub(super) fn tree(repo: &Repo, id: Option<Oid>) -> Result<Docs> {
    let mut docs = Docs::new();
    if let Some(id) = id {
        let tree = repo.find_commit(id)?.tree()?;
        let mut err = None;
        tree.walk(git2::TreeWalkMode::PreOrder, |dir, item| {
            let res = (|| -> Result<()> {
                let name = format!("{dir}{}", item.name().context("path")?);
                if item.kind() == Some(git2::ObjectType::Tree) {
                    return Ok(());
                }
                ensure!(item.filemode() == 0o100644);
                validate(&name, true, false)?;
                let b = repo.find_blob(item.id())?;
                ensure!(b.size() <= 1048576 && !b.content().contains(&0));
                docs.insert(name, std::str::from_utf8(b.content())?.to_owned());
                Ok(())
            })();
            if let Err(e) = res {
                err = Some(e);
                git2::TreeWalkResult::Abort
            } else {
                git2::TreeWalkResult::Ok
            }
        })?;
        if let Some(e) = err {
            return Err(e);
        }
    }
    Ok(docs)
}
pub(super) fn commit(
    repo: &Repo,
    base: Option<Oid>,
    docs: &Docs,
    author: &str,
    message: &str,
) -> Result<Oid> {
    let mut index = git2::Index::new()?;
    for (path, text) in docs {
        let id = repo.blob(text.as_bytes())?;
        index.add(&git2::IndexEntry {
            ctime: git2::IndexTime::new(0, 0),
            mtime: git2::IndexTime::new(0, 0),
            dev: 0,
            ino: 0,
            mode: 0o100644,
            uid: 0,
            gid: 0,
            file_size: text.len() as u32,
            id,
            flags: 0,
            flags_extended: 0,
            path: path.as_bytes().to_vec(),
        })?;
    }
    let tree = repo.find_tree(index.write_tree_to(repo)?)?;
    let sig = git2::Signature::now(author, &format!("{author}@agents.invalid"))?;
    let parent = base.map(|id| repo.find_commit(id)).transpose()?;
    Ok(repo.commit(
        None,
        &sig,
        &sig,
        &format!("{}\n", message.trim()),
        &tree,
        &parent.iter().collect::<Vec<_>>(),
    )?)
}
fn mark(path: &Path) -> Result<()> {
    if !path.try_exists()? {
        File::create_new(path)?.sync_all()?;
        dir(path.parent().unwrap())?.sync_all()?
    }
    Ok(())
}
fn clear(path: &Path) -> Result<()> {
    if path.try_exists()? {
        fs::remove_file(path)?;
        dir(path.parent().unwrap())?.sync_all()?
    }
    Ok(())
}
fn save(repo: &Repo, docs: &Docs, why: &str, force: bool) -> Result<Oid> {
    let base = head(repo, MAIN)?;
    let diff = changes(&tree(repo, base)?, docs);
    if !force && diff.is_empty() {
        if let Some(id) = base {
            return Ok(id);
        }
    }
    let msg = format!("{why}: {}", diff.into_iter().collect::<Vec<_>>().join(", "));
    let id = commit(repo, base, docs, "memory-archive", &msg)?;
    repo.reference(MAIN, id, true, why)?;
    Ok(id)
}
fn record(root: &Path, store: &Path) -> Result<(Repo, Oid)> {
    let repo = if fs::read_dir(store)?.next().is_none() {
        Repo::init_opts(
            store,
            git2::RepositoryInitOptions::new()
                .bare(true)
                .initial_head("main")?,
        )?
    } else {
        Repo::open_bare(store)?
    };
    let mut docs = snapshot(root, true)?;
    let intent = store.join("restore-in-progress");
    if intent.try_exists()? {
        let text = fs::read_to_string(&intent)?;
        let mut ids = text.split_whitespace();
        let target = Oid::from_str(ids.next().context("target")?)?;
        let original = Oid::from_str(ids.next().context("base")?)?;
        if head(&repo, MAIN)? == Some(original) {
            ensure!(original == target || repo.graph_descendant_of(original, target)?);
            let desired = tree(&repo, Some(target))?;
            apply(root, &docs, &desired)?;
            docs = snapshot(root, true)?;
            ensure!(docs == desired);
            save(&repo, &docs, &format!("Restore {target}"), true)?;
        }
        clear(&intent)?;
    }
    clear(&root.join(".archive-restoring"))?;
    let pending = root.join(".archive-pending");
    let force = pending.try_exists()?;
    let id = save(
        &repo,
        &docs,
        if force { "Mutation" } else { "Snapshot" },
        force,
    )?;
    clear(&pending)?;
    clear(&store.join("commit-pending"))?;
    Ok((repo, id))
}
pub(super) fn prepare(root: &Path, store: &Path) -> Result<()> {
    // Finish any interrupted mutation and validate the entire tree before changing a file.
    record(root, store)?;
    mark(&store.join("commit-pending"))?;
    mark(&root.join(".archive-pending"))
}

pub(super) fn recover(root: &Path, store: &Path) -> Result<()> {
    record(root, store)?;
    Ok(())
}

pub(crate) fn admin(action: &str, prefix: &str) -> Result<()> {
    let root = Path::new(MEMORY);
    let store = Path::new(HISTORY);
    let lock = dir(root)?;
    lock.lock()?;
    let (repo, id) = record(root, store)?;
    if action == "status" {
        println!("files {} head {id}", snapshot(root, true)?.len());
        return Ok(());
    }
    ensure!(matches!(action, "diff" | "restore" | "history"));
    if action != "history" {
        ensure!(matches("^[a-f0-9]{7,40}$", prefix))
    }
    let mut current = Some(id);
    let mut target = None;
    while let Some(oid) = current {
        let obj = repo.find_commit(oid)?;
        if action == "history" {
            println!(
                "{} {} {}",
                oid,
                chrono::DateTime::from_timestamp(obj.time().seconds(), 0).context("date")?,
                obj.message().unwrap_or_default().trim()
            )
        } else if oid.to_string().starts_with(prefix) {
            ensure!(target.is_none());
            target = Some(oid);
        }
        current = obj.parent_id(0).ok();
    }
    if action == "history" {
        return Ok(());
    }
    let target = target.context("unknown revision")?;
    if action == "diff" {
        let a = repo.find_commit(id)?.tree()?;
        let b = repo.find_commit(target)?.tree()?;
        let d = repo.diff_tree_to_tree(Some(&a), Some(&b), None)?;
        let mut stdout = std::io::stdout().lock();
        d.print(git2::DiffFormat::Patch, |_, _, line| {
            if matches!(line.origin(), '+' | '-' | ' ')
                && write!(stdout, "{}", line.origin()).is_err()
            {
                return false;
            }
            stdout.write_all(line.content()).is_ok()
        })?;
        return Ok(());
    }
    let mut tmp = tempfile::NamedTempFile::new_in(store)?;
    writeln!(tmp, "{target} {id}")?;
    tmp.as_file().sync_all()?;
    mark(&root.join(".archive-restoring"))?;
    tmp.persist_noclobber(store.join("restore-in-progress"))?;
    dir(store)?.sync_all()?;
    recover(root, store)?;
    println!("Restored as {}", head(&repo, MAIN)?.context("head")?);
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn existing_bare_history_continues_from_local_head() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store = tempfile::tempdir()?;
        let repo = Repo::init_bare(store.path())?;
        let base = commit(&repo, None, &Docs::new(), "fixture", "first")?;
        let docs = Docs::from([("MEMORY.md".into(), "local edit".into())]);
        let latest = commit(&repo, Some(base), &docs, "fixture", "next")?;
        repo.reference(MAIN, latest, false, "fixture")?;
        repo.reference("refs/archive/synced", base, false, "fixture")?;
        fs::write(root.path().join("MEMORY.md"), "local edit")?;
        assert_eq!(record(root.path(), store.path())?.1, latest);
        fs::write(root.path().join("MEMORY.md"), "restored files")?;
        let (_, restored) = record(root.path(), store.path())?;
        assert_eq!(repo.find_commit(restored)?.parent_id(0)?, latest);
        assert_eq!(tree(&repo, Some(latest))?, docs);
        Ok(())
    }

    #[test]
    fn interrupted_write_and_restore() -> Result<()> {
        let home = tempfile::tempdir()?;
        let history = tempfile::tempdir()?;
        let (root, store) = (home.path(), history.path());
        let (_, base) = record(root, store)?;
        prepare(root, store)?;
        assert!(store.join("commit-pending").exists());
        replace(root, "notes/a.md", None, Some(&"ok".into()))?;
        let (repo, next) = record(root, store)?;
        assert_eq!(repo.find_commit(next)?.parent_id(0)?, base);
        assert_eq!(tree(&repo, Some(next))?["notes/a.md"], "ok");
        assert!(!root.join(".archive-pending").exists());
        assert!(!store.join("commit-pending").exists());
        fs::write(store.join("restore-in-progress"), format!("{base} {next}"))?;
        let (_, restored) = record(root, store)?;
        assert_ne!(restored, base);
        assert!(!root.join("notes/a.md").exists());
        assert_eq!(repo.find_commit(restored)?.parent_id(0)?, next);
        assert_eq!(record(root, store)?.1, restored);
        Ok(())
    }
}
