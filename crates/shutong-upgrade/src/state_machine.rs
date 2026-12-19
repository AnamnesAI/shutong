//! Atomic upgrade and dual-rollback state machine (preflight -> quiesce -> snapshot -> swap -> verify).

use crate::lock::{acquire_lock, inspect_lock, LockStatus};
use crate::manifest::{
    compare_semver, read_restore_point, write_restore_point, AuditEntry, BundleManifest, Channel,
    RestorePoint, RestorePointState, SnapshotMode, TargetMeta,
};
use crate::snapshot::{
    check_disk_gate, create_restore_point, detect_cow_supported, disk_free_bytes, file_size_or_zero,
    prune_restore_points, read_sqlite_user_version, restore_bins, restore_data,
    stage_and_swap_bins, verify_restore_point,
};
use crate::{
    format_restore_point_id, is_safe_id, is_valid_build_id, now_rfc3339, now_ts_slug, now_unix,
    safe_join_under, UpgradePaths, BIN_NAMES, CURRENT_KNOWN_SCHEMA_VERSION, DEFAULT_LOCK_TTL_SECS,
    DEFAULT_RETENTION_KEEP, DEFAULT_STOP_TIMEOUT_SECS,
};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeProbe {
    pub version: Option<String>,
    pub build_id: Option<String>,
    pub api_version: Option<i64>,
    pub kernel_schema_version: Option<i32>,
    #[serde(default)]
    pub db_error: Option<String>,
}

pub trait ServiceController {
    fn stop_service(&self, timeout_secs: u64) -> Result<(), String>;
    fn start_service(&self) -> Result<(), String>;
    fn probe_runtime(&self) -> Option<RuntimeProbe>;
    fn verify_binary(&self, path: &Path) -> Result<(), String>;
    fn resign_binary(&self, path: &Path) -> Result<(), String>;
}

/// Default macOS controller using `launchctl` and a lightweight raw TCP probe to `/api/runtime`.
pub struct MacOsLaunchdController {
    pub label: String,
    pub plist_path: PathBuf,
    pub runtime_addr: String,
}

impl MacOsLaunchdController {
    pub fn from_env() -> Self {
        let uid = std::env::var("UID").unwrap_or_else(|_| {
            Command::new("/usr/bin/id")
                .arg("-u")
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "501".to_string())
        });
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
        let label = std::env::var("ST_DEPLOY_LABEL")
            .unwrap_or_else(|_| format!("gui/{uid}/shutong.kernel"));
        let plist_path = std::env::var("ST_DEPLOY_PLIST")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(home).join("Library/LaunchAgents/shutong.kernel.plist"));
        let port = std::env::var("ST_KERNEL_PORT").unwrap_or_else(|_| "8431".to_string());
        Self {
            label,
            plist_path,
            runtime_addr: format!("127.0.0.1:{port}"),
        }
    }

    fn gui_domain(&self) -> String {
        let parts: Vec<&str> = self.label.splitn(3, '/').collect();
        if parts.len() >= 2 {
            format!("{}/{}", parts[0], parts[1])
        } else {
            "gui/501".to_string()
        }
    }

    fn launchctl_bin(&self) -> String {
        std::env::var("ST_DEPLOY_LAUNCHCTL").unwrap_or_else(|_| "launchctl".to_string())
    }

    fn is_loaded(&self) -> bool {
        Command::new(self.launchctl_bin())
            .args(["print", &self.label])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }
}

