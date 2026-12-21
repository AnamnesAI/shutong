//! Desktop-only Tauri commands wrapping `shutong-upgrade` and local backup scripts.
//!
//! Never compiled or exposed on mobile (Android/iOS) targets.

use serde_json::{json, Value};
use shutong_upgrade::{
    apply_upgrade, check_disk_gate, delete_restore_point, detect_cow_supported, disk_free_bytes,
    evaluate_channel_transition, inspect_lock, list_restore_points, manual_rollback,
    parse_github_releases_feed, preflight, probe_local_http_runtime, read_sqlite_user_version,
    ApplyOutcome, ApplyRequest, BundleManifest, Channel, ChannelConfig, ChannelFeed, LockStatus,
    MacOsLaunchdController, RollbackMode, RollbackRequest, RuntimeProbe, ServiceController,
    UpgradePaths, BIN_NAMES, DEFAULT_GITHUB_RELEASES_API_URL,
};
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::{Duration, Instant};
use tauri::{Emitter, Manager};

const MAX_FEED_BYTES: u64 = 1024 * 1024;
const BACKUP_SKIPPED_EXIT_CODE: i32 = 75;
const MAX_BACKUP_STDERR_BYTES: usize = 4096;

#[derive(Debug, Clone, serde::Serialize)]
pub struct BackupRunSnapshot {
    pub run_id: u64,
    pub running: bool,
    pub kind: Option<String>,
    pub started_at_unix: Option<i64>,
    pub finished_at_unix: Option<i64>,
    pub stage: String,
    pub percent: u8,
    pub latest_line: String,
    pub ok: Option<bool>,
    pub skipped: bool,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
}

impl Default for BackupRunSnapshot {
    fn default() -> Self {
        Self {
            run_id: 0,
            running: false,
            kind: None,
            started_at_unix: None,
            finished_at_unix: None,
            stage: "idle".to_string(),
            percent: 0,
            latest_line: String::new(),
            ok: None,
            skipped: false,
            exit_code: None,
            error: None,
        }
    }
}

#[derive(Clone, Default)]
pub struct BackupTaskState(pub Arc<Mutex<BackupRunSnapshot>>);

impl BackupTaskState {
    pub fn snapshot(&self) -> BackupRunSnapshot {
        self.0
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }
}

fn update_backup_snapshot_from_line(snap: &mut BackupRunSnapshot, line: &str) {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return;
    }
    snap.latest_line = trimmed.to_string();
    if trimmed.contains("skipped_upgrade_lock") {
        snap.stage = "skipped".to_string();
        snap.skipped = true;
    } else if trimmed.contains("kernel 归档做好") {
        snap.stage = "finishing".to_string();
        snap.percent = snap.percent.max(95);
    } else if trimmed.contains("daily 归档做好") {
        snap.stage = "kernel".to_string();
        snap.percent = snap.percent.max(50);
    } else if trimmed.contains("语料") {
        snap.stage = "daily".to_string();
        snap.percent = snap.percent.max(30);
    } else if trimmed.contains("run 开始") {
        snap.stage = "daily".to_string();
        snap.percent = snap.percent.max(15);
    }
}

fn is_backup_error_line(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.contains('⛔') || trimmed.contains("备份失败")
}

fn validate_release_page_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let parsed = tauri::Url::parse(trimmed)
        .map_err(|e| format!("Invalid release URL: {e}"))?;
    if parsed.scheme() != "https" || parsed.host_str() != Some("github.com") {
        return Err("Release URL must be an https://github.com URL.".to_string());
    }
    let path = parsed.path();
    let allowed_prefix = path == "/AnamnesAI/shutong/releases"
        || path.starts_with("/AnamnesAI/shutong/releases/");
    if !allowed_prefix || path.split('/').any(|seg| seg == "..") {
        return Err("Release URL must point to AnamnesAI/shutong releases.".to_string());
    }
    Ok(parsed.to_string())
}

fn validate_updater_manifest_url(
    raw: &str,
    allowed_custom_feed: Option<&str>,
) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("Updater manifest URL is empty or contains invalid characters.".to_string());
    }
    let parsed = tauri::Url::parse(trimmed)
        .map_err(|e| format!("Invalid updater manifest URL: {e}"))?;
    if parsed.scheme() != "https" {
        return Err("Updater manifest URL must use https://.".to_string());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("Updater manifest URL must not contain credentials.".to_string());
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("Updater manifest URL must not contain query or fragment.".to_string());
    }
    let path = parsed.path();
    if path.split('/').any(|seg| seg == "..") {
        return Err("Updater manifest URL must not contain path traversal.".to_string());
    }
    let is_official = parsed.host_str() == Some("github.com")
        && (path.starts_with("/AnamnesAI/shutong/releases/download/")
            || path.starts_with("/AnamnesAI/shutong/releases/latest/download/"))
        && path.ends_with("/latest.json");
    let matches_custom = allowed_custom_feed
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| tauri::Url::parse(s).ok())
        .is_some_and(|u| u.as_str() == parsed.as_str());
    if !is_official && !matches_custom {
        return Err(
            "Updater manifest URL must point to an official AnamnesAI/shutong Release latest.json or the configured custom feed."
                .to_string(),
        );
    }
    Ok(parsed.to_string())
}

#[cfg(any(target_os = "macos", test))]
fn select_macos_app_bin_entries(listing: &str) -> Result<Vec<(String, String)>, String> {
    let mut found: Vec<(String, String)> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for raw_line in listing.lines() {
        let entry = raw_line.trim();
        if entry.is_empty() {
            continue;
        }
        if entry.starts_with('/') || entry.split('/').any(|seg| seg == "..") {
            return Err(format!("Refusing unsafe archive entry path: {entry}"));
        }
        let normalized = entry.strip_prefix("./").unwrap_or(entry);
        let parts: Vec<&str> = normalized.split('/').collect();
        if parts.len() != 4 {
            continue;
        }
        let (app_dir, contents, macos, bin_name) = (parts[0], parts[1], parts[2], parts[3]);
        if !app_dir.ends_with(".app")
            || app_dir.len() <= 4
            || contents != "Contents"
            || macos != "MacOS"
            || !BIN_NAMES.contains(&bin_name)
        {
            continue;
        }
        if !seen.insert(bin_name.to_string()) {
            return Err(format!(
                "Archive contains duplicate entry for binary '{bin_name}'"
            ));
        }
        found.push((entry.to_string(), bin_name.to_string()));
    }
    for name in BIN_NAMES {
        if !seen.contains(name) {
            return Err(format!(
                "Signed desktop update archive is missing Contents/MacOS/{name}"
            ));
        }
    }
    Ok(found)
}

