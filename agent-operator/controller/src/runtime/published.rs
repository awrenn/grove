//! The caller authorizes the owner chain before and after this read.
//! Read a single commit in a private scratch repository. Never check out files.
use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use std::path::Path;
pub(super) fn remote(cfg: &Value, id: &str) -> Result<(String, String)> {
    let writer = plan::field(cfg, "writer")?;
    ensure!(
        writer
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')),
        "invalid writer"
    );
    let base = cfg["repositoryUrl"].as_str().context("missing Gitea URL")?;
    let uri: axum::http::Uri = base.parse()?;
    ensure!(
        matches!(uri.scheme_str(), Some("http" | "https"))
            && uri.authority().is_some_and(|a| !a.as_str().contains('@'))
            && uri.path() == "/"
            && uri.query().is_none(),
        "invalid Gitea address"
    );
    let full = format!("{writer}/memory-{}", hash(id));
    Ok((format!("{}/{full}.git", base.trim_end_matches('/')), full))
}
pub(crate) async fn published_memory(
    _app: &App,
    id: &str,
    revision: &str,
) -> Result<(String, Documents)> {
    #[cfg(test)]
    if let Some(root) = _app.directory._temp.as_ref() {
        let url = root.path().join(hash(id));
        return fetch(url.to_str().unwrap(), "fixture", revision).await;
    }
    let cfg = settings()?;
    let server = repository::lookup(_app.db.lock().await.connection(), &cfg, id)?
        .context("unassigned memory")?;
    let cfg = repository::routed(&cfg, &server)?;
    let (url, _) = remote(&cfg, id)?;
    let root = Path::new(cfg["readerPath"].as_str().unwrap_or("/memory-reader"));
    let reader = plan::field(&cfg, "memoryReader")
        .context("published memory requires gitea.reader.enabled")?;
    let user = std::fs::read_to_string(root.join("username"))?;
    ensure!(reader == user, "unexpected Gitea reader");
    let password = std::fs::read_to_string(root.join("password"))?;
    ensure!(!password.is_empty(), "missing Gitea credential");
    let auth = STANDARD.encode(format!("{user}:{password}"));
    fetch(&url, &auth, revision).await
}
async fn fetch(url: &str, auth: &str, revision: &str) -> Result<(String, Documents)> {
    let scratch = tempfile::tempdir()?;
    git2::Repository::init_opts(
        scratch.path(),
        git2::RepositoryInitOptions::new()
            .bare(true)
            .initial_head("main"),
    )?;
    let reference = if revision == "latest" {
        "refs/heads/main"
    } else {
        revision
    };
    let status = timeout(
        Duration::from_secs(12),
        Command::new("/usr/bin/git")
            .kill_on_drop(true)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", scratch.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "http.extraHeader")
            .env("GIT_CONFIG_VALUE_0", format!("Authorization: Basic {auth}"))
            .current_dir(scratch.path())
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "http.followRedirects=false",
                "fetch",
                "--no-tags",
                "--depth=1",
                "--no-recurse-submodules",
                "--",
                url,
                &format!("{reference}:refs/heads/main"),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status(),
    )
    .await??;
    ensure!(status.success(), "published memory unavailable");
    let expected = revision.to_owned();
    tokio::task::spawn_blocking(move || read(scratch.path(), &expected)).await?
}
fn read(dir: &Path, expected: &str) -> Result<(String, Documents)> {
    let repo = git2::Repository::open_bare(dir)?;
    let oid = repo.refname_to_id("refs/heads/main")?.to_string();
    ensure!(
        expected == "latest" || oid == expected,
        "unexpected mirror revision"
    );
    Ok((oid, crate::memory::MemoryStore::open(dir)?.snapshot()?))
}

pub(super) fn binding(cfg: &Value, id: &str) -> Result<(String, String, Value)> {
    let (url, full) = remote(cfg, id)?;
    let uri = url.parse::<axum::http::Uri>()?;
    let name = format!("memory-{}", &hash(&url)[..24]);
    let mut profile = cfg["providers"]["memory-git"].clone();
    ensure!(profile.is_object(), "missing memory profile");
    profile["id"] = json!(name);
    let endpoint = &mut profile["endpoints"][0];
    endpoint["host"] = json!(uri.host().context("Gitea host")?);
    endpoint["port"] = json!(uri
        .port_u16()
        .unwrap_or(if uri.scheme_str() == Some("https") {
            443
        } else {
            80
        }));
    endpoint["rules"] = json!([
        {"allow":{"method":"GET","path":format!("/{full}.git/info/refs")}},
        {"allow":{"method":"POST","path":format!("/{full}.git/git-receive-pack")}}
    ]);
    Ok((name, url, profile))
}
