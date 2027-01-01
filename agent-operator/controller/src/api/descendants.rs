//! Authorization follows the current ownership chain, never the run that requested creation.
use super::*;
use std::collections::HashSet;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Selection {
    pub source: String,
    pub revision: Option<String>,
    pub paths: Option<Vec<String>>,
}

pub(super) struct Snapshot {
    pub documents: Documents,
    pub source: String,
    pub revision: String,
    chain: Vec<LiveAgent>,
}
impl Snapshot {
    pub fn check(&self, app: &App) -> Result<()> {
        for item in &self.chain {
            item.check(app)?;
        }
        Ok(())
    }
}

async fn chain(app: &App, caller: &Agent, source: &str, cap: Cap) -> Result<Vec<LiveAgent>> {
    let actor = caller.id();
    if source == actor && cap == MemoryCloneDescendants {
        return Ok(Vec::new());
    }
    ensure!(
        source != actor && caller.caps()?.contains(&cap),
        "memory access denied"
    );
    let mut seen = HashSet::new();
    let mut uid = source.to_owned();
    let mut path = Vec::new();
    while uid != actor {
        ensure!(seen.insert(uid.clone()), "ownership cycle");
        let live = LiveAgent::get(app, &uid).await?;
        live.check(app)?;
        uid = live
            .agent
            .spec
            .owner
            .clone()
            .context("outside ownership subtree")?;
        path.push(live);
    }
    Ok(path)
}

fn select(mut docs: Documents, paths: Option<&[String]>) -> Result<Documents> {
    docs.retain(|k, _| !k.starts_with("tasks/"));
    if let Some(paths) = paths {
        ensure!(
            (1..=128).contains(&paths.len()),
            Invalid::Input("Select 1 to 128 files or directory prefixes.")
        );
        let mut selected = Documents::new();
        for path in paths {
            let name = path.strip_suffix('/').unwrap_or(path);
            ensure!(
                name.split('/')
                    .all(|s| !s.is_empty() && !s.starts_with('.') && !s.contains('\\')),
                Invalid::Input("Use relative Markdown paths or directories ending in /.")
            );
            let mut matched = false;
            for (file, text) in docs
                .range(path.clone()..)
                .take_while(|(file, _)| file.starts_with(path))
            {
                if file == path || path.ends_with('/') {
                    selected.insert(file.clone(), text.clone());
                    matched = true;
                }
            }
            ensure!(
                matched,
                Invalid::Input("One or more selected paths are missing.")
            );
        }
        docs = selected;
    }
    ensure!(
        serde_json::to_vec(&docs)?.len() <= 524288,
        Invalid::Input("Select fewer paths to stay within 512 KiB.")
    );
    Ok(docs)
}

pub(super) async fn snapshot(
    app: &App,
    caller: &Agent,
    caps: &[Cap],
    mut selection: Selection,
    cap: Cap,
) -> Result<Snapshot> {
    if selection.source == "self" {
        selection.source = caller.id();
    }
    let source = selection.source;
    ensure!(
        (source == caller.id() && cap == MemoryCloneDescendants) || caps.contains(&cap),
        "missing grant"
    );
    let revision = selection.revision.as_deref().unwrap_or("latest");
    ensure!(
        revision == "latest"
            || (revision.len() == 40
                && revision
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())),
        Invalid::Input("Use latest or a full lowercase commit ID.")
    );
    let before = chain(app, caller, &source, cap).await?;
    let (revision, docs) = crate::runtime::published_memory(app, &source, revision).await?;
    let documents = select(docs, selection.paths.as_deref())?;
    // Re-read owners after network I/O, including grants revoked during the fetch.
    let fresh = LiveAgent::get(app, &caller.id()).await?;
    let mut after = chain(app, &fresh.agent, &source, cap).await?;
    ensure!(
        before
            .iter()
            .map(|x| x.agent.id())
            .eq(after.iter().map(|x| x.agent.id())),
        "ownership changed"
    );
    after.push(fresh);
    let result = Snapshot {
        source,
        revision,
        documents,
        chain: after,
    };
    result.check(app)?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_and_directory_selection_excludes_task_files() -> Result<()> {
        let docs = Documents::from_iter(
            [
                "a.md",
                "notes/x.md",
                "notes/y.md",
                "notes2/z.md",
                "tasks/a/MEMORY.md",
            ]
            .map(|s| (s.into(), s.into())),
        );
        assert_eq!(select(docs.clone(), None)?.len(), 4);
        assert_eq!(
            select(docs.clone(), Some(&["notes/".into(), "a.md".into()]))?.len(),
            3
        );
        for name in ["../", "tasks/", "notes", "missing.md", "/"] {
            assert!(select(docs.clone(), Some(&[name.into()])).is_err());
        }
        Ok(())
    }
}
