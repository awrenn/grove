//! Shared publication for SQLite and per-agent archives. Only ciphertext reaches the destination.
mod differential;
use anyhow::{ensure, Context, Result};
use differential::{Index, Plan};
use rusqlite::{backup::Backup, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::{self, File},
    io::{Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};
use uuid::Uuid;

const PAYLOAD: &str = "agent.db.age";
const AGENT_FORMAT: &str = "grove-agent/v1";
fn payload(format: &str) -> &'static str {
    if format == AGENT_FORMAT {
        "agent.tar.age"
    } else {
        PAYLOAD
    }
}
const MANIFEST: &str = "manifest.json";
const FORMAT: &str = "grove-operator-sqlite/v1";

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
    format: String,
    schedule_uid: String,
    created_at: String,
    operator_image: String,
    recipients: Vec<String>,
    schema_version: i64,
    sha256: String,
    bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    milestone_tick: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base_snapshot: Option<String>,
}

fn create(path: &Path) -> Result<File> {
    Ok(File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?)
}

fn snapshot(source: &Path, scratch: &Path) -> Result<i64> {
    let src = Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    src.busy_timeout(Duration::from_secs(5))?;
    create(scratch)?;
    let mut out = Connection::open_with_flags(scratch, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    Backup::new(&src, &mut out)?.run_to_completion(256, Duration::from_millis(5), None)?;
    drop(src);
    ensure!(
        out.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))? == "ok",
        "snapshot failed integrity check"
    );
    // Refuse a valid but empty or unrelated database.
    out.prepare("SELECT uid FROM runs LIMIT 1")?;
    out.prepare("SELECT uid FROM named_agents LIMIT 1")?;
    Ok(out.query_row("PRAGMA schema_version", [], |r| r.get(0))?)
}

fn digest(path: &Path) -> Result<(String, u64)> {
    let mut sha = Sha256::new();
    let bytes = std::io::copy(&mut File::open(path)?, &mut sha)?;
    Ok((format!("{:x}", sha.finalize()), bytes))
}

fn publish(dir: &Path, db: &Path, mut manifest: Manifest, index: Option<Index>) -> Result<()> {
    let path = dir.join(payload(&manifest.format));
    let mut file = create(&path)?;
    let mut command = Command::new("age");
    for key in &manifest.recipients {
        command.arg("-r").arg(key);
    }
    let mut child = command
        .arg(db)
        .stdout(Stdio::piped())
        .spawn()
        .context("start age")?;
    let mut sha = Sha256::new();
    // Hash the stream before storage and compare with the persisted bytes.
    let result = (|| -> Result<()> {
        let mut encrypted = child.stdout.take().context("age output")?;
        let mut buf = vec![0; 128 * 1024];
        loop {
            let n = encrypted.read(&mut buf)?;
            if n == 0 {
                break;
            }
            sha.update(&buf[..n]);
            file.write_all(&buf[..n])?;
            manifest.bytes += n as u64;
        }
        Ok(())
    })();
    let status = child.wait()?;
    result?;
    ensure!(status.success(), "age encryption failed");
    ensure!(manifest.bytes > 0, "empty encrypted snapshot");
    file.sync_all()?;
    drop(file);
    manifest.sha256 = format!("{:x}", sha.finalize());
    let (hash, size) = digest(&path)?;
    ensure!(
        size == manifest.bytes && hash == manifest.sha256,
        "encrypted snapshot readback failed"
    );
    if let Some(index) = index {
        let sealed = index.seal(&manifest)?;
        let mut file = create(&dir.join(differential::INDEX))?;
        file.write_all(&sealed)?;
        file.sync_all()?;
        ensure!(
            fs::read(dir.join(differential::INDEX))? == sealed,
            "index readback failed"
        );
    }
    let mut metadata = create(&dir.join(MANIFEST))?;
    serde_json::to_writer_pretty(&mut metadata, &manifest)?;
    metadata.write_all(b"\n")?;
    metadata.sync_all()?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

fn snapshots(root: &Path, uid: &str, format: &str) -> Result<Vec<(PathBuf, Manifest)>> {
    let mut complete = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir()
            || !entry.file_name().to_string_lossy().starts_with("snapshot-")
        {
            continue;
        }
        let path = entry.path();
        let meta = path.join(MANIFEST);
        if !meta.is_file() {
            continue;
        }
        let m: Manifest = serde_json::from_slice(&fs::read(meta)?)?;
        if m.format == format
            && m.schedule_uid == uid
            && path
                .join(payload(format))
                .symlink_metadata()
                .is_ok_and(|m| m.is_file())
        {
            complete.push((path, m));
        }
    }
    complete.sort_unstable_by(|a, b| {
        b.1.created_at
            .cmp(&a.1.created_at)
            .then_with(|| b.0.cmp(&a.0))
    });
    Ok(complete)
}

