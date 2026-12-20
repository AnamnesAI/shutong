//! Atomic upgrade and dual-rollback state machine (preflight -> quiesce -> snapshot -> swap -> verify).

use crate::lock::{acquire_lock, inspect_lock, is_pid_alive, LockStatus};
use crate::manifest::{
    compare_semver, read_restore_point, write_restore_point, AuditEntry, BundleManifest, Channel,
    RestorePoint, RestorePointState, SnapshotMode, TargetMeta,
};
use crate::snapshot::{
    check_disk_gate, create_restore_point, detect_cow_supported, disk_free_bytes, file_size_or_zero,
    inspect_db_rollback_state, prune_restore_points, read_sqlite_user_version, restore_bins,
    restore_data, stage_and_swap_bins, try_checkpoint_sqlite_wal, verify_restore_point,
};
use crate::{
    format_restore_point_id, is_safe_id, is_valid_build_id, now_rfc3339, now_ts_slug, now_unix,
    safe_join_under, UpgradePaths, BIN_NAMES, DEFAULT_LOCK_TTL_SECS, DEFAULT_RETENTION_KEEP,
    DEFAULT_STOP_TIMEOUT_SECS,
};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeProbe {
    pub version: Option<String>,
    pub build_id: Option<String>,
    pub api_version: Option<i64>,
    pub kernel_schema_version: Option<i32>,
    #[serde(default)]
    pub db_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable_path: Option<PathBuf>,
}

pub trait ServiceController {
    fn stop_service(&self, timeout_secs: u64) -> Result<(), String>;
    fn start_service(&self) -> Result<(), String>;
    fn probe_runtime(&self) -> Option<RuntimeProbe>;
    fn verify_binary(&self, path: &Path) -> Result<(), String>;
    fn resign_binary(&self, path: &Path) -> Result<(), String>;
    fn service_preflight_check(&self) -> Result<(), String> {
        Ok(())
    }
    fn running_executable_path(&self) -> Option<PathBuf> {
        None
    }
    fn requires_exe_path_check(&self) -> bool {
        false
    }
}

fn parse_http_status_and_body(raw: &str) -> Option<(u16, &str)> {
    let (head, body) = raw.split_once("\r\n\r\n")?;
    let status_line = head.lines().next()?;
    let mut parts = status_line.split_whitespace();
    let proto = parts.next()?;
    if !proto.starts_with("HTTP/1.") {
        return None;
    }
    let code: u16 = parts.next()?.parse().ok()?;
    Some((code, body))
}

fn http_get_local(addr: SocketAddr, path: &str, token: Option<&str>) -> Option<(u16, String)> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let auth_header = match token {
        Some(t) if !t.is_empty() && !t.contains(['\r', '\n']) => {
            format!("x-shutong-key: {t}\r\n")
        }
        _ => String::new(),
    };
    let req = format!(
        "GET {path} HTTP/1.0\r\nHost: {addr}\r\n{auth_header}Connection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).ok()?;
    let mut resp = String::new();
    stream.take(64 * 1024).read_to_string(&mut resp).ok()?;
    let (code, body) = parse_http_status_and_body(&resp)?;
    Some((code, body.trim().to_string()))
}

fn read_local_cli_token_with(
    st_home: &Path,
    home: Option<&std::ffi::OsStr>,
    cwd: &Path,
    temp_root: &Path,
) -> Option<String> {
    for name in ["cli_token", ".cli_token.mirror", ".cli_token"] {
        let p = st_home.join(name);
        if let Ok(text) = fs::read_to_string(p) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    let classification = shutong_home::classify_st_home_default_with(
        st_home.to_str(),
        cwd,
        temp_root,
        |p| fs::canonicalize(p),
    );
    if let Some(mirror) =
        shutong_home::cli_token_mirror_path(st_home.to_str(), classification, home)
    {
        if let Ok(text) = fs::read_to_string(mirror) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    if let Ok(text) = fs::read_to_string(st_home.join("auth.json")) {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) {
            if let Some(tok) = val
                .get("cli_token")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.starts_with("kc:"))
            {
                return Some(tok.to_string());
            }
        }
    }
    None
}

fn read_local_cli_token(st_home: &Path) -> Option<String> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let temp_root = std::env::temp_dir();
    read_local_cli_token_with(st_home, home.as_deref(), &cwd, &temp_root)
}

/// Shared hardened HTTP/1.0 runtime + DB availability probe used by CLI and Tauri controllers.
pub fn probe_local_http_runtime(
    runtime_addr: &str,
    st_home: &Path,
    kernel_db: &Path,
    memory_db: &Path,
) -> Option<RuntimeProbe> {
    let addr: SocketAddr = runtime_addr.parse().ok()?;
    let (code, body) = http_get_local(addr, "/api/runtime", None)?;
    if code != 200 {
        return None;
    }
    let val: serde_json::Value = serde_json::from_str(&body).ok()?;
    let mut db_error = val
        .get("db_error")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string);

    if db_error.is_none() {
        match http_get_local(addr, "/api/auth/status", None) {
            Some((200, auth_body)) => {
                if serde_json::from_str::<serde_json::Value>(&auth_body)
                    .ok()
                    .and_then(|v| v.as_object().cloned())
                    .is_none()
                {
                    db_error = Some("Invalid JSON returned by /api/auth/status".to_string());
                }
            }
            Some((st, _)) => {
                db_error = Some(format!("Auth/DB readiness probe returned HTTP {st}"));
            }
            None => {
                db_error = Some("Auth/DB readiness probe (/api/auth/status) failed".to_string());
            }
        }
    }

    if db_error.is_none() && addr.ip().is_loopback() {
        if let Some(token) = read_local_cli_token(st_home) {
            match http_get_local(addr, "/api/stats", Some(&token)) {
                Some((200, stats_body)) => {
                    match serde_json::from_str::<serde_json::Value>(&stats_body)
                        .ok()
                        .and_then(|v| v.as_object().cloned())
                    {
                        None => {
                            db_error =
                                Some("Invalid JSON returned by /api/stats".to_string());
                        }
                        Some(obj) => {
                            if let Some(err) = obj.get("error").and_then(|v| v.as_str()) {
                                if !err.trim().is_empty() {
                                    db_error = Some(err.to_string());
                                }
                            }
                        }
                    }
                }
                Some((st, _)) => {
                    db_error = Some(format!("Database probe /api/stats returned HTTP {st}"));
                }
                None => {
                    db_error =
                        Some("Database probe /api/stats failed or timed out".to_string());
                }
            }
        }
    }

    for db in [kernel_db, memory_db] {
        if db_error.is_none() && db.is_file() && read_sqlite_user_version(db).is_none() {
            db_error = Some(format!(
                "Database header unreadable or corrupt: {}",
                db.display()
            ));
        }
    }

    Some(RuntimeProbe {
        version: val.get("version").and_then(|v| v.as_str()).map(str::to_string),
        build_id: val.get("build_id").and_then(|v| v.as_str()).map(str::to_string),
        api_version: val.get("api_version").and_then(|v| v.as_i64()),
        kernel_schema_version: val
            .get("kernel_schema_version")
            .and_then(|v| v.as_i64())
            .map(|v| v as i32),
        db_error,
        executable_path: None,
    })
}

