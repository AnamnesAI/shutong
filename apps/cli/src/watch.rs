//! 多端会话无感增量同步守护（`st-cli sessions watch`）与 macOS LaunchAgent 管理。
//!
//! 职责：
//! 1. 本地扫描 `zcode / antigravity / codex / cindy / claude_code / openclaw` 会话根目录；
//! 2. 按文件 `mtime + size` 快跳未变动会话，按静默窗口跳过仍在活跃写入中的会话；
//! 3. 全量解析并按 `3..=50` 条切分批次，第 0 批锚定 `sid`，第 k 批锚定 `sid-p{k+1}`，
//! 仅上传内容哈希发生变化或新增的批次（部分失败可从断点批次续传）；
//! 4. 经 `post_soft`（本机 `/api/session_upload`）或 `mcp_call_soft`（远程 `/mcp upload_session`）
//! 幂等入库，网络抖动不崩溃、不丢失进度；
//! 5. 一键生成/安装/卸载/诊断 macOS LaunchAgent（`~/Library/LaunchAgents/com.shutong.sessions-watch.plist`）。

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::client::{mcp_call_soft, post_soft, remote_client_mode};
use crate::i18n::{is_zh, t};
use crate::{die, session_scan};

pub(crate) const LAUNCHD_LABEL: &str = "com.shutong.sessions-watch";
const STATE_FILENAME: &str = "session_watch_state.json";
const LOCK_FILENAME: &str = "session_watch.lock";
const LOCK_STALE_SECS: u64 = 600;
/// Align with kernel `session_index::split_base_sid_and_part` (`-p<1..=999>` = 49,950 msgs).
pub(crate) const MAX_BATCHES_PER_SESSION: usize = 999;
const LEGACY_MAX_BATCHES_PER_SESSION: usize = 20;

#[derive(Clone, Debug)]
pub(crate) struct WatchOptions {
    pub(crate) tool: String,
    pub(crate) interval_secs: u64,
    pub(crate) quiet_secs: u64,
    pub(crate) max_age_days: u64,
    pub(crate) limit: usize,
    pub(crate) max_uploads_per_tick: usize,
    pub(crate) space: Option<String>,
    pub(crate) once: bool,
    pub(crate) dry_run: bool,
    pub(crate) verbose: bool,
    pub(crate) force: bool,
}

impl Default for WatchOptions {
    fn default() -> Self {
        Self {
            tool: "all".to_string(),
            interval_secs: 60,
            quiet_secs: 180,
            max_age_days: 7,
            limit: 50,
            max_uploads_per_tick: 8,
            space: None,
            once: false,
            dry_run: false,
            verbose: false,
            force: false,
        }
    }
}

#[derive(Default, Debug, Clone)]
pub(crate) struct TickReport {
    pub(crate) scanned: usize,
    pub(crate) ready: usize,
    pub(crate) uploaded_sessions: usize,
    pub(crate) uploaded_batches: usize,
    pub(crate) uploaded_chunks: usize,
    pub(crate) skipped_unchanged: usize,
    pub(crate) skipped_active: usize,
    pub(crate) skipped_old: usize,
    pub(crate) skipped_short: usize,
    pub(crate) skipped_failed: usize,
    pub(crate) deferred: usize,
    pub(crate) failed: usize,
    pub(crate) errors: Vec<String>,
    pub(crate) details: Vec<String>,
}

/// 稳定的批次 `session_id` 生成规则：
/// 第 0 批固定为 `sid`（保证单批成长为多批时，首段仍命中同槽、不产生双份文件）
/// 第 k（k>=1）批为 `{sid}-p{k+1}`
pub(crate) fn batch_part_sid(sid: &str, idx: usize) -> String {
    if idx == 0 {
        sid.to_string()
    } else {
        format!("{sid}-p{}", idx + 1)
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn home_dir() -> String {
    std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string())
}

pub(crate) fn watch_state_dir() -> PathBuf {
    if let Ok(st) = std::env::var("ST_HOME") {
        let trimmed = st.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    PathBuf::from(home_dir()).join(".shutong")
}

pub(crate) fn watch_state_path(state_dir: &Path) -> PathBuf {
    state_dir.join(STATE_FILENAME)
}

fn empty_state() -> Value {
    json!({
        "version": 2,
        "last_tick_at": 0,
        "last_error": Value::Null,
        "total_synced_batches": 0,
        "total_synced_chunks": 0,
        "sessions": {}
    })
}

fn load_state(path: &Path) -> Value {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return empty_state();
    };
    let Ok(mut v) = serde_json::from_str::<Value>(&raw) else {
        return empty_state();
    };
    if !v.is_object() {
        return empty_state();
    }
    if v["version"].as_u64().unwrap_or(1) < 2 {
        v["version"] = json!(2);
    }
    if !v["sessions"].is_object() {
        v["sessions"] = json!({});
    }
    v
}

fn write_state_atomic(path: &Path, state: &Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            if is_zh() {
                format!("创建状态目录失败: {e}")
            } else {
                format!("Failed to create state directory: {e}")
            }
        })?;
    }
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    let body = serde_json::to_string_pretty(state).map_err(|e| {
        if is_zh() {
            format!("序列化状态失败: {e}")
        } else {
            format!("Failed to serialize state: {e}")
        }
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| {
                if is_zh() {
                    format!("打开临时状态文件失败: {e}")
                } else {
                    format!("Failed to open temporary state file: {e}")
                }
            })?;
        f.write_all(body.as_bytes()).map_err(|e| {
            if is_zh() {
                format!("写临时状态文件失败: {e}")
            } else {
                format!("Failed to write temporary state file: {e}")
            }
        })?;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)).map_err(|e| {
            if is_zh() {
                format!("设置状态文件权限失败: {e}")
            } else {
                format!("Failed to set state file permissions: {e}")
            }
        })?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(&tmp, body).map_err(|e| {
            if is_zh() {
                format!("写临时状态文件失败: {e}")
            } else {
                format!("Failed to write temporary state file: {e}")
            }
        })?;
    }
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        if is_zh() {
            format!("原子替换状态文件失败: {e}")
        } else {
            format!("Failed to atomically replace state file: {e}")
        }
    })
}

struct WatchLock(PathBuf);

impl Drop for WatchLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn pid_is_alive(pid: u32) -> Option<bool> {
    if pid == 0 {
        return None;
    }
    #[cfg(unix)]
    {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .ok()
            .map(|st| st.success())
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        None
    }
}

fn acquire_watch_lock(state_dir: &Path) -> Option<WatchLock> {
    if std::fs::create_dir_all(state_dir).is_err() {
        return None;
    }
    let lock_path = state_dir.join(LOCK_FILENAME);
    for attempt in 0..2 {
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
        {
            Ok(mut f) => {
                let _ = writeln!(f, "{}\n{}", std::process::id(), now_unix_secs());
                return Some(WatchLock(lock_path));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempt == 0 => {
                let parsed_pid = std::fs::read_to_string(&lock_path)
                    .ok()
                    .and_then(|s| s.lines().next().map(str::trim).and_then(|p| p.parse::<u32>().ok()));
                let stale = match parsed_pid.and_then(pid_is_alive) {
                    Some(false) => true,
                    Some(true) => false,
                    None => std::fs::metadata(&lock_path)
                        .and_then(|m| m.modified())
                        .map(|t| {
                            SystemTime::now()
                                .duration_since(t)
                                .map(|d| d.as_secs() > LOCK_STALE_SECS)
                                .unwrap_or(false)
                        })
                        .unwrap_or(false),
                };
                if stale {
                    let _ = std::fs::remove_file(&lock_path);
                    continue;
                }
                return None;
            }
            Err(_) => return None,
        }
    }
    None
}

struct StateEntryFields<'a> {
    tool: &'a str,
    sid: &'a str,
    file: &'a str,
    dev: u64,
    ino: u64,
    byte_offset: u64,
    prefix_hash: &'a str,
    subformat: &'a str,
    sealed_batches: usize,
    sealed_tail_2: &'a [Value],
    tail_pending_msgs: &'a [Value],
    part_dates: Map<String, Value>,
    mtime: u64,
    size: u64,
    synced_msgs: usize,
    batch_hashes: Map<String, Value>,
    state: &'a str,
    fail_count: u64,
    failed_mtime: u64,
    last_synced_at: u64,
    last_file: &'a str,
    max_batches_cap: usize,
}

fn build_state_entry(f: StateEntryFields<'_>) -> Value {
    json!({
        "tool": f.tool,
        "session_id": f.sid,
        "file": f.file,
        "dev": f.dev,
        "ino": f.ino,
        "byte_offset": f.byte_offset,
        "prefix_hash": f.prefix_hash,
        "subformat": f.subformat,
        "sealed_batches": f.sealed_batches,
        "sealed_tail_2": f.sealed_tail_2,
        "tail_pending_msgs": f.tail_pending_msgs,
        "part_dates": Value::Object(f.part_dates),
        "mtime": f.mtime,
        "size": f.size,
        "synced_msgs": f.synced_msgs,
        "batch_hashes": Value::Object(f.batch_hashes),
        "state": f.state,
        "fail_count": f.fail_count,
        "failed_mtime": f.failed_mtime,
        "last_synced_at": f.last_synced_at,
        "last_file": f.last_file,
        "max_batches_cap": f.max_batches_cap,
    })
}

/// Seal completed 50-message chunks once >=53 messages accumulate (keep >=3 trailing msgs).
fn seal_completed_tail_window(
    combined_window: &mut Vec<Value>,
    eff_sealed: &mut usize,
    eff_sealed_tail_2: &mut Vec<Value>,
    max_batches: usize,
) {
    while combined_window.len() >= 53 && *eff_sealed < max_batches {
        let sealed_chunk: Vec<Value> = combined_window.drain(..50).collect();
        *eff_sealed_tail_2 = sealed_chunk[48..50].to_vec();
        *eff_sealed += 1;
    }
}

fn ymd_from_unix_secs(ts: u64) -> String {
    let z = (ts / 86_400) as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    format!("{year:04}-{m:02}-{d:02}")
}

fn is_append_only_jsonl(tool: &str, file_str: &str) -> bool {
    !file_str.starts_with("sqlite://")
        && matches!(tool, "codex" | "antigravity" | "claude_code" | "cindy")
}

fn file_dev_ino_size(path: &Path) -> Option<(u64, u64, u64)> {
    let md = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((md.dev(), md.ino(), md.len()))
    }
    #[cfg(not(unix))]
    {
        Some((0, 0, md.len()))
    }
}

struct TailReadOutcome {
    dev: u64,
    ino: u64,
    byte_offset: u64,
    prefix_hash: String,
    subformat: String,
    full_reset: bool,
    new_msgs: Vec<Value>,
}

/// 将完整 `\n` 结尾的行读入 `msgs` 并同步推进 `hasher` 与字节偏移；遇到底层 I/O 错误直接向上传播。
fn read_jsonl_lines_from(
    reader: &mut BufReader<File>,
    hasher: &mut Sha256,
    start_off: u64,
    tool: &str,
    subformat: &str,
) -> Result<(u64, Vec<Value>), String> {
    let mut cur_off = start_off;
    let mut msgs = Vec::new();
    loop {
        let mut step_hasher = hasher.clone();
        match session_scan::read_bounded_line(reader, Some(&mut step_hasher)) {
            Ok(Some(line_res)) if line_res.terminated => {
                cur_off += line_res.raw_len as u64;
                *hasher = step_hasher;
                if !line_res.oversized {
                    if let Some(m) =
                        session_scan::parse_jsonl_line_for_tool(tool, subformat, &line_res.text)
                    {
                        msgs.push(m);
                    }
                }
            }
            Ok(_) => break,
            Err(e) => {
                return Err(if is_zh() {
                    format!("读取会话增量失败: {e}")
                } else {
                    format!("Failed to read session delta: {e}")
                })
            }
        }
    }
    Ok((cur_off, msgs))
}

