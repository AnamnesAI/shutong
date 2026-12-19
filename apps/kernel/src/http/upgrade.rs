//! Read-only HTTP status endpoint for version consistency, disk gate, lock, and backups.
//!
//! This handler never stops services, never invokes `st-kernel --version`, and never mutates
//! binaries, databases, or credentials.

use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use shutong_upgrade::{
    check_disk_gate, detect_cow_supported, disk_free_bytes, inspect_lock, list_restore_points,
    read_sqlite_user_version, BundleManifest, ChannelConfig, LockStatus, UpgradePaths, BIN_NAMES,
};
use std::fs;
use std::path::Path;

fn file_size_or_zero(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn read_backup_summary(backups_dir: &Path) -> Value {
    let state_path = backups_dir.join("state.json");
    let state: Value = fs::read_to_string(&state_path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| json!({}));

    let last_daily = state.get("last_daily").and_then(|v| v.as_str());
    let last_kernel = state.get("last_kernel").and_then(|v| v.as_str());
    let last_daily_at = last_daily.and_then(|n| parse_backup_stamp_iso(n, "daily-"));
    let last_kernel_at = last_kernel.and_then(|n| parse_backup_stamp_iso(n, "kernel-"));
    let skew_secs = match (
        last_daily.and_then(|n| parse_backup_epoch(n, "daily-")),
        last_kernel.and_then(|n| parse_backup_epoch(n, "kernel-")),
    ) {
        (Some(d), Some(k)) => Some((k - d).abs()),
        _ => None,
    };

    let mut archive_bytes: u64 = 0;
    for kind in ["daily", "kernel"] {
        if let Ok(entries) = fs::read_dir(backups_dir.join(kind)) {
            for e in entries.flatten() {
                if let Ok(meta) = e.metadata() {
                    if meta.is_file() {
                        archive_bytes = archive_bytes.saturating_add(meta.len());
                    }
                }
            }
        }
    }

    json!({
        "last_daily_at": last_daily_at,
        "last_kernel_at": last_kernel_at,
        "last_run": state.get("last_run").cloned().unwrap_or(Value::Null),
        "last_result": state.get("last_result").and_then(|v| v.as_str()).unwrap_or("unknown"),
        "cross_db_skew_secs": skew_secs,
        "archive_bytes": archive_bytes,
    })
}

fn parse_backup_naive(name: &str, prefix: &str) -> Option<chrono::NaiveDateTime> {
    let rest = name.strip_prefix(prefix)?;
    let stem = rest.strip_suffix(".tar.xz")?;
    chrono::NaiveDateTime::parse_from_str(stem, "%Y%m%d-%H%M%S").ok()
}

fn parse_backup_stamp_iso(name: &str, prefix: &str) -> Option<String> {
    let dt = parse_backup_naive(name, prefix)?;
    Some(dt.format("%Y-%m-%dT%H:%M:%SZ").to_string())
}

fn parse_backup_epoch(name: &str, prefix: &str) -> Option<i64> {
    let dt = parse_backup_naive(name, prefix)?;
    Some(dt.and_utc().timestamp())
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

/// Build the read-only upgrade status JSON payload.
pub(crate) fn build_upgrade_status(paths: &UpgradePaths, kernel_version: &str, build_id: &str) -> Value {
    let manifest = BundleManifest::read(&paths.bin_dir);
    let mut bin_states = serde_json::Map::new();
    let mut bins_consistent = manifest.is_some();
    for name in BIN_NAMES {
        let p = paths.bin_dir.join(name);
        let exists = p.is_file();
        if !exists {
            bins_consistent = false;
        }
        let matches_manifest = manifest
            .as_ref()
            .and_then(|m| m.bins.get(name))
            .map(|exp| {
                exists
                    && shutong_upgrade::sha256_file(&p)
                        .map(|act| act == *exp)
                        .unwrap_or(false)
            })
            .unwrap_or(false);
        if manifest.is_some() && !matches_manifest {
            bins_consistent = false;
        }
        bin_states.insert(
            name.to_string(),
            json!({
                "present": exists,
                "matches_manifest": matches_manifest,
            }),
        );
    }

    let manifest_bid = manifest.as_ref().and_then(|m| m.build_id.clone());
    let manifest_ver = manifest.as_ref().map(|m| m.version.clone());
    if let Some(ref mb) = manifest_bid {
        if mb != build_id {
            bins_consistent = false;
        }
    }
    let manifest_status = if manifest.is_none() {
        "missing"
    } else if bins_consistent {
        "ok"
    } else {
        "mismatch"
    };

    let kdb_path = paths.st_home.join("kernel.db");
    let mdb_path = paths.st_home.join("memory.db");
    let kdb_bytes = file_size_or_zero(&kdb_path);
    let mdb_bytes = file_size_or_zero(&mdb_path);
    let kernel_schema_version = read_sqlite_user_version(&kdb_path)
        .unwrap_or(crate::conn::CURRENT_SCHEMA_VERSION);
    let memory_schema_version = read_sqlite_user_version(&mdb_path).unwrap_or(0);
    let free_bytes = disk_free_bytes(&paths.st_home).unwrap_or(0);
    let cow_supported = detect_cow_supported(&paths.upgrades_dir);
    let disk_gate = check_disk_gate(free_bytes, kdb_bytes, mdb_bytes, cow_supported);

    let channel_cfg = ChannelConfig::read(&paths.channel_config_path());
    let lock_status = inspect_lock(&paths.lock_path(), shutong_upgrade::now_unix());
    let lock_json = match lock_status {
        LockStatus::Free => json!({"status": "free"}),
        LockStatus::Active(info) => json!({"status": "active", "info": info}),
        LockStatus::Stale(info) => json!({"status": "stale", "info": info}),
    };
    let restore_points = list_restore_points(&paths.upgrades_dir, Some(build_id));
    let restore_points_bytes = dir_logical_bytes(&paths.upgrades_dir);

    json!({
        "kernel_version": kernel_version,
        "build_id": build_id,
        "api_version": 1,
        "kernel_schema_version": kernel_schema_version,
        "memory_schema_version": memory_schema_version,
        "manifest_sync": {
            "status": manifest_status,
            "bins_consistent": bins_consistent,
            "manifest_version": manifest_ver,
            "manifest_build_id": manifest_bid,
            "bins": bin_states,
        },
        "storage": {
            "st_home_free_bytes": free_bytes,
            "kernel_db_bytes": kdb_bytes,
            "memory_db_bytes": mdb_bytes,
            "cow_supported": cow_supported,
            "restore_points_bytes": restore_points_bytes,
            "disk_gate": disk_gate,
        },
        "channel_config": channel_cfg,
        "lock": lock_json,
        "restore_points": restore_points,
        "backup_summary": read_backup_summary(&paths.backups_dir),
    })
}

/// `GET /api/v2/upgrade/status` (root/local only; identity keys are rejected).
pub(crate) async fn upgrade_status_api(
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    if crate::auth::identity_principal_of(&headers, &uri).is_some() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({
                "ok": false,
                "error": "Upgrade status is restricted to owner/local sessions"
            })),
        )
            .into_response();
    }

    let res = tokio::task::spawn_blocking(|| {
        let defaults = UpgradePaths::from_env();
        let resolved = shutong_home::resolve_data_paths_current();
        let paths = UpgradePaths::new(resolved.data_root, defaults.bin_dir, defaults.backups_dir);
        let build_id = crate::conn::runtime_build_id();
        build_upgrade_status(&paths, env!("CARGO_PKG_VERSION"), &build_id)
    })
    .await;

    match res {
        Ok(payload) => (StatusCode::OK, Json(payload)).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": format!("Failed to read upgrade status: {e}") })),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shutong_upgrade::UpgradePaths;

    #[test]
    fn build_upgrade_status_reports_expected_fields_and_missing_manifest() {
        let root = std::env::temp_dir().join(format!(
            "st-kernel-upgrade-status-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let paths = UpgradePaths::new(root.join("st_home"), root.join("bin"), root.join("backups"));
        fs::create_dir_all(&paths.st_home).unwrap();
        fs::create_dir_all(&paths.bin_dir).unwrap();
        fs::create_dir_all(&paths.backups_dir).unwrap();

        let bid = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let payload = build_upgrade_status(&paths, "0.6.237", bid);
        assert_eq!(payload["kernel_version"], "0.6.237");
        assert_eq!(payload["build_id"], bid);
        assert_eq!(payload["api_version"], 1);
        assert_eq!(payload["manifest_sync"]["status"], "missing");
        assert_eq!(payload["manifest_sync"]["bins_consistent"], false);
        assert_eq!(payload["lock"]["status"], "free");
        assert!(payload["storage"]["st_home_free_bytes"].as_u64().is_some());
        assert!(payload["backup_summary"]["last_result"].is_string());

        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn upgrade_status_handler_rejects_identity_principal() {
        assert!(!crate::auth::identity_api_allowed(
            &axum::http::Method::GET,
            "/api/v2/upgrade/status"
        ));
        let uri: axum::http::Uri = "/api/v2/upgrade/status".parse().unwrap();
        // Verify local owner path (no identity principal) returns 200 OK.
        let resp = upgrade_status_api(HeaderMap::new(), uri).await;
        assert_eq!(resp.status(), StatusCode::OK);
    }
}
