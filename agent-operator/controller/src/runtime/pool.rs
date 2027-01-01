//! Deployment-owned storage placement. Never derive a path from an agent name.
use super::*;
use kube::{
    core::{ApiResource, DynamicObject, GroupVersionKind},
    Client,
};
use rusqlite::{Connection, OptionalExtension};

pub(super) const OWNER: (u32, u32) = (10001, 10001);
pub(super) const SHARD: &str = "agents.grove/shard";
pub(super) const VOLUME: &str = "agents.grove/shard-uid";
fn home_resource() -> ApiResource {
    ApiResource::from_gvk_with_plural(
        &GroupVersionKind::gvk("agents.grove", "v1alpha1", "GroveHome"),
        "grovehomes",
    )
}
pub(super) fn homes(client: Client, cfg: &Value) -> Api<DynamicObject> {
    let resource = if cfg["pool"].is_object() {
        home_resource()
    } else {
        ApiResource::erase::<PersistentVolumeClaim>(&())
    };
    Api::default_namespaced_with(client, &resource)
}
pub(super) fn claim(i: u64) -> String {
    format!("grove-homes-{i}")
}
pub(super) fn path(uid: &str) -> Result<String> {
    let id = Uuid::parse_str(uid)?;
    ensure!(
        !id.is_nil() && id.to_string() == uid,
        "invalid pooled home UID"
    );
    Ok(format!("homes/{id}"))
}
fn available(db: &Connection, agent: &str, count: u64, limit: u64) -> Result<(u64, u64)> {
    ensure!(
        (1..=256).contains(&count) && limit == 1,
        "invalid pool geometry"
    );
    if let Some((shard, slot)) = db
        .query_row(
            "SELECT shard,slot FROM home_shards WHERE agent=?",
            [agent],
            |r| Ok((r.get::<_, u64>(0)?, r.get::<_, u64>(1)?)),
        )
        .optional()?
    {
        ensure!(
            shard < count && slot < limit,
            "home outside configured pool"
        );
        return Ok((shard, slot));
    }
    let mut stmt =
        db.prepare("SELECT slot FROM home_shards WHERE shard=? ORDER BY slot DESC LIMIT 1")?;
    for i in 0..count {
        let slot = stmt
            .query_row([i], |r| r.get::<_, u64>(0))
            .optional()?
            .map_or(0, |v| v + 1);
        if slot < limit {
            return Ok((i, slot));
        }
    }
    anyhow::bail!("home capacity exhausted")
}
fn pin(
    db: &Connection,
    agent: &str,
    index: u64,
    slot: u64,
    pvc: &str,
    uid: Option<&str>,
) -> Result<()> {
    ensure!(slot == 0, "each agent requires a dedicated claim");
    let written = db.execute(
        "INSERT INTO home_shards(agent,shard,slot,pvc_uid,home_uid)
         VALUES (?,?,?,?,?)
         ON CONFLICT(agent) DO UPDATE SET home_uid=COALESCE(home_shards.home_uid,excluded.home_uid)
         WHERE home_shards.shard=excluded.shard AND home_shards.slot=excluded.slot
           AND home_shards.pvc_uid=excluded.pvc_uid
           AND (home_shards.home_uid IS NULL OR home_shards.home_uid=excluded.home_uid)",
        params![agent, index, slot, pvc, uid],
    )?;
    ensure!(written == 1, "pooled home or shard replaced");
    Ok(())
}
pub(super) async fn volume(client: Client, cfg: &Value, i: u64) -> Result<String> {
    ensure!(
        i < cfg["pool"]["count"].as_u64().context("pool count")?,
        "unknown shard"
    );
    let pvc = Api::<PersistentVolumeClaim>::default_namespaced(client)
        .get(&claim(i))
        .await?;
    ensure!(
        pvc.metadata.deletion_timestamp.is_none()
            && pvc.labels().get(SHARD) == Some(&i.to_string())
            && pvc
                .labels()
                .get("openshell.ai/sandbox-attachable-workspace")
                .map(String::as_str)
                == cfg["workspace"].as_str()
            && pvc
                .spec
                .as_ref()
                .and_then(|s| s.storage_class_name.as_deref())
                == cfg["pool"]["className"].as_str(),
        "unverified shard"
    );
    pvc.uid().context("shard UID")
}
pub(super) async fn acquire(
    app: &App,
    a: &Agent,
    cfg: &Value,
    run: &str,
    grants: &str,
) -> Result<(String, String, Option<(u64, String)>)> {
    let agent = a.id();
    let task = a.workload();
    let name = format!("task-{task}-home");
    let pool = &cfg["pool"];
    ensure!(
        a.binding().is_none(),
        "static binding on pooled installation"
    );
    ensure!(
        Api::<PersistentVolumeClaim>::default_namespaced(app.client.clone())
            .get_metadata_opt(&name)
            .await?
            .is_none(),
        "agent already has a dedicated home"
    );
    let count = pool["count"].as_u64().context("shard count")?;
    let limit = pool["maxAgents"].as_u64().context("home limit")?;
    let api = homes(app.client.clone(), cfg);
    let current = api.get_opt(&name).await?;
    // Choose again under the database lock after the asynchronous PVC read.
    // Concurrent first boots can fill the candidate shard in the meantime.
    let (index, slot, pvc) = loop {
        let (candidate, _) = available(app.db.lock().await.connection(), &agent, count, limit)?;
        let volume_uid = volume(app.client.clone(), cfg, candidate).await?;
        let store = app.db.lock().await;
        let db = store.connection();
        let (index, slot) = available(db, &agent, count, limit)?;
        if candidate != index {
            continue;
        }
        let pvc = &volume_uid;
        let spec = json!({"agent":agent,"shard":index,"volume":pvc,"slot":slot});
        if let Some(obj) = &current {
            ensure!(
                obj.data["spec"] == spec
                    && obj.metadata.deletion_timestamp.is_none()
                    && obj.labels().get("agents.grove/agent") == Some(&agent)
                    && obj.labels().get("runtime.grove/task") == Some(&task)
                    && obj.labels().get(SHARD) == Some(&index.to_string())
                    && obj
                        .labels()
                        .get("openshell.ai/sandbox-attachable-workspace")
                        .map(String::as_str)
                        == cfg["workspace"].as_str(),
                "pooled home identity mismatch"
            );
        }
        pin(
            db,
            &agent,
            index,
            slot,
            pvc,
            current.as_ref().and_then(ResourceExt::uid).as_deref(),
        )?;
        break (index, slot, volume_uid);
    };
    let spec = json!({"agent":agent,"shard":index,"volume":pvc,"slot":slot});
    let obj = match current {
        Some(v) => v,
        None => {
            let home = json!({
                "apiVersion":"agents.grove/v1alpha1","kind":"GroveHome",
                "metadata":{"name":name,"annotations":{(LAYOUT):PRIVATE_HOME},"labels":{
                    "openshell.ai/sandbox-attachable-workspace":cfg["workspace"],
                    "openshell.ai/sandbox-attachable":"true","runtime.grove/task":task,
                    "agents.grove/agent":agent,(SHARD):index.to_string()
                }},
                "spec":spec
            });
            api.create(&PostParams::default(), &serde_json::from_value(home)?)
                .await?
        }
    };
    let uid = obj.uid().context("home UID")?;
    pin(
        app.db.lock().await.connection(),
        &agent,
        index,
        slot,
        &pvc,
        Some(&uid),
    )?;
    ensure!(
        obj.annotations().get(LAYOUT).map(String::as_str) == Some(PRIVATE_HOME),
        "invalid pooled home layout"
    );
    ensure!(
        obj.annotations().get("agents.grove/prepared") == Some(&format!("{uid}/{pvc}")),
        "awaiting shard preparation"
    );
    let patch = json!({"metadata":{
        "uid":uid,"resourceVersion":obj.resource_version(),
        "annotations":{"agents.grove/agent":agent,"agents.grove/run":run,"agents.grove/tools":grants}
    }});
    api.patch(&name, &PatchParams::default(), &Patch::Merge(patch))
        .await?;
    Ok((claim(index), uid, Some((index, pvc))))
}

