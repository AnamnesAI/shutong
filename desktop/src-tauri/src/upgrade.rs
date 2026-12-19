//! Desktop-only Tauri commands wrapping `shutong-upgrade` and local backup scripts.
//!
//! Never compiled or exposed on mobile (Android/iOS) targets.

use serde_json::{json, Value};
use shutong_upgrade::{
    apply_upgrade, check_disk_gate, delete_restore_point, detect_cow_supported, disk_free_bytes,
    evaluate_channel_transition, inspect_lock, list_restore_points, manual_rollback, preflight,
    read_sqlite_user_version, ApplyOutcome, ApplyRequest, BundleManifest, Channel, ChannelConfig,
    ChannelFeed, LockStatus, MacOsLaunchdController, RollbackMode, RollbackRequest,
    ServiceController, UpgradePaths, BIN_NAMES, CURRENT_KNOWN_SCHEMA_VERSION,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use tauri::Emitter;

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
    let iso = format!("{y:04}-{mo:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z");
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

fn backup_script_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("ST_BACKUP_SCRIPT") {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    let cwd = std::env::current_dir().ok()?;
    for cand in [
        cwd.join("scripts/backup_shutong.py"),
        cwd.join("../scripts/backup_shutong.py"),
        cwd.join("../../scripts/backup_shutong.py"),
    ] {
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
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
        let bid = runtime
            .as_ref()
            .and_then(|p| p.build_id.clone())
            .or_else(|| manifest.as_ref().and_then(|m| m.build_id.clone()));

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

        let kdb = paths.st_home.join("kernel.db");
        let mdb = paths.st_home.join("memory.db");
        let kdb_bytes = file_size_or_zero(&kdb);
        let mdb_bytes = file_size_or_zero(&mdb);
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
            "kernel_version": runtime.as_ref().and_then(|r| r.version.clone()),
            "build_id": bid,
            "api_version": 1,
            "kernel_schema_version": read_sqlite_user_version(&kdb).unwrap_or(CURRENT_KNOWN_SCHEMA_VERSION),
            "memory_schema_version": read_sqlite_user_version(&mdb).unwrap_or(0),
            "manifest_sync": {
                "status": if manifest.is_none() { "missing" } else if bins_consistent { "ok" } else { "mismatch" },
                "bins_consistent": bins_consistent,
                "manifest_version": manifest.as_ref().map(|m| m.version.clone()),
                "manifest_build_id": manifest.as_ref().and_then(|m| m.build_id.clone()),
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
    let url = custom_feed_url
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(ref u) = url {
        if !(u.starts_with("https://") || u.starts_with("http://")) {
            return Err("Custom feed URL must start with http:// or https://".to_string());
        }
    }
    let paths = UpgradePaths::from_env();
    let cfg = ChannelConfig {
        channel: parsed_channel,
        custom_feed_url: url,
    };
    cfg.write(&paths.channel_config_path())?;
    Ok(cfg)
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
        let Some(feed_url) = cfg.custom_feed_url.filter(|s| !s.trim().is_empty()) else {
            return Ok(json!({
                "ok": true,
                "configured": false,
                "channel": cfg.channel,
                "message": "No update feed configured for this open-source build.",
            }));
        };
        let resp = ureq::get(&feed_url)
            .timeout(std::time::Duration::from_secs(10))
            .call()
            .map_err(|e| format!("Failed to fetch update feed: {e}"))?;
        let feed: ChannelFeed = resp
            .into_json()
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
        let cur_schema = read_sqlite_user_version(&paths.st_home.join("kernel.db"))
            .unwrap_or(CURRENT_KNOWN_SCHEMA_VERSION);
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
    target_source: String,
    allow_downgrade: Option<bool>,
) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let paths = UpgradePaths::from_env();
        let ctrl = MacOsLaunchdController::from_env();
        let mut req = ApplyRequest::new(PathBuf::from(target_source));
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
    tauri::async_runtime::spawn_blocking(move || {
        let paths = UpgradePaths::from_env();
        let ctrl = MacOsLaunchdController::from_env();
        let cfg = ChannelConfig::read(&paths.channel_config_path());
        let mut req = ApplyRequest::new(PathBuf::from(target_source));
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
    tauri::async_runtime::spawn_blocking(move || {
        let paths = UpgradePaths::from_env();
        let ctrl = MacOsLaunchdController::from_env();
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
pub async fn backup_run_now(kind: Option<String>) -> Result<Value, String> {
    let target = kind.unwrap_or_else(|| "all".to_string());
    if !matches!(target.as_str(), "daily" | "kernel" | "all") {
        return Err(format!("Unsupported backup kind '{target}' (expected daily|kernel|all)"));
    }
    tauri::async_runtime::spawn_blocking(move || {
        let Some(script) = backup_script_path() else {
            return Err("scripts/backup_shutong.py not found in workspace".to_string());
        };
        let mut cmd = Command::new("python3");
        cmd.arg(&script).arg("run").arg("--force");
        if target != "all" {
            cmd.arg("--only").arg(&target);
        }
        let out = cmd
            .output()
            .map_err(|e| format!("Failed to run backup_shutong.py: {e}"))?;
        Ok(json!({
            "ok": out.status.success(),
            "exit_code": out.status.code(),
            "stdout": String::from_utf8_lossy(&out.stdout).trim(),
            "stderr": String::from_utf8_lossy(&out.stderr).trim(),
        }))
    })
    .await
    .map_err(|e| format!("backup_run_now task failed: {e}"))?
}

#[tauri::command]
pub async fn backup_verify_latest() -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(|| {
        let Some(script) = backup_script_path() else {
            return Err("scripts/backup_shutong.py not found in workspace".to_string());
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
        cmd.arg(&script).arg("verify");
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
    fn backup_summary_parses_state_and_archives() {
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
        assert_eq!(summary["last_daily_at"], "2026-12-20T04:10:00Z");
        assert_eq!(summary["last_kernel_at"], "2026-12-20T04:12:00Z");
        assert_eq!(summary["cross_db_skew_secs"], 120);
        let _ = fs::remove_dir_all(&root);
    }
}
