//! Cold snapshot engine, disk gate, binary two-phase swap, restore, and retention policy.

use crate::manifest::{
    read_restore_point, sha256_file, write_restore_point, AuditEntry, BundleManifest, Channel,
    DataSnapshotMeta, EndpointMeta, RestorePoint, RestorePointState, RestorePointSummary,
    SnapshotMode, TargetMeta,
};
use crate::{
    ensure_dir_private, is_excluded_secret_name, is_safe_id, now_rfc3339, safe_join_under,
    set_mode, UpgradePaths, BIN_NAMES, DATA_FILES, DB_FILES, GIB, RESTORE_POINT_SCHEMA_VERSION,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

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

/// Probe whether `dir` supports zero-cost CoW file cloning (`cp -c` on macOS APFS).
pub fn detect_cow_supported(dir: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        if fs::create_dir_all(dir).is_err() {
            return false;
        }
        let pid = std::process::id();
        let src = dir.join(format!(".shutong-cow-probe-src-{pid}"));
        let dst = dir.join(format!(".shutong-cow-probe-dst-{pid}"));
        let ok = fs::write(&src, b"probe").is_ok()
            && std::process::Command::new("/bin/cp")
                .args(["-c"])
                .arg(&src)
                .arg(&dst)
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
        let _ = fs::remove_file(&src);
        let _ = fs::remove_file(&dst);
        ok
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = dir;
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

        let mut data_digests = BTreeMap::new();
        let mut total_logical_bytes: u64 = 0;
        for name in DATA_FILES {
            if is_excluded_secret_name(name) {
                continue;
            }
            let src = safe_join_under(&paths.st_home, Path::new(name))?;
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

        let kernel_schema = read_sqlite_user_version(&paths.st_home.join("kernel.db")).unwrap_or(0);
        let memory_schema = read_sqlite_user_version(&paths.st_home.join("memory.db")).unwrap_or(0);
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
                rollback_swap(&swapped, &backed_up, &staged);
                return Err(format!("Backup rename failed for {name}: {e}"));
            }
            backed_up.push((dst.clone(), bak.clone()));
        }
        if let Err(e) = fs::rename(tmp, dst) {
            rollback_swap(&swapped, &backed_up, &staged);
            return Err(format!("Swap rename failed for {name}: {e}"));
        }
        swapped.push(dst.clone());
    }

    // Recompute manifest from live binaries (captures post-resign digests accurately).
    let live_manifest = BundleManifest::from_dir(bin_dir, &manifest.version, manifest.build_id.clone())?
        .ok_or_else(|| "Missing live binary after swap".to_string())?;
    if let Err(e) = live_manifest.write(bin_dir) {
        rollback_swap(&swapped, &backed_up, &staged);
        return Err(e);
    }
    for (_, bak) in backed_up {
        let _ = fs::remove_file(bak);
    }
    Ok(())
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
) {
    for s in swapped {
        let _ = fs::remove_file(s);
    }
    for (orig, bak) in backed_up.iter().rev() {
        let _ = fs::rename(bak, orig);
    }
    cleanup_new(staged, None);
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

/// Restore cold data files from `rp_dir/data` into `st_home`.
/// Existing DB files (and `-wal` / `-shm` sidecars) are renamed to `*.failed-<ts>` for evidence.
/// Credential/secret files are never touched.
pub fn restore_data(
    rp_dir: &Path,
    st_home: &Path,
    ts_slug: &str,
) -> Result<Vec<PathBuf>, String> {
    let rp = read_restore_point(rp_dir)?;
    let data_src_dir = safe_join_under(rp_dir, Path::new("data"))?;
    let mut preserved = Vec::new();

    // Preserve active DB files and sidecars before restoring.
    for db in DB_FILES {
        for suffix in ["", "-wal", "-shm"] {
            let live = st_home.join(format!("{db}{suffix}"));
            if live.exists() {
                let failed = st_home.join(format!("{db}{suffix}.failed-{ts_slug}"));
                fs::rename(&live, &failed).map_err(|e| {
                    format!(
                        "Failed to preserve {} -> {}: {e}",
                        live.display(),
                        failed.display()
                    )
                })?;
                preserved.push(failed);
            }
        }
    }

    for name in rp.data.files.keys() {
        if is_excluded_secret_name(name) {
            return Err(format!("Refusing to restore excluded secret file: {name}"));
        }
        let src = safe_join_under(&data_src_dir, Path::new(name))?;
        let dst = safe_join_under(st_home, Path::new(name))?;
        let tmp = st_home.join(format!(".{name}.restore-tmp"));
        copy_or_clone_file(&src, &tmp)?;
        set_mode(&tmp, 0o600);
        fs::rename(&tmp, &dst).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!("Failed to restore {} -> {}: {e}", src.display(), dst.display())
        })?;
        set_mode(&dst, 0o600);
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
        if let Ok(rp) = read_restore_point(&p) {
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
