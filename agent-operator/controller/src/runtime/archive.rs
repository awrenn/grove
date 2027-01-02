//! Gitea publication for shared stores. No private home mounts.
use super::*;
use futures_util::StreamExt;
use kube::{runtime::watcher, Client};
use plan::field;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
fn page_rows<'a>(kind: &str, page: &'a Value) -> Result<&'a Vec<Value>> {
    let field = match kind {
        "sandbox" => "sandboxes",
        "provider" => "providers",
        _ => return Err(anyhow!("unexpected inventory")),
    };
    page[field].as_array().context("inventory")
}
pub(super) async fn inventory(kind: &str) -> Result<Vec<Value>> {
    let mut seen = BTreeSet::new();
    let mut token = String::new();
    let mut rows = vec![];
    loop {
        ensure!(seen.insert(token.clone()), "repeated page");
        let mut args = vec![kind, "list"];
        if !token.is_empty() {
            args.extend(["--page-token", &token]);
        }
        let page = get(&args).await?;
        rows.extend_from_slice(page_rows(kind, &page)?);
        token = page["next_page_token"].as_str().unwrap_or_default().into();
        if token.is_empty() {
            return Ok(rows);
        }
    }
}

use base64::{engine::general_purpose::STANDARD, Engine};

use reqwest::{redirect::Policy, Client as Http};
use std::fs;
const STATUS: &str = "/data/mirror-receipts";
fn http() -> Result<Http> {
    Ok(Http::builder()
        .no_proxy()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(8))
        .build()?)
}
fn auth(root: &str) -> Result<(String, String)> {
    let user = fs::read_to_string(format!("{root}/username"))?;
    let password = fs::read_to_string(format!("{root}/password"))?;
    ensure!(!user.is_empty() && !password.is_empty(), "empty account");
    Ok((
        user.clone(),
        format!("Basic {}", STANDARD.encode(format!("{user}:{password}"))),
    ))
}
pub(crate) async fn verify_accounts() -> Result<()> {
    for kind in ["admin", "writer", "reader"] {
        if kind == "reader" && !Path::new("/credentials/reader").try_exists()? {
            continue;
        }
        let (user, header) = auth(&format!("/credentials/{kind}"))?;
        let obj: Value = http()?
            .get(format!(
                "http://{}:3000/api/v1/user",
                std::env::var("HOST")?
            ))
            .header("Authorization", header)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        check_account(&obj, &user, kind)?;
    }
    Ok(())
}
struct Writer {
    base: String,
    user: String,
    auth: String,
    http: Http,
}
impl Writer {
    fn new(cfg: &Value) -> Result<Self> {
        let base = cfg["repositoryUrl"]
            .as_str()
            .context("Gitea URL")?
            .to_owned();
        let (user, auth) = auth(cfg["writerPath"].as_str().unwrap_or("/writer"))?;
        ensure!(field(cfg, "writer")? == user, "wrong writer");
        Ok(Self {
            base,
            user,
            auth,
            http: http()?,
        })
    }
    async fn request(&self, path: &str, body: Option<Value>) -> Result<Value> {
        let url = format!("{}/api/v1/{path}", self.base);
        let req = if let Some(data) = body {
            self.http.post(url).json(&data)
        } else {
            self.http.get(url)
        };
        let res = req.header("Authorization", &self.auth).send().await?;
        if res.status() == 404 {
            return Ok(Value::Null);
        }
        ensure!(
            matches!(res.status().as_u16(), 200 | 201),
            "Gitea status {}",
            res.status()
        );
        Ok(res.json().await?)
    }
    async fn ensure_repo(
        &self,
        full: &str,
        marker: &str,
        existing: bool,
        reader: Option<&str>,
    ) -> Result<Value> {
        let owned = full.starts_with(&format!("{}/", self.user));
        let path = format!("repos/{full}");
        let mut obj = self.request(&path, None).await?;
        if obj.is_null() {
            ensure!(owned && !existing, "established archive missing");
            obj=self.request("user/repos",Some(json!({"name":full.split('/').nth(1),"private":true,"auto_init":false,"default_branch":"main","description":marker}))).await?;
        }
        ensure!(
            obj["full_name"] == full
                && obj["private"] == true
                && obj["description"] == marker
                && obj["default_branch"] == "main"
                && obj["permissions"]["push"] == true
                && obj["permissions"]["admin"] == owned
                && obj["id"].is_number(),
            "wrong Gitea archive or permissions"
        );
        if owned {
            let list = self
                .request(&format!("{path}/collaborators?limit=100"), None)
                .await?;
            ensure!(
                list.as_array()
                    .context("collaborators")?
                    .iter()
                    .all(|v| v["login"] == self.user
                        || reader.is_some_and(|name| v["login"] == name)),
                "unexpected collaborator"
            );
        }
        Ok(obj)
    }
    async fn head(&self, full: &str) -> Result<Value> {
        Ok(self
            .request(&format!("repos/{full}/branches/main"), None)
            .await?["commit"]["id"]
            .clone())
    }
}
fn save(path: &Path, data: &Value) -> Result<()> {
    let temp = path.with_extension("new");
    fs::write(&temp, serde_json::to_vec(data)?)?;
    fs::rename(temp, path)?;
    Ok(())
}
fn hex(id: &str, len: usize) -> bool {
    id.len() == len
        && id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}
