//! `st-cli upgrade` subcommand family for host-side atomic upgrade, restore points, and rollback.

use crate::client::remote_client_mode;
use crate::i18n::{is_zh, t};
use crate::{die, pretty, Args};
use serde_json::{json, Value};
use shutong_upgrade::{
    apply_exit_code, apply_upgrade, check_disk_gate, detect_cow_supported, disk_free_bytes,
    evaluate_channel_transition, inspect_lock, list_restore_points, manual_rollback,
    parse_github_releases_feed, preflight, prune_restore_points, read_sqlite_user_version,
    ApplyOutcome, ApplyRequest, BundleManifest, Channel, ChannelConfig, ChannelFeed, LockStatus,
    MacOsLaunchdController, RollbackMode, RollbackRequest, ServiceController, UpgradePaths,
    BIN_NAMES, DEFAULT_GITHUB_RELEASES_API_URL, DEFAULT_RETENTION_KEEP,
};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::exit;

const MAX_FEED_BYTES: u64 = 1024 * 1024;

fn file_size_or_zero(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn parse_rollback_mode(raw: Option<&str>) -> Result<RollbackMode, String> {
    match raw.unwrap_or("bin-only").trim().to_ascii_lowercase().as_str() {
        "bin-only" | "bin_only" => Ok(RollbackMode::BinOnly),
        "bin-and-data" | "bin_and_data" => Ok(RollbackMode::BinAndData),
        other => Err(format!(
            "Invalid rollback mode '{other}' (expected bin-only or bin-and-data)"
        )),
    }
}

fn parse_keep(raw: Option<&str>) -> Result<usize, String> {
    match raw {
        None => Ok(DEFAULT_RETENTION_KEEP),
        Some(s) => s
            .trim()
            .parse::<usize>()
            .map_err(|_| format!("Invalid --keep value '{s}' (expected non-negative integer)")),
    }
}

fn build_local_status(paths: &UpgradePaths, runtime: Option<&Value>) -> (Value, bool) {
    let manifest = BundleManifest::read(&paths.bin_dir);
    let mut bins_ok = manifest.is_some();
    let mut bins_map = serde_json::Map::new();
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
            bins_ok = false;
        }
        bins_map.insert(
            name.to_string(),
            json!({ "present": present, "matches_manifest": matches }),
        );
    }

    let rt_ver = runtime
        .and_then(|v| v.get("version"))
        .and_then(|v| v.as_str());
    let rt_bid = runtime
        .and_then(|v| v.get("build_id"))
        .and_then(|v| v.as_str());
    let mf_ver = manifest.as_ref().map(|m| m.version.as_str());
    let mf_bid = manifest.as_ref().and_then(|m| m.build_id.as_deref());
    let build_mismatch = matches!((rt_bid, mf_bid), (Some(a), Some(b)) if a != b);
    let ver_mismatch = matches!((rt_ver, mf_ver), (Some(a), Some(b)) if a != b);
    let manifest_ok = bins_ok && !build_mismatch && !ver_mismatch;
    let consistent = runtime.is_some() && manifest_ok;

    let kdb = &paths.kernel_db;
    let mdb = &paths.memory_db;
    let free = disk_free_bytes(&paths.st_home).unwrap_or(0);
    let cow = detect_cow_supported(&paths.upgrades_dir);
    let disk_gate = check_disk_gate(free, file_size_or_zero(kdb), file_size_or_zero(mdb), cow);
    let schema = read_sqlite_user_version(kdb);
    let mem_schema = read_sqlite_user_version(mdb);
    let channel_cfg = ChannelConfig::read(&paths.channel_config_path());
    let lock = match inspect_lock(&paths.lock_path(), shutong_upgrade::now_unix()) {
        LockStatus::Free => json!({"status": "free"}),
        LockStatus::Active(i) => json!({"status": "active", "info": i}),
        LockStatus::Stale(i) => json!({"status": "stale", "info": i}),
    };
    let rps = list_restore_points(&paths.upgrades_dir, rt_bid.or(mf_bid));

    let payload = json!({
        "kernel_reachable": runtime.is_some(),
        "kernel_version": rt_ver,
        "build_id": rt_bid,
        "kernel_schema_version": schema,
        "memory_schema_version": mem_schema,
        "manifest_sync": {
            "status": if manifest.is_none() { "missing" } else if manifest_ok { "ok" } else { "mismatch" },
            "bins_consistent": manifest_ok,
            "manifest_version": mf_ver,
            "manifest_build_id": mf_bid,
            "bins": bins_map,
        },
        "channel_config": channel_cfg,
        "lock": lock,
        "disk_gate": disk_gate,
        "restore_point_count": rps.len(),
    });
    (payload, consistent)
}

