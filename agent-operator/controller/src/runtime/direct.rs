//! Native OpenShell service identity must be known before the owner is launched.
//! The run names the service. Physical sandbox IDs authorize both ends.
use super::*;
pub(super) const LABEL: &str = "runtime.grove/direct-mcp";
pub(super) const SITE: &str = "runtime.grove/site-mcp";
pub(super) const PORT: u16 = 9443;

pub(super) fn peer(run: &str) -> Result<String> {
    let id = Uuid::parse_str(run)?;
    ensure!(!id.is_nil() && id.to_string() == run, "invalid MCP run");
    // OpenShell caps each readable DNS segment at 19 characters.
    Ok(format!("md-{}", &hash(run)[..16]))
}

pub(super) fn site_peer(run: &str) -> Result<String> {
    Ok(peer(run)?.replacen("md-", "ms-", 1))
}

pub(super) fn split(row: &Value) -> bool {
    row["labels"][SITE] == "enabled"
}
pub(super) fn site(row: &Value) -> bool {
    row["labels"][SITE] == "peer"
}

pub(super) fn names(row: &Value, owner: Uuid) -> Result<Vec<String>> {
    ensure!(!site(row), "expected MCP owner");
    let mut names = vec![name(row, owner)?];
    if split(row) {
        names.push(site_peer(plan::field(&row["labels"], RUN)?)?);
    }
    Ok(names)
}

pub(super) fn enabled(cfg: &Value, grants: &str) -> Result<bool> {
    let server = &cfg["additionalServer"];
    if server.is_null() {
        return Ok(false);
    }
    ensure!(
        cfg["directMcpDomain"].is_string(),
        "additional MCP server requires direct transport"
    );
    let key = plan::field(server, "name")?;
    ensure!(
        !matches!(key, "grove" | "agents" | "memory")
            && key.bytes().all(|c| c.is_ascii_lowercase()),
        "invalid additional MCP name"
    );
    plan::field(server, "image")?;
    ensure!(
        server["command"]
            .as_array()
            .and_then(|a| a.first())
            .and_then(Value::as_str)
            .is_some_and(|p| p.starts_with('/')),
        "missing MCP command"
    );
    if server["inventory"] == true {
        ensure!(
            cfg["toolProfiles"].is_object(),
            "inventory server requires profiles"
        );
        Ok(true)
    } else {
        ensure!(
            !cfg["toolProfiles"].is_object(),
            "profile servers require inventory"
        );
        Ok(grants.split('.').any(|g| g == key))
    }
}

pub(super) fn manifest(cfg: &Value, run: &str) -> Result<Value> {
    let server = &cfg["additionalServer"];
    let host = site_endpoint(cfg, run)?;
    let mut map =
        json!({"grove":{"inventory":format!("https://{}:{PORT}/inventory",endpoint(cfg,run)?)}});
    map[plan::field(server, "name")?] = if server["inventory"] == true {
        json!({"inventory":format!("https://{host}:{PORT}/inventory")})
    } else {
        json!({"url":format!("https://{host}:{PORT}/mcp")})
    };
    Ok(map)
}

pub(super) fn site_endpoint(cfg: &Value, run: &str) -> Result<String> {
    service_endpoint(cfg, &site_peer(run)?)
}

pub(super) fn name(row: &Value, owner: Uuid) -> Result<String> {
    if site(row) {
        return site_peer(plan::field(&row["labels"], LABEL)?);
    }
    match row["labels"].get(LABEL) {
        None => Ok(pairs::name(owner)),
        Some(run) => peer(run.as_str().context("invalid MCP binding")?),
    }
}

pub(super) fn endpoint(cfg: &Value, run: &str) -> Result<String> {
    service_endpoint(cfg, &peer(run)?)
}

fn service_endpoint(cfg: &Value, peer: &str) -> Result<String> {
    let domain = plan::field(cfg, "directMcpDomain")?;
    let workspace = plan::field(cfg, "workspace")?;
    let service = format!("{workspace}--{peer}");
    ensure!(
        workspace.len() <= 19
            && service.len() <= 63
            && service.starts_with(|c: char| c.is_ascii_lowercase())
            && service
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-'),
        "invalid MCP service name"
    );
    Ok(format!("{service}.{domain}"))
}

pub(super) fn resolve(cfg: &Value, row: &Value) -> Result<(String, u16)> {
    let labels = &row["labels"];
    let run = plan::field(labels, RUN)?;
    ensure!(labels[LABEL] == run, "wrong direct MCP run");
    Ok((endpoint(cfg, run)?, PORT))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn distinct_runs_reuse_the_port_but_never_the_authority() -> Result<()> {
        let cfg = json!({"workspace":"test","directMcpDomain":"example.svc.cluster.local","policy":{"filesystem_policy":{"read_write":[]}}});
        let make = || {
            let id = Uuid::new_v4().to_string();
            json!({"labels":{(RUN):id,(LABEL):id}})
        };
        let a = make();
        let mut b = make();
        let (host, port) = resolve(&cfg, &a)?;
        assert_eq!(port, PORT);
        assert_eq!(
            host,
            format!(
                "test--{}.example.svc.cluster.local",
                peer(plan::field(&a["labels"], RUN)?)?
            )
        );
        assert_eq!(peer(plan::field(&a["labels"], RUN)?)?.len(), 19);
        assert_ne!(resolve(&cfg, &b)?.0, host);
        let policy = policy(&cfg, &host, port);
        let endpoint = &policy["network_policies"]["agent-tools"]["endpoints"][0];
        assert_eq!(endpoint["host"], host);
        assert_eq!(
            endpoint["rules"],
            json!([{"allow":{"method":"GET","path":"/inventory"}},{"allow":{"method":"POST","path":"/mcp/**"}}])
        );

        assert!(resolve(&json!({}), &a).is_err());
        b["labels"][LABEL] = a["labels"][LABEL].clone();
        assert!(resolve(&cfg, &b).is_err());
        Ok(())
    }
}
