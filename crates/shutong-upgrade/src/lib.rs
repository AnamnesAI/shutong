//! Shared upgrade, cold-snapshot restore point, lock, and dual-rollback core.
//!
//! Designed to stay lightweight and compatible with both the root Cargo workspace
//! (`st-kernel`, `st-cli`) and the standalone `desktop/src-tauri` workspace.

pub mod lock;
pub mod manifest;
pub mod snapshot;
pub mod state_machine;

pub use lock::{acquire_lock, inspect_lock, is_pid_alive, LockStatus, UpgradeLockGuard, UpgradeLockInfo};
pub use manifest::{
    compare_semver, evaluate_channel_transition, parse_github_releases_feed, sha256_bytes,
    sha256_file, AuditEntry, BundleManifest, Channel, ChannelConfig, ChannelFeed,
    DataSnapshotMeta, EndpointMeta, FeedArtifact, FileDigest, ParsedGitHubFeed, RestorePoint,
    RestorePointState, RestorePointSummary, SnapshotMode, TargetMeta, TransitionDecision,
    TransitionKind, DEFAULT_GITHUB_RELEASES_API_URL,
};
pub use snapshot::{
    check_disk_gate, copy_or_clone_file, create_restore_point, delete_restore_point,
    detect_cow_supported, disk_free_bytes, has_non_empty_sqlite_sidecar,
    inspect_db_rollback_state, list_restore_points, prune_restore_points,
    read_sqlite_user_version, restore_bins, restore_data, stage_and_swap_bins,
    try_checkpoint_sqlite_wal, verify_restore_point, DbRollbackCheck, DiskGateResult, PruneReport,
    RestoreDataError,
};
pub use state_machine::{
    apply_exit_code, apply_upgrade, manual_rollback, preflight, probe_local_http_runtime,
    ApplyOutcome, ApplyRequest, CheckItem, CheckSeverity, MacOsLaunchdController,
    PreflightReport, RollbackMode, RollbackRequest, RuntimeProbe, ServiceController, UpgradePhase,
    UpgradeProgress,
};

use chrono::Utc;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

pub const BIN_NAMES: [&str; 3] = ["st-kernel", "st-cli", "st-mcp"];
pub const DATA_FILES: [&str; 4] = ["kernel.db", "memory.db", "config.json", "ontology.json"];
pub const DB_FILES: [&str; 2] = ["kernel.db", "memory.db"];
pub const BUNDLE_MANIFEST_FILE: &str = ".bundle-manifest.json";
pub const CHANNEL_CONFIG_FILE: &str = "upgrade_channel.json";
pub const RESTORE_POINT_FILE: &str = "restore-point.json";
pub const UPGRADE_LOCK_FILE: &str = ".upgrade.lock";

/// Credentials and secret files that must never be copied into normal restore points.
pub const EXCLUDED_SECRET_FILES: [&str; 10] = [
    "auth.json",
    "llm.json",
    "model_slots.json",
    "remote_access.json",
    "tokens.json",
    "cli_token",
    ".cli_token",
    ".cli_token.mirror",
    "client.json",
    "root-password",
];

pub const DEFAULT_RETENTION_KEEP: usize = 3;
pub const DEFAULT_LOCK_TTL_SECS: i64 = 600;
pub const DEFAULT_STOP_TIMEOUT_SECS: u64 = 30;
pub const GIB: u64 = 1024 * 1024 * 1024;
pub const RESTORE_POINT_SCHEMA_VERSION: u32 = 1;
pub const CURRENT_KNOWN_SCHEMA_VERSION: i32 = 12;

/// Canonical directory layout used by CLI, Tauri host, and kernel read-only status API.
#[derive(Debug, Clone)]
pub struct UpgradePaths {
    pub st_home: PathBuf,
    pub kernel_db: PathBuf,
    pub memory_db: PathBuf,
    pub bin_dir: PathBuf,
    pub upgrades_dir: PathBuf,
    pub lock_dir: PathBuf,
    pub backups_dir: PathBuf,
    pub ambiguity: Option<String>,
}

impl UpgradePaths {
    pub fn new(st_home: PathBuf, bin_dir: PathBuf, backups_dir: PathBuf) -> Self {
        let kernel_db = st_home.join("kernel.db");
        Self::with_kernel_db(st_home, kernel_db, bin_dir, backups_dir)
    }

    pub fn with_kernel_db(
        st_home: PathBuf,
        kernel_db: PathBuf,
        bin_dir: PathBuf,
        backups_dir: PathBuf,
    ) -> Self {
        let memory_db = st_home.join("memory.db");
        let upgrades_dir = st_home.join("backups").join("upgrades");
        let lock_dir = upgrades_dir.clone();
        Self {
            st_home,
            kernel_db,
            memory_db,
            bin_dir,
            upgrades_dir,
            lock_dir,
            backups_dir,
            ambiguity: None,
        }
    }