#[cfg(target_os = "macos")]
fn extract_macos_app_bins(archive_bytes: &[u8], stage_dir: &Path) -> Result<PathBuf, String> {
    use std::os::unix::fs::PermissionsExt;

    let extracted_dir = stage_dir.join("extracted");
    let bins_dir = stage_dir.join("bins");
    fs::create_dir_all(&extracted_dir)
        .map_err(|e| format!("Failed to create extraction dir: {e}"))?;
    fs::create_dir_all(&bins_dir)
        .map_err(|e| format!("Failed to create staged bins dir: {e}"))?;

    let archive_path = stage_dir.join("update.app.tar.gz");
    fs::write(&archive_path, archive_bytes)
        .map_err(|e| format!("Failed to write verified update archive: {e}"))?;

    let list_out = Command::new("/usr/bin/tar")
        .args(["-tzf"])
        .arg(&archive_path)
        .output()
        .map_err(|e| format!("Failed to list update archive entries: {e}"))?;
    if !list_out.status.success() {
        return Err(format!(
            "Failed to inspect update archive: {}",
            String::from_utf8_lossy(&list_out.stderr).trim()
        ));
    }
    let listing = String::from_utf8_lossy(&list_out.stdout);
    let selected = select_macos_app_bin_entries(&listing)?;

    let mut tar_cmd = Command::new("/usr/bin/tar");
    tar_cmd.args(["-xzf"]).arg(&archive_path).arg("-C").arg(&extracted_dir).arg("--");
    for (entry, _) in &selected {
        tar_cmd.arg(entry);
    }
    let ext_out = tar_cmd
        .output()
        .map_err(|e| format!("Failed to extract update archive binaries: {e}"))?;
    if !ext_out.status.success() {
        return Err(format!(
            "Failed to extract binaries from update archive: {}",
            String::from_utf8_lossy(&ext_out.stderr).trim()
        ));
    }

    for (entry, bin_name) in selected {
        let rel = entry.strip_prefix("./").unwrap_or(&entry);
        let src = extracted_dir.join(rel);
        let meta = fs::symlink_metadata(&src)
            .map_err(|e| format!("Failed to stat extracted {bin_name}: {e}"))?;
        if !meta.file_type().is_file() {
            return Err(format!(
                "Extracted entry for {bin_name} is not a regular file (symlinks rejected)"
            ));
        }
        let dst = bins_dir.join(&bin_name);
        fs::copy(&src, &dst)
            .map_err(|e| format!("Failed to copy extracted {bin_name}: {e}"))?;
        let mut perms = fs::metadata(&dst)
            .map_err(|e| format!("Failed to read permissions for {bin_name}: {e}"))?
            .permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&dst, perms)
            .map_err(|e| format!("Failed to chmod {bin_name}: {e}"))?;
    }
    Ok(bins_dir)
}

fn emit_updater_progress(
    handle: &tauri::AppHandle,
    run_id: &str,
    state: &str,
    step_index: u8,
    step_total: u8,
    percent: u8,
    message_key: &str,
    started: Instant,
    log_line: String,
) {
    let _ = handle.emit(
        "upgrade://progress",
        json!({
            "run_id": run_id,
            "state": state,
            "step_index": step_index,
            "step_total": step_total,
            "percent": percent.min(100),
            "message_key": message_key,
            "elapsed_ms": started.elapsed().as_millis() as u64,
            "log_line": log_line,
        }),
    );
}

fn append_capped_stderr(buf: &mut String, chunk: &str) {
    buf.push_str(chunk);
    if buf.len() > MAX_BACKUP_STDERR_BYTES {
        let mut drop_at = buf.len() - MAX_BACKUP_STDERR_BYTES;
        while drop_at < buf.len() && !buf.is_char_boundary(drop_at) {
            drop_at += 1;
        }
        buf.drain(..drop_at);
    }
}

fn file_size_or_zero(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn dir_logical_bytes(path: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    let mut total: u64 = 0;
    for entry in entries.flatten() {
        let p = entry.path();
        if let Ok(meta) = fs::symlink_metadata(&p) {
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                total = total.saturating_add(dir_logical_bytes(&p));
            } else if meta.is_file() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = m as i64;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// Parse local archive filename stamp into a naive local ISO timestamp (no misleading UTC `Z`).
fn parse_archive_timestamp(name: &str, prefix: &str) -> Option<(String, i64)> {
    let rest = name.strip_prefix(prefix)?.strip_suffix(".tar.xz")?;
    if rest.len() != 15 || rest.as_bytes()[8] != b'-' {
        return None;
    }
    let y: i64 = rest[0..4].parse().ok()?;
    let mo: u32 = rest[4..6].parse().ok()?;
    let d: u32 = rest[6..8].parse().ok()?;
    let hh: i64 = rest[9..11].parse().ok()?;
    let mm: i64 = rest[11..13].parse().ok()?;
    let ss: i64 = rest[13..15].parse().ok()?;
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || hh > 23 || mm > 59 || ss > 59 {
        return None;
    }
    let iso = format!("{y:04}-{mo:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}");
    let epoch = days_from_civil(y, mo, d) * 86400 + hh * 3600 + mm * 60 + ss;
    Some((iso, epoch))
}

fn parse_backup_summary_from_dir(backups_dir: &Path) -> Value {
    let state_path = backups_dir.join("state.json");
    let state: Value = fs::read_to_string(&state_path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| json!({}));

    let mut daily_count = 0usize;
    let mut kernel_count = 0usize;
    let mut archive_bytes = 0u64;
    let mut latest_daily: Option<String> = state
        .get("last_daily")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let mut latest_kernel: Option<String> = state
        .get("last_kernel")
        .and_then(|v| v.as_str())
        .map(str::to_string);

    for kind in ["daily", "kernel"] {
        let dir = backups_dir.join(kind);
        let mut names = Vec::new();
        if let Ok(entries) = fs::read_dir(&dir) {
            for e in entries.flatten() {
                let p = e.path();
                if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                    if name.ends_with(".tar.xz") {
                        names.push(name.to_string());
                        archive_bytes = archive_bytes.saturating_add(file_size_or_zero(&p));
                    }
                }
            }
        }
        names.sort();
        if kind == "daily" {
            daily_count = names.len();
            if latest_daily.is_none() {
                latest_daily = names.pop();
            }
        } else {
            kernel_count = names.len();
            if latest_kernel.is_none() {
                latest_kernel = names.pop();
            }
        }
    }

    let daily_ts = latest_daily.as_deref().and_then(|n| parse_archive_timestamp(n, "daily-"));
    let kernel_ts = latest_kernel.as_deref().and_then(|n| parse_archive_timestamp(n, "kernel-"));
    let cross_db_skew_secs = match (&daily_ts, &kernel_ts) {
        (Some((_, d)), Some((_, k))) => Some((k - d).abs()),
        _ => None,
    };

    json!({
        "backups_dir": backups_dir.display().to_string(),
        "daily_count": daily_count,
        "kernel_count": kernel_count,
        "latest_daily": latest_daily,
        "latest_kernel": latest_kernel,
        "last_daily_at": daily_ts.map(|(iso, _)| iso),
        "last_kernel_at": kernel_ts.map(|(iso, _)| iso),
        "cross_db_skew_secs": cross_db_skew_secs,
        "archive_bytes": archive_bytes,
        "last_run": state.get("last_run").cloned().unwrap_or(Value::Null),
        "last_result": state.get("last_result").and_then(|v| v.as_str()).unwrap_or("unknown"),
    })
}

fn validate_https_feed_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Custom feed URL cannot be empty".to_string());
    }
    if !trimmed.starts_with("https://") {
        return Err("Custom feed URL must start with https://".to_string());
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("Custom feed URL contains invalid whitespace or control characters".to_string());
    }
    Ok(trimmed.to_string())
}

fn validate_target_source(raw: &str, paths: &UpgradePaths) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Target bundle directory is required".to_string());
    }
    if trimmed.contains('\0') {
        return Err("Target bundle directory contains invalid characters".to_string());
    }
    let path = Path::new(trimmed);
    if !path.is_absolute() {
        return Err("Target bundle directory must be an absolute path".to_string());
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err("Target bundle directory must not contain '..'".to_string());
    }
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("Target bundle directory inaccessible: {e}"))?;
    if meta.file_type().is_symlink() {
        return Err("Target bundle directory must not be a symlink".to_string());
    }
    if !meta.is_dir() {
        return Err("Target bundle path is not a directory".to_string());
    }
    let canon = fs::canonicalize(path)
        .map_err(|e| format!("Failed to resolve target bundle directory: {e}"))?;
    if canon.parent().is_none() {
        return Err("Target bundle directory cannot be the filesystem root".to_string());
    }
    for protected in [&paths.st_home, &paths.bin_dir, &paths.backups_dir] {
        let prot_canon = fs::canonicalize(protected).unwrap_or_else(|_| protected.to_path_buf());
        if canon == prot_canon || canon.starts_with(&prot_canon) || prot_canon.starts_with(&canon) {
            return Err(format!(
                "Target bundle directory must not overlap with protected directory {}",
                protected.display()
            ));
        }
    }
    Ok(canon)
}