/// 字节级增量读取 append-only JSONL 会话：
/// 校验 `(dev, ino, cur_size >= prev_offset)` 与 `[0..prev_offset)` 流式 SHA-256 `prefix_hash`；
/// 命中时直接从 `prev_offset` 继续读到最后一个完整 `\n`（末尾半行留待下轮）；
/// 任一校验失败则安全归零从字节 0 全量重读，彻底防错位或截断丢失。
fn tail_read_append_only(path: &Path, tool: &str, prev_entry: &Value) -> Result<TailReadOutcome, String> {
    let (dev, ino, cur_size) = file_dev_ino_size(path)
        .ok_or_else(|| {
            if is_zh() {
                format!("无法读取文件元数据: {}", path.display())
            } else {
                format!("Failed to read file metadata: {}", path.display())
            }
        })?;
    let subformat = if tool == "cindy" {
        let saved = prev_entry["subformat"].as_str().unwrap_or("").trim();
        if !saved.is_empty() && saved != "jsonl" {
            saved.to_string()
        } else {
            session_scan::detect_cindy_subformat(path).to_string()
        }
    } else {
        tool.to_string()
    };

    let prev_has_v2 = prev_entry.get("sealed_batches").is_some();
    let prev_offset = prev_entry["byte_offset"].as_u64().unwrap_or(0);
    let prev_dev = prev_entry["dev"].as_u64().unwrap_or(0);
    let prev_ino = prev_entry["ino"].as_u64().unwrap_or(0);
    let prev_hash = prev_entry["prefix_hash"].as_str().unwrap_or("");

    let try_resume = prev_has_v2
        && prev_offset > 0
        && cur_size >= prev_offset
        && prev_dev == dev
        && prev_ino == ino
        && !prev_hash.is_empty();

    if try_resume {
        let f = File::open(path).map_err(|e| e.to_string())?;
        let mut hasher = Sha256::new();
        let mut prefix_reader = (&f).take(prev_offset);
        let mut buf = [0u8; 65_536];
        let mut hashed_bytes = 0u64;
        loop {
            let n = prefix_reader.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            hashed_bytes += n as u64;
        }
        let actual_hash = format!("sha256:{:x}", hasher.clone().finalize());
        if hashed_bytes == prev_offset && actual_hash == prev_hash {
            let mut reader = BufReader::new(f);
            let (cur_off, delta) =
                read_jsonl_lines_from(&mut reader, &mut hasher, prev_offset, tool, &subformat)?;
            let final_hash = format!("sha256:{:x}", hasher.finalize());
            return Ok(TailReadOutcome {
                dev,
                ino,
                byte_offset: cur_off,
                prefix_hash: final_hash,
                subformat,
                full_reset: false,
                new_msgs: delta,
            });
        }
    }

    let f = File::open(path).map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(f);
    let mut hasher = Sha256::new();
    let (cur_off, all_msgs) =
        read_jsonl_lines_from(&mut reader, &mut hasher, 0, tool, &subformat)?;
    let final_hash = format!("sha256:{:x}", hasher.finalize());
    Ok(TailReadOutcome {
        dev,
        ino,
        byte_offset: cur_off,
        prefix_hash: final_hash,
        subformat,
        full_reset: true,
        new_msgs: all_msgs,
    })
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3u64);
    }
    h
}

fn hash_batch(batch: &[Value]) -> String {
    let mut buf = Vec::with_capacity(batch.len() * 128);
    for msg in batch {
        let role = msg["role"].as_str().unwrap_or("");
        let content = msg["content"].as_str().unwrap_or("");
        buf.extend_from_slice(role.as_bytes());
        buf.push(0);
        buf.extend_from_slice(content.as_bytes());
        buf.push(b'\n');
    }
    format!("{:016x}", fnv1a64(&buf))
}

/// 执行单轮增量会话扫描与上传（可注入上传闭包，用于零网络单元测试）。
pub(crate) fn run_watch_tick_with<F>(
    home: &str,
    state_dir: &Path,
    now_secs: u64,
    remote: bool,
    opts: &WatchOptions,
    upload: F,
) -> TickReport
where
    F: FnMut(Value) -> Result<Value, String>,
{
    run_watch_tick_with_cap(home, state_dir, now_secs, remote, opts, MAX_BATCHES_PER_SESSION, upload)
}

