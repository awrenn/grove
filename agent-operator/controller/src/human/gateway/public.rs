//! Public HTTPS on the external gateway only. No Kubernetes client or operator transport.
use anyhow::{ensure, Result};
use axum::{
    body::Body,
    http::{header, StatusCode},
    routing::get,
    Json, Router,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{path::Path, sync::Arc, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};

const SKILLS: &str = include_str!(concat!(env!("OUT_DIR"), "/skills"));
const TARGETS: &[&str] = &[
    "x86_64-unknown-linux-musl",
    "aarch64-unknown-linux-musl",
    "x86_64-apple-darwin",
    "aarch64-apple-darwin",
    "x86_64-pc-windows-msvc",
    "aarch64-pc-windows-msvc",
];

#[derive(serde::Deserialize)]
struct Skill {
    name: String,
    description: String,
}

pub(super) fn router(dir: Option<&Path>) -> Result<Router> {
    let mut router = Router::new();
    let mut skills = vec![];
    for (expected, text) in include_str!("skills/catalog.txt")
        .lines()
        .zip(SKILLS.split_terminator('\0'))
    {
        let (yaml, _) = text
            .strip_prefix("---\n")
            .and_then(|t| t.split_once("\n---\n"))
            .ok_or_else(|| anyhow::anyhow!("skill frontmatter"))?;
        let Skill { name, description } = serde_yaml::from_str(yaml)?;
        ensure!(name == expected, "public skill name mismatch: {name}");
        let url = format!("/.well-known/agent-skills/{name}/SKILL.md");
        skills.push(json!({"name":name,"description":description,"type":"skill-md","url":url,"digest":format!("sha256:{:x}",Sha256::digest(text))}));
        router = router.route(
            &url,
            get(move || async move {
                (
                    [(header::CONTENT_TYPE, "text/markdown; charset=utf-8")],
                    text,
                )
            }),
        );
    }
    let index = json!({"$schema":"https://schemas.agentskills.io/discovery/0.2.0/schema.json","skills":skills});
    router = router.route("/.well-known/agent-skills/index.json", get(Json(index)));
    if let Some(dir) = dir {
        let mut binaries = vec![];
        let slots = Arc::new(tokio::sync::Semaphore::new(8));
        for &target in TARGETS {
            let suffix = if target.contains("windows") {
                ".exe"
            } else {
                ""
            };
            let name = format!("grove-{target}{suffix}");
            let path = dir.join(&name);
            if !path.try_exists()? {
                continue;
            }
            ensure!(
                path.symlink_metadata()?.is_file(),
                "expected a regular file: {name}"
            );
            let mut digest = Sha256::new();
            let size = std::io::copy(&mut std::fs::File::open(&path)?, &mut digest)?;
            ensure!(size > 0, "empty binary: {name}");
            let url = format!("/downloads/{name}");
            binaries.push(json!({"target":target,"url":url,"size":size,"sha256":format!("{:x}",digest.finalize())}));
            let slots = slots.clone();
            router = router.route(
                &url,
                get(move || {
                    let path = path.clone();
                    let slots = slots.clone();
                    async move {
                        let permit = slots
                            .try_acquire_owned()
                            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
                        let file = tokio::fs::File::open(path)
                            .await
                            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
                        let stream = futures_util::stream::try_unfold(
                            (file, permit),
                            |(mut file, permit)| async move {
                                let mut buf = vec![0; 65536];
                                let n = file.read(&mut buf).await?;
                                buf.truncate(n);
                                Ok::<_, std::io::Error>((n != 0).then_some((buf, (file, permit))))
                            },
                        );
                        Ok::<_, StatusCode>((
                            [
                                (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
                                (header::CONTENT_LENGTH, size.to_string()),
                            ],
                            Body::from_stream(stream),
                        ))
                    }
                }),
            );
        }
        ensure!(!binaries.is_empty(), "no Grove binaries in download volume");
        router = router.route(
            "/downloads/index.json",
            get(Json(json!({"binaries":binaries}))),
        );
    }
    Ok(router)
}

pub(super) async fn serve(
    io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    tag: [u8; 4],
    routes: Router,
) -> Result<()> {
    let (read, write) = tokio::io::split(io);
    let stream = tokio::io::join(std::io::Cursor::new(tag).chain(read), write);
    let conn = hyper::server::conn::http1::Builder::new()
        .keep_alive(false)
        .timer(hyper_util::rt::TokioTimer::new())
        .header_read_timeout(Duration::from_secs(8))
        .max_buf_size(16384)
        .serve_connection(
            hyper_util::rt::TokioIo::new(stream),
            hyper_util::service::TowerToHyperService::new(routes),
        );
    tokio::time::timeout(Duration::from_secs(180), conn).await??;
    Ok(())
}