fn backup_script_path(handle: &tauri::AppHandle) -> Option<PathBuf> {
    if let Ok(p) = std::env::var("ST_BACKUP_SCRIPT") {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    if let Ok(res_dir) = handle.path().resource_dir() {
        let bundled = res_dir.join("scripts").join("backup_shutong.py");
        if bundled.is_file() {
            return Some(bundled);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let mac_res = dir
                .join("..")
                .join("Resources")
                .join("scripts")
                .join("backup_shutong.py");
            if mac_res.is_file() {
                return Some(mac_res);
            }
        }
    }
    let cwd = std::env::current_dir().ok()?;
    for cand in [
        cwd.join("scripts").join("backup_shutong.py"),
        cwd.join("..").join("scripts").join("backup_shutong.py"),
        cwd.join("..").join("..").join("scripts").join("backup_shutong.py"),
    ] {
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

#[derive(Clone)]
struct KernelHandleSnapshot {
    child: Arc<Mutex<Option<Child>>>,
    launchd_managed: bool,
    bin_dir: PathBuf,
    exe_path: PathBuf,
}

impl KernelHandleSnapshot {
    fn from_app(handle: &tauri::AppHandle) -> Self {
        let st = handle.state::<crate::ManagedKernelState>();
        Self {
            child: Arc::clone(&st.child),
            launchd_managed: st.launchd_managed,
            bin_dir: st.bin_dir.clone(),
            exe_path: st.exe_path.clone(),
        }
    }
}

struct TauriServiceController {
    paths: UpgradePaths,
    launchd: MacOsLaunchdController,
    snapshot: KernelHandleSnapshot,
}

fn resolve_managed_kernel_exe(bin_dir: &Path, fallback_exe: &Path) -> PathBuf {
    let bin_kernel = bin_dir.join("st-kernel");
    if bin_kernel.is_file() {
        bin_kernel
    } else {
        fallback_exe.to_path_buf()
    }
}

impl TauriServiceController {
    fn new(paths: UpgradePaths, snapshot: KernelHandleSnapshot) -> Self {
        Self {
            paths,
            launchd: MacOsLaunchdController::from_env(),
            snapshot,
        }
    }

    fn use_launchd(&self) -> bool {
        cfg!(target_os = "macos") && self.snapshot.launchd_managed
    }

    fn runtime_probe(&self) -> Option<RuntimeProbe> {
        if self.use_launchd() {
            self.launchd.probe_runtime()
        } else {
            probe_local_http_runtime(
                &self.launchd.runtime_addr,
                &self.paths.st_home,
                &self.paths.kernel_db,
                &self.paths.memory_db,
            )
        }
    }
}

impl ServiceController for TauriServiceController {
    fn service_preflight_check(&self) -> Result<(), String> {
        if self.use_launchd() {
            return self.launchd.service_preflight_check();
        }
        let has_managed_child = self
            .snapshot
            .child
            .lock()
            .map(|g| g.is_some())
            .unwrap_or(false);
        if !has_managed_child && self.runtime_probe().is_some() {
            return Err(
                "An unmanaged kernel process is listening on the local port; stop it or configure launchd before upgrading"
                    .to_string(),
            );
        }
        Ok(())
    }

    fn stop_service(&self, timeout_secs: u64) -> Result<(), String> {
        if self.use_launchd() {
            return self.launchd.stop_service(timeout_secs);
        }
        let taken = self
            .snapshot
            .child
            .lock()
            .map_err(|_| "Failed to lock managed kernel state".to_string())?
            .take();
        let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1));
        if let Some(mut child) = taken {
            let pid = child.id();
            #[cfg(unix)]
            {
                let _ = Command::new("/bin/kill")
                    .args(["-TERM", &pid.to_string()])
                    .status();
            }
            let soft_deadline = Instant::now() + Duration::from_secs((timeout_secs / 2).max(2));
            let mut hard_killed = false;
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) => {
                        if !hard_killed && Instant::now() >= soft_deadline {
                            let _ = child.kill();
                            hard_killed = true;
                        }
                        if Instant::now() >= deadline {
                            let _ = child.kill();
                            let _ = child.wait();
                            return Err(format!(
                                "Managed child kernel (pid={pid}) did not exit within {timeout_secs}s"
                            ));
                        }
                        std::thread::sleep(Duration::from_millis(150));
                    }
                    Err(e) => return Err(format!("Failed waiting for child kernel: {e}")),
                }
            }
        }
        loop {
            if self.runtime_probe().is_none() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "Kernel runtime endpoint remained reachable after stop timeout ({timeout_secs}s)"
                ));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn start_service(&self) -> Result<(), String> {
        if self.use_launchd() {
            return self.launchd.start_service();
        }
        let exe = resolve_managed_kernel_exe(&self.paths.bin_dir, &self.snapshot.exe_path);
        let child = Command::new(&exe)
            .arg("serve")
            .env("ST_SHELL_CHILD", "1")
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|e| format!("Failed to start kernel {}: {e}", exe.display()))?;
        let mut guard = self
            .snapshot
            .child
            .lock()
            .map_err(|_| "Failed to lock managed kernel state".to_string())?;
        *guard = Some(child);
        Ok(())
    }

    fn probe_runtime(&self) -> Option<RuntimeProbe> {
        self.runtime_probe()
    }

    fn verify_binary(&self, path: &Path) -> Result<(), String> {
        self.launchd.verify_binary(path)
    }

    fn resign_binary(&self, path: &Path) -> Result<(), String> {
        self.launchd.resign_binary(path)
    }

    fn running_executable_path(&self) -> Option<PathBuf> {
        if self.use_launchd() {
            self.launchd.running_executable_path()
        } else {
            None
        }
    }

    fn requires_exe_path_check(&self) -> bool {
        self.use_launchd() && self.launchd.requires_exe_path_check()
    }
}

fn current_build_id(paths: &UpgradePaths, ctrl: &MacOsLaunchdController) -> Option<String> {
    ctrl.probe_runtime()
        .and_then(|p| p.build_id)
        .or_else(|| BundleManifest::read(&paths.bin_dir).and_then(|m| m.build_id))
}

