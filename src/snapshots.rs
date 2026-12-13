//! Bounded, atomic, private DSP snapshots on local disk.
//!
//! One JSON file `{id}.json` per snapshot inside a per-device directory.
//! Files are written to a temporary name and renamed, so a crash never
//! leaves a half-written snapshot behind. Every save prunes the oldest
//! snapshots beyond the configured retention, keeping the store bounded.
//!
//! Snapshot ids are opaque: zero-padded timestamp in milliseconds plus a
//! per-store sequence. Callers must not parse them.
//!
//! Privacy: the directory is forced to `0700` and every snapshot file is
//! created `0600` (macOS and Linux only, so no platform cfg). Symlinks are
//! rejected: a symlinked store directory fails every operation, and symlinked
//! snapshot files are skipped, so a hostile link cannot redirect reads or
//! writes outside the private directory.

use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

const DEFAULT_RETENTION: usize = 15;

/// Metadata for one stored snapshot, newest first from [`SnapshotStore::list`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotMeta {
    pub id: String,
    pub taken_at_ms: u64,
    pub reason: String,
}

/// A private, bounded store of DSP state snapshots for one device.
pub struct SnapshotStore {
    dir: PathBuf,
    retention: usize,
    seq: AtomicU64,
}

impl SnapshotStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        SnapshotStore {
            dir: dir.into(),
            retention: DEFAULT_RETENTION,
            seq: AtomicU64::new(0),
        }
    }

    /// Keep at most `retention` snapshots; the oldest are pruned on save.
    pub fn with_retention(mut self, retention: usize) -> Self {
        self.retention = retention;
        self
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Store `state` (the full DSP configs + bindings envelope) with `reason`.
    /// Returns the new snapshot id. Fails — before any device write — when the
    /// store cannot persist (including a symlinked directory), so callers can
    /// abort safely.
    pub fn save(&self, reason: &str, state: &Value) -> io::Result<String> {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)?;
        self.require_real_dir()?;
        // Enforce privacy even when the directory already existed.
        fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o700))?;
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let id = format!("{ts:013}-{:06}", self.seq.fetch_add(1, Ordering::Relaxed));
        let envelope = json!({"ts_ms": ts, "reason": reason, "state": state});
        let text = serde_json::to_string_pretty(&envelope)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let tmp = self.dir.join(format!(".{id}.{}.tmp", std::process::id()));
        {
            let mut file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?;
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
        }
        fs::rename(&tmp, self.dir.join(format!("{id}.json")))?;
        self.prune()?;
        Ok(id)
    }

    /// All stored snapshots, newest first. Corrupt files are skipped.
    /// A symlinked store directory is denied, not followed.
    pub fn list(&self) -> io::Result<Vec<SnapshotMeta>> {
        self.require_real_dir()?;
        let mut metas = Vec::new();
        for (id, path) in self.scan()? {
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let Ok(data) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            metas.push(SnapshotMeta {
                id: id.clone(),
                taken_at_ms: data.get("ts_ms").and_then(Value::as_u64).unwrap_or(0),
                reason: data
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            });
        }
        metas.reverse();
        Ok(metas)
    }

    /// The full envelope (`ts_ms`, `reason`, `state`) of one snapshot.
    pub fn load(&self, id: &str) -> io::Result<Value> {
        self.require_real_dir()?;
        if !id.chars().all(|c| c.is_ascii_digit() || c == '-') || id.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("bad snapshot id {id:?}"),
            ));
        }
        let path = self.dir.join(format!("{id}.json"));
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{}: refusing a symlinked snapshot", path.display()),
            ));
        }
        let text = fs::read_to_string(&path)?;
        serde_json::from_str(&text).map_err(io::Error::other)
    }

    /// Fails when the store directory is itself a symlink; a missing
    /// directory is fine (nothing stored yet).
    fn require_real_dir(&self) -> io::Result<()> {
        match fs::symlink_metadata(&self.dir) {
            Ok(meta) if meta.file_type().is_symlink() => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "{}: refusing a symlinked snapshot directory",
                    self.dir.display()
                ),
            )),
            Ok(_) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Snapshot ids with their paths, oldest first.
    fn scan(&self) -> io::Result<Vec<(String, PathBuf)>> {
        let mut found: Vec<(String, PathBuf)> = Vec::new();
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(found),
            Err(e) => return Err(e),
        };
        for entry in entries {
            let Ok(entry) = entry else { continue };
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(stem) = name.strip_suffix(".json") else {
                continue;
            };
            if stem.is_empty() || !stem.chars().all(|c| c.is_ascii_digit() || c == '-') {
                continue;
            }
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue; // unreadable metadata: skip
            };
            if !meta.file_type().is_file() {
                continue; // links, directories and anything else cannot smuggle state
            }
            found.push((stem.to_string(), path));
        }
        found.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(found)
    }

    fn prune(&self) -> io::Result<()> {
        let all = self.scan()?;
        let excess = all.len().saturating_sub(self.retention);
        for (id, path) in all.into_iter().take(excess) {
            fs::remove_file(&path)
                .map_err(|e| io::Error::new(e.kind(), format!("pruning snapshot {id}: {e}")))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("eversolo-snapshots-test-{name}"));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn save_list_load_roundtrip() {
        let store = SnapshotStore::new(temp_dir("roundtrip"));
        let state = json!({"configs": [{"id": 1, "balance": 0}]});
        let id = store.save("test", &state).unwrap();
        let list = store.list().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, id);
        assert_eq!(list[0].reason, "test");
        let loaded = store.load(&id).unwrap();
        assert_eq!(loaded["state"], state);
        assert_eq!(loaded["reason"], "test");
    }

    #[test]
    fn retention_prunes_oldest() {
        let store = SnapshotStore::new(temp_dir("retention")).with_retention(2);
        let s1 = store.save("one", &json!({})).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let s2 = store.save("two", &json!({})).unwrap();
        let s3 = store.save("three", &json!({})).unwrap();
        let list = store.list().unwrap();
        assert_eq!(list.len(), 2);
        let ids: Vec<&str> = list.iter().map(|m| m.id.as_str()).collect();
        assert!(ids.contains(&s2.as_str()) && ids.contains(&s3.as_str()));
        assert!(!ids.contains(&s1.as_str()));
        assert!(store.load(&s1).is_err());
    }

    #[test]
    fn save_fails_when_directory_is_a_file() {
        let path = temp_dir("blocked");
        fs::create_dir_all(&path).unwrap();
        let blocker = path.join("afile");
        fs::write(&blocker, "x").unwrap();
        let store = SnapshotStore::new(blocker);
        assert!(store.save("nope", &json!({})).is_err());
    }

    #[test]
    fn load_rejects_path_escape_ids() {
        let store = SnapshotStore::new(temp_dir("escape"));
        assert!(store.load("../etc").is_err());
        assert!(store.load("").is_err());
    }

    #[test]
    fn permissions_are_private() {
        let store = SnapshotStore::new(temp_dir("perms"));
        let id = store.save("private", &json!({})).unwrap();
        let dir_mode = fs::metadata(store.dir()).unwrap().permissions().mode();
        assert_eq!(dir_mode & 0o777, 0o700, "snapshot dir must be 0700");
        let file_mode = fs::metadata(store.dir().join(format!("{id}.json")))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(file_mode & 0o777, 0o600, "snapshot file must be 0600");
    }

    #[test]
    fn existing_loose_permissions_are_tightened() {
        let dir = temp_dir("loose");
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        let store = SnapshotStore::new(&dir);
        store.save("tighten", &json!({})).unwrap();
        let mode = fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn symlinked_directory_is_rejected() {
        let real = temp_dir("sym-real");
        fs::create_dir_all(&real).unwrap();
        let link = real.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let store = SnapshotStore::new(&link);
        assert!(store.save("nope", &json!({})).is_err());
        assert!(store.list().is_err(), "list denies a symlinked directory");
        assert!(
            store.load("0000000000001-000000").is_err(),
            "load denies a symlinked directory"
        );
    }

    #[test]
    fn symlinked_snapshot_files_are_skipped() {
        let dir = temp_dir("sym-files");
        let store = SnapshotStore::new(&dir);
        let id = store.save("real", &json!({})).unwrap();
        std::os::unix::fs::symlink(
            dir.join(format!("{id}.json")),
            dir.join("0000000000002-000001.json"),
        )
        .unwrap();
        let list = store.list().unwrap();
        assert_eq!(list.len(), 1, "symlinked snapshot skipped");
        assert!(store.load("0000000000002-000001").is_err());
    }
}
