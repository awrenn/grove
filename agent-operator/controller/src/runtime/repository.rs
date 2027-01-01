//! Repository routing never chooses a volume or a compute node.
use super::*;
use std::collections::BTreeMap;

pub(super) const LABEL: &str = "runtime.grove/gitea";
pub(super) const DEFAULT: &str = "default";

pub(super) fn server(labels: &Value) -> Result<&str> {
    match labels.get(LABEL) {
        None => Ok(DEFAULT),
        Some(_) => plan::field(labels, LABEL),
    }
}

pub(super) fn endpoint<'a>(cfg: &'a Value, name: &str) -> Result<&'a Value> {
    ensure!(
        name.len() <= 40
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
        "invalid Gitea server name"
    );
    let entry = &cfg["giteaServers"][name];
    ensure!(entry.is_object(), "unknown Gitea server {name}");
    Ok(entry)
}

pub(super) fn url(cfg: &Value, name: &str) -> Result<String> {
    if name == DEFAULT {
        return Ok(cfg["repositoryUrl"]
            .as_str()
            .context("Gitea URL")?
            .to_owned());
    }
    let entry = endpoint(cfg, name)?;
    let scheme = plan::field(entry, "scheme")?;
    let host = plan::field(entry, "host")?;
    let port = entry["port"].as_u64().context("Gitea port")?;
    ensure!(
        matches!(scheme, "https" | "http")
            && (1..=65535).contains(&port)
            && host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b)),
        "invalid Gitea endpoint"
    );
    Ok(format!("{scheme}://{host}:{port}"))
}

pub(super) struct Pool<'a> {
    cfg: &'a Value,
    // Number of reservations and optional limit, including pending enrollment.
    counts: BTreeMap<&'a str, (u64, u64)>,
}
impl<'a> Pool<'a> {
    pub(super) fn new(cfg: &'a Value) -> Result<Self> {
        fn limit(value: &Value) -> Result<u64> {
            if value.is_null() {
                return Ok(u64::MAX);
            }
            value.as_u64().context("invalid Gitea capacity")
        }
        let mut counts = BTreeMap::from([(DEFAULT, (0, limit(&cfg["giteaCapacity"])?))]);
        if let Some(entries) = cfg["giteaServers"].as_object() {
            for (name, entry) in entries {
                ensure!(name != DEFAULT, "reserved server name");
                url(cfg, name)?;
                counts.insert(name, (0, limit(&entry["capacity"])?));
            }
        }
        Ok(Self { cfg, counts })
    }
    pub(super) fn count(&mut self, name: &str) {
        if let Some((used, _)) = self.counts.get_mut(name) {
            *used += 1;
        }
    }
    pub(super) fn choose(&mut self, identity: &str) -> Result<String> {
        let pinned = self.cfg["giteaAssignments"]
            .get(identity)
            .map(|s| s.as_str().context("invalid Gitea assignment"))
            .transpose()?;
        let name = self
            .counts
            .iter()
            .filter(|(id, (n, max))| n < max && pinned.is_none_or(|v| v == **id))
            .min_by_key(|(_, (n, _))| *n)
            .map(|(name, _)| *name)
            .context("no eligible Gitea server with capacity")?;
        self.count(name);
        Ok(name.to_owned())
    }
}

use rusqlite::{params, Connection, OptionalExtension};
pub(crate) fn routed(cfg: &Value, name: &str) -> Result<Value> {
    let mut routed = cfg.clone();
    routed["repositoryUrl"] = json!(url(cfg, name)?);
    if name != DEFAULT {
        let entry = endpoint(cfg, name)?;
        routed["writer"] = json!(plan::field(entry, "writer")?);
        routed["writerPath"] = json!(format!("/writers/{name}"));
        routed["readerPath"] = json!(format!("/memory-readers/{name}"));
    }
    Ok(routed)
}
pub(crate) fn lookup(db: &Connection, cfg: &Value, id: &str) -> Result<Option<String>> {
    let route: Option<(String, String)> = db
        .query_row(
            "SELECT server,remote FROM memory_routes WHERE agent=?",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((name, remote)) = route else {
        return Ok(None);
    };
    ensure!(
        published::remote(&routed(cfg, &name)?, id)?.0 == remote,
        "pinned mirror changed"
    );
    Ok(Some(name))
}
pub(crate) fn assign(db: &Connection, cfg: &Value, id: &str) -> Result<String> {
    if let Some(name) = lookup(db, cfg, id)? {
        return Ok(name);
    }
    let tx = db.unchecked_transaction()?;
    let mut pool = Pool::new(cfg)?;
    for (server, (used, _)) in &mut pool.counts {
        *used = tx
            .query_row(
                "SELECT used FROM memory_capacity WHERE server=?",
                [server],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or_default();
    }
    let name = pool.choose(id)?;
    let remote = published::remote(&routed(cfg, &name)?, id)?.0;
    tx.execute(
        "INSERT INTO memory_routes VALUES(?,?,?)",
        params![id, name, remote],
    )?;
    tx.execute(
        "INSERT INTO memory_capacity VALUES(?,1) ON CONFLICT(server) DO UPDATE SET used=used+1",
        [&name],
    )?;
    tx.commit()?;
    Ok(name)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn multi_server_pins_survive_capacity_and_configuration_changes() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(include_str!("../../../src/schema.sql"))?;
        let mut cfg = json!({"writer":"primary","repositoryUrl":"http://primary:3000","giteaCapacity":1,"giteaServers":{"west":{"scheme":"https","host":"west.example","port":443,"writer":"bot","capacity":2}},"giteaAssignments":{"a":"west"},"providers":{"memory-git":{"endpoints":[{}]}}});
        assert_eq!(assign(&db, &cfg, "a")?, "west");
        assert_eq!(assign(&db, &cfg, "b")?, DEFAULT);
        assert_eq!(assign(&db, &cfg, "c")?, "west");
        assert!(assign(&db, &cfg, "d").is_err());
        cfg["giteaAssignments"]["a"] = json!(DEFAULT);
        cfg["giteaServers"]["west"]["capacity"] = json!(0);
        assert_eq!(assign(&db, &cfg, "a")?, "west");
        let (key, url, profile) = published::binding(&routed(&cfg, "west")?, "a")?;
        assert_ne!(key, published::binding(&cfg, "a")?.0);
        assert!(url.starts_with("https://west.example:443/bot/memory-"));
        assert_eq!(profile["endpoints"][0]["host"], "west.example");
        cfg["giteaServers"]["west"]["host"] = json!("other.example");
        assert!(assign(&db, &cfg, "a").is_err());
        assert_eq!(assign(&db, &cfg, "b")?, DEFAULT);
        Ok(())
    }
}