#[tauri::command]
pub async fn upgrade_get_status(
    handle: tauri::AppHandle,
    backup_state: tauri::State<'_, BackupTaskState>,
) -> Result<Value, String> {
    let app_version = handle.config().version.clone().unwrap_or_default();
    let backup_task = backup_state.snapshot();
    tauri::async_runtime::spawn_blocking(move || {
        let paths = UpgradePaths::from_env();
        let ctrl = MacOsLaunchdController::from_env();
        let runtime = ctrl.probe_runtime();
        let manifest = BundleManifest::read(&paths.bin_dir);
        let rt_ver = runtime.as_ref().and_then(|r| r.version.clone());
        let rt_bid = runtime.as_ref().and_then(|r| r.build_id.clone());
        let mf_ver = manifest.as_ref().map(|m| m.version.clone());
        let mf_bid = manifest.as_ref().and_then(|m| m.build_id.clone());
        let bid = rt_bid.clone().or_else(|| mf_bid.clone());

        let mut bins_map = serde_json::Map::new();
        let mut bins_consistent = manifest.is_some();
        for name in BIN_NAMES {
            let p = paths.bin_dir.join(name);
            let present = p.is_file();
            let matches = manifest
                .as_ref()
                .and_then(|m| m.bins.get(name))
                .map(|exp| {
                    present
                        && shutong_upgrade::sha256_file(&p)
                            .map(|act| act == *exp)
                            .unwrap_or(false)
                })
                .unwrap_or(false);
            if !present || (manifest.is_some() && !matches) {
                bins_consistent = false;
            }
            bins_map.insert(
                name.to_string(),
                json!({ "present": present, "matches_manifest": matches }),
            );
        }
        if matches!((rt_ver.as_deref(), mf_ver.as_deref()), (Some(a), Some(b)) if a != b) {
            bins_consistent = false;
        }
        if matches!((rt_bid.as_deref(), mf_bid.as_deref()), (Some(a), Some(b)) if a != b) {
            bins_consistent = false;
        }

        let kdb = &paths.kernel_db;
        let mdb = &paths.memory_db;
        let kdb_bytes = file_size_or_zero(kdb);
        let mdb_bytes = file_size_or_zero(mdb);
        let free = disk_free_bytes(&paths.st_home).unwrap_or(0);
        let cow = detect_cow_supported(&paths.upgrades_dir);
        let disk_gate = check_disk_gate(free, kdb_bytes, mdb_bytes, cow);
        let lock = match inspect_lock(&paths.lock_path(), shutong_upgrade::now_unix()) {
            LockStatus::Free => json!({"status": "free"}),
            LockStatus::Active(info) => json!({"status": "active", "info": info}),
            LockStatus::Stale(info) => json!({"status": "stale", "info": info}),
        };
        let restore_points = list_restore_points(&paths.upgrades_dir, bid.as_deref());
        let channel_cfg = ChannelConfig::read(&paths.channel_config_path());

        Ok(json!({
            "app_version": app_version,
            "kernel_version": rt_ver,
            "build_id": bid,
            "api_version": 1,
            "kernel_schema_version": read_sqlite_user_version(kdb),
            "memory_schema_version": read_sqlite_user_version(mdb),
            "manifest_sync": {
                "status": if manifest.is_none() { "missing" } else if bins_consistent { "ok" } else { "mismatch" },
                "bins_consistent": bins_consistent,
                "manifest_version": mf_ver,
                "manifest_build_id": mf_bid,
                "bins": bins_map,
            },
            "storage": {
                "st_home_free_bytes": free,
                "kernel_db_bytes": kdb_bytes,
                "memory_db_bytes": mdb_bytes,
                "cow_supported": cow,
                "restore_points_bytes": dir_logical_bytes(&paths.upgrades_dir),
                "disk_gate": disk_gate,
            },
            "channel_config": channel_cfg,
            "lock": lock,
            "restore_points": restore_points,
            "backup_summary": parse_backup_summary_from_dir(&paths.backups_dir),
            "backup_task": backup_task,
        }))
    })
    .await
    .map_err(|e| format!("upgrade_get_status task failed: {e}"))?
}

#[tauri::command]
pub async fn upgrade_set_channel(
    channel: String,
    custom_feed_url: Option<String>,
) -> Result<ChannelConfig, String> {
    let parsed_channel = Channel::parse(&channel)?;
    let url = match custom_feed_url.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
        Some(raw) => Some(validate_https_feed_url(&raw)?),
        None => None,
    };
    tauri::async_runtime::spawn_blocking(move || {
        let paths = UpgradePaths::from_env();
        let cfg = ChannelConfig {
            channel: parsed_channel,
            custom_feed_url: url,
        };
        cfg.write(&paths.channel_config_path())?;
        Ok(cfg)
    })
    .await
    .map_err(|e| format!("upgrade_set_channel task failed: {e}"))?
}

#[tauri::command]
pub async fn upgrade_check(channel: Option<String>) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let paths = UpgradePaths::from_env();
        let ctrl = MacOsLaunchdController::from_env();
        let mut cfg = ChannelConfig::read(&paths.channel_config_path());
        if let Some(ch) = channel {
            cfg.channel = Channel::parse(&ch)?;
        }
        let runtime = ctrl.probe_runtime();
        let cur_ver = runtime
            .as_ref()
            .and_then(|r| r.version.clone())
            .or_else(|| BundleManifest::read(&paths.bin_dir).map(|m| m.version))
            .unwrap_or_else(|| "0.0.0".to_string());
        let cur_bid = runtime
            .as_ref()
            .and_then(|r| r.build_id.clone())
            .or_else(|| BundleManifest::read(&paths.bin_dir).and_then(|m| m.build_id));
        let cur_schema = read_sqlite_user_version(&paths.kernel_db).unwrap_or(0);

        let Some(raw_feed_url) = cfg.custom_feed_url.filter(|s| !s.trim().is_empty()) else {
            let resp = ureq::AgentBuilder::new()
                .timeout(Duration::from_secs(15))
                .redirects(0)
                .build()
                .get(DEFAULT_GITHUB_RELEASES_API_URL)
                .set("User-Agent", &format!("shutong-desktop/{}", env!("CARGO_PKG_VERSION")))
                .set("Accept", "application/vnd.github+json")
                .call()
                .map_err(|e| format!("Failed to fetch GitHub Releases feed: {e}"))?;
            let mut body = Vec::new();
            resp.into_reader()
                .take(MAX_FEED_BYTES + 1)
                .read_to_end(&mut body)
                .map_err(|e| format!("Failed to read GitHub Releases response: {e}"))?;
            if body.len() as u64 > MAX_FEED_BYTES {
                return Err(format!("GitHub Releases response exceeds {} byte limit", MAX_FEED_BYTES));
            }
            let Some(parsed) = parse_github_releases_feed(&body, cfg.channel, cur_schema)? else {
                return Ok(json!({
                    "ok": true,
                    "configured": true,
                    "source": "github_releases",
                    "feed_url": DEFAULT_GITHUB_RELEASES_API_URL,
                    "current_channel": cfg.channel,
                    "current_version": cur_ver,
                    "current_schema": cur_schema,
                    "feed": Value::Null,
                    "decision": Value::Null,
                    "message": "No stable release published yet on GitHub Releases; switch to Beta channel to check pre-releases.",
                }));
            };
            let decision = evaluate_channel_transition(
                cfg.channel,
                &cur_ver,
                cur_bid.as_deref(),
                cur_schema,
                &parsed.feed,
            );
            return Ok(json!({
                "ok": true,
                "configured": true,
                "source": "github_releases",
                "feed_url": DEFAULT_GITHUB_RELEASES_API_URL,
                "release_url": parsed.release_url,
                "updater_manifest_url": parsed.updater_manifest_url,
                "current_channel": cfg.channel,
                "current_version": cur_ver,
                "current_schema": cur_schema,
                "feed": parsed.feed,
                "decision": decision,
            }));
        };
        let feed_url = validate_https_feed_url(&raw_feed_url)?;
        let resp = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(10))
            .redirects(0)
            .build()
            .get(&feed_url)
            .call()
            .map_err(|e| format!("Failed to fetch update feed: {e}"))?;
        let mut body = Vec::new();
        resp.into_reader()
            .take(MAX_FEED_BYTES + 1)
            .read_to_end(&mut body)
            .map_err(|e| format!("Failed to read channel feed response: {e}"))?;
        if body.len() as u64 > MAX_FEED_BYTES {
            return Err(format!("Channel feed exceeds {} byte limit", MAX_FEED_BYTES));
        }
        let feed: ChannelFeed = serde_json::from_slice(&body)
            .map_err(|e| format!("Failed to parse channel feed JSON: {e}"))?;
        let decision = evaluate_channel_transition(
            cfg.channel,
            &cur_ver,
            cur_bid.as_deref(),
            cur_schema,
            &feed,
        );
        Ok(json!({
            "ok": true,
            "configured": true,
            "source": "custom",
            "current_channel": cfg.channel,
            "current_version": cur_ver,
            "current_schema": cur_schema,
            "feed": feed,
            "decision": decision,
        }))
    })
    .await
    .map_err(|e| format!("upgrade_check task failed: {e}"))?
}

