//! Local real CLI, gateway relay and operator. The Kubernetes client in the
//! operator fixture is an in-memory service. No cluster or kubeconfig is used.
use super::*;
use crate::human::tests::{bootstrap_admin, request};
use tokio::net::TcpListener;

#[tokio::test]
#[ignore = "set GROVE_TEST_CLI to the built Grove executable"]
async fn network_cli_enrollment() -> Result<()> {
    let bin = std::env::var("GROVE_TEST_CLI")?;
    let dir = tempfile::tempdir()?;
    let ca = dir.path().join("tls.crt");
    let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()])?;
    std::fs::write(&ca, cert.cert.pem())?;
    std::fs::write(dir.path().join("tls.key"), cert.signing_key.serialize_pem())?;
    let tls = issuer::server_tls(dir.path().to_str().unwrap())?;
    let (app, objects, _) = crate::tests::fixture().await;
    objects.lock().await.insert(
        "configmaps/grove-account-revisions".into(),
        json!({"metadata":{"name":"grove-account-revisions"}}),
    );
    let (admin, _) = bootstrap_admin(app.db.lock().await.connection())?;
    let device = acceptor(app.db.lock().await.connection())?;
    let gateway = Gateway::new(app.client.clone());
    let public = TcpListener::bind("127.0.0.1:0").await?;
    let private = TcpListener::bind("127.0.0.1:0").await?;
    let port = private.local_addr()?.port();
    let address = public.local_addr()?.to_string();
    let operator = app.clone();
    let server = tls.clone();
    let slots = Arc::new(tokio::sync::Semaphore::new(32));
    let backend = tokio::spawn(async move {
        while let Ok((socket, _)) = private.accept().await {
            tokio::spawn(network(
                operator.clone(),
                server.clone(),
                device.clone(),
                socket,
                slots.clone(),
                slots.clone().try_acquire_owned().unwrap(),
            ));
        }
    });
    let front = tokio::spawn(async move {
        while let Ok((socket, _)) = public.accept().await {
            let accept = tls.clone();
            let gateway = gateway.clone();
            let ca = cert.cert.pem();
            tokio::spawn(async move {
                if let Ok(stream) = accept.accept(socket).await {
                    let _ = relay(
                        gateway,
                        stream,
                        "127.0.0.1",
                        port,
                        &ca,
                        &public::router(None).unwrap(),
                    )
                    .await;
                }
            });
        }
    });
    // Sending an admin request on the public enrollment channel must
    // never give access, even to a caller who knows the framing.
    let mut io = server_connection(
        "127.0.0.1",
        &std::fs::read_to_string(&ca)?,
        TcpStream::connect(&address).await?,
    )
    .await?;
    crate::transport::Channel::Enrollment.write(&mut io).await?;
    let body = br#"{"identity":"list"}"#;
    io.write_u32(body.len() as u32).await?;
    io.write_all(body).await?;
    io.flush().await?;
    let n = timeout(Duration::from_secs(5), io.read_u32()).await??;
    ensure!(n < 1024, "unexpected reply");
    let mut reply = vec![0; n as usize];
    io.read_exact(&mut reply).await?;
    assert!(serde_json::from_slice::<Value>(&reply)?["error"].is_string());
    let run = async |args: &[&str], trust: &std::path::Path| -> Result<String> {
        let output = timeout(
            Duration::from_secs(8),
            tokio::process::Command::new(&bin)
                .env_clear()
                .env("XDG_CONFIG_HOME", dir.path())
                .env("KUBECONFIG", "/does/not/exist")
                .env("GROVE_GATEWAY_CA", trust)
                .arg("--gateway")
                .arg(&address)
                .args(args)
                .kill_on_drop(true)
                .output(),
        )
        .await??;
        ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?)
    };
    let status = &["identity", "status"];
    assert!(run(&["--once"], &ca)
        .await
        .unwrap_err()
        .to_string()
        .contains("requires enrollment"));
    let pending = run(&["identity", "init", "--username", "alice"], &ca).await?;
    assert!(pending.contains("pending"), "{pending}");
    let p: Value = serde_json::from_slice(&std::fs::read(dir.path().join("grove/pending.json"))?)?;
    let approved = request(&app, admin, json!({"identity":"approve","id":p["request"]})).await?;
    assert_eq!(approved["action"], "approve");
    assert!(run(status, &ca).await?.contains("Installed human:alice"));
    let wrong = dir.path().join("wrong.pem");
    std::fs::write(
        &wrong,
        rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()])?
            .cert
            .pem(),
    )?;
    assert!(run(status, &wrong)
        .await
        .unwrap_err()
        .to_string()
        .contains("TLS failed"));
    assert!(run(status, &ca).await?.contains("human:alice"));
    run(&["--once"], &ca).await?;
    run(&["login", "certificate"], &ca).await?;
    assert!(run(status, &ca).await?.contains("human:alice"));
    run(&["--once"], &ca).await?;
    let api: Value = serde_json::from_str(&run(&["credentials", "add", "api"], &ca).await?)?;
    let child = async |args: &[&str]| -> Result<String> {
        let output = tokio::process::Command::new(&bin)
            .env_clear()
            .env("XDG_CONFIG_HOME", dir.path())
            .env("GROVE_GATEWAY_CA", &ca)
            .env("GROVE_API_KEY", field(&api, "secret")?)
            .env("GROVE_GATEWAY", &address)
            .args(args)
            .output()
            .await?;
        ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?)
    };
    child(&["login", "api"]).await?;
    assert!(run(status, &ca).await?.contains(field(&api, "id")?));
    run(&["--once"], &ca).await?;
    // Exercise the self-service skill through a real CLI using the cached API session.
    let public_key =
        ssh_key::PublicKey::new(ssh_key::public::Ed25519PublicKey([7; 32]).into(), "fixture");
    let fingerprint = public_key.fingerprint(ssh_key::HashAlg::Sha256).to_string();
    let path = dir.path().join("fixture.pub");
    std::fs::write(&path, public_key.to_openssh()?)?;
    let added: Value = serde_json::from_str(
        &run(&["credentials", "add", "ssh", path.to_str().unwrap()], &ca).await?,
    )?;
    let listed: Value = serde_json::from_str(&run(&["credentials", "list"], &ca).await?)?;
    let rows = listed.as_array().context("credential list")?;
    assert!(rows.iter().any(|row| row["id"] == added["id"]
        && row["kind"] == "ssh"
        && row["identifier"] == fingerprint
        && row["revoked"].is_null()));
    assert!(rows
        .iter()
        .any(|row| row["id"] == api["id"] && row["revoked"].is_null()));
    // Submit the actual skill examples through the CLI. The fixture has no
    // scheduler or inference service. Supply a completed receipt after admission.
    app.policy.seed(
        vec![],
        vec![serde_json::from_value(json!({
            "metadata":{"name":"demo","uid":"demo","resourceVersion":"1"},
            "spec":{"role":"operator","subjects":[{"user":"alice"}],"selector":{"matchLabels":{}}}
        }))?],
    );
    // A browser subscribes to the live feed, which needs the initial agent watch.
    if let Some(script) = std::env::var_os("GROVE_TEST_WEB") {
        app.inventory
            .agents(kube::runtime::watcher::Event::Restarted(vec![
                app.agents.get("shepherd").await?,
            ]));
        let status = tokio::process::Command::new("node")
            .arg(script)
            .env_clear()
            .env("GROVE_GATEWAY_CA", &ca)
            .env("GROVE_API_KEY", field(&api, "secret")?)
            .env("GROVE_GATEWAY", &address)
            .kill_on_drop(true)
            .status()
            .await?;
        ensure!(status.success(), "web gateway check failed");
    }
    for (doc, prefix) in [
        (
            include_str!("skills/grove-schedule-github-issues/SKILL.md"),
            "schedule-",
        ),
        (include_str!("skills/grove-one-shot/SKILL.md"), "run-"),
    ] {
        let mut requests = doc.lines().filter_map(|line| {
            line.strip_prefix("grove agent request '")?
                .strip_suffix('\'')
        });
        let create = requests.next().context("missing agent creation example")?;
        let created: Value = serde_json::from_str(&run(&["agent", "request", create], &ca).await?)?;
        let uid = field(&created, "uid")?;
        let invoke = requests
            .next()
            .context("missing invocation example")?
            .replace("AGENT_UID", uid)
            .replace("OWNER/REPO", "rust-lang/cargo")
            .replace("TASK", "Summarize this example");
        let receipt: Value =
            serde_json::from_str(&run(&["agent", "request", &invoke], &ca).await?)?;
        assert!(field(&receipt, "name")?.starts_with(prefix));
        assert_ne!(field(&receipt, "uid")?, uid);
        if prefix == "run-" {
            let name = field(&receipt, "name")?;
            let rid = field(&receipt, "uid")?;
            let query = requests
                .next()
                .context("missing result example")?
                .replace("AGENT_UID", uid)
                .replace("RUN_NAME", name)
                .replace("RUN_UID", rid);
            let pending: Value =
                serde_json::from_str(&run(&["agent", "request", &query], &ca).await?)?;
            assert_eq!(pending["terminal"], false);
            assert!(pending["result"].is_null());
            {
                let db = app.db.lock().await;
                db.connection().execute(
                    "INSERT INTO runs(uid,agent,phase,hops) VALUES(?,?,'succeeded',0)",
                    params![rid, uid],
                )?;
                db.connection().execute(
                    "INSERT INTO runtime(run,grant_hash,receipt) VALUES(?,'fixture',?)",
                    params![
                        rid,
                        json!({"answer":"427427","calls":["private"]}).to_string()
                    ],
                )?;
            }
            objects
                .lock()
                .await
                .get_mut(&format!("agentruns/{name}"))
                .unwrap()["status"] = json!({"phase":"Succeeded","agentUid":uid});
            let done: Value =
                serde_json::from_str(&run(&["agent", "request", &query], &ca).await?)?;
            assert_eq!(
                done,
                json!({"name":name,"uid":rid,"agentUid":uid,"phase":"Succeeded","terminal":true,"result":"427427"})
            );
            let stale = query.replace(rid, "replaced");
            assert!(run(&["agent", "request", &stale], &ca).await.is_err());
        }
    }
    if let Ok(script) = std::env::var("GROVE_TEST_LOGIN_SCRIPT") {
        let result = tokio::process::Command::new("python3")
            .arg(script)
            .arg(&bin)
            .env("XDG_CONFIG_HOME", dir.path())
            .env("GROVE_GATEWAY_CA", &ca)
            .env("GROVE_GATEWAY", &address)
            .env("KUBECONFIG", "/does/not/exist")
            .status()
            .await?;
        ensure!(result.success(), "interactive login scenario failed");
    }
    front.abort();
    backend.abort();
    Ok(())
}

