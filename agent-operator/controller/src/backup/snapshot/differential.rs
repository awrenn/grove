//! Store only a sealed GNU tar reference index. A differential always reads
//! the unchanged milestone index, never another differential's working copy.
use super::*;
use ring::{
    aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM},
    rand::{SecureRandom, SystemRandom},
};

pub(super) const INDEX: &str = "milestone.snar.sealed";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Schedule {
    milestone_schedule: String,
    timezone: String,
    tick: i64,
}

pub(super) struct Plan {
    schedule: Schedule,
    key: [u8; 32],
    agent: String,
}
pub(super) struct Index {
    key: [u8; 32],
    agent: String,
    data: Vec<u8>,
}

fn cipher(key: &[u8; 32]) -> LessSafeKey {
    LessSafeKey::new(UnboundKey::new(&AES_256_GCM, key).expect("fixed-size key"))
}

fn aad(m: &Manifest, agent: &str) -> Result<Aad<Vec<u8>>> {
    Ok(Aad::from(serde_json::to_vec(&(
        "grove-tar-index/v1",
        agent,
        true, // v1 authenticates the presence of the memory directory.
        m,
    ))?))
}

impl Index {
    pub(super) fn seal(mut self, m: &Manifest) -> Result<Vec<u8>> {
        let mut nonce = [0; 12];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| anyhow::anyhow!("index nonce"))?;
        cipher(&self.key)
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                aad(m, &self.agent)?,
                &mut self.data,
            )
            .map_err(|_| anyhow::anyhow!("seal index"))?;
        self.data.extend_from_slice(&nonce);
        Ok(self.data)
    }
}

impl Plan {
    pub(super) fn from_env(info: &serde_json::Value) -> Result<Option<Self>> {
        let Some(raw) = env::var_os("BACKUP_DIFFERENTIAL") else {
            return Ok(None);
        };
        let schedule: Schedule = serde_json::from_str(raw.to_str().context("differential plan")?)?;
        let key = fs::read("/index-key/key")?
            .try_into()
            .map_err(|_| anyhow::anyhow!("index key size"))?;
        let agent = info["metadata"]["uid"]
            .as_str()
            .context("agent UID")?
            .to_owned();
        Ok(Some(Self {
            schedule,
            key,
            agent,
        }))
    }
    pub(super) fn tick(&self) -> i64 {
        self.schedule.tick
    }
    pub(super) fn index(&self, data: Vec<u8>) -> Index {
        Index {
            key: self.key,
            agent: self.agent.clone(),
            data,
        }
    }
    pub(super) fn load(
        &self,
        base: &Path,
        m: &Manifest,
        recipients: &[String],
    ) -> Result<Option<Vec<u8>>> {
        let Some(tick) = m.milestone_tick else {
            return Ok(None);
        };
        let s = &self.schedule;
        if m.recipients != recipients
            || tick >= s.tick
            || crate::resources::next_tick(&s.milestone_schedule, &s.timezone, tick)? <= s.tick
        {
            return Ok(None);
        }
        let path = base.join(INDEX);
        if !path.symlink_metadata().is_ok_and(|m| m.is_file()) {
            return Ok(None);
        }
        let mut bytes = fs::read(path)?;
        let Some(end) = bytes.len().checked_sub(12) else {
            return Ok(None);
        };
        let nonce = Nonce::assume_unique_for_key(bytes[end..].try_into().unwrap());
        bytes.truncate(end);
        let Ok(plain) = cipher(&self.key).open_in_place(nonce, aad(m, &self.agent)?, &mut bytes)
        else {
            eprintln!("Index unavailable, creating milestone");
            return Ok(None);
        };
        let length = plain.len();
        bytes.truncate(length);
        if digest(&base.join(payload(&m.format)))? != (m.sha256.clone(), m.bytes) {
            eprintln!("Milestone checksum mismatch, creating milestone");
            return Ok(None);
        }
        Ok(Some(bytes))
    }
}