pub(crate) fn run_watch_tick_with_cap<F>(
    home: &str,
    state_dir: &Path,
    now_secs: u64,
    remote: bool,
    opts: &WatchOptions,
    max_batches: usize,
    mut upload: F,
) -> TickReport
where
    F: FnMut(Value) -> Result<Value, String>,
{
    let state_path = watch_state_path(state_dir);
    let mut state = load_state(&state_path);
    let entries = session_scan::scan_tool_sessions(home, &opts.tool, opts.limit.clamp(1, 200));

    let mut report = TickReport {
        scanned: entries.len(),
        ..Default::default()
    };
    let mut state_dirty = false;
    let mut active_uploads = 0usize;
    let today_ymd = {
        use chrono::TimeZone;
        chrono::Local
            .timestamp_opt(now_secs as i64, 0)
            .single()
            .map(|dt| dt.format("%Y-%m-%d").to_string())
            .unwrap_or_else(|| ymd_from_unix_secs(now_secs))
    };

    for entry in entries {
        let Some(tool) = entry["tool"].as_str().map(str::to_string) else {
            continue;
        };
        let Some(file_str) = entry["file"].as_str().map(str::to_string) else {
            continue;
        };
        let mtime = entry["mtime"].as_u64().unwrap_or(0);
        let size = entry["size"].as_u64().unwrap_or(0);
        let path = PathBuf::from(&file_str);
        let sid = entry["session_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| session_scan::session_id_for_path(&tool, &path));
        let cwd = entry["cwd"].as_str().unwrap_or("").trim().to_string();
        let title = entry["title"].as_str().unwrap_or("").trim().to_string();

        if opts.max_age_days > 0
            && now_secs.saturating_sub(mtime) > opts.max_age_days.saturating_mul(86_400)
        {
            report.skipped_old += 1;
            continue;
        }

        let key = format!("{tool}:{sid}");
        let prev_entry = state["sessions"].get(&key).cloned().unwrap_or(Value::Null);
        let prev_cap = prev_entry["max_batches_cap"]
            .as_u64()
            .unwrap_or(LEGACY_MAX_BATCHES_PER_SESSION as u64) as usize;
        let prev_synced = prev_entry["synced_msgs"].as_u64().unwrap_or(0) as usize;
        let needs_cap_backfill = !prev_entry.is_null()
            && prev_cap < max_batches
            && prev_synced >= prev_cap.saturating_mul(50);

        if !needs_cap_backfill
            && prev_entry["mtime"].as_u64() == Some(mtime)
            && prev_entry["size"].as_u64() == Some(size)
        {
            report.skipped_unchanged += 1;
            continue;
        }

        if !opts.force
            && prev_entry["state"].as_str() == Some("failed")
            && prev_entry["failed_mtime"].as_u64() == Some(mtime)
        {
            report.skipped_failed += 1;
            continue;
        }

        if opts.quiet_secs > 0 && now_secs.saturating_sub(mtime) < opts.quiet_secs {
            report.skipped_active += 1;
            if opts.verbose || opts.dry_run {
                let age = now_secs.saturating_sub(mtime);
                report.details.push(format!(
                    "  [active {age}s/{}s] [{tool}] {sid}",
                    opts.quiet_secs
                ));
            }
            continue;
        }

        let prev_part_dates = prev_entry["part_dates"]
            .as_object()
            .cloned()
            .unwrap_or_default();
        let prev_hashes = prev_entry["batch_hashes"]
            .as_object()
            .cloned()
            .unwrap_or_default();
        let prev_sealed = prev_entry["sealed_batches"].as_u64().unwrap_or(0) as usize;
        let prev_sealed_tail_2 = prev_entry["sealed_tail_2"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let prev_tail_pending = prev_entry["tail_pending_msgs"]
            .as_array()
            .cloned()
            .unwrap_or_default();

        struct ParsedWindow {
            tail_used: bool,
            full_reset: bool,
            dev: u64,
            ino: u64,
            byte_offset: u64,
            prefix_hash: String,
            subformat: String,
            sealed_batches: usize,
            sealed_tail_2: Vec<Value>,
            combined_window: Vec<Value>,
            total_msgs_count: usize,
            truncated_count: usize,
        }

        let pw = if is_append_only_jsonl(&tool, &file_str) {
            let tail_seed = if needs_cap_backfill {
                let sub = prev_entry["subformat"].as_str().unwrap_or("");
                if sub.is_empty() {
                    Value::Null
                } else {
                    json!({"subformat": sub})
                }
            } else {
                prev_entry.clone()
            };
            let mut tr = match tail_read_append_only(&path, &tool, &tail_seed) {
                Ok(r) => r,
                Err(e) => {
                    report.failed += 1;
                    report.errors.push(format!("[{tool}] {sid}: {e}"));
                    continue;
                }
            };
            let mut comb = if tr.full_reset {
                tr.new_msgs
            } else {
                let mut v = prev_tail_pending.clone();
                v.extend(tr.new_msgs);
                v
            };
            let mut sealed_n = if tr.full_reset { 0 } else { prev_sealed };
            let mut st2 = if tr.full_reset {
                Vec::new()
            } else {
                prev_sealed_tail_2.clone()
            };
            // 若历史状态异常落入 sealed_batches>0 但尾窗不足 3 条，安全回退字节 0 全量重读，避免以少覆多丢消息
            if sealed_n > 0 && !comb.is_empty() && comb.len() < 3 {
                let reset_seed = if !tr.subformat.is_empty() {
                    json!({"subformat": tr.subformat})
                } else {
                    Value::Null
                };
                tr = match tail_read_append_only(&path, &tool, &reset_seed) {
                    Ok(r) => r,
                    Err(e) => {
                        report.failed += 1;
                        report.errors.push(format!("[{tool}] {sid}: {e}"));
                        continue;
                    }
                };
                comb = tr.new_msgs;
                sealed_n = 0;
                st2.clear();
            }
            let mut truncated_count = 0usize;
            if sealed_n >= max_batches {
                truncated_count = comb.len();
                comb.clear();
                st2.clear();
            } else {
                let max_window_msgs = (max_batches - sealed_n) * 50;
                if comb.len() > max_window_msgs {
                    truncated_count = comb.len() - max_window_msgs;
                    comb.truncate(max_window_msgs);
                }
            }
            let total_n = sealed_n * 50 + comb.len();
            ParsedWindow {
                tail_used: true,
                full_reset: tr.full_reset,
                dev: tr.dev,
                ino: tr.ino,
                byte_offset: tr.byte_offset,
                prefix_hash: tr.prefix_hash,
                subformat: tr.subformat,
                sealed_batches: sealed_n,
                sealed_tail_2: st2,
                combined_window: comb,
                total_msgs_count: total_n,
                truncated_count,
            }
        } else {
            let mut all = session_scan::parse_session_all_by_tool(&tool, &path);
            let max_msgs = max_batches * 50;
            let mut truncated_count = 0usize;
            if all.len() > max_msgs {
                truncated_count = all.len() - max_msgs;
                all.truncate(max_msgs);
            }
            let total_n = all.len();
            ParsedWindow {
                tail_used: false,
                full_reset: false,
                dev: 0,
                ino: 0,
                byte_offset: 0,
                prefix_hash: String::new(),
                subformat: prev_entry["subformat"].as_str().unwrap_or("").to_string(),
                sealed_batches: 0,
                sealed_tail_2: Vec::new(),
                combined_window: all,
                total_msgs_count: total_n,
                truncated_count,
            }
        };

        if pw.truncated_count > 0 {
            report.details.push(format!(
                "  ⚠ [{tool}] {sid}: reached max {max_batches} batches ({} msgs); {} trailing msgs truncated",
                max_batches * 50,
                pw.truncated_count
            ));
        }

        let tail_used = pw.tail_used;
        let was_full_reset = pw.full_reset;
        let new_dev = pw.dev;
        let new_ino = pw.ino;
        let new_byte_offset = pw.byte_offset;
        let new_prefix_hash = pw.prefix_hash;
        let new_subformat = pw.subformat;
        let mut eff_sealed = pw.sealed_batches;
        let mut eff_sealed_tail_2 = pw.sealed_tail_2;
        let mut combined_window = pw.combined_window;
        let total_msgs_count = pw.total_msgs_count;

        let checkpoint_unchanged = |state: &mut Value,
                                    state_dirty: &mut bool,
                                    key: String,
                                    part_dates,
                                    hashes,
                                    combined_window: &mut Vec<Value>,
                                    eff_sealed: &mut usize,
                                    eff_sealed_tail_2: &mut Vec<Value>| {
            if opts.dry_run {
                return;
            }
            if tail_used {
                seal_completed_tail_window(
                    combined_window,
                    eff_sealed,
                    eff_sealed_tail_2,
                    max_batches,
                );
            }
            let entry_val = build_state_entry(StateEntryFields {
                tool: &tool,
                sid: &sid,
                file: &file_str,
                dev: new_dev,
                ino: new_ino,
                byte_offset: new_byte_offset,
                prefix_hash: &new_prefix_hash,
                subformat: &new_subformat,
                sealed_batches: *eff_sealed,
                sealed_tail_2: eff_sealed_tail_2,
                tail_pending_msgs: if tail_used { combined_window.as_slice() } else { &[] },
                part_dates,
                mtime,
                size,
                synced_msgs: total_msgs_count,
                batch_hashes: hashes,
                state: "current",
                fail_count: 0,
                failed_mtime: 0,
                last_synced_at: prev_entry["last_synced_at"].as_u64().unwrap_or(0),
                last_file: prev_entry["last_file"].as_str().unwrap_or(""),
                max_batches_cap: max_batches,
            });
            if let Some(map) = state["sessions"].as_object_mut() {
                map.insert(key, entry_val);
                *state_dirty = true;
            }
        };

        if eff_sealed >= max_batches {
            report.skipped_unchanged += 1;
            checkpoint_unchanged(
                &mut state,
                &mut state_dirty,
                key,
                prev_part_dates,
                prev_hashes,
                &mut combined_window,
                &mut eff_sealed,
                &mut eff_sealed_tail_2,
            );
            continue;
        }

        let tail_batches = session_scan::split_session_batches(&combined_window, 50);
        if tail_batches.is_empty() {
            report.skipped_short += 1;
            checkpoint_unchanged(
                &mut state,
                &mut state_dirty,
                key,
                prev_part_dates,
                prev_hashes,
                &mut combined_window,
                &mut eff_sealed,
                &mut eff_sealed_tail_2,
            );
            continue;
        }

        let indexed_batches: Vec<(usize, Vec<Value>)> = tail_batches
            .into_iter()
            .enumerate()
            .filter_map(|(offset_idx, b)| {
                let gidx = eff_sealed + offset_idx;
                (gidx < max_batches).then_some((gidx, b))
            })
            .collect();
        let batch_hashes: Vec<(usize, String)> = indexed_batches
            .iter()
            .map(|(gidx, b)| (*gidx, hash_batch(b)))
            .collect();
        let changed_indices: Vec<(usize, usize)> = batch_hashes
            .iter()
            .enumerate()
            .filter_map(|(pos, (gidx, h))| {
                let key_idx = gidx.to_string();
                let same = prev_hashes.get(&key_idx).and_then(|v| v.as_str()) == Some(h.as_str());
                (!same).then_some((pos, *gidx))
            })
            .collect();

        if changed_indices.is_empty() {
            report.skipped_unchanged += 1;
            checkpoint_unchanged(
                &mut state,
                &mut state_dirty,
                key,
                prev_part_dates,
                prev_hashes,
                &mut combined_window,
                &mut eff_sealed,
                &mut eff_sealed_tail_2,
            );
            continue;
        }

        if opts.max_uploads_per_tick > 0 && active_uploads >= opts.max_uploads_per_tick {
            report.deferred += 1;
            continue;
        }
        active_uploads += 1;
        report.ready += 1;

        if opts.dry_run {
            let cwd_note = if cwd.is_empty() {
                String::new()
            } else {
                format!(", cwd={cwd}")
            };
            report.details.push(if is_zh() {
                format!(
                    "  [dry-run] [{tool}] {sid} ({total_msgs_count} msgs, {}/{} 尾窗待传{cwd_note})",
                    changed_indices.len(),
                    indexed_batches.len(),
                )
            } else {
                format!(
                    "  [dry-run] [{tool}] {sid} ({total_msgs_count} msgs, {}/{} pending batches{cwd_note})",
                    changed_indices.len(),
                    indexed_batches.len(),
                )
            });
            continue;
        }

        let mut next_hashes = prev_hashes;
        let mut next_part_dates = prev_part_dates;
        if tail_used && was_full_reset {
            let prune_limit = indexed_batches.len();
            next_hashes.retain(|k, _| k.parse::<usize>().is_ok_and(|idx| idx < prune_limit));
            next_part_dates.retain(|k, _| k.parse::<usize>().is_ok_and(|idx| idx < prune_limit));
        }
        let mut sess_batches_ok = 0usize;
        let mut sess_chunks = 0usize;
        let mut sess_failed = false;
        let mut last_file = prev_entry["last_file"]
            .as_str()
            .unwrap_or("")
            .to_string();

        for (pos, gidx) in changed_indices {
            let part_sid = batch_part_sid(&sid, gidx);
            let idx_key = gidx.to_string();
            let part_date = next_part_dates
                .get(&idx_key)
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| today_ymd.clone());
            let mut md = json!({
                "session_id": part_sid,
                "session_date": part_date,
                "source": "cli-watch",
                "remote": remote
            });
            if !cwd.is_empty() {
                md["cwd"] = json!(cwd);
            }
            if !title.is_empty() {
                md["title"] = json!(title);
            }
            let mut payload = json!({
                "tool": tool,
                "messages": indexed_batches[pos].1,
                "metadata": md
            });
            if !cwd.is_empty() {
                payload["cwd"] = json!(cwd);
            }
            if let Some(sp) = &opts.space {
                payload["space"] = json!(sp);
            }
            match upload(payload) {
                Ok(resp) if resp.get("ok").and_then(|v| v.as_bool()) != Some(false) => {
                    next_hashes.insert(idx_key.clone(), json!(batch_hashes[pos].1));
                    next_part_dates
                        .entry(idx_key)
                        .or_insert_with(|| json!(part_date));
                    sess_batches_ok += 1;
                    sess_chunks += resp["chunks"].as_u64().unwrap_or(0) as usize;
                    if let Some(f) = resp["file"].as_str() {
                        if !f.is_empty() {
                            last_file = f.to_string();
                        }
                    }
                }
                Ok(resp) => {
                    let msg = resp["error"]
                        .as_str()
                        .unwrap_or(t("server rejected write", "服务端拒绝写入"))
                        .to_string();
                    report.errors.push(format!("[{tool}] {part_sid}: {msg}"));
                    sess_failed = true;
                    break;
                }
                Err(e) => {
                    report.errors.push(format!("[{tool}] {part_sid}: {e}"));
                    sess_failed = true;
                    break;
                }
            }
        }

        report.uploaded_batches += sess_batches_ok;
        report.uploaded_chunks += sess_chunks;
        if sess_failed {
            report.failed += 1;
        } else if sess_batches_ok > 0 {
            report.uploaded_sessions += 1;
            report.details.push(format!(
                "  ✓ [{tool}] {sid} -> {last_file} ({total_msgs_count} msgs, +{sess_batches_ok} batches, +{sess_chunks} chunks)"
            ));
        }

        // 部分/全部失败时保留旧 offset/mtime/尾窗，仅落已上传 batch_hashes；连败 >=3 记 failed_mtime 冷却
        let entry_val = if sess_failed {
            let prev_fail = prev_entry["fail_count"].as_u64().unwrap_or(0);
            let next_fail = if sess_batches_ok > 0 { 1 } else { prev_fail + 1 };
            let (st_str, f_mtime) = if sess_batches_ok == 0 && next_fail >= 3 {
                ("failed", mtime)
            } else {
                ("retrying", 0)
            };
            build_state_entry(StateEntryFields {
                tool: &tool,
                sid: &sid,
                file: &file_str,
                dev: prev_entry["dev"].as_u64().unwrap_or(0),
                ino: prev_entry["ino"].as_u64().unwrap_or(0),
                byte_offset: prev_entry["byte_offset"].as_u64().unwrap_or(0),
                prefix_hash: prev_entry["prefix_hash"].as_str().unwrap_or(""),
                subformat: &new_subformat,
                sealed_batches: prev_sealed,
                sealed_tail_2: &prev_sealed_tail_2,
                tail_pending_msgs: &prev_tail_pending,
                part_dates: next_part_dates,
                mtime: prev_entry["mtime"].as_u64().unwrap_or(0),
                size: prev_entry["size"].as_u64().unwrap_or(0),
                synced_msgs: prev_entry["synced_msgs"].as_u64().unwrap_or(0) as usize,
                batch_hashes: next_hashes,
                state: st_str,
                fail_count: next_fail,
                failed_mtime: f_mtime,
                last_synced_at: prev_entry["last_synced_at"].as_u64().unwrap_or(0),
                last_file: &last_file,
                max_batches_cap: prev_cap,
            })
        } else {
            // 仅当尾窗积攒 >=53 条（前 50 批后已有至少 3 条新消息），前序 50 条才永久封存
            if tail_used {
                seal_completed_tail_window(
                    &mut combined_window,
                    &mut eff_sealed,
                    &mut eff_sealed_tail_2,
                    max_batches,
                );
            }
            build_state_entry(StateEntryFields {
                tool: &tool,
                sid: &sid,
                file: &file_str,
                dev: new_dev,
                ino: new_ino,
                byte_offset: new_byte_offset,
                prefix_hash: &new_prefix_hash,
                subformat: &new_subformat,
                sealed_batches: eff_sealed,
                sealed_tail_2: &eff_sealed_tail_2,
                tail_pending_msgs: if tail_used { &combined_window } else { &[] },
                part_dates: next_part_dates,
                mtime,
                size,
                synced_msgs: total_msgs_count,
                batch_hashes: next_hashes,
                state: "current",
                fail_count: 0,
                failed_mtime: 0,
                last_synced_at: now_secs,
                last_file: &last_file,
                max_batches_cap: max_batches,
            })
        };

        if let Some(map) = state["sessions"].as_object_mut() {
            map.insert(key, entry_val);
            state_dirty = true;
        }
        state["last_tick_at"] = json!(now_secs);
        state["total_synced_batches"] = json!(
            state["total_synced_batches"].as_u64().unwrap_or(0) + sess_batches_ok as u64
        );
        state["total_synced_chunks"] = json!(
            state["total_synced_chunks"].as_u64().unwrap_or(0) + sess_chunks as u64
        );
        if let Err(e) = write_state_atomic(&state_path, &state) {
            report.errors.push(e);
        } else {
            state_dirty = false;
        }
    }

    if !opts.dry_run {
        let prev_tick = state["last_tick_at"].as_u64().unwrap_or(0);
        let had_stale_err = report.failed == 0 && !state["last_error"].is_null();
        let heartbeat_due = !opts.once && now_secs.saturating_sub(prev_tick) >= 300;
        let mode_changed = state.get("daemon").and_then(|v| v.as_bool()) != Some(!opts.once)
            || state.get("watch_tool").and_then(|v| v.as_str()) != Some(opts.tool.as_str());
        if state_dirty
            || report.failed > 0
            || had_stale_err
            || prev_tick == 0
            || opts.once
            || heartbeat_due
            || mode_changed
        {
            state["last_tick_at"] = json!(now_secs);
            state["watch_tool"] = json!(opts.tool);
            state["daemon"] = json!(!opts.once);
            state["last_error"] = match report.errors.first() {
                Some(e) => json!(e),
                None => Value::Null,
            };
            if let Err(e) = write_state_atomic(&state_path, &state) {
                report.errors.push(e);
            }
        }
    }

    report
}

fn plist_tool_covers(xml: &str, tool: &str) -> bool {
    let mut rest = xml;
    let mut expect_val = false;
    while let Some(s) = rest.find("<string>") {
        let after = &rest[s + 8..];
        let Some(e) = after.find("</string>") else {
            break;
        };
        let val = after[..e].trim();
        if expect_val {
            return val.is_empty() || val == "all" || val == tool;
        }
        if val == "--tool" {
            expect_val = true;
        }
        rest = &after[e + 9..];
    }
    true
}

/// 判断本机是否已启用覆盖 `tool` 的 `sessions watch`（LaunchAgent plist 或 15 分钟内活跃的常驻守护）：
/// 命中时 `Stop` hook 自动避让，防止 >50 条会话发生“第 0 批尾 50 覆写头 50”错位；
/// 传 `force_upload = true`（`ST_HOOK_STOP_FORCE=1`）可显式绕过。
pub(crate) fn watch_covers_tool_for_stop_hook(
    home: &str,
    state_dir: &Path,
    tool: &str,
    now_secs: u64,
    force_upload: bool,
) -> bool {
    if force_upload {
        return false;
    }
    let req_tool = tool.trim();
    let plist_path = Path::new(home)
        .join("Library/LaunchAgents")
        .join(format!("{LAUNCHD_LABEL}.plist"));
    if let Ok(xml) = std::fs::read_to_string(&plist_path) {
        if plist_tool_covers(&xml, req_tool) {
            return true;
        }
    }
    let st_path = watch_state_path(state_dir);
    if let Ok(raw) = std::fs::read_to_string(&st_path) {
        if let Ok(st) = serde_json::from_str::<Value>(&raw) {
            let is_daemon = st["daemon"].as_bool() == Some(true);
            let last_tick = st["last_tick_at"].as_u64().unwrap_or(0);
            let st_tool = st["watch_tool"].as_str().unwrap_or("all").trim();
            if is_daemon
                && last_tick > 0
                && now_secs.saturating_sub(last_tick) <= 900
                && (st_tool.is_empty() || st_tool == "all" || st_tool == req_tool)
            {
                return true;
            }
        }
    }
    false
}

pub(crate) fn stop_hook_should_yield_to_watch(tool: &str) -> bool {
    let force_upload = std::env::var("ST_HOOK_STOP_FORCE").ok().as_deref() == Some("1");
    let home = home_dir();
    let st_dir = watch_state_dir();
    watch_covers_tool_for_stop_hook(&home, &st_dir, tool, now_unix_secs(), force_upload)
}

fn run_watch_tick_live(opts: &WatchOptions) -> TickReport {
    let state_dir = watch_state_dir();
    let _lock = if opts.dry_run {
        None
    } else {
        match acquire_watch_lock(&state_dir) {
            Some(l) => Some(l),
            None => {
                if opts.verbose {
                    eprintln!(
                        "{}",
                        t(
                            "ℹ️ Previous sessions watch tick is still running, skipping this tick",
                            "ℹ️ 上一轮 sessions watch 仍在运行，本次跳过",
                        )
                    );
                }
                return TickReport::default();
            }
        }
    };

    let home = home_dir();
    let remote = remote_client_mode();
    let now_secs = now_unix_secs();
    let report = run_watch_tick_with(&home, &state_dir, now_secs, remote, opts, |payload| {
        if remote {
            mcp_call_soft("upload_session", payload)
        } else {
            post_soft("/api/session_upload", payload)
        }
    });

    if opts.dry_run || opts.verbose || report.uploaded_batches > 0 || report.failed > 0 {
        let ts = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
        for line in &report.details {
            println!("{line}");
        }
        for err in &report.errors {
            eprintln!("⚠️  [{ts}] {err}");
        }
        println!(
            "[{ts}] sessions watch: scanned={} ready={} uploaded_sessions={} batches={} chunks={} active={} unchanged={} old={} short={} deferred={} failed={} skipped_failed={}",
            report.scanned,
            report.ready,
            report.uploaded_sessions,
            report.uploaded_batches,
            report.uploaded_chunks,
            report.skipped_active,
            report.skipped_unchanged,
            report.skipped_old,
            report.skipped_short,
            report.deferred,
            report.failed,
            report.skipped_failed
        );
    }

    report
}

pub(crate) fn watch_cmd(opts: WatchOptions) {
    if opts.once || opts.dry_run {
        run_watch_tick_live(&opts);
        return;
    }
    let interval = opts.interval_secs.clamp(10, 86_400);
    if is_zh() {
        println!(
            "👀 已启动 sessions watch（tool={}，轮询间隔={}s，静默窗口={}s，按 Ctrl-C 退出）",
            opts.tool, interval, opts.quiet_secs
        );
    } else {
        println!(
            "👀 Started sessions watch (tool={}, interval={}s, quiet={}s, press Ctrl-C to exit)",
            opts.tool, interval, opts.quiet_secs
        );
    }
    loop {
        run_watch_tick_live(&opts);
        std::thread::sleep(Duration::from_secs(interval));
    }
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// 生成 macOS LaunchAgent `.plist` XML（仅注入 `HOME` 与基础 `PATH`，严禁包含密钥或令牌）。
pub(crate) fn render_launchd_plist(exe_path: &str, home: &str, opts: &WatchOptions) -> String {
    let interval = opts.interval_secs.clamp(10, 86_400);
    let limit = opts.limit.clamp(1, 200);
    let log_dir = Path::new(home).join(".shutong").join("logs");
    let stdout_log = log_dir.join("sessions-watch.log");
    let stderr_log = log_dir.join("sessions-watch.err.log");

    let mut args = vec![
        exe_path.to_string(),
        "sessions".to_string(),
        "watch".to_string(),
        "--once".to_string(),
        "--tool".to_string(),
        opts.tool.clone(),
        "--quiet".to_string(),
        opts.quiet_secs.to_string(),
        "--max-age-days".to_string(),
        opts.max_age_days.to_string(),
        "--limit".to_string(),
        limit.to_string(),
    ];
    if let Some(sp) = &opts.space {
        let trimmed = sp.trim();
        if !trimmed.is_empty() {
            args.push("--space".to_string());
            args.push(trimmed.to_string());
        }
    }

    let args_xml: String = args
        .iter()
        .map(|a| format!("        <string>{}</string>\n", xml_escape(a)))
        .collect();
    let path_env = format!(
        "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:{}/.local/bin",
        home.trim_end_matches('/')
    );

    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>

    <key>ProgramArguments</key>
    <array>
{args_xml}    </array>

    <key>StartInterval</key>
    <integer>{interval}</integer>

    <key>RunAtLoad</key>
    <true/>

    <key>StandardOutPath</key>
    <string>{stdout}</string>

    <key>StandardErrorPath</key>
    <string>{stderr}</string>

    <key>EnvironmentVariables</key>
    <dict>
        <key>HOME</key>
        <string>{home_esc}</string>
        <key>PATH</key>
        <string>{path_esc}</string>
    </dict>
</dict>
</plist>
"#,
        label = xml_escape(LAUNCHD_LABEL),
        stdout = xml_escape(&stdout_log.to_string_lossy()),
        stderr = xml_escape(&stderr_log.to_string_lossy()),
        home_esc = xml_escape(home),
        path_esc = xml_escape(&path_env),
    )
}

#[cfg(target_os = "macos")]
fn launch_agent_plist_path(home: &str) -> PathBuf {
    Path::new(home)
        .join("Library/LaunchAgents")
        .join(format!("{LAUNCHD_LABEL}.plist"))
}

#[cfg(target_os = "macos")]
fn current_gui_target() -> Result<String, String> {
    let out = std::process::Command::new("id")
        .arg("-u")
        .output()
        .map_err(|e| {
            if is_zh() {
                format!("获取当前 uid 失败: {e}")
            } else {
                format!("Failed to get current uid: {e}")
            }
        })?;
    if !out.status.success() {
        return Err(t("id -u failed", "id -u 执行失败").into());
    }
    let uid = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if uid.is_empty() {
        return Err(t("uid is empty", "uid 为空").into());
    }
    Ok(format!("gui/{uid}"))
}

pub(crate) fn watch_install_cmd(opts: WatchOptions) {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = opts;
        die(t(
            "sessions watch install currently supports macOS LaunchAgent only; on other platforms, invoke `st-cli sessions watch --once` via cron/systemd",
            "sessions watch install 目前仅支持 macOS LaunchAgent；其他系统请直接用 crontab / systemd 调用 `st-cli sessions watch --once`",
        ));
    }

    #[cfg(target_os = "macos")]
    {
        let exe = std::env::current_exe().unwrap_or_else(|e| {
            die(&if is_zh() {
                format!("无法定位 st-cli 路径: {e}")
            } else {
                format!("Failed to locate st-cli executable: {e}")
            })
        });
        let exe_str = exe.to_string_lossy().to_string();
        let home = home_dir();
        let plist_path = launch_agent_plist_path(&home);
        let log_dir = Path::new(&home).join(".shutong/logs");
        if let Some(parent) = plist_path.parent() {
            std::fs::create_dir_all(parent).unwrap_or_else(|e| {
                die(&if is_zh() {
                    format!("创建 LaunchAgents 目录失败: {e}")
                } else {
                    format!("Failed to create LaunchAgents directory: {e}")
                })
            });
        }
        std::fs::create_dir_all(&log_dir).unwrap_or_else(|e| {
            die(&if is_zh() {
                format!("创建日志目录失败: {e}")
            } else {
                format!("Failed to create log directory: {e}")
            })
        });

        let xml = render_launchd_plist(&exe_str, &home, &opts);
        std::fs::write(&plist_path, xml).unwrap_or_else(|e| {
            die(&if is_zh() {
                format!("写入 plist 失败: {e}")
            } else {
                format!("Failed to write plist: {e}")
            })
        });

        let gui = current_gui_target().unwrap_or_else(|e| die(&e));
        let svc = format!("{gui}/{LAUNCHD_LABEL}");
        let _ = std::process::Command::new("launchctl")
            .args(["bootout", &svc])
            .output();
        let out = std::process::Command::new("launchctl")
            .args(["bootstrap", &gui, &plist_path.to_string_lossy()])
            .output()
            .unwrap_or_else(|e| {
                die(&if is_zh() {
                    format!("执行 launchctl bootstrap 失败: {e}")
                } else {
                    format!("Failed to run launchctl bootstrap: {e}")
                })
            });
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            die(&if is_zh() {
                format!("launchctl bootstrap 失败: {}", stderr.trim())
            } else {
                format!("launchctl bootstrap failed: {}", stderr.trim())
            });
        }

        if is_zh() {
            println!("✅ 已安装并启用 LaunchAgent：{LAUNCHD_LABEL}");
            println!("   plist：{}", plist_path.display());
            println!("   日志：{}", log_dir.join("sessions-watch.log").display());
            println!(
                "   配置：tool={} interval={}s quiet={}s max_age={}d limit={}",
                opts.tool,
                opts.interval_secs.clamp(10, 86_400),
                opts.quiet_secs,
                opts.max_age_days,
                opts.limit.clamp(1, 200)
            );
            println!("   状态查看：st-cli sessions watch status");
            println!("   卸载服务：st-cli sessions watch uninstall");
        } else {
            println!("✅ Installed and enabled LaunchAgent: {LAUNCHD_LABEL}");
            println!("   plist: {}", plist_path.display());
            println!("   log: {}", log_dir.join("sessions-watch.log").display());
            println!(
                "   config: tool={} interval={}s quiet={}s max_age={}d limit={}",
                opts.tool,
                opts.interval_secs.clamp(10, 86_400),
                opts.quiet_secs,
                opts.max_age_days,
                opts.limit.clamp(1, 200)
            );
            println!("   status: st-cli sessions watch status");
            println!("   uninstall: st-cli sessions watch uninstall");
        }
    }
}