fn parse_base_url_addr(base_url: &str) -> Option<String> {
    let trimmed = base_url.trim();
    let (default_port, rest) = if let Some(r) = trimmed.strip_prefix("http://") {
        (80u16, r)
    } else if let Some(r) = trimmed.strip_prefix("https://") {
        (443u16, r)
    } else {
        return None;
    };
    let authority = rest.split(['/', '?', '#']).next()?.trim();
    if authority.is_empty() {
        return None;
    }
    let (host, port) = if authority.starts_with('[') {
        let end = authority.find(']')?;
        let h = &authority[..=end];
        let p = authority[end + 1..]
            .strip_prefix(':')
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(default_port);
        (h, p)
    } else if let Some((h, p_str)) = authority.rsplit_once(':') {
        let p = p_str.parse::<u16>().ok()?;
        (h, p)
    } else {
        (authority, default_port)
    };
    let normalized_host = if host.eq_ignore_ascii_case("localhost") {
        "127.0.0.1"
    } else {
        host
    };
    Some(format!("{normalized_host}:{port}"))
}

/// Default macOS controller using `/bin/launchctl` and a hardened raw HTTP/1.0 probe.
pub struct MacOsLaunchdController {
    pub label: String,
    pub plist_path: PathBuf,
    pub runtime_addr: String,
    pub st_home: PathBuf,
    pub kernel_db: PathBuf,
    pub memory_db: PathBuf,
}

impl MacOsLaunchdController {
    pub fn from_env() -> Self {
        Self::from_env_with_base(None)
    }

    pub fn from_env_with_base(base_url: Option<&str>) -> Self {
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
            .unwrap_or_else(|_| PathBuf::from(&home).join("Library").join("LaunchAgents").join("shutong.kernel.plist"));
        let runtime_addr = base_url
            .and_then(parse_base_url_addr)
            .or_else(|| {
                std::env::var("ST_CLI_BASE")
                    .ok()
                    .and_then(|u| parse_base_url_addr(&u))
            })
            .unwrap_or_else(|| {
                let port = std::env::var("ST_KERNEL_PORT").unwrap_or_else(|_| "8431".to_string());
                format!("127.0.0.1:{port}")
            });
        let paths = UpgradePaths::from_env();
        Self {
            label,
            plist_path,
            runtime_addr,
            st_home: paths.st_home,
            kernel_db: paths.kernel_db,
            memory_db: paths.memory_db,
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
        std::env::var("ST_DEPLOY_LAUNCHCTL").unwrap_or_else(|_| "/bin/launchctl".to_string())
    }

    fn print_service(&self) -> Result<Option<String>, String> {
        let bin = self.launchctl_bin();
        let out = Command::new(&bin)
            .args(["print", &self.label])
            .output()
            .map_err(|e| format!("Failed to invoke {bin} print {}: {e}", self.label))?;
        if out.status.success() {
            Ok(Some(String::from_utf8_lossy(&out.stdout).into_owned()))
        } else {
            Ok(None)
        }
    }

    fn is_loaded(&self) -> Result<bool, String> {
        Ok(self.print_service()?.is_some())
    }

    fn service_pid(&self) -> Result<Option<u32>, String> {
        let Some(stdout) = self.print_service()? else {
            return Ok(None);
        };
        for line in stdout.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("pid = ") {
                let pid_str = rest.split_whitespace().next().unwrap_or("");
                if let Ok(pid) = pid_str.parse::<u32>() {
                    return Ok(Some(pid));
                }
            }
        }
        Ok(None)
    }
}

impl ServiceController for MacOsLaunchdController {
    fn service_preflight_check(&self) -> Result<(), String> {
        let explicit_mock = std::env::var_os("ST_DEPLOY_LAUNCHCTL").is_some();
        if !cfg!(target_os = "macos") && !explicit_mock {
            return Err(
                "Automated service management is only supported on macOS launchd in Phase 1"
                    .to_string(),
            );
        }
        if !self.plist_path.is_file() {
            return Err(format!(
                "LaunchAgent plist not found: {}",
                self.plist_path.display()
            ));
        }
        let _ = self.is_loaded()?;
        Ok(())
    }