// The parent directories stay under control of the node worker. No directory
// below an agent-writable path is opened or chowned by this process.
fn mkdir(path: &Path, owner: Option<(u32, u32)>) -> Result<()> {
    use std::os::unix::fs::{chown, DirBuilderExt, MetadataExt};
    match std::fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    let meta = path.symlink_metadata()?;
    ensure!(meta.is_dir(), "unsafe shard path");
    if let Some((uid, gid)) = owner {
        if meta.uid() != uid || meta.gid() != gid {
            chown(path, Some(uid), Some(gid))?;
        }
    } else {
        ensure!(
            meta.uid() == unsafe { libc::geteuid() },
            "untrusted home parent"
        );
    }
    Ok(())
}
fn prepare(root: &Path, uid: &str, owner: (u32, u32)) -> Result<()> {
    let base = root.join(path(uid)?);
    mkdir(&root.join("homes"), None)?;
    mkdir(&base, None)?;
    for dir in ["private", "memory", "history", "audit-core", "audit-site"] {
        mkdir(&base.join(dir), Some(owner))?;
    }
    Ok(())
}
async fn provision(
    api: &Api<DynamicObject>,
    obj: &DynamicObject,
    index: u64,
    pvc: &str,
) -> Result<()> {
    if obj.metadata.deletion_timestamp.is_some() {
        return Ok(());
    }
    let uid = obj.uid().context("home UID")?;
    let prepared = format!("{uid}/{pvc}");
    let spec = &obj.data["spec"];
    ensure!(
        spec["shard"] == index
            && spec["slot"] == 0
            && spec["volume"] == pvc
            && obj.labels().get("agents.grove/agent").map(String::as_str)
                == Some(plan::field(spec, "agent")?),
        "shard assignment mismatch"
    );
    if let Some(value) = obj.annotations().get("agents.grove/prepared") {
        ensure!(value == &prepared, "stale preparation");
    }
    tokio::task::spawn_blocking({
        let id = uid.clone();
        move || prepare(Path::new("/shard"), &id, OWNER)
    })
    .await??;
    if obj.annotations().contains_key("agents.grove/prepared") {
        return Ok(());
    }
    let patch = json!({"metadata":{
        "resourceVersion":obj.resource_version(),"uid":uid,
        "annotations":{"agents.grove/prepared":prepared}
    }});
    api.patch(
        &obj.name_any(),
        &PatchParams::default(),
        &Patch::Merge(patch),
    )
    .await?;
    Ok(())
}
fn stage_launcher(root: &Path, binary: &Path) -> Result<()> {
    use std::{
        fs,
        io::Write,
        os::unix::fs::{OpenOptionsExt, PermissionsExt},
    };
    let dir = root.join("bootstrap");
    mkdir(&dir, None)?;
    let target = dir.join("grove-init");
    let data = fs::read(binary)?;
    ensure!(data.starts_with(b"\x7fELF"), "invalid launcher");
    // Atomic publication keeps already running bind mounts on their old inode.
    let tmp = dir.join(Uuid::new_v4().to_string());
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o500)
        .open(&tmp)?;
    file.write_all(&data)?;
    file.set_permissions(fs::Permissions::from_mode(0o555))?;
    file.sync_all()?;
    drop(file);
    fs::rename(tmp, &target)?;
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}
pub(crate) async fn serve() -> Result<()> {
    use futures_util::StreamExt;
    use kube::runtime::{
        controller::{Action, Config, Controller},
        watcher,
    };
    let cfg = settings()?;
    let index = std::env::var("GROVE_SHARD")?.parse()?;
    let client = Client::try_default().await?;
    let pvc = volume(client.clone(), &cfg, index).await?;
    if handoff::enabled(&cfg) {
        stage_launcher(Path::new("/shard"), Path::new("/usr/local/bin/grove-init"))?;
    }
    let api = homes(client, &cfg);
    let events = Controller::new_with(
        api.clone(),
        watcher::Config::default()
            .labels(&format!("{SHARD}={index}"))
            .page_size(256),
        home_resource(),
    )
    .with_config(Config::default().concurrency(4))
    .run(
        |obj, ctx| async move {
            let (api, index, pvc) = &*ctx;
            provision(api, &obj, *index, pvc)
                .await
                .map_err(std::io::Error::other)?;
            Ok::<_, std::io::Error>(Action::await_change())
        },
        |obj, error, _| {
            eprintln!("prepare {}: {error}", obj.name_any());
            Action::requeue(std::time::Duration::from_secs(5))
        },
        std::sync::Arc::new((api, index, pvc)),
    );
    tokio::pin!(events);
    while let Some(event) = events.next().await {
        if let Err(error) = event {
            eprintln!("home reconciliation: {error}");
        }
    }
    anyhow::bail!("home watch ended")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reservation_is_sticky_and_bounded() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(include_str!("../../../src/schema.sql"))?;
        assert!(available(&db, "1", 2, 2).is_err());
        assert_eq!(available(&db, "1", 2, 1)?, (0, 0));
        pin(&db, "1", 0, 0, "volume", Some("1"))?;
        assert_eq!(available(&db, "next", 2, 1)?, (1, 0));
        assert!(available(&db, "next", 1, 1).is_err());
        assert!(pin(&db, "1", 0, 0, "new", Some("1")).is_err());
        assert!(pin(&db, "1", 0, 0, "volume", None).is_err());
        assert!(pin(&db, "1", 0, 0, "volume", Some("replacement")).is_err());
        assert!(pin(&db, "other", 0, 1, "volume", None).is_err());
        assert!(pin(&db, "other", 0, 0, "volume", None).is_err());
        assert_eq!(available(&db, "1", 2, 1)?, (0, 0));
        Ok(())
    }
    #[test]
    fn private_paths_do_not_follow_symlinks() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let a = Uuid::new_v4().to_string();
        let b = Uuid::new_v4().to_string();
        let owner = unsafe { (libc::geteuid(), libc::getegid()) };
        prepare(root, &a, owner)?;
        let neighbor = root.join(path(&a)?).join("private");
        std::fs::write(neighbor.join("keep"), "ok")?;
        std::os::unix::fs::symlink(&neighbor, root.join(path(&b)?))?;
        assert!(prepare(root, &b, owner).is_err());
        assert!(prepare(root, "../escape", owner).is_err());
        prepare(root, &a, owner)?;
        assert_eq!(std::fs::read_to_string(neighbor.join("keep"))?, "ok");
        assert!(!neighbor.join("memory").exists());
        Ok(())
    }
}