#[tauri::command]
pub async fn upgrade_preflight(
    handle: tauri::AppHandle,
    target_source: String,
    allow_downgrade: Option<bool>,
) -> Result<Value, String> {
    let snapshot = KernelHandleSnapshot::from_app(&handle);
    tauri::async_runtime::spawn_blocking(move || {
        let paths = UpgradePaths::from_env();
        let validated_src = validate_target_source(&target_source, &paths)?;
        let ctrl = TauriServiceController::new(paths.clone(), snapshot);
        let mut req = ApplyRequest::new(validated_src);
        req.allow_downgrade = allow_downgrade.unwrap_or(false);
        let report = preflight(&paths, &req, &ctrl, None, None);
        serde_json::to_value(report).map_err(|e| format!("Failed to serialize report: {e}"))
    })
    .await
    .map_err(|e| format!("upgrade_preflight task failed: {e}"))?
}

#[tauri::command]
pub async fn upgrade_apply(
    handle: tauri::AppHandle,
    target_source: String,
    create_restore_point: Option<bool>,
    allow_downgrade: Option<bool>,
) -> Result<ApplyOutcome, String> {
    let snapshot = KernelHandleSnapshot::from_app(&handle);
    tauri::async_runtime::spawn_blocking(move || {
        let paths = UpgradePaths::from_env();
        let validated_src = validate_target_source(&target_source, &paths)?;
        let ctrl = TauriServiceController::new(paths.clone(), snapshot);
        let cfg = ChannelConfig::read(&paths.channel_config_path());
        let mut req = ApplyRequest::new(validated_src);
        req.channel = cfg.channel;
        req.create_restore_point = create_restore_point.unwrap_or(true);
        req.allow_downgrade = allow_downgrade.unwrap_or(false);
        Ok(apply_upgrade(&paths, &req, &ctrl, None, None, |ev| {
            let _ = handle.emit("upgrade://progress", &ev);
        }))
    })
    .await
    .map_err(|e| format!("upgrade_apply task failed: {e}"))?
}

#[tauri::command]
pub async fn upgrade_download_and_install(
    handle: tauri::AppHandle,
    channel: Option<String>,
    updater_manifest_url: Option<String>,
    create_restore_point: Option<bool>,
) -> Result<ApplyOutcome, String> {
    let started = Instant::now();
    let run_id = format!("updater-{}", std::process::id());
    let paths = UpgradePaths::from_env();
    let mut cfg = ChannelConfig::read(&paths.channel_config_path());
    if let Some(ch) = channel {
        cfg.channel = Channel::parse(&ch)?;
    }
    let env_endpoint = std::env::var("ST_UPDATE_ENDPOINT")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let allowed_custom = env_endpoint
        .as_deref()
        .or(cfg.custom_feed_url.as_deref());

    let resolved_manifest_url = match updater_manifest_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(url) => validate_updater_manifest_url(url, allowed_custom)?,
        None => {
            if let Some(custom) = allowed_custom {
                validate_updater_manifest_url(custom, Some(custom))?
            } else {
                let target_channel = cfg.channel;
                let fetched_url = tauri::async_runtime::spawn_blocking(move || {
                    let resp = ureq::AgentBuilder::new()
                        .timeout(Duration::from_secs(15))
                        .redirects(0)
                        .build()
                        .get(DEFAULT_GITHUB_RELEASES_API_URL)
                        .set("User-Agent", &format!("shutong-desktop/{}", env!("CARGO_PKG_VERSION")))
                        .set("Accept", "application/vnd.github+json")
                        .call()
                        .map_err(|e| format!("Failed to fetch GitHub Releases feed: {e}"))?;
                    let mut body = Vec::new();
                    resp.into_reader()
                        .take(MAX_FEED_BYTES + 1)
                        .read_to_end(&mut body)
                        .map_err(|e| format!("Failed to read GitHub Releases response: {e}"))?;
                    if body.len() as u64 > MAX_FEED_BYTES {
                        return Err(format!("GitHub Releases response exceeds {} byte limit", MAX_FEED_BYTES));
                    }
                    let parsed = parse_github_releases_feed(&body, target_channel, 0)?
                        .ok_or_else(|| "No release found for the selected channel.".to_string())?;
                    parsed.updater_manifest_url.ok_or_else(|| {
                        "This release does not include signed updater artifacts (latest.json); please open the Release page to install manually."
                            .to_string()
                    })
                })
                .await
                .map_err(|e| format!("updater manifest lookup task failed: {e}"))??;
                validate_updater_manifest_url(&fetched_url, allowed_custom)?
            }
        }
    };

    emit_updater_progress(
        &handle,
        &run_id,
        "preflight",
        1,
        3,
        5,
        "upgrade.step.downloading",
        started,
        format!("Checking signed updater manifest: {resolved_manifest_url}"),
    );
    let updater = crate::updater_for_endpoint(&handle, &resolved_manifest_url)?;
    let Some(update) = updater
        .check()
        .await
        .map_err(|e| format!("Updater check failed: {e}"))?
    else {
        return Ok(ApplyOutcome::AbortedNoChange {
            reason: "Desktop app is already up to date with this release.".to_string(),
            restore_point_id: None,
        });
    };

    let target_version = update.version.clone();
    let downloaded_bytes = Arc::new(AtomicU64::new(0));
    let last_pct = Arc::new(AtomicU64::new(5));
    let progress_handle = handle.clone();
    let progress_run_id = run_id.clone();
    let dl_counter = Arc::clone(&downloaded_bytes);
    let pct_guard = Arc::clone(&last_pct);
    let ver_for_log = target_version.clone();

    let bytes = update
        .download(
            move |chunk_len, total| {
                let prev = dl_counter.fetch_add(chunk_len as u64, AtomicOrdering::Relaxed);
                let cur = prev.saturating_add(chunk_len as u64);
                let pct = match total {
                    Some(t) if t > 0 => 10u64 + ((cur.saturating_mul(35)) / t).min(35),
                    _ => 25,
                };
                let old_pct = pct_guard.load(AtomicOrdering::Relaxed);
                if pct >= old_pct.saturating_add(2) || total.is_some_and(|t| cur >= t) {
                    pct_guard.store(pct, AtomicOrdering::Relaxed);
                    let log = match total {
                        Some(t) if t > 0 => format!(
                            "Downloading Shutong {ver_for_log}: {:.1} / {:.1} MiB",
                            cur as f64 / 1_048_576.0,
                            t as f64 / 1_048_576.0
                        ),
                        _ => format!(
                            "Downloading Shutong {ver_for_log}: {:.1} MiB",
                            cur as f64 / 1_048_576.0
                        ),
                    };
                    emit_updater_progress(
                        &progress_handle,
                        &progress_run_id,
                        "preflight",
                        1,
                        3,
                        pct as u8,
                        "upgrade.step.downloading",
                        started,
                        log,
                    );
                }
            },
            || {},
        )
        .await
        .map_err(|e| format!("Failed to download or verify update signature: {e}"))?;

    emit_updater_progress(
        &handle,
        &run_id,
        "preflight",
        1,
        3,
        48,
        "upgrade.step.verified_signature",
        started,
        format!("Minisign signature verified for {target_version} ({} bytes)", bytes.len()),
    );

    let mut final_outcome = ApplyOutcome::Verified {
        restore_point_id: None,
        version: target_version.clone(),
        build_id: None,
    };

    if !crate::is_client_mode() {
        #[cfg(target_os = "macos")]
        {
            let snapshot = KernelHandleSnapshot::from_app(&handle);
            let paths_clone = paths.clone();
            let channel_for_apply = cfg.channel;
            let do_snapshot = create_restore_point.unwrap_or(true);
            let bytes_for_bins = bytes.clone();
            let handle_for_apply = handle.clone();
            let run_id_for_apply = run_id.clone();

            let apply_res = tauri::async_runtime::spawn_blocking(move || {
                let stage_root = std::env::temp_dir()
                    .join(format!("shutong-updater-{}-{}", std::process::id(), chrono_free_stamp()));
                let extract_res = extract_macos_app_bins(&bytes_for_bins, &stage_root);
                let bins_dir = match extract_res {
                    Ok(dir) => dir,
                    Err(e) => {
                        let _ = fs::remove_dir_all(&stage_root);
                        return Err(e);
                    }
                };
                let ctrl = TauriServiceController::new(paths_clone.clone(), snapshot);
                let mut req = ApplyRequest::new(bins_dir);
                req.channel = channel_for_apply;
                req.create_restore_point = do_snapshot;
                let outcome = apply_upgrade(&paths_clone, &req, &ctrl, None, None, |mut ev| {
                    ev.run_id = run_id_for_apply.clone();
                    ev.step_index = 2;
                    ev.step_total = 3;
                    ev.percent = 50 + ((ev.percent as u32 * 40) / 100) as u8;
                    let _ = handle_for_apply.emit("upgrade://progress", &ev);
                });
                let _ = fs::remove_dir_all(&stage_root);
                Ok(outcome)
            })
            .await
            .map_err(|e| format!("kernel upgrade task failed: {e}"))??;

            if !matches!(apply_res, ApplyOutcome::Verified { .. }) {
                return Ok(apply_res);
            }
            final_outcome = apply_res;
        }
    }

    emit_updater_progress(
        &handle,
        &run_id,
        "swapping",
        3,
        3,
        94,
        "upgrade.step.installing_app",
        started,
        format!("Installing Shutong {target_version} desktop bundle..."),
    );
    tauri::async_runtime::spawn_blocking(move || {
        update
            .install(&bytes)
            .map_err(|e| format!("Failed to install desktop bundle: {e}"))
    })
    .await
    .map_err(|e| format!("desktop install task failed: {e}"))??;

    emit_updater_progress(
        &handle,
        &run_id,
        "verified",
        3,
        3,
        100,
        "upgrade.step.restarting",
        started,
        format!("Shutong {target_version} installed; restarting..."),
    );

    let restart_handle = handle.clone();
    let _ = std::thread::Builder::new()
        .name("shutong-updater-restart".to_string())
        .spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            restart_handle.restart();
        });

    Ok(final_outcome)
}

