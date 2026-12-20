//! Cold snapshot engine, disk gate, binary two-phase swap, restore, and retention policy.

use crate::manifest::{
    read_restore_point, sha256_file, write_restore_point, AuditEntry, BundleManifest, Channel,
    DataSnapshotMeta, EndpointMeta, RestorePoint, RestorePointState, RestorePointSummary,
    SnapshotMode, TargetMeta,
};
use crate::{
    db_sidecar_path, ensure_dir_private, is_excluded_secret_name, is_safe_id, now_rfc3339,
    safe_join_under, set_mode, UpgradePaths, BIN_NAMES, DATA_FILES, GIB,
    RESTORE_POINT_SCHEMA_VERSION,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskGateResult {
    pub ok: bool,
    pub required_bytes: u64,
    pub free_bytes: u64,
    pub snapshot_mode: SnapshotMode,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PruneReport {
    pub keep: usize,
    pub dry_run: bool,
    pub removed: Vec<String>,
    pub protected: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbRollbackCheck {
    pub requires_data_restore: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreDataError {
    pub preserved_failed_files: Vec<PathBuf>,
    pub message: String,
}

impl fmt::Display for RestoreDataError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for RestoreDataError {}

fn data_file_live_path(paths: &UpgradePaths, name: &str) -> Result<PathBuf, String> {
    match name {
        "kernel.db" => Ok(paths.kernel_db.clone()),
        "memory.db" => Ok(paths.memory_db.clone()),
        other => safe_join_under(&paths.st_home, Path::new(other)),
    }
}

/// Return the path of a non-empty `-wal` or `-journal` sidecar for `db_path`, if any.
pub fn has_non_empty_sqlite_sidecar(db_path: &Path) -> Option<PathBuf> {
    for suffix in ["-wal", "-journal"] {
        let sidecar = db_sidecar_path(db_path, suffix);
        if let Ok(meta) = fs::metadata(&sidecar) {
            if meta.is_file() && meta.len() > 0 {
                return Some(sidecar);
            }
        }
    }
    None
}

fn find_sqlite3_bin() -> &'static str {
    if Path::new("/usr/bin/sqlite3").is_file() {
        "/usr/bin/sqlite3"
    } else {
        "sqlite3"
    }
}

/// Ensure a stopped SQLite database has no uncheckpointed `-wal` or `-journal` content.
/// Runs `PRAGMA wal_checkpoint(TRUNCATE)` via `sqlite3` (5s timeout) when a non-empty sidecar
/// exists, then fails closed if any non-empty `-wal` or `-journal` remains.
pub fn try_checkpoint_sqlite_wal(db_path: &Path) -> Result<(), String> {
    if !db_path.is_file() {
        return Ok(());
    }
    let Some(sidecar) = has_non_empty_sqlite_sidecar(db_path) else {
        return Ok(());
    };
    let mut child = Command::new(find_sqlite3_bin())
        .arg(db_path)
        .arg("PRAGMA busy_timeout=2000; PRAGMA wal_checkpoint(TRUNCATE);")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            format!(
                "Database {} has non-empty sidecar {} and sqlite3 checkpoint could not start: {e}",
                db_path.display(),
                sidecar.display()
            )
        })?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    let mut stderr = String::new();
                    if let Some(mut err_pipe) = child.stderr.take() {
                        let _ = err_pipe.read_to_string(&mut stderr);
                    }
                    return Err(format!(
                        "WAL checkpoint failed for {}: {}",
                        db_path.display(),
                        stderr.trim()
                    ));
                }
                break;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "WAL checkpoint timed out for {} (sidecar {})",
                        db_path.display(),
                        sidecar.display()
                    ));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "Failed waiting for WAL checkpoint on {}: {e}",
                    db_path.display()
                ));
            }
        }
    }
    if let Some(rem) = has_non_empty_sqlite_sidecar(db_path) {
        return Err(format!(
            "Non-empty SQLite sidecar remains after checkpoint: {}",
            rem.display()
        ));
    }
    Ok(())
}

/// Evaluate whether a database requires cold-snapshot restoration on rollback.
/// Fails safe (returns `requires_data_restore = true`) on non-empty WAL/journal, missing DB
/// that existed in snapshot, corrupt/unreadable header, or any `user_version` divergence.
pub fn inspect_db_rollback_state(
    db_path: &Path,
    baseline_schema: i32,
    existed_in_snapshot: bool,
) -> DbRollbackCheck {
    if let Some(sidecar) = has_non_empty_sqlite_sidecar(db_path) {
        return DbRollbackCheck {
            requires_data_restore: true,
            reason: Some(format!(
                "Non-empty SQLite sidecar present: {}",
                sidecar.display()
            )),
        };
    }
    if !db_path.exists() {
        if existed_in_snapshot {
            return DbRollbackCheck {
                requires_data_restore: true,
                reason: Some(format!(
                    "Database missing after upgrade attempt: {}",
                    db_path.display()
                )),
            };
        }
        return DbRollbackCheck {
            requires_data_restore: false,
            reason: None,
        };
    }
    let Some(cur_ver) = read_sqlite_user_version(db_path) else {
        return DbRollbackCheck {
            requires_data_restore: true,
            reason: Some(format!(
                "Database header unreadable or corrupt: {}",
                db_path.display()
            )),
        };
    };
    if cur_ver != baseline_schema {
        return DbRollbackCheck {
            requires_data_restore: true,
            reason: Some(format!(
                "Database schema diverged on {} (current v{cur_ver} differs from restore point v{baseline_schema})",
                db_path.display()
            )),
        };
    }
    DbRollbackCheck {
        requires_data_restore: false,
        reason: None,
    }
}

