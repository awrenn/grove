//! Discover the MPAI host key on an authenticated Grove service stream.
use anyhow::{Context, Result, ensure};
use russh::{
    client,
    keys::{Algorithm, HashAlg, PublicKey, PublicKeyOrCertificate},
};
use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::io::{AsyncRead, AsyncWrite};

pub const USAGE: &str = "grove plugin mpai ssh-fingerprint AGENT [--service NAME] [--known-hosts]\ngrove plugin mpai ssh-trust AGENT [--service NAME]";

pub struct Probe<'a> {
    pub agent: &'a str,
    pub service: &'a str,
    known_hosts: bool,
    pub trust: bool,
}

impl<'a> Probe<'a> {
    pub fn parse(args: &'a [String]) -> Result<Self> {
        let [plugin, command, agent, options @ ..] = args else {
            anyhow::bail!(USAGE)
        };
        ensure!(
            plugin == "mpai" && matches!(command.as_str(), "ssh-fingerprint" | "ssh-trust"),
            USAGE
        );
        let trust = command == "ssh-trust";
        ensure!(
            agent.split('.').all(|label| !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')),
            "Invalid agent name"
        );
        let mut known_hosts = false;
        let mut service = None;
        let mut opts = options.iter();
        while let Some(flag) = opts.next() {
            match flag.as_str() {
                "--known-hosts" if !trust && !known_hosts => known_hosts = true,
                "--service" if service.is_none() => {
                    service = Some(
                        opts.next()
                            .filter(|s| !s.starts_with('-') && !s.is_empty())
                            .context(USAGE)?
                            .as_str(),
                    )
                }
                _ => anyhow::bail!(USAGE),
            }
        }
        Ok(Self {
            agent,
            service: service.unwrap_or("multiplayer"),
            known_hosts,
            trust,
        })
    }

    pub async fn inspect(
        &self,
        stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    ) -> Result<String> {
        let key = Arc::new(OnceLock::new());
        // Complete the signed key exchange before emitting anything. No user authentication.
        let _session = tokio::time::timeout(
            Duration::from_secs(10),
            client::connect_stream(Arc::default(), stream, Capture(key.clone())),
        )
        .await
        .context("MPAI SSH handshake timed out")?
        .context("MPAI SSH handshake failed")?;
        let key = key.get().context("Missing SSH host key")?;
        if self.known_hosts {
            Ok(format!(
                "{}.grove.invalid {}",
                self.agent,
                key.to_openssh()?
            ))
        } else {
            Ok(key.fingerprint(HashAlg::Sha256).to_string())
        }
    }
}

struct Capture(Arc<OnceLock<PublicKey>>);
impl client::Handler for Capture {
    type Error = russh::Error;
    async fn check_server_key(
        &mut self,
        presented: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let PublicKeyOrCertificate::PublicKey { key, .. } = presented else {
            return Ok(false);
        };
        Ok(key.algorithm() == Algorithm::Ed25519 && self.0.set(key.clone()).is_ok())
    }
}

/// Ask OpenSSH to pin the discovered fingerprint. Use an isolated client config
/// so an alias, multiplexed connection or local forwarding cannot change the target.
#[cfg(unix)]
pub fn trust(probe: &Probe<'_>, context: &str, namespace: &str, fingerprint: &str) -> Result<()> {
    use std::{
        fs,
        os::unix::fs::{DirBuilderExt, PermissionsExt},
        process::{Command, Stdio},
    };
    let home = std::env::home_dir().context("Missing home directory")?;
    let dir = home.join(".ssh");
    if !dir.is_dir() {
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
    }
    let file = dir.join("known_hosts");
    let host = format!("{}.grove.invalid", probe.agent);
    let tmp = tempfile::tempdir()?;
    let helper = tmp.path().join("askpass");
    fs::write(
        &helper,
        r#"#!/bin/sh
mkdir "$0.used" 2>/dev/null || exit 1
printf '%s\n' "$GROVE_HOST_FINGERPRINT"
"#,
    )?;
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700))?;
    let status = Command::new("ssh")
        .args(["-F", "/dev/null", "-T", "-o", "BatchMode=no",
            "-o", "StrictHostKeyChecking=ask", "-o", "GlobalKnownHostsFile=/dev/null",
            "-o", "UserKnownHostsFile=\"${GROVE_HOST_FILE}\"",
            "-o", "UpdateHostKeys=no", "-o", "HostKeyAlgorithms=ssh-ed25519",
            "-o", "PreferredAuthentications=none", "-o", "IdentityAgent=none",
            "-o", "IdentityFile=none", "-o", "ConnectTimeout=120",
            "-o", r#"ProxyCommand="$GROVE_HOST_CLI" --context "$GROVE_HOST_CONTEXT" -n "$GROVE_NAMESPACE" connect "$GROVE_HOST_AGENT" --service "$GROVE_HOST_SERVICE""#,
            "-l", "grove", &host, "codex --version"])
        .env("GROVE_HOST_CLI",std::env::current_exe()?)
        .env("GROVE_HOST_AGENT",probe.agent)
        .env("GROVE_HOST_CONTEXT",context)
        .env("GROVE_NAMESPACE",namespace)
        .env("GROVE_HOST_SERVICE",probe.service)
        .env("GROVE_HOST_FILE",&file)
        .env("GROVE_HOST_FINGERPRINT",fingerprint)
        .env("SSH_ASKPASS",helper)
        .env("SSH_ASKPASS_REQUIRE","force")
        .stdin(Stdio::null()).stdout(Stdio::null()).status().context("Run OpenSSH")?;
    ensure!(status.success(), "SSH trust check failed for {host}");
    // OpenSSH can exit successfully even if writing known_hosts failed.
    let saved = Command::new("ssh-keygen")
        .args(["-F", &host, "-l", "-E", "sha256", "-f"])
        .arg(&file)
        .output()?;
    ensure!(
        saved.status.success()
            && String::from_utf8_lossy(&saved.stdout)
                .lines()
                .any(|l| l.split_whitespace().any(|word| word == fingerprint)),
        "Could not verify saved host key for {host}"
    );
    println!("Verified {host} {fingerprint}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use russh::{
        keys::{PrivateKey, ssh_key::private::Ed25519Keypair},
        server,
    };
    use tokio::io::{AsyncBufReadExt, BufReader};

    struct Host;
    impl server::Handler for Host {
        type Error = russh::Error;
        async fn auth_none(&mut self, _: &str) -> Result<server::Auth, Self::Error> {
            panic!("host key discovery should not log in")
        }
    }

    async fn probe(options: &[&str]) -> Result<String> {
        let mut args = vec!["mpai".into(), "ssh-fingerprint".into(), "assistant".into()];
        args.extend(options.iter().map(|v| v.to_string()));
        let probe = Probe::parse(&args)?;
        assert_eq!(probe.service, "multiplayer");
        let (client, server) = tokio::io::duplex(65536);
        let host = async {
            let mut server = BufReader::new(server);
            // MPAI selects SSH only after receiving the client's first byte.
            assert_eq!(server.fill_buf().await?.first(), Some(&b'S'));
            let mut config = server::Config::default();
            config
                .keys
                .push(PrivateKey::from(Ed25519Keypair::from_seed(&[9; 32])));
            let (_handle, session) = server::start_stream(Arc::new(config), server, Host).await?;
            let _ = session.await;
            Ok::<_, anyhow::Error>(())
        };
        let (output, result) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(probe.inspect(client), host)
        })
        .await?;
        result?;
        output
    }

    #[tokio::test]
    async fn openssh_pin_and_fingerprint_match() -> Result<()> {
        let line = probe(&["--known-hosts"]).await?;
        let key = line
            .strip_prefix("assistant.grove.invalid ")
            .context("wrong alias")?;
        assert!(key.starts_with("ssh-ed25519 "));
        assert_eq!(line.lines().count(), 1);
        // OpenSSH ssh-keygen -lf - for the test host above.
        let expected = "SHA256:doxiASlJnKSD9j+JpVoWpfEFHjUrsF9ZYr+cir4FYjo";
        assert_eq!(
            PublicKey::from_openssh(key)?
                .fingerprint(HashAlg::Sha256)
                .to_string(),
            expected
        );
        assert_eq!(probe(&[]).await?, expected);
        Ok(())
    }

    #[tokio::test]
    async fn incomplete_handshake_fails() {
        let args = ["mpai", "ssh-fingerprint", "assistant"].map(String::from);
        let (client, server) = tokio::io::duplex(1024);
        drop(server);
        assert!(Probe::parse(&args).unwrap().inspect(client).await.is_err());
    }

    #[test]
    fn reject_host_patterns_and_unexpected_flags() {
        for name in ["*", "a,b", "a\nb", "a b", "-option", ""] {
            let args = ["mpai", "ssh-fingerprint", name, "--known-hosts"].map(String::from);
            assert!(Probe::parse(&args).is_err());
        }
        let args = [
            "mpai",
            "ssh-fingerprint",
            "assistant",
            "--service",
            "--known-hosts",
        ]
        .map(String::from);
        assert!(Probe::parse(&args).is_err());
    }
}