#[tokio::test]
async fn public_catalog_over_tls_without_operator() -> Result<()> {
    use sha2::{Digest, Sha256};
    let dir = tempfile::tempdir()?;
    let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()])?;
    let ca = cert.cert.pem();
    std::fs::write(dir.path().join("tls.crt"), &ca)?;
    std::fs::write(dir.path().join("tls.key"), cert.signing_key.serialize_pem())?;
    let tls = issuer::server_tls(dir.path().to_str().unwrap())?;
    let (app, _, _) = crate::tests::fixture().await;
    let gateway = Gateway::new(app.client.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let request = |routes: axum::Router, method: &str, path: &str| {
        let wire = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\n\r\n");
        let gateway = gateway.clone();
        let ca = ca.clone();
        let listener = &listener;
        let tls = tls.clone();
        async move {
            let server = async {
                let stream = tls.accept(listener.accept().await?.0).await?;
                relay(gateway, stream, "127.0.0.1", 0, &ca, &routes).await
            };
            let client = async {
                let mut io =
                    server_connection("127.0.0.1", &ca, TcpStream::connect(addr).await?).await?;
                io.write_all(wire.as_bytes()).await?;
                let mut response = Vec::new();
                io.read_to_end(&mut response).await?;
                let n = response
                    .windows(4)
                    .position(|w| w == b"\r\n\r\n")
                    .context("HTTP headers")?;
                let body = response.split_off(n + 4);
                Ok::<_, anyhow::Error>((String::from_utf8(response)?, body))
            };
            let (_, reply) = tokio::try_join!(server, client)?;
            Ok::<_, anyhow::Error>(reply)
        }
    };
    let skills = public::router(None)?;
    let (header, body) = request(
        skills.clone(),
        "GET",
        "/.well-known/agent-skills/index.json",
    )
    .await?;
    assert!(header.starts_with("HTTP/1.1 200"));
    let index: serde_json::Value = serde_json::from_slice(&body)?;
    let names = index["skills"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["name"].as_str().unwrap())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(names, include_str!("skills/catalog.txt").lines().collect());
    for entry in index["skills"]
        .as_array()
        .filter(|s| !s.is_empty())
        .context("empty catalog")?
    {
        let url = field(entry, "url")?;
        let (header, body) = request(skills.clone(), "GET", url).await?;
        assert!(header.contains("text/markdown"));
        assert_eq!(
            entry["digest"],
            format!("sha256:{:x}", Sha256::digest(&body))
        );
        assert!(String::from_utf8(body)?
            .starts_with(&format!("---\nname: {}\n", field(entry, "name")?)));
    }
    assert!(request(skills, "GET", "/downloads/index.json")
        .await?
        .0
        .starts_with("HTTP/1.1 404"));
    assert!(public::router(Some(dir.path())).is_err());
    let file = vec![123u8; 150000];
    std::fs::write(dir.path().join("grove-x86_64-pc-windows-msvc.exe"), &file)?;
    let downloads = public::router(Some(dir.path()))?;
    let (_, body) = request(downloads.clone(), "GET", "/downloads/index.json").await?;
    let catalog: serde_json::Value = serde_json::from_slice(&body)?;
    let item = &catalog["binaries"][0];
    assert_eq!(item["sha256"], format!("{:x}", Sha256::digest(&file)));
    let url = field(item, "url")?;
    let (head, body) = request(downloads.clone(), "HEAD", url).await?;
    assert!(body.is_empty() && head.contains("content-length: 150000"));
    assert_eq!(request(downloads.clone(), "GET", url).await?.1, file);
    for path in ["/downloads/tls.key", "/v1/call", "/downloads/../tls.crt"] {
        assert!(request(downloads.clone(), "GET", path)
            .await?
            .0
            .starts_with("HTTP/1.1 404"));
    }
    Ok(())
}