#[cfg(target_os = "macos")]
fn chrono_free_stamp() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

#[tauri::command]
pub async fn upgrade_list_restore_points() -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(|| {
        let paths = UpgradePaths::from_env();
        let ctrl = MacOsLaunchdController::from_env();
        let cur_bid = current_build_id(&paths, &ctrl);
        let list = list_restore_points(&paths.upgrades_dir, cur_bid.as_deref());
        serde_json::to_value(list).map_err(|e| format!("Failed to serialize restore points: {e}"))
    })
    .await
    .map_err(|e| format!("upgrade_list_restore_points task failed: {e}"))?
}

#[tauri::command]
pub async fn upgrade_rollback(
    handle: tauri::AppHandle,
    id: String,
    mode: String,
    confirm_data_loss: Option<bool>,
) -> Result<ApplyOutcome, String> {
    let rb_mode = match mode.trim().to_ascii_lowercase().as_str() {
        "bin_only" | "bin-only" => RollbackMode::BinOnly,
        "bin_and_data" | "bin-and-data" => RollbackMode::BinAndData,
        other => return Err(format!("Unsupported rollback mode: {other}")),
    };
    let snapshot = KernelHandleSnapshot::from_app(&handle);
    tauri::async_runtime::spawn_blocking(move || {
        let paths = UpgradePaths::from_env();
        let ctrl = TauriServiceController::new(paths.clone(), snapshot);
        let mut req = RollbackRequest::new(id, rb_mode);
        req.confirm_data_loss = confirm_data_loss.unwrap_or(false);
        Ok(manual_rollback(&paths, &req, &ctrl, |ev| {
            let _ = handle.emit("upgrade://progress", &ev);
        }))
    })
    .await
    .map_err(|e| format!("upgrade_rollback task failed: {e}"))?
}

#[tauri::command]
pub async fn upgrade_delete_restore_point(id: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let paths = UpgradePaths::from_env();
        let ctrl = MacOsLaunchdController::from_env();
        let cur_bid = current_build_id(&paths, &ctrl);
        delete_restore_point(&paths.upgrades_dir, &id, cur_bid.as_deref())
    })
    .await
    .map_err(|e| format!("upgrade_delete_restore_point task failed: {e}"))?
}

#[tauri::command]
pub async fn upgrade_open_release_url(url: String) -> Result<(), String> {
    let validated = validate_release_page_url(&url)?;
    tauri_plugin_opener::open_url(&validated, None::<&str>)
        .map_err(|e| format!("Failed to open release page: {e}"))
}

#[tauri::command]
pub async fn backup_get_status(
    backup_state: tauri::State<'_, BackupTaskState>,
) -> Result<Value, String> {
    let backup_task = backup_state.snapshot();
    tauri::async_runtime::spawn_blocking(move || {
        let paths = UpgradePaths::from_env();
        let mut summary = parse_backup_summary_from_dir(&paths.backups_dir);
        if let Some(obj) = summary.as_object_mut() {
            obj.insert(
                "backup_task".to_string(),
                serde_json::to_value(&backup_task).unwrap_or(Value::Null),
            );
        }
        Ok(summary)
    })
    .await
    .map_err(|e| format!("backup_get_status task failed: {e}"))?
}

#[tauri::command]
pub async fn backup_run_now(
    handle: tauri::AppHandle,
    backup_state: tauri::State<'_, BackupTaskState>,
    kind: Option<String>,
) -> Result<Value, String> {
    let target = kind.unwrap_or_else(|| "all".to_string());
    if !matches!(target.as_str(), "daily" | "kernel" | "all") {
        return Err(format!("Unsupported backup kind '{target}' (expected daily|kernel|all)"));
    }
    let Some(script) = backup_script_path(&handle) else {
        return Err("scripts/backup_shutong.py not found in app resources or workspace".to_string());
    };
    let initial = {
        let mut guard = backup_state
            .0
            .lock()
            .map_err(|_| "BackupTaskState lock poisoned".to_string())?;
        if guard.running {
            return Ok(json!({
                "ok": true,
                "started": false,
                "already_running": true,
                "task": guard.clone(),
            }));
        }
        let next_run_id = guard.run_id.saturating_add(1);
        *guard = BackupRunSnapshot {
            run_id: next_run_id,
            running: true,
            kind: Some(target.clone()),
            started_at_unix: Some(shutong_upgrade::now_unix()),
            finished_at_unix: None,
            stage: "starting".to_string(),
            percent: 10,
            latest_line: String::new(),
            ok: None,
            skipped: false,
            exit_code: None,
            error: None,
        };
        guard.clone()
    };
    let _ = handle.emit("backup://progress", &initial);

    let state_arc = backup_state.0.clone();
    let app_handle = handle.clone();
    std::thread::spawn(move || {
        let paths = UpgradePaths::from_env();
        let mut cmd = Command::new("python3");
        cmd.arg("-u")
            .arg(&script)
            .arg("run")
            .arg("--force")
            .env("PYTHONUNBUFFERED", "1")
            .env("ST_HOME", &paths.st_home)
            .env("ST_BACKUPS_DIR", &paths.backups_dir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if target != "all" {
            cmd.arg("--only").arg(&target);
        }

        let finish = |ok: bool, skipped: bool, exit_code: Option<i32>, error: Option<String>| {
            let final_snap = {
                let Ok(mut g) = state_arc.lock() else {
                    return;
                };
                g.running = false;
                g.finished_at_unix = Some(shutong_upgrade::now_unix());
                g.exit_code = exit_code;
                g.skipped = skipped;
                g.ok = Some(ok);
                g.percent = 100;
                g.stage = if skipped {
                    "skipped".to_string()
                } else if ok {
                    "done".to_string()
                } else {
                    "failed".to_string()
                };
                g.error = error;
                g.clone()
            };
            let _ = app_handle.emit("backup://progress", &final_snap);
        };

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                finish(false, false, None, Some(format!("Failed to start backup_shutong.py: {e}")));
                return;
            }
        };

        let stderr_handle = child.stderr.take().map(|err_pipe| {
            std::thread::spawn(move || {
                let mut captured = String::new();
                let mut reader = BufReader::new(err_pipe);
                let mut line = String::new();
                while let Ok(n) = reader.read_line(&mut line) {
                    if n == 0 {
                        break;
                    }
                    append_capped_stderr(&mut captured, &line);
                    line.clear();
                }
                captured
            })
        });

        let mut last_error_line: Option<String> = None;
        if let Some(out_pipe) = child.stdout.take() {
            let reader = BufReader::new(out_pipe);
            for line_res in reader.lines() {
                let Ok(line) = line_res else {
                    break;
                };
                if is_backup_error_line(&line) {
                    last_error_line = Some(line.trim().to_string());
                }
                let updated = {
                    let Ok(mut g) = state_arc.lock() else {
                        continue;
                    };
                    update_backup_snapshot_from_line(&mut g, &line);
                    g.clone()
                };
                let _ = app_handle.emit("backup://progress", &updated);
            }
        }

        let stderr_text = stderr_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default()
            .trim()
            .to_string();

        match child.wait() {
            Ok(status) => {
                let code = status.code();
                let skipped = code == Some(BACKUP_SKIPPED_EXIT_CODE);
                let ok = status.success();
                let err = if !ok && !skipped {
                    if !stderr_text.is_empty() {
                        Some(stderr_text)
                    } else if let Some(line) = last_error_line {
                        Some(line)
                    } else {
                        Some(format!("backup_shutong.py exited with code {:?}", code))
                    }
                } else {
                    None
                };
                finish(ok, skipped, code, err);
            }
            Err(e) => {
                finish(false, false, None, Some(format!("Failed waiting for backup_shutong.py: {e}")));
            }
        }
    });

    Ok(json!({
        "ok": true,
        "started": true,
        "already_running": false,
        "task": initial,
    }))
}