fn linear(repo: &git2::Repository, mut head: git2::Oid, base: git2::Oid) -> Result<()> {
    while head != base {
        let change = repo.find_commit(head)?;
        ensure!(change.parent_count() == 1, "mirror diverged");
        head = change.parent_id(0)?;
    }
    Ok(())
}
impl Writer {
    async fn mirror(&self, name: &str, verify: bool) -> Result<i64> {
        ensure!(
            !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
            "store name"
        );
        let receipt = Path::new(STATUS).join(format!("store-{name}.json"));
        let saved: Value = if receipt.try_exists()? {
            serde_json::from_slice(&fs::read(&receipt)?)?
        } else {
            Value::Null
        };
        let full = format!("{}/store-{name}", self.user);
        let info = self
            .ensure_repo(
                &full,
                &format!("Private OpenShell shared store for {name}"),
                verify || !saved.is_null(),
                None,
            )
            .await?;
        ensure!(
            saved.is_null() || saved["id"] == info["id"],
            "mirror replaced"
        );
        let dir = format!("/data/{name}.git");
        let head = git2::Repository::open_bare(&dir)?
            .refname_to_id("refs/heads/main")?
            .to_string();
        if !verify && saved["head"] != head {
            let url = format!("{}/{full}.git", self.base);
            let git = || {
                let mut cmd = Command::new("git");
                cmd.kill_on_drop(true)
                    .env_clear()
                    .env("PATH", "/usr/bin:/bin")
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .env("GIT_TERMINAL_PROMPT", "0")
                    .env("GIT_CONFIG_COUNT", "1")
                    .env("GIT_CONFIG_KEY_0", "http.extraHeader")
                    .env(
                        "GIT_CONFIG_VALUE_0",
                        format!("Authorization: {}", self.auth),
                    )
                    .args([
                        "-c",
                        "http.followRedirects=false",
                        "-c",
                        "core.hooksPath=/dev/null",
                        "-c",
                        &format!("safe.directory={dir}"),
                        "--git-dir",
                        &dir,
                    ])
                    .stderr(Stdio::null())
                    .stdin(Stdio::null());
                cmd
            };
            let refs = String::from_utf8(output(git().args(["ls-remote", "--refs", &url])).await?)?;
            let remote = if refs.is_empty() {
                ensure!(saved.is_null(), "established mirror lost main");
                ""
            } else {
                let (oid, branch) = refs.trim_end().split_once('\t').context("remote ref")?;
                ensure!(
                    branch == "refs/heads/main" && hex(oid, 40),
                    "unexpected mirror refs"
                );
                let repo = git2::Repository::open_bare(&dir)?;
                linear(&repo, head.parse()?, oid.parse()?)?;
                if !saved.is_null() {
                    linear(&repo, oid.parse()?, field(&saved, "head")?.parse()?)?;
                }
                oid
            };
            if remote != head {
                output(git().args([
                    "push",
                    &format!("--force-with-lease=refs/heads/main:{remote}"),
                    &url,
                    &format!("{head}:refs/heads/main"),
                ]))
                .await?;
            }
        }
        ensure!(
            self.head(&full).await? == head,
            "mirror verification failed"
        );
        if verify {
            ensure!(saved["head"] == head, "missing mirror receipt");
            return Ok(saved["verified"].as_f64().context("verification stamp")? as i64);
        }
        let stamp = chrono::Utc::now().timestamp();
        save(
            &receipt,
            &json!({"id":info["id"],"head":head,"verified":stamp}),
        )?;
        Ok(stamp)
    }
}
async fn mirrors(cfg: &Value, verify: bool) -> Result<()> {
    let names = std::env::var("SHARED_MIRRORS").unwrap_or_default();
    let start = chrono::Utc::now().timestamp();
    loop {
        let mut ready = true;
        for name in names.split(',').filter(|s| !s.is_empty()) {
            let result = async { Writer::new(cfg)?.mirror(name, verify).await }.await;
            match result {
                Ok(stamp) if stamp >= start => {}
                Ok(_) => ready = false,
                Err(e) => {
                    ready = false;
                    eprintln!("mirror {name}: {e}");
                }
            }
        }
        if verify {
            if ready {
                return Ok(());
            }
            ensure!(
                chrono::Utc::now().timestamp() - start < 90,
                "no fresh mirror verification"
            );
        }
        tokio::time::sleep(Duration::from_secs(if verify { 3 } else { 15 })).await;
    }
}
pub(crate) async fn verify_mirrors() -> Result<()> {
    mirrors(&settings()?, true).await
}
pub(crate) async fn run(cfg: Value) -> Result<()> {
    std::fs::create_dir_all(STATUS)?;
    mirrors(&cfg, false).await
}