/// Read SQLite `PRAGMA user_version` directly from bytes 60..64 of the DB header.
/// Returns `None` if the file is missing, too short, or not a valid SQLite 3 database header.
pub fn read_sqlite_user_version(db_path: &Path) -> Option<i32> {
    let mut f = File::open(db_path).ok()?;
    let mut header = [0u8; 64];
    f.read_exact(&mut header).ok()?;
    if &header[..16] != b"SQLite format 3\0" {
        return None;
    }
    let raw = [header[60], header[61], header[62], header[63]];
    Some(i32::from_be_bytes(raw))
}

/// Query free bytes available to the current user on the filesystem holding `path`.
pub fn disk_free_bytes(path: &Path) -> Result<u64, String> {
    let mut probe = path;
    while !probe.exists() {
        match probe.parent() {
            Some(p) if p != probe => probe = p,
            _ => break,
        }
    }
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let c_path = CString::new(probe.as_os_str().as_bytes())
            .map_err(|_| format!("Invalid path for statvfs: {}", probe.display()))?;
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
        if rc != 0 {
            return Err(format!(
                "statvfs failed for {}: {}",
                probe.display(),
                std::io::Error::last_os_error()
            ));
        }
        let frsize = if stat.f_frsize > 0 {
            stat.f_frsize as u64
        } else {
            stat.f_bsize as u64
        };
        Ok((stat.f_bavail as u64).saturating_mul(frsize))
    }
    #[cfg(not(unix))]
    {
        let _ = probe;
        Err("disk_free_bytes is not implemented on this platform yet".to_string())
    }
}

/// Detect whether the filesystem holding `dir` supports CoW file cloning (strictly read-only).
/// Never creates directories or writes probe files.
pub fn detect_cow_supported(dir: &Path) -> bool {
    let mut probe = dir;
    while !probe.exists() {
        match probe.parent() {
            Some(p) if p != probe => probe = p,
            _ => break,
        }
    }
    #[cfg(target_os = "macos")]
    {
        use std::ffi::{CStr, CString};
        use std::os::unix::ffi::OsStrExt;
        let Ok(c_path) = CString::new(probe.as_os_str().as_bytes()) else {
            return false;
        };
        let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statfs(c_path.as_ptr(), &mut stat) };
        if rc != 0 {
            return false;
        }
        let fs_type = unsafe { CStr::from_ptr(stat.f_fstypename.as_ptr()) };
        fs_type
            .to_str()
            .map(|s| s.eq_ignore_ascii_case("apfs"))
            .unwrap_or(false)
    }
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        const BTRFS_SUPER_MAGIC: u64 = 0x9123_683E;
        const XFS_SUPER_MAGIC: u64 = 0x5846_5342;
        const BCACHEFS_SUPER_MAGIC: u64 = 0xCA45_1A4E;
        let Ok(c_path) = CString::new(probe.as_os_str().as_bytes()) else {
            return false;
        };
        let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statfs(c_path.as_ptr(), &mut stat) };
        if rc != 0 {
            return false;
        }
        matches!(
            stat.f_type as u64,
            BTRFS_SUPER_MAGIC | XFS_SUPER_MAGIC | BCACHEFS_SUPER_MAGIC
        )
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = probe;
        false
    }
}

/// Evaluate disk space gate according to spec section 5.4:
/// - `cold_copy`: `(kernel_db + memory_db) * 2 + 2 GiB`
/// - `cold_cow`:  `max(4 GiB, (kernel_db + memory_db) + 2 GiB)`
pub fn check_disk_gate(
    free_bytes: u64,
    kernel_db_bytes: u64,
    memory_db_bytes: u64,
    cow_supported: bool,
) -> DiskGateResult {
    let db_total = kernel_db_bytes.saturating_add(memory_db_bytes);
    let (snapshot_mode, required_bytes) = if cow_supported {
        (SnapshotMode::ColdCow, (4 * GIB).max(db_total.saturating_add(2 * GIB)))
    } else {
        (
            SnapshotMode::ColdCopy,
            db_total.saturating_mul(2).saturating_add(2 * GIB),
        )
    };
    let ok = free_bytes >= required_bytes;
    let reason = if ok {
        format!(
            "Disk space sufficient ({:.2} GiB free >= {:.2} GiB required, mode={})",
            free_bytes as f64 / GIB as f64,
            required_bytes as f64 / GIB as f64,
            snapshot_mode.as_str()
        )
    } else {
        format!(
            "Insufficient disk space ({:.2} GiB free < {:.2} GiB required, mode={})",
            free_bytes as f64 / GIB as f64,
            required_bytes as f64 / GIB as f64,
            snapshot_mode.as_str()
        )
    };
    DiskGateResult {
        ok,
        required_bytes,
        free_bytes,
        snapshot_mode,
        reason,
    }
}

