//! Root proof and session cache. A cached JWT is bound to a single transport
//! target. Never use a rejected session to retry a mutation under another user.
use super::*;
use crate::events::Operator;

fn field<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key].as_str().context("Missing login field")
}
fn path() -> Result<PathBuf> {
    Ok(directory()?.join("session.json"))
}

pub fn prepare_session(ctx: &str, ns: &str) -> Result<()> {
    if path()?.try_exists()? && std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let op = crate::events::operator_connection(ctx, ns).await?;
                cached_session(&op, true).await?;
                anyhow::Ok(())
            })?;
    }
    Ok(())
}
pub(crate) async fn session(op: &Operator) -> Result<Option<String>> {
    cached_session(op, false).await
}
async fn cached_session(op: &Operator, interactive: bool) -> Result<Option<String>> {
    let cached: Value = match fs::read(path()?) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        result => serde_json::from_slice(&result?)?,
    };
    ensure!(
        cached["target"] == op.target(),
        "Session belongs to another deployment. Run grove login or grove logout"
    );
    if cached["expires"].as_i64().context("Missing expiration")? > chrono::Utc::now().timestamp() {
        return Ok(Some(field(&cached, "session")?.into()));
    }
    // Only the foreground CLI can request browser interaction. Background
    // fleet reconnects must not start concurrent browser sign-ins.
    let args: Vec<String> = serde_json::from_value(cached["method"].clone())?;
    ensure!(
        matches!(
            args.first().map(String::as_str),
            Some("certificate" | "api" | "ssh")
        ) || (args
            .first()
            .is_some_and(|m| matches!(m.as_str(), "oidc" | "passkey"))
            && interactive),
        "Sign in again with grove login"
    );
    let result = authenticate(op, &args).await?;
    ensure!(
        result["user"] == cached["user"],
        "Credential owner changed. Run grove login"
    );
    save(op, &args, &result)?;
    Ok(Some(field(&result, "session")?.into()))
}
fn save(op: &Operator, args: &[String], response: &Value) -> Result<()> {
    let mut data = response.clone();
    data["method"] = json!(args);
    if let [m, file] = args
        && m == "ssh"
    {
        data["method"][1] = json!(fs::canonicalize(file)?);
    }
    data["target"] = json!(op.target());
    let dir = directory()?;
    fs::create_dir_all(&dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(&serde_json::to_vec(&data)?)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path()?)?;
    Ok(())
}

async fn browser(
    op: &Operator,
    provider: Option<&str>,
    username: Option<&str>,
    link: bool,
) -> Result<Value> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let mut req = match provider {
        Some(provider) => json!({"identity":"challenge-oidc","provider":provider,"port":port}),
        None => json!({"identity":"challenge-passkey","port":port}),
    };
    if let Some(name) = username {
        req["username"] = json!(name);
    }
    let call = async |req: Value| -> Result<Value> {
        if link {
            Box::pin(enrollment::rpc(op, req)).await
        } else {
            enrollment::send(op, &req, true).await
        }
    };
    let begin = call(req.clone()).await?;
    let url = field(&begin, "url")?;
    ensure!(!url.chars().any(char::is_control), "Invalid sign-in URL");
    eprintln!("Open this URL in your browser\n{url}");
    if provider.is_none() {
        let parsed = url::Url::parse(url)?;
        ensure!(
            parsed.scheme() == "https" && parsed.domain().is_some(),
            "Invalid passkey URL"
        );
        #[cfg(unix)]
        if std::env::var_os("DISPLAY").is_some()
            || std::env::var_os("WAYLAND_DISPLAY").is_some()
            || cfg!(target_os = "macos")
        {
            let opener = if cfg!(target_os = "macos") {
                "open"
            } else {
                "xdg-open"
            };
            tokio::spawn(async move {
                let _ = tokio::process::Command::new(opener)
                    .arg(parsed.as_str())
                    .status()
                    .await;
            });
        }
    }
    let (mut io, _) = tokio::time::timeout(Duration::from_secs(290), listener.accept()).await??;
    let mut header = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !header.ends_with(b"\r\n\r\n") {
            ensure!(header.len() < 16384, "Callback too large");
            header.push(io.read_u8().await?);
        }
        anyhow::Ok(())
    })
    .await??;
    let path = std::str::from_utf8(&header)?
        .strip_prefix("GET ")
        .and_then(|x| x.split_once(' '))
        .map(|x| x.0)
        .context("Invalid callback")?;
    let query = path
        .strip_prefix("/callback?")
        .context("Invalid callback path")?;
    let values: std::collections::HashMap<_, _> = url::form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .collect();
    ensure!(
        values.get("state").map(String::as_str) == Some(field(&begin, "state")?),
        "Unexpected login state"
    );
    let code = values.get("code").context("Login cancelled")?;
    if provider.is_none() {
        req = json!({"identity":"login-passkey","challenge":begin["challenge"],"credential":serde_json::from_str::<Value>(code)?});
    } else {
        req["identity"] = json!(if link { "link-oidc" } else { "login-oidc" });
        req["challenge"] = begin["challenge"].clone();
        req["state"] = begin["state"].clone();
        req["code"] = json!(code);
    }
    io.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nCache-Control: no-store\r\nConnection: close\r\n\r\nReturn to Grove to check the result.").await?;
    io.shutdown().await?;
    call(req).await
}