fn prune(root: &Path, uid: Uuid, keep: usize, latest: &Path, format: &str) -> Result<()> {
    let mut complete = snapshots(root, &uid.to_string(), format)?;
    // The new restore point always wins even if the node clock moved backwards.
    let pos = complete
        .iter()
        .position(|(p, _)| p == latest)
        .context("published snapshot missing")?;
    complete[..=pos].rotate_right(1);
    let bases: std::collections::HashSet<_> = complete
        .iter()
        .take(keep)
        .filter_map(|(_, m)| m.base_snapshot.clone())
        .collect();
    for (dir, _) in complete.into_iter().skip(keep) {
        if bases.contains(dir.file_name().unwrap().to_string_lossy().as_ref()) {
            continue;
        }
        fs::remove_file(dir.join(payload(format)))?;
        if dir.join(differential::INDEX).is_file() {
            fs::remove_file(dir.join(differential::INDEX))?;
        }
        fs::remove_file(dir.join(MANIFEST))?;
        fs::remove_dir(dir)?;
    }
    Ok(())
}

fn execute(
    source: &Path,
    scratch: &Path,
    destination: &Path,
    uid: Uuid,
    keep: usize,
    recipients: &[String],
    image: String,
) -> Result<PathBuf> {
    archive(
        scratch,
        destination,
        uid,
        keep,
        recipients,
        image,
        FORMAT,
        |db, _, manifest| {
            manifest.schema_version = snapshot(source, db)?;
            Ok(None)
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn archive(
    scratch: &Path,
    destination: &Path,
    uid: Uuid,
    keep: usize,
    recipients: &[String],
    image: String,
    format: &str,
    prepare: impl FnOnce(&Path, &Path, &mut Manifest) -> Result<Option<Index>>,
) -> Result<PathBuf> {
    ensure!(
        keep > 0 && super::valid_recipients(recipients),
        "invalid retention or recipient"
    );
    let root = destination.join(uid.to_string());
    fs::create_dir_all(&root)?;
    ensure!(
        root.symlink_metadata()?.is_dir(),
        "invalid backup directory"
    );
    let lock = File::options()
        .create(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .open(root.join(".lock"))?;
    lock.try_lock()
        .context("another backup holds the schedule lock")?;
    let id = Uuid::new_v4();
    let db = scratch.join(format!("{id}.db"));
    let partial = root.join(format!(".partial-{id}"));
    let created_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let target = root.join(format!("snapshot-{}-{id}", created_at.replace(':', "")));
    let result = (|| {
        let mut manifest = Manifest {
            format: format.into(),
            schedule_uid: uid.to_string(),
            created_at,
            operator_image: image,
            recipients: recipients.to_vec(),
            schema_version: 1,
            milestone_tick: None,
            base_snapshot: None,
            sha256: String::new(),
            bytes: 0,
        };
        let index = prepare(&db, &root, &mut manifest)?;
        fs::create_dir(&partial)?;
        publish(&partial, &db, manifest, index)?;
        fs::rename(&partial, &target)?;
        File::open(&root)?.sync_all()?;
        prune(&root, uid, keep, &target, format)?;
        Ok(target)
    })();
    let _ = fs::remove_file(db);
    if result.is_err() {
        let _ = fs::remove_dir_all(&partial);
    }
    result
}

struct AgentFiles<'a> {
    source: &'a Path,
    scratch: &'a Path,
    live: bool,
    plan: Option<Plan>,
}
impl AgentFiles<'_> {
    fn pack(&self, out: &Path, root: &Path, manifest: &mut Manifest) -> Result<Option<Index>> {
        let mut tar = Command::new("tar");
        tar.env("LC_ALL", "C")
            .args(["--create", "--one-file-system", "--file"])
            .arg(out);
        let index = self.scratch.join("manifest.snar");
        if let Some(plan) = &self.plan {
            manifest.milestone_tick = Some(plan.tick());
            let latest = snapshots(root, &manifest.schedule_uid, AGENT_FORMAT)?
                .into_iter()
                .find(|(_, m)| m.base_snapshot.is_none());
            if let Some((base, m)) = latest {
                if let Some(bytes) = plan.load(&base, &m, &manifest.recipients)? {
                    create(&index)?.write_all(&bytes)?;
                    manifest.base_snapshot = Some(
                        base.file_name()
                            .unwrap()
                            .to_str()
                            .context("snapshot name")?
                            .into(),
                    );
                }
            }
            tar.args(["--no-check-device", "--listed-incremental"])
                .arg(&index);
        }
        tar.arg("-C")
            .arg(self.source)
            .args(["home", "history", "memory"]);
        let status = tar.status()?;
        ensure!(
            status.success() || (self.live && status.code() == Some(1)),
            "agent archive failed"
        );
        // Append the definition unconditionally. GNU incremental mode allows one -C.
        ensure!(
            Command::new("tar")
                .args(["--append", "--file"])
                .arg(out)
                .arg("-C")
                .arg(self.scratch)
                .arg("agent.json")
                .status()?
                .success(),
            "agent metadata failed"
        );
        if let Some(plan) = &self.plan {
            if manifest.base_snapshot.is_none() {
                return Ok(Some(plan.index(fs::read(index)?)));
            }
        }
        Ok(None)
    }
}

pub(crate) fn run_agent() -> Result<()> {
    let scratch = Path::new("/scratch");
    let info = serde_json::from_str::<serde_json::Value>(&env::var("BACKUP_AGENT")?)?;
    let live = info["consistencyPolicy"] == "Live";
    create(&scratch.join("agent.json"))?.write_all(&serde_json::to_vec(&info)?)?;
    let path = archive(
        scratch,
        Path::new("/backups"),
        env::var("BACKUP_UID")?.parse()?,
        env::var("BACKUP_KEEP")?.parse()?,
        &serde_json::from_str::<Vec<String>>(&env::var("BACKUP_RECIPIENTS")?)?,
        env::var("GROVE_IMAGE")?,
        AGENT_FORMAT,
        |out, root, manifest| {
            AgentFiles {
                source: Path::new("/source"),
                scratch,
                live,
                plan: Plan::from_env(&info)?,
            }
            .pack(out, root, manifest)
        },
    )?;
    println!("Published {}", path.display());
    Ok(())
}

pub(crate) fn run() -> Result<()> {
    let path = execute(
        Path::new("/source/agent.db"),
        Path::new("/scratch"),
        Path::new("/backups"),
        env::var("BACKUP_UID")?.parse()?,
        env::var("BACKUP_KEEP")?.parse()?,
        &serde_json::from_str::<Vec<String>>(&env::var("BACKUP_RECIPIENTS")?)?,
        env::var("GROVE_IMAGE")?,
    )?;
    println!("Published {}", path.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn online_copy_contains_only_committed_data() -> Result<()> {
        let dir = tempdir()?;
        let source = dir.path().join("source.db");
        let copy = dir.path().join("copy.db");
        let db = crate::db::open(&source, "root")?;
        db.connection().execute_batch("INSERT INTO named_agents VALUES ('first','one'); BEGIN IMMEDIATE; INSERT INTO named_agents VALUES ('second','two');")?;
        snapshot(&source, &copy)?;
        db.connection().execute_batch("COMMIT")?;
        let restored = Connection::open(&copy)?;
        assert_eq!(
            restored.query_row("SELECT group_concat(name) FROM named_agents", [], |r| {
                r.get::<_, String>(0)
            })?,
            "first"
        );
        assert_eq!(
            db.connection()
                .query_row("SELECT count(*) FROM named_agents", [], |r| r
                    .get::<_, i64>(0))?,
            2
        );
        assert!(snapshot(&source, &copy).is_err());
        Ok(())
    }

    #[test]
    fn missing_database_or_concurrent_writer_cannot_publish() -> Result<()> {
        let scratch = tempdir()?;
        let dest = tempdir()?;
        let uid = Uuid::new_v4();
        let root = dest.path().join(uid.to_string());
        let source = scratch.path().join("missing.db");
        let run = || {
            execute(
                &source,
                scratch.path(),
                dest.path(),
                uid,
                1,
                &["age1fixture".into()],
                "test".into(),
            )
        };
        assert!(run().is_err());
        assert!(!source.exists());
        let lock = File::options().write(true).open(root.join(".lock"))?;
        lock.try_lock()?;
        assert!(run().unwrap_err().to_string().contains("schedule lock"));
        assert_eq!(fs::read_dir(root)?.count(), 1);
        Ok(())
    }

    #[test]
    #[ignore = "requires age, age-keygen and ssh-keygen on PATH"]
    fn encrypted_recovery_and_retention() -> Result<()> {
        let dir = tempdir()?;
        let scratch = tempdir()?;
        let dest = tempdir()?;
        let source = dir.path().join("source.db");
        let db = crate::db::open(&source, "root")?;
        db.connection()
            .execute("INSERT INTO named_agents VALUES ('first','one')", [])?;
        let identities = ["alice", "bob", "unlisted"].map(|name| dir.path().join(name));
        let mut keys = vec![];
        for key in &identities {
            ensure!(
                Command::new("age-keygen")
                    .arg("-o")
                    .arg(key)
                    .status()?
                    .success(),
                "key generation failed"
            );
            let public = Command::new("age-keygen").arg("-y").arg(key).output()?;
            ensure!(public.status.success(), "public recipient unavailable");
            keys.push(String::from_utf8(public.stdout)?.trim().to_owned());
        }
        // Replace the second native identity with a dedicated OpenSSH identity.
        let ssh = dir.path().join("recovery");
        ensure!(
            Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-f"])
                .arg(&ssh)
                .status()?
                .success(),
            "SSH key generation failed"
        );
        keys[1] = fs::read_to_string(ssh.with_extension("pub"))?
            .split_whitespace()
            .take(2)
            .collect::<Vec<_>>()
            .join(" ");
        let mut identities = identities;
        identities[1] = ssh;
        let run = |uid, recipients: &[String], keep| {
            execute(
                &source,
                scratch.path(),
                dest.path(),
                uid,
                keep,
                recipients,
                "example@sha256:test".into(),
            )
        };
        let uid = Uuid::new_v4();
        let neighbor = run(Uuid::new_v4(), &keys[..1], 1)?;
        let first = run(uid, &keys[..1], 2)?;
        assert!(run(uid, &[], 1).is_err());
        assert!(run(uid, &[keys[0].clone(), keys[0].clone()], 1).is_err());
        assert!(run(uid, &[keys[0].clone(), "age1invalid".into()], 1).is_err());
        assert!(first.exists());
        let second = run(uid, &keys[..2], 2)?;
        let third = run(uid, &keys[..2], 2)?;
        assert!(!first.exists() && neighbor.exists() && second.exists() && third.exists());
        assert_eq!(fs::read_dir(scratch.path())?.count(), 0);
        let m: Manifest = serde_json::from_slice(&fs::read(third.join(MANIFEST))?)?;
        assert_eq!(m.recipients, keys[..2]);
        let payload = third.join(PAYLOAD);
        assert_eq!((m.sha256, m.bytes), digest(&payload)?);
        assert!(fs::read(&payload)?.starts_with(b"age-encryption.org/v1"));
        let copy = dir.path().join("restore.db");
        for (i, key) in identities.iter().enumerate() {
            let recovered = Command::new("age")
                .arg("-d")
                .arg("-i")
                .arg(key)
                .arg(&payload)
                .output()?;
            if i == 2 {
                assert!(!recovered.status.success());
            } else if i == 0 {
                ensure!(recovered.status.success(), "first recovery failed");
                fs::write(&copy, recovered.stdout)?;
            } else {
                ensure!(recovered.status.success(), "second recovery failed");
                assert_eq!(fs::read(&copy)?, recovered.stdout);
            }
        }
        let restored = crate::db::open(&copy, "root")?;
        assert_eq!(
            restored.connection().query_row(
                "SELECT name FROM named_agents WHERE uid='one'",
                [],
                |r| r.get::<_, String>(0)
            )?,
            "first"
        );
        assert_eq!(
            restored
                .connection()
                .query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))?,
            "ok"
        );
        Ok(())
    }
}

#[cfg(test)]
#[test]
#[ignore = "requires tar, age and age-keygen"]
fn encrypted_agent_recovery() -> Result<()> {
    let root = tempfile::tempdir()?;
    let source = root.path().join("source");
    let scratch = tempfile::tempdir()?;
    let dest = tempfile::tempdir()?;
    let id = root.path().join("recovery");
    ensure!(
        Command::new("age-keygen")
            .arg("-o")
            .arg(&id)
            .output()?
            .status
            .success(),
        "keygen"
    );
    let key = String::from_utf8(
        Command::new("age-keygen")
            .arg("-y")
            .arg(&id)
            .output()?
            .stdout,
    )?;
    fs::create_dir_all(source.join("home"))?;
    fs::create_dir_all(source.join("memory"))?;
    fs::create_dir_all(source.join("history"))?;
    fs::write(source.join("memory/note"), "learned")?;
    fs::write(source.join("history/HEAD"), "revision")?;
    fs::write(source.join("neighbor"), "other")?;
    std::os::unix::fs::symlink("../neighbor", source.join("home/link"))?;
    fs::write(scratch.path().join("agent.json"), "{}")?;
    let uid = Uuid::new_v4();
    let backup = || {
        archive(
            scratch.path(),
            dest.path(),
            uid,
            1,
            &[key.trim().into()],
            "example".into(),
            AGENT_FORMAT,
            |out, root, m| {
                AgentFiles {
                    source: &source,
                    scratch: scratch.path(),
                    live: true,
                    plan: None,
                }
                .pack(out, root, m)
            },
        )
    };
    let first = backup()?;
    let path = backup()?;
    assert!(!first.exists());
    let data = path.join("agent.tar.age");
    let output = root.path().join("restore.tar");
    ensure!(
        Command::new("age")
            .args(["-d", "-i"])
            .arg(id)
            .arg("-o")
            .arg(&output)
            .arg(data)
            .status()?
            .success(),
        "decrypt"
    );
    let restored = tempfile::tempdir()?;
    ensure!(
        Command::new("tar")
            .arg("-xf")
            .arg(output)
            .arg("-C")
            .arg(restored.path())
            .status()?
            .success(),
        "unpack"
    );
    assert_eq!(
        fs::read_to_string(restored.path().join("memory/note"))?,
        "learned"
    );
    assert_eq!(
        fs::read_to_string(restored.path().join("history/HEAD"))?,
        "revision"
    );
    assert_eq!(
        fs::read_to_string(restored.path().join("agent.json"))?,
        "{}"
    );
    assert!(restored.path().join("home/link").is_symlink());
    assert!(!restored.path().join("neighbor").exists());
    Ok(())
}