impl ServiceController for MacOsLaunchdController {
    fn stop_service(&self, timeout_secs: u64) -> Result<(), String> {
        let _ = Command::new(self.launchctl_bin())
            .args(["bootout", &self.label])
            .output();
        let deadline = Instant::now() + Duration::from_secs(timeout_secs);
        while self.is_loaded() {
            if Instant::now() >= deadline {
                return Err(format!(
                    "Service '{}' did not unload within {}s",
                    self.label, timeout_secs
                ));
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        Ok(())
    }

    fn start_service(&self) -> Result<(), String> {
        if !self.plist_path.is_file() {
            return Err(format!(
                "LaunchAgent plist not found: {}",
                self.plist_path.display()
            ));
        }
        let status = Command::new(self.launchctl_bin())
            .args(["bootstrap", &self.gui_domain()])
            .arg(&self.plist_path)
            .output()
            .map_err(|e| format!("Failed to invoke launchctl bootstrap: {e}"))?;
        if !status.status.success() && !self.is_loaded() {
            return Err(format!(
                "launchctl bootstrap failed: {}",
                String::from_utf8_lossy(&status.stderr).trim()
            ));
        }
        let _ = Command::new(self.launchctl_bin())
            .args(["kickstart", "-k", &self.label])
            .output();
        Ok(())
    }

    fn probe_runtime(&self) -> Option<RuntimeProbe> {
        let addr: SocketAddr = self.runtime_addr.parse().ok()?;
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).ok()?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
        let req = format!(
            "GET /api/runtime HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            self.runtime_addr
        );
        stream.write_all(req.as_bytes()).ok()?;
        let mut resp = String::new();
        stream.read_to_string(&mut resp).ok()?;
        let (_, body) = resp.split_once("\r\n\r\n")?;
        let val: serde_json::Value = serde_json::from_str(body.trim()).ok()?;
        Some(RuntimeProbe {
            version: val.get("version").and_then(|v| v.as_str()).map(str::to_string),
            build_id: val.get("build_id").and_then(|v| v.as_str()).map(str::to_string),
            api_version: val.get("api_version").and_then(|v| v.as_i64()),
            kernel_schema_version: val
                .get("kernel_schema_version")
                .and_then(|v| v.as_i64())
                .map(|v| v as i32),
            db_error: None,
        })
    }

    fn verify_binary(&self, path: &Path) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            let out = Command::new("/usr/bin/codesign")
                .args(["-v", "--strict"])
                .arg(path)
                .output()
                .map_err(|e| format!("Failed to invoke codesign: {e}"))?;
            if !out.status.success() {
                return Err(format!(
                    "codesign verification failed for {}: {}",
                    path.display(),
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        {
            if path.is_file() {
                Ok(())
            } else {
                Err(format!("Binary missing: {}", path.display()))
            }
        }
    }

    fn resign_binary(&self, path: &Path) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            let _ = Command::new("/usr/bin/xattr").arg("-c").arg(path).output();
            let out = Command::new("/usr/bin/codesign")
                .args(["-f", "-s", "-"])
                .arg(path)
                .output()
                .map_err(|e| format!("Failed to invoke codesign -f -s -: {e}"))?;
            if !out.status.success() {
                return Err(format!(
                    "codesign resign failed for {}: {}",
                    path.display(),
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = path;
            Ok(())
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpgradePhase {
    Idle,
    Preflight,
    Quiescing,
    Snapshotting,
    Swapping,
    Verifying,
    RollingBack,
    Verified,
    RolledBack,
    NeedsIntervention,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpgradeProgress {
    pub run_id: String,
    pub state: UpgradePhase,
    pub step_index: u8,
    pub step_total: u8,
    pub percent: u8,
    pub message_key: String,
    pub elapsed_ms: u64,
    pub log_line: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckSeverity {
    Ok,
    Warn,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckItem {
    pub key: String,
    pub severity: CheckSeverity,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreflightReport {
    pub ok: bool,
    pub snapshot_mode: SnapshotMode,
    pub free_bytes: u64,
    pub required_bytes: u64,
    pub current_version: Option<String>,
    pub current_build_id: Option<String>,
    pub current_schema_version: i32,
    pub target_version: Option<String>,
    pub target_build_id: Option<String>,
    pub target_schema_version: i32,
    pub checks: Vec<CheckItem>,
}

#[derive(Debug, Clone)]
pub struct ApplyRequest {
    pub from_dir: PathBuf,
    pub channel: Channel,
    pub target_version: Option<String>,
    pub target_build_id: Option<String>,
    pub target_schema_version: Option<i32>,
    pub allow_downgrade: bool,
    pub create_restore_point: bool,
    pub stop_timeout_secs: u64,
    pub verify_retries: usize,
    pub verify_retry_delay_ms: u64,
    pub lock_ttl_secs: i64,
    pub keep_restore_points: usize,
}

impl ApplyRequest {
    pub fn new(from_dir: PathBuf) -> Self {
        Self {
            from_dir,
            channel: Channel::Stable,
            target_version: None,
            target_build_id: None,
            target_schema_version: None,
            allow_downgrade: false,
            create_restore_point: true,
            stop_timeout_secs: DEFAULT_STOP_TIMEOUT_SECS,
            verify_retries: 20,
            verify_retry_delay_ms: 500,
            lock_ttl_secs: DEFAULT_LOCK_TTL_SECS,
            keep_restore_points: DEFAULT_RETENTION_KEEP,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ApplyOutcome {
    PreflightBlocked {
        report: PreflightReport,
    },
    AbortedNoChange {
        reason: String,
        restore_point_id: Option<String>,
    },
    Verified {
        restore_point_id: Option<String>,
        version: String,
        build_id: Option<String>,
    },
    RolledBack {
        restore_point_id: Option<String>,
        reason: String,
        data_restored: bool,
        preserved_failed_files: Vec<String>,
        restored_build_id: Option<String>,
    },
    NeedsIntervention {
        restore_point_id: Option<String>,
        reason: String,
        preserved_failed_files: Vec<String>,
    },
}

pub fn apply_exit_code(outcome: &ApplyOutcome) -> i32 {
    match outcome {
        ApplyOutcome::Verified { .. } => 0,
        ApplyOutcome::PreflightBlocked { .. } => 2,
        ApplyOutcome::AbortedNoChange { .. } | ApplyOutcome::RolledBack { .. } => 10,
        ApplyOutcome::NeedsIntervention { .. } => 20,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RollbackMode {
    BinOnly,
    BinAndData,
}

#[derive(Debug, Clone)]
pub struct RollbackRequest {
    pub id: String,
    pub mode: RollbackMode,
    pub confirm_data_loss: bool,
    pub force: bool,
    pub stop_timeout_secs: u64,
    pub verify_retries: usize,
    pub verify_retry_delay_ms: u64,
    pub lock_ttl_secs: i64,
}

impl RollbackRequest {
    pub fn new(id: String, mode: RollbackMode) -> Self {
        Self {
            id,
            mode,
            confirm_data_loss: false,
            force: false,
            stop_timeout_secs: DEFAULT_STOP_TIMEOUT_SECS,
            verify_retries: 20,
            verify_retry_delay_ms: 500,
            lock_ttl_secs: DEFAULT_LOCK_TTL_SECS,
        }
    }
}

fn emit_progress<F: FnMut(UpgradeProgress)>(
    cb: &mut F,
    run_id: &str,
    started: Instant,
    state: UpgradePhase,
    step_index: u8,
    percent: u8,
    message_key: &str,
    log_line: impl Into<String>,
) {
    cb(UpgradeProgress {
        run_id: run_id.to_string(),
        state,
        step_index,
        step_total: 6,
        percent,
        message_key: message_key.to_string(),
        elapsed_ms: started.elapsed().as_millis() as u64,
        log_line: log_line.into(),
    });
}

fn detect_current_identity(
    paths: &UpgradePaths,
    controller: &dyn ServiceController,
) -> (Option<String>, Option<String>, Option<String>) {
    let manifest = BundleManifest::read(&paths.bin_dir);
    let runtime = controller.probe_runtime();

    let (bid, bid_src) = match runtime
        .as_ref()
        .and_then(|r| r.build_id.as_deref())
        .filter(|b| is_valid_build_id(b))
    {
        Some(b) => (Some(b.to_string()), Some("/api/runtime".to_string())),
        None => match manifest
            .as_ref()
            .and_then(|m| m.build_id.as_deref())
            .filter(|b| is_valid_build_id(b))
        {
            Some(b) => (Some(b.to_string()), Some(".bundle-manifest.json".to_string())),
            None => (None, None),
        },
    };
    let ver = runtime
        .as_ref()
        .and_then(|r| r.version.clone())
        .filter(|v| !v.trim().is_empty())
        .or_else(|| manifest.map(|m| m.version));
    (ver, bid, bid_src)
}

/// Parse `st-kernel <version> (build <64-hex>)` output from `--version`.
pub fn parse_kernel_version_output(output: &str) -> Option<(String, Option<String>)> {
    let line = output.lines().find(|l| l.trim().starts_with("st-kernel "))?;
    let rest = line.trim().strip_prefix("st-kernel ")?;
    let (ver_part, build_part) = match rest.split_once(" (build ") {
        Some((v, b)) => (v.trim(), b.trim().strip_suffix(')').map(str::trim)),
        None => (rest.trim(), None),
    };
    if ver_part.is_empty() || !ver_part.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+')) {
        return None;
    }
    let build_id = build_part.filter(|b| is_valid_build_id(b)).map(str::to_string);
    Some((ver_part.to_string(), build_id))
}

/// Probe ONLY the new candidate `from_dir/st-kernel --version` inside an isolated empty temp home.
/// Never executes the live/legacy kernel binary in `paths.bin_dir`.
fn probe_candidate_kernel(from_dir: &Path) -> Option<(String, Option<String>)> {
    let bin = from_dir.join("st-kernel");
    if !bin.is_file() {
        return None;
    }
    let tmp = std::env::temp_dir().join(format!(
        "st-upgrade-probe-{}-{}",
        std::process::id(),
        now_unix()
    ));
    let tmp_home = tmp.join("home");
    let tmp_st = tmp.join("st_home");
    std::fs::create_dir_all(&tmp_home).ok()?;
    std::fs::create_dir_all(&tmp_st).ok()?;
    let out = Command::new(&bin)
        .arg("--version")
        .current_dir(&tmp)
        .env("HOME", &tmp_home)
        .env("ST_HOME", &tmp_st)
        .env("ST_VAULT", "0")
        .env("ST_AUTH_MIRROR", "0")
        .output()
        .ok();
    let _ = std::fs::remove_dir_all(&tmp);
    let out = out?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    parse_kernel_version_output(&stdout)
}

/// Zero-side-effect preflight check covering binaries, signatures, disk gate, lock, schema, and downgrade.
pub fn preflight(
    paths: &UpgradePaths,
    req: &ApplyRequest,
    controller: &dyn ServiceController,
    free_bytes_override: Option<u64>,
    cow_override: Option<bool>,
) -> PreflightReport {
    let mut checks = Vec::new();
    let (current_version, current_build_id, _) = detect_current_identity(paths, controller);
    let current_schema = read_sqlite_user_version(&paths.st_home.join("kernel.db"))
        .unwrap_or(CURRENT_KNOWN_SCHEMA_VERSION);

    let src_manifest = BundleManifest::read(&req.from_dir);
    let mut target_version = req
        .target_version
        .clone()
        .or_else(|| src_manifest.as_ref().map(|m| m.version.clone()));
    let mut target_build_id = req
        .target_build_id
        .clone()
        .or_else(|| src_manifest.as_ref().and_then(|m| m.build_id.clone()));
    if target_version.is_none() || target_build_id.is_none() {
        if let Some((pv, pbid)) = probe_candidate_kernel(&req.from_dir) {
            if target_version.is_none() {
                target_version = Some(pv);
            }
            if target_build_id.is_none() {
                target_build_id = pbid;
            }
        }
    }
    let target_schema = req.target_schema_version.unwrap_or(current_schema);

    // 1. Source binaries and signatures
    if !req.from_dir.is_dir() {
        checks.push(CheckItem {
            key: "source_dir".to_string(),
            severity: CheckSeverity::Error,
            message: format!("Source directory not found: {}", req.from_dir.display()),
        });
    } else {
        let mut all_ok = true;
        for name in BIN_NAMES {
            let p = req.from_dir.join(name);
            if !p.is_file() {
                all_ok = false;
                checks.push(CheckItem {
                    key: format!("bin_{name}"),
                    severity: CheckSeverity::Error,
                    message: format!("Missing binary in source directory: {name}"),
                });
            } else if let Err(e) = controller.verify_binary(&p) {
                all_ok = false;
                checks.push(CheckItem {
                    key: format!("sig_{name}"),
                    severity: CheckSeverity::Error,
                    message: format!("Signature/binary verification failed for {name}: {e}"),
                });
            }
        }
        if all_ok {
            checks.push(CheckItem {
                key: "source_bins".to_string(),
                severity: CheckSeverity::Ok,
                message: "All three binaries present and verified".to_string(),
            });
        }
    }

    // 2. Lock state
    match inspect_lock(&paths.lock_path(), now_unix()) {
        LockStatus::Free => checks.push(CheckItem {
            key: "lock".to_string(),
            severity: CheckSeverity::Ok,
            message: "No active upgrade lock".to_string(),
        }),
        LockStatus::Active(info) => checks.push(CheckItem {
            key: "lock".to_string(),
            severity: CheckSeverity::Error,
            message: format!(
                "Upgrade lock held by active pid={} ({})",
                info.pid, info.operation
            ),
        }),
        LockStatus::Stale(info) => checks.push(CheckItem {
            key: "lock".to_string(),
            severity: CheckSeverity::Warn,
            message: format!(
                "Stale upgrade lock found (pid={}, expired); will clear with warning",
                info.pid
            ),
        }),
    }

    // 3. Disk gate
    let cow = cow_override.unwrap_or_else(|| detect_cow_supported(&paths.upgrades_dir));
    let free = free_bytes_override
        .unwrap_or_else(|| disk_free_bytes(&paths.st_home).unwrap_or(0));
    let kdb_size = file_size_or_zero(&paths.st_home.join("kernel.db"));
    let mdb_size = file_size_or_zero(&paths.st_home.join("memory.db"));
    let gate = check_disk_gate(free, kdb_size, mdb_size, cow);
    checks.push(CheckItem {
        key: "disk_gate".to_string(),
        severity: if gate.ok {
            CheckSeverity::Ok
        } else {
            CheckSeverity::Error
        },
        message: gate.reason,
    });

    // 4. Schema compatibility
    if target_schema < current_schema && !req.allow_downgrade {
        checks.push(CheckItem {
            key: "schema".to_string(),
            severity: CheckSeverity::Error,
            message: format!(
                "Target schema v{target_schema} is older than current database v{current_schema}"
            ),
        });
    } else {
        checks.push(CheckItem {
            key: "schema".to_string(),
            severity: CheckSeverity::Ok,
            message: format!("Schema compatibility OK (v{current_schema} -> v{target_schema})"),
        });
    }

    // 5. Downgrade check
    if let (Some(cur), Some(tgt)) = (current_version.as_deref(), target_version.as_deref()) {
        match compare_semver(tgt, cur) {
            Some(Ordering::Less) if !req.allow_downgrade => checks.push(CheckItem {
                key: "version".to_string(),
                severity: CheckSeverity::Error,
                message: format!(
                    "Refusing silent downgrade from {cur} to {tgt} (pass --allow-downgrade to override)"
                ),
            }),
            Some(Ordering::Less) => checks.push(CheckItem {
                key: "version".to_string(),
                severity: CheckSeverity::Warn,
                message: format!("Downgrade explicitly allowed: {cur} -> {tgt}"),
            }),
            Some(_) => checks.push(CheckItem {
                key: "version".to_string(),
                severity: CheckSeverity::Ok,
                message: format!("Version check OK: {cur} -> {tgt}"),
            }),
            None => checks.push(CheckItem {
                key: "version".to_string(),
                severity: CheckSeverity::Warn,
                message: format!("Could not parse semver ({cur} -> {tgt})"),
            }),
        }
    } else {
        checks.push(CheckItem {
            key: "version".to_string(),
            severity: CheckSeverity::Warn,
            message: "Current or target version could not be determined from metadata".to_string(),
        });
    }

    let ok = !checks.iter().any(|c| c.severity == CheckSeverity::Error);
    PreflightReport {
        ok,
        snapshot_mode: gate.snapshot_mode,
        free_bytes: free,
        required_bytes: gate.required_bytes,
        current_version,
        current_build_id,
        current_schema_version: current_schema,
        target_version,
        target_build_id,
        target_schema_version: target_schema,
        checks,
    }
}

/// Execute the full atomic upgrade state machine with automatic dual rollback on failure.
pub fn apply_upgrade<F: FnMut(UpgradeProgress)>(
    paths: &UpgradePaths,
    req: &ApplyRequest,
    controller: &dyn ServiceController,
    free_bytes_override: Option<u64>,
    cow_override: Option<bool>,
    mut on_progress: F,
) -> ApplyOutcome {
    let started = Instant::now();
    let run_id = format!("run-{}-{}", now_ts_slug(), std::process::id());

    // Step 1: Preflight (zero side effects)
    emit_progress(
        &mut on_progress,
        &run_id,
        started,
        UpgradePhase::Preflight,
        1,
        10,
        "upgrade.step.preflight",
        "Running zero-side-effect preflight checks",
    );
    let report = preflight(paths, req, controller, free_bytes_override, cow_override);
    if !report.ok {
        return ApplyOutcome::PreflightBlocked { report };
    }

    let from_ver = report.current_version.clone().unwrap_or_else(|| "unknown".to_string());
    let (_, from_bid, from_bid_src) = detect_current_identity(paths, controller);
    let to_ver = report.target_version.clone().unwrap_or_else(|| from_ver.clone());
    let to_bid = report.target_build_id.clone();
    let rp_id = format_restore_point_id(&now_ts_slug(), &from_ver, &to_ver);

    // Step 2: Acquire lock & quiesce service
    let (mut lock_guard, stale_warning) =
        match acquire_lock(&paths.upgrades_dir, "apply", &rp_id, req.lock_ttl_secs, true) {
            Ok(v) => v,
            Err(e) => {
                return ApplyOutcome::AbortedNoChange {
                    reason: e,
                    restore_point_id: None,
                };
            }
        };
    if let Some(w) = stale_warning {
        emit_progress(
            &mut on_progress,
            &run_id,
            started,
            UpgradePhase::Quiescing,
            2,
            22,
            "upgrade.step.quiescing",
            w,
        );
    } else {
        emit_progress(
            &mut on_progress,
            &run_id,
            started,
            UpgradePhase::Quiescing,
            2,
            25,
            "upgrade.step.quiescing",
            "Stopping kernel service cleanly",
        );
    }
    if let Err(e) = controller.stop_service(req.stop_timeout_secs) {
        lock_guard.release();
        return ApplyOutcome::AbortedNoChange {
            reason: format!("Quiescing timed out or failed; no files were modified: {e}"),
            restore_point_id: None,
        };
    }

    // Step 3: Cold snapshot restore point
    let mut created_rp: Option<(PathBuf, RestorePoint)> = None;
    if req.create_restore_point {
        emit_progress(
            &mut on_progress,
            &run_id,
            started,
            UpgradePhase::Snapshotting,
            3,
            45,
            "upgrade.step.snapshotting",
            format!("Creating cold restore point {rp_id}"),
        );
        let audit_prefix = vec![AuditEntry {
            step: "preflight".to_string(),
            at: now_rfc3339(),
            ok: true,
            detail: None,
        }];
        match create_restore_point(
            paths,
            &rp_id,
            "upgrade",
            req.channel,
            &from_ver,
            from_bid.clone(),
            from_bid_src.clone(),
            TargetMeta {
                version: to_ver.clone(),
                build_id: to_bid.clone(),
                target_schema_version: report.target_schema_version,
            },
            audit_prefix,
        ) {
            Ok(rp) => {
                let dir = paths.upgrades_dir.join(&rp.id);
                created_rp = Some((dir, rp));
            }
            Err(e) => {
                let _ = controller.start_service();
                lock_guard.release();
                return ApplyOutcome::AbortedNoChange {
                    reason: format!("Snapshot failed; original service restarted unchanged: {e}"),
                    restore_point_id: None,
                };
            }
        }
    }

    // Step 4: Two-phase swap binaries
    emit_progress(
        &mut on_progress,
        &run_id,
        started,
        UpgradePhase::Swapping,
        4,
        68,
        "upgrade.step.swapping",
        "Staging and swapping three binaries atomically",
    );
    let src_manifest = match BundleManifest::from_dir(&req.from_dir, &to_ver, to_bid.clone()) {
        Ok(Some(m)) => m,
        Ok(None) => {
            let _ = controller.start_service();
            lock_guard.release();
            return ApplyOutcome::AbortedNoChange {
                reason: "Source directory missing one or more binaries during swap".to_string(),
                restore_point_id: created_rp.as_ref().map(|(_, r)| r.id.clone()),
            };
        }
        Err(e) => {
            let _ = controller.start_service();
            lock_guard.release();
            return ApplyOutcome::AbortedNoChange {
                reason: format!("Failed to read source binary digests: {e}"),
                restore_point_id: created_rp.as_ref().map(|(_, r)| r.id.clone()),
            };
        }
    };

    if let Err(e) = stage_and_swap_bins(
        &req.from_dir,
        &paths.bin_dir,
        &src_manifest,
        |p| controller.verify_binary(p),
        |p| controller.resign_binary(p),
    ) {
        let _ = controller.start_service();
        let rp_id_out = created_rp.as_ref().map(|(_, r)| r.id.clone());
        if let Some((ref dir, ref mut rp)) = created_rp {
            rp.state = RestorePointState::RolledBack;
            rp.audit.push(AuditEntry {
                step: "swap".to_string(),
                at: now_rfc3339(),
                ok: false,
                detail: Some(e.clone()),
            });
            let _ = write_restore_point(dir, rp);
        }
        lock_guard.release();
        return ApplyOutcome::RolledBack {
            restore_point_id: rp_id_out,
            reason: format!("Binary swap failed and live binaries remained intact: {e}"),
            data_restored: false,
            preserved_failed_files: Vec::new(),
            restored_build_id: from_bid,
        };
    }

    if let Some((ref dir, ref mut rp)) = created_rp {
        rp.state = RestorePointState::Swapped;
        rp.audit.push(AuditEntry {
            step: "swap".to_string(),
            at: now_rfc3339(),
            ok: true,
            detail: None,
        });
        let _ = write_restore_point(dir, rp);
    }

    // Step 5: Start & verify new service
    emit_progress(
        &mut on_progress,
        &run_id,
        started,
        UpgradePhase::Verifying,
        5,
        85,
        "upgrade.step.verifying",
        "Starting upgraded kernel and verifying version, build_id, and schema",
    );
    let mut verify_err: Option<String> = None;
    let mut saw_db_error = false;
    if let Err(e) = controller.start_service() {
        verify_err = Some(format!("Failed to start upgraded service: {e}"));
    } else {
        let mut last_probe = None;
        for attempt in 0..req.verify_retries.max(1) {
            if let Some(p) = controller.probe_runtime() {
                let db_err = p.db_error.clone();
                let ver_ok = p.version.as_deref() == Some(to_ver.as_str()) || to_ver == "unknown";
                let bid_ok = match to_bid.as_deref() {
                    Some(exp) if is_valid_build_id(exp) => p.build_id.as_deref() == Some(exp),
                    _ => true,
                };
                if db_err.is_some() {
                    saw_db_error = true;
                    verify_err = Some(format!("Database error reported: {}", db_err.unwrap()));
                    break;
                }
                if ver_ok && bid_ok {
                    last_probe = Some(p);
                    verify_err = None;
                    break;
                }
                verify_err = Some(format!(
                    "Runtime mismatch: expected version={to_ver} build_id={:?}, got version={:?} build_id={:?}",
                    to_bid, p.version, p.build_id
                ));
                last_probe = Some(p);
            } else {
                verify_err = Some("Runtime health endpoint did not respond".to_string());
            }
            if attempt + 1 < req.verify_retries.max(1) && req.verify_retry_delay_ms > 0 {
                std::thread::sleep(Duration::from_millis(req.verify_retry_delay_ms));
            }
        }
        let _ = last_probe;
    }

    if verify_err.is_none() {
        let final_bid = controller
            .probe_runtime()
            .and_then(|p| p.build_id)
            .or(to_bid);
        if let Some((ref dir, ref mut rp)) = created_rp {
            rp.state = RestorePointState::Verified;
            rp.audit.push(AuditEntry {
                step: "verify".to_string(),
                at: now_rfc3339(),
                ok: true,
                detail: None,
            });
            let _ = write_restore_point(dir, rp);
        }
        let _ = prune_restore_points(
            &paths.upgrades_dir,
            req.keep_restore_points,
            final_bid.as_deref(),
            false,
        );
        emit_progress(
            &mut on_progress,
            &run_id,
            started,
            UpgradePhase::Verified,
            6,
            100,
            "upgrade.step.verified",
            format!("Upgrade verified: {to_ver}"),
        );
        lock_guard.release();
        return ApplyOutcome::Verified {
            restore_point_id: created_rp.map(|(_, r)| r.id),
            version: to_ver,
            build_id: final_bid,
        };
    }

    // Step 6: Automatic dual rollback on verify failure
    let failure_reason = verify_err.unwrap_or_else(|| "Unknown verification failure".to_string());
    emit_progress(
        &mut on_progress,
        &run_id,
        started,
        UpgradePhase::RollingBack,
        6,
        92,
        "upgrade.step.rolling_back",
        format!("Verification failed ({failure_reason}); initiating automatic rollback"),
    );

    let outcome = execute_auto_rollback(
        paths,
        controller,
        created_rp.as_mut().map(|(d, r)| (d.as_path(), r)),
        &from_ver,
        from_bid.as_deref(),
        saw_db_error,
        &failure_reason,
        req.stop_timeout_secs,
        req.verify_retries,
        req.verify_retry_delay_ms,
    );
    lock_guard.release();
    outcome
}

#[allow(clippy::too_many_arguments)]
fn execute_auto_rollback(
    paths: &UpgradePaths,
    controller: &dyn ServiceController,
    rp_opt: Option<(&Path, &mut RestorePoint)>,
    from_ver: &str,
    from_bid: Option<&str>,
    saw_db_error: bool,
    reason: &str,
    stop_timeout_secs: u64,
    verify_retries: usize,
    verify_retry_delay_ms: u64,
) -> ApplyOutcome {
    let Some((rp_dir, rp)) = rp_opt else {
        return ApplyOutcome::NeedsIntervention {
            restore_point_id: None,
            reason: format!("No restore point available to roll back after failure: {reason}"),
            preserved_failed_files: Vec::new(),
        };
    };

    rp.state = RestorePointState::RollingBack;
    let _ = write_restore_point(rp_dir, rp);

    // Confirm service unloaded before touching binaries or database.
    if let Err(e) = controller.stop_service(stop_timeout_secs) {
        rp.state = RestorePointState::NeedsIntervention;
        rp.audit.push(AuditEntry {
            step: "rollback".to_string(),
            at: now_rfc3339(),
            ok: false,
            detail: Some(format!("Unload timeout: {e}")),
        });
        let _ = write_restore_point(rp_dir, rp);
        return ApplyOutcome::NeedsIntervention {
            restore_point_id: Some(rp.id.clone()),
            reason: format!("Rollback stopped because service failed to unload: {e}"),
            preserved_failed_files: Vec::new(),
        };
    }

    // Verify restore point integrity before restoring.
    if let Err(e) = verify_restore_point(rp_dir) {
        rp.state = RestorePointState::NeedsIntervention;
        rp.audit.push(AuditEntry {
            step: "rollback".to_string(),
            at: now_rfc3339(),
            ok: false,
            detail: Some(format!("Backup integrity failure: {e}")),
        });
        let _ = write_restore_point(rp_dir, rp);
        return ApplyOutcome::NeedsIntervention {
            restore_point_id: Some(rp.id.clone()),
            reason: format!("Restore point failed integrity check: {e}"),
            preserved_failed_files: Vec::new(),
        };
    }

    // Restore binaries.
    if let Err(e) = restore_bins(
        rp_dir,
        &paths.bin_dir,
        rp,
        |p| controller.verify_binary(p),
        |p| controller.resign_binary(p),
    ) {
        rp.state = RestorePointState::NeedsIntervention;
        rp.audit.push(AuditEntry {
            step: "rollback_bins".to_string(),
            at: now_rfc3339(),
            ok: false,
            detail: Some(e.clone()),
        });
        let _ = write_restore_point(rp_dir, rp);
        return ApplyOutcome::NeedsIntervention {
            restore_point_id: Some(rp.id.clone()),
            reason: format!("Failed to restore previous binaries: {e}"),
            preserved_failed_files: Vec::new(),
        };
    }

    // Check if schema advanced or DB error occurred -> dual rollback.
    let current_schema = read_sqlite_user_version(&paths.st_home.join("kernel.db")).unwrap_or(0);
    let schema_advanced = current_schema > rp.from.kernel_schema_version;
    let mut data_restored = false;
    let mut preserved = Vec::new();
    if schema_advanced || saw_db_error {
        let ts = now_ts_slug();
        match restore_data(rp_dir, &paths.st_home, &ts) {
            Ok(files) => {
                data_restored = true;
                preserved = files.into_iter().map(|p| p.display().to_string()).collect();
            }
            Err(e) => {
                rp.state = RestorePointState::NeedsIntervention;
                rp.audit.push(AuditEntry {
                    step: "rollback_data".to_string(),
                    at: now_rfc3339(),
                    ok: false,
                    detail: Some(e.clone()),
                });
                let _ = write_restore_point(rp_dir, rp);
                return ApplyOutcome::NeedsIntervention {
                    restore_point_id: Some(rp.id.clone()),
                    reason: format!("Failed to restore cold database snapshot: {e}"),
                    preserved_failed_files: preserved,
                };
            }
        }
    }

    // Start previous service and strictly verify old build_id.
    if let Err(e) = controller.start_service() {
        rp.state = RestorePointState::NeedsIntervention;
        let _ = write_restore_point(rp_dir, rp);
        return ApplyOutcome::NeedsIntervention {
            restore_point_id: Some(rp.id.clone()),
            reason: format!("Failed to restart rolled-back service: {e}"),
            preserved_failed_files: preserved,
        };
    }

    // Never report RolledBack if previous build_id is missing or unverified.
    let Some(expected_old_bid) = from_bid.filter(|b| is_valid_build_id(b)) else {
        rp.state = RestorePointState::NeedsIntervention;
        rp.audit.push(AuditEntry {
            step: "rollback_verify".to_string(),
            at: now_rfc3339(),
            ok: false,
            detail: Some("Previous build_id unknown; refusing to mark rollback successful".to_string()),
        });
        let _ = write_restore_point(rp_dir, rp);
        return ApplyOutcome::NeedsIntervention {
            restore_point_id: Some(rp.id.clone()),
            reason: "Previous build_id is unknown; manual verification required".to_string(),
            preserved_failed_files: preserved,
        };
    };

    for attempt in 0..verify_retries.max(1) {
        if let Some(p) = controller.probe_runtime() {
            let ver_ok = p.version.as_deref() == Some(from_ver) || from_ver == "unknown";
            let bid_ok = p.build_id.as_deref() == Some(expected_old_bid);
            if ver_ok && bid_ok {
                rp.state = RestorePointState::RolledBack;
                rp.audit.push(AuditEntry {
                    step: "rollback_verify".to_string(),
                    at: now_rfc3339(),
                    ok: true,
                    detail: Some(format!(
                        "data_restored={data_restored} restored_build_id={expected_old_bid}"
                    )),
                });
                let _ = write_restore_point(rp_dir, rp);
                return ApplyOutcome::RolledBack {
                    restore_point_id: Some(rp.id.clone()),
                    reason: reason.to_string(),
                    data_restored,
                    preserved_failed_files: preserved,
                    restored_build_id: Some(expected_old_bid.to_string()),
                };
            }
        }
        if attempt + 1 < verify_retries.max(1) && verify_retry_delay_ms > 0 {
            std::thread::sleep(Duration::from_millis(verify_retry_delay_ms));
        }
    }

    rp.state = RestorePointState::NeedsIntervention;
    rp.audit.push(AuditEntry {
        step: "rollback_verify".to_string(),
        at: now_rfc3339(),
        ok: false,
        detail: Some("Failed to verify old build_id after restart".to_string()),
    });
    let _ = write_restore_point(rp_dir, rp);
    ApplyOutcome::NeedsIntervention {
        restore_point_id: Some(rp.id.clone()),
        reason: format!("Rollback verification failed to confirm build_id {expected_old_bid}"),
        preserved_failed_files: preserved,
    }
}

/// Manual rollback to a selected restore point with schema gate and automatic pre-rollback snapshot.
pub fn manual_rollback<F: FnMut(UpgradeProgress)>(
    paths: &UpgradePaths,
    req: &RollbackRequest,
    controller: &dyn ServiceController,
    mut on_progress: F,
) -> ApplyOutcome {
    let started = Instant::now();
    let run_id = format!("rb-{}-{}", now_ts_slug(), std::process::id());

    if !is_safe_id(&req.id) {
        return ApplyOutcome::AbortedNoChange {
            reason: format!("Invalid restore point id: {}", req.id),
            restore_point_id: None,
        };
    }
    let rp_dir = match safe_join_under(&paths.upgrades_dir, Path::new(&req.id)) {
        Ok(p) => p,
        Err(e) => {
            return ApplyOutcome::AbortedNoChange {
                reason: e,
                restore_point_id: None,
            };
        }
    };
    let rp = match verify_restore_point(&rp_dir) {
        Ok(r) => r,
        Err(e) => {
            return ApplyOutcome::AbortedNoChange {
                reason: format!("Restore point verification failed: {e}"),
                restore_point_id: Some(req.id.clone()),
            };
        }
    };

    let current_schema = read_sqlite_user_version(&paths.st_home.join("kernel.db")).unwrap_or(0);
    let target_schema = rp.from.kernel_schema_version;

    // Schema gate (spec section 7)
    if req.mode == RollbackMode::BinOnly && target_schema < current_schema {
        return ApplyOutcome::AbortedNoChange {
            reason: format!(
                "Cannot roll back binaries only: restore point schema (v{target_schema}) is older than current database (v{current_schema}); use bin_and_data mode"
            ),
            restore_point_id: Some(rp.id.clone()),
        };
    }
    if req.mode == RollbackMode::BinOnly && rp.from.build_id.is_none() && !req.force {
        return ApplyOutcome::AbortedNoChange {
            reason: "Restore point lacks verified build_id; pass --force only after manual review"
                .to_string(),
            restore_point_id: Some(rp.id.clone()),
        };
    }
    if req.mode == RollbackMode::BinAndData && !req.confirm_data_loss {
        return ApplyOutcome::AbortedNoChange {
            reason: "bin_and_data rollback requires explicit confirmation of data loss".to_string(),
            restore_point_id: Some(rp.id.clone()),
        };
    }

    let (mut lock_guard, _) =
        match acquire_lock(&paths.upgrades_dir, "rollback", &rp.id, req.lock_ttl_secs, true) {
            Ok(v) => v,
            Err(e) => {
                return ApplyOutcome::AbortedNoChange {
                    reason: e,
                    restore_point_id: Some(rp.id.clone()),
                };
            }
        };

    // Capture live runtime identity BEFORE stopping the service.
    let pre_stop_identity = detect_current_identity(paths, controller);

    emit_progress(
        &mut on_progress,
        &run_id,
        started,
        UpgradePhase::Quiescing,
        2,
        25,
        "upgrade.step.quiescing",
        "Stopping service before manual rollback",
    );
    if let Err(e) = controller.stop_service(req.stop_timeout_secs) {
        lock_guard.release();
        return ApplyOutcome::AbortedNoChange {
            reason: format!("Service failed to stop: {e}"),
            restore_point_id: Some(rp.id.clone()),
        };
    }

    // Automatic pre-rollback safety snapshot before any bin_and_data restore.
    let mut pre_rb_id = None;
    if req.mode == RollbackMode::BinAndData {
        emit_progress(
            &mut on_progress,
            &run_id,
            started,
            UpgradePhase::Snapshotting,
            3,
            45,
            "upgrade.step.snapshotting",
            "Creating automatic pre-rollback safety snapshot",
        );
        let (cur_ver, cur_bid, cur_src) = pre_stop_identity;
        let sid = format_restore_point_id(
            &format!("pre-rb-{}", now_ts_slug()),
            cur_ver.as_deref().unwrap_or("unknown"),
            &rp.from.version,
        );
        match create_restore_point(
            paths,
            &sid,
            "pre-rollback",
            rp.channel,
            cur_ver.as_deref().unwrap_or("unknown"),
            cur_bid,
            cur_src,
            TargetMeta {
                version: rp.from.version.clone(),
                build_id: rp.from.build_id.clone(),
                target_schema_version: target_schema,
            },
            Vec::new(),
        ) {
            Ok(snap) => {
                pre_rb_id = Some(snap.id);
            }
            Err(e) => {
                let _ = controller.start_service();
                lock_guard.release();
                return ApplyOutcome::AbortedNoChange {
                    reason: format!("Failed to create pre-rollback safety snapshot: {e}"),
                    restore_point_id: Some(rp.id.clone()),
                };
            }
        }
    }

    emit_progress(
        &mut on_progress,
        &run_id,
        started,
        UpgradePhase::RollingBack,
        4,
        70,
        "upgrade.step.rolling_back",
        format!("Restoring from {}", rp.id),
    );
    if let Err(e) = restore_bins(
        &rp_dir,
        &paths.bin_dir,
        &rp,
        |p| controller.verify_binary(p),
        |p| controller.resign_binary(p),
    ) {
        let _ = controller.start_service();
        lock_guard.release();
        return ApplyOutcome::NeedsIntervention {
            restore_point_id: Some(rp.id.clone()),
            reason: format!("Binary restore failed: {e}"),
            preserved_failed_files: Vec::new(),
        };
    }

    let mut preserved = Vec::new();
    let mut data_restored = false;
    if req.mode == RollbackMode::BinAndData {
        match restore_data(&rp_dir, &paths.st_home, &now_ts_slug()) {
            Ok(files) => {
                data_restored = true;
                preserved = files.into_iter().map(|p| p.display().to_string()).collect();
            }
            Err(e) => {
                lock_guard.release();
                return ApplyOutcome::NeedsIntervention {
                    restore_point_id: Some(rp.id.clone()),
                    reason: format!("Data restore failed: {e}"),
                    preserved_failed_files: preserved,
                };
            }
        }
    }

    emit_progress(
        &mut on_progress,
        &run_id,
        started,
        UpgradePhase::Verifying,
        5,
        88,
        "upgrade.step.verifying",
        "Restarting and verifying restored build",
    );
    if let Err(e) = controller.start_service() {
        lock_guard.release();
        return ApplyOutcome::NeedsIntervention {
            restore_point_id: Some(rp.id.clone()),
            reason: format!("Failed to start restored service: {e}"),
            preserved_failed_files: preserved,
        };
    }

    if let Some(exp_bid) = rp.from.build_id.as_deref().filter(|b| is_valid_build_id(b)) {
        for attempt in 0..req.verify_retries.max(1) {
            if let Some(p) = controller.probe_runtime() {
                if p.build_id.as_deref() == Some(exp_bid) {
                    if let Ok(mut latest_rp) = read_restore_point(&rp_dir) {
                        latest_rp.audit.push(AuditEntry {
                            step: "manual_rollback".to_string(),
                            at: now_rfc3339(),
                            ok: true,
                            detail: Some(format!(
                                "data_restored={data_restored} pre_rollback={}",
                                pre_rb_id.as_deref().unwrap_or("none")
                            )),
                        });
                        let _ = write_restore_point(&rp_dir, &latest_rp);
                    }
                    emit_progress(
                        &mut on_progress,
                        &run_id,
                        started,
                        UpgradePhase::Verified,
                        6,
                        100,
                        "upgrade.step.verified",
                        format!("Rollback verified: {}", rp.from.version),
                    );
                    lock_guard.release();
                    return ApplyOutcome::Verified {
                        restore_point_id: pre_rb_id.or(Some(rp.id)),
                        version: rp.from.version,
                        build_id: Some(exp_bid.to_string()),
                    };
                }
            }
            if attempt + 1 < req.verify_retries.max(1) && req.verify_retry_delay_ms > 0 {
                std::thread::sleep(Duration::from_millis(req.verify_retry_delay_ms));
            }
        }
        lock_guard.release();
        return ApplyOutcome::NeedsIntervention {
            restore_point_id: Some(rp.id),
            reason: format!("Restored service did not report expected build_id {exp_bid}"),
            preserved_failed_files: preserved,
        };
    }

    if req.force {
        lock_guard.release();
        return ApplyOutcome::Verified {
            restore_point_id: pre_rb_id.or(Some(rp.id)),
            version: rp.from.version,
            build_id: None,
        };
    }

    lock_guard.release();
    ApplyOutcome::NeedsIntervention {
        restore_point_id: Some(rp.id),
        reason: "Cannot confirm restored build_id (missing in restore point)".to_string(),
        preserved_failed_files: preserved,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{evaluate_channel_transition, ChannelFeed, TransitionKind};
    use crate::snapshot::list_restore_points;
    use crate::{BIN_NAMES, EXCLUDED_SECRET_FILES, GIB};
    use std::cell::{Cell, RefCell};

    const OLD_BID: &str = "1111111111111111111111111111111111111111111111111111111111111111";
    const NEW_BID: &str = "2222222222222222222222222222222222222222222222222222222222222222";
    const BAD_BID: &str = "3333333333333333333333333333333333333333333333333333333333333333";

    fn write_sqlite_stub(path: &Path, user_version: i32, payload: &[u8]) {
        let mut bytes = vec![0u8; 100];
        bytes[..16].copy_from_slice(b"SQLite format 3\0");
        bytes[60..64].copy_from_slice(&user_version.to_be_bytes());
        bytes.extend_from_slice(payload);
        std::fs::write(path, bytes).unwrap();
    }

    fn setup_sandbox(tag: &str) -> (PathBuf, UpgradePaths, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "st-upgrade-test-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let st_home = root.join("st_home");
        let bin_dir = root.join("bin");
        let backups_dir = root.join("backups");
        let src_dir = root.join("src");
        std::fs::create_dir_all(&st_home).unwrap();
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(&backups_dir).unwrap();
        std::fs::create_dir_all(&src_dir).unwrap();

        for name in BIN_NAMES {
            std::fs::write(bin_dir.join(name), format!("old-{name}")).unwrap();
            std::fs::write(src_dir.join(name), format!("new-{name}")).unwrap();
        }
        BundleManifest::from_dir(&bin_dir, "0.6.237", Some(OLD_BID.to_string()))
            .unwrap()
            .unwrap()
            .write(&bin_dir)
            .unwrap();
        BundleManifest::from_dir(&src_dir, "0.6.238", Some(NEW_BID.to_string()))
            .unwrap()
            .unwrap()
            .write(&src_dir)
            .unwrap();

        write_sqlite_stub(&st_home.join("kernel.db"), 12, b"old-kernel-data");
        write_sqlite_stub(&st_home.join("memory.db"), 0, b"old-memory-data");
        std::fs::write(st_home.join("config.json"), b"{\"k\":\"v1\"}").unwrap();
        for secret in EXCLUDED_SECRET_FILES {
            std::fs::write(st_home.join(secret), format!("secret-{secret}")).unwrap();
        }
        (root, UpgradePaths::new(st_home, bin_dir, backups_dir), src_dir)
    }

    struct MockCtrl {
        probes: RefCell<Vec<Option<RuntimeProbe>>>,
        probe_idx: Cell<usize>,
        stop_fail_on: RefCell<Option<usize>>,
        stop_calls: Cell<usize>,
        verify_fail_bin: RefCell<Option<String>>,
        advance_schema_on_start: RefCell<Option<(PathBuf, i32)>>,
        start_calls: Cell<usize>,
    }

    impl MockCtrl {
        fn new(probes: Vec<Option<RuntimeProbe>>) -> Self {
            Self {
                probes: RefCell::new(probes),
                probe_idx: Cell::new(0),
                stop_fail_on: RefCell::new(None),
                stop_calls: Cell::new(0),
                verify_fail_bin: RefCell::new(None),
                advance_schema_on_start: RefCell::new(None),
                start_calls: Cell::new(0),
            }
        }
    }

    impl ServiceController for MockCtrl {
        fn stop_service(&self, _timeout_secs: u64) -> Result<(), String> {
            let n = self.stop_calls.get() + 1;
            self.stop_calls.set(n);
            if *self.stop_fail_on.borrow() == Some(n) {
                return Err("simulated stop timeout".to_string());
            }
            Ok(())
        }
        fn start_service(&self) -> Result<(), String> {
            let n = self.start_calls.get() + 1;
            self.start_calls.set(n);
            if n == 1 {
                if let Some((ref db, new_v)) = *self.advance_schema_on_start.borrow() {
                    write_sqlite_stub(db, new_v, b"migrated-corrupt-data");
                }
            }
            Ok(())
        }
        fn probe_runtime(&self) -> Option<RuntimeProbe> {
            let probes = self.probes.borrow();
            let i = self.probe_idx.get();
            self.probe_idx.set(i + 1);
            probes.get(i).cloned().unwrap_or_else(|| probes.last().cloned().flatten())
        }
        fn verify_binary(&self, path: &Path) -> Result<(), String> {
            if let Some(ref bad) = *self.verify_fail_bin.borrow() {
                if path.to_string_lossy().contains(bad) {
                    return Err("simulated bad signature".to_string());
                }
            }
            Ok(())
        }
        fn resign_binary(&self, _path: &Path) -> Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn disk_gate_blocks_insufficient_space() {
        let copy_fail = check_disk_gate(3 * GIB, 1 * GIB, 1 * GIB, false);
        assert!(!copy_fail.ok);
        assert_eq!(copy_fail.required_bytes, 6 * GIB);
        let cow_ok = check_disk_gate(5 * GIB, 1 * GIB, 1 * GIB, true);
        assert!(cow_ok.ok);
        assert_eq!(cow_ok.required_bytes, 4 * GIB);
    }

    #[test]
    fn active_lock_blocks_and_stale_lock_recovers() {
        let (root, paths, _) = setup_sandbox("lock");
        let (mut g, warn) = acquire_lock(&paths.upgrades_dir, "apply", "rp1", 60, false).unwrap();
        assert!(warn.is_none());
        let err = acquire_lock(&paths.upgrades_dir, "apply", "rp2", 60, true).unwrap_err();
        assert!(err.contains("currently held"));
        g.release();
        assert!(matches!(inspect_lock(&paths.lock_path(), now_unix()), LockStatus::Free));

        // Write expired lock with dead pid.
        std::fs::write(
            paths.lock_path(),
            r#"{"pid":999999,"owner":"old","operation":"apply","restore_point_id":"rp","started_at":1,"expires_at":2}"#,
        )
        .unwrap();
        assert!(matches!(inspect_lock(&paths.lock_path(), now_unix()), LockStatus::Stale(_)));
        let (_g2, warn2) = acquire_lock(&paths.upgrades_dir, "apply", "rp3", 60, true).unwrap();
        assert!(warn2.is_some());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn quiesce_timeout_leaves_live_files_untouched() {
        let (root, paths, src_dir) = setup_sandbox("quiesce");
        let ctrl = MockCtrl::new(vec![Some(RuntimeProbe {
            version: Some("0.6.237".into()),
            build_id: Some(OLD_BID.into()),
            api_version: Some(1),
            kernel_schema_version: Some(12),
            db_error: None,
        })]);
        *ctrl.stop_fail_on.borrow_mut() = Some(1);
        let mut req = ApplyRequest::new(src_dir);
        req.verify_retries = 1;
        req.verify_retry_delay_ms = 0;
        let out = apply_upgrade(&paths, &req, &ctrl, Some(20 * GIB), Some(true), |_| {});
        assert!(matches!(out, ApplyOutcome::AbortedNoChange { .. }));
        assert_eq!(std::fs::read_to_string(paths.bin_dir.join("st-kernel")).unwrap(), "old-st-kernel");
        assert!(matches!(inspect_lock(&paths.lock_path(), now_unix()), LockStatus::Free));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn phase_one_swap_failure_preserves_old_binaries() {
        let (root, paths, src_dir) = setup_sandbox("swap-fail");
        let ctrl = MockCtrl::new(vec![Some(RuntimeProbe {
            version: Some("0.6.237".into()),
            build_id: Some(OLD_BID.into()),
            api_version: Some(1),
            kernel_schema_version: Some(12),
            db_error: None,
        })]);
        *ctrl.verify_fail_bin.borrow_mut() = Some("st-mcp.new".to_string());
        let mut req = ApplyRequest::new(src_dir);
        req.verify_retries = 1;
        req.verify_retry_delay_ms = 0;
        let out = apply_upgrade(&paths, &req, &ctrl, Some(20 * GIB), Some(true), |_| {});
        assert!(matches!(out, ApplyOutcome::RolledBack { data_restored: false, .. }));
        assert_eq!(std::fs::read_to_string(paths.bin_dir.join("st-kernel")).unwrap(), "old-st-kernel");
        assert!(!paths.bin_dir.join("st-kernel.new").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn build_id_mismatch_triggers_auto_rollback() {
        let (root, paths, src_dir) = setup_sandbox("bid-mismatch");
        let ctrl = MockCtrl::new(vec![
            Some(RuntimeProbe {
                version: Some("0.6.237".into()),
                build_id: Some(OLD_BID.into()),
                api_version: Some(1),
                kernel_schema_version: Some(12),
                db_error: None,
            }),
            Some(RuntimeProbe {
                version: Some("0.6.237".into()),
                build_id: Some(OLD_BID.into()),
                api_version: Some(1),
                kernel_schema_version: Some(12),
                db_error: None,
            }),
            Some(RuntimeProbe {
                version: Some("0.6.238".into()),
                build_id: Some(BAD_BID.into()),
                api_version: Some(1),
                kernel_schema_version: Some(12),
                db_error: None,
            }),
            Some(RuntimeProbe {
                version: Some("0.6.237".into()),
                build_id: Some(OLD_BID.into()),
                api_version: Some(1),
                kernel_schema_version: Some(12),
                db_error: None,
            }),
        ]);
        let mut req = ApplyRequest::new(src_dir);
        req.verify_retries = 1;
        req.verify_retry_delay_ms = 0;
        let out = apply_upgrade(&paths, &req, &ctrl, Some(20 * GIB), Some(true), |_| {});
        assert!(matches!(out, ApplyOutcome::RolledBack { data_restored: false, .. }));
        assert_eq!(apply_exit_code(&out), 10);
        assert_eq!(std::fs::read_to_string(paths.bin_dir.join("st-kernel")).unwrap(), "old-st-kernel");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn schema_advance_failure_triggers_dual_rollback_and_preserves_failed_db() {
        let (root, paths, src_dir) = setup_sandbox("dual-rb");
        let ctrl = MockCtrl::new(vec![
            Some(RuntimeProbe {
                version: Some("0.6.237".into()),
                build_id: Some(OLD_BID.into()),
                api_version: Some(1),
                kernel_schema_version: Some(12),
                db_error: None,
            }),
            Some(RuntimeProbe {
                version: Some("0.6.237".into()),
                build_id: Some(OLD_BID.into()),
                api_version: Some(1),
                kernel_schema_version: Some(12),
                db_error: None,
            }),
            None, // failed health check after schema moved to v13
            Some(RuntimeProbe {
                version: Some("0.6.237".into()),
                build_id: Some(OLD_BID.into()),
                api_version: Some(1),
                kernel_schema_version: Some(12),
                db_error: None,
            }),
        ]);
        *ctrl.advance_schema_on_start.borrow_mut() = Some((paths.st_home.join("kernel.db"), 13));
        let mut req = ApplyRequest::new(src_dir);
        req.verify_retries = 1;
        req.verify_retry_delay_ms = 0;
        let out = apply_upgrade(&paths, &req, &ctrl, Some(20 * GIB), Some(false), |_| {});
        match out {
            ApplyOutcome::RolledBack {
                data_restored,
                preserved_failed_files,
                ..
            } => {
                assert!(data_restored);
                assert!(preserved_failed_files.iter().any(|p| p.contains("kernel.db.failed-")));
            }
            other => panic!("expected RolledBack, got {other:?}"),
        }
        assert_eq!(read_sqlite_user_version(&paths.st_home.join("kernel.db")), Some(12));
        // Secrets must never be copied into restore point or modified.
        let rps = list_restore_points(&paths.upgrades_dir, Some(OLD_BID));
        let rp_data = paths.upgrades_dir.join(&rps[0].id).join("data");
        for secret in EXCLUDED_SECRET_FILES {
            assert!(!rp_data.join(secret).exists());
            assert_eq!(
                std::fs::read_to_string(paths.st_home.join(secret)).unwrap(),
                format!("secret-{secret}")
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_old_build_id_refuses_false_rollback_ok() {
        let (root, paths, src_dir) = setup_sandbox("missing-bid");
        BundleManifest::from_dir(&paths.bin_dir, "0.6.237", None)
            .unwrap()
            .unwrap()
            .write(&paths.bin_dir)
            .unwrap();
        let ctrl = MockCtrl::new(vec![
            Some(RuntimeProbe {
                version: Some("0.6.237".into()),
                build_id: None,
                api_version: Some(1),
                kernel_schema_version: Some(12),
                db_error: None,
            }),
            Some(RuntimeProbe {
                version: Some("0.6.237".into()),
                build_id: None,
                api_version: Some(1),
                kernel_schema_version: Some(12),
                db_error: None,
            }),
            None,
        ]);
        let mut req = ApplyRequest::new(src_dir);
        req.verify_retries = 1;
        req.verify_retry_delay_ms = 0;
        let out = apply_upgrade(&paths, &req, &ctrl, Some(20 * GIB), Some(true), |_| {});
        assert!(matches!(out, ApplyOutcome::NeedsIntervention { .. }));
        assert_eq!(apply_exit_code(&out), 20);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn manual_rollback_enforces_schema_gate_and_creates_pre_rollback_snapshot() {
        let (root, paths, src_dir) = setup_sandbox("manual-rb");
        let ctrl_up = MockCtrl::new(vec![
            Some(RuntimeProbe {
                version: Some("0.6.237".into()),
                build_id: Some(OLD_BID.into()),
                api_version: Some(1),
                kernel_schema_version: Some(12),
                db_error: None,
            }),
            Some(RuntimeProbe {
                version: Some("0.6.237".into()),
                build_id: Some(OLD_BID.into()),
                api_version: Some(1),
                kernel_schema_version: Some(12),
                db_error: None,
            }),
            Some(RuntimeProbe {
                version: Some("0.6.238".into()),
                build_id: Some(NEW_BID.into()),
                api_version: Some(1),
                kernel_schema_version: Some(12),
                db_error: None,
            }),
        ]);
        let mut req = ApplyRequest::new(src_dir);
        req.verify_retries = 1;
        req.verify_retry_delay_ms = 0;
        let up = apply_upgrade(&paths, &req, &ctrl_up, Some(20 * GIB), Some(true), |_| {});
        let rp_id = match up {
            ApplyOutcome::Verified { restore_point_id: Some(id), .. } => id,
            other => panic!("expected Verified, got {other:?}"),
        };

        // Simulate DB schema advancing to v13: BinOnly must be refused.
        write_sqlite_stub(&paths.st_home.join("kernel.db"), 13, b"v13-data");
        let ctrl_rb = MockCtrl::new(vec![
            Some(RuntimeProbe {
                version: Some("0.6.238".into()),
                build_id: Some(NEW_BID.into()),
                api_version: Some(1),
                kernel_schema_version: Some(13),
                db_error: None,
            }),
            Some(RuntimeProbe {
                version: Some("0.6.237".into()),
                build_id: Some(OLD_BID.into()),
                api_version: Some(1),
                kernel_schema_version: Some(12),
                db_error: None,
            }),
        ]);
        let denied = manual_rollback(&paths, &RollbackRequest::new(rp_id.clone(), RollbackMode::BinOnly), &ctrl_rb, |_| {});
        assert!(matches!(denied, ApplyOutcome::AbortedNoChange { .. }));

        // BinAndData without confirm must be refused.
        let unconfirmed = manual_rollback(&paths, &RollbackRequest::new(rp_id.clone(), RollbackMode::BinAndData), &ctrl_rb, |_| {});
        assert!(matches!(unconfirmed, ApplyOutcome::AbortedNoChange { .. }));

        // Confirmed BinAndData succeeds and creates a `pre-rollback` snapshot.
        let mut rb_req = RollbackRequest::new(rp_id, RollbackMode::BinAndData);
        rb_req.confirm_data_loss = true;
        rb_req.verify_retries = 1;
        rb_req.verify_retry_delay_ms = 0;
        let ok = manual_rollback(&paths, &rb_req, &ctrl_rb, |_| {});
        assert!(matches!(ok, ApplyOutcome::Verified { .. }));
        assert_eq!(read_sqlite_user_version(&paths.st_home.join("kernel.db")), Some(12));
        let rps = list_restore_points(&paths.upgrades_dir, Some(OLD_BID));
        assert!(rps.iter().any(|r| r.trigger == "pre-rollback"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn channel_transition_and_path_traversal_guards() {
        let feed = ChannelFeed {
            manifest_version: 1,
            channel: Channel::Stable,
            version: "0.6.237".into(),
            build_id: NEW_BID.into(),
            published_at: "2026-12-20T00:00:00Z".into(),
            min_schema_version: 12,
            target_schema_version: 12,
            release_notes: Default::default(),
            artifacts: Default::default(),
        };
        let d = evaluate_channel_transition(Channel::Stable, "0.6.237", Some(OLD_BID), 12, &feed);
        assert_eq!(d.kind, TransitionKind::SameVersionRebuild);
        assert!(d.allowed);

        let down = ChannelFeed { version: "0.6.236".into(), target_schema_version: 11, ..feed };
        let dd = evaluate_channel_transition(Channel::Beta, "0.6.237", Some(OLD_BID), 12, &down);
        assert_eq!(dd.kind, TransitionKind::ControlledDowngrade);
        assert!(!dd.allowed);
        assert!(dd.requires_data_rollback);

        let (root, paths, _) = setup_sandbox("traversal");
        assert!(safe_join_under(&paths.upgrades_dir, Path::new("../etc/passwd")).is_err());
        assert!(safe_join_under(&paths.upgrades_dir, Path::new("/etc/passwd")).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parse_kernel_version_output_handles_valid_and_malformed() {
        let valid = format!("st-kernel 0.6.238-beta.4 (build {NEW_BID})\n");
        let (ver, bid) = parse_kernel_version_output(&valid).unwrap();
        assert_eq!(ver, "0.6.238-beta.4");
        assert_eq!(bid.as_deref(), Some(NEW_BID));

        let no_bid = "st-kernel 0.6.238\n";
        let (ver2, bid2) = parse_kernel_version_output(no_bid).unwrap();
        assert_eq!(ver2, "0.6.238");
        assert!(bid2.is_none());

        assert!(parse_kernel_version_output("garbage output").is_none());
        let bad_bid = "st-kernel 0.6.238 (build not-a-hex)\n";
        let (ver3, bid3) = parse_kernel_version_output(bad_bid).unwrap();
        assert_eq!(ver3, "0.6.238");
        assert!(bid3.is_none());
    }
}
