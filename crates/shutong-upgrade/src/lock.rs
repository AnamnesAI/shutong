//! Concurrency lock protocol (`.upgrade.lock`) shared across CLI, Tauri, watchdog, and backup.

use crate::{ensure_dir_private, now_unix, set_mode, DEFAULT_LOCK_TTL_SECS, UPGRADE_LOCK_FILE};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const LOCK_CTL_FILE: &str = ".upgrade.lock.ctl";
static LOCK_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpgradeLockInfo {
    pub pid: u32,
    pub owner: String,
    pub operation: String,
    pub restore_point_id: String,
    pub started_at: i64,
    pub expires_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum LockStatus {
    Free,
    Active(UpgradeLockInfo),
    Stale(UpgradeLockInfo),
}

pub fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        if pid > i32::MAX as u32 {
            return false;
        }
        // Safety: kill(pid, 0) sends no signal and only checks process existence/permission.
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc == 0 {
            return true;
        }
        let err = std::io::Error::last_os_error().raw_os_error();
        err == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

fn lock_file_is_very_fresh(lock_path: &Path) -> bool {
    fs::metadata(lock_path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|mtime| SystemTime::now().duration_since(mtime).ok())
        .map(|age| age < Duration::from_secs(2))
        .unwrap_or(false)
}

fn corrupt_lock_info() -> UpgradeLockInfo {
    UpgradeLockInfo {
        pid: 0,
        owner: "corrupt".to_string(),
        operation: "unknown".to_string(),
        restore_point_id: String::new(),
        started_at: 0,
        expires_at: 0,
    }
}

pub fn inspect_lock(lock_path: &Path, now: i64) -> LockStatus {
    let mut parsed = None;
    for attempt in 0..2 {
        let Ok(text) = fs::read_to_string(lock_path) else {
            return LockStatus::Free;
        };
        if let Ok(info) = serde_json::from_str::<UpgradeLockInfo>(&text) {
            parsed = Some(info);
            break;
        }
        if attempt == 0 && lock_file_is_very_fresh(lock_path) {
            // Brief retry protects against legacy non-atomic writers mid-flush.
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }
        break;
    }

    let Some(info) = parsed else {
        // Still unreadable after grace retry: treat as corrupt/stale only if not freshly created.
        if lock_file_is_very_fresh(lock_path) {
            return LockStatus::Active(corrupt_lock_info());
        }
        return LockStatus::Stale(corrupt_lock_info());
    };
    if info.expires_at > now && is_pid_alive(info.pid) {
        LockStatus::Active(info)
    } else {
        LockStatus::Stale(info)
    }
}

#[derive(Debug)]
pub struct UpgradeLockGuard {
    path: PathBuf,
    pid: u32,
    started_at: i64,
    released: bool,
}

impl UpgradeLockGuard {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn release(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        let remove = match fs::read_to_string(&self.path) {
            Ok(text) => match serde_json::from_str::<UpgradeLockInfo>(&text) {
                Ok(info) => info.pid == self.pid && info.started_at == self.started_at,
                Err(_) => false,
            },
            Err(_) => false,
        };
        if remove {
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl Drop for UpgradeLockGuard {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(unix)]
struct FlockGuard {
    _file: fs::File,
}

#[cfg(unix)]
fn acquire_ctl_flock(lock_dir: &Path) -> Result<FlockGuard, String> {
    use std::os::unix::io::AsRawFd;
    let ctl_path = lock_dir.join(LOCK_CTL_FILE);
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&ctl_path)
        .map_err(|e| format!("Failed to open lock control file {}: {e}", ctl_path.display()))?;
    set_mode(&ctl_path, 0o600);
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
    if rc != 0 {
        return Err(format!(
            "Failed to lock control file {}: {}",
            ctl_path.display(),
            std::io::Error::last_os_error()
        ));
    }
    Ok(FlockGuard { _file: file })
}

fn write_lock_temp_file(lock_dir: &Path, bytes: &[u8]) -> Result<PathBuf, String> {
    let seq = LOCK_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = lock_dir.join(format!(
        "{UPGRADE_LOCK_FILE}.tmp.{}.{}.{}",
        std::process::id(),
        nanos,
        seq
    ));
    let mut opts = OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(&tmp)
        .map_err(|e| format!("Failed to create temp lock file {}: {e}", tmp.display()))?;
    if let Err(e) = file.write_all(bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("Failed to write temp lock file {}: {e}", tmp.display()));
    }
    if let Err(e) = file.sync_all() {
        let _ = fs::remove_file(&tmp);
        return Err(format!("Failed to sync temp lock file {}: {e}", tmp.display()));
    }
    set_mode(&tmp, 0o600);
    Ok(tmp)
}

/// Acquire `.upgrade.lock` atomically and exclusively.
/// Returns an optional warning if a stale lock was cleared.
pub fn acquire_lock(
    lock_dir: &Path,
    operation: &str,
    restore_point_id: &str,
    ttl_secs: i64,
    clean_stale: bool,
) -> Result<(UpgradeLockGuard, Option<String>), String> {
    ensure_dir_private(lock_dir)?;
    let path = lock_dir.join(UPGRADE_LOCK_FILE);
    let now = now_unix();
    let ttl = if ttl_secs > 0 { ttl_secs } else { DEFAULT_LOCK_TTL_SECS };

    let info = UpgradeLockInfo {
        pid: std::process::id(),
        owner: "shutong-upgrade".to_string(),
        operation: operation.to_string(),
        restore_point_id: restore_point_id.to_string(),
        started_at: now,
        expires_at: now + ttl,
    };
    let mut bytes = serde_json::to_vec_pretty(&info)
        .map_err(|e| format!("Failed to serialize lock info: {e}"))?;
    bytes.push(b'\n');

    #[cfg(unix)]
    let _ctl = acquire_ctl_flock(lock_dir)?;

    let mut warning = None;
    match inspect_lock(&path, now) {
        LockStatus::Free => {}
        LockStatus::Active(existing) => {
            return Err(format!(
                "Upgrade lock is currently held by pid={} owner={} op={} (expires_at={})",
                existing.pid, existing.owner, existing.operation, existing.expires_at
            ));
        }
        LockStatus::Stale(existing) => {
            if !clean_stale {
                return Err(format!(
                    "Stale upgrade lock detected (pid={} owner={} expires_at={}); clean explicitly before proceeding",
                    existing.pid, existing.owner, existing.expires_at
                ));
            }
            warning = Some(format!(
                "Cleared stale upgrade lock (pid={} owner={} op={} expires_at={})",
                existing.pid, existing.owner, existing.operation, existing.expires_at
            ));
            let _ = fs::remove_file(&path);
        }
    }

    let tmp = write_lock_temp_file(lock_dir, &bytes)?;
    #[cfg(unix)]
    let link_res = fs::hard_link(&tmp, &path);
    #[cfg(not(unix))]
    let link_res = match fs::hard_link(&tmp, &path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::Unsupported => OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .and_then(|mut f| {
                f.write_all(&bytes)?;
                f.sync_all()
            }),
        Err(e) => Err(e),
    };
    let _ = fs::remove_file(&tmp);

    link_res.map_err(|e| format!("Failed to commit lock file {}: {e}", path.display()))?;
    set_mode(&path, 0o600);

    Ok((
        UpgradeLockGuard {
            path,
            pid: info.pid,
            started_at: info.started_at,
            released: false,
        },
        warning,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let seq = LOCK_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "st-upgrade-lock-unit-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn acquire_blocks_contention_and_release_checks_owner() {
        let dir = temp_dir("owner");
        let (mut guard, warn) = acquire_lock(&dir, "apply", "rp-1", 60, false).unwrap();
        assert!(warn.is_none());
        assert!(matches!(
            inspect_lock(&dir.join(UPGRADE_LOCK_FILE), now_unix()),
            LockStatus::Active(_)
        ));
        let err = acquire_lock(&dir, "rollback", "rp-2", 60, true).unwrap_err();
        assert!(err.contains("currently held"));

        // Overwriting lock with a different owner prevents our guard from deleting it.
        let other = UpgradeLockInfo {
            pid: std::process::id(),
            owner: "other".to_string(),
            operation: "apply".to_string(),
            restore_point_id: "rp-other".to_string(),
            started_at: guard.started_at + 10,
            expires_at: now_unix() + 120,
        };
        fs::write(
            dir.join(UPGRADE_LOCK_FILE),
            serde_json::to_vec(&other).unwrap(),
        )
        .unwrap();
        guard.release();
        assert!(dir.join(UPGRADE_LOCK_FILE).is_file());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_lock_requires_clean_flag_and_leaves_no_temp_files() {
        let dir = temp_dir("stale");
        let lock_path = dir.join(UPGRADE_LOCK_FILE);
        fs::write(
            &lock_path,
            r#"{"pid":999999,"owner":"old","operation":"apply","restore_point_id":"rp","started_at":1,"expires_at":2}"#,
        )
        .unwrap();
        assert!(matches!(inspect_lock(&lock_path, now_unix()), LockStatus::Stale(_)));
        let err = acquire_lock(&dir, "apply", "rp-new", 60, false).unwrap_err();
        assert!(err.contains("Stale upgrade lock"));
        let (mut guard, warn) = acquire_lock(&dir, "apply", "rp-new", 60, true).unwrap();
        assert!(warn.is_some());
        for entry in fs::read_dir(&dir).unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            assert!(!name.contains(".tmp."), "temp lock leaked: {name}");
        }
        guard.release();
        assert!(matches!(inspect_lock(&lock_path, now_unix()), LockStatus::Free));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fresh_corrupt_lock_is_treated_as_active_not_stale() {
        let dir = temp_dir("fresh-corrupt");
        let lock_path = dir.join(UPGRADE_LOCK_FILE);
        fs::write(&lock_path, "{partial").unwrap();
        assert!(matches!(inspect_lock(&lock_path, now_unix()), LockStatus::Active(_)));
        assert!(!is_pid_alive(0));
        assert!(is_pid_alive(std::process::id()));
        let _ = fs::remove_dir_all(&dir);
    }
}