    fn stop_service(&self, timeout_secs: u64) -> Result<(), String> {
        let pre_pid = self.service_pid()?;
        let loaded = self.is_loaded()?;
        let bin = self.launchctl_bin();
        if loaded {
            let out = Command::new(&bin)
                .args(["bootout", &self.label])
                .output()
                .map_err(|e| format!("Failed to invoke {bin} bootout {}: {e}", self.label))?;
            if !out.status.success() && self.is_loaded()? {
                return Err(format!(
                    "launchctl bootout failed for {}: {}",
                    self.label,
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
        }
        let deadline = Instant::now() + Duration::from_secs(timeout_secs);
        loop {
            let still_loaded = self.is_loaded()?;
            let pid_alive = pre_pid.map(is_pid_alive).unwrap_or(false);
            let port_up = self.probe_runtime().is_some();
            if !still_loaded && !pid_alive && !port_up {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "Service '{}' did not fully stop within {}s (loaded={still_loaded}, old_pid_alive={pid_alive}, runtime_reachable={port_up})",
                    self.label, timeout_secs
                ));
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    fn start_service(&self) -> Result<(), String> {
        if !self.plist_path.is_file() {
            return Err(format!(
                "LaunchAgent plist not found: {}",
                self.plist_path.display()
            ));
        }
        let bin = self.launchctl_bin();
        let status = Command::new(&bin)
            .args(["bootstrap", &self.gui_domain()])
            .arg(&self.plist_path)
            .output()
            .map_err(|e| format!("Failed to invoke {bin} bootstrap: {e}"))?;
        if !status.status.success() && !self.is_loaded()? {
            return Err(format!(
                "launchctl bootstrap failed: {}",
                String::from_utf8_lossy(&status.stderr).trim()
            ));
        }
        let kick = Command::new(&bin)
            .args(["kickstart", "-k", &self.label])
            .output()
            .map_err(|e| format!("Failed to invoke {bin} kickstart: {e}"))?;
        if !kick.status.success() {
            return Err(format!(
                "launchctl kickstart failed: {}",
                String::from_utf8_lossy(&kick.stderr).trim()
            ));
        }
        Ok(())
    }

    fn probe_runtime(&self) -> Option<RuntimeProbe> {
        let mut probe = probe_local_http_runtime(
            &self.runtime_addr,
            &self.st_home,
            &self.kernel_db,
            &self.memory_db,
        )?;
        probe.executable_path = self.running_executable_path();
        Some(probe)
    }

    fn running_executable_path(&self) -> Option<PathBuf> {
        let pid = self.service_pid().ok().flatten()?;
        let out = Command::new("/bin/ps")
            .args(["-p", &pid.to_string(), "-o", "comm="])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let comm = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if comm.is_empty() {
            return None;
        }
        let path = PathBuf::from(comm);
        Some(fs::canonicalize(&path).unwrap_or(path))
    }

    fn requires_exe_path_check(&self) -> bool {
        cfg!(target_os = "macos")
            && std::env::var_os("ST_DEPLOY_LAUNCHCTL").is_none()
            && std::env::var("ST_DEPLOY_SKIP_PROC_CHECK").as_deref() != Ok("1")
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

fn exe_path_matches(actual: Option<&Path>, expected: &Path) -> bool {
    let Some(act) = actual else {
        return false;
    };
    let act_real = fs::canonicalize(act).unwrap_or_else(|_| act.to_path_buf());
    let exp_real = fs::canonicalize(expected).unwrap_or_else(|_| expected.to_path_buf());
    act_real == exp_real
}

fn verify_probe_health(
    probe: &RuntimeProbe,
    expected_version: Option<&str>,
    expected_build_id: Option<&str>,
    expected_exe: &Path,
    require_exe_check: bool,
) -> Result<(), String> {
    if probe.api_version != Some(1) {
        return Err(format!(
            "Unexpected runtime api_version: {:?} (expected Some(1))",
            probe.api_version
        ));
    }
    if let Some(ref db_err) = probe.db_error {
        return Err(format!("Database error reported: {db_err}"));
    }
    if let Some(exp_ver) = expected_version.filter(|v| !v.is_empty() && *v != "unknown") {
        if probe.version.as_deref() != Some(exp_ver) {
            return Err(format!(
                "Runtime version mismatch: expected {exp_ver}, got {:?}",
                probe.version
            ));
        }
    }
    if let Some(exp_bid) = expected_build_id {
        if probe.build_id.as_deref() != Some(exp_bid) {
            return Err(format!(
                "Runtime build_id mismatch: expected {exp_bid}, got {:?}",
                probe.build_id
            ));
        }
    }
    if (require_exe_check || probe.executable_path.is_some())
        && !exe_path_matches(probe.executable_path.as_deref(), expected_exe)
    {
        return Err(format!(
            "Running kernel executable path mismatch: expected {}, got {:?}",
            expected_exe.display(),
            probe.executable_path
        ));
    }
    Ok(())
}

/// Probe ONLY a verified candidate `st-kernel --version` inside an isolated empty temp home
/// with a strict 3s timeout, disabled listener port, and stripped `ST_KERNEL_DB`.
fn probe_candidate_kernel(kernel_bin: &Path) -> Option<(String, Option<String>)> {
    if !kernel_bin.is_file() {
        return None;
    }
    let tmp = std::env::temp_dir().join(format!(
        "st-upgrade-probe-{}-{}",
        std::process::id(),
        now_unix()
    ));
    let tmp_home = tmp.join("home");
    let tmp_st = tmp.join("st_home");
    fs::create_dir_all(&tmp_home).ok()?;
    fs::create_dir_all(&tmp_st).ok()?;
    let mut child = match Command::new(kernel_bin)
        .arg("--version")
        .current_dir(&tmp)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env_remove("ST_KERNEL_DB")
        .env_remove("ST_KERNEL_PORT")
        .env_remove("ST_CLI_BASE")
        .env_remove("ST_CLIENT_CONFIG")
        .env("HOME", &tmp_home)
        .env("ST_HOME", &tmp_st)
        .env("ST_KERNEL_DB", tmp_st.join("kernel.db"))
        .env("ST_KERNEL_PORT", "0")
        .env("ST_VAULT", "0")
        .env("ST_AUTH_MIRROR", "0")
        .spawn()
    {
        Ok(c) => c,
        Err(_) => {
            let _ = fs::remove_dir_all(&tmp);
            return None;
        }
    };
    let deadline = Instant::now() + Duration::from_secs(3);
    let exited_ok = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break false;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
        }
    };
    let mut stdout = String::new();
    if exited_ok {
        if let Some(out_pipe) = child.stdout.take() {
            let _ = out_pipe.take(16 * 1024).read_to_string(&mut stdout);
        }
    }
    let _ = fs::remove_dir_all(&tmp);
    if !exited_ok {
        return None;
    }
    parse_kernel_version_output(&stdout)
}

/// Zero-side-effect preflight check covering service controller, binaries, signatures,
/// disk gate, lock, schema, and downgrade. Never executes unverified candidate binaries.
pub fn preflight(
    paths: &UpgradePaths,
    req: &ApplyRequest,
    controller: &dyn ServiceController,
    free_bytes_override: Option<u64>,
    cow_override: Option<bool>,
) -> PreflightReport {
    let mut checks = Vec::new();
    let (current_version, current_build_id, _) = detect_current_identity(paths, controller);
    let kdb_exists = paths.kernel_db.is_file();
    let kdb_schema_opt = read_sqlite_user_version(&paths.kernel_db);
    let current_schema = kdb_schema_opt.unwrap_or(0);

    // 0. Data-path ambiguity guard (never proceed when multiple candidate DBs exist).
    if let Some(ref amb) = paths.ambiguity {
        checks.push(CheckItem {
            key: "data_paths".to_string(),
            severity: CheckSeverity::Error,
            message: amb.clone(),
        });
    }

    // 0b. Service manager readiness
    match controller.service_preflight_check() {
        Ok(()) => checks.push(CheckItem {
            key: "service_manager".to_string(),
            severity: CheckSeverity::Ok,
            message: "Service controller ready".to_string(),
        }),
        Err(e) => checks.push(CheckItem {
            key: "service_manager".to_string(),
            severity: CheckSeverity::Error,
            message: e,
        }),
    }

    // 1. Source binaries, path containment, manifest digests, and signatures FIRST
    let src_manifest = BundleManifest::read(&req.from_dir);
    let mut verified_kernel_path: Option<PathBuf> = None;
    let mut source_verified = false;
    if !req.from_dir.is_dir() {
        checks.push(CheckItem {
            key: "source_dir".to_string(),
            severity: CheckSeverity::Error,
            message: format!("Source directory not found: {}", req.from_dir.display()),
        });
    } else {
        let mut all_ok = true;
        for name in BIN_NAMES {
            let p = match safe_join_under(&req.from_dir, Path::new(name)) {
                Ok(joined) => joined,
                Err(e) => {
                    all_ok = false;
                    checks.push(CheckItem {
                        key: format!("bin_{name}"),
                        severity: CheckSeverity::Error,
                        message: format!("Unsafe binary path for {name}: {e}"),
                    });
                    continue;
                }
            };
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
            } else if name == "st-kernel" {
                verified_kernel_path = Some(p);
            }
        }
        if all_ok {
            if let Some(ref mf) = src_manifest {
                if let Err(e) = mf.verify_dir(&req.from_dir) {
                    all_ok = false;
                    checks.push(CheckItem {
                        key: "source_manifest".to_string(),
                        severity: CheckSeverity::Error,
                        message: format!("Source bundle manifest verification failed: {e}"),
                    });
                }
            }
        }
        if all_ok {
            source_verified = true;
            checks.push(CheckItem {
                key: "source_bins".to_string(),
                severity: CheckSeverity::Ok,
                message: "All three binaries present and verified".to_string(),
            });
        }
    }

    let mut target_version = req
        .target_version
        .clone()
        .or_else(|| src_manifest.as_ref().map(|m| m.version.clone()));
    let mut target_build_id = req
        .target_build_id
        .clone()
        .or_else(|| src_manifest.as_ref().and_then(|m| m.build_id.clone()));
    // Only probe the candidate kernel binary AFTER safe_join_under + verify_binary succeeded.
    if source_verified && (target_version.is_none() || target_build_id.is_none()) {
        if let Some(ref kbin) = verified_kernel_path {
            if let Some((pv, pbid)) = probe_candidate_kernel(kbin) {
                if target_version.is_none() {
                    target_version = Some(pv);
                }
                if target_build_id.is_none() {
                    target_build_id = pbid;
                }
            }
        }
    }
    let target_schema = req.target_schema_version.unwrap_or(current_schema);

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

    // 3. Disk gate (strictly read-only CoW check)
    let cow = cow_override.unwrap_or_else(|| detect_cow_supported(&paths.upgrades_dir));
    let free = free_bytes_override
        .unwrap_or_else(|| disk_free_bytes(&paths.st_home).unwrap_or(0));
    let kdb_size = file_size_or_zero(&paths.kernel_db);
    let mdb_size = file_size_or_zero(&paths.memory_db);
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
    if kdb_exists && kdb_schema_opt.is_none() {
        checks.push(CheckItem {
            key: "schema".to_string(),
            severity: CheckSeverity::Error,
            message: format!(
                "Cannot read SQLite user_version from {}",
                paths.kernel_db.display()
            ),
        });
    } else if target_schema < current_schema && !req.allow_downgrade {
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
        match acquire_lock(&paths.lock_dir, "apply", &rp_id, req.lock_ttl_secs, true) {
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
        let swap_rb_failed = e.starts_with("SWAP_ROLLBACK_FAILED:");
        let restart_res = if swap_rb_failed {
            Err("skipped restart because binary swap rollback failed".to_string())
        } else {
            controller.start_service()
        };
        let rp_id_out = created_rp.as_ref().map(|(_, r)| r.id.clone());
        let needs_intervention = swap_rb_failed || restart_res.is_err();
        if let Some((ref dir, ref mut rp)) = created_rp {
            rp.state = if needs_intervention {
                RestorePointState::NeedsIntervention
            } else {
                RestorePointState::RolledBack
            };
            rp.audit.push(AuditEntry {
                step: "swap".to_string(),
                at: now_rfc3339(),
                ok: false,
                detail: Some(e.clone()),
            });
            let _ = write_restore_point(dir, rp);
        }
        lock_guard.release();
        if needs_intervention {
            let reason = match restart_res {
                Err(re) => format!("Binary swap failed ({e}); service restart failed ({re})"),
                Ok(()) => format!("Binary swap and rollback failed: {e}"),
            };
            return ApplyOutcome::NeedsIntervention {
                restore_point_id: rp_id_out,
                reason,
                preserved_failed_files: Vec::new(),
            };
        }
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

    // Step 5: Start & verify new service (strict version, build_id, api_version, DB, exe path)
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
    let expected_kernel_exe = paths.bin_dir.join("st-kernel");
    let mut verify_err: Option<String> = None;
    let mut saw_db_error = false;
    if to_ver == "unknown" {
        verify_err = Some("Target version is unknown; refusing to mark upgrade verified".to_string());
    } else if to_bid.as_deref().filter(|b| is_valid_build_id(b)).is_none() {
        verify_err = Some("Target build_id is missing or invalid; refusing to mark upgrade verified".to_string());
    } else if let Err(e) = controller.start_service() {
        verify_err = Some(format!("Failed to start upgraded service: {e}"));
    } else {
        let expected_to_bid = to_bid.as_deref().unwrap();
        for attempt in 0..req.verify_retries.max(1) {
            if let Some(p) = controller.probe_runtime() {
                if let Some(ref db_err) = p.db_error {
                    saw_db_error = true;
                    verify_err = Some(format!("Database error reported: {db_err}"));
                    break;
                }
                match verify_probe_health(
                    &p,
                    Some(to_ver.as_str()),
                    Some(expected_to_bid),
                    &expected_kernel_exe,
                    controller.requires_exe_path_check(),
                ) {
                    Ok(()) => {
                        verify_err = None;
                        break;
                    }
                    Err(e) => {
                        verify_err = Some(e);
                    }
                }
            } else {
                verify_err = Some("Runtime health endpoint did not respond".to_string());
            }
            if attempt + 1 < req.verify_retries.max(1) && req.verify_retry_delay_ms > 0 {
                std::thread::sleep(Duration::from_millis(req.verify_retry_delay_ms));
            }
        }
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

    // Check kernel.db AND memory.db (including non-empty WAL/journal, corrupt header, missing DB).
    let k_check = inspect_db_rollback_state(
        &paths.kernel_db,
        rp.from.kernel_schema_version,
        rp.data.files.contains_key("kernel.db"),
    );
    let m_check = inspect_db_rollback_state(
        &paths.memory_db,
        rp.from.memory_schema_version,
        rp.data.files.contains_key("memory.db"),
    );
    let mut data_restored = false;
    let mut preserved = Vec::new();
    if saw_db_error || k_check.requires_data_restore || m_check.requires_data_restore {
        let ts = now_ts_slug();
        match restore_data(rp_dir, paths, &ts) {
            Ok(files) => {
                data_restored = true;
                preserved = files.into_iter().map(|p| p.display().to_string()).collect();
            }
            Err(e) => {
                let preserved_err: Vec<String> = e
                    .preserved_failed_files
                    .into_iter()
                    .map(|p| p.display().to_string())
                    .collect();
                rp.state = RestorePointState::NeedsIntervention;
                rp.audit.push(AuditEntry {
                    step: "rollback_data".to_string(),
                    at: now_rfc3339(),
                    ok: false,
                    detail: Some(e.message.clone()),
                });
                let _ = write_restore_point(rp_dir, rp);
                return ApplyOutcome::NeedsIntervention {
                    restore_point_id: Some(rp.id.clone()),
                    reason: format!("Failed to restore cold database snapshot: {}", e.message),
                    preserved_failed_files: preserved_err,
                };
            }
        }
    }

    // Start previous service and strictly verify old build_id, api_version, DB, and exe path.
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

    let expected_kernel_exe = paths.bin_dir.join("st-kernel");
    for attempt in 0..verify_retries.max(1) {
        if let Some(p) = controller.probe_runtime() {
            if verify_probe_health(
                &p,
                Some(from_ver),
                Some(expected_old_bid),
                &expected_kernel_exe,
                controller.requires_exe_path_check(),
            )
            .is_ok()
            {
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

    let target_schema = rp.from.kernel_schema_version;

    if rp
        .from
        .build_id
        .as_deref()
        .filter(|b| is_valid_build_id(b))
        .is_none()
        && !req.force
    {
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
        match acquire_lock(&paths.lock_dir, "rollback", &rp.id, req.lock_ttl_secs, true) {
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

    // Schema & WAL gate (spec section 7): run under lock AFTER stopping service and checkpointing
    // both kernel.db and memory.db so a live WAL-mode kernel does not cause false refusals or TOCTOU.
    if req.mode == RollbackMode::BinOnly {
        let kdb_existed = rp.data.files.contains_key("kernel.db");
        let mdb_existed = rp.data.files.contains_key("memory.db");
        for (label, db_path, baseline, existed_in_snapshot) in [
            (
                "kernel.db",
                &paths.kernel_db,
                rp.from.kernel_schema_version,
                kdb_existed,
            ),
            (
                "memory.db",
                &paths.memory_db,
                rp.from.memory_schema_version,
                mdb_existed,
            ),
        ] {
            if db_path.is_file() {
                if let Err(e) = try_checkpoint_sqlite_wal(db_path) {
                    let _ = controller.start_service();
                    lock_guard.release();
                    return ApplyOutcome::AbortedNoChange {
                        reason: format!(
                            "Cannot roll back binaries only: failed to checkpoint {label} ({e}); use bin_and_data mode"
                        ),
                        restore_point_id: Some(rp.id.clone()),
                    };
                }
            }
            let check = inspect_db_rollback_state(db_path, baseline, existed_in_snapshot);
            if check.requires_data_restore {
                let _ = controller.start_service();
                lock_guard.release();
                let detail = check
                    .reason
                    .unwrap_or_else(|| format!("{label} requires data restoration"));
                return ApplyOutcome::AbortedNoChange {
                    reason: format!(
                        "Cannot roll back binaries only: {detail}; use bin_and_data mode"
                    ),
                    restore_point_id: Some(rp.id.clone()),
                };
            }
        }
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
        match restore_data(&rp_dir, paths, &now_ts_slug()) {
            Ok(files) => {
                data_restored = true;
                preserved = files.into_iter().map(|p| p.display().to_string()).collect();
            }
            Err(e) => {
                let preserved_err: Vec<String> = e
                    .preserved_failed_files
                    .into_iter()
                    .map(|p| p.display().to_string())
                    .collect();
                lock_guard.release();
                return ApplyOutcome::NeedsIntervention {
                    restore_point_id: Some(rp.id.clone()),
                    reason: format!("Data restore failed: {}", e.message),
                    preserved_failed_files: preserved_err,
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

    let exp_bid_opt = rp.from.build_id.as_deref().filter(|b| is_valid_build_id(b));
    if exp_bid_opt.is_none() && !req.force {
        lock_guard.release();
        return ApplyOutcome::NeedsIntervention {
            restore_point_id: Some(rp.id),
            reason: "Cannot confirm restored build_id (missing in restore point)".to_string(),
            preserved_failed_files: preserved,
        };
    }

    let expected_kernel_exe = paths.bin_dir.join("st-kernel");
    let mut last_err = String::from("Restored service did not respond to runtime probe");
    for attempt in 0..req.verify_retries.max(1) {
        if let Some(p) = controller.probe_runtime() {
            match verify_probe_health(
                &p,
                Some(rp.from.version.as_str()),
                exp_bid_opt,
                &expected_kernel_exe,
                controller.requires_exe_path_check(),
            ) {
                Ok(()) => {
                    let verified_bid = exp_bid_opt
                        .map(str::to_string)
                        .or(p.build_id);
                    if let Ok(mut latest_rp) = read_restore_point(&rp_dir) {
                        latest_rp.audit.push(AuditEntry {
                            step: "manual_rollback".to_string(),
                            at: now_rfc3339(),
                            ok: true,
                            detail: Some(format!(
                                "data_restored={data_restored} force={} pre_rollback={}",
                                req.force,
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
                        build_id: verified_bid,
                    };
                }
                Err(e) => {
                    last_err = e;
                }
            }
        }
        if attempt + 1 < req.verify_retries.max(1) && req.verify_retry_delay_ms > 0 {
            std::thread::sleep(Duration::from_millis(req.verify_retry_delay_ms));
        }
    }

    lock_guard.release();
    ApplyOutcome::NeedsIntervention {
        restore_point_id: Some(rp.id),
        reason: format!("Restored service health verification failed: {last_err}"),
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
            executable_path: None,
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
            executable_path: None,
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
                executable_path: None,
            }),
            Some(RuntimeProbe {
                version: Some("0.6.237".into()),
                build_id: Some(OLD_BID.into()),
                api_version: Some(1),
                kernel_schema_version: Some(12),
                db_error: None,
                executable_path: None,
            }),
            Some(RuntimeProbe {
                version: Some("0.6.238".into()),
                build_id: Some(BAD_BID.into()),
                api_version: Some(1),
                kernel_schema_version: Some(12),
                db_error: None,
                executable_path: None,
            }),
            Some(RuntimeProbe {
                version: Some("0.6.237".into()),
                build_id: Some(OLD_BID.into()),
                api_version: Some(1),
                kernel_schema_version: Some(12),
                db_error: None,
                executable_path: None,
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
                executable_path: None,
            }),
            Some(RuntimeProbe {
                version: Some("0.6.237".into()),
                build_id: Some(OLD_BID.into()),
                api_version: Some(1),
                kernel_schema_version: Some(12),
                db_error: None,
                executable_path: None,
            }),
            None, // failed health check after schema moved to v13
            Some(RuntimeProbe {
                version: Some("0.6.237".into()),
                build_id: Some(OLD_BID.into()),
                api_version: Some(1),
                kernel_schema_version: Some(12),
                db_error: None,
                executable_path: None,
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
                executable_path: None,
            }),
            Some(RuntimeProbe {
                version: Some("0.6.237".into()),
                build_id: None,
                api_version: Some(1),
                kernel_schema_version: Some(12),
                db_error: None,
                executable_path: None,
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
                executable_path: None,
            }),
            Some(RuntimeProbe {
                version: Some("0.6.237".into()),
                build_id: Some(OLD_BID.into()),
                api_version: Some(1),
                kernel_schema_version: Some(12),
                db_error: None,
                executable_path: None,
            }),
            Some(RuntimeProbe {
                version: Some("0.6.238".into()),
                build_id: Some(NEW_BID.into()),
                api_version: Some(1),
                kernel_schema_version: Some(12),
                db_error: None,
                executable_path: None,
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
                executable_path: None,
            }),
            Some(RuntimeProbe {
                version: Some("0.6.237".into()),
                build_id: Some(OLD_BID.into()),
                api_version: Some(1),
                kernel_schema_version: Some(12),
                db_error: None,
                executable_path: None,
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

    #[cfg(unix)]
    #[test]
    fn preflight_never_executes_unverified_candidate_kernel() {
        use std::os::unix::fs::PermissionsExt;
        let (root, paths, src_dir) = setup_sandbox("no-exec-unverified");
        let _ = fs::remove_file(src_dir.join(crate::BUNDLE_MANIFEST_FILE));
        let sentinel = root.join("UNVERIFIED_EXEC");
        let script = format!(
            "#!/bin/sh\necho pwned > \"{}\"\necho 'st-kernel 0.6.238 (build {})'\n",
            sentinel.display(),
            NEW_BID
        );
        let kpath = src_dir.join("st-kernel");
        fs::write(&kpath, script).unwrap();
        let mut perm = fs::metadata(&kpath).unwrap().permissions();
        perm.set_mode(0o755);
        fs::set_permissions(&kpath, perm).unwrap();

        let ctrl = MockCtrl::new(vec![]);
        *ctrl.verify_fail_bin.borrow_mut() = Some("st-kernel".to_string());
        let rep = preflight(&paths, &ApplyRequest::new(src_dir), &ctrl, Some(20 * GIB), Some(true));
        assert!(!rep.ok);
        assert!(
            !sentinel.exists(),
            "preflight must NEVER execute a candidate binary that failed verify_binary"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn manual_rollback_force_still_requires_healthy_runtime_probe() {
        let (root, paths, src_dir) = setup_sandbox("force-rb-health");
        BundleManifest::from_dir(&paths.bin_dir, "0.6.237", None)
            .unwrap()
            .unwrap()
            .write(&paths.bin_dir)
            .unwrap();
        let rp = create_restore_point(
            &paths,
            "rp-no-bid",
            "upgrade",
            Channel::Stable,
            "0.6.237",
            None,
            None,
            TargetMeta {
                version: "0.6.238".to_string(),
                build_id: Some(NEW_BID.to_string()),
                target_schema_version: 12,
            },
            Vec::new(),
        )
        .unwrap();
        let _ = src_dir;

        // Unreachable runtime -> even with force=true, must NOT return Verified!
        let ctrl_dead = MockCtrl::new(vec![None, None]);
        let mut req = RollbackRequest::new(rp.id.clone(), RollbackMode::BinOnly);
        req.force = true;
        req.verify_retries = 1;
        req.verify_retry_delay_ms = 0;
        let out = manual_rollback(&paths, &req, &ctrl_dead, |_| {});
        assert!(matches!(out, ApplyOutcome::NeedsIntervention { .. }));

        // Bad api_version -> must NOT return Verified!
        let ctrl_bad_api = MockCtrl::new(vec![
            None,
            Some(RuntimeProbe {
                version: Some("0.6.237".into()),
                build_id: None,
                api_version: Some(2),
                kernel_schema_version: Some(12),
                db_error: None,
                executable_path: None,
            }),
        ]);
        let out2 = manual_rollback(&paths, &req, &ctrl_bad_api, |_| {});
        assert!(matches!(out2, ApplyOutcome::NeedsIntervention { .. }));

        // Healthy api_version=1, version match, no db_error -> Verified.
        let ctrl_ok = MockCtrl::new(vec![
            None,
            Some(RuntimeProbe {
                version: Some("0.6.237".into()),
                build_id: None,
                api_version: Some(1),
                kernel_schema_version: Some(12),
                db_error: None,
                executable_path: None,
            }),
        ]);
        let out3 = manual_rollback(&paths, &req, &ctrl_ok, |_| {});
        assert!(matches!(out3, ApplyOutcome::Verified { .. }));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn memory_schema_advance_triggers_dual_rollback_and_blocks_bin_only() {
        let (root, paths, src_dir) = setup_sandbox("mem-schema-rb");
        let ctrl = MockCtrl::new(vec![
            Some(RuntimeProbe {
                version: Some("0.6.237".into()),
                build_id: Some(OLD_BID.into()),
                api_version: Some(1),
                kernel_schema_version: Some(12),
                db_error: None,
                executable_path: None,
            }),
            Some(RuntimeProbe {
                version: Some("0.6.237".into()),
                build_id: Some(OLD_BID.into()),
                api_version: Some(1),
                kernel_schema_version: Some(12),
                db_error: None,
                executable_path: None,
            }),
            Some(RuntimeProbe {
                version: Some("0.6.238".into()),
                build_id: Some(NEW_BID.into()),
                api_version: Some(2), // forces rollback
                kernel_schema_version: Some(12),
                db_error: None,
                executable_path: None,
            }),
            Some(RuntimeProbe {
                version: Some("0.6.237".into()),
                build_id: Some(OLD_BID.into()),
                api_version: Some(1),
                kernel_schema_version: Some(12),
                db_error: None,
                executable_path: None,
            }),
        ]);
        *ctrl.advance_schema_on_start.borrow_mut() = Some((paths.memory_db.clone(), 2));
        let mut req = ApplyRequest::new(src_dir);
        req.verify_retries = 1;
        req.verify_retry_delay_ms = 0;
        let out = apply_upgrade(&paths, &req, &ctrl, Some(20 * GIB), Some(true), |_| {});
        match out {
            ApplyOutcome::RolledBack {
                data_restored,
                preserved_failed_files,
                ..
            } => {
                assert!(data_restored, "memory.db schema advance must trigger dual rollback");
                assert!(preserved_failed_files.iter().any(|p| p.contains("memory.db.failed-")));
            }
            other => panic!("expected RolledBack, got {other:?}"),
        }
        assert_eq!(read_sqlite_user_version(&paths.memory_db), Some(0));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn http_status_and_base_url_parsers_are_strict() {
        let (code, body) = parse_http_status_and_body("HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n{\"api_version\":1}").unwrap();
        assert_eq!(code, 200);
        assert_eq!(body, "{\"api_version\":1}");
        let (c500, _) = parse_http_status_and_body("HTTP/1.1 500 Internal Server Error\r\n\r\nerr").unwrap();
        assert_eq!(c500, 500);
        assert!(parse_http_status_and_body("GARBAGE\r\n\r\n{}").is_none());
        assert_eq!(parse_base_url_addr("http://localhost:8490/api"), Some("127.0.0.1:8490".to_string()));
        assert_eq!(parse_base_url_addr("http://127.0.0.1:9000"), Some("127.0.0.1:9000".to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn manual_rollback_bin_only_checkpoints_wal_after_stop_and_succeeds() {
        let sqlite3 = if Path::new("/usr/bin/sqlite3").is_file() {
            "/usr/bin/sqlite3"
        } else {
            "sqlite3"
        };
        if Command::new(sqlite3).arg("--version").output().is_err() {
            return;
        }
        let (root, paths, src_dir) = setup_sandbox("manual-rb-wal-ok");
        // Replace kernel.db with a real WAL-mode SQLite DB at user_version=12.
        let _ = fs::remove_file(&paths.kernel_db);
        let init = Command::new(sqlite3)
            .arg(&paths.kernel_db)
            .arg("PRAGMA journal_mode=WAL; PRAGMA user_version=12; CREATE TABLE t(x INT); INSERT INTO t VALUES(1);")
            .output()
            .unwrap();
        assert!(init.status.success(), "sqlite3 init failed: {}", String::from_utf8_lossy(&init.stderr));

        let ctrl_up = MockCtrl::new(vec![
            Some(RuntimeProbe {
                version: Some("0.6.237".into()),
                build_id: Some(OLD_BID.into()),
                api_version: Some(1),
                kernel_schema_version: Some(12),
                db_error: None,
                executable_path: None,
            }),
            Some(RuntimeProbe {
                version: Some("0.6.237".into()),
                build_id: Some(OLD_BID.into()),
                api_version: Some(1),
                kernel_schema_version: Some(12),
                db_error: None,
                executable_path: None,
            }),
            Some(RuntimeProbe {
                version: Some("0.6.238".into()),
                build_id: Some(NEW_BID.into()),
                api_version: Some(1),
                kernel_schema_version: Some(12),
                db_error: None,
                executable_path: None,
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

        // Leave an uncheckpointed write in kernel.db-wal using an active reader connection.
        let mut reader = Command::new(sqlite3)
            .arg(&paths.kernel_db)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut r_in = reader.stdin.take().unwrap();
        r_in.write_all(b"BEGIN; SELECT count(*) FROM t;\n").unwrap();
        r_in.flush().unwrap();
        let mut r_out = [0u8; 8];
        let _ = reader.stdout.as_mut().unwrap().read(&mut r_out);
        let write_wal = Command::new(sqlite3)
            .arg(&paths.kernel_db)
            .arg("INSERT INTO t VALUES(2);")
            .output()
            .unwrap();
        assert!(write_wal.status.success());
        let wal_path = crate::db_sidecar_path(&paths.kernel_db, "-wal");
        assert!(wal_path.is_file() && fs::metadata(&wal_path).unwrap().len() > 0);
        // Simulate stopping the kernel before manual_rollback checks the DB.
        r_in.write_all(b"COMMIT;\n.quit\n").unwrap();
        drop(r_in);
        let _ = reader.wait();
        // Recreate a non-empty WAL frame if SQLite auto-checkpointed on reader exit.
        if fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0) == 0 {
            let w2 = Command::new(sqlite3)
                .arg(&paths.kernel_db)
                .arg("PRAGMA wal_autocheckpoint=0; INSERT INTO t VALUES(3);")
                .output()
                .unwrap();
            assert!(w2.status.success());
        }

        let ctrl_rb = MockCtrl::new(vec![
            Some(RuntimeProbe {
                version: Some("0.6.238".into()),
                build_id: Some(NEW_BID.into()),
                api_version: Some(1),
                kernel_schema_version: Some(12),
                db_error: None,
                executable_path: None,
            }),
            Some(RuntimeProbe {
                version: Some("0.6.237".into()),
                build_id: Some(OLD_BID.into()),
                api_version: Some(1),
                kernel_schema_version: Some(12),
                db_error: None,
                executable_path: None,
            }),
        ]);
        let mut rb_req = RollbackRequest::new(rp_id, RollbackMode::BinOnly);
        rb_req.verify_retries = 1;
        rb_req.verify_retry_delay_ms = 0;
        let out = manual_rollback(&paths, &rb_req, &ctrl_rb, |_| {});
        assert!(matches!(out, ApplyOutcome::Verified { .. }), "expected Verified, got {out:?}");
        assert_eq!(ctrl_rb.stop_calls.get(), 1);
        assert_eq!(BundleManifest::read(&paths.bin_dir).unwrap().version, "0.6.237");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn manual_rollback_bin_only_aborts_and_restarts_service_on_schema_mismatch() {
        let (root, paths, src_dir) = setup_sandbox("manual-rb-schema-restart");
        let ctrl_up = MockCtrl::new(vec![
            Some(RuntimeProbe {
                version: Some("0.6.237".into()),
                build_id: Some(OLD_BID.into()),
                api_version: Some(1),
                kernel_schema_version: Some(12),
                db_error: None,
                executable_path: None,
            }),
            Some(RuntimeProbe {
                version: Some("0.6.237".into()),
                build_id: Some(OLD_BID.into()),
                api_version: Some(1),
                kernel_schema_version: Some(12),
                db_error: None,
                executable_path: None,
            }),
            Some(RuntimeProbe {
                version: Some("0.6.238".into()),
                build_id: Some(NEW_BID.into()),
                api_version: Some(1),
                kernel_schema_version: Some(12),
                db_error: None,
                executable_path: None,
            }),
        ]);
        let mut req = ApplyRequest::new(src_dir);
        req.verify_retries = 1;
        req.verify_retry_delay_ms = 0;
        let rp_id = match apply_upgrade(&paths, &req, &ctrl_up, Some(20 * GIB), Some(true), |_| {}) {
            ApplyOutcome::Verified { restore_point_id: Some(id), .. } => id,
            other => panic!("expected Verified, got {other:?}"),
        };

        // Diverged schema (both older and newer) must abort after stop and restart the service.
        for bad_ver in [11, 13] {
            write_sqlite_stub(&paths.kernel_db, bad_ver, b"diverged");
            let ctrl_rb = MockCtrl::new(vec![Some(RuntimeProbe {
                version: Some("0.6.238".into()),
                build_id: Some(NEW_BID.into()),
                api_version: Some(1),
                kernel_schema_version: Some(bad_ver),
                db_error: None,
                executable_path: None,
            })]);
            let out = manual_rollback(
                &paths,
                &RollbackRequest::new(rp_id.clone(), RollbackMode::BinOnly),
                &ctrl_rb,
                |_| {},
            );
            assert!(matches!(out, ApplyOutcome::AbortedNoChange { .. }), "got {out:?}");
            assert_eq!(ctrl_rb.stop_calls.get(), 1);
            assert_eq!(ctrl_rb.start_calls.get(), 1, "service must be restarted after post-stop abort");
            assert_eq!(BundleManifest::read(&paths.bin_dir).unwrap().version, "0.6.238");
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn manual_rollback_bin_and_data_rejects_missing_or_invalid_build_id_without_force() {
        let (root, paths, _src_dir) = setup_sandbox("manual-rb-bad-bid");
        for bad_bid in [None, Some("not-a-hex-build-id".to_string())] {
            let rp_id = if bad_bid.is_none() { "rp-none-bid" } else { "rp-invalid-bid" };
            let rp = create_restore_point(
                &paths,
                rp_id,
                "upgrade",
                Channel::Stable,
                "0.6.237",
                bad_bid,
                None,
                TargetMeta {
                    version: "0.6.238".to_string(),
                    build_id: Some(NEW_BID.to_string()),
                    target_schema_version: 12,
                },
                Vec::new(),
            )
            .unwrap();
            let ctrl = MockCtrl::new(vec![]);
            let mut req = RollbackRequest::new(rp.id, RollbackMode::BinAndData);
            req.confirm_data_loss = true;
            req.force = false;
            let out = manual_rollback(&paths, &req, &ctrl, |_| {});
            assert!(matches!(out, ApplyOutcome::AbortedNoChange { .. }), "got {out:?}");
            assert_eq!(ctrl.stop_calls.get(), 0, "must abort before stopping service");
        }
        let _ = fs::remove_dir_all(&root);
    }

    fn spawn_probe_server(
        stats_response: Option<&'static str>,
    ) -> (String, std::thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let handle = std::thread::spawn(move || {
            for _ in 0..3 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                if first_line.starts_with("GET /api/runtime ") {
                    let body = r#"{"api_version":1,"version":"0.6.238","kernel_schema_version":12}"#;
                    let resp = format!("HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n{body}");
                    let _ = stream.write_all(resp.as_bytes());
                } else if first_line.starts_with("GET /api/auth/status ") {
                    let resp = "HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n{\"initialized\":true}";
                    let _ = stream.write_all(resp.as_bytes());
                } else if first_line.starts_with("GET /api/stats ") {
                    if let Some(raw) = stats_response {
                        let _ = stream.write_all(raw.as_bytes());
                    }
                    // None simulates abrupt EOF / failed probe.
                    break;
                }
            }
        });
        (addr, handle)
    }

    #[test]
    fn probe_local_http_runtime_fails_closed_on_stats_and_memory_db_errors() {
        let (root, paths, _src) = setup_sandbox("probe-fail-closed");
        fs::write(paths.st_home.join("cli_token"), "test-cli-token\n").unwrap();

        let bad_cases = [
            Some("HTTP/1.0 401 Unauthorized\r\n\r\n{\"error\":\"unauthorized\"}"),
            Some("HTTP/1.0 500 Internal Server Error\r\n\r\nerr"),
            Some("HTTP/1.0 200 OK\r\n\r\nnot-json"),
            Some("HTTP/1.0 200 OK\r\n\r\n{\"error\":\"db locked\"}"),
            None,
        ];
        for stats_resp in bad_cases {
            let (addr, handle) = spawn_probe_server(stats_resp);
            let probe = probe_local_http_runtime(
                &addr,
                &paths.st_home,
                &paths.kernel_db,
                &paths.memory_db,
            )
            .expect("runtime endpoint returned 200");
            assert!(
                probe.db_error.is_some(),
                "expected db_error for stats_resp={stats_resp:?}"
            );
            let _ = handle.join();
        }

        // Healthy /api/stats + valid kernel.db and memory.db -> db_error is None.
        let (ok_addr, ok_handle) =
            spawn_probe_server(Some("HTTP/1.0 200 OK\r\n\r\n{\"memories\":1}"));
        let ok_probe = probe_local_http_runtime(
            &ok_addr,
            &paths.st_home,
            &paths.kernel_db,
            &paths.memory_db,
        )
        .unwrap();
        assert!(ok_probe.db_error.is_none(), "unexpected error: {:?}", ok_probe.db_error);
        let _ = ok_handle.join();

        // Corrupt memory.db header -> db_error populated even if /api/stats returns 200.
        fs::write(&paths.memory_db, b"corrupt-memory-db").unwrap();
        let (mem_addr, mem_handle) =
            spawn_probe_server(Some("HTTP/1.0 200 OK\r\n\r\n{\"memories\":1}"));
        let mem_probe = probe_local_http_runtime(
            &mem_addr,
            &paths.st_home,
            &paths.kernel_db,
            &paths.memory_db,
        )
        .unwrap();
        assert!(
            mem_probe
                .db_error
                .as_deref()
                .map(|s| s.contains("memory.db"))
                .unwrap_or(false),
            "expected memory.db header error, got {:?}",
            mem_probe.db_error
        );
        let _ = mem_handle.join();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn read_local_cli_token_checks_home_mirror_and_plaintext_auth_json() {
        let root = std::env::temp_dir().join(format!(
            "st-token-mirror-test-{}-{}",
            std::process::id(),
            now_unix()
        ));
        let _ = fs::remove_dir_all(&root);
        let fake_home = root.join("home");
        fs::create_dir_all(fake_home.join(".shutong")).unwrap();
        fs::write(fake_home.join(".shutong/cli_token"), "mirror-tok-123\n").unwrap();

        // Non-isolated synthetic path resolves to $HOME/.shutong/cli_token.
        let non_isolated = Path::new("/opt/nonexistent-shutong-app-data");
        let tok = read_local_cli_token_with(
            non_isolated,
            Some(fake_home.as_os_str()),
            Path::new("/opt"),
            Path::new("/nonexistent-temp-root"),
        );
        assert_eq!(tok.as_deref(), Some("mirror-tok-123"));

        // Plaintext auth.json fallback works when no token file/mirror exists; kc: is ignored.
        let st_home = root.join("st_home");
        fs::create_dir_all(&st_home).unwrap();
        fs::write(st_home.join("auth.json"), r#"{"cli_token":"kc:shutong-cli"}"#).unwrap();
        assert_eq!(
            read_local_cli_token_with(&st_home, None, &root, &std::env::temp_dir()),
            None
        );
        fs::write(st_home.join("auth.json"), r#"{"cli_token":"plain-tok-456"}"#).unwrap();
        assert_eq!(
            read_local_cli_token_with(&st_home, None, &root, &std::env::temp_dir()).as_deref(),
            Some("plain-tok-456")
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn preflight_blocks_when_data_paths_ambiguity_present() {
        let (root, mut paths, src_dir) = setup_sandbox("preflight-ambiguity");
        paths.ambiguity = Some("Multiple candidate kernel.db files found".to_string());
        let ctrl = MockCtrl::new(vec![]);
        let rep = preflight(
            &paths,
            &ApplyRequest::new(src_dir),
            &ctrl,
            Some(20 * GIB),
            Some(true),
        );
        assert!(!rep.ok);
        assert!(rep
            .checks
            .iter()
            .any(|c| c.key == "data_paths" && c.severity == CheckSeverity::Error));
        let _ = fs::remove_dir_all(&root);
    }
}
