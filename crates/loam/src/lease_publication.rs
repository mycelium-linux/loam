//! Atomic, owner-scoped merge for Mycelium service lease observations.
//!
//! Several Loam daemons can publish into one `application-services.json`:
//! the office daemon, the Files daemon, and a per-desktop viewer. A read,
//! mutate, write of the whole catalog loses another writer's observation, and
//! a crash during the write truncates the catalog. This module makes one
//! publication a short cross-process critical section:
//!
//! 1. take a lock file beside the catalog, bounded and stale-safe;
//! 2. re-read the catalog *under the lock*;
//! 3. replace only observations whose `service_id` this writer owns;
//! 4. write a sibling temp file, fsync, rename, fsync the directory.
//!
//! Invalid existing JSON is refused instead of replaced: an operator can fix a
//! damaged catalog, but a daemon cannot silently delete every other lease. A
//! full disk leaves the old catalog intact because the temp write fails before
//! the rename.

use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

/// The catalog is tiny (tens of KiB). Refuse an implausible read rather than
/// letting a corrupt sparse file turn into memory pressure.
const MAX_CATALOG_BYTES: u64 = 4 * 1024 * 1024;
/// A writer holds the lock for one read, one serialize and one rename.
const LOCK_WAIT: Duration = Duration::from_secs(2);
const LOCK_STALE_AFTER: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Default)]
pub struct MergeReport {
    pub written: usize,
    pub replaced: usize,
    pub preserved: usize,
    pub dropped_expired: usize,
    pub bytes: usize,
    pub free_bytes: Option<u64>,
    pub revision: u64,
}

/// Replace the observations owned by `owned` and preserve everything else.
///
/// `updates` are complete observation objects, already rendered by
/// `spore::lease`. Each one must carry a `service_id` in `owned`; a mismatch is
/// a programming error, not a reason to clobber the catalog.
pub fn merge(
    path: &Path,
    owned: &BTreeSet<String>,
    updates: Vec<Value>,
    now_unix_s: u64,
) -> Result<MergeReport> {
    if owned.is_empty() && updates.is_empty() {
        return Ok(MergeReport::default());
    }
    let parent = path
        .parent()
        .with_context(|| format!("catalog {} has no parent", path.display()))?;
    fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    let _lock = CatalogLock::acquire(path)?;

    let mut document = match fs::read(path) {
        Ok(bytes) => {
            if bytes.len() as u64 > MAX_CATALOG_BYTES {
                bail!(
                    "catalog {} is larger than {MAX_CATALOG_BYTES} bytes",
                    path.display()
                );
            }
            let value: Value = serde_json::from_slice(&bytes).with_context(|| {
                format!(
                    "parse existing catalog {}; refusing to overwrite it",
                    path.display()
                )
            })?;
            value
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            json!({"schema_version": 1, "observations": []})
        }
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    if document.get("schema_version").and_then(Value::as_u64) != Some(1) {
        bail!("catalog {} is not schema_version 1", path.display());
    }
    let observations = document
        .get_mut("observations")
        .and_then(Value::as_array_mut)
        .with_context(|| format!("catalog {} has no observations array", path.display()))?;

    let before = observations.len();
    observations.retain(|entry| {
        let service = entry
            .get("service_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !owned.contains(service) {
            return true;
        }
        // TTL reconciliation is owner-scoped: this writer may remove its own
        // expired claim, but never another daemon's.
        let expires = entry.get("expires_at").and_then(Value::as_u64).unwrap_or(0);
        expires == 0 || expires > now_unix_s
    });
    let dropped_expired = before.saturating_sub(observations.len());

    let mut replaced = 0usize;
    for update in updates {
        let service = update
            .get("service_id")
            .and_then(Value::as_str)
            .with_context(|| "lease update has no service_id")?;
        if !owned.contains(service) {
            bail!("lease update {service} is not owned by this writer");
        }
        // A later update for the same service id wins in this publication.
        if observations
            .iter()
            .any(|entry| entry.get("service_id").and_then(Value::as_str) == Some(service))
        {
            replaced += 1;
        }
        observations
            .retain(|entry| entry.get("service_id").and_then(Value::as_str) != Some(service));
        observations.push(update);
    }
    let preserved = observations
        .iter()
        .filter(|entry| {
            entry
                .get("service_id")
                .and_then(Value::as_str)
                .is_some_and(|service| !owned.contains(service))
        })
        .count();
    observations.sort_by(|a, b| {
        a.get("service_id")
            .and_then(Value::as_str)
            .cmp(&b.get("service_id").and_then(Value::as_str))
    });

    let text = serde_json::to_vec_pretty(&document)?;
    if text.len() as u64 > MAX_CATALOG_BYTES {
        bail!("refusing to write a {} byte catalog", text.len());
    }
    let free_bytes = free_bytes(parent)?;
    // Keep a small headroom so a catalog write cannot be the allocation that
    // fills the volume. The old file is still intact if this refuses.
    let required = text.len() as u64 + 64 * 1024;
    if let Some(free) = free_bytes
        && free < required
    {
        bail!("insufficient disk for catalog write: {free} free, need {required}");
    }
    write_atomic(path, &text)?;
    Ok(MergeReport {
        written: updates_len(&document),
        replaced,
        preserved,
        dropped_expired,
        bytes: text.len(),
        free_bytes,
        revision: now_unix_s,
    })
}

fn updates_len(document: &Value) -> usize {
    document
        .get("observations")
        .and_then(Value::as_array)
        .map_or(0, Vec::len)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .with_context(|| format!("{} has no parent", path.display()))?;
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let temp = parent.join(format!(
        ".{}.tmp.{}.{}",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("services"),
        std::process::id(),
        nonce
    ));
    let result = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .with_context(|| format!("create {}", temp.display()))?;
        file.write_all(bytes)
            .with_context(|| format!("write {}", temp.display()))?;
        file.sync_all()
            .with_context(|| format!("fsync {}", temp.display()))?;
        fs::rename(&temp, path)
            .with_context(|| format!("rename {} to {}", temp.display(), path.display()))?;
        if let Ok(directory) = File::open(parent) {
            let _ = directory.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn free_bytes(path: &Path) -> Result<Option<u64>> {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let c = CString::new(path.as_os_str().as_bytes())
            .with_context(|| format!("path {} contains a NUL", path.display()))?;
        // SAFETY: `c` is a valid NUL-terminated path and `stat` is initialized
        // before use; statvfs writes only into the provided struct.
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        let result = unsafe { libc::statvfs(c.as_ptr(), &mut stat) };
        if result != 0 {
            return Err(io::Error::last_os_error())
                .with_context(|| format!("statvfs {}", path.display()));
        }
        let block = stat.f_frsize.max(1);
        Ok(Some((stat.f_bavail as u128 * block as u128) as u64))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(None)
    }
}

struct CatalogLock {
    path: PathBuf,
}

impl CatalogLock {
    fn acquire(catalog: &Path) -> Result<Self> {
        let path = catalog.with_extension("lock");
        let start = std::time::Instant::now();
        loop {
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut file) => {
                    let _ = writeln!(file, "{}", std::process::id());
                    return Ok(Self { path });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    if stale(&path) {
                        let _ = fs::remove_file(&path);
                        continue;
                    }
                    if start.elapsed() >= LOCK_WAIT {
                        bail!("timed out waiting for catalog lock {}", path.display());
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("create catalog lock {}", path.display()));
                }
            }
        }
    }
}