fn load_feed(feed_source: &str) -> Result<ChannelFeed, String> {
    if feed_source.starts_with("http://") {
        return Err("Remote update feed URL must use https://".to_string());
    }
    if feed_source.starts_with("https://") {
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| format!("Failed to build HTTP client: {e}"))?;
        let resp = client
            .get(feed_source)
            .send()
            .map_err(|e| format!("Failed to fetch feed URL: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("Feed request returned HTTP {}", resp.status()));
        }
        let mut buf = Vec::new();
        resp.take(MAX_FEED_BYTES + 1)
            .read_to_end(&mut buf)
            .map_err(|e| format!("Failed to read channel feed response: {e}"))?;
        if buf.len() as u64 > MAX_FEED_BYTES {
            return Err(format!("Channel feed exceeds {} byte limit", MAX_FEED_BYTES));
        }
        return serde_json::from_slice::<ChannelFeed>(&buf)
            .map_err(|e| format!("Failed to parse channel feed JSON: {e}"));
    }
    let text = fs::read_to_string(feed_source)
        .map_err(|e| format!("Failed to read feed file '{feed_source}': {e}"))?;
    if text.len() as u64 > MAX_FEED_BYTES {
        return Err(format!("Channel feed file exceeds {} byte limit", MAX_FEED_BYTES));
    }
    serde_json::from_str::<ChannelFeed>(&text)
        .map_err(|e| format!("Failed to parse channel feed JSON: {e}"))
}

fn load_github_releases_feed(channel: Channel, current_schema: i32) -> Result<Option<shutong_upgrade::ParsedGitHubFeed>, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| format!("Failed to build HTTP client: {e}"))?;
    let resp = client
        .get(DEFAULT_GITHUB_RELEASES_API_URL)
        .header("User-Agent", format!("shutong-cli/{}", env!("CARGO_PKG_VERSION")))
        .header("Accept", "application/vnd.github+json")
        .send()
        .map_err(|e| format!("Failed to fetch GitHub Releases feed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("GitHub Releases API returned HTTP {}", resp.status()));
    }
    let mut buf = Vec::new();
    resp.take(MAX_FEED_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("Failed to read GitHub Releases response: {e}"))?;
    if buf.len() as u64 > MAX_FEED_BYTES {
        return Err(format!("GitHub Releases response exceeds {} byte limit", MAX_FEED_BYTES));
    }
    parse_github_releases_feed(&buf, channel, current_schema)
}

fn probe_runtime_json(ctrl: &MacOsLaunchdController) -> Option<Value> {
    ctrl.probe_runtime()
        .and_then(|p| serde_json::to_value(p).ok())
}