/// Copy `src` to `dst`, attempting APFS CoW clone on macOS first and falling back to regular copy.
/// Verifies digest equality afterward.
pub fn copy_or_clone_file(src: &Path, dst: &Path) -> Result<SnapshotMode, String> {
    if let Some(parent) = dst.parent() {
        ensure_dir_private(parent)?;
    }
    let _ = fs::remove_file(dst);
    let mut mode = SnapshotMode::ColdCopy;

    #[cfg(target_os = "macos")]
    {
        let cloned = std::process::Command::new("/bin/cp")
            .args(["-c"])
            .arg(src)
            .arg(dst)
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if cloned {
            mode = SnapshotMode::ColdCow;
        } else {
            let _ = fs::remove_file(dst);
        }
    }

    #[cfg(target_os = "linux")]
    {
        let cloned = std::process::Command::new("/bin/cp")
            .args(["--reflink=always"])
            .arg(src)
            .arg(dst)
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if cloned {
            mode = SnapshotMode::ColdCow;
        } else {
            let _ = fs::remove_file(dst);
        }
    }

    if mode == SnapshotMode::ColdCopy {
        fs::copy(src, dst)
            .map_err(|e| format!("Failed to copy {} -> {}: {e}", src.display(), dst.display()))?;
    }

    let src_digest = sha256_file(src)?;
    let dst_digest = sha256_file(dst)?;
    if src_digest != dst_digest {
        let _ = fs::remove_file(dst);
        return Err(format!(
            "Snapshot integrity mismatch for {}: {} != {}",
            dst.display(),
            src_digest.sha256,
            dst_digest.sha256
        ));
    }
    Ok(mode)
}