    pub fn from_env() -> Self {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let resolved = shutong_home::resolve_data_paths_current();
        let bin_dir = std::env::var_os("ST_BIN_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| default_bin_dir(&home));
        let backups_dir = std::env::var_os("ST_BACKUPS_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("Backups").join("shutong"));
        let mut paths = Self::with_kernel_db(
            resolved.data_root,
            resolved.kernel_db,
            bin_dir,
            backups_dir,
        );
        paths.memory_db = resolved.memory_db;
        paths.ambiguity = resolved
            .ambiguity
            .as_ref()
            .map(shutong_home::format_ambiguity_error);
        if let Some(lock_override) = std::env::var_os("ST_UPGRADE_LOCK_DIR")
            .or_else(|| std::env::var_os("ST_DEPLOY_LOCK_DIR"))
            .filter(|v| !v.is_empty())
        {
            paths.lock_dir = PathBuf::from(lock_override);
        }
        paths
    }

    pub fn lock_path(&self) -> PathBuf {
        self.lock_dir.join(UPGRADE_LOCK_FILE)
    }

    pub fn channel_config_path(&self) -> PathBuf {
        self.st_home.join(CHANNEL_CONFIG_FILE)
    }
}

/// Append a SQLite sidecar suffix (`-wal`, `-shm`, `-journal`) directly to `db_path`.
pub fn db_sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut os: OsString = db_path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn default_bin_dir(home: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        home.join("Library/Application Support/com.shutong.desktop/bin")
    }
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData/Local"))
            .join("com.shutong.desktop")
            .join("bin")
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        std::env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/share"))
            .join("com.shutong.desktop")
            .join("bin")
    }
}

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

pub fn now_ts_slug() -> String {
    Utc::now().format("%Y%m%d-%H%M%S").to_string()
}

pub fn is_valid_build_id(s: &str) -> bool {
    let trimmed = s.trim();
    trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn is_safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.contains('/')
        && !id.contains('\\')
        && !id.contains("..")
        && !id.starts_with('.')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

pub fn is_excluded_secret_name(name: &str) -> bool {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let lower = base.to_ascii_lowercase();
    EXCLUDED_SECRET_FILES.contains(&lower.as_str())
        || lower.ends_with(".key")
        || lower.ends_with(".pem")
}

/// Join `rel` under `base` while rejecting absolute paths, `..`, and escaping symlinks.
pub fn safe_join_under(base: &Path, rel: &Path) -> Result<PathBuf, String> {
    if rel.as_os_str().is_empty() || rel.is_absolute() {
        return Err(format!("Unsafe relative path: {}", rel.display()));
    }
    for comp in rel.components() {
        match comp {
            Component::Normal(_) => {}
            _ => return Err(format!("Path traversal rejected: {}", rel.display())),
        }
    }
    let joined = base.join(rel);
    // Reject symlinked target directly.
    if let Ok(meta) = fs::symlink_metadata(&joined) {
        if meta.file_type().is_symlink() {
            return Err(format!("Symlink rejected: {}", joined.display()));
        }
    }
    // Check canonical containment when base exists.
    if let Ok(base_real) = fs::canonicalize(base) {
        let mut cursor = joined.clone();
        while !cursor.exists() {
            if let Some(parent) = cursor.parent() {
                if parent == cursor {
                    break;
                }
                cursor = parent.to_path_buf();
            } else {
                break;
            }
        }
        if let Ok(cursor_real) = fs::canonicalize(&cursor) {
            if !cursor_real.starts_with(&base_real) {
                return Err(format!(
                    "Path escapes base directory: {} -> {}",
                    joined.display(),
                    cursor_real.display()
                ));
            }
        }
    }
    Ok(joined)
}

pub fn ensure_dir_private(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir)
        .map_err(|e| format!("Failed to create directory {}: {e}", dir.display()))?;
    set_mode(dir, 0o700);
    Ok(())
}

pub fn set_mode(path: &Path, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
    }
}

pub fn atomic_write_bytes(path: &Path, bytes: &[u8], private: bool) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("Path has no parent: {}", path.display()))?;
    if private {
        ensure_dir_private(parent)?;
    } else {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create directory {}: {e}", parent.display()))?;
    }
    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = parent.join(format!(
        ".{}.tmp.{}.{}.{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
        std::process::id(),
        nanos,
        seq
    ));
    {
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&tmp)
            .map_err(|e| format!("Failed to open temp file {}: {e}", tmp.display()))?;
        if private {
            set_mode(&tmp, 0o600);
        }
        f.write_all(bytes)
            .map_err(|e| format!("Failed to write temp file {}: {e}", tmp.display()))?;
        let _ = f.sync_all();
    }
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("Failed to rename {} -> {}: {e}", tmp.display(), path.display())
    })?;
    if private {
        set_mode(path, 0o600);
    }
    Ok(())
}

pub fn format_restore_point_id(ts_slug: &str, from_ver: &str, to_ver: &str) -> String {
    fn clean(raw: &str) -> String {
        let s: String = raw
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        if s.is_empty() { "unknown".to_string() } else { s }
    }
    format!("{ts_slug}-{}-to-{}", clean(from_ver), clean(to_ver))
}