fn check_account(obj: &Value, user: &str, kind: &str) -> Result<()> {
    ensure!(
        obj["login"] == user && obj["is_admin"] == (kind == "admin"),
        "Gitea {kind} role mismatch"
    );
    Ok(())
}

// Provision the OpenShell binding independently of Gitea availability. A
// repository outage delays publication, never local edits or enrollment.
async fn enroll(cfg: &Value, uid: &str, existing: &BTreeSet<String>) -> Result<()> {
    let (key, _, profile) = published::binding(cfg, uid)?;
    let writer = Writer::new(cfg)?;
    if get(&["provider", "profile", "export", &key]).await.is_err() {
        let file = tempfile::Builder::new()
            .suffix(".json")
            .tempfile_in("/profile")?;
        serde_json::to_writer(&file, &profile)?;
        output(cli().args([
            "provider",
            "profile",
            "import",
            "--file",
            file.path().to_str().context("profile path")?,
        ]))
        .await?;
    }
    plan::validate(
        &profile,
        &get(&["provider", "profile", "export", &key]).await?,
    )?;
    if !existing.contains(&key) {
        output(
            cli()
                .args([
                    "provider",
                    "create",
                    "--name",
                    &key,
                    "--type",
                    &key,
                    "--credential",
                    "ARCHIVE_AUTH",
                ])
                .env("ARCHIVE_AUTH", &writer.auth),
        )
        .await?;
    }
    Ok(())
}
async fn provision(cfg: &Value, uid: &str) -> Result<()> {
    let writer = Writer::new(cfg)?;
    let (_, full) = published::remote(cfg, uid)?;
    let reader = cfg["memoryReader"].as_str();
    if let Some(user) = reader {
        ensure!(
            user != writer.user
                && !user.is_empty()
                && user
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')),
            "invalid mirror reader"
        );
    }
    let receipt = Path::new(STATUS).join(format!("{}.json", hash(uid)));
    let saved: Value = if receipt.try_exists()? {
        serde_json::from_slice(&fs::read(&receipt)?)?
    } else {
        Value::Null
    };
    let marker = format!("Grove private memory {}", hash(uid));
    let info = writer
        .ensure_repo(&full, &marker, !saved.is_null(), reader)
        .await?;
    ensure!(
        saved.is_null() || saved["id"] == info["id"],
        "private mirror replaced"
    );
    if let Some(user) = reader {
        let path = format!("repos/{full}/collaborators/{user}");
        let permission = format!("{path}/permission");
        let mut current = writer.request(&permission, None).await?;
        if current.is_null() || current["permission"] == "none" {
            writer
                .http
                .put(format!("{}/api/v1/{path}", writer.base))
                .header("Authorization", &writer.auth)
                .json(&json!({"permission":"read"}))
                .send()
                .await?
                .error_for_status()?;
            current = writer.request(&permission, None).await?;
        }
        ensure!(
            current["permission"] == "read",
            "expected read-only mirror access"
        );
    }
    if saved.is_null() {
        save(&receipt, &json!({"id":info["id"]}))?;
    }
    Ok(())
}

