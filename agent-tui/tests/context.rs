#![cfg(unix)]
use std::{fs, os::unix::fs::PermissionsExt, process::Command};

#[test]
fn uses_current_context_unless_a_target_is_explicit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let config = path.join("kubeconfig");
    fs::write(
        &config,
        "apiVersion: v1\nkind: Config\ncurrent-context: test-lab\n",
    )
    .unwrap();
    let kubectl = path.join("kubectl");
    fs::write(&kubectl, "#!/bin/sh\n[ \"$1\" = --context ] || exit 1\nprintf '%s' \"$2\" >\"$HOME/seen\"\necho '{\"items\":[]}'\n").unwrap();
    fs::set_permissions(&kubectl, fs::Permissions::from_mode(0o700)).unwrap();
    for (args, expected) in [
        (vec!["--once"], "test-lab"),
        (vec!["--context", "other", "--once"], "other"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_grove"))
            .env_clear()
            .env("HOME", path)
            .env("PATH", path)
            .env("KUBECONFIG", &config)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(fs::read_to_string(path.join("seen")).unwrap(), expected);
    }
}

#[tokio::test]
async fn missing_named_target_never_lists_the_fleet() -> anyhow::Result<()> {
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let dir = tempfile::tempdir()?;
    let path = dir.path();
    let config = path.join("kubeconfig");
    let api = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    fs::write(
        &config,
        format!(
            "apiVersion: v1
kind: Config
current-context: lab
contexts:
- name: lab
  context: {{cluster: lab, user: test}}
clusters:
- name: lab
  cluster: {{server: 'http://{}'}}
users:
- name: test
  user: {{}}
",
            api.local_addr()?
        ),
    )?;
    for args in [
        vec!["--check-chat", "reviewer"],
        vec!["--codex", "reviewer"],
        vec!["--chat", "reviewer"],
        vec!["token", "reviewer"],
        vec!["connect", "reviewer", "--service", "app"],
        #[cfg(feature = "proxy")]
        vec!["plugin", "mpai", "ssh-fingerprint", "reviewer"],
    ] {
        let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_grove"))
            .env_clear()
            .env("HOME", path)
            .env("PATH", path)
            .env("KUBECONFIG", &config)
            .args(["-n", "lab"])
            .args(&args)
            .kill_on_drop(true)
            .stderr(std::process::Stdio::piped())
            .spawn()?;
        let request = async {
            let mut io = BufReader::new(api.accept().await?.0);
            let mut header = String::new();
            while !header.ends_with("\r\n\r\n") {
                anyhow::ensure!(io.read_line(&mut header).await? > 0);
            }
            let body = r#"{"kind":"Status","status":"Failure","message":"missing reviewer","code":404,"reason":"NotFound"}"#;
            io.write_all(format!("HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await?;
            anyhow::Ok(header)
        };
        let header=tokio::time::timeout(Duration::from_secs(5),async{
            tokio::select!{
                result=request=>result,
                status=child.wait()=>anyhow::bail!("{args:?} exited without querying the target: {status:?}"),
            }
        }).await??;
        assert!(
            header.starts_with("GET /apis/agents.grove/v1alpha1/namespaces/lab/agents/reviewer"),
            "{args:?} {header}"
        );
        assert!(header.contains("PartialObjectMetadata"));
        let output =
            tokio::time::timeout(Duration::from_secs(5), child.wait_with_output()).await??;
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("missing reviewer"));
    }
    Ok(())
}

#[test]
fn gateway_config_precedence_and_errors() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    fs::create_dir(home.join(".grove"))?;
    let config = home.join(".grove/config");
    fs::write(
        &config,
        "# Private deployment\ngateway = 'office.example.org:8443'\n",
    )?;
    let run = |args: &[&str], gateway: Option<&str>| -> anyhow::Result<String> {
        let user = tempfile::tempdir()?;
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_grove"));
        cmd.env_clear()
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", user.path())
            .env("KUBECONFIG", home.join("missing"));
        if let Some(endpoint) = gateway {
            cmd.env("GROVE_GATEWAY", endpoint);
        }
        let output = cmd
            .args(args)
            .args(["identity", "request", "--username", "alice"])
            .output()?;
        anyhow::ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let pending: serde_json::Value =
            serde_json::from_slice(&fs::read(user.path().join("grove/pending.json"))?)?;
        Ok(pending["context"].as_str().unwrap().to_owned())
    };
    assert_eq!(run(&[], None)?, "tls://office.example.org:8443");
    assert_eq!(
        run(&[], Some("env.example.org"))?,
        "tls://env.example.org:443"
    );
    assert_eq!(
        run(&["--gateway", "cli.example.org"], Some("env.example.org"))?,
        "tls://cli.example.org:443"
    );
    for invalid in ["gateway = [", "gateway = 'host:0'", "gatway = 'typo'"] {
        fs::write(&config, invalid)?;
        assert!(
            run(&[], None)
                .unwrap_err()
                .to_string()
                .contains(".grove/config")
        );
        assert_eq!(run(&["--context", "lab"], Some("env.example.org"))?, "lab");
    }
    Ok(())
}