impl Drop for CatalogLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn stale(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return true;
    };
    metadata
        .modified()
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age > LOCK_STALE_AFTER)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    fn update(service: &str, now: u64) -> Value {
        json!({
            "schema_version": 1,
            "service_id": service,
            "observed_at": now,
            "expires_at": now + 60,
            "provenance": {"provider": "soil-spore", "observer": "node", "source_id": "test"},
            "confidence": "strong",
            "value": {"kind": "web", "names": [service], "endpoints": ["http://127.0.0.1:1"], "protocols": ["http"], "formats": [], "attributes": {}}
        })
    }

    #[test]
    fn a_writer_replaces_only_its_own_observations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("application-services.json");
        let mut a = BTreeSet::new();
        a.insert("service/a".to_string());
        merge(&path, &a, vec![update("service/a", 10)], 10).unwrap();
        let mut b = BTreeSet::new();
        b.insert("service/b".to_string());
        merge(&path, &b, vec![update("service/b", 11)], 11).unwrap();
        let doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let ids: Vec<_> = doc["observations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["service_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["service/a", "service/b"]);
    }

    #[test]
    fn a_stale_owned_claim_is_reconciled_and_an_unowned_one_is_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("application-services.json");
        let mut a = BTreeSet::new();
        a.insert("service/a".to_string());
        merge(&path, &a, vec![update("service/a", 1)], 1).unwrap();
        let mut b = BTreeSet::new();
        b.insert("service/b".to_string());
        merge(&path, &b, vec![update("service/b", 1)], 1).unwrap();
        let report = merge(&path, &a, vec![update("service/a", 100)], 100).unwrap();
        assert!(report.dropped_expired >= 1, "{report:?}");
        let doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let ids: Vec<_> = doc["observations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["service_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["service/a", "service/b"]);
    }

    #[test]
    fn concurrent_writers_do_not_lose_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let path = Arc::new(dir.path().join("application-services.json"));
        let barrier = Arc::new(Barrier::new(8));
        let mut handles = Vec::new();
        for index in 0..8 {
            let path = Arc::clone(&path);
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                let service = format!("service/{index}");
                let owned = BTreeSet::from([service.clone()]);
                merge(&path, &owned, vec![update(&service, 20)], 20).unwrap();
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let doc: Value = serde_json::from_slice(&fs::read(&*path).unwrap()).unwrap();
        assert_eq!(doc["observations"].as_array().unwrap().len(), 8);
    }

    #[test]
    fn invalid_existing_json_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("application-services.json");
        fs::write(&path, b"{not json").unwrap();
        let owned = BTreeSet::from(["service/a".to_string()]);
        assert!(merge(&path, &owned, vec![update("service/a", 1)], 1).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"{not json");
    }

    #[test]
    fn an_update_outside_the_owned_set_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("application-services.json");
        let owned = BTreeSet::from(["service/a".to_string()]);
        assert!(merge(&path, &owned, vec![update("service/b", 1)], 1).is_err());
        assert!(!path.exists() || fs::read(&path).unwrap().is_empty());
    }
}
