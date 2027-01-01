//! Private Git history is authoritative. Push immutable commits without the
//! working-tree lock. Startup always retries the head left by a previous pod.
use super::*;
use git2::{Oid, Repository};
use std::{process::Stdio, time::Duration};
use tokio::{
    process::Command,
    sync::Notify,
    time::{sleep, timeout},
};

pub(super) static CHANGED: Notify = Notify::const_new();

fn tip(store: &Path) -> Result<Oid> {
    Ok(Repository::open_bare(store)?.refname_to_id(history::MAIN)?)
}

async fn push(store: &Path, url: &str, auth: &str, id: Oid) -> Result<()> {
    ensure!(
        !auth.is_empty() && !auth.chars().any(char::is_control),
        "invalid mirror credential"
    );
    let mut cmd = Command::new("/usr/bin/git");
    cmd.kill_on_drop(true)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", "/tmp")
        .env("GIT_DIR", store)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "http.extraHeader")
        .env("GIT_CONFIG_VALUE_0", format!("Authorization: {auth}"))
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "http.followRedirects=false",
            "push",
            "--",
            url,
            &format!("{id}:{}", history::MAIN),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    ensure!(
        timeout(Duration::from_secs(20), cmd.status())
            .await??
            .success(),
        "mirror rejected commit"
    );
    Ok(())
}

pub(crate) fn start(memory: &Memory) -> Result<()> {
    if memory.preview() {
        return Ok(());
    }
    let Ok(url) = env::var("MEMORY_REMOTE") else {
        return Ok(());
    };
    let uri = url.parse::<axum::http::Uri>()?;
    ensure!(
        matches!(uri.scheme_str(), Some("http" | "https"))
            && uri.authority().is_some_and(|a| !a.as_str().contains('@'))
            && uri.query().is_none()
            && uri.path().ends_with(".git"),
        "invalid memory URL"
    );
    let auth = env::var("ARCHIVE_AUTH")?;
    let store = memory.archive.clone();
    tokio::spawn(async move {
        let mut published = None;
        let mut delay = 1;
        loop {
            let result = async {
                let path = store.clone();
                let id = tokio::task::spawn_blocking(move || tip(&path)).await??;
                if Some(id) != published {
                    push(&store, &url, &auth, id).await?;
                    published = Some(id);
                }
                Ok::<_, anyhow::Error>(())
            }
            .await;
            if result.is_err() {
                if delay == 1 {
                    eprintln!("Memory mirror pending. Local changes retained.");
                }
                sleep(Duration::from_secs(delay)).await;
                delay = (delay * 2).min(60);
            } else {
                if delay > 1 {
                    eprintln!("Memory mirror caught up.");
                }
                delay = 1;
                // Admin restores can also occur from a separate process.
                tokio::select! {_=CHANGED.notified()=>{},_=sleep(Duration::from_secs(60))=>{}}
            }
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn outage_catches_up_and_divergence_cannot_overwrite_remote() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let m = Memory {
            root: dir.path().join("memory"),
            archive: dir.path().join("history"),
            task: "test".into(),
        };
        fs::create_dir(&m.root)?;
        fs::create_dir(&m.archive)?;
        m.initialize()?;
        let remote = dir.path().join("published.git");
        let url = remote.to_str().unwrap();
        let first = tip(&m.archive)?;
        assert!(push(&m.archive, url, "placeholder", first).await.is_err());
        let args = json!({"path":"MEMORY.md","text":"during outage"});
        assert_eq!(m.call("memory_write", &args)?["saved"], true);
        let latest = tip(&m.archive)?;
        let repo = Repository::init_bare(&remote)?;
        push(&m.archive, url, "placeholder", latest).await?;
        assert_eq!(tip(&remote)?, latest);
        assert_eq!(
            history::tree(&repo, Some(latest))?["MEMORY.md"],
            "during outage"
        );
        assert!(push(&m.archive, url, "placeholder", first).await.is_err());
        assert_eq!(tip(&remote)?, latest);
        Ok(())
    }
}