#[tauri::command]
pub async fn backup_verify_latest(handle: tauri::AppHandle) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let Some(script) = backup_script_path(&handle) else {
            return Err("scripts/backup_shutong.py not found in app resources or workspace".to_string());
        };
        let paths = UpgradePaths::from_env();
        let mut archives = Vec::new();
        for kind in ["daily", "kernel"] {
            let dir = paths.backups_dir.join(kind);
            if let Ok(entries) = fs::read_dir(&dir) {
                let mut names: Vec<PathBuf> = entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("xz"))
                    .collect();
                names.sort();
                if let Some(latest) = names.pop() {
                    archives.push(latest);
                }
            }
        }
        if archives.is_empty() {
            return Ok(json!({
                "ok": false,
                "message": "No backup archives found to verify.",
            }));
        }
        let mut cmd = Command::new("python3");
        cmd.arg(&script)
            .arg("verify")
            .env("ST_HOME", &paths.st_home)
            .env("ST_BACKUPS_DIR", &paths.backups_dir);
        for a in &archives {
            cmd.arg(a);
        }
        let out = cmd
            .output()
            .map_err(|e| format!("Failed to run backup verification: {e}"))?;
        Ok(json!({
            "ok": out.status.success(),
            "exit_code": out.status.code(),
            "archives": archives.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
            "stdout": String::from_utf8_lossy(&out.stdout).trim(),
            "stderr": String::from_utf8_lossy(&out.stderr).trim(),
        }))
    })
    .await
    .map_err(|e| format!("backup_verify_latest task failed: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use shutong_upgrade::{create_restore_point, Channel, TargetMeta};

    #[test]
    fn channel_config_persists_cleanly() {
        let root = std::env::temp_dir().join(format!("st-tauri-ch-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let cfg_path = root.join("upgrade_channel.json");
        let cfg = ChannelConfig {
            channel: Channel::Beta,
            custom_feed_url: Some("https://example.com/beta.json".to_string()),
        };
        cfg.write(&cfg_path).unwrap();
        let loaded = ChannelConfig::read(&cfg_path);
        assert_eq!(loaded, cfg);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn protected_restore_point_cannot_be_deleted() {
        let root = std::env::temp_dir().join(format!("st-tauri-rp-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let paths = UpgradePaths::new(root.join("st_home"), root.join("bin"), root.join("backups"));
        fs::create_dir_all(&paths.st_home).unwrap();
        fs::create_dir_all(&paths.bin_dir).unwrap();
        for name in BIN_NAMES {
            fs::write(paths.bin_dir.join(name), b"bin").unwrap();
        }
        let bid = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        create_restore_point(
            &paths,
            "20261220-000000-0.6.237-to-0.6.238",
            "upgrade",
            Channel::Stable,
            "0.6.237",
            Some(bid.to_string()),
            Some(".bundle-manifest.json".to_string()),
            TargetMeta {
                version: "0.6.238".to_string(),
                build_id: None,
                target_schema_version: 12,
            },
            Vec::new(),
        )
        .unwrap();
        let err = delete_restore_point(
            &paths.upgrades_dir,
            "20261220-000000-0.6.237-to-0.6.238",
            Some(bid),
        )
        .unwrap_err();
        assert!(err.contains("protected"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn backup_summary_parses_state_and_local_archives() {
        let root = std::env::temp_dir().join(format!("st-tauri-bk-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("daily")).unwrap();
        fs::create_dir_all(root.join("kernel")).unwrap();
        fs::write(root.join("daily/daily-20261220-041000.tar.xz"), b"abcdef").unwrap();
        fs::write(root.join("kernel/kernel-20261220-041200.tar.xz"), b"1234").unwrap();
        fs::write(
            root.join("state.json"),
            r#"{"last_result":"ok","last_run":"2026-12-20T04:10:05"}"#,
        )
        .unwrap();
        let summary = parse_backup_summary_from_dir(&root);
        assert_eq!(summary["last_result"], "ok");
        assert_eq!(summary["daily_count"], 1);
        assert_eq!(summary["kernel_count"], 1);
        assert_eq!(summary["archive_bytes"], 10);
        assert_eq!(summary["last_daily_at"], "2026-12-20T04:10:00");
        assert_eq!(summary["last_kernel_at"], "2026-12-20T04:12:00");
        assert_eq!(summary["cross_db_skew_secs"], 120);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn feed_url_and_target_source_validators_enforce_boundaries() {
        assert!(validate_https_feed_url("https://example.com/stable.json").is_ok());
        assert!(validate_https_feed_url("http://example.com/stable.json").is_err());
        assert!(validate_https_feed_url("file:///etc/passwd").is_err());

        let root = std::env::temp_dir().join(format!("st-tauri-src-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let paths = UpgradePaths::new(root.join("st_home"), root.join("bin"), root.join("backups"));
        let candidate = root.join("candidate");
        fs::create_dir_all(&paths.st_home).unwrap();
        fs::create_dir_all(&paths.bin_dir).unwrap();
        fs::create_dir_all(&paths.backups_dir).unwrap();
        fs::create_dir_all(&candidate).unwrap();

        assert!(validate_target_source(candidate.to_str().unwrap(), &paths).is_ok());
        assert!(validate_target_source("relative/dir", &paths).is_err());
        assert!(validate_target_source(&format!("{}/../candidate", candidate.display()), &paths).is_err());
        assert!(validate_target_source(paths.st_home.to_str().unwrap(), &paths).is_err());
        assert!(validate_target_source(paths.bin_dir.to_str().unwrap(), &paths).is_err());
        assert!(validate_target_source(root.to_str().unwrap(), &paths).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn desktop_upgrade_acl_allows_desktop_only_and_excludes_android() {
        let perm = include_str!("../permissions/desktop-upgrade.toml");
        for cmd in [
            "upgrade_get_status",
            "upgrade_set_channel",
            "upgrade_check",
            "upgrade_open_release_url",
            "upgrade_preflight",
            "upgrade_apply",
            "upgrade_download_and_install",
            "upgrade_list_restore_points",
            "upgrade_rollback",
            "upgrade_delete_restore_point",
            "backup_get_status",
            "backup_run_now",
            "backup_verify_latest",
        ] {
            assert!(perm.contains(cmd), "desktop-upgrade.toml missing {cmd}");
        }
        let default_cap = include_str!("../capabilities/default.json");
        assert!(default_cap.contains("allow-read-desktop-upgrade"));
        assert!(default_cap.contains("allow-manage-desktop-upgrade"));
        let android_cap = include_str!("../capabilities/android.json");
        assert!(!android_cap.contains("desktop-upgrade"));
        assert!(!android_cap.contains("upgrade_"));
        assert!(!android_cap.contains("backup_"));
    }

    #[test]
    fn resolve_managed_kernel_exe_prefers_upgrade_paths_bin_dir() {
        let root = std::env::temp_dir().join(format!(
            "st-tauri-bindir-override-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let override_bin = root.join("override_bin");
        let fallback_exe = root.join("bundle/st-kernel");
        fs::create_dir_all(&override_bin).unwrap();
        fs::create_dir_all(fallback_exe.parent().unwrap()).unwrap();
        fs::write(&fallback_exe, b"bundle").unwrap();

        // Falls back to bundle exe when override dir lacks st-kernel.
        assert_eq!(
            resolve_managed_kernel_exe(&override_bin, &fallback_exe),
            fallback_exe
        );

        // Prefers ST_BIN_DIR / UpgradePaths.bin_dir when st-kernel is present.
        let override_kernel = override_bin.join("st-kernel");
        fs::write(&override_kernel, b"override").unwrap();
        assert_eq!(
            resolve_managed_kernel_exe(&override_bin, &fallback_exe),
            override_kernel
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn backup_task_snapshot_tracks_progress_and_skips() {
        let state = BackupTaskState::default();
        assert_eq!(state.snapshot().stage, "idle");
        assert!(!state.snapshot().running);

        let mut snap = BackupRunSnapshot {
            running: true,
            kind: Some("all".to_string()),
            stage: "starting".to_string(),
            percent: 10,
            ..BackupRunSnapshot::default()
        };
        update_backup_snapshot_from_line(&mut snap, "2026-12-21 02:16:27  run 开始 ｜ 计划 daily + kernel");
        assert_eq!(snap.stage, "daily");
        assert_eq!(snap.percent, 15);
        update_backup_snapshot_from_line(&mut snap, "2026-12-21 02:16:42    语料 6808 个文件入档");
        assert_eq!(snap.percent, 30);
        update_backup_snapshot_from_line(&mut snap, "2026-12-21 02:16:44    daily 归档做好并回读校验通过：daily.tar.xz");
        assert_eq!(snap.stage, "kernel");
        assert_eq!(snap.percent, 50);
        update_backup_snapshot_from_line(&mut snap, "2026-12-21 02:19:50    kernel 归档做好并回读校验通过：kernel.tar.xz");
        assert_eq!(snap.stage, "finishing");
        assert_eq!(snap.percent, 95);
        update_backup_snapshot_from_line(&mut snap, "2026-12-21 02:19:51  run：skipped_upgrade_lock");
        assert_eq!(snap.stage, "skipped");
        assert!(snap.skipped);

        assert!(is_backup_error_line("2026-12-21 02:20:00  ⛔ kernel 备份失败：OSError ｜ disk full"));
        assert!(is_backup_error_line("daily 备份失败：bad checksum"));
        assert!(!is_backup_error_line("2026-12-21 02:16:44    daily 归档做好并回读校验通过"));
    }

    #[test]
    fn validate_release_page_url_enforces_official_releases_prefix() {
        assert!(validate_release_page_url(
            "https://github.com/AnamnesAI/shutong/releases/tag/v0.6.238-beta.6"
        )
        .is_ok());
        assert!(validate_release_page_url("https://github.com/AnamnesAI/shutong/releases").is_ok());
        assert!(validate_release_page_url(
            "http://github.com/AnamnesAI/shutong/releases/tag/v0.6.238-beta.6"
        )
        .is_err());
        assert!(validate_release_page_url(
            "https://evil.example.com/AnamnesAI/shutong/releases/tag/v1.0.0"
        )
        .is_err());
        assert!(validate_release_page_url(
            "https://github.com/other/repo/releases/tag/v1.0.0"
        )
        .is_err());
        assert!(validate_release_page_url(
            "https://github.com/AnamnesAI/shutong/releases/../settings"
        )
        .is_err());
        assert!(validate_release_page_url("javascript:alert(1)").is_err());
    }

    #[test]
    fn validate_updater_manifest_url_enforces_official_or_custom_https() {
        assert!(validate_updater_manifest_url(
            "https://github.com/AnamnesAI/shutong/releases/download/v0.6.238-beta.9/latest.json",
            None,
        )
        .is_ok());
        assert!(validate_updater_manifest_url(
            "https://github.com/AnamnesAI/shutong/releases/latest/download/latest.json",
            None,
        )
        .is_ok());
        assert!(validate_updater_manifest_url(
            "https://updates.example.com/shutong/latest.json",
            Some("https://updates.example.com/shutong/latest.json"),
        )
        .is_ok());
        assert!(validate_updater_manifest_url(
            "https://evil.example.com/latest.json",
            Some("https://updates.example.com/shutong/latest.json"),
        )
        .is_err());
        assert!(validate_updater_manifest_url(
            "http://github.com/AnamnesAI/shutong/releases/download/v1.0.0/latest.json",
            None,
        )
        .is_err());
        assert!(validate_updater_manifest_url(
            "https://github.com/AnamnesAI/shutong/releases/download/v1.0.0/other.json",
            None,
        )
        .is_err());
        assert!(validate_updater_manifest_url(
            "https://user:pass@github.com/AnamnesAI/shutong/releases/download/v1.0.0/latest.json",
            None,
        )
        .is_err());
        assert!(validate_updater_manifest_url(
            "https://github.com/AnamnesAI/shutong/releases/download/v1.0.0/latest.json?foo=bar",
            None,
        )
        .is_err());
    }

    #[test]
    fn select_macos_app_bin_entries_extracts_only_three_safe_bins() {
        let ok_listing = "\
Shutong.app/
Shutong.app/Contents/
Shutong.app/Contents/MacOS/app
Shutong.app/Contents/MacOS/st-kernel
Shutong.app/Contents/MacOS/st-cli
./Shutong.app/Contents/MacOS/st-mcp
Shutong.app/Contents/Resources/other
";
        let picked = select_macos_app_bin_entries(ok_listing).unwrap();
        assert_eq!(picked.len(), 3);

        let missing = "Shutong.app/Contents/MacOS/st-kernel\nShutong.app/Contents/MacOS/st-cli\n";
        assert!(select_macos_app_bin_entries(missing).is_err());

        let traversal = "Shutong.app/Contents/MacOS/../../evil\n";
        assert!(select_macos_app_bin_entries(traversal).is_err());

        let abs_path = "/Shutong.app/Contents/MacOS/st-kernel\n";
        assert!(select_macos_app_bin_entries(abs_path).is_err());

        let dup = "\
Shutong.app/Contents/MacOS/st-kernel
Shutong.app/Contents/MacOS/st-kernel
Shutong.app/Contents/MacOS/st-cli
Shutong.app/Contents/MacOS/st-mcp
";
        assert!(select_macos_app_bin_entries(dup).is_err());
    }
}