pub fn file_size_or_zero(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

/// Create a cold-state upgrade restore point under `<upgrades_dir>/<id>/`.
/// Strictly excludes credential/secret files.
pub fn create_restore_point(
    paths: &UpgradePaths,
    id: &str,
    trigger: &str,
    channel: Channel,
    from_version: &str,
    from_build_id: Option<String>,
    from_build_id_source: Option<String>,
    to_meta: TargetMeta,
    audit_prefix: Vec<AuditEntry>,
) -> Result<RestorePoint, String> {
    if !is_safe_id(id) {
        return Err(format!("Unsafe restore point id: {id}"));
    }
    ensure_dir_private(&paths.upgrades_dir)?;
    let rp_dir = safe_join_under(&paths.upgrades_dir, Path::new(id))?;
    if rp_dir.exists() {
        return Err(format!("Restore point already exists: {id}"));
    }
    let bin_dst_dir = rp_dir.join("bin");
    let data_dst_dir = rp_dir.join("data");
    ensure_dir_private(&rp_dir)?;
    ensure_dir_private(&bin_dst_dir)?;
    ensure_dir_private(&data_dst_dir)?;

    let mut used_cow = true;
    let mut bin_digests = BTreeMap::new();
    let result: Result<RestorePoint, String> = (|| {
        for name in BIN_NAMES {
            let src = safe_join_under(&paths.bin_dir, Path::new(name))?;
            if !src.is_file() {
                return Err(format!("Missing active binary for snapshot: {}", src.display()));
            }
            let dst = safe_join_under(&bin_dst_dir, Path::new(name))?;
            let m = copy_or_clone_file(&src, &dst)?;
            if m != SnapshotMode::ColdCow {
                used_cow = false;
            }
            bin_digests.insert(name.to_string(), sha256_file(&dst)?);
        }
        let mf_src = paths.bin_dir.join(crate::BUNDLE_MANIFEST_FILE);
        if mf_src.is_file() {
            let mf_dst = bin_dst_dir.join(crate::BUNDLE_MANIFEST_FILE);
            let _ = copy_or_clone_file(&mf_src, &mf_dst)?;
        }

        // Ensure cold SQLite databases have no uncheckpointed WAL/journal sidecars.
        for db in [&paths.kernel_db, &paths.memory_db] {
            try_checkpoint_sqlite_wal(db)?;
        }

        let kernel_schema = if paths.kernel_db.is_file() {
            read_sqlite_user_version(&paths.kernel_db).ok_or_else(|| {
                format!(
                    "Cannot read SQLite user_version from {}",
                    paths.kernel_db.display()
                )
            })?
        } else {
            0
        };
        let memory_schema = if paths.memory_db.is_file() {
            read_sqlite_user_version(&paths.memory_db).ok_or_else(|| {
                format!(
                    "Cannot read SQLite user_version from {}",
                    paths.memory_db.display()
                )
            })?
        } else {
            0
        };

        let mut data_digests = BTreeMap::new();
        let mut total_logical_bytes: u64 = 0;
        for name in DATA_FILES {
            if is_excluded_secret_name(name) {
                continue;
            }
            let src = data_file_live_path(paths, name)?;
            if !src.is_file() {
                continue;
            }
            let dst = safe_join_under(&data_dst_dir, Path::new(name))?;
            let m = copy_or_clone_file(&src, &dst)?;
            if m != SnapshotMode::ColdCow {
                used_cow = false;
            }
            set_mode(&dst, 0o600);
            let digest = sha256_file(&dst)?;
            total_logical_bytes = total_logical_bytes.saturating_add(digest.size);
            data_digests.insert(name.to_string(), digest);
        }

        let snapshot_mode = if used_cow {
            SnapshotMode::ColdCow
        } else {
            SnapshotMode::ColdCopy
        };

        let mut audit = audit_prefix;
        audit.push(AuditEntry {
            step: "snapshot".to_string(),
            at: now_rfc3339(),
            ok: true,
            detail: Some(format!("mode={}", snapshot_mode.as_str())),
        });

        let rp = RestorePoint {
            schema_version: RESTORE_POINT_SCHEMA_VERSION,
            id: id.to_string(),
            created_at: now_rfc3339(),
            trigger: trigger.to_string(),
            channel,
            state: RestorePointState::Snapshotted,
            snapshot_mode,
            from: EndpointMeta {
                version: from_version.to_string(),
                build_id: from_build_id,
                build_id_source: from_build_id_source,
                kernel_schema_version: kernel_schema,
                memory_schema_version: memory_schema,
                bins: bin_digests,
            },
            to: to_meta,
            data: DataSnapshotMeta {
                files: data_digests,
                total_logical_bytes,
            },
            audit,
        };
        write_restore_point(&rp_dir, &rp)?;
        Ok(rp)
    })();

    if result.is_err() {
        let _ = fs::remove_dir_all(&rp_dir);
    }
    result
}

/// Verify restore-point metadata, binary digests, data digests, and path containment.
pub fn verify_restore_point(rp_dir: &Path) -> Result<RestorePoint, String> {
    let rp = read_restore_point(rp_dir)?;
    if !is_safe_id(&rp.id) {
        return Err(format!("Unsafe restore point id in metadata: {}", rp.id));
    }
    if let Some(dir_name) = rp_dir.file_name().and_then(|n| n.to_str()) {
        if dir_name != rp.id {
            return Err(format!(
                "Restore point directory name '{dir_name}' does not match metadata id '{}'",
                rp.id
            ));
        }
    }
    let bin_dir = safe_join_under(rp_dir, Path::new("bin"))?;
    for name in BIN_NAMES {
        let expected = rp
            .from
            .bins
            .get(name)
            .ok_or_else(|| format!("Restore point missing binary entry: {name}"))?;
        let p = safe_join_under(&bin_dir, Path::new(name))?;
        let actual = sha256_file(&p)?;
        if actual != *expected {
            return Err(format!(
                "Restore point binary checksum mismatch for {name}: expected {}, got {}",
                expected.sha256, actual.sha256
            ));
        }
    }
    let data_dir = safe_join_under(rp_dir, Path::new("data"))?;
    for (name, expected) in &rp.data.files {
        if is_excluded_secret_name(name) {
            return Err(format!("Restore point illegally contains secret file: {name}"));
        }
        if !DATA_FILES.contains(&name.as_str()) {
            return Err(format!(
                "Restore point contains unexpected non-allowlisted data file: {name}"
            ));
        }
        let p = safe_join_under(&data_dir, Path::new(name))?;
        let actual = sha256_file(&p)?;
        if actual != *expected {
            return Err(format!(
                "Restore point data checksum mismatch for {name}: expected {}, got {}",
                expected.sha256, actual.sha256
            ));
        }
    }
    Ok(rp)
}

/// Two-phase atomic binary swap:
/// Phase 1: stage all 3 binaries into `.new` and verify digests (optional resign/verify callback).
/// Phase 2: move live binaries to `.bak`, rename `.new` into live paths, write `.bundle-manifest.json`.
/// Rolls back moved files on any error.
pub fn stage_and_swap_bins<V, R>(
    src_dir: &Path,
    bin_dir: &Path,
    manifest: &BundleManifest,
    verify_fn: V,
    resign_fn: R,
) -> Result<(), String>
where
    V: Fn(&Path) -> Result<(), String>,
    R: Fn(&Path) -> Result<(), String>,
{
    fs::create_dir_all(bin_dir)
        .map_err(|e| format!("Failed to create bin dir {}: {e}", bin_dir.display()))?;

    let mut staged: Vec<(&'static str, PathBuf, PathBuf, PathBuf)> = Vec::with_capacity(3);
    for name in BIN_NAMES {
        let src = safe_join_under(src_dir, Path::new(name))?;
        let dst = bin_dir.join(name);
        let tmp = bin_dir.join(format!("{name}.new"));
        let bak = bin_dir.join(format!("{name}.bak"));
        let _ = fs::remove_file(&tmp);
        if let Err(e) = fs::copy(&src, &tmp) {
            cleanup_new(&staged, Some(&tmp));
            return Err(format!("Stage copy failed for {name}: {e}"));
        }
        // Verify digest immediately after copy, before resigning can modify binary bytes.
        if let Some(exp) = manifest.bins.get(name) {
            let copied = match sha256_file(&tmp) {
                Ok(d) => d,
                Err(e) => {
                    cleanup_new(&staged, Some(&tmp));
                    return Err(e);
                }
            };
            if copied != *exp {
                cleanup_new(&staged, Some(&tmp));
                return Err(format!(
                    "Staged copy checksum mismatch for {name}: expected {} ({} bytes), got {} ({} bytes)",
                    exp.sha256, exp.size, copied.sha256, copied.size
                ));
            }
        }
        set_mode(&tmp, 0o755);
        if let Err(e) = resign_fn(&tmp) {
            cleanup_new(&staged, Some(&tmp));
            return Err(format!("Resign failed for {name}: {e}"));
        }
        if let Err(e) = verify_fn(&tmp) {
            cleanup_new(&staged, Some(&tmp));
            return Err(format!("Verification failed for staged {name}: {e}"));
        }
        staged.push((name, dst, tmp, bak));
    }

    let mut backed_up: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut swapped: Vec<PathBuf> = Vec::new();
    for (name, dst, tmp, bak) in &staged {
        if dst.exists() {
            let _ = fs::remove_file(bak);
            if let Err(e) = fs::rename(dst, bak) {
                let rb = rollback_swap(&swapped, &backed_up, &staged);
                return Err(format_swap_error(&format!("Backup rename failed for {name}: {e}"), rb));
            }
            backed_up.push((dst.clone(), bak.clone()));
        }
        if let Err(e) = fs::rename(tmp, dst) {
            let rb = rollback_swap(&swapped, &backed_up, &staged);
            return Err(format_swap_error(&format!("Swap rename failed for {name}: {e}"), rb));
        }
        swapped.push(dst.clone());
    }

    // Recompute manifest from live binaries (captures post-resign digests accurately).
    let live_manifest = match BundleManifest::from_dir(bin_dir, &manifest.version, manifest.build_id.clone()) {
        Ok(Some(m)) => m,
        Ok(None) => {
            let rb = rollback_swap(&swapped, &backed_up, &staged);
            return Err(format_swap_error("Missing live binary after swap", rb));
        }
        Err(e) => {
            let rb = rollback_swap(&swapped, &backed_up, &staged);
            return Err(format_swap_error(&format!("Failed to hash swapped binaries: {e}"), rb));
        }
    };
    if let Err(e) = live_manifest.write(bin_dir) {
        let rb = rollback_swap(&swapped, &backed_up, &staged);
        return Err(format_swap_error(&e, rb));
    }
    for (_, bak) in backed_up {
        let _ = fs::remove_file(bak);
    }
    Ok(())
}

fn format_swap_error(primary: &str, rollback_res: Result<(), String>) -> String {
    match rollback_res {
        Ok(()) => primary.to_string(),
        Err(rb_err) => format!("SWAP_ROLLBACK_FAILED: {primary}; rollback error: {rb_err}"),
    }
}

fn cleanup_new(staged: &[(&str, PathBuf, PathBuf, PathBuf)], extra: Option<&Path>) {
    for (_, _, tmp, _) in staged {
        let _ = fs::remove_file(tmp);
    }
    if let Some(p) = extra {
        let _ = fs::remove_file(p);
    }
}

fn rollback_swap(
    swapped: &[PathBuf],
    backed_up: &[(PathBuf, PathBuf)],
    staged: &[(&str, PathBuf, PathBuf, PathBuf)],
) -> Result<(), String> {
    let mut errs = Vec::new();
    for s in swapped {
        if let Err(e) = fs::remove_file(s) {
            errs.push(format!("remove {}: {e}", s.display()));
        }
    }
    for (orig, bak) in backed_up.iter().rev() {
        if let Err(e) = fs::rename(bak, orig) {
            errs.push(format!("restore {} -> {}: {e}", bak.display(), orig.display()));
        }
    }
    cleanup_new(staged, None);
    if errs.is_empty() {
        Ok(())
    } else {
        Err(errs.join("; "))
    }
}

/// Restore binaries from a verified restore point into `bin_dir`.
pub fn restore_bins<V, R>(
    rp_dir: &Path,
    bin_dir: &Path,
    rp: &RestorePoint,
    verify_fn: V,
    resign_fn: R,
) -> Result<(), String>
where
    V: Fn(&Path) -> Result<(), String>,
    R: Fn(&Path) -> Result<(), String>,
{
    let src_dir = safe_join_under(rp_dir, Path::new("bin"))?;
    let manifest = BundleManifest {
        version: rp.from.version.clone(),
        build_id: rp.from.build_id.clone(),
        bins: rp.from.bins.clone(),
    };
    stage_and_swap_bins(&src_dir, bin_dir, &manifest, verify_fn, resign_fn)
}

/// Restore cold data files from `rp_dir/data` into `paths`.
/// Phase 1 stages and verifies every SHA-256 against `restore-point.json` BEFORE moving any live DB.
/// Phase 2 preserves existing DB files and `-wal`/`-shm`/`-journal` sidecars as `*.failed-<ts>`.
/// Phase 3 atomically renames staged files into live paths.
/// Credential/secret files and non-allowlisted names are strictly rejected.
pub fn restore_data(
    rp_dir: &Path,
    paths: &UpgradePaths,
    ts_slug: &str,
) -> Result<Vec<PathBuf>, RestoreDataError> {
    let err_empty = |message: String| RestoreDataError {
        preserved_failed_files: Vec::new(),
        message,
    };
    let rp = read_restore_point(rp_dir).map_err(err_empty)?;
    let data_src_dir = safe_join_under(rp_dir, Path::new("data")).map_err(err_empty)?;

    // Phase 1: validate allowlist and stage all restore files + verify SHA-256 BEFORE touching live DBs.
    let mut staged_items: Vec<(String, PathBuf, PathBuf)> = Vec::new();
    let cleanup_staged = |items: &[(String, PathBuf, PathBuf)]| {
        for (_, tmp, _) in items {
            let _ = fs::remove_file(tmp);
        }
    };
    for (name, expected) in &rp.data.files {
        if is_excluded_secret_name(name) {
            cleanup_staged(&staged_items);
            return Err(err_empty(format!(
                "Refusing to restore excluded secret file: {name}"
            )));
        }
        if !DATA_FILES.contains(&name.as_str()) {
            cleanup_staged(&staged_items);
            return Err(err_empty(format!(
                "Refusing to restore non-allowlisted data file: {name}"
            )));
        }
        let src = safe_join_under(&data_src_dir, Path::new(name)).map_err(|e| {
            cleanup_staged(&staged_items);
            err_empty(e)
        })?;
        let dst = data_file_live_path(paths, name).map_err(|e| {
            cleanup_staged(&staged_items);
            err_empty(e)
        })?;
        let parent = dst.parent().ok_or_else(|| {
            cleanup_staged(&staged_items);
            err_empty(format!("Destination has no parent: {}", dst.display()))
        })?;
        ensure_dir_private(parent).map_err(|e| {
            cleanup_staged(&staged_items);
            err_empty(e)
        })?;
        let tmp = parent.join(format!(".{name}.restore-tmp.{}", std::process::id()));
        if let Err(e) = copy_or_clone_file(&src, &tmp) {
            cleanup_staged(&staged_items);
            let _ = fs::remove_file(&tmp);
            return Err(err_empty(e));
        }
        let actual = match sha256_file(&tmp) {
            Ok(d) => d,
            Err(e) => {
                cleanup_staged(&staged_items);
                let _ = fs::remove_file(&tmp);
                return Err(err_empty(e));
            }
        };
        if actual != *expected {
            cleanup_staged(&staged_items);
            let _ = fs::remove_file(&tmp);
            return Err(err_empty(format!(
                "Staged restore checksum mismatch for {name}: expected {}, got {}",
                expected.sha256, actual.sha256
            )));
        }
        set_mode(&tmp, 0o600);
        staged_items.push((name.clone(), tmp, dst));
    }

    // Phase 2: preserve active DB files and sidecars before committing staged replacements.
    let mut preserved = Vec::new();
    for db in [&paths.kernel_db, &paths.memory_db] {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let live = db_sidecar_path(db, suffix);
            if live.exists() {
                let failed = db_sidecar_path(&live, &format!(".failed-{ts_slug}"));
                if let Err(e) = fs::rename(&live, &failed) {
                    cleanup_staged(&staged_items);
                    return Err(RestoreDataError {
                        preserved_failed_files: preserved,
                        message: format!(
                            "Failed to preserve {} -> {}: {e}",
                            live.display(),
                            failed.display()
                        ),
                    });
                }
                preserved.push(failed);
            }
        }
    }

    // Phase 3: atomically move verified staged files into place.
    for (idx, (name, tmp, dst)) in staged_items.iter().enumerate() {
        if let Err(e) = fs::rename(tmp, dst) {
            cleanup_staged(&staged_items[idx..]);
            return Err(RestoreDataError {
                preserved_failed_files: preserved,
                message: format!(
                    "Failed to restore {name} -> {}: {e}",
                    dst.display()
                ),
            });
        }
        set_mode(dst, 0o600);
    }

    Ok(preserved)
}

/// List local restore points sorted newest first, marking protected items.
/// Protection rule: always protect entries matching `current_build_id` AND the latest verified point.
pub fn list_restore_points(
    upgrades_dir: &Path,
    current_build_id: Option<&str>,
) -> Vec<RestorePointSummary> {
    let Ok(entries) = fs::read_dir(upgrades_dir) else {
        return Vec::new();
    };
    let mut raw: Vec<RestorePoint> = Vec::new();
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_dir() {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let Some(dir_name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !is_safe_id(dir_name) {
            continue;
        }
        if let Ok(rp) = read_restore_point(&p) {
            if rp.id != dir_name {
                continue;
            }
            raw.push(rp);
        }
    }
    raw.sort_by(|a, b| b.created_at.cmp(&a.created_at).then_with(|| b.id.cmp(&a.id)));

    let latest_verified_id = raw
        .iter()
        .find(|rp| matches!(rp.state, RestorePointState::Verified | RestorePointState::Snapshotted))
        .map(|rp| rp.id.clone());

    raw.into_iter()
        .map(|rp| {
            let matches_current = current_build_id
                .map(|bid| {
                    rp.from.build_id.as_deref() == Some(bid)
                        || rp.to.build_id.as_deref() == Some(bid)
                })
                .unwrap_or(false);
            let is_latest = latest_verified_id.as_deref() == Some(rp.id.as_str());
            let (protected, protected_reason) = if matches_current {
                (true, Some("current_build".to_string()))
            } else if is_latest {
                (true, Some("latest_verified".to_string()))
            } else {
                (false, None)
            };
            RestorePointSummary {
                id: rp.id,
                created_at: rp.created_at,
                trigger: rp.trigger,
                channel: rp.channel,
                state: rp.state,
                snapshot_mode: rp.snapshot_mode,
                from_version: rp.from.version,
                from_build_id: rp.from.build_id,
                from_schema_version: rp.from.kernel_schema_version,
                to_version: rp.to.version,
                to_build_id: rp.to.build_id,
                to_schema_version: rp.to.target_schema_version,
                data_logical_bytes: rp.data.total_logical_bytes,
                bin_count: rp.from.bins.len(),
                data_file_count: rp.data.files.len(),
                protected,
                protected_reason,
            }
        })
        .collect()
}

pub fn prune_restore_points(
    upgrades_dir: &Path,
    keep: usize,
    current_build_id: Option<&str>,
    dry_run: bool,
) -> Result<PruneReport, String> {
    let list = list_restore_points(upgrades_dir, current_build_id);
    let mut removed = Vec::new();
    let mut protected = Vec::new();

    for (idx, item) in list.iter().enumerate() {
        if item.protected {
            protected.push(item.id.clone());
            continue;
        }
        if idx < keep {
            continue;
        }
        if !dry_run {
            let dir = safe_join_under(upgrades_dir, Path::new(&item.id))?;
            fs::remove_dir_all(&dir)
                .map_err(|e| format!("Failed to prune {}: {e}", dir.display()))?;
        }
        removed.push(item.id.clone());
    }

    Ok(PruneReport {
        keep,
        dry_run,
        removed,
        protected,
    })
}

pub fn delete_restore_point(
    upgrades_dir: &Path,
    id: &str,
    current_build_id: Option<&str>,
) -> Result<(), String> {
    if !is_safe_id(id) {
        return Err(format!("Unsafe restore point id: {id}"));
    }
    let list = list_restore_points(upgrades_dir, current_build_id);
    let item = list
        .iter()
        .find(|rp| rp.id == id)
        .ok_or_else(|| format!("Restore point not found: {id}"))?;
    if item.protected {
        return Err(format!(
            "Restore point '{id}' is protected ({})",
            item.protected_reason.as_deref().unwrap_or("protected")
        ));
    }
    let dir = safe_join_under(upgrades_dir, Path::new(id))?;
    fs::remove_dir_all(&dir)
        .map_err(|e| format!("Failed to delete restore point {id}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db_sidecar_path;

    fn write_sqlite_stub(path: &Path, user_version: i32, payload: &[u8]) {
        let mut bytes = vec![0u8; 100];
        bytes[..16].copy_from_slice(b"SQLite format 3\0");
        bytes[60..64].copy_from_slice(&user_version.to_be_bytes());
        bytes.extend_from_slice(payload);
        fs::write(path, bytes).unwrap();
    }

    #[test]
    fn detect_cow_supported_never_creates_missing_directories() {
        let root = std::env::temp_dir().join(format!("st-cow-ro-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let missing = root.join("never").join("created");
        let _ = detect_cow_supported(&missing);
        assert!(!root.exists(), "detect_cow_supported must be strictly read-only");
    }

    #[test]
    fn inspect_db_rollback_state_fails_safe_on_wal_corrupt_or_missing() {
        let root = std::env::temp_dir().join(format!("st-wal-rb-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let db = root.join("kernel.db");
        write_sqlite_stub(&db, 12, b"clean");

        assert!(!inspect_db_rollback_state(&db, 12, true).requires_data_restore);
        assert!(inspect_db_rollback_state(&db, 11, true).requires_data_restore);
        assert!(inspect_db_rollback_state(&db, 13, true).requires_data_restore);

        // Non-empty WAL triggers data restore even if main DB header still says v12.
        let wal = db_sidecar_path(&db, "-wal");
        fs::write(&wal, b"pending-wal-frame").unwrap();
        assert!(inspect_db_rollback_state(&db, 12, true).requires_data_restore);
        fs::remove_file(&wal).unwrap();

        // Corrupt header triggers data restore.
        fs::write(&db, b"not-a-sqlite-db").unwrap();
        assert!(inspect_db_rollback_state(&db, 12, true).requires_data_restore);

        // Missing DB when present in snapshot triggers data restore.
        fs::remove_file(&db).unwrap();
        assert!(inspect_db_rollback_state(&db, 12, true).requires_data_restore);
        assert!(!inspect_db_rollback_state(&db, 12, false).requires_data_restore);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn verify_and_list_reject_id_mismatch_and_non_allowlisted_files() {
        let root = std::env::temp_dir().join(format!("st-rp-verify-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let paths = UpgradePaths::new(root.join("st_home"), root.join("bin"), root.join("backups"));
        fs::create_dir_all(&paths.st_home).unwrap();
        fs::create_dir_all(&paths.bin_dir).unwrap();
        for name in BIN_NAMES {
            fs::write(paths.bin_dir.join(name), format!("b-{name}")).unwrap();
        }
        write_sqlite_stub(&paths.kernel_db, 12, b"k");
        write_sqlite_stub(&paths.memory_db, 1, b"m");

        let rp = create_restore_point(
            &paths,
            "rp-good-1",
            "upgrade",
            Channel::Stable,
            "0.6.237",
            None,
            None,
            TargetMeta {
                version: "0.6.238".to_string(),
                build_id: None,
                target_schema_version: 12,
            },
            Vec::new(),
        )
        .unwrap();
        let good_dir = paths.upgrades_dir.join(&rp.id);
        assert!(verify_restore_point(&good_dir).is_ok());

        // Rename dir so basename != rp.id -> both verify and list must reject it.
        let renamed = paths.upgrades_dir.join("rp-renamed-bad");
        fs::rename(&good_dir, &renamed).unwrap();
        assert!(verify_restore_point(&renamed).is_err());
        assert!(list_restore_points(&paths.upgrades_dir, None).is_empty());

        // Restore name, inject non-allowlisted file into metadata -> verify and restore_data reject
        // BEFORE touching live DB.
        fs::rename(&renamed, &good_dir).unwrap();
        let mut tampered = read_restore_point(&good_dir).unwrap();
        let extra = good_dir.join("data").join("rogue.txt");
        fs::write(&extra, b"rogue").unwrap();
        tampered
            .data
            .files
            .insert("rogue.txt".to_string(), sha256_file(&extra).unwrap());
        write_restore_point(&good_dir, &tampered).unwrap();
        assert!(verify_restore_point(&good_dir).is_err());
        let err = restore_data(&good_dir, &paths, "20261220-000000").unwrap_err();
        assert!(err.preserved_failed_files.is_empty());
        assert!(paths.kernel_db.is_file(), "live kernel.db must remain untouched");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn restore_data_preserves_corrupt_live_db_and_rejects_bad_digest_before_swap() {
        let root = std::env::temp_dir().join(format!("st-rp-restore-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let paths = UpgradePaths::new(root.join("st_home"), root.join("bin"), root.join("backups"));
        fs::create_dir_all(&paths.st_home).unwrap();
        fs::create_dir_all(&paths.bin_dir).unwrap();
        for name in BIN_NAMES {
            fs::write(paths.bin_dir.join(name), format!("b-{name}")).unwrap();
        }
        write_sqlite_stub(&paths.kernel_db, 12, b"good-k");

        let rp = create_restore_point(
            &paths,
            "rp-restore-1",
            "upgrade",
            Channel::Stable,
            "0.6.237",
            None,
            None,
            TargetMeta {
                version: "0.6.238".to_string(),
                build_id: None,
                target_schema_version: 12,
            },
            Vec::new(),
        )
        .unwrap();
        let rp_dir = paths.upgrades_dir.join(&rp.id);

        // Tamper snapshot file bytes -> restore_data fails BEFORE moving live DB.
        write_sqlite_stub(&rp_dir.join("data").join("kernel.db"), 12, b"tampered-k");
        let err = restore_data(&rp_dir, &paths, "20261220-000001").unwrap_err();
        assert!(err.message.contains("checksum mismatch"));
        assert!(err.preserved_failed_files.is_empty());
        assert!(paths.kernel_db.is_file());

        // Restore valid snapshot bytes -> live DB + sidecars moved to *.failed-<ts>.
        write_sqlite_stub(&rp_dir.join("data").join("kernel.db"), 12, b"good-k");
        fs::write(db_sidecar_path(&paths.kernel_db, "-wal"), b"wal").unwrap();
        fs::write(db_sidecar_path(&paths.kernel_db, "-journal"), b"jnl").unwrap();
        let preserved = restore_data(&rp_dir, &paths, "20261220-000002").unwrap();
        assert!(preserved.iter().any(|p| p.to_string_lossy().contains(".failed-20261220-000002")));
        assert!(!db_sidecar_path(&paths.kernel_db, "-wal").exists());
        assert!(!db_sidecar_path(&paths.kernel_db, "-journal").exists());

        let _ = fs::remove_dir_all(&root);
    }
}