#[cfg(test)]
#[test]
#[ignore = "requires GNU tar, age and age-keygen"]
fn recover_without_intervening_archives_and_rotate() -> Result<()> {
    let source = tempfile::tempdir()?;
    let dest = tempfile::tempdir()?;
    let local = tempfile::tempdir()?;
    let id = local.path().join("identity");
    ensure!(
        Command::new("age-keygen")
            .arg("-o")
            .arg(&id)
            .output()?
            .status
            .success(),
        "keygen"
    );
    let public = Command::new("age-keygen").arg("-y").arg(&id).output()?;
    let recipients = [String::from_utf8(public.stdout)?.trim().to_string()];
    let uid = Uuid::new_v4();
    let home = source.path().join("home");
    fs::create_dir_all(home.join("old"))?;
    fs::create_dir_all(source.path().join("history"))?;
    fs::create_dir_all(source.path().join("memory"))?;
    let note = source.path().join("memory/note.md");
    fs::write(&note, "base")?;
    fs::write(home.join("old/delete"), "private")?;
    fs::write(home.join("same"), "unchanged")?;
    fs::write(home.join("note"), "original")?;
    let day = 86400;
    let monday = chrono::DateTime::parse_from_rfc3339("2026-12-28T10:00:00Z")?.timestamp();
    let backup = |offset: i64, key| -> Result<PathBuf> {
        let tmp = tempfile::tempdir()?;
        fs::write(tmp.path().join("agent.json"), offset.to_string())?;
        let files = AgentFiles {
            source: source.path(),
            scratch: tmp.path(),
            live: true,
            plan: Some(Plan {
                key,
                agent: "a".into(),
                schedule: Schedule {
                    tick: monday + offset * day,
                    timezone: "America/Los_Angeles".into(),
                    milestone_schedule: "0 0 * * 0".into(),
                },
            }),
        };
        archive(
            tmp.path(),
            dest.path(),
            uid,
            2,
            &recipients,
            "image".into(),
            AGENT_FORMAT,
            |out, root, m| files.pack(out, root, m),
        )
    };
    let key = [3; 32];
    let full = backup(0, key)?;
    let sealed = fs::read(full.join(INDEX))?;
    assert!(!sealed.windows(6).any(|b| b == b"delete"));
    fs::remove_dir_all(home.join("old"))?;
    fs::write(home.join("note"), "changed on Tuesday")?;
    fs::write(&note, "new knowledge")?;
    let skipped = backup(1, key)?;
    fs::write(home.join("added"), "new")?;
    let diff = backup(2, key)?;
    assert!(full.is_dir() && skipped.is_dir() && diff.is_dir());
    let manifest: Manifest = serde_json::from_slice(&fs::read(diff.join(MANIFEST))?)?;
    assert_eq!(
        manifest.base_snapshot.as_deref(),
        full.file_name().unwrap().to_str()
    );
    let restored = tempfile::tempdir()?;
    for archive in [&full, &diff] {
        let contents = Command::new("age")
            .args(["-d", "-i"])
            .arg(&id)
            .arg(archive.join(payload(AGENT_FORMAT)))
            .output()?;
        ensure!(contents.status.success(), "decrypt");
        let path = local.path().join("restore.tar");
        fs::write(&path, contents.stdout)?;
        if archive == &diff {
            let listing = Command::new("tar").arg("-tf").arg(&path).output()?;
            assert!(!String::from_utf8(listing.stdout)?.contains("home/same"));
        }
        ensure!(
            Command::new("tar")
                .args(["--listed-incremental=/dev/null", "-xf"])
                .arg(path)
                .arg("-C")
                .arg(restored.path())
                .status()?
                .success(),
            "restore"
        );
    }
    assert_eq!(
        fs::read_to_string(restored.path().join("memory/note.md"))?,
        "new knowledge"
    );
    let recovered = restored.path().join("home");
    assert_eq!(
        fs::read_to_string(recovered.join("note"))?,
        "changed on Tuesday"
    );
    assert_eq!(fs::read_to_string(recovered.join("added"))?, "new");
    assert_eq!(fs::read_to_string(recovered.join("same"))?, "unchanged");
    assert!(!recovered.join("old").exists());
    assert_eq!(fs::read_to_string(restored.path().join("agent.json"))?, "2");
    // Skip Sunday. The first run after the boundary still establishes a new base.
    let next = backup(7, key)?;
    assert!(next.join(INDEX).is_file() && full.exists() && !skipped.exists());
    let latest = backup(8, key)?;
    assert!(!latest.join(INDEX).exists() && !full.exists() && !diff.exists());
    assert!(backup(9, [4; 32])?.join(INDEX).is_file());
    Ok(())
}