fn public(file: &str) -> Result<String> {
    let text = fs::read_to_string(file)?;
    ensure!(
        text.starts_with("ssh-") || text.starts_with("ecdsa-"),
        "Expected an OpenSSH public key file"
    );
    Ok(text.trim().to_owned())
}
async fn authenticate(op: &Operator, args: &[String]) -> Result<Value> {
    let (args, name) = match args {
        [args @ .., flag, name] if flag == "--request" => (args, Some(name.as_str())),
        _ => (args, None),
    };
    let mut req = match args {
        [m] if m == "certificate" && name.is_none() => {
            return enrollment::send(op, &json!({"identity":"login-certificate"}), false).await;
        }
        [m] if m == "api" && name.is_some() => json!({"identity":"request-api"}),
        [m] if m == "api" => {
            json!({"identity":"login-api","secret":std::env::var("GROVE_API_KEY").context("Set GROVE_API_KEY")?})
        }
        [m] if m == "passkey" && name.is_none() => return browser(op, None, None, false).await,
        [m, p] if m == "oidc" => return browser(op, Some(p), name, false).await,
        [m, file] if m == "ssh" => {
            let key = public(file)?;
            let start = enrollment::send(op, &json!({"identity":"challenge-ssh"}), true).await?;
            let nonce = field(&start, "challenge")?;
            let mut child = tokio::process::Command::new("ssh-keygen")
                .args(["-Y", "sign", "-n", "grove-login", "-f", file])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn()?;
            child
                .stdin
                .take()
                .context("signing input")?
                .write_all(nonce.as_bytes())
                .await?;
            let result = child.wait_with_output().await?;
            ensure!(
                result.status.success(),
                "Load the signing key into ssh-agent"
            );
            json!({"identity":"login-ssh","key":key,"challenge":nonce,"signature":String::from_utf8(result.stdout)?})
        }
        _ => {
            bail!(
                "grove login certificate | passkey | api | ssh PUBLIC_KEY | oidc PROVIDER [--request NAME]"
            )
        }
    };
    if let Some(name) = name {
        req["username"] = json!(name);
    }
    enrollment::send(op, &req, true).await
}

fn management(args: &[String]) -> Result<Value> {
    let mut fields = vec![];
    let mut it = args.iter().map(String::as_str);
    let mut req = json!({});
    while let Some(arg) = it.next() {
        match arg {
            "--user" => req["username"] = json!(it.next().context("Missing user")?),
            "--expires" => {
                req["expires"] = json!(it.next().context("Expected Unix time")?.parse::<i64>()?)
            }
            _ => fields.push(arg),
        }
    }
    let verb = fields
        .first()
        .context("Expected list, pending, approve, reject, add, replace, link or revoke")?;
    req["identity"] = json!(format!("credential-{verb}"));
    match fields.as_slice() {
        ["list" | "pending"] => {}
        ["approve" | "reject" | "revoke", id] => req["id"] = json!(id),
        ["add", rest @ ..] | ["replace", _, rest @ ..] => {
            if *verb == "replace" {
                req["id"] = json!(fields[1]);
            }
            match rest {
                ["ssh", file] => req["key"] = json!(public(file)?),
                ["api"] => {}
                ["oidc", provider, subject] if *verb == "add" => {
                    req["provider"] = json!(provider);
                    req["subject"] = json!(subject);
                }
                _ => bail!("Expected api, ssh PUBLIC_KEY or oidc PROVIDER SUBJECT"),
            }
            req["kind"] = json!(rest[0]);
        }
        _ => bail!("Invalid credential command"),
    }
    Ok(req)
}
pub fn run(ctx: &str, ns: &str, group: &str, args: Vec<String>) -> Result<()> {
    if group == "logout" {
        ensure!(args.is_empty(), "Expected grove logout");
        let file = path()?;
        if file.try_exists()? {
            fs::remove_file(file)?;
        }
        return Ok(());
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let op = crate::events::operator_connection(ctx, ns).await?;
            let result = if group == "login" {
                let result = authenticate(&op, &args).await?;
                if result.get("session").is_some() {
                    save(&op, &args, &result)?;
                    println!("Signed in as {}", field(&result, "user")?);
                    return Ok(());
                }
                result
            } else if let [link, provider] = args.as_slice()
                && link == "link"
            {
                browser(&op, Some(provider), None, true).await?
            } else {
                enrollment::rpc(&op, management(&args)?).await?
            };
            println!("{}", serde_json::to_string_pretty(&result)?);
            Ok(())
        })
}
