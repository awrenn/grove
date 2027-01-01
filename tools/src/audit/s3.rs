//! OpenShell signs the outbound PUT. No AWS credential is supplied by the tools host.
use super::publisher::Sink;
use anyhow::{ensure, Context, Result};
use reqwest::{redirect::Policy, Client, Url};
use serde_json::Value;
use std::time::Duration;
use uuid::Uuid;

pub(super) struct S3 {
    client: Client,
    base: Url,
}
impl S3 {
    pub(super) fn new(config: &Value) -> Result<Self> {
        let base = endpoint(config)?;
        let mut builder = Client::builder()
            .no_proxy()
            .https_only(true)
            .redirect(Policy::none())
            .timeout(Duration::from_secs(15));
        let pem = std::fs::read("/run/openshell-supervisor-ca/material/ca-bundle.crt")?;
        for cert in reqwest::Certificate::from_pem_bundle(&pem)? {
            builder = builder.add_root_certificate(cert);
        }
        Ok(Self {
            client: builder.build()?,
            base,
        })
    }
}
impl Sink for S3 {
    async fn submit(&self, batch: &str, bytes: &[u8]) -> Result<()> {
        let target = destination(&self.base, batch, bytes)?;
        put(&self.client, target, bytes.to_vec()).await
    }
}

fn endpoint(config: &Value) -> Result<Url> {
    let mut target = Url::parse(config["endpoint"].as_str().context("endpoint")?)?;
    ensure!(
        target.scheme() == "https"
            && target.username().is_empty()
            && target.password().is_none()
            && target.path() == "/"
            && target.query().is_none()
            && target.fragment().is_none()
    );
    let bucket = config["bucket"].as_str().context("bucket")?;
    ensure!(
        !bucket.is_empty()
            && bucket
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    );
    target.set_path(&format!("/{bucket}/events/"));
    Ok(target)
}

fn destination(base: &Url, batch: &str, body: &[u8]) -> Result<Url> {
    let batch = Uuid::parse_str(batch)?;
    let mut lines = body.split(|b| *b == b'\n').filter(|l| !l.is_empty());
    let event: Value = serde_json::from_slice(lines.next().context("empty batch")?)?;
    let identity = &event["identity"];
    let agent = Uuid::parse_str(identity["agentUid"].as_str().context("agent")?)?;
    let run = Uuid::parse_str(identity["runUid"].as_str().context("run")?)?;
    let peer = identity["peer"].as_str().context("peer")?;
    ensure!(matches!(peer, "core" | "site"));
    for line in lines {
        let other: Value = serde_json::from_slice(line)?;
        ensure!(other["identity"] == *identity, "mixed batch");
    }
    let day = chrono::DateTime::parse_from_rfc3339(event["at"].as_str().context("time")?)?
        .with_timezone(&chrono::Utc)
        .date_naive();
    Ok(base.join(&format!("{agent}/{day}/{run}/{peer}/{batch}.jsonl"))?)
}

async fn put(client: &Client, target: Url, body: Vec<u8>) -> Result<()> {
    let response = client
        .put(target)
        .header("Content-Type", "application/x-ndjson")
        .header("x-amz-acl", "bucket-owner-full-control")
        .body(body)
        .send()
        .await?;
    ensure!(response.status() == 200, "PUT was not acknowledged");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{
        io::{Read, Write},
        net::TcpListener,
    };
    #[tokio::test]
    async fn stable_keys_and_scoped_requests() -> Result<()> {
        let server = TcpListener::bind("127.0.0.1:0")?;
        let cfg = json!({"endpoint":"https://s3.example.test","bucket":"grove-audit"});
        let agent = Uuid::new_v4().to_string();
        let run = Uuid::new_v4().to_string();
        let batch = Uuid::new_v4().to_string();
        let mut event = json!({"at":"2026-12-31T01:00:00+00:00","identity":{"agentUid":agent,"runUid":run,"peer":"site"}});
        let original = format!("{event}\n");
        let target = destination(&endpoint(&cfg)?, &batch, original.as_bytes())?;
        assert_eq!(
            target.path(),
            format!("/grove-audit/events/{agent}/2026-12-31/{run}/site/{batch}.jsonl")
        );
        assert_eq!(
            target,
            destination(&endpoint(&cfg)?, &batch, original.as_bytes())?
        );
        event["identity"]["peer"] = json!("core");
        assert!(destination(
            &endpoint(&cfg)?,
            &batch,
            format!("{original}{event}").as_bytes()
        )
        .is_err());
        let mut target = target;
        target.set_scheme("http").unwrap();
        let insecure = json!({"endpoint":"http://s3.example.test","bucket":"grove-audit"});
        assert!(endpoint(&insecure).is_err());
        target.set_ip_host(server.local_addr()?.ip()).unwrap();
        target.set_port(Some(server.local_addr()?.port())).unwrap();
        let expected = original.clone();
        let task = std::thread::spawn(move || {
            for status in ["503 Service Unavailable", "200 OK"] {
                let (mut stream, _) = server.accept().unwrap();
                let mut data = [0; 4096];
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut n = 0;
                loop {
                    let count = stream.read(&mut data[n..]).unwrap();
                    assert!(count > 0, "incomplete PUT");
                    n += count;
                    if let Some(end) = data[..n].windows(4).position(|w| w == b"\r\n\r\n") {
                        if n >= end + 4 + expected.len() {
                            assert_eq!(&data[end + 4..n], expected.as_bytes());
                            break;
                        }
                    }
                }
                let request = String::from_utf8_lossy(&data[..n]);
                assert!(request.starts_with("PUT /grove-audit/events/"));
                assert!(request
                    .to_ascii_lowercase()
                    .contains("x-amz-acl: bucket-owner-full-control"));
                assert!(!request.to_ascii_lowercase().contains("authorization:"));
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
            }
        });
        assert!(put(
            &Client::builder().no_proxy().build()?,
            target.clone(),
            original.as_bytes().to_vec()
        )
        .await
        .is_err());
        put(
            &Client::builder().no_proxy().build()?,
            target,
            original.into_bytes(),
        )
        .await?;
        task.join().unwrap();
        Ok(())
    }
}