pub(crate) async fn private_mirrors(client: Client, cfg: Value) -> Result<()> {
    use kube::runtime::{controller::Action, Controller};
    if !cfg["providers"]["memory-git"].is_object() {
        return std::future::pending().await;
    }
    // One startup inventory. Reconciliation thereafter works only on assigned UIDs.
    let providers = loop {
        match inventory("provider").await {
            Ok(items) => break items,
            Err(err) => {
                eprintln!("memory provider inventory: {err}");
                tokio::time::sleep(Duration::from_secs(8)).await;
            }
        }
    };
    let known = providers
        .into_iter()
        .filter_map(|v| {
            let key = v["name"].as_str()?;
            (key.starts_with("memory-")
                && v["type"] == key
                && v["credential_keys"] == json!(["ARCHIVE_AUTH"]))
            .then(|| key.to_owned())
        })
        .collect::<BTreeSet<_>>();
    let state = Arc::new((
        cfg,
        known,
        std::sync::Mutex::new(BTreeMap::<String, bool>::new()),
        tokio::sync::Semaphore::new(8),
    ));
    Controller::new(
        Api::<Agent>::default_namespaced(client),
        watcher::Config::default(),
    )
    .run(
        |a, ctx| async move {
            let work = async {
                let uid = a.uid().context("UID")?;
                let Some(server) = a.status.as_ref().and_then(|s| s.memory_server.as_deref())
                else {
                    return Ok(Action::await_change());
                };
                if a.spec.retired || a.metadata.deletion_timestamp.is_some() {
                    return Ok(Action::await_change());
                }
                let provisioned = ctx.2.lock().unwrap().get(&uid).copied();
                if provisioned == Some(true) {
                    return Ok(Action::await_change());
                }
                let _slot = ctx.3.acquire().await?;
                let cfg = repository::routed(&ctx.0, server)?;
                if provisioned.is_none() {
                    enroll(&cfg, &uid, &ctx.1).await?;
                    ctx.2.lock().unwrap().insert(uid.clone(), false);
                }
                provision(&cfg, &uid).await?;
                ctx.2.lock().unwrap().insert(uid, true);
                Ok::<_, anyhow::Error>(Action::await_change())
            };
            work.await.map_err(std::io::Error::other)
        },
        |_, _, _| Action::requeue(Duration::from_secs(8)),
        state,
    )
    .for_each(|result| async move {
        if let Err(e) = result {
            eprintln!("memory mirror reconciliation: {e}");
        }
    })
    .await;
    anyhow::bail!("memory mirror watch ended")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn accounts_are_bound_to_role_and_login() {
        let user = json!({"login":"writer","is_admin":false});
        assert!(check_account(&user, "writer", "writer").is_ok());
        assert!(check_account(&user, "other", "writer").is_err());
        assert!(check_account(&user, "writer", "admin").is_err());
        assert!(check_account(
            &json!({"login":"writer","is_admin":true}),
            "writer",
            "writer"
        )
        .is_err());
    }
}
