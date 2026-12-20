//! Desktop-only Tauri commands wrapping `shutong-upgrade` and local backup scripts.
//!
//! Never compiled or exposed on mobile (Android/iOS) targets.

use serde_json::{json, Value};
use shutong_upgrade::{
    apply_upgrade, check_disk_gate, delete_restore_point, detect_cow_supported, disk_free_bytes,
    evaluate_channel_transition, inspect_lock, list_restore_points, manual_rollback, preflight,
    probe_local_http_runtime, read_sqlite_user_version, ApplyOutcome, ApplyRequest,
    BundleManifest, Channel, ChannelConfig, ChannelFeed, LockStatus, MacOsLaunchdController,
    RollbackMode, RollbackRequest, RuntimeProbe, ServiceController, UpgradePaths, BIN_NAMES,
};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::{Emitter, Manager};

const MAX_FEED_BYTES: u64 = 1024 * 1024;
const BACKUP_SKIPPED_EXIT_CODE: i32 = 75;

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
pub async fn upgrade_get_status(handle: tauri::AppHandle) -> Result<Value, String> {
    let app_version = handle.config().version.clone().unwrap_or_default();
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
        let Some(raw_feed_url) = cfg.custom_feed_url.filter(|s| !s.trim().is_empty()) else {
            return Ok(json!({
                "ok": true,
                "configured": false,
                "channel": cfg.channel,
                "message": "No update feed configured for this open-source build.",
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
pub async fn backup_get_status() -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(|| {
        let paths = UpgradePaths::from_env();
        Ok(parse_backup_summary_from_dir(&paths.backups_dir))
    })
    .await
    .map_err(|e| format!("backup_get_status task failed: {e}"))?
}

#[tauri::command]
pub async fn backup_run_now(handle: tauri::AppHandle, kind: Option<String>) -> Result<Value, String> {
    let target = kind.unwrap_or_else(|| "all".to_string());
    if !matches!(target.as_str(), "daily" | "kernel" | "all") {
        return Err(format!("Unsupported backup kind '{target}' (expected daily|kernel|all)"));
    }
    tauri::async_runtime::spawn_blocking(move || {
        let Some(script) = backup_script_path(&handle) else {
            return Err("scripts/backup_shutong.py not found in app resources or workspace".to_string());
        };
        let paths = UpgradePaths::from_env();
        let mut cmd = Command::new("python3");
        cmd.arg(&script)
            .arg("run")
            .arg("--force")
            .env("ST_HOME", &paths.st_home)
            .env("ST_BACKUPS_DIR", &paths.backups_dir);
        if target != "all" {
            cmd.arg("--only").arg(&target);
        }
        let out = cmd
            .output()
            .map_err(|e| format!("Failed to run backup_shutong.py: {e}"))?;
        let code = out.status.code();
        let skipped = code == Some(BACKUP_SKIPPED_EXIT_CODE);
        Ok(json!({
            "ok": out.status.success(),
            "skipped": skipped,
            "exit_code": code,
            "stdout": String::from_utf8_lossy(&out.stdout).trim(),
            "stderr": String::from_utf8_lossy(&out.stderr).trim(),
        }))
    })
    .await
    .map_err(|e| format!("backup_run_now task failed: {e}"))?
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
            "upgrade_preflight",
            "upgrade_apply",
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
}