pub(crate) fn watch_uninstall_cmd() {
    #[cfg(not(target_os = "macos"))]
    {
        die(t(
            "sessions watch uninstall currently supports macOS LaunchAgent only",
            "sessions watch uninstall 目前仅支持 macOS LaunchAgent",
        ));
    }

    #[cfg(target_os = "macos")]
    {
        let home = home_dir();
        let plist_path = launch_agent_plist_path(&home);
        if let Ok(gui) = current_gui_target() {
            let svc = format!("{gui}/{LAUNCHD_LABEL}");
            let _ = std::process::Command::new("launchctl")
                .args(["bootout", &svc])
                .output();
        }
        if plist_path.exists() {
            std::fs::remove_file(&plist_path).unwrap_or_else(|e| {
                die(&if is_zh() {
                    format!("删除 plist 失败: {e}")
                } else {
                    format!("Failed to remove plist: {e}")
                })
            });
            if is_zh() {
                println!("✅ 已卸载 LaunchAgent 并删除：{}", plist_path.display());
            } else {
                println!("✅ Uninstalled LaunchAgent and removed: {}", plist_path.display());
            }
        } else {
            println!(
                "{}",
                t(
                    "ℹ️ LaunchAgent plist does not exist (already cleaned up)",
                    "ℹ️ LaunchAgent plist 不存在（已完成停用清理）",
                )
            );
        }
        let state_path = watch_state_path(&watch_state_dir());
        if is_zh() {
            println!(
                "ℹ️ 本地同步账本已保留（再次安装可断点续传）：{}",
                state_path.display()
            );
        } else {
            println!(
                "ℹ️ Local sync ledger preserved (resumable on reinstall): {}",
                state_path.display()
            );
        }
    }
}

