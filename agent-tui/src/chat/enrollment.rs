//! Enrollment uses the selected transport. After issuance
//! management requests require a session or an enrolled device.
use super::*;
#[path = "provision.rs"]
mod provision;

use sha2::{Digest, Sha256};

async fn exchange<S: AsyncReadExt + AsyncWriteExt + Unpin>(
    mut stream: S,
    req: &Value,
) -> Result<Value> {
    let data = serde_json::to_vec(req)?;
    stream.write_u32(data.len().try_into()?).await?;
    stream.write_all(&data).await?;
    let n = stream.read_u32().await?;
    ensure!(n <= 12 * 1024 * 1024, "oversized response");
    let mut reply = vec![0; n as usize];
    stream.read_exact(&mut reply).await?;
    let v: Value = serde_json::from_slice(&reply)?;
    if let Some(e) = v["error"].as_str() {
        bail!("{e}")
    }
    Ok(v)
}
pub async fn rpc(pods: &crate::events::Operator, req: Value) -> Result<Value> {
    let enrollment = matches!(req["identity"].as_str(), Some("init" | "collect"));
    let mut req = req;
    if !enrollment
        && req["identity"] != "renew"
        && let Some(token) = login::session(pods).await?
    {
        req["bearer"] = json!(token);
        return send(pods, &req, true).await;
    }
    send(pods, &req, enrollment).await
}
pub(super) async fn send(
    pods: &crate::events::Operator,
    req: &Value,
    enrollment: bool,
) -> Result<Value> {
    let port = if enrollment { 9101 } else { 9100 };
    let mut pf = crate::events::forward(pods, port).await?;
    let stream = pf.take_stream(port).context("missing enrollment port")?;
    let result = if enrollment {
        exchange(stream, req).await
    } else {
        let d = directory()?;
        let bundle = serde_json::from_slice(&fs::read(d.join("identity.json"))?)?;
        let tls = credentials(&d, &bundle)?
            .connect("mailbox.internal".try_into()?, stream)
            .await?;
        exchange(tls, req).await
    };
    pf.abort();
    result
}
fn store(dir: &Path, bundle: &Value) -> Result<()> {
    credentials(dir, bundle)?;
    let id = bundle["id"].as_str().context("missing identity")?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(&serde_json::to_vec_pretty(bundle)?)?;
    tmp.as_file().sync_all()?;
    tmp.persist(dir.join("identity.json"))?;
    println!("Installed {id}");
    Ok(())
}
pub fn identity(ctx: &str, ns: &str, group: &str, args: Vec<String>) -> Result<()> {
    let op = args.first().context("Missing identity command")?.as_str();
    if op == "init" && crate::network::endpoint(ctx).is_some() {
        ensure!(
            std::env::var_os("GROVE_BOOTSTRAP_SECRET").is_none(),
            "Bootstrap requires the private Kubernetes transport"
        );
    }
    let dir = directory()?;
    let pending = dir.join("pending.json");
    if group == "identity" && op == "request" {
        ensure!(
            args.len() == 3 && args[1] == "--username",
            "Expected identity request --username NAME"
        );
        return provision::offline(&dir, ctx, ns, &args[2]);
    }
    if group == "users" && matches!(op, "create" | "rbac") {
        return tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(provision::manage(ctx, ns, &args));
    }
    if group == "agent" {
        ensure!(
            op == "request" && args.len() == 2,
            "Expected agent request JSON"
        );
        let mut req: Value = serde_json::from_str(&args[1])?;
        ensure!(req.is_object(), "Expected an object");
        req["identity"] = json!("agent");
        return tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let pods = crate::events::operator_connection(ctx, ns).await?;
                println!("{}", rpc(&pods, req).await?);
                Ok(())
            });
    }
    let arg = || args.get(1).context("Missing request or device ID");
    let req = match (group, op, args.len()) {
        ("identity", "init", 3) if args[1] == "--username" => {
            ensure!(
                !dir.join("identity.json").exists() && !pending.exists(),
                "Identity already configured or pending"
            );
            json!({"identity":"init","username":args[2],"csr":request(&dir)?,"bootstrap":std::env::var("GROVE_BOOTSTRAP_SECRET").ok()})
        }
        ("identity", "status", 1) if pending.exists() => {
            let p: Value = serde_json::from_slice(&fs::read(&pending)?)?;
            ensure!(
                p["context"] == ctx && p["namespace"] == ns,
                "Pending request belongs to another cluster"
            );
            json!({"identity":"collect","id":p["request"]})
        }
        ("identity", "renew", 1) => json!({"identity":"renew","csr":request(&dir)?}),
        ("identity", "status" | "devices" | "requests" | "history", 1)
        | ("users", "pending" | "list" | "audit", 1) => json!({"identity":op}),
        ("users", "disconnect" | "suspend" | "resume", 2) => {
            json!({"identity":op,"username":arg()?})
        }
        ("identity" | "users", "approve" | "reject", 2) | ("identity", "revoke", 2) => {
            json!({"identity":op,"id":arg()?})
        }
        _ => bail!(
            "Expected identity init --username NAME, status, renew, devices, requests, approve ID, reject ID, revoke ID, history or users pending, approve ID, reject ID, list, disconnect NAME, suspend NAME, resume NAME, audit"
        ),
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pods = crate::events::operator_connection(ctx, ns).await?;
            // Record the recovery handle before any request that issues or replaces
            // a credential. A dropped reply must not strand the initial administrator.
            if let Some(csr) = req["csr"].as_str() {
                let id = format!("{:x}", Sha256::digest(csr.as_bytes()));
                let mut options = fs::OpenOptions::new();
                #[cfg(unix)]
                options.mode(0o600);
                let mut f = options.write(true).create_new(true).open(&pending)?;
                f.write_all(&serde_json::to_vec(
                    &json!({"request":id,"namespace":ns,"context":ctx}),
                )?)?;
                f.sync_all()?;
            }
            let mut v = rpc(&pods, req)
                .await
                .context("Identity request failed. Check grove identity status before retrying")?;
            if op == "init" {
                let id = v["request"].as_str().context("missing request")?.to_owned();

                println!("Request {id}. Check with grove identity status.");
                v = rpc(&pods, json!({"identity":"collect","id":id})).await?;
            }
            if op == "status" && pending.exists() {
                let p: Value = serde_json::from_slice(&fs::read(&pending)?)?;
                if let Some(user) = p["offline"].as_str() {
                    ensure!(
                        v["state"] != "unknown",
                        "Waiting for administrator to submit the offline request"
                    );
                    if v.get("certificate").is_some() {
                        ensure!(v["id"] == format!("human:{user}"), "Unexpected account");
                    }
                }
            }
            if v.get("certificate").is_some() {
                store(&dir, &v)?;
                if pending.exists() {
                    fs::remove_file(pending)?;
                }
            } else {
                if v["state"] == "pending" {
                    let p: Value = serde_json::from_slice(&fs::read(&pending)?)?;
                    v["request"] = p["request"].clone();
                }
                if matches!(
                    v["state"].as_str(),
                    Some("expired" | "rejected" | "unknown")
                ) {
                    fs::remove_file(pending)?;
                }
                println!("{}", serde_json::to_string_pretty(&v)?);
            }
            Ok(())
        })
}
