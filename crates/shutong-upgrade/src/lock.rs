//! Concurrency lock protocol (`.upgrade.lock`) shared across CLI, Tauri, watchdog, and backup.

use crate::{ensure_dir_private, now_unix, set_mode, DEFAULT_LOCK_TTL_SECS, UPGRADE_LOCK_FILE};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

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

pub fn inspect_lock(lock_path: &Path, now: i64) -> LockStatus {
    let Ok(text) = fs::read_to_string(lock_path) else {
        return LockStatus::Free;
    };
    let Ok(info) = serde_json::from_str::<UpgradeLockInfo>(&text) else {
        return LockStatus::Stale(UpgradeLockInfo {
            pid: 0,
            owner: "corrupt".to_string(),
            operation: "unknown".to_string(),
            restore_point_id: String::new(),
            started_at: 0,
            expires_at: 0,
        });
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

/// Acquire `.upgrade.lock` exclusively. Returns an optional warning if a stale lock was cleared.
pub fn acquire_lock(
    upgrades_dir: &Path,
    operation: &str,
    restore_point_id: &str,
    ttl_secs: i64,
    clean_stale: bool,
) -> Result<(UpgradeLockGuard, Option<String>), String> {
    ensure_dir_private(upgrades_dir)?;
    let path = upgrades_dir.join(UPGRADE_LOCK_FILE);
    let now = now_unix();
    let ttl = if ttl_secs > 0 { ttl_secs } else { DEFAULT_LOCK_TTL_SECS };
    let mut warning = None;

    match inspect_lock(&path, now) {
        LockStatus::Free => {}
        LockStatus::Active(info) => {
            return Err(format!(
                "Upgrade lock is currently held by pid={} owner={} op={} (expires_at={})",
                info.pid, info.owner, info.operation, info.expires_at
            ));
        }
        LockStatus::Stale(info) => {
            if !clean_stale {
                return Err(format!(
                    "Stale upgrade lock detected (pid={} owner={} expires_at={}); clean explicitly before proceeding",
                    info.pid, info.owner, info.expires_at
                ));
            }
            warning = Some(format!(
                "Cleared stale upgrade lock (pid={} owner={} op={} expires_at={})",
                info.pid, info.owner, info.operation, info.expires_at
            ));
            let _ = fs::remove_file(&path);
        }
    }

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

    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&path)
        .map_err(|e| format!("Failed to create lock file {}: {e}", path.display()))?;
    set_mode(&path, 0o600);
    file.write_all(&bytes)
        .map_err(|e| format!("Failed to write lock file {}: {e}", path.display()))?;
    let _ = file.sync_all();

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