pub(crate) fn watch_status_cmd(json_out: bool) {
    let home = home_dir();
    #[cfg(target_os = "macos")]
    let (plist_path_str, plist_exists, loaded) = {
        let plist_path = launch_agent_plist_path(&home);
        let loaded = std::process::Command::new("launchctl")
            .args(["list", LAUNCHD_LABEL])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        (plist_path.display().to_string(), plist_path.exists(), loaded)
    };
    #[cfg(not(target_os = "macos"))]
    let (plist_path_str, plist_exists, loaded) = (String::new(), false, false);

    let state_path = watch_state_path(&watch_state_dir());
    let state = load_state(&state_path);
    let last_tick = state["last_tick_at"].as_u64().unwrap_or(0);
    let total_batches = state["total_synced_batches"].as_u64().unwrap_or(0);
    let total_chunks = state["total_synced_chunks"].as_u64().unwrap_or(0);
    let last_err = state["last_error"].as_str();
    let sessions_map = state["sessions"].as_object();
    let count = sessions_map.map(|m| m.len()).unwrap_or(0);

    let recent: Vec<Value> = sessions_map
        .map(|map| {
            let mut items: Vec<&Value> = map.values().collect();
            items.sort_by(|a, b| {
                b["last_synced_at"]
                    .as_u64()
                    .unwrap_or(0)
                    .cmp(&a["last_synced_at"].as_u64().unwrap_or(0))
            });
            items
                .into_iter()
                .take(5)
                .map(|item| {
                    serde_json::json!({
                        "tool": item["tool"].as_str().unwrap_or(""),
                        "session_id": item["session_id"].as_str().unwrap_or(""),
                        "synced_msgs": item["synced_msgs"].as_u64().unwrap_or(0),
                        "last_file": item["last_file"].as_str().unwrap_or(""),
                        "last_synced_at": item["last_synced_at"].as_u64().unwrap_or(0),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let log_path = Path::new(&home).join(".shutong/logs/sessions-watch.log");
    let log_bytes = std::fs::metadata(&log_path).map(|m| m.len()).ok();

    if json_out {
        let out = serde_json::json!({
            "launch_agent": LAUNCHD_LABEL,
            "loaded": loaded,
            "plist": plist_path_str,
            "plist_exists": plist_exists,
            "state_file": state_path.display().to_string(),
            "last_tick_at": last_tick,
            "tracked_sessions": count,
            "total_synced_batches": total_batches,
            "total_synced_chunks": total_chunks,
            "last_error": last_err,
            "log_file": log_path.display().to_string(),
            "log_bytes": log_bytes,
            "recent_sessions": recent,
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_else(|_| "{}".into()));
        return;
    }

    #[cfg(target_os = "macos")]
    {
        println!(
            "LaunchAgent ({LAUNCHD_LABEL}): {}",
            if loaded {
                t("🟢 loaded", "🟢 已加载")
            } else {
                t("⚪ not loaded", "⚪ 未加载")
            }
        );
        println!(
            "plist: {} ({})",
            plist_path_str,
            if plist_exists {
                t("exists", "存在")
            } else {
                t("not installed", "未安装")
            }
        );
    }
    #[cfg(not(target_os = "macos"))]
    {
        println!(
            "{}",
            t(
                "LaunchAgent: non-macOS platform (check cron/systemd status)",
                "LaunchAgent: 当前平台非 macOS（请以 cron/systemd 状态为准）",
            )
        );
    }

    if is_zh() {
        println!("状态文件: {}", state_path.display());
        println!(
            "最近检查: {} | 跟踪会话: {count} | 累计同步: {total_batches} 批 / {total_chunks} 块 | 最近错误: {}",
            if last_tick == 0 {
                "从未".to_string()
            } else {
                format!("unix:{last_tick}")
            },
            last_err.unwrap_or("无")
        );
    } else {
        println!("State file: {}", state_path.display());
        println!(
            "Last tick: {} | Tracked sessions: {count} | Synced total: {total_batches} batches / {total_chunks} chunks | Last error: {}",
            if last_tick == 0 {
                "never".to_string()
            } else {
                format!("unix:{last_tick}")
            },
            last_err.unwrap_or("none")
        );
    }

    if !recent.is_empty() {
        println!(
            "{}",
            t(
                "Recently synced sessions (up to 5):",
                "最近同步会话（最多 5 条）:",
            )
        );
        for item in &recent {
            println!(
                "  [{}] {} ({} msgs) -> {}",
                item["tool"].as_str().unwrap_or(""),
                item["session_id"].as_str().unwrap_or(""),
                item["synced_msgs"].as_u64().unwrap_or(0),
                item["last_file"].as_str().unwrap_or("")
            );
        }
    }

    if let Some(len) = log_bytes {
        if is_zh() {
            println!("日志: {} ({} 字节)", log_path.display(), len);
        } else {
            println!("Log: {} ({} bytes)", log_path.display(), len);
        }
        if let Ok(txt) = std::fs::read_to_string(&log_path) {
            let lines: Vec<&str> = txt.lines().collect();
            let start = lines.len().saturating_sub(5);
            for l in &lines[start..] {
                println!("  {l}");
            }
        }
    }
}

#[cfg(test)]
mod watch_tests {
    use super::*;
    use std::cell::RefCell;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "st_watch_{tag}_{}_{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn write_codex_rollout(home: &Path, name: &str, turns: usize, cwd: &str) -> PathBuf {
        let dir = home.join(".codex/sessions/2026/12/09");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(format!("rollout-{name}.jsonl"));
        let mut lines = vec![json!({"type": "session_meta", "payload": {"cwd": cwd}}).to_string()];
        for i in 0..turns {
            let role = if i % 2 == 0 { "user" } else { "assistant" };
            lines.push(
                json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": role,
                        "content": [{"type": "input_text", "text": format!("第 {i} 轮测试消息 内容充实足够长")}]
                    }
                })
                .to_string(),
            );
        }
        std::fs::write(&p, lines.join("\n") + "\n").unwrap();
        p
    }

    fn file_mtime_secs(p: &Path) -> u64 {
        p.metadata()
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    #[test]
    fn batch_part_sid_keeps_first_batch_stable() {
        assert_eq!(batch_part_sid("abc-123", 0), "abc-123");
        assert_eq!(batch_part_sid("abc-123", 1), "abc-123-p2");
        assert_eq!(batch_part_sid("abc-123", 2), "abc-123-p3");
    }

    #[test]
    fn watch_skips_active_files_inside_quiet_window_and_syncs_after_quiet() {
        let tmp = TempDir::new("quiet");
        let home = tmp.0.join("home");
        let state = tmp.0.join("state");
        let p = write_codex_rollout(&home, "2026-12-09-q1", 6, "/repo/a");
        let mtime = file_mtime_secs(&p);

        let opts = WatchOptions {
            tool: "codex".into(),
            quiet_secs: 180,
            max_age_days: 7,
            ..Default::default()
        };

        let calls = RefCell::new(Vec::<Value>::new());
        let r1 = run_watch_tick_with(
            &home.to_string_lossy(),
            &state,
            mtime + 30,
            true,
            &opts,
            |body| {
                calls.borrow_mut().push(body);
                Ok(json!({"ok": true, "file": "f1.md", "chunks": 2}))
            },
        );
        assert_eq!(r1.skipped_active, 1);
        assert_eq!(r1.uploaded_sessions, 0);
        assert!(calls.borrow().is_empty(), "静默窗内不得触发上传");

        let r2 = run_watch_tick_with(
            &home.to_string_lossy(),
            &state,
            mtime + 200,
            true,
            &opts,
            |body| {
                calls.borrow_mut().push(body);
                Ok(json!({"ok": true, "file": "f1.md", "chunks": 2}))
            },
        );
        assert_eq!(r2.skipped_active, 0);
        assert_eq!(r2.uploaded_sessions, 1);
        assert_eq!(r2.uploaded_batches, 1);
        assert_eq!(calls.borrow().len(), 1);
        assert_eq!(calls.borrow()[0]["cwd"], "/repo/a");
    }

    #[test]
    fn watch_incremental_growth_only_uploads_changed_or_new_batches() {
        let tmp = TempDir::new("growth");
        let home = tmp.0.join("home");
        let state = tmp.0.join("state");
        let p = write_codex_rollout(&home, "2026-12-09-g1", 20, "/repo/b");
        let mtime = file_mtime_secs(&p);
        let home_s = home.to_string_lossy().to_string();

        let opts = WatchOptions {
            tool: "codex".into(),
            quiet_secs: 60,
            max_age_days: 7,
            ..Default::default()
        };

        // 第 1 轮：20 条 -> 传 1 批 (sid)
        let sids_r1 = RefCell::new(Vec::<String>::new());
        let r1 = run_watch_tick_with(&home_s, &state, mtime + 100, true, &opts, |body| {
            sids_r1.borrow_mut().push(
                body["metadata"]["session_id"]
                    .as_str()
                    .unwrap_or("")
                    .to_string(),
            );
            Ok(json!({"ok": true, "file": "g1.md", "chunks": 3}))
        });
        assert_eq!(r1.uploaded_batches, 1);
        assert_eq!(*sids_r1.borrow(), vec!["rollout-2026-12-09-g1"]);

        // 第 2 轮：文件未改 -> fast-path 跳过，0 次上传
        let calls_r2 = RefCell::new(0usize);
        let r2 = run_watch_tick_with(&home_s, &state, mtime + 200, true, &opts, |_| {
            *calls_r2.borrow_mut() += 1;
            Ok(json!({"ok": true, "file": "g1.md", "chunks": 3}))
        });
        assert_eq!(r2.skipped_unchanged, 1);
        assert_eq!(*calls_r2.borrow(), 0);

        // 第 3 轮：增长到 65 条（第 0 批满 50 条变动 + 新增第 1 批 15 条）
        let p = write_codex_rollout(&home, "2026-12-09-g1", 65, "/repo/b");
        let mtime = file_mtime_secs(&p);
        let sids_r3 = RefCell::new(Vec::<String>::new());
        let r3 = run_watch_tick_with(&home_s, &state, mtime + 100, true, &opts, |body| {
            sids_r3.borrow_mut().push(
                body["metadata"]["session_id"]
                    .as_str()
                    .unwrap_or("")
                    .to_string(),
            );
            Ok(json!({"ok": true, "file": "g1-p.md", "chunks": 4}))
        });
        assert_eq!(r3.uploaded_batches, 2);
        assert_eq!(
            *sids_r3.borrow(),
            vec!["rollout-2026-12-09-g1", "rollout-2026-12-09-g1-p2"]
        );

        // 第 4 轮：继续增长到 80 条 -> 第 0 批满 50 条哈希未变，仅重传 -p2！
        let p = write_codex_rollout(&home, "2026-12-09-g1", 80, "/repo/b");
        let mtime = file_mtime_secs(&p);
        let sids_r4 = RefCell::new(Vec::<String>::new());
        let r4 = run_watch_tick_with(&home_s, &state, mtime + 100, true, &opts, |body| {
            sids_r4.borrow_mut().push(
                body["metadata"]["session_id"]
                    .as_str()
                    .unwrap_or("")
                    .to_string(),
            );
            Ok(json!({"ok": true, "file": "g1-p2.md", "chunks": 5}))
        });
        assert_eq!(r4.uploaded_batches, 1);
        assert_eq!(*sids_r4.borrow(), vec!["rollout-2026-12-09-g1-p2"]);
    }

    #[test]
    fn watch_skips_files_older_than_max_age_days_and_allows_zero_unlimited() {
        let tmp = TempDir::new("age");
        let home = tmp.0.join("home");
        let state = tmp.0.join("state");
        let p = write_codex_rollout(&home, "2026-12-01-old", 6, "/repo/c");
        let mtime = file_mtime_secs(&p);
        let home_s = home.to_string_lossy().to_string();

        let opts_7d = WatchOptions {
            tool: "codex".into(),
            quiet_secs: 60,
            max_age_days: 7,
            ..Default::default()
        };
        let r1 = run_watch_tick_with(
            &home_s,
            &state,
            mtime + 8 * 86_400,
            true,
            &opts_7d,
            |_| Ok(json!({"ok": true, "file": "old.md", "chunks": 1})),
        );
        assert_eq!(r1.skipped_old, 1);
        assert_eq!(r1.uploaded_sessions, 0);

        let opts_unlim = WatchOptions {
            tool: "codex".into(),
            quiet_secs: 60,
            max_age_days: 0,
            ..Default::default()
        };
        let r2 = run_watch_tick_with(
            &home_s,
            &state,
            mtime + 8 * 86_400,
            true,
            &opts_unlim,
            |_| Ok(json!({"ok": true, "file": "old.md", "chunks": 1})),
        );
        assert_eq!(r2.skipped_old, 0);
        assert_eq!(r2.uploaded_sessions, 1);
    }

    #[test]
    fn watch_partial_failure_keeps_retry_without_advancing_mtime() {
        let tmp = TempDir::new("retry");
        let home = tmp.0.join("home");
        let state = tmp.0.join("state");
        let p = write_codex_rollout(&home, "2026-12-09-retry", 70, "/repo/d");
        let mtime = file_mtime_secs(&p);
        let home_s = home.to_string_lossy().to_string();

        let opts = WatchOptions {
            tool: "codex".into(),
            quiet_secs: 60,
            max_age_days: 7,
            ..Default::default()
        };

        // 第 1 轮：第 1 批成功，第 2 批网络失败
        let attempt = RefCell::new(0usize);
        let r1 = run_watch_tick_with(&home_s, &state, mtime + 100, true, &opts, |_| {
            let mut n = attempt.borrow_mut();
            *n += 1;
            if *n == 1 {
                Ok(json!({"ok": true, "file": "part1.md", "chunks": 4}))
            } else {
                Err("内核不可达: timeout".into())
            }
        });
        assert_eq!(r1.failed, 1);
        assert_eq!(r1.uploaded_batches, 1);

        // 验证状态中的 mtime 未推进（仍为 0）
        let saved = load_state(&watch_state_path(&state));
        assert_eq!(
            saved["sessions"]["codex:rollout-2026-12-09-retry"]["mtime"].as_u64(),
            Some(0)
        );

        // 第 2 轮恢复：只补传第 2 批（-p2），不再重传第 1 批！
        let retry_sids = RefCell::new(Vec::<String>::new());
        let r2 = run_watch_tick_with(&home_s, &state, mtime + 160, true, &opts, |body| {
            retry_sids.borrow_mut().push(
                body["metadata"]["session_id"]
                    .as_str()
                    .unwrap_or("")
                    .to_string(),
            );
            Ok(json!({"ok": true, "file": "part2.md", "chunks": 2}))
        });
        assert_eq!(r2.failed, 0);
        assert_eq!(r2.uploaded_batches, 1);
        assert_eq!(*retry_sids.borrow(), vec!["rollout-2026-12-09-retry-p2"]);

        let saved_after = load_state(&watch_state_path(&state));
        assert_eq!(
            saved_after["sessions"]["codex:rollout-2026-12-09-retry"]["mtime"].as_u64(),
            Some(mtime)
        );
    }

    #[test]
    fn watch_plist_rendering_escapes_and_contains_no_secrets() {
        let opts = WatchOptions {
            tool: "all".into(),
            interval_secs: 120,
            quiet_secs: 180,
            max_age_days: 7,
            limit: 50,
            space: Some("sp&demo".into()),
            ..Default::default()
        };
        let xml = render_launchd_plist("/usr/local/bin/st-cli", "/Users/alice", &opts);
        assert!(xml.contains("<string>com.shutong.sessions-watch</string>"));
        assert!(xml.contains("<integer>120</integer>"));
        assert!(xml.contains("<string>--once</string>"));
        assert!(xml.contains("<string>sp&amp;demo</string>"));
        let expected_log = std::path::Path::new("/Users/alice")
            .join(".shutong")
            .join("logs")
            .join("sessions-watch.log")
            .to_string_lossy()
            .to_string();
        assert!(xml.contains(&expected_log));
        assert!(!xml.contains("ST_SHUTONG_TOKEN"));
        assert!(!xml.contains("x-shutong-key"));
    }

    #[test]
    fn watch_clears_last_error_after_healthy_tick() {
        let tmp = TempDir::new("clearerr");
        let home = tmp.0.join("home");
        let state_dir = tmp.0.join("state");
        std::fs::create_dir_all(&home).unwrap();
        let state_path = watch_state_path(&state_dir);
        let mut init = empty_state();
        init["last_tick_at"] = json!(100);
        init["last_error"] = json!("之前的临时网络超时");
        write_state_atomic(&state_path, &init).unwrap();

        let opts = WatchOptions {
            tool: "codex".into(),
            once: false,
            ..Default::default()
        };
        let report = run_watch_tick_with(&home.to_string_lossy(), &state_dir, 200, true, &opts, |_| {
            Ok(json!({"ok": true}))
        });
        assert_eq!(report.failed, 0);
        let saved = load_state(&state_path);
        assert!(saved["last_error"].is_null(), "健康轮次必须清空历史 last_error");
        assert_eq!(saved["last_tick_at"], json!(200));
    }

    #[test]
    #[cfg(unix)]
    fn acquire_watch_lock_reclaims_dead_pid_and_respects_live_pid() {
        let tmp = TempDir::new("lockpid");
        let state_dir = tmp.0.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let lock_path = state_dir.join(LOCK_FILENAME);

        // 1. 活 PID（当前测试进程）占锁时不得抢占
        std::fs::write(&lock_path, format!("{}\n{}", std::process::id(), now_unix_secs())).unwrap();
        assert!(acquire_watch_lock(&state_dir).is_none(), "活进程持锁不得抢占");

        // 2. 死 PID 占锁时（即便刚刚创建未超 600s）应立即回收
        std::fs::write(&lock_path, format!("999999\n{}", now_unix_secs())).unwrap();
        let guard = acquire_watch_lock(&state_dir);
        assert!(guard.is_some(), "死进程锁应立即回收");
        drop(guard);
        assert!(!lock_path.exists());
    }

    #[test]
    fn watch_v2_tailing_50_to_53_borrow_half_line_and_cindy_subformat() {
        let tmp = TempDir::new("tail_48_3");
        let home = tmp.0.join("home");
        let state = tmp.0.join("state");
        let p = write_codex_rollout(&home, "2026-12-10-b50", 50, "/repo/t");
        let home_s = home.to_string_lossy().to_string();
        let opts = WatchOptions {
            tool: "codex".into(),
            quiet_secs: 60,
            max_age_days: 7,
            ..Default::default()
        };
        let make_line = |i: usize| -> String {
            let role = if i % 2 == 0 { "user" } else { "assistant" };
            json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": role,
                    "content": [{"type": "input_text", "text": format!("第 {i} 轮测试消息 内容充实足够长")}]
                }
            })
            .to_string()
        };

        // 第 1 轮：50 条，第 0 批尚未封存
        let m1 = file_mtime_secs(&p);
        let uploads1 = RefCell::new(Vec::<(String, usize)>::new());
        let r1 = run_watch_tick_with(&home_s, &state, m1 + 100, true, &opts, |b| {
            uploads1.borrow_mut().push((
                b["metadata"]["session_id"].as_str().unwrap().to_string(),
                b["messages"].as_array().unwrap().len(),
            ));
            Ok(json!({"ok": true, "file": "2026-12-10-session-codex-b50.md", "chunks": 3}))
        });
        assert_eq!(r1.uploaded_batches, 1);
        assert_eq!(*uploads1.borrow(), vec![("rollout-2026-12-10-b50".into(), 50)]);
        let st1 = load_state(&watch_state_path(&state));
        assert_eq!(st1["sessions"]["codex:rollout-2026-12-10-b50"]["sealed_batches"], 0);

        // 第 2 轮：追加第 51 条 + 半行（无 \n） -> 必须触发 48+3 借回，且半行留待下轮
        let half_tail = "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"input_text\",\"text\":\"尚未刷新换行";
        {
            let mut f = OpenOptions::new().append(true).open(&p).unwrap();
            writeln!(f, "{}", make_line(50)).unwrap();
            write!(f, "{half_tail}").unwrap();
        }
        let m2 = m1 + 200;
        let uploads2 = RefCell::new(Vec::<(String, usize)>::new());
        let r2 = run_watch_tick_with(&home_s, &state, m2 + 100, true, &opts, |b| {
            uploads2.borrow_mut().push((
                b["metadata"]["session_id"].as_str().unwrap().to_string(),
                b["messages"].as_array().unwrap().len(),
            ));
            Ok(json!({"ok": true, "file": "b50.md", "chunks": 3}))
        });
        assert_eq!(r2.uploaded_batches, 2, "50->51 必须拆成 48+3: {uploads2:?}");
        assert_eq!(
            *uploads2.borrow(),
            vec![
                ("rollout-2026-12-10-b50".into(), 48),
                ("rollout-2026-12-10-b50-p2".into(), 3),
            ]
        );

        // 第 3 轮：补齐换行并再追加到 53 条 -> 第 0 批封存(50)，-p2 传 3 条
        {
            let mut f = OpenOptions::new().append(true).open(&p).unwrap();
            writeln!(
                f,
                " 的完整消息正文\"}}]}}}}\n{}",
                make_line(52)
            )
            .unwrap();
        }
        let m3 = m2 + 200;
        let uploads3 = RefCell::new(Vec::<(String, usize)>::new());
        let r3 = run_watch_tick_with(&home_s, &state, m3 + 100, true, &opts, |b| {
            uploads3.borrow_mut().push((
                b["metadata"]["session_id"].as_str().unwrap().to_string(),
                b["messages"].as_array().unwrap().len(),
            ));
            Ok(json!({"ok": true, "file": "b50.md", "chunks": 3}))
        });
        assert_eq!(r3.uploaded_batches, 2);
        assert_eq!(
            *uploads3.borrow(),
            vec![
                ("rollout-2026-12-10-b50".into(), 50),
                ("rollout-2026-12-10-b50-p2".into(), 3),
            ]
        );
        let st3 = load_state(&watch_state_path(&state));
        let sess_entry = &st3["sessions"]["codex:rollout-2026-12-10-b50"];
        assert_eq!(sess_entry["sealed_batches"], 1);
        assert_eq!(sess_entry["sealed_tail_2"].as_array().unwrap().len(), 2);

        // 第 4 轮：继续增量追加第 54 条 -> 第 0 批已封存零改动，只增传 -p2 (4 条)！
        {
            let mut f = OpenOptions::new().append(true).open(&p).unwrap();
            writeln!(f, "{}", make_line(53)).unwrap();
        }
        let m4 = m3 + 200;
        let uploads4 = RefCell::new(Vec::<(String, usize)>::new());
        let _ = run_watch_tick_with(&home_s, &state, m4 + 100, true, &opts, |b| {
            uploads4.borrow_mut().push((
                b["metadata"]["session_id"].as_str().unwrap().to_string(),
                b["messages"].as_array().unwrap().len(),
            ));
            Ok(json!({"ok": true, "file": "b50-p2.md", "chunks": 1}))
        });
        assert_eq!(
            *uploads4.borrow(),
            vec![("rollout-2026-12-10-b50-p2".into(), 4)]
        );
    }

    #[test]
    fn watch_v2_tailing_cindy_truncate_and_failed_mtime_cooldown() {
        let tmp = TempDir::new("tail_fail");
        let home = tmp.0.join("home");
        let state = tmp.0.join("state");
        let pi_dir = home.join("Library/Application Support/Cindy/pi-agent-home/sessions");
        std::fs::create_dir_all(&pi_dir).unwrap();
        let cp = pi_dir.join("2026-12-10_cindy1.jsonl");
        let mut init_lines = vec![json!({"type": "session", "id": "cindy1", "cwd": "/repo/cindy"}).to_string()];
        for i in 0..3 {
            let role = if i % 2 == 0 { "user" } else { "assistant" };
            init_lines.push(
                json!({"type": "message", "message": {"role": role, "content": [{"type": "text", "text": format!("cindy 消息 {i} 内容足够长")}]}})
                    .to_string(),
            );
        }
        std::fs::write(&cp, init_lines.join("\n") + "\n").unwrap();
        let home_s = home.to_string_lossy().to_string();

        let opts = WatchOptions {
            tool: "cindy".into(),
            quiet_secs: 60,
            max_age_days: 7,
            ..Default::default()
        };
        let m1 = file_mtime_secs(&cp);
        let r1 = run_watch_tick_with(&home_s, &state, m1 + 100, true, &opts, |_| {
            Ok(json!({"ok": true, "file": "c1.md", "chunks": 2}))
        });
        assert_eq!(r1.uploaded_sessions, 1);
        let st = load_state(&watch_state_path(&state));
        assert_eq!(st["sessions"]["cindy:2026-12-10_cindy1"]["subformat"], "pi");

        // 截断重写文件触发 prefix_hash / size 回退全量重读，且连续 3 轮全败后进入 failed_mtime 冷却
        let truncated = [
            json!({"type": "session", "id": "cindy1", "cwd": "/repo/cindy"}).to_string(),
            json!({"type": "message", "message": {"role": "user", "content": [{"type": "text", "text": "重置后的第一条消息内容"}]}}).to_string(),
            json!({"type": "message", "message": {"role": "assistant", "content": [{"type": "text", "text": "重置后的第二条消息内容"}]}}).to_string(),
            json!({"type": "message", "message": {"role": "user", "content": [{"type": "text", "text": "重置后的第三条消息内容"}]}}).to_string(),
        ]
        .join("\n")
            + "\n";
        std::fs::write(&cp, truncated).unwrap();
        let m_fail = file_mtime_secs(&cp);

        for t in 1..=3u64 {
            let rf = run_watch_tick_with(&home_s, &state, m_fail + 100 + t * 10, true, &opts, |_| {
                Err("network timeout".into())
            });
            assert_eq!(rf.failed, 1);
        }
        let calls_4 = RefCell::new(0usize);
        let r_cool = run_watch_tick_with(&home_s, &state, m_fail + 200, true, &opts, |_| {
            *calls_4.borrow_mut() += 1;
            Ok(json!({"ok": true}))
        });
        assert_eq!(r_cool.skipped_failed, 1);
        assert_eq!(*calls_4.borrow(), 0, "failed_mtime 未变时必须跳过不再重复解析报错");

        // force 可显式突破 failed_mtime 冷却重传
        let mut force_opts = opts;
        force_opts.force = true;
        let r_force = run_watch_tick_with(&home_s, &state, m_fail + 220, true, &force_opts, |_| {
            Ok(json!({"ok": true, "file": "c1.md", "chunks": 2}))
        });
        assert_eq!(r_force.uploaded_sessions, 1);
    }

    #[test]
    fn watch_v2_migration_prefix_mismatch_cap1001_corrupt_state_and_sqlite_tick() {
        let dir = TempDir::new("phase2b_watch_edge");
        let home = dir.0.join("home");
        let state = dir.0.join("state");
        let codex_dir = home.join(".codex/sessions/2026/12/14");
        let zdb_dir = home.join(".zcode/cli/db");
        std::fs::create_dir_all(&codex_dir).unwrap();
        std::fs::create_dir_all(&zdb_dir).unwrap();
        let home_s = home.to_string_lossy().to_string();

        let make_line = |idx: usize| -> String {
            json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": if idx % 2 == 0 { "user" } else { "assistant" },
                    "content": [{"type": "input_text", "text": format!("边界用例第 {idx:04} 条完整对话文本用于测试")}]
                }
            })
            .to_string()
        };

        // 1) v1 -> v2 自动迁移 + prefix_hash 失配强制 full_reset
        let fp = codex_dir.join("rollout-2026-12-14-mig.jsonl");
        let lines: Vec<String> = (0..4).map(make_line).collect();
        std::fs::write(&fp, lines.join("\n") + "\n").unwrap();
        let (dev, ino, size0) = file_dev_ino_size(&fp).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            watch_state_path(&state),
            json!({
                "version": 1,
                "sessions": {
                    "codex:rollout-2026-12-14-mig": {
                        "tool": "codex",
                        "sid": "rollout-2026-12-14-mig",
                        "mtime": 100,
                        "size": 10,
                        "byte_offset": size0,
                        "dev": dev,
                        "ino": ino,
                        "prefix_hash": "sha256:0000000000000000",
                        "sealed_batches": 0
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let opts = WatchOptions {
            tool: "codex".into(),
            quiet_secs: 60,
            max_age_days: 7,
            ..Default::default()
        };
        let m1 = file_mtime_secs(&fp);
        let uploads_mig = RefCell::new(Vec::<usize>::new());
        let rm = run_watch_tick_with(&home_s, &state, m1 + 100, true, &opts, |b| {
            uploads_mig.borrow_mut().push(b["messages"].as_array().unwrap().len());
            Ok(json!({"ok": true, "file": "mig.md", "chunks": 4}))
        });
        assert_eq!(rm.uploaded_sessions, 1, "prefix_hash 失配必须回退 full_reset 重传");
        assert_eq!(*uploads_mig.borrow(), vec![4]);
        let migrated = load_state(&watch_state_path(&state));
        assert_eq!(migrated["version"], 2);
        let _ = std::fs::remove_file(&fp);

        // 2) 自定义封顶 max_batches=20 (1000 -> 1001): 第 19 批保持 50 条不缩成 48 条，tail_pending_msgs 封顶 50 条且记录显式截断告警
        let cap_fp = codex_dir.join("rollout-2026-12-14-cap1000.jsonl");
        let lines1000: Vec<String> = (0..1000).map(make_line).collect();
        std::fs::write(&cap_fp, lines1000.join("\n") + "\n").unwrap();
        let m_cap1 = file_mtime_secs(&cap_fp);
        let uploads_c1 = RefCell::new(Vec::<(String, usize)>::new());
        let rc1 = run_watch_tick_with_cap(&home_s, &state, m_cap1 + 100, true, &opts, 20, |b| {
            uploads_c1.borrow_mut().push((
                b["metadata"]["session_id"].as_str().unwrap().to_string(),
                b["messages"].as_array().unwrap().len(),
            ));
            Ok(json!({"ok": true, "file": "cap.md", "chunks": 5}))
        });
        assert_eq!(rc1.uploaded_batches, 20);
        assert_eq!(uploads_c1.borrow().last().unwrap().1, 50);

        // 追加第 1001 条
        {
            let mut f = OpenOptions::new().append(true).open(&cap_fp).unwrap();
            writeln!(f, "{}", make_line(1000)).unwrap();
        }
        let m_cap2 = file_mtime_secs(&cap_fp);
        let uploads_c2 = RefCell::new(0usize);
        let rc2 = run_watch_tick_with_cap(&home_s, &state, m_cap2 + 100, true, &opts, 20, |_| {
            *uploads_c2.borrow_mut() += 1;
            Ok(json!({"ok": true}))
        });
        assert_eq!(*uploads_c2.borrow(), 0, "1000->1001 封顶后不得把第 19 批重拆成 48 条重传");
        assert_eq!(rc2.skipped_unchanged, 1);
        assert!(
            rc2.details.iter().any(|d| d.contains("reached max 20 batches")),
            "reaching cap must emit an explicit truncation warning: {:?}",
            rc2.details
        );
        let st_cap = load_state(&watch_state_path(&state));
        let cap_entry = &st_cap["sessions"]["codex:rollout-2026-12-14-cap1000"];
        assert_eq!(cap_entry["sealed_batches"], 19);
        assert_eq!(cap_entry["tail_pending_msgs"].as_array().unwrap().len(), 50);
        let _ = std::fs::remove_file(&cap_fp);

        // 3) 损坏状态（sealed_batches=1 但 tail_pending_msgs=1）：安全 full_reset 保留全部 51 条
        let cor_fp = codex_dir.join("rollout-2026-12-14-corrupt.jsonl");
        let lines51: Vec<String> = (0..51).map(make_line).collect();
        std::fs::write(&cor_fp, lines51.join("\n") + "\n").unwrap();
        let (c_dev, c_ino, c_size) = file_dev_ino_size(&cor_fp).unwrap();
        // 计算与当前文件等长但被篡改 tail_pending 的状态（直接借 tail_read 获取合法 hash 后故意写坏 tail_pending）
        let tr_real = tail_read_append_only(&cor_fp, "codex", &Value::Null).unwrap();
        {
            let mut st_cor = load_state(&watch_state_path(&state));
            st_cor["sessions"]["codex:rollout-2026-12-14-corrupt"] = json!({
                "tool": "codex",
                "sid": "rollout-2026-12-14-corrupt",
                "file": cor_fp.to_string_lossy(),
                "dev": c_dev,
                "ino": c_ino,
                "byte_offset": c_size,
                "prefix_hash": tr_real.prefix_hash,
                "subformat": "codex",
                "sealed_batches": 1,
                "sealed_tail_2": [ {"role":"user","content":"s1"}, {"role":"assistant","content":"s2"} ],
                "tail_pending_msgs": [ {"role":"user","content":"only1"} ],
                "part_dates": {},
                "mtime": 1,
                "size": 1,
                "synced_msgs": 51,
                "batch_hashes": {},
                "state": "current",
                "fail_count": 0,
                "failed_mtime": 0,
                "last_synced_at": 1,
                "last_file": ""
            });
            write_state_atomic(&watch_state_path(&state), &st_cor).unwrap();
        }
        let m_cor = file_mtime_secs(&cor_fp);
        let uploads_cor = RefCell::new(Vec::<(String, usize)>::new());
        let r_cor = run_watch_tick_with(&home_s, &state, m_cor + 100, true, &opts, |b| {
            uploads_cor.borrow_mut().push((
                b["metadata"]["session_id"].as_str().unwrap().to_string(),
                b["messages"].as_array().unwrap().len(),
            ));
            Ok(json!({"ok": true, "file": "cor.md", "chunks": 4}))
        });
        assert_eq!(r_cor.uploaded_batches, 2);
        assert_eq!(
            *uploads_cor.borrow(),
            vec![
                ("rollout-2026-12-14-corrupt".into(), 48),
                ("rollout-2026-12-14-corrupt-p2".into(), 3),
            ],
            "异常状态必须回退字节 0 重算为 48+3 全量保留 51 条"
        );
        let _ = std::fs::remove_file(&cor_fp);

        // 4) 端到端 ZCode sqlite:// watch tick（size==0 + time_updated 推进触发增量同步）
        let zdb = zdb_dir.join("db.sqlite");
        {
            let c = rusqlite::Connection::open(&zdb).unwrap();
            c.execute_batch(
                "CREATE TABLE session (id TEXT PRIMARY KEY, parent_id TEXT, directory TEXT, time_created INTEGER, time_updated INTEGER, time_deleted INTEGER);
                 CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT, sequence INTEGER);
                 CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT, sequence INTEGER);
                 INSERT INTO session VALUES ('zs1', NULL, '/repo/z', 1765000000000, 1765000100000, NULL);
                 INSERT INTO message VALUES ('zm1', 'zs1', 1000, 1000, '{\"role\":\"user\"}', 1);
                 INSERT INTO part VALUES ('zp1', 'zm1', 'zs1', 1000, 1000, '{\"type\":\"text\",\"text\":\"ZCode SQLite watch 首轮第一问\"}', 0);
                 INSERT INTO message VALUES ('zm2', 'zs1', 2000, 2000, '{\"role\":\"assistant\"}', 2);
                 INSERT INTO part VALUES ('zp2', 'zm2', 'zs1', 2000, 2000, '{\"type\":\"text\",\"text\":\"ZCode SQLite watch 首轮第一答\"}', 0);
                 INSERT INTO message VALUES ('zm3', 'zs1', 3000, 3000, '{\"role\":\"user\"}', 3);
                 INSERT INTO part VALUES ('zp3', 'zm3', 'zs1', 3000, 3000, '{\"type\":\"text\",\"text\":\"ZCode SQLite watch 首轮第二问\"}', 0);",
            )
            .unwrap();
        }
        let zopts = WatchOptions {
            tool: "zcode".into(),
            quiet_secs: 60,
            max_age_days: 0,
            ..Default::default()
        };
        let z_uploads = RefCell::new(Vec::<usize>::new());
        let rz1 = run_watch_tick_with(&home_s, &state, 1_765_000_300, true, &zopts, |b| {
            z_uploads.borrow_mut().push(b["messages"].as_array().unwrap().len());
            Ok(json!({"ok": true, "file": "z.md", "chunks": 3}))
        });
        assert_eq!(rz1.uploaded_sessions, 1);
        assert_eq!(*z_uploads.borrow(), vec![3]);
        // mtime 未变跳过
        let rz_idle = run_watch_tick_with(&home_s, &state, 1_765_000_400, true, &zopts, |_| {
            Ok(json!({"ok": true}))
        });
        assert_eq!(rz_idle.skipped_unchanged, 1);
        // DB 新增消息并推进 time_updated -> 触发第 2 次同步
        {
            let c = rusqlite::Connection::open(&zdb).unwrap();
            c.execute_batch(
                "UPDATE session SET time_updated = 1765000500000 WHERE id = 'zs1';
                 INSERT INTO message VALUES ('zm4', 'zs1', 4000, 4000, '{\"role\":\"assistant\"}', 4);
                 INSERT INTO part VALUES ('zp4', 'zm4', 'zs1', 4000, 4000, '{\"type\":\"text\",\"text\":\"ZCode SQLite watch 增量续写回复\"}', 0);",
            )
            .unwrap();
        }
        let z_uploads2 = RefCell::new(Vec::<usize>::new());
        let rz2 = run_watch_tick_with(&home_s, &state, 1_765_000_700, true, &zopts, |b| {
            z_uploads2.borrow_mut().push(b["messages"].as_array().unwrap().len());
            Ok(json!({"ok": true, "file": "z.md", "chunks": 4}))
        });
        assert_eq!(rz2.uploaded_sessions, 1);
        assert_eq!(*z_uploads2.borrow(), vec![4]);
    }

    #[test]
    fn stop_hook_yield_to_watch_matrix() {
        let dir = TempDir::new("stop_hook_yield");
        let home = dir.0.join("home");
        let st_dir = dir.0.join("state");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&st_dir).unwrap();
        let home_s = home.to_string_lossy().to_string();
        let now = 1_765_100_000u64;

        // 1) 无 plist 且无活跃 daemon -> 不避让
        assert!(!watch_covers_tool_for_stop_hook(&home_s, &st_dir, "zcode", now, false));

        // 2) plist --tool codex：只覆盖 codex，不覆盖 zcode
        let la_dir = home.join("Library/LaunchAgents");
        std::fs::create_dir_all(&la_dir).unwrap();
        let plist = la_dir.join(format!("{LAUNCHD_LABEL}.plist"));
        let opts_codex = WatchOptions { tool: "codex".into(), ..Default::default() };
        std::fs::write(&plist, render_launchd_plist("/bin/st-cli", &home_s, &opts_codex)).unwrap();
        assert!(watch_covers_tool_for_stop_hook(&home_s, &st_dir, "codex", now, false));
        assert!(!watch_covers_tool_for_stop_hook(&home_s, &st_dir, "zcode", now, false));

        // 3) plist --tool all：覆盖全工具；ST_HOOK_STOP_FORCE=1 可显式绕过
        let opts_all = WatchOptions { tool: "all".into(), ..Default::default() };
        std::fs::write(&plist, render_launchd_plist("/bin/st-cli", &home_s, &opts_all)).unwrap();
        assert!(watch_covers_tool_for_stop_hook(&home_s, &st_dir, "zcode", now, false));
        assert!(!watch_covers_tool_for_stop_hook(&home_s, &st_dir, "zcode", now, true));
        let _ = std::fs::remove_file(&plist);

        // 4) 前台常驻 watch（daemon: true 且 <=900s 活跃心跳）按 watch_tool 避让；超时或 --once 不避让
        let opts_daemon = WatchOptions { tool: "zcode".into(), once: false, ..Default::default() };
        let _ = run_watch_tick_with(&home_s, &st_dir, now - 120, true, &opts_daemon, |_| Ok(json!({"ok": true})));
        assert!(watch_covers_tool_for_stop_hook(&home_s, &st_dir, "zcode", now, false));
        assert!(!watch_covers_tool_for_stop_hook(&home_s, &st_dir, "codex", now, false));
        assert!(!watch_covers_tool_for_stop_hook(&home_s, &st_dir, "zcode", now + 1000, false));

        let opts_once = WatchOptions { tool: "all".into(), once: true, ..Default::default() };
        let _ = run_watch_tick_with(&home_s, &st_dir, now, true, &opts_once, |_| Ok(json!({"ok": true})));
        assert!(!watch_covers_tool_for_stop_hook(&home_s, &st_dir, "zcode", now + 5, false));
    }

    #[test]
    fn watch_syncs_past_1000_messages_with_default_cap() {
        let dir = TempDir::new("watch_past_1000");
        let home = dir.0.join("home");
        let state = dir.0.join("state");
        let codex_dir = home.join(".codex/sessions/2026/12/27");
        std::fs::create_dir_all(&codex_dir).unwrap();
        std::fs::create_dir_all(&state).unwrap();

        let make_line = |i: usize| -> String {
            let role = if i % 2 == 0 { "user" } else { "assistant" };
            serde_json::json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": role,
                    "content": [{ "type": "input_text", "text": format!("msg #{i:04} beyond legacy cap") }]
                }
            })
            .to_string()
        };

        let fp = codex_dir.join("rollout-2026-12-27-long.jsonl");
        let lines: Vec<String> = (0..1060).map(make_line).collect();
        std::fs::write(&fp, lines.join("\n") + "\n").unwrap();
        let mtime = file_mtime_secs(&fp);

        let home_s = home.to_string_lossy().to_string();
        let opts = WatchOptions {
            tool: "codex".into(),
            quiet_secs: 0,
            max_age_days: 30,
            ..Default::default()
        };
        let uploads = RefCell::new(Vec::<(String, usize)>::new());
        let rep = run_watch_tick_with(&home_s, &state, mtime + 100, true, &opts, |b| {
            uploads.borrow_mut().push((
                b["metadata"]["session_id"].as_str().unwrap().to_string(),
                b["messages"].as_array().unwrap().len(),
            ));
            Ok(json!({"ok": true, "file": "long.md", "chunks": 4}))
        });

        assert_eq!(rep.uploaded_sessions, 1);
        assert_eq!(rep.uploaded_batches, 22);
        let up = uploads.borrow();
        assert_eq!(up[20], ("rollout-2026-12-27-long-p21".to_string(), 50));
        assert_eq!(up[21], ("rollout-2026-12-27-long-p22".to_string(), 10));

        let st = load_state(&watch_state_path(&state));
        let entry = &st["sessions"]["codex:rollout-2026-12-27-long"];
        assert_eq!(entry["synced_msgs"], 1060);
        assert_eq!(entry["sealed_batches"], 21);
        assert_eq!(entry["tail_pending_msgs"].as_array().unwrap().len(), 10);
        assert_eq!(entry["max_batches_cap"], MAX_BATCHES_PER_SESSION);
    }

    #[test]
    fn watch_backfills_legacy_1000_capped_session_without_reuploading_old_batches() {
        let dir = TempDir::new("watch_legacy_backfill");
        let home = dir.0.join("home");
        let state = dir.0.join("state");
        let codex_dir = home.join(".codex/sessions/2026/12/27");
        std::fs::create_dir_all(&codex_dir).unwrap();
        std::fs::create_dir_all(&state).unwrap();

        let make_line = |i: usize| -> String {
            let role = if i % 2 == 0 { "user" } else { "assistant" };
            serde_json::json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": role,
                    "content": [{ "type": "input_text", "text": format!("legacy backfill msg #{i:04}") }]
                }
            })
            .to_string()
        };

        let fp = codex_dir.join("rollout-2026-12-27-legacy1000.jsonl");
        let lines: Vec<String> = (0..1060).map(make_line).collect();
        std::fs::write(&fp, lines.join("\n") + "\n").unwrap();
        let (dev, ino, size) = file_dev_ino_size(&fp).unwrap();
        let mtime = file_mtime_secs(&fp);

        // Pre-compute hashes for batches 0..20 (first 1000 messages) just like legacy 1000-capped state
        let all_msgs = session_scan::parse_session_all_by_tool("codex", &fp);
        assert_eq!(all_msgs.len(), 1060);
        let first_1000_batches = session_scan::split_session_batches(&all_msgs[..1000], 50);
        assert_eq!(first_1000_batches.len(), 20);
        let mut legacy_hashes = serde_json::Map::new();
        for (idx, b) in first_1000_batches.iter().enumerate() {
            legacy_hashes.insert(idx.to_string(), json!(hash_batch(b)));
        }

        // Seed legacy v2 state (no max_batches_cap, byte_offset at EOF, synced_msgs == 1000)
        let seed_state = json!({
            "version": 2,
            "sessions": {
                "codex:rollout-2026-12-27-legacy1000": {
                    "tool": "codex",
                    "session_id": "rollout-2026-12-27-legacy1000",
                    "file": fp.to_string_lossy(),
                    "dev": dev,
                    "ino": ino,
                    "byte_offset": size,
                    "prefix_hash": "",
                    "subformat": "codex",
                    "sealed_batches": 0,
                    "sealed_tail_2": [],
                    "tail_pending_msgs": [],
                    "part_dates": {},
                    "mtime": mtime,
                    "size": size,
                    "synced_msgs": 1000,
                    "batch_hashes": legacy_hashes,
                    "state": "current",
                    "fail_count": 0,
                    "failed_mtime": 0,
                    "last_synced_at": mtime,
                    "last_file": "legacy.md"
                }
            }
        });
        std::fs::write(
            watch_state_path(&state),
            serde_json::to_string_pretty(&seed_state).unwrap(),
        )
        .unwrap();

        let home_s = home.to_string_lossy().to_string();
        let opts = WatchOptions {
            tool: "codex".into(),
            quiet_secs: 0,
            max_age_days: 30,
            ..Default::default()
        };
        let uploads = RefCell::new(Vec::<(String, usize)>::new());
        let rep = run_watch_tick_with(&home_s, &state, mtime + 100, true, &opts, |b| {
            uploads.borrow_mut().push((
                b["metadata"]["session_id"].as_str().unwrap().to_string(),
                b["messages"].as_array().unwrap().len(),
            ));
            Ok(json!({"ok": true, "file": "legacy.md", "chunks": 4}))
        });

        assert_eq!(rep.uploaded_sessions, 1);
        assert_eq!(rep.uploaded_batches, 2, "must only upload batches 20 & 21 without re-uploading 0..19");
        assert_eq!(
            *uploads.borrow(),
            vec![
                ("rollout-2026-12-27-legacy1000-p21".to_string(), 50),
                ("rollout-2026-12-27-legacy1000-p22".to_string(), 10),
            ]
        );

        let st = load_state(&watch_state_path(&state));
        let entry = &st["sessions"]["codex:rollout-2026-12-27-legacy1000"];
        assert_eq!(entry["synced_msgs"], 1060);
        assert_eq!(entry["sealed_batches"], 21);
        assert_eq!(entry["tail_pending_msgs"].as_array().unwrap().len(), 10);
        assert_eq!(entry["max_batches_cap"], MAX_BATCHES_PER_SESSION);

        // Next tick with same mtime/size must hit fast skipped_unchanged
        let rep2 = run_watch_tick_with(&home_s, &state, mtime + 200, true, &opts, |_| {
            panic!("subsequent unchanged tick must not upload");
        });
        assert_eq!(rep2.skipped_unchanged, 1);
        assert_eq!(rep2.uploaded_batches, 0);
    }

    #[test]
    fn watch_checkpoint_unchanged_seals_large_tail_window() {
        let dir = TempDir::new("watch_seal_unchanged");
        let home = dir.0.join("home");
        let state = dir.0.join("state");
        let codex_dir = home.join(".codex/sessions/2026/12/27");
        std::fs::create_dir_all(&codex_dir).unwrap();
        std::fs::create_dir_all(&state).unwrap();

        let make_line = |i: usize| -> String {
            let role = if i % 2 == 0 { "user" } else { "assistant" };
            serde_json::json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": role,
                    "content": [{ "type": "input_text", "text": format!("seal unchanged msg #{i:04}") }]
                }
            })
            .to_string()
        };

        let fp = codex_dir.join("rollout-2026-12-27-seal.jsonl");
        let lines: Vec<String> = (0..1000).map(make_line).collect();
        std::fs::write(&fp, lines.join("\n") + "\n").unwrap();
        let (dev, ino, size) = file_dev_ino_size(&fp).unwrap();
        let mtime = file_mtime_secs(&fp);

        // Pre-populate hashes for all 20 batches, but set mtime=0 so tail_read runs full_reset
        // and changed_indices.is_empty() triggers checkpoint_unchanged.
        let all_msgs = session_scan::parse_session_all_by_tool("codex", &fp);
        let batches = session_scan::split_session_batches(&all_msgs, 50);
        let mut hashes = serde_json::Map::new();
        for (idx, b) in batches.iter().enumerate() {
            hashes.insert(idx.to_string(), json!(hash_batch(b)));
        }
        let seed_state = json!({
            "version": 2,
            "sessions": {
                "codex:rollout-2026-12-27-seal": {
                    "tool": "codex",
                    "session_id": "rollout-2026-12-27-seal",
                    "file": fp.to_string_lossy(),
                    "dev": dev,
                    "ino": ino,
                    "byte_offset": 0,
                    "prefix_hash": "",
                    "subformat": "codex",
                    "sealed_batches": 0,
                    "sealed_tail_2": [],
                    "tail_pending_msgs": [],
                    "part_dates": {},
                    "mtime": 0,
                    "size": size,
                    "synced_msgs": 1000,
                    "batch_hashes": hashes,
                    "state": "current",
                    "fail_count": 0,
                    "failed_mtime": 0,
                    "last_synced_at": mtime,
                    "last_file": "seal.md",
                    "max_batches_cap": MAX_BATCHES_PER_SESSION
                }
            }
        });
        std::fs::write(
            watch_state_path(&state),
            serde_json::to_string_pretty(&seed_state).unwrap(),
        )
        .unwrap();

        let home_s = home.to_string_lossy().to_string();
        let opts = WatchOptions {
            tool: "codex".into(),
            quiet_secs: 0,
            max_age_days: 30,
            ..Default::default()
        };
        let rep = run_watch_tick_with(&home_s, &state, mtime + 100, true, &opts, |_| {
            panic!("unchanged batches must not upload");
        });
        assert_eq!(rep.skipped_unchanged, 1);

        let st = load_state(&watch_state_path(&state));
        let entry = &st["sessions"]["codex:rollout-2026-12-27-seal"];
        assert_eq!(entry["sealed_batches"], 19);
        assert_eq!(entry["tail_pending_msgs"].as_array().unwrap().len(), 50);
    }
}