fn explicit_cli_base_env() -> Option<String> {
    std::env::var("ST_CLI_BASE")
        .or_else(|_| std::env::var("ST_MCP_BASE"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub(crate) fn upgrade_cmd(a: &Args) {
    if remote_client_mode() {
        die(t(
            "`st-cli upgrade` is a host-only operation and cannot run in remote thin-client mode.",
            "`st-cli upgrade` 仅限本机主机形态使用，不支持远程薄客户端模式。",
        ));
    }
    let sub = a.pos(0);
    let as_json = a.flag("json");
    let paths = UpgradePaths::from_env();
    let explicit_base = explicit_cli_base_env();
    let ctrl = MacOsLaunchdController::from_env_with_base(explicit_base.as_deref());

    match sub {
        "" | "status" => {
            let runtime = probe_runtime_json(&ctrl);
            let (payload, consistent) = build_local_status(&paths, runtime.as_ref());
            if as_json {
                println!("{}", pretty(&payload));
            } else if is_zh() {
                println!(
                    "版本: 内核={} 清单={}",
                    payload["kernel_version"].as_str().unwrap_or("不可达"),
                    payload["manifest_sync"]["manifest_version"]
                        .as_str()
                        .unwrap_or("缺失")
                );
                println!(
                    "构建 ID: {}",
                    payload["build_id"]
                        .as_str()
                        .or_else(|| payload["manifest_sync"]["manifest_build_id"].as_str())
                        .unwrap_or("未知")
                );
                println!(
                    "Schema: 内核={} 记忆={}",
                    payload["kernel_schema_version"]
                        .as_i64()
                        .map(|v| format!("v{v}"))
                        .unwrap_or_else(|| "未知".to_string()),
                    payload["memory_schema_version"]
                        .as_i64()
                        .map(|v| format!("v{v}"))
                        .unwrap_or_else(|| "未知".to_string()),
                );
                println!(
                    "清单同步: {} | 锁: {} | 还原点: {}",
                    payload["manifest_sync"]["status"].as_str().unwrap_or("未知"),
                    payload["lock"]["status"].as_str().unwrap_or("未知"),
                    payload["restore_point_count"]
                );
            } else {
                println!(
                    "Version: kernel={} manifest={}",
                    payload["kernel_version"].as_str().unwrap_or("unreachable"),
                    payload["manifest_sync"]["manifest_version"]
                        .as_str()
                        .unwrap_or("missing")
                );
                println!(
                    "Build ID: {}",
                    payload["build_id"]
                        .as_str()
                        .or_else(|| payload["manifest_sync"]["manifest_build_id"].as_str())
                        .unwrap_or("unknown")
                );
                println!(
                    "Schema: kernel={} memory={}",
                    payload["kernel_schema_version"]
                        .as_i64()
                        .map(|v| format!("v{v}"))
                        .unwrap_or_else(|| "unknown".to_string()),
                    payload["memory_schema_version"]
                        .as_i64()
                        .map(|v| format!("v{v}"))
                        .unwrap_or_else(|| "unknown".to_string()),
                );
                println!(
                    "Manifest sync: {} | Lock: {} | Restore points: {}",
                    payload["manifest_sync"]["status"].as_str().unwrap_or("unknown"),
                    payload["lock"]["status"].as_str().unwrap_or("unknown"),
                    payload["restore_point_count"]
                );
            }
            if !consistent {
                exit(1);
            }
        }
        "check" => {
            let mut cfg = ChannelConfig::read(&paths.channel_config_path());
            if let Some(ch_raw) = a.opt("channel") {
                match Channel::parse(ch_raw) {
                    Ok(c) => cfg.channel = c,
                    Err(e) => die(&e),
                }
            }
            let runtime = probe_runtime_json(&ctrl);
            let cur_ver = runtime
                .as_ref()
                .and_then(|v| v.get("version"))
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .or_else(|| BundleManifest::read(&paths.bin_dir).map(|m| m.version))
                .unwrap_or_else(|| "0.0.0".to_string());
            let cur_bid = runtime
                .as_ref()
                .and_then(|v| v.get("build_id"))
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .or_else(|| BundleManifest::read(&paths.bin_dir).and_then(|m| m.build_id));
            let cur_schema = read_sqlite_user_version(&paths.kernel_db).unwrap_or(0);

            let feed_url = a.opt("feed").map(str::to_string).or_else(|| cfg.custom_feed_url.clone());
            let Some(feed_src) = feed_url.filter(|s| !s.trim().is_empty()) else {
                let parsed = load_github_releases_feed(cfg.channel, cur_schema).unwrap_or_else(|e| die(&e));
                let Some(parsed) = parsed else {
                    let payload = json!({
                        "ok": true,
                        "configured": true,
                        "source": "github_releases",
                        "current_channel": cfg.channel,
                        "current_version": cur_ver,
                        "current_schema": cur_schema,
                        "feed": Value::Null,
                        "decision": Value::Null,
                        "message": "No stable release published yet on GitHub Releases; switch to Beta channel to check pre-releases.",
                    });
                    if as_json {
                        println!("{}", pretty(&payload));
                    } else {
                        println!(
                            "{}",
                            t(
                                payload["message"].as_str().unwrap_or_default(),
                                "GitHub Releases 尚未发布正式版；请切换至 Beta 通道检查预发布版本。",
                            )
                        );
                    }
                    return;
                };
                let decision = evaluate_channel_transition(
                    cfg.channel,
                    &cur_ver,
                    cur_bid.as_deref(),
                    cur_schema,
                    &parsed.feed,
                );
                let payload = json!({
                    "ok": true,
                    "configured": true,
                    "source": "github_releases",
                    "release_url": parsed.release_url,
                    "current_channel": cfg.channel,
                    "current_version": cur_ver,
                    "current_schema": cur_schema,
                    "feed": parsed.feed,
                    "decision": decision,
                });
                if as_json {
                    println!("{}", pretty(&payload));
                } else if is_zh() {
                    println!("来源: github_releases | 通道: {} | 目标: {} ({})", cfg.channel.as_str(), parsed.feed.version, parsed.feed.channel.as_str());
                    println!("决策: {:?} — {}", decision.kind, decision.reason);
                    if let Some(url) = parsed.release_url.as_deref() {
                        println!("发布页: {url}");
                    }
                } else {
                    println!("Source: github_releases | Channel: {} | Target: {} ({})", cfg.channel.as_str(), parsed.feed.version, parsed.feed.channel.as_str());
                    println!("Decision: {:?} — {}", decision.kind, decision.reason);
                    if let Some(url) = parsed.release_url.as_deref() {
                        println!("Release: {url}");
                    }
                }
                return;
            };
            let feed = load_feed(&feed_src).unwrap_or_else(|e| die(&e));
            let decision = evaluate_channel_transition(
                cfg.channel,
                &cur_ver,
                cur_bid.as_deref(),
                cur_schema,
                &feed,
            );
            let payload = json!({
                "ok": true,
                "configured": true,
                "source": "custom",
                "current_channel": cfg.channel,
                "current_version": cur_ver,
                "current_schema": cur_schema,
                "feed": feed,
                "decision": decision,
            });
            if as_json {
                println!("{}", pretty(&payload));
            } else if is_zh() {
                println!("通道: {} | 目标: {} ({})", cfg.channel.as_str(), feed.version, feed.channel.as_str());
                println!("决策: {:?} — {}", decision.kind, decision.reason);
            } else {
                println!("Channel: {} | Target: {} ({})", cfg.channel.as_str(), feed.version, feed.channel.as_str());
                println!("Decision: {:?} — {}", decision.kind, decision.reason);
            }
        }
        "preflight" => {
            let from_dir = a
                .opt("from-dir")
                .map(PathBuf::from)
                .unwrap_or_else(|| die(t("Missing required --from-dir <dir>", "缺少必填参数 --from-dir <dir>")));
            let mut req = ApplyRequest::new(from_dir);
            req.allow_downgrade = a.flag("allow-downgrade");
            let report = preflight(&paths, &req, &ctrl, None, None);
            if as_json {
                println!("{}", pretty(&serde_json::to_value(&report).unwrap_or(Value::Null)));
            } else {
                println!(
                    "Preflight: {} ({}={})",
                    if report.ok { "PASS" } else { "BLOCKED" },
                    t("snapshot_mode", "快照模式"),
                    report.snapshot_mode.as_str()
                );
                for c in &report.checks {
                    println!("  [{:?}] {}: {}", c.severity, c.key, c.message);
                }
            }
            if !report.ok {
                exit(2);
            }
        }
        "apply" => {
            let from_dir = a
                .opt("from-dir")
                .map(PathBuf::from)
                .unwrap_or_else(|| die(t("Missing required --from-dir <dir>", "缺少必填参数 --from-dir <dir>")));
            let mut req = ApplyRequest::new(from_dir);
            req.allow_downgrade = a.flag("allow-downgrade");
            if let Some(ch_raw) = a.opt("channel") {
                req.channel = Channel::parse(ch_raw).unwrap_or_else(|e| die(&e));
            }
            let outcome = apply_upgrade(&paths, &req, &ctrl, None, None, |ev| {
                if !as_json {
                    eprintln!("[{}/{}] {}% {}", ev.step_index, ev.step_total, ev.percent, ev.log_line);
                }
            });
            let code = apply_exit_code(&outcome);
            if as_json {
                println!("{}", pretty(&serde_json::to_value(&outcome).unwrap_or(Value::Null)));
            } else {
                match &outcome {
                    ApplyOutcome::Verified { version, restore_point_id, .. } => {
                        println!("UPGRADE_OK version={version} restore_point={}", restore_point_id.as_deref().unwrap_or("none"));
                    }
                    ApplyOutcome::PreflightBlocked { report } => {
                        if is_zh() {
                            eprintln!("预检拦截了升级（{} 项检查）。", report.checks.len());
                        } else {
                            eprintln!("Preflight blocked upgrade ({} checks).", report.checks.len());
                        }
                    }
                    ApplyOutcome::AbortedNoChange { reason, .. } => {
                        if is_zh() {
                            eprintln!("升级已中止（无变更）: {reason}");
                        } else {
                            eprintln!("Upgrade aborted with no change: {reason}");
                        }
                    }
                    ApplyOutcome::RolledBack { reason, data_restored, .. } => {
                        if is_zh() {
                            eprintln!("升级失败并已自动回滚（data_restored={data_restored}）: {reason}");
                        } else {
                            eprintln!("Upgrade failed and automatically rolled back (data_restored={data_restored}): {reason}");
                        }
                    }
                    ApplyOutcome::NeedsIntervention { reason, .. } => {
                        eprintln!("NEEDS_INTERVENTION: {reason}");
                    }
                }
            }
            if code != 0 {
                exit(code);
            }
        }
        "list" => {
            let cur_bid = ctrl
                .probe_runtime()
                .and_then(|p| p.build_id)
                .or_else(|| BundleManifest::read(&paths.bin_dir).and_then(|m| m.build_id));
            let rps = list_restore_points(&paths.upgrades_dir, cur_bid.as_deref());
            if as_json {
                println!("{}", pretty(&serde_json::to_value(&rps).unwrap_or(Value::Null)));
            } else if rps.is_empty() {
                println!("{}", t("No upgrade restore points found.", "未找到升级还原点。"));
            } else {
                for rp in &rps {
                    let prot = if rp.protected { t(" [protected]", " [受保护]") } else { "" };
                    println!(
                        "{}  {} -> {}  v{}  {}  {:?}{}",
                        rp.id,
                        rp.from_version,
                        rp.to_version,
                        rp.from_schema_version,
                        rp.snapshot_mode.as_str(),
                        rp.state,
                        prot
                    );
                }
            }
        }
        "rollback" => {
            let id = a.pos(1);
            if id.is_empty() {
                die(t(
                    "Missing restore point ID: st-cli upgrade rollback <id> [--mode bin-only|bin-and-data] [--yes]",
                    "缺少还原点 ID: st-cli upgrade rollback <id> [--mode bin-only|bin-and-data] [--yes]",
                ));
            }
            let mode = parse_rollback_mode(a.opt("mode")).unwrap_or_else(|e| die(&e));
            let mut req = RollbackRequest::new(id.to_string(), mode);
            req.confirm_data_loss = a.flag("yes");
            req.force = a.flag("force");
            let outcome = manual_rollback(&paths, &req, &ctrl, |ev| {
                if !as_json {
                    eprintln!("[{}/{}] {}% {}", ev.step_index, ev.step_total, ev.percent, ev.log_line);
                }
            });
            let code = apply_exit_code(&outcome);
            if as_json {
                println!("{}", pretty(&serde_json::to_value(&outcome).unwrap_or(Value::Null)));
            } else {
                match &outcome {
                    ApplyOutcome::Verified { version, restore_point_id, .. } => {
                        println!("ROLLBACK_OK version={version} ref={}", restore_point_id.as_deref().unwrap_or("none"));
                    }
                    ApplyOutcome::AbortedNoChange { reason, .. } => {
                        if is_zh() {
                            eprintln!("回滚被拒绝/已中止: {reason}");
                        } else {
                            eprintln!("Rollback refused/aborted: {reason}");
                        }
                    }
                    ApplyOutcome::NeedsIntervention { reason, .. } => {
                        eprintln!("NEEDS_INTERVENTION: {reason}");
                    }
                    other => {
                        if is_zh() {
                            eprintln!("回滚结果: {other:?}");
                        } else {
                            eprintln!("Rollback outcome: {other:?}");
                        }
                    }
                }
            }
            if code != 0 {
                exit(code);
            }
        }
        "prune" => {
            let keep = parse_keep(a.opt("keep")).unwrap_or_else(|e| die(&e));
            let dry_run = a.flag("dry-run");
            let cur_bid = ctrl
                .probe_runtime()
                .and_then(|p| p.build_id)
                .or_else(|| BundleManifest::read(&paths.bin_dir).and_then(|m| m.build_id));
            let rep = prune_restore_points(&paths.upgrades_dir, keep, cur_bid.as_deref(), dry_run)
                .unwrap_or_else(|e| die(&e));
            if as_json {
                println!("{}", pretty(&serde_json::to_value(&rep).unwrap_or(Value::Null)));
            } else if is_zh() {
                println!(
                    "清理还原点 (keep={}, dry_run={}): 已移除={}, 受保护={}",
                    rep.keep,
                    rep.dry_run,
                    rep.removed.len(),
                    rep.protected.len()
                );
            } else {
                println!(
                    "Prune (keep={}, dry_run={}): removed={}, protected={}",
                    rep.keep,
                    rep.dry_run,
                    rep.removed.len(),
                    rep.protected.len()
                );
            }
        }
        other => die(&if is_zh() {
            format!("未知 upgrade 子命令 '{other}'（应为 status|check|preflight|apply|list|rollback|prune）")
        } else {
            format!("Unknown upgrade subcommand '{other}' (expected status|check|preflight|apply|list|rollback|prune)")
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_helpers_validate_mode_and_keep() {
        assert_eq!(parse_rollback_mode(None).unwrap(), RollbackMode::BinOnly);
        assert_eq!(
            parse_rollback_mode(Some("bin-and-data")).unwrap(),
            RollbackMode::BinAndData
        );
        assert_eq!(
            parse_rollback_mode(Some("bin_and_data")).unwrap(),
            RollbackMode::BinAndData
        );
        assert!(parse_rollback_mode(Some("invalid")).is_err());
        assert_eq!(parse_keep(None).unwrap(), DEFAULT_RETENTION_KEEP);
        assert_eq!(parse_keep(Some("5")).unwrap(), 5);
        assert!(parse_keep(Some("-1")).is_err());
    }

    #[test]
    fn build_local_status_detects_missing_manifest() {
        let root = std::env::temp_dir().join(format!("st-cli-upgrade-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let paths = UpgradePaths::new(root.join("st_home"), root.join("bin"), root.join("backups"));
        fs::create_dir_all(&paths.st_home).unwrap();
        fs::create_dir_all(&paths.bin_dir).unwrap();
        let (val, consistent) = build_local_status(&paths, None);
        assert!(!consistent);
        assert_eq!(val["manifest_sync"]["status"], "missing");
        assert_eq!(val["lock"]["status"], "free");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn subcommand_positional_indexing_matches_stripped_argv() {
        let args = crate::parse(&[
            "rollback".to_string(),
            "20261220-000000-0.6.237-to-0.6.238".to_string(),
            "--mode".to_string(),
            "bin-only".to_string(),
            "--json".to_string(),
        ]);
        assert_eq!(args.pos(0), "rollback");
        assert_eq!(args.pos(1), "20261220-000000-0.6.237-to-0.6.238");
        assert_eq!(args.opt("mode"), Some("bin-only"));
        assert!(args.flag("json"));

        for sub in ["status", "check", "preflight", "apply", "list", "rollback", "prune"] {
            let parsed = crate::parse(&[sub.to_string()]);
            assert_eq!(parsed.pos(0), sub);
        }
    }

    #[test]
    fn build_local_status_returns_inconsistent_when_kernel_unreachable_even_if_manifest_ok() {
        let root = std::env::temp_dir().join(format!(
            "st-cli-upgrade-unreachable-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let paths = UpgradePaths::new(root.join("st_home"), root.join("bin"), root.join("backups"));
        fs::create_dir_all(&paths.st_home).unwrap();
        fs::create_dir_all(&paths.bin_dir).unwrap();
        for name in BIN_NAMES {
            fs::write(paths.bin_dir.join(name), format!("bin-{name}")).unwrap();
        }
        let bid = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        BundleManifest::from_dir(&paths.bin_dir, "0.6.238", Some(bid.to_string()))
            .unwrap()
            .unwrap()
            .write(&paths.bin_dir)
            .unwrap();

        let (down_val, down_ok) = build_local_status(&paths, None);
        assert_eq!(down_val["kernel_reachable"], false);
        assert_eq!(down_val["manifest_sync"]["status"], "ok");
        assert_eq!(down_val["manifest_sync"]["bins_consistent"], true);
        assert!(!down_ok, "unreachable kernel must produce exit code 1");

        let runtime = json!({
            "version": "0.6.238",
            "build_id": bid,
            "api_version": 1,
        });
        let (up_val, up_ok) = build_local_status(&paths, Some(&runtime));
        assert_eq!(up_val["kernel_reachable"], true);
        assert_eq!(up_val["manifest_sync"]["status"], "ok");
        assert!(up_ok);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn launchd_controller_respects_st_kernel_port_when_no_explicit_base() {
        let _guard = crate::test_env::EnvGuard::lock(&[
            "ST_CLI_BASE",
            "ST_MCP_BASE",
            "ST_KERNEL_PORT",
        ]);
        std::env::remove_var("ST_CLI_BASE");
        std::env::remove_var("ST_MCP_BASE");
        std::env::set_var("ST_KERNEL_PORT", "19431");

        let explicit = explicit_cli_base_env();
        assert!(explicit.is_none());
        let ctrl = MacOsLaunchdController::from_env_with_base(explicit.as_deref());
        assert_eq!(ctrl.runtime_addr, "127.0.0.1:19431");

        let override_ctrl =
            MacOsLaunchdController::from_env_with_base(Some("http://127.0.0.1:19999"));
        assert_eq!(override_ctrl.runtime_addr, "127.0.0.1:19999");
    }
}
