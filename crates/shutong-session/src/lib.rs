//! + 会话扫描/解析共享库——内核（autoimport/scan/batch API）与 st-cli 薄客户端
//!（远端 Stop 钩子、sessions push 与增量 watch）双端同源。
//! 作为工作区共享库 `shutong-session` 提供，供内核与 CLI 复用；严禁反向依赖应用包。
use rusqlite::OpenFlags;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::path::Path;

const MSG_MAX_CHARS: usize = 3000;
const SINGLE_BATCH_MAX: usize = 50;
pub const MAX_JSONL_LINE_BYTES: usize = 10 * 1024 * 1024;

#[allow(dead_code)]
pub struct BoundedLine {
    pub text: String,
    pub raw_len: usize,
    pub terminated: bool,
    pub oversized: bool,
}

/// 带单行 10 MiB 内存护栏与终止 `\n` 检测的行读取器；超长行安全丢弃到下一个 `\n`，不触发 OOM。
/// 可选同时将完整吞入的字节喂入流式 `Sha256`（仅在返回 `terminated == true` 时保证流对齐）。
#[allow(dead_code)]
pub fn read_bounded_line(
    reader: &mut impl BufRead,
    mut hasher: Option<&mut Sha256>,
) -> std::io::Result<Option<BoundedLine>> {
    let mut buf: Vec<u8> = Vec::new();
    let mut raw_len: usize = 0;
    let mut oversized = false;
    loop {
        let avail = reader.fill_buf()?;
        if avail.is_empty() {
            if raw_len == 0 {
                return Ok(None);
            }
            let text = if oversized {
                String::new()
            } else {
                String::from_utf8_lossy(&buf).into_owned()
            };
            return Ok(Some(BoundedLine {
                text,
                raw_len,
                terminated: false,
                oversized,
            }));
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            let chunk = &avail[..=pos];
            raw_len += chunk.len();
            if let Some(h) = hasher.as_deref_mut() {
                h.update(chunk);
            }
            if !oversized && buf.len() + chunk.len() <= MAX_JSONL_LINE_BYTES {
                buf.extend_from_slice(chunk);
            } else {
                oversized = true;
                buf.clear();
            }
            let consume_len = chunk.len();
            reader.consume(consume_len);
            let text = if oversized {
                String::new()
            } else {
                String::from_utf8_lossy(&buf).into_owned()
            };
            return Ok(Some(BoundedLine {
                text,
                raw_len,
                terminated: true,
                oversized,
            }));
        }
        let n = avail.len();
        raw_len += n;
        if let Some(h) = hasher.as_deref_mut() {
            h.update(avail);
        }
        if !oversized && buf.len() + n <= MAX_JSONL_LINE_BYTES {
            buf.extend_from_slice(avail);
        } else {
            oversized = true;
            buf.clear();
        }
        reader.consume(n);
    }
}

/// 将 13 位毫秒或 10 位秒时间戳统一归一为 Unix 秒。
#[allow(dead_code)]
pub fn norm_unix_secs(ts: i64) -> u64 {
    if ts > 10_000_000_000 {
        (ts / 1000) as u64
    } else {
        ts.max(0) as u64
    }
}

/// 解析 `sqlite://<db_path>#<session_id>` 合成定位符，返回 `(db_path, raw_session_id)`。
#[allow(dead_code)]
pub fn parse_sqlite_uri(raw: &str) -> Option<(&str, &str)> {
    let rest = raw.trim().strip_prefix("sqlite://")?;
    let (db_path, sid) = rest.rsplit_once('#')?;
    if db_path.is_empty() || sid.is_empty() {
        return None;
    }
    Some((db_path, sid))
}

#[allow(dead_code)]
fn normalize_sqlite_sid(tool: &str, raw_id: &str) -> String {
    if tool == "zcode" && !raw_id.starts_with("model-io-") {
        format!("model-io-{raw_id}")
    } else {
        raw_id.to_string()
    }
}

fn pct_encode_file_uri(path: &str) -> String {
    let mut out = String::with_capacity(path.len() + 16);
    for b in path.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' | b':' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 严格只读打开外部 SQLite 库（先直开 RO + `query_only`，探测受阻时退回 `immutable=1`），绝不产生 `-wal`/`-shm`。
fn open_sqlite_readonly(path: &Path) -> Result<rusqlite::Connection, String> {
    let ro_flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let probe = |c: &rusqlite::Connection| -> bool {
        let _ = c.execute_batch("PRAGMA query_only = ON; PRAGMA busy_timeout = 1000;");
        c.query_row("SELECT COUNT(*) FROM sqlite_master", [], |r| r.get::<_, i64>(0))
            .is_ok()
    };
    if let Ok(c) = rusqlite::Connection::open_with_flags(path, ro_flags) {
        if probe(&c) {
            return Ok(c);
        }
    }
    let uri = format!(
        "file:{}?mode=ro&immutable=1",
        pct_encode_file_uri(&path.to_string_lossy())
    );
    let uri_flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_URI
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = rusqlite::Connection::open_with_flags(&uri, uri_flags)
        .map_err(|e| format!("只读打开 SQLite 失败: {e}"))?;
    let _ = conn.execute_batch("PRAGMA query_only = ON;");
    conn.query_row("SELECT COUNT(*) FROM sqlite_master", [], |r| r.get::<_, i64>(0))
        .map_err(|e| format!("只读探测 SQLite 失败: {e}"))?;
    Ok(conn)
}

fn sqlite_table_exists_scan(conn: &rusqlite::Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1 LIMIT 1",
        [table],
        |_| Ok(true),
    )
    .unwrap_or(false)
}

fn resolve_sqlite_session_id(conn: &rusqlite::Connection, raw_sid: &str) -> String {
    let has_session = sqlite_table_exists_scan(conn, "session");
    let has_sessions = sqlite_table_exists_scan(conn, "sessions");
    let has_message = sqlite_table_exists_scan(conn, "message");
    let exists = |sid: &str| -> bool {
        if has_session
            && conn
                .query_row("SELECT 1 FROM session WHERE id = ?1 LIMIT 1", [sid], |_| Ok(true))
                .unwrap_or(false)
        {
            return true;
        }
        if has_sessions
            && conn
                .query_row("SELECT 1 FROM sessions WHERE id = ?1 LIMIT 1", [sid], |_| Ok(true))
                .unwrap_or(false)
        {
            return true;
        }
        has_message
            && conn
                .query_row("SELECT 1 FROM message WHERE session_id = ?1 LIMIT 1", [sid], |_| Ok(true))
                .unwrap_or(false)
    };
    if exists(raw_sid) {
        return raw_sid.to_string();
    }
    if let Some(stripped) = raw_sid.strip_prefix("model-io-") {
        if exists(stripped) {
            return stripped.to_string();
        }
    }
    raw_sid
        .strip_prefix("model-io-")
        .unwrap_or(raw_sid)
        .to_string()
}

fn is_injected_or_boilerplate_msg(text: &str) -> bool {
    let t = text.trim();
    t.contains("<system-reminder>")
        || t.contains("SessionStart hook additional context:")
        || t.contains("UserPromptSubmit hook additional context:")
        || t.starts_with("This session is being continued from a previous conversation")
        || t.starts_with("[UI_ACTION_TRIGGER]")
}

fn walk(dir: std::path::PathBuf, depth: usize) -> Vec<std::path::PathBuf> {
    let mut out = vec![];
    if depth == 0 {
        return out;
    }
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(walk(p, depth - 1));
            } else {
                out.push(p);
            }
        }
    }
    out
}

/// 返回允许导入的外部 Harness 本地会话根目录白名单（供内核 root 目录闸校验）。
#[allow(dead_code)]
pub fn harness_session_roots(home: &str) -> Vec<std::path::PathBuf> {
    let root = std::path::Path::new(home);
    vec![
        root.join(".zcode/cli/rollout"),
        root.join(".claude/projects"),
        root.join(".openclaw"),
        root.join(".codex/sessions"),
        root.join(".gemini/antigravity/brain"),
        root.join(".gemini/tmp"),
        root.join(".cursor/projects"),
        root.join("Library/Application Support/Cindy/pi-agent-home/sessions"),
        root.join("Library/Application Support/Cindy/codex-home/sessions"),
        root.join("Library/Application Support/CindyGlobal/pi-agent-home/sessions"),
        root.join("Library/Application Support/CindyGlobal/codex-home/sessions"),
        root.join(".config/Cindy/pi-agent-home/sessions"),
        root.join(".config/Cindy/codex-home/sessions"),
    ]
}

/// 根据路径与工具推断稳定的 session_id：
/// `sqlite://<db>#<id>` 合成路径：映射为 ZCode 规范 `model-io-{id}` 或原 `<id>`（绝不退化成 `"db"`）；
/// Antigravity 固定文件名为 `transcript.jsonl`，取 `<conv-id>` 父目录名；
/// Gemini CLI `session-<id>.json` 去 `session-` 前缀。
#[allow(dead_code)]
pub fn session_id_for_path(tool: &str, path: &std::path::Path) -> String {
    let path_str = path.to_string_lossy();
    if let Some((_, raw_sid)) = parse_sqlite_uri(&path_str) {
        return normalize_sqlite_sid(tool, raw_sid);
    }
    if tool == "antigravity" {
        let comps: Vec<String> = path
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_string())
            .collect();
        for w in comps.windows(2) {
            if w[0] == "brain" && !w[1].is_empty() && w[1] != ".system_generated" {
                return w[1].clone();
            }
        }
        if let Some(conv) = path
            .parent()
            .and_then(|p| p.parent())
            .and_then(|p| p.parent())
            .and_then(|p| p.file_name())
        {
            let s = conv.to_string_lossy().to_string();
            if !s.is_empty() {
                return s;
            }
        }
    }
    let stem = path
        .file_stem()
        .map(|x| x.to_string_lossy().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "session".to_string());
    if tool == "gemini_cli" {
        if let Some(stripped) = stem.strip_prefix("session-") {
            if !stripped.is_empty() {
                return stripped.to_string();
            }
        }
    }
    stem
}

/// 流式窥探会话文件前 8 行或只读 SQLite `session.directory` 提取工作目录 `cwd`。
#[allow(dead_code)]
pub fn extract_session_cwd(_tool: &str, path: &std::path::Path) -> Option<String> {
    let path_str = path.to_string_lossy();
    if let Some((db_path, raw_sid)) = parse_sqlite_uri(&path_str) {
        let conn = open_sqlite_readonly(Path::new(db_path)).ok()?;
        let target_sid = resolve_sqlite_session_id(&conn, raw_sid);
        let mut dir: Option<String> = None;
        if sqlite_table_exists_scan(&conn, "session") {
            dir = conn
                .query_row(
                    "SELECT directory FROM session WHERE id = ?1",
                    [&target_sid],
                    |r| r.get::<_, Option<String>>(0),
                )
                .ok()
                .flatten();
        }
        if dir.is_none() && sqlite_table_exists_scan(&conn, "sessions") {
            dir = conn
                .query_row(
                    "SELECT working_dir FROM sessions WHERE id = ?1",
                    [&target_sid],
                    |r| r.get::<_, Option<String>>(0),
                )
                .ok()
                .flatten();
        }
        return dir.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    }
    let f = std::fs::File::open(path).ok()?;
    let mut reader = BufReader::new(f);
    for _ in 0..8 {
        let Ok(Some(line_res)) = read_bounded_line(&mut reader, None) else {
            break;
        };
        if line_res.oversized {
            continue;
        }
        let line = line_res.text.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(d) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let cand = if d["type"] == "session_meta" {
            d["payload"]["cwd"].as_str()
        } else if d["type"] == "session" {
            d["cwd"].as_str()
        } else {
            None
        };
        if let Some(cwd) = cand {
            let trimmed = cwd.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn push_session_entry_ext(
    found: &mut Vec<serde_json::Value>,
    t: &str,
    p: std::path::PathBuf,
    ext: &str,
) {
    if p.extension().map(|x| x == ext).unwrap_or(false) {
        if let Ok(md) = p.metadata() {
            let mtime = md
                .modified()
                .ok()
                .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let sid = session_id_for_path(t, &p);
            found.push(json!({
                "tool": t,
                "file": p.to_string_lossy(),
                "size": md.len(),
                "mtime": mtime,
                "session_id": sid,
                "cwd": "",
            }));
        }
    }
}

fn push_session_entry(found: &mut Vec<serde_json::Value>, t: &str, p: std::path::PathBuf) {
    push_session_entry_ext(found, t, p, "jsonl");
}

struct SqliteScanSpec<'a> {
    sql_candidates: &'a [&'a str],
    all_ids_sql: &'a str,
    normalize_sid: bool,
}

const OPENCODE_SCAN_SPEC: SqliteScanSpec<'static> = SqliteScanSpec {
    sql_candidates: &[
        "SELECT id, COALESCE(directory, ''), COALESCE(time_updated, 0),
                (parent_id IS NOT NULL OR COALESCE(task_type, 'interactive') != 'interactive'),
                COALESCE(title, '')
         FROM session
         WHERE time_deleted IS NULL
         ORDER BY (parent_id IS NOT NULL OR COALESCE(task_type, 'interactive') != 'interactive') ASC, time_updated DESC
         LIMIT ?1",
        "SELECT id, COALESCE(directory, ''), COALESCE(time_updated, 0),
                (parent_id IS NOT NULL), ''
         FROM session
         WHERE time_deleted IS NULL
         ORDER BY (parent_id IS NOT NULL) ASC, time_updated DESC
         LIMIT ?1",
        "SELECT id, COALESCE(directory, ''), COALESCE(time_updated, 0), 0, ''
         FROM session
         ORDER BY time_updated DESC
         LIMIT ?1",
    ],
    all_ids_sql: "SELECT id FROM session LIMIT 50000",
    normalize_sid: true,
};

const CINDY_SCAN_SPEC: SqliteScanSpec<'static> = SqliteScanSpec {
    sql_candidates: &[
        "SELECT id, COALESCE(working_dir, ''), COALESCE(updated_at, 0),
                (parent_session_id IS NOT NULL), COALESCE(title, '')
         FROM sessions
         WHERE status IN ('active', 'archived')
         ORDER BY (parent_session_id IS NOT NULL) ASC, updated_at DESC
         LIMIT ?1",
        "SELECT id, COALESCE(working_dir, ''), COALESCE(updated_at, 0), 0, ''
         FROM sessions
         ORDER BY updated_at DESC
         LIMIT ?1",
    ],
    all_ids_sql: "SELECT id FROM sessions LIMIT 50000",
    normalize_sid: false,
};

fn clean_inline_title(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn scan_sqlite_table_into(
    found: &mut Vec<serde_json::Value>,
    db_path: &Path,
    tool: &str,
    spec: &SqliteScanSpec<'_>,
    limit: usize,
    collect_all_covered: bool,
    covered: &mut HashSet<String>,
) {
    if !db_path.is_file() {
        return;
    }
    let Ok(conn) = open_sqlite_readonly(db_path) else {
        return;
    };
    let lim = limit.clamp(1, 5000) as i64;
    let mut rows: Vec<(String, String, i64, bool, String)> = Vec::new();
    for sql in spec.sql_candidates {
        if let Ok(mut st) = conn.prepare(sql) {
            if let Ok(it) = st.query_map([lim], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)? != 0,
                    r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                ))
            }) {
                rows = it.flatten().collect();
                break;
            }
        }
    }
    let mut record_covered = |raw_id: &str, norm_sid: &str| {
        covered.insert(raw_id.to_string());
        if norm_sid != raw_id {
            covered.insert(norm_sid.to_string());
        }
        // Cindy 导入历史 Codex 会话时使用 `imp-codex-<uuid>`，同步记录尾段以去重遗留目录
        if let Some(imported_suffix) = raw_id.strip_prefix("imp-codex-") {
            if !imported_suffix.is_empty() {
                covered.insert(imported_suffix.to_string());
            }
        }
    };
    let db_str = db_path.to_string_lossy();
    for (id, dir, updated_at, is_sub, raw_title) in rows {
        let norm_sid = if spec.normalize_sid {
            normalize_sqlite_sid(tool, &id)
        } else {
            id.clone()
        };
        record_covered(&id, &norm_sid);
        let title = clean_inline_title(&raw_title);
        let mut entry = json!({
            "tool": tool,
            "file": format!("sqlite://{db_str}#{id}"),
            "size": 0u64,
            "mtime": norm_unix_secs(updated_at),
            "session_id": norm_sid,
            "cwd": dir.trim(),
        });
        if !title.is_empty() && title != id && title != norm_sid {
            entry["title"] = json!(title);
        }
        if is_sub {
            entry["is_subagent"] = json!(true);
        }
        found.push(entry);
    }
    if collect_all_covered {
        if let Ok(mut st) = conn.prepare(spec.all_ids_sql) {
            if let Ok(it) = st.query_map([], |r| r.get::<_, String>(0)) {
                for id in it.flatten() {
                    let norm_sid = if spec.normalize_sid {
                        normalize_sqlite_sid(tool, &id)
                    } else {
                        id.clone()
                    };
                    record_covered(&id, &norm_sid);
                }
            }
        }
    }
}

fn scan_sqlite_sessions(
    found: &mut Vec<serde_json::Value>,
    db_path: &Path,
    tool: &str,
    limit: usize,
    collect_all_covered: bool,
) -> HashSet<String> {
    let mut covered = HashSet::new();
    scan_sqlite_table_into(
        found,
        db_path,
        tool,
        &OPENCODE_SCAN_SPEC,
        limit,
        collect_all_covered,
        &mut covered,
    );
    covered
}

fn scan_dir_sessions(
    found: &mut Vec<serde_json::Value>,
    dir: std::path::PathBuf,
    recursive: usize,
    t: &str,
) {
    let iter: Vec<std::path::PathBuf> = if recursive > 0 {
        walk(dir, recursive)
    } else {
        std::fs::read_dir(&dir)
            .map(|rd| rd.flatten().map(|e| e.path()).collect())
            .unwrap_or_default()
    };
    for p in iter {
        push_session_entry(found, t, p);
    }
}

fn scan_cindy_sqlite_sessions(
    found: &mut Vec<serde_json::Value>,
    base: &Path,
    limit: usize,
    covered: &mut HashSet<String>,
) {
    let Ok(rd) = std::fs::read_dir(base) else {
        return;
    };
    let mut db_paths: Vec<std::path::PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            name.starts_with("cindy-") && name.ends_with(".db") && p.is_file()
        })
        .collect();
    db_paths.sort();
    for db_path in db_paths {
        scan_sqlite_table_into(found, &db_path, "cindy", &CINDY_SCAN_SPEC, limit, true, covered);
    }
}

fn is_cindy_covered(covered: &HashSet<String>, sid: &str) -> bool {
    if sid.is_empty() {
        return false;
    }
    if covered.contains(sid) {
        return true;
    }
    sid.match_indices(['_', '-'])
        .any(|(idx, _)| covered.contains(&sid[idx + 1..]))
}

fn is_uuid36(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b[8] == b'-'
        && b[13] == b'-'
        && b[18] == b'-'
        && b[23] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, c)| matches!(i, 8 | 13 | 18 | 23) || c.is_ascii_hexdigit())
}

fn codex_uuid_candidates(sid: &str) -> Vec<&str> {
    let mut out = vec![];
    if sid.len() >= 36 {
        let tail = &sid[sid.len() - 36..];
        if is_uuid36(tail) {
            out.push(tail);
        }
        if let Some((before_fork, after_fork)) = sid.rsplit_once('_') {
            if is_uuid36(after_fork) && before_fork.len() >= 36 {
                let p_tail = &before_fork[before_fork.len() - 36..];
                if is_uuid36(p_tail) && p_tail != tail {
                    out.push(p_tail);
                }
            }
        }
    }
    if !out.contains(&sid) {
        out.push(sid);
    }
    out
}

fn is_raw_codex_boilerplate(t: &str) -> bool {
    t.is_empty()
        || t.starts_with("# AGENTS.md")
        || t.starts_with("# Files mentioned")
        || t.starts_with("[Orca:")
        || t.starts_with("You are working inside Orca")
        || t.starts_with("<INSTRUCTIONS>")
        || t.starts_with("<environment_context>")
        || t.starts_with("<CONTEXT_SUMMARY>")
}

fn load_codex_title_map(root: &Path) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let idx_path = root.join(".codex/session_index.jsonl");
    if let Ok(f) = std::fs::File::open(&idx_path) {
        let mut reader = BufReader::new(f);
        while let Ok(Some(line_res)) = read_bounded_line(&mut reader, None) {
            if line_res.oversized {
                continue;
            }
            let s = line_res.text.trim();
            if s.is_empty() {
                continue;
            }
            let Ok(v) = serde_json::from_str::<serde_json::Value>(s) else {
                continue;
            };
            let Some(id) = v["id"].as_str().map(str::trim).filter(|x| !x.is_empty()) else {
                continue;
            };
            let Some(name) = v["thread_name"].as_str().map(clean_inline_title) else {
                continue;
            };
            if !name.is_empty() {
                map.insert(id.to_string(), name);
            }
        }
    }
    let codex_dir = root.join(".codex");
    if let Ok(rd) = std::fs::read_dir(&codex_dir) {
        let mut dbs: Vec<std::path::PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                name.starts_with("state") && name.ends_with(".sqlite") && p.is_file()
            })
            .collect();
        dbs.sort();
        if let Some(db_path) = dbs.last() {
            if let Ok(conn) = open_sqlite_readonly(db_path) {
                if let Ok(mut st) = conn.prepare("SELECT id, COALESCE(title, '') FROM threads") {
                    if let Ok(it) = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) {
                        for (id, raw_t) in it.flatten() {
                            if map.contains_key(&id) {
                                continue;
                            }
                            let clean = clean_inline_title(&raw_t);
                            if !clean.is_empty()
                                && clean.chars().count() <= 120
                                && !is_raw_codex_boilerplate(&clean)
                            {
                                map.insert(id, clean);
                            }
                        }
                    }
                }
            }
        }
    }
    map
}

fn load_antigravity_meta_map(root: &Path) -> HashMap<String, (String, bool)> {
    let mut map: HashMap<String, (String, bool)> = HashMap::new();
    let db_path = root.join(".gemini/antigravity/conversation_summaries.db");
    if !db_path.is_file() {
        return map;
    }
    let Ok(conn) = open_sqlite_readonly(&db_path) else {
        return map;
    };
    if let Ok(mut st) = conn.prepare(
        "SELECT conversation_id,
                COALESCE(NULLIF(TRIM(title), ''), TRIM(preview), ''),
                (COALESCE(parent_conversation_id, '') != '' OR COALESCE(nesting_depth, 0) > 0)
         FROM conversation_summaries",
    ) {
        if let Ok(it) = st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)? != 0,
            ))
        }) {
            for (cid, raw_t, is_sub) in it.flatten() {
                let title = clean_inline_title(&raw_t);
                map.insert(cid, (title, is_sub));
            }
        }
    }
    if let Ok(mut st) = conn.prepare("SELECT conversation_id FROM conversation_parents") {
        if let Ok(it) = st.query_map([], |r| r.get::<_, String>(0)) {
            for cid in it.flatten() {
                map.entry(cid)
                    .and_modify(|e| e.1 = true)
                    .or_insert_with(|| (String::new(), true));
            }
        }
    }
    map
}

#[allow(dead_code)]
pub fn is_orca_bot_session(tool: &str, cwd: &str, title: &str) -> bool {
    let cwd_norm = cwd.replace('\\', "/");
    if cwd_norm.contains("/.orca/bots/") || cwd_norm.ends_with("/.orca/bots") {
        return true;
    }
    if (tool == "codex" || tool == "pi" || tool == "cindy") && title.trim() == "Look around" {
        return true;
    }
    false
}

/// 按 mtime 倒序扫描各 harness 的本地会话（支持 SQLite + JSONL + Gemini JSON；默认过滤子 Agent 与 Orca 巡检 Bot）。
pub fn scan_tool_sessions(home: &str, tool: &str, limit: usize) -> Vec<serde_json::Value> {
    scan_tool_sessions_with_opts(home, tool, limit, false)
}

pub fn scan_tool_sessions_with_opts(
    home: &str,
    tool: &str,
    limit: usize,
    include_noise: bool,
) -> Vec<serde_json::Value> {
    let mut found = vec![];
    let root = std::path::Path::new(home);
    let sqlite_fetch = if include_noise { limit } else { (limit.saturating_mul(5)).clamp(limit, 500) };
    let want_ag = tool == "all" || tool == "antigravity";
    let want_codex = tool == "all" || tool == "codex";
    let ag_meta = if want_ag {
        load_antigravity_meta_map(root)
    } else {
        HashMap::new()
    };
    let codex_titles = if want_codex {
        load_codex_title_map(root)
    } else {
        HashMap::new()
    };

    if tool == "all" || tool == "zcode" {
        let zdb = root.join(".zcode/cli/db/db.sqlite");
        let covered = scan_sqlite_sessions(&mut found, &zdb, "zcode", sqlite_fetch, true);
        let mut rollout_entries = vec![];
        scan_dir_sessions(&mut rollout_entries, root.join(".zcode/cli/rollout"), 0, "zcode");
        for item in rollout_entries {
            let sid = item["session_id"].as_str().unwrap_or("");
            if !covered.contains(sid) {
                found.push(item);
            }
        }
    }
    if tool == "all" || tool == "opencode" {
        let odb = root.join(".local/share/opencode/opencode.db");
        let _ = scan_sqlite_sessions(&mut found, &odb, "opencode", sqlite_fetch, false);
    }
    if want_ag {
        if let Ok(rd) = std::fs::read_dir(root.join(".gemini/antigravity/brain")) {
            for e in rd.flatten() {
                let tp = e.path().join(".system_generated/logs/transcript.jsonl");
                if tp.is_file() {
                    let prev_len = found.len();
                    push_session_entry(&mut found, "antigravity", tp);
                    if found.len() > prev_len {
                        let last = found.last_mut().unwrap();
                        let sid = last["session_id"].as_str().unwrap_or("").to_string();
                        if let Some((title, is_sub)) = ag_meta.get(&sid) {
                            if !title.is_empty() && title != &sid {
                                last["title"] = json!(title);
                            }
                            if *is_sub {
                                last["is_subagent"] = json!(true);
                            }
                        }
                    }
                }
            }
        }
    }
    if tool == "all" || tool == "gemini_cli" {
        let gtmp = root.join(".gemini/tmp");
        if gtmp.is_dir() {
            for p in walk(gtmp, 3) {
                let is_chat = p.parent().and_then(|d| d.file_name()).and_then(|n| n.to_str()) == Some("chats");
                let fname = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if is_chat && fname.starts_with("session-") && fname.ends_with(".json") {
                    push_session_entry_ext(&mut found, "gemini_cli", p, "json");
                }
            }
        }
    }
    if want_codex {
        let before = found.len();
        scan_dir_sessions(&mut found, root.join(".codex/sessions"), 4, "codex");
        for item in &mut found[before..] {
            let sid = item["session_id"].as_str().unwrap_or("").to_string();
            for cand in codex_uuid_candidates(&sid) {
                if let Some(t) = codex_titles.get(cand) {
                    if !t.is_empty() {
                        item["title"] = json!(t);
                        break;
                    }
                }
            }
        }
    }
    if tool == "all" || tool == "cursor" {
        let cdir = root.join(".cursor/projects");
        if cdir.is_dir() {
            for p in walk(cdir, 3) {
                let in_transcripts = p
                    .parent()
                    .and_then(|d| d.file_name())
                    .and_then(|n| n.to_str())
                    == Some("agent-transcripts");
                if in_transcripts {
                    push_session_entry(&mut found, "cursor", p);
                }
            }
        }
    }
    if tool == "all" || tool == "cindy" {
        let mut covered_cindy = HashSet::new();
        let mut legacy_cindy = vec![];
        for base in [
            root.join("Library/Application Support/Cindy"),
            root.join("Library/Application Support/CindyGlobal"),
            root.join(".config/Cindy"),
        ] {
            scan_cindy_sqlite_sessions(&mut found, &base, sqlite_fetch, &mut covered_cindy);
            scan_dir_sessions(&mut legacy_cindy, base.join("pi-agent-home/sessions"), 0, "cindy");
            scan_dir_sessions(&mut legacy_cindy, base.join("codex-home/sessions"), 4, "cindy");
        }
        for item in legacy_cindy {
            let sid = item["session_id"].as_str().unwrap_or("");
            if !is_cindy_covered(&covered_cindy, sid) {
                found.push(item);
            }
        }
    }
    if tool == "all" || tool == "claude_code" {
        scan_dir_sessions(&mut found, root.join(".claude/projects"), 3, "claude_code");
    }
    if tool == "all" || tool == "openclaw" {
        scan_dir_sessions(&mut found, root.join(".openclaw"), 3, "openclaw");
    }

    found.sort_by(|a, b| {
        let a_sub = a.get("is_subagent").and_then(|v| v.as_bool()).unwrap_or(false);
        let b_sub = b.get("is_subagent").and_then(|v| v.as_bool()).unwrap_or(false);
        a_sub
            .cmp(&b_sub)
            .then_with(|| b["mtime"].as_u64().cmp(&a["mtime"].as_u64()))
    });

    let mut out = Vec::with_capacity(limit.min(found.len()));
    for mut item in found {
        let is_sub = item.get("is_subagent").and_then(|v| v.as_bool()).unwrap_or(false);
        if !include_noise && is_sub {
            continue;
        }
        if item["cwd"].as_str().unwrap_or("").is_empty() {
            let tool_name = item["tool"].as_str().unwrap_or("");
            let fp = item["file"].as_str().unwrap_or("");
            if let Some(cwd) = extract_session_cwd(tool_name, std::path::Path::new(fp)) {
                item["cwd"] = json!(cwd);
            }
        }
        let tool_name = item["tool"].as_str().unwrap_or("");
        let cwd = item["cwd"].as_str().unwrap_or("");
        let title = item["title"].as_str().unwrap_or("");
        if !include_noise && is_orca_bot_session(tool_name, cwd, title) {
            continue;
        }
        if let Some(obj) = item.as_object_mut() {
            obj.remove("is_subagent");
        }
        out.push(item);
        if out.len() >= limit {
            break;
        }
    }
    out
}

#[allow(dead_code)]
pub fn extract_session_title_for_path(home: &str, tool: &str, path: &Path) -> Option<String> {
    let root = Path::new(home);
    let path_str = path.to_string_lossy();
    if let Some((db_path, raw_sid)) = parse_sqlite_uri(&path_str) {
        let conn = open_sqlite_readonly(Path::new(db_path)).ok()?;
        let target_sid = resolve_sqlite_session_id(&conn, raw_sid);
        let title: Option<String> = if sqlite_table_exists_scan(&conn, "session") {
            conn.query_row("SELECT COALESCE(title, '') FROM session WHERE id = ?1", [&target_sid], |r| {
                r.get::<_, String>(0)
            })
            .ok()
        } else if sqlite_table_exists_scan(&conn, "sessions") {
            conn.query_row("SELECT COALESCE(title, '') FROM sessions WHERE id = ?1", [&target_sid], |r| {
                r.get::<_, String>(0)
            })
            .ok()
        } else {
            None
        };
        let norm = normalize_sqlite_sid(tool, &target_sid);
        return title
            .map(|t| clean_inline_title(&t))
            .filter(|t| !t.is_empty() && t != &target_sid && t != &norm);
    }
    let sid = session_id_for_path(tool, path);
    if tool == "antigravity" {
        let map = load_antigravity_meta_map(root);
        if let Some((t, _)) = map.get(&sid) {
            if !t.is_empty() && t != &sid {
                return Some(t.clone());
            }
        }
    } else if tool == "codex" {
        let map = load_codex_title_map(root);
        for cand in codex_uuid_candidates(&sid) {
            if let Some(t) = map.get(cand) {
                if !t.is_empty() {
                    return Some(t.clone());
                }
            }
        }
    }
    None
}

#[allow(dead_code)]
pub fn collect_local_session_meta(home: &str) -> serde_json::Value {
    let root = Path::new(home);
    struct MetaAcc {
        titles: Vec<serde_json::Value>,
        seen_title_keys: HashSet<String>,
        delete_keys: Vec<String>,
        seen_del: HashSet<String>,
        by_tool: HashMap<String, (usize, usize)>,
    }
    impl MetaAcc {
        fn push_title(&mut self, tool: &str, sid: &str, title: String) {
            if title.is_empty() || title == sid {
                return;
            }
            let key = format!("{tool}:{sid}");
            if self.seen_title_keys.insert(key.clone()) {
                self.by_tool.entry(tool.to_string()).or_insert((0, 0)).0 += 1;
                self.titles.push(json!({"key": key, "title": title}));
            }
        }
        fn push_delete(&mut self, tool: &str, sid: &str) {
            let key = format!("{tool}:{sid}");
            if self.seen_del.insert(key.clone()) {
                self.by_tool.entry(tool.to_string()).or_insert((0, 0)).1 += 1;
                self.delete_keys.push(key);
            }
        }
    }
    let mut acc = MetaAcc {
        titles: vec![],
        seen_title_keys: HashSet::new(),
        delete_keys: vec![],
        seen_del: HashSet::new(),
        by_tool: HashMap::new(),
    };

    // 1) ZCode SQLite (all non-deleted rows)
    let zdb = root.join(".zcode/cli/db/db.sqlite");
    let mut z_entries = vec![];
    let mut z_cov = HashSet::new();
    scan_sqlite_table_into(&mut z_entries, &zdb, "zcode", &OPENCODE_SCAN_SPEC, 5000, false, &mut z_cov);
    for e in z_entries {
        let sid = e["session_id"].as_str().unwrap_or("");
        let is_sub = e["is_subagent"].as_bool().unwrap_or(false);
        let cwd = e["cwd"].as_str().unwrap_or("");
        let title = e["title"].as_str().unwrap_or("").to_string();
        if is_sub || is_orca_bot_session("zcode", cwd, &title) {
            acc.push_delete("zcode", sid);
        } else {
            acc.push_title("zcode", sid, title);
        }
    }

    // 2) Antigravity conversation_summaries.db
    for (cid, (title, is_sub)) in load_antigravity_meta_map(root) {
        if is_sub {
            acc.push_delete("antigravity", &cid);
        } else {
            acc.push_title("antigravity", &cid, title);
        }
    }

    // 3) Codex sessions + titles + Orca bots
    let codex_titles = load_codex_title_map(root);
    let mut codex_files = vec![];
    scan_dir_sessions(&mut codex_files, root.join(".codex/sessions"), 4, "codex");
    for item in codex_files {
        let sid = item["session_id"].as_str().unwrap_or("");
        let fp = item["file"].as_str().unwrap_or("");
        let cwd = extract_session_cwd("codex", Path::new(fp)).unwrap_or_default();
        let mut matched_title = String::new();
        for cand in codex_uuid_candidates(sid) {
            if let Some(t) = codex_titles.get(cand) {
                matched_title = t.clone();
                break;
            }
        }
        if is_orca_bot_session("codex", &cwd, &matched_title) {
            acc.push_delete("codex", sid);
        } else if !matched_title.is_empty() && !is_raw_codex_boilerplate(&matched_title) {
            acc.push_title("codex", sid, matched_title);
        }
    }

    // 4) Cindy SQLite + Pi Orca bot check
    for base in [
        root.join("Library/Application Support/Cindy"),
        root.join("Library/Application Support/CindyGlobal"),
        root.join(".config/Cindy"),
    ] {
        let mut c_entries = vec![];
        let mut c_cov = HashSet::new();
        scan_cindy_sqlite_sessions(&mut c_entries, &base, 5000, &mut c_cov);
        for e in c_entries {
            let sid = e["session_id"].as_str().unwrap_or("");
            let is_sub = e["is_subagent"].as_bool().unwrap_or(false);
            let cwd = e["cwd"].as_str().unwrap_or("");
            let title = e["title"].as_str().unwrap_or("").to_string();
            if is_sub || is_orca_bot_session("cindy", cwd, &title) {
                acc.push_delete("cindy", sid);
            } else {
                acc.push_title("cindy", sid, title);
            }
        }
    }

    let counts_json: serde_json::Map<String, serde_json::Value> = acc
        .by_tool
        .into_iter()
        .map(|(k, (t, d))| (k, json!({"titles": t, "delete_keys": d})))
        .collect();
    json!({
        "titles": acc.titles,
        "delete_keys": acc.delete_keys,
        "counts": {
            "titles": acc.titles.len(),
            "delete_keys": acc.delete_keys.len(),
            "by_tool": counts_json
        }
    })
}

fn cap_latest_messages(mut messages: Vec<serde_json::Value>, max: usize) -> Vec<serde_json::Value> {
    if messages.len() > max {
        let start = messages.len() - max;
        messages.drain(..start);
    }
    messages
}

fn clip_msg(raw: &str, min_chars: usize) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.chars().count() < min_chars {
        return None;
    }
    Some(trimmed.chars().take(MSG_MAX_CHARS).collect())
}

fn parse_codex_response_item(
    d: &serde_json::Value,
    user_assistant_only: bool,
    min_chars: usize,
) -> Option<serde_json::Value> {
    let payload = &d["payload"];
    if d["type"] != "response_item" || payload["type"] != "message" {
        return None;
    }
    let role = payload["role"].as_str().unwrap_or("unknown");
    if user_assistant_only && !matches!(role, "user" | "assistant") {
        return None;
    }
    let content = payload["content"]
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|b| b["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    clip_msg(&content, min_chars).map(|c| json!({"role": role, "content": c}))
}

fn parse_generic_jsonl_value(d: &serde_json::Value) -> Option<serde_json::Value> {
    let mut role = String::new();
    let mut content = serde_json::Value::Null;
    if d["type"] == "message" || !d["role"].is_null() {
        role = d["role"]
            .as_str()
            .unwrap_or(d["type"].as_str().unwrap_or("unknown"))
            .to_string();
        content = d["content"].clone();
        if content.is_null() {
            content = d["text"].clone();
        }
        if content.is_null() {
            content = d["message"].clone();
        }
    } else if d["kind"] == "message" {
        role = d["from"].as_str().unwrap_or("unknown").to_string();
        content = d["text"].clone();
        if content.is_null() {
            content = d["body"].clone();
        }
    }
    if role.is_empty() || content.is_null() {
        return None;
    }
    let c = match content.as_str() {
        Some(cs) => cs.to_string(),
        None => content.to_string(),
    };
    (c.len() > 10).then(|| {
        let clipped = if c.chars().count() > MSG_MAX_CHARS {
            c.chars().take(MSG_MAX_CHARS).collect()
        } else {
            c
        };
        json!({"role": role, "content": clipped})
    })
}

/// Codex rollout 流式全量解析：只取 `response_item.payload.type=="message"` 的对话消息，
/// 跳过 reasoning / function_call。使用带 10 MiB 单行保护的流式读取。
#[allow(dead_code)]
pub fn parse_codex_rollout_all(path: &std::path::Path) -> Vec<serde_json::Value> {
    let Ok(f) = std::fs::File::open(path) else {
        return vec![];
    };
    let mut reader = BufReader::new(f);
    let mut messages = vec![];
    while let Ok(Some(line_res)) = read_bounded_line(&mut reader, None) {
        if line_res.oversized {
            continue;
        }
        let line = line_res.text.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(d) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if let Some(msg) = parse_codex_response_item(&d, false, 11) {
            messages.push(msg);
        }
    }
    if messages.len() < 3 {
        return vec![];
    }
    messages
}

pub fn parse_codex_rollout(path: &std::path::Path) -> Vec<serde_json::Value> {
    let mut messages = parse_codex_rollout_all(path);
    messages.truncate(SINGLE_BATCH_MAX);
    messages
}

fn parse_jsonl_session_inner(path: &std::path::Path, max_msgs: Option<usize>) -> Vec<serde_json::Value> {
    let Ok(f) = std::fs::File::open(path) else {
        return vec![];
    };
    let mut reader = BufReader::new(f);
    let mut messages = vec![];
    while let Ok(Some(line_res)) = read_bounded_line(&mut reader, None) {
        if line_res.oversized {
            continue;
        }
        let line = line_res.text.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(d) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if let Some(msg) = parse_generic_jsonl_value(&d) {
            messages.push(msg);
        }
    }
    if messages.len() < 3 {
        return vec![];
    }
    if let Some(limit) = max_msgs {
        messages.truncate(limit);
    }
    messages
}

#[allow(dead_code)]
pub fn parse_jsonl_session_all(path: &std::path::Path) -> Vec<serde_json::Value> {
    parse_jsonl_session_inner(path, None)
}

#[allow(dead_code)]
pub fn parse_jsonl_session(path: &std::path::Path) -> Vec<serde_json::Value> {
    parse_jsonl_session_inner(path, Some(SINGLE_BATCH_MAX))
}

#[allow(dead_code)]
pub fn parse_zcode_model_io_all(path: &std::path::Path) -> Vec<serde_json::Value> {
    let Ok(f) = std::fs::File::open(path) else {
        return vec![];
    };
    let mut reader = BufReader::new(f);
    use std::collections::HashSet;
    let mut seen: HashSet<String> = HashSet::new();
    let mut messages = vec![];
    let trim = |c: &str| -> Option<String> {
        let t: String = c.chars().take(MSG_MAX_CHARS).collect();
        (t.chars().count() > 10).then(|| t)
    };
    while let Ok(Some(line_res)) = read_bounded_line(&mut reader, None) {
        if line_res.oversized {
            continue;
        }
        let line = line_res.text.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(d) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if d["request"]["messagesKind"] == "full" {
            if let Some(ms) = d["request"]["messages"].as_array() {
                for m in ms {
                    if m["role"] != "user" {
                        continue;
                    }
                    let Some(c) = m["content"].as_str() else {
                        continue;
                    };
                    if c.contains("system-reminder") {
                        continue;
                    }
                    let Some(t) = trim(c) else {
                        continue;
                    };
                    let key = t.chars().take(120).collect::<String>();
                    if seen.insert(key) {
                        messages.push(json!({"role": "user", "content": t}));
                    }
                }
            }
        }
        if let Some(rt) = d["response"]["text"].as_str() {
            if let Some(t) = trim(rt) {
                let key = format!("a:{}", t.chars().take(120).collect::<String>());
                if seen.insert(key) {
                    messages.push(json!({"role": "assistant", "content": t}));
                }
            }
        }
    }
    if messages.len() < 3 {
        return vec![];
    }
    messages
}

pub fn parse_zcode_model_io(path: &std::path::Path) -> Vec<serde_json::Value> {
    let mut messages = parse_zcode_model_io_all(path);
    messages.truncate(SINGLE_BATCH_MAX);
    messages
}

/// 解包 Antigravity `USER_INPUT` 内容（提取 `<USER_REQUEST>...</USER_REQUEST>` 并剥离 `<ADDITIONAL_METADATA>` 模板）。
fn unwrap_antigravity_user_request(raw: &str) -> &str {
    if let Some(s) = raw.find("<USER_REQUEST>") {
        let after = &raw[s + "<USER_REQUEST>".len()..];
        if let Some(e) = after.find("</USER_REQUEST>") {
            return after[..e].trim();
        }
        return after.trim();
    }
    if let Some(m) = raw.find("<ADDITIONAL_METADATA>") {
        return raw[..m].trim();
    }
    raw.trim()
}

fn parse_antigravity_value(d: &serde_json::Value) -> Option<serde_json::Value> {
    let src = d["source"].as_str().unwrap_or("").trim();
    match d["type"].as_str() {
        Some("USER_INPUT") => {
            if !src.is_empty() && !matches!(src, "USER_EXPLICIT" | "USER") {
                return None;
            }
            let raw = d["content"].as_str()?;
            let unwrapped = unwrap_antigravity_user_request(raw);
            clip_msg(unwrapped, 2).map(|c| json!({"role": "user", "content": c}))
        }
        Some("PLANNER_RESPONSE") => {
            if !src.is_empty() && src != "MODEL" {
                return None;
            }
            let raw = d["content"].as_str()?;
            clip_msg(raw, 2).map(|c| json!({"role": "assistant", "content": c}))
        }
        _ => None,
    }
}

/// Antigravity `transcript.jsonl` 流式解析：提取真实用户输入 (`USER_INPUT`) 与模型回复 (`PLANNER_RESPONSE.content`)，
/// 带 10 MiB 单行防爆（超长思考/工具块安全丢弃至下个 `\n`），跳过纯思考步、`GENERIC` 与 `SYSTEM_MESSAGE`。
#[allow(dead_code)]
pub fn parse_antigravity_transcript_all(path: &std::path::Path) -> Vec<serde_json::Value> {
    let Ok(f) = std::fs::File::open(path) else {
        return vec![];
    };
    let mut reader = BufReader::new(f);
    let mut messages = vec![];
    while let Ok(Some(line_res)) = read_bounded_line(&mut reader, None) {
        if line_res.oversized {
            continue;
        }
        let line = line_res.text.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(d) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if let Some(msg) = parse_antigravity_value(&d) {
            messages.push(msg);
        }
    }
    if messages.len() < 3 {
        return vec![];
    }
    messages
}

#[allow(dead_code)]
pub fn parse_antigravity_transcript(path: &std::path::Path) -> Vec<serde_json::Value> {
    cap_latest_messages(parse_antigravity_transcript_all(path), SINGLE_BATCH_MAX)
}

fn extract_pi_agent_text(content: &serde_json::Value) -> String {
    if let Some(s) = content.as_str() {
        return s.to_string();
    }
    let Some(arr) = content.as_array() else {
        return String::new();
    };
    arr.iter()
        .filter_map(|b| {
            let bt = b["type"].as_str().unwrap_or("");
            if matches!(bt, "text" | "input_text" | "output_text" | "") {
                b["text"].as_str()
            } else {
                None
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn parse_cindy_pi_value(d: &serde_json::Value) -> Option<serde_json::Value> {
    if d["type"] != "message" {
        return None;
    }
    let role = d["message"]["role"].as_str().unwrap_or("");
    if !matches!(role, "user" | "assistant") {
        return None;
    }
    let txt = extract_pi_agent_text(&d["message"]["content"]);
    clip_msg(&txt, 2).map(|c| json!({"role": role, "content": c}))
}

fn detect_cindy_subformat_from_value(d: &serde_json::Value) -> Option<&'static str> {
    if d["type"] == "session_meta" || (d["type"] == "response_item" && d["payload"].is_object()) {
        Some("codex")
    } else if d["type"] == "session" || d["message"]["role"].is_string() {
        Some("pi")
    } else {
        None
    }
}

/// 窥探 Cindy 会话文件前 64 行判定子格式（`"codex"` | `"pi"`），未命中返回 `""` 以防 preamble 行提前锁死 `"jsonl"`。
#[allow(dead_code)]
pub fn detect_cindy_subformat(path: &Path) -> &'static str {
    let Ok(f) = std::fs::File::open(path) else {
        return "";
    };
    let mut reader = BufReader::new(f);
    for _ in 0..64 {
        let Ok(Some(line_res)) = read_bounded_line(&mut reader, None) else {
            break;
        };
        if line_res.oversized {
            continue;
        }
        let line = line_res.text.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(d) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if let Some(sub) = detect_cindy_subformat_from_value(&d) {
            return sub;
        }
    }
    ""
}

/// 按工具与子格式解析单行 JSONL（与全量解析规则严格一致），供 `watch.rs` 字节增量 tailing 复用。
#[allow(dead_code)]
pub fn parse_jsonl_line_for_tool(
    tool: &str,
    subformat: &str,
    line: &str,
) -> Option<serde_json::Value> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let d: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    match tool {
        "codex" => parse_codex_response_item(&d, false, 11),
        "antigravity" => parse_antigravity_value(&d),
        "cindy" => match subformat {
            "codex" => parse_codex_response_item(&d, true, 2),
            "pi" => parse_cindy_pi_value(&d),
            _ => parse_generic_jsonl_value(&d),
        },
        _ => parse_generic_jsonl_value(&d),
    }
}

/// Cindy 会话统一解析器：支持 `codex-home/sessions/*.jsonl`（Codex rollout）与
/// `pi-agent-home/sessions/*.jsonl`（pi-agent `type=="message"` + `message.role`）。
#[allow(dead_code)]
pub fn parse_cindy_session_all(path: &std::path::Path) -> Vec<serde_json::Value> {
    let Ok(f) = std::fs::File::open(path) else {
        return vec![];
    };
    let mut reader = BufReader::new(f);
    let mut subformat: Option<&'static str> = None;
    let mut messages = vec![];
    while let Ok(Some(line_res)) = read_bounded_line(&mut reader, None) {
        if line_res.oversized {
            continue;
        }
        let line = line_res.text.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(d) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if subformat.is_none() {
            subformat = detect_cindy_subformat_from_value(&d);
        }
        match subformat {
            Some("codex") => {
                if let Some(msg) = parse_codex_response_item(&d, true, 2) {
                    messages.push(msg);
                }
            }
            Some("pi") => {
                if let Some(msg) = parse_cindy_pi_value(&d) {
                    messages.push(msg);
                }
            }
            _ => {}
        }
    }
    if subformat.is_none() && messages.is_empty() {
        return parse_jsonl_session_all(path);
    }
    if messages.len() < 3 {
        return vec![];
    }
    messages
}

#[allow(dead_code)]
pub fn parse_cindy_session(path: &std::path::Path) -> Vec<serde_json::Value> {
    cap_latest_messages(parse_cindy_session_all(path), SINGLE_BATCH_MAX)
}

const MIN_CINDY_MSG_CHARS: usize = 2;

fn extract_cindy_message_text(trimmed: &str) -> String {
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
            return match val {
                serde_json::Value::Object(map) => map
                    .get("text")
                    .and_then(|t| t.as_str())
                    .unwrap_or("")
                    .to_string(),
                serde_json::Value::Array(arr) => arr
                    .iter()
                    .filter(|el| el.get("type").and_then(|t| t.as_str()) != Some("thinking"))
                    .filter_map(|el| {
                        el.get("text")
                            .and_then(|t| t.as_str())
                            .or_else(|| el.as_str())
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                _ => String::new(),
            };
        }
    }
    trimmed.to_string()
}

fn parse_cindy_sqlite_messages(
    conn: &rusqlite::Connection,
    raw_session_id: &str,
) -> Vec<serde_json::Value> {
    let mut messages = vec![];
    let Ok(mut st) = conn.prepare(
        "SELECT role, content FROM messages
         WHERE session_id = ?1 AND rewind_at IS NULL AND role IN ('user', 'assistant')
         ORDER BY created_at ASC, rowid ASC",
    ) else {
        return vec![];
    };
    let rows: Vec<(String, String)> = st
        .query_map([raw_session_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .ok()
        .map(|it| it.flatten().collect())
        .unwrap_or_default();
    for (role, raw_content) in rows {
        let text = extract_cindy_message_text(raw_content.trim());
        if text.is_empty() || is_injected_or_boilerplate_msg(&text) {
            continue;
        }
        if let Some(clipped) = clip_msg(&text, MIN_CINDY_MSG_CHARS) {
            messages.push(json!({"role": role, "content": clipped}));
        }
    }
    if messages.len() < 3 {
        return vec![];
    }
    messages
}

/// 从 ZCode / OpenCode / Cindy 只读 SQLite 数据库提取单会话全部有效对话轮次：
/// ZCode/OpenCode：一次查 `message` + 一次批量查 `part`（零 N+1），跳过 `synthetic`/`model-only`/`ignored`；
/// Cindy `cindy-*.db`：读 `messages WHERE rewind_at IS NULL AND role IN ('user','assistant')`，解包 `{"text":...}` 与文本数组；
/// 统一跳过书童注入包装消息与 `[UI_ACTION_TRIGGER]` 欢迎触发。
#[allow(dead_code)]
pub fn parse_sqlite_session_all(
    db_path: &Path,
    raw_session_id: &str,
) -> Vec<serde_json::Value> {
    let Ok(conn) = open_sqlite_readonly(db_path) else {
        return vec![];
    };
    let target_sid = resolve_sqlite_session_id(&conn, raw_session_id);
    if !sqlite_table_exists_scan(&conn, "part") && sqlite_table_exists_scan(&conn, "messages") {
        return parse_cindy_sqlite_messages(&conn, &target_sid);
    }

    let msgs_raw: Vec<(String, String)> = match conn.prepare(
        "SELECT id, data FROM message WHERE session_id = ?1 ORDER BY COALESCE(sequence, 0), time_created, id",
    ) {
        Ok(mut st) => st
            .query_map([&target_sid], |r| Ok((r.get(0)?, r.get(1)?)))
            .ok()
            .map(|it| it.flatten().collect())
            .unwrap_or_default(),
        Err(_) => match conn.prepare(
            "SELECT id, data FROM message WHERE session_id = ?1 ORDER BY time_created, id",
        ) {
            Ok(mut st) => st
                .query_map([&target_sid], |r| Ok((r.get(0)?, r.get(1)?)))
                .ok()
                .map(|it| it.flatten().collect())
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        },
    };
    if msgs_raw.is_empty() {
        return vec![];
    }

    let mut parts_by_msg: HashMap<String, Vec<String>> = HashMap::new();
    let part_rows: Vec<(String, String)> = match conn.prepare(
        "SELECT message_id, data FROM part WHERE session_id = ?1 ORDER BY message_id, COALESCE(sequence, 0), time_created, id",
    ) {
        Ok(mut st) => st
            .query_map([&target_sid], |r| Ok((r.get(0)?, r.get(1)?)))
            .ok()
            .map(|it| it.flatten().collect())
            .unwrap_or_default(),
        Err(_) => match conn.prepare(
            "SELECT message_id, data FROM part WHERE session_id = ?1 ORDER BY message_id, time_created, id",
        ) {
            Ok(mut st) => st
                .query_map([&target_sid], |r| Ok((r.get(0)?, r.get(1)?)))
                .ok()
                .map(|it| it.flatten().collect())
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        },
    };

    for (msg_id, pdata_str) in part_rows {
        let Ok(pd) = serde_json::from_str::<serde_json::Value>(&pdata_str) else {
            continue;
        };
        if pd["type"].as_str() != Some("text") {
            continue;
        }
        if pd["synthetic"].as_bool() == Some(true) || pd["ignored"].as_bool() == Some(true) {
            continue;
        }
        if let Some(txt) = pd["text"].as_str() {
            let trimmed = txt.trim();
            if !trimmed.is_empty() {
                parts_by_msg
                    .entry(msg_id)
                    .or_default()
                    .push(trimmed.to_string());
            }
        }
    }

    let mut messages = vec![];
    for (msg_id, mdata_str) in msgs_raw {
        let Ok(md) = serde_json::from_str::<serde_json::Value>(&mdata_str) else {
            continue;
        };
        if md["synthetic"].as_bool() == Some(true)
            || md["visibility"].as_str() == Some("model-only")
        {
            continue;
        }
        let role = md["role"].as_str().unwrap_or("");
        if !matches!(role, "user" | "assistant") {
            continue;
        }
        let Some(text_chunks) = parts_by_msg.get(&msg_id) else {
            continue;
        };
        let joined = text_chunks.join("\n");
        if is_injected_or_boilerplate_msg(&joined) {
            continue;
        }
        if let Some(clipped) = clip_msg(&joined, 2) {
            messages.push(json!({"role": role, "content": clipped}));
        }
    }
    if messages.len() < 3 {
        return vec![];
    }
    messages
}

#[allow(dead_code)]
pub fn parse_gemini_cli_session_all(path: &Path) -> Vec<serde_json::Value> {
    const MAX_GEMINI_JSON_BYTES: u64 = 50 * 1024 * 1024;
    let Ok(meta) = std::fs::metadata(path) else {
        return vec![];
    };
    if meta.len() > MAX_GEMINI_JSON_BYTES {
        return vec![];
    }
    let Ok(raw) = std::fs::read_to_string(path) else {
        return vec![];
    };
    let Ok(doc) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return vec![];
    };
    let Some(arr) = doc["messages"].as_array() else {
        return vec![];
    };
    let mut messages = vec![];
    for item in arr {
        let role_raw = item["type"]
            .as_str()
            .or_else(|| item["role"].as_str())
            .unwrap_or("");
        let role = match role_raw {
            "user" => "user",
            "gemini" | "model" | "assistant" => "assistant",
            _ => continue,
        };
        let content_val = &item["content"];
        let text = if let Some(s) = content_val.as_str() {
            s.to_string()
        } else if let Some(parts) = content_val.as_array() {
            parts
                .iter()
                .filter_map(|p| p["text"].as_str().or_else(|| p.as_str()))
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            item["text"].as_str().unwrap_or("").to_string()
        };
        if let Some(clipped) = clip_msg(&text, 2) {
            messages.push(json!({"role": role, "content": clipped}));
        }
    }
    if messages.len() < 3 {
        return vec![];
    }
    messages
}

#[allow(dead_code)]
pub fn parse_session_by_tool(tool: &str, path: &std::path::Path) -> Vec<serde_json::Value> {
    let path_str = path.to_string_lossy();
    if let Some((db_path, raw_sid)) = parse_sqlite_uri(&path_str) {
        return cap_latest_messages(
            parse_sqlite_session_all(Path::new(db_path), raw_sid),
            SINGLE_BATCH_MAX,
        );
    }
    match tool {
        "codex" => parse_codex_rollout(path),
        "zcode" => parse_zcode_model_io(path),
        "antigravity" => parse_antigravity_transcript(path),
        "cindy" => parse_cindy_session(path),
        "gemini_cli" => cap_latest_messages(parse_gemini_cli_session_all(path), SINGLE_BATCH_MAX),
        _ => parse_jsonl_session(path),
    }
}

#[allow(dead_code)]
pub fn parse_session_all_by_tool(
    tool: &str,
    path: &std::path::Path,
) -> Vec<serde_json::Value> {
    let path_str = path.to_string_lossy();
    if let Some((db_path, raw_sid)) = parse_sqlite_uri(&path_str) {
        return parse_sqlite_session_all(Path::new(db_path), raw_sid);
    }
    match tool {
        "codex" => parse_codex_rollout_all(path),
        "zcode" => parse_zcode_model_io_all(path),
        "antigravity" => parse_antigravity_transcript_all(path),
        "cindy" => parse_cindy_session_all(path),
        "gemini_cli" => parse_gemini_cli_session_all(path),
        _ => parse_jsonl_session_all(path),
    }
}

/// 将全量消息拆分为每批 `3..=max_per_batch`（默认 50）的合规分片。
/// 若末尾余数仅 1 或 2 条（单批入库要求 ≥3 条），自动将最后两批均分以保证全部批次都合法。
#[allow(dead_code)]
pub fn split_session_batches(
    messages: &[serde_json::Value],
    max_per_batch: usize,
) -> Vec<Vec<serde_json::Value>> {
    let max_n = max_per_batch.max(3);
    if messages.len() < 3 {
        return vec![];
    }
    if messages.len() <= max_n {
        return vec![messages.to_vec()];
    }
    let mut batches: Vec<Vec<serde_json::Value>> =
        messages.chunks(max_n).map(|c| c.to_vec()).collect();
    if let Some(last) = batches.last() {
        if last.len() < 3 && batches.len() >= 2 {
            let tail = batches.pop().unwrap();
            let mut prev = batches.pop().unwrap();
            prev.extend(tail);
            let split_at = prev.len() - 3;
            let right = prev.split_off(split_at);
            batches.push(prev);
            batches.push(right);
        }
    }
    batches
}

/// Offline read-only search over an exported Shutong space capsule SQLite DB (`shutong-capsule-v1`).
/// Opens strictly read-only with `query_only=ON` (and `immutable=1` fallback) so no `-wal`/`-shm` is created.
pub fn search_capsule_db(
    db_path: &Path,
    query: &str,
    top_n: usize,
    kind: &str,
) -> Result<serde_json::Value, String> {
    let q_trim = query.trim();
    if q_trim.is_empty() {
        return Err("query cannot be empty".to_string());
    }
    if !db_path.exists() {
        return Err(format!("capsule DB not found: {}", db_path.display()));
    }
    let conn = open_sqlite_readonly(db_path)?;
    let mut meta = serde_json::Map::new();
    if sqlite_table_exists_scan(&conn, "capsule_meta") {
        if let Ok(mut st) = conn.prepare("SELECT key, value FROM capsule_meta") {
            if let Ok(it) = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) {
                for (k, v) in it.flatten() {
                    meta.insert(k, json!(v));
                }
            }
        }
    }

    let q_lower = q_trim.to_lowercase();
    let mut terms: Vec<String> = q_lower
        .split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | ':' | '(' | ')' | '[' | ']' | '"' | '\'' | '/'))
        .filter(|t| !t.is_empty())
        .map(String::from)
        .collect();
    // Add overlapping CJK bigrams so multi-word CJK queries match partial overlaps offline.
    let mut cjk_bigrams: Vec<String> = Vec::new();
    for term in &terms {
        if !term.is_ascii() {
            let chars: Vec<char> = term.chars().collect();
            if chars.len() >= 3 {
                for w in chars.windows(2) {
                    let bg: String = w.iter().collect();
                    if !terms.contains(&bg) && !cjk_bigrams.contains(&bg) {
                        cjk_bigrams.push(bg);
                    }
                }
            }
        }
    }
    terms.extend(cjk_bigrams);
    if !terms.contains(&q_lower) {
        terms.push(q_lower.clone());
    }
    let score_text = |title: &str, body: &str, boost: f64| -> f64 {
        let tl = title.to_lowercase();
        let bl = body.to_lowercase();
        let mut s = 0.0f64;
        if tl.contains(&q_lower) {
            s += 5.0;
        }
        if bl.contains(&q_lower) {
            s += 3.0;
        }
        for term in &terms {
            if term.chars().count() < 2 {
                continue;
            }
            if tl.contains(term) {
                s += 1.5;
            }
            if bl.contains(term) {
                s += 0.7;
            }
        }
        if s > 0.0 {
            s + boost
        } else {
            0.0
        }
    };

    let want_mem = matches!(kind, "all" | "memory");
    let want_chunk = matches!(kind, "all" | "chunk");
    let want_ent = matches!(kind, "all" | "entity");
    if !want_mem && !want_chunk && !want_ent {
        return Err(format!("invalid kind '{kind}': expected all|memory|chunk|entity"));
    }

    let mut scored: Vec<(f64, serde_json::Value)> = Vec::new();
    if want_mem && sqlite_table_exists_scan(&conn, "memories") {
        if let Ok(mut st) = conn.prepare(
            "SELECT id, COALESCE(title,''), COALESCE(content,''), COALESCE(type,'fact'), COALESCE(importance,0.5), COALESCE(created_at,'') FROM memories",
        ) {
            if let Ok(it) = st.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, f64>(4)?,
                    r.get::<_, String>(5)?,
                ))
            }) {
                for (id, title, content, mtype, imp, date) in it.flatten() {
                    let s = score_text(&title, &content, imp.clamp(0.0, 1.0) * 0.5);
                    if s > 0.0 {
                        scored.push((
                            s,
                            json!({
                                "kind": "memory",
                                "id": id,
                                "title": title,
                                "type": mtype,
                                "date": date,
                                "text": content,
                                "score": s,
                            }),
                        ));
                    }
                }
            }
        }
    }

    if want_chunk && sqlite_table_exists_scan(&conn, "chunks") {
        if let Ok(mut st) = conn.prepare(
            "SELECT file, COALESCE(section,''), COALESCE(type,''), COALESCE(date,''), COALESCE(text,'') FROM chunks",
        ) {
            if let Ok(it) = st.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                ))
            }) {
                for (file, section, ctype, date, text) in it.flatten() {
                    let s = score_text(&format!("{file} {section}"), &text, 0.0);
                    if s > 0.0 {
                        scored.push((
                            s,
                            json!({
                                "kind": "chunk",
                                "file": file,
                                "section": section,
                                "type": ctype,
                                "date": date,
                                "text": text,
                                "score": s,
                            }),
                        ));
                    }
                }
            }
        }
    }

    if want_ent && sqlite_table_exists_scan(&conn, "kg_entities") {
        if let Ok(mut st) = conn.prepare(
            "SELECT name, COALESCE(type,''), COALESCE(desc,'') FROM kg_entities",
        ) {
            if let Ok(it) = st.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            }) {
                for (name, etype, desc) in it.flatten() {
                    let s = score_text(&name, &desc, 0.0);
                    if s > 0.0 {
                        scored.push((
                            s,
                            json!({
                                "kind": "entity",
                                "name": name,
                                "type": etype,
                                "text": desc,
                                "score": s,
                            }),
                        ));
                    }
                }
            }
        }
    }

    scored.sort_by(|a, b| b.0.total_cmp(&a.0));
    let results: Vec<serde_json::Value> = scored
        .into_iter()
        .take(top_n.clamp(1, 100))
        .map(|(_, v)| v)
        .collect();
    Ok(json!({
        "ok": true,
        "capsule": serde_json::Value::Object(meta),
        "results": results,
    }))
}

#[cfg(test)]
mod harness_scan_tests {
    use super::*;
    use std::path::PathBuf;

    struct TempDir(std::path::PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "st_scan_{tag}_{}_{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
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

    #[test]
    fn antigravity_transcript_parser_and_session_id() {
        let tmp = TempDir::new("ag");
        let conv = "11111111-2222-4333-8444-555555555555";
        let log_dir = tmp
            .0
            .join(format!(".gemini/antigravity/brain/{conv}/.system_generated/logs"));
        std::fs::create_dir_all(&log_dir).unwrap();
        let tp = log_dir.join("transcript.jsonl");
        let lines = [
            r#"{"step_index":0,"type":"USER_INPUT","content":"<USER_REQUEST>\n实现会话导入\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nOS: mac\n</ADDITIONAL_METADATA>"}"#,
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","thinking":"思考中仅内部推理"}"#,
            r#"{"step_index":2,"type":"GENERIC","content":"tool call output"}"#,
            r#"{"step_index":3,"type":"SYSTEM_MESSAGE","content":"internal system msg"}"#,
            r#"{"step_index":4,"type":"PLANNER_RESPONSE","content":"已经帮你加上 Antigravity 解析器了。"}"#,
            r#"{"step_index":5,"type":"USER_INPUT","content":"好的，顺便也加上 Cindy 解析。"}"#,
        ]
        .join("\n");
        std::fs::write(&tp, lines).unwrap();

        assert_eq!(session_id_for_path("antigravity", &tp), conv);
        let msgs = parse_antigravity_transcript(&tp);
        assert_eq!(msgs.len(), 3, "应只留 USER_INPUT 与带 content 的 PLANNER_RESPONSE: {msgs:?}");
        assert_eq!(msgs[0]["role"], "user");
        assert_eq!(msgs[0]["content"], "实现会话导入");
        assert_eq!(msgs[1]["role"], "assistant");
        assert_eq!(msgs[2]["content"], "好的，顺便也加上 Cindy 解析。");
    }

    #[test]
    fn cindy_pi_agent_and_codex_parsers_and_cwd() {
        let tmp = TempDir::new("cindy");
        let pi_dir = tmp
            .0
            .join("Library/Application Support/Cindy/pi-agent-home/sessions");
        let cx_dir = tmp
            .0
            .join("Library/Application Support/CindyGlobal/codex-home/sessions/2026/12/08");
        std::fs::create_dir_all(&pi_dir).unwrap();
        std::fs::create_dir_all(&cx_dir).unwrap();

        let pi_file = pi_dir.join("2026-11-14T06-13-50-467Z_pi01.jsonl");
        let pi_lines = [
            r#"{"type":"session","version":3,"id":"pi01","cwd":"/Users/alice/projA"}"#,
            r#"{"type":"message","message":{"role":"system","content":"system prompt"}}"#,
            r#"{"type":"message","message":{"role":"user","content":[{"type":"text","text":"查一下今天工单"}]}}"#,
            r#"{"type":"message","message":{"role":"toolResult","toolName":"search","content":[{"type":"text","text":"raw tool result"}]}}"#,
            r#"{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"已汇总今日工单共 3 条"}]}}"#,
            r#"{"type":"message","message":{"role":"user","content":[{"type":"text","text":"帮我保存这段结论"}]}}"#,
        ]
        .join("\n");
        std::fs::write(&pi_file, pi_lines).unwrap();

        assert_eq!(
            extract_session_cwd("cindy", &pi_file).as_deref(),
            Some("/Users/alice/projA")
        );
        let pi_msgs = parse_cindy_session(&pi_file);
        assert_eq!(pi_msgs.len(), 3, "system 与 toolResult 须过滤: {pi_msgs:?}");
        assert_eq!(pi_msgs[0]["content"], "查一下今天工单");

        let cx_file = cx_dir.join("rollout-2026-12-08-cx01.jsonl");
        let cx_lines = [
            r#"{"type":"session_meta","payload":{"session_id":"cx01","cwd":"/Users/alice/projB"}}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"第一步检查什么？"}]}}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"先检查数据库连接池参数。"}]}}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"明白，我去核对配置。"}]}}"#,
        ]
        .join("\n");
        std::fs::write(&cx_file, cx_lines).unwrap();

        assert_eq!(
            extract_session_cwd("cindy", &cx_file).as_deref(),
            Some("/Users/alice/projB")
        );
        let cx_msgs = parse_cindy_session(&cx_file);
        assert_eq!(cx_msgs.len(), 3, "{cx_msgs:?}");
        assert_eq!(cx_msgs[1]["content"], "先检查数据库连接池参数。");
    }

    #[test]
    fn scan_tool_sessions_discovers_all_four_priority_harnesses() {
        let tmp = TempDir::new("all4");
        let home = tmp.0.to_string_lossy().to_string();

        let zdir = tmp.0.join(".zcode/cli/rollout");
        let adir = tmp
            .0
            .join(".gemini/antigravity/brain/conv-xyz/.system_generated/logs");
        let xdir = tmp.0.join(".codex/sessions/2026/12/08");
        let cdir = tmp
            .0
            .join("Library/Application Support/Cindy/pi-agent-home/sessions");
        for d in [&zdir, &adir, &xdir, &cdir] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(zdir.join("model-io-sess_z1.jsonl"), "{}\n").unwrap();
        std::fs::write(adir.join("transcript.jsonl"), "{}\n").unwrap();
        std::fs::write(
            xdir.join("rollout-cx1.jsonl"),
            r#"{"type":"session_meta","payload":{"cwd":"/repo/cx"}}"#,
        )
        .unwrap();
        std::fs::write(
            cdir.join("s-cindy1.jsonl"),
            r#"{"type":"session","cwd":"/repo/cd"}"#,
        )
        .unwrap();

        let found = scan_tool_sessions(&home, "all", 20);
        let tools: std::collections::HashSet<&str> = found
            .iter()
            .filter_map(|x| x["tool"].as_str())
            .collect();
        assert_eq!(tools.len(), 4, "应扫描出 zcode/antigravity/codex/cindy 四家: {found:?}");
        let ag_item = found
            .iter()
            .find(|x| x["tool"] == "antigravity")
            .expect("antigravity item");
        assert_eq!(ag_item["session_id"], "conv-xyz");
    }

    #[test]
    fn split_session_batches_respects_3_to_50_contract() {
        let make = |n: usize| -> Vec<serde_json::Value> {
            (0..n)
                .map(|i| json!({"role": if i % 2 == 0 { "user" } else { "assistant" }, "content": format!("msg {i}")}))
                .collect()
        };
        assert!(split_session_batches(&make(2), 50).is_empty());
        assert_eq!(split_session_batches(&make(3), 50).len(), 1);
        assert_eq!(split_session_batches(&make(50), 50).len(), 1);

        for n in [51usize, 52, 53, 100, 101, 105] {
            let bs = split_session_batches(&make(n), 50);
            let total: usize = bs.iter().map(|b| b.len()).sum();
            assert_eq!(total, n);
            for b in &bs {
                assert!(
                    (3..=50).contains(&b.len()),
                    "n={n} 分片长度 {} 越界 [3..=50]",
                    b.len()
                );
            }
        }
    }

    #[test]
    fn parse_session_all_by_tool_does_not_truncate_claude_code_at_50() {
        let tmp = TempDir::new("cc80");
        let fp = tmp.0.join("cc80.jsonl");
        let lines: String = (0..80)
            .map(|i| {
                let role = if i % 2 == 0 { "user" } else { "assistant" };
                serde_json::json!({"role": role, "content": format!("第 {i} 条对话内容足够长以通过过滤")})
                    .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&fp, lines).unwrap();

        let all = parse_session_all_by_tool("claude_code", &fp);
        assert_eq!(all.len(), 80, "全量解析 claude_code 不得被截断为 50 条");
        let capped = parse_session_by_tool("claude_code", &fp);
        assert_eq!(capped.len(), 50, "单批接口仍保留 50 条上限");
    }

    #[test]
    fn zcode_sqlite_adapter_readonly_filters_dedups_and_resolves_uri() {
        let tmp = TempDir::new("zcode_sqlite");
        let zdb_dir = tmp.0.join(".zcode/cli/db");
        let zroll_dir = tmp.0.join(".zcode/cli/rollout");
        std::fs::create_dir_all(&zdb_dir).unwrap();
        std::fs::create_dir_all(&zroll_dir).unwrap();
        let db_path = zdb_dir.join("db.sqlite");

        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE session (
                    id TEXT PRIMARY KEY,
                    parent_id TEXT,
                    directory TEXT NOT NULL,
                    time_created INTEGER NOT NULL,
                    time_updated INTEGER NOT NULL,
                    time_deleted INTEGER
                );
                CREATE TABLE message (
                    id TEXT PRIMARY KEY,
                    session_id TEXT NOT NULL,
                    time_created INTEGER NOT NULL,
                    time_updated INTEGER NOT NULL,
                    data TEXT NOT NULL,
                    sequence INTEGER
                );
                CREATE TABLE part (
                    id TEXT PRIMARY KEY,
                    message_id TEXT NOT NULL,
                    session_id TEXT NOT NULL,
                    time_created INTEGER NOT NULL,
                    time_updated INTEGER NOT NULL,
                    data TEXT NOT NULL,
                    sequence INTEGER
                );",
            )
            .unwrap();
            // 主会话（13 位毫秒时间戳）
            conn.execute(
                "INSERT INTO session VALUES ('sess_main1', NULL, '/repo/main_app', 1765000000000, 1765000005000, NULL)",
                [],
            )
            .unwrap();
            // 逻辑删除会话（应跳过）
            conn.execute(
                "INSERT INTO session VALUES ('sess_del', NULL, '/repo/del', 1765000000000, 1765000009000, 1765000010000)",
                [],
            )
            .unwrap();
            // subagent 会话（更新时间虽更靠后，应排在主会话之后）
            conn.execute(
                "INSERT INTO session VALUES ('sess_sub', 'sess_main1', '/repo/sub', 1765000000000, 1765000008000, NULL)",
                [],
            )
            .unwrap();

            // 主会话消息（含 synthetic / model-only / hook 注入垃圾，仅 3 条真实消息留存）
            let msgs = [
                ("m1", 1, r#"{"role":"user","synthetic":false}"#, r#"{"type":"text","text":"请排查 Phase 2B 连接池问题"}"#),
                ("m2", 2, r#"{"role":"user","synthetic":true}"#, r#"{"type":"text","text":"synthetic system prompt"}"#),
                ("m3", 3, r#"{"role":"assistant","visibility":"model-only"}"#, r#"{"type":"text","text":"hidden reasoning note"}"#),
                ("m4", 4, r#"{"role":"user"}"#, r#"{"type":"text","text":"<system-reminder>hook context</system-reminder>"}"#),
                ("m5", 5, r#"{"role":"assistant"}"#, r#"{"type":"text","text":"先检查 SQLite 只读连接模式，确认不写 WAL。"}"#),
                ("m6", 6, r#"{"role":"user"}"#, r#"{"type":"text","text":"好的，我已经核对过 immutable 参数。"}"#),
            ];
            for (mid, seq, md, pd) in msgs {
                conn.execute(
                    "INSERT INTO message VALUES (?1, 'sess_main1', ?2, ?2, ?3, ?2)",
                    rusqlite::params![mid, seq * 1000i64, md],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO part VALUES (?1, ?2, 'sess_main1', ?3, ?3, ?4, 0)",
                    rusqlite::params![format!("p_{mid}"), mid, seq * 1000i64, pd],
                )
                .unwrap();
            }
        }
        // WAL 与 SHM 全清空验证只读不回建
        let _ = std::fs::remove_file(db_path.with_extension("sqlite-wal"));
        let _ = std::fs::remove_file(db_path.with_extension("sqlite-shm"));
        // 放一个同 ID 的 rollout 文件，验证 db 覆盖后不再重复扫描
        std::fs::write(zroll_dir.join("model-io-sess_main1.jsonl"), "{}\n").unwrap();

        let home_s = tmp.0.to_string_lossy().to_string();
        let scanned_default = scan_tool_sessions(&home_s, "zcode", 20);
        assert_eq!(scanned_default.len(), 1, "默认扫描必须过滤 subagent 仅留主会话: {scanned_default:?}");
        assert_eq!(scanned_default[0]["session_id"], "model-io-sess_main1");
        let scanned = scan_tool_sessions_with_opts(&home_s, "zcode", 20, true);
        assert_eq!(scanned.len(), 2, "显式 include_noise=true + 已删除过滤 + rollout 去重后应剩 2 个会话: {scanned:?}");
        assert_eq!(scanned[0]["session_id"], "model-io-sess_main1", "主会话优先级须高于更新时间更近的 subagent");
        assert_eq!(scanned[0]["mtime"], 1_765_000_005, "13 位毫秒必须正确转成 10 位秒");
        assert_eq!(scanned[0]["cwd"], "/repo/main_app");

        let syn_path = PathBuf::from(scanned[0]["file"].as_str().unwrap());
        assert_eq!(session_id_for_path("zcode", &syn_path), "model-io-sess_main1");
        assert_eq!(extract_session_cwd("zcode", &syn_path).as_deref(), Some("/repo/main_app"));

        let parsed = parse_session_all_by_tool("zcode", &syn_path);
        assert_eq!(parsed.len(), 3, "synthetic/model-only/system-reminder 必须全部剥除: {parsed:?}");
        assert_eq!(parsed[0]["content"], "请排查 Phase 2B 连接池问题");
        assert!(!db_path.with_extension("sqlite-wal").exists(), "只读打开绝不能生成 -wal");
    }

    #[test]
    fn antigravity_guards_10mib_line_and_filters_source_and_gemini_cli() {
        let tmp = TempDir::new("ag_guard_gemini");
        let tp = tmp.0.join("transcript.jsonl");
        let giant_line = format!(
            "{{\"step_index\":0,\"type\":\"USER_INPUT\",\"source\":\"USER_EXPLICIT\",\"content\":\"{}\"}}",
            "A".repeat(MAX_JSONL_LINE_BYTES + 128)
        );
        let content = [
            giant_line,
            r#"{"step_index":1,"type":"USER_INPUT","source":"SYSTEM_INJECTED","content":"ignored injected"}"#.to_string(),
            r#"{"step_index":2,"type":"USER_INPUT","source":"USER_EXPLICIT","content":"第一条正常用户输入"}"#.to_string(),
            r#"{"step_index":3,"type":"PLANNER_RESPONSE","source":"MODEL","content":"第一条模型回复内容"}"#.to_string(),
            r#"{"step_index":4,"type":"USER_INPUT","source":"USER","content":"第二条用户确认继续"}"#.to_string(),
        ]
        .join("\n");
        std::fs::write(&tp, content).unwrap();

        let msgs = parse_antigravity_transcript_all(&tp);
        assert_eq!(msgs.len(), 3, "超过 10 MiB 行与非法 source 应安全跳过: {msgs:?}");
        assert_eq!(msgs[0]["content"], "第一条正常用户输入");

        // Gemini CLI JSON 懒扫与解析
        let gchat_dir = tmp.0.join(".gemini/tmp/proj1/chats");
        std::fs::create_dir_all(&gchat_dir).unwrap();
        let gf = gchat_dir.join("session-gem001.json");
        std::fs::write(
            &gf,
            serde_json::json!({
                "messages": [
                    {"type": "user", "content": "Gemini CLI 问题测试"},
                    {"type": "gemini", "content": [{"text": "这是 Gemini 回复"}]},
                    {"type": "user", "content": "确认写入索引"}
                ]
            })
            .to_string(),
        )
        .unwrap();
        let g_scan = scan_tool_sessions(&tmp.0.to_string_lossy(), "gemini_cli", 10);
        assert_eq!(g_scan.len(), 1);
        assert_eq!(g_scan[0]["session_id"], "gem001");
        assert_eq!(parse_session_all_by_tool("gemini_cli", &gf).len(), 3);
    }

    #[test]
    fn opencode_cursor_dedup_limit_and_immutable_ro_and_zcode_guard() {
        let tmp = TempDir::new("phase2b_multi_guard");
        let home_s = tmp.0.to_string_lossy().to_string();

        // 1) OpenCode 只读 SQLite：保留原始 ses_... ID（不加 model-io-）+ cwd extract + model-io- 前缀兼容
        let odb_dir = tmp.0.join(".local/share/opencode");
        std::fs::create_dir_all(&odb_dir).unwrap();
        let odb = odb_dir.join("opencode.db");
        {
            let c = rusqlite::Connection::open(&odb).unwrap();
            c.execute_batch(
                "CREATE TABLE session (id TEXT PRIMARY KEY, parent_id TEXT, directory TEXT, time_created INTEGER, time_updated INTEGER, time_deleted INTEGER);
                 CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT, sequence INTEGER);
                 CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT, sequence INTEGER);
                 INSERT INTO session VALUES ('ses_op001', NULL, '/repo/opencode_proj', 1765000000000, 1765000010000, NULL);
                 INSERT INTO message VALUES ('om1', 'ses_op001', 1000, 1000, '{\"role\":\"user\"}', 1);
                 INSERT INTO part VALUES ('op1', 'om1', 'ses_op001', 1000, 1000, '{\"type\":\"text\",\"text\":\"OpenCode 第1问：测试只读 SQLite\"}', 0);
                 INSERT INTO message VALUES ('om2', 'ses_op001', 2000, 2000, '{\"role\":\"assistant\"}', 2);
                 INSERT INTO part VALUES ('op2', 'om2', 'ses_op001', 2000, 2000, '{\"type\":\"text\",\"text\":\"OpenCode 第1答：保留 ses_ ID\"}', 0);
                 INSERT INTO message VALUES ('om3', 'ses_op001', 3000, 3000, '{\"role\":\"user\"}', 3);
                 INSERT INTO part VALUES ('op3', 'om3', 'ses_op001', 3000, 3000, '{\"type\":\"text\",\"text\":\"OpenCode 第2问：确认消息入库\"}', 0);",
            )
            .unwrap();
        }
        let o_scan = scan_tool_sessions(&home_s, "opencode", 10);
        assert_eq!(o_scan.len(), 1);
        assert_eq!(o_scan[0]["session_id"], "ses_op001");
        let o_uri = PathBuf::from(o_scan[0]["file"].as_str().unwrap());
        assert_eq!(extract_session_cwd("opencode", &o_uri).as_deref(), Some("/repo/opencode_proj"));
        let prefixed_o_uri = PathBuf::from(format!("sqlite://{}#model-io-ses_op001", odb.display()));
        assert_eq!(extract_session_cwd("opencode", &prefixed_o_uri).as_deref(), Some("/repo/opencode_proj"));
        assert_eq!(parse_session_all_by_tool("opencode", &o_uri).len(), 3);

        // 2) Cursor agent-transcripts 扫描 + 解析
        let cdir = tmp.0.join(".cursor/projects/proj1/agent-transcripts");
        std::fs::create_dir_all(&cdir).unwrap();
        let cf = cdir.join("cur_sess_1.jsonl");
        std::fs::write(
            &cf,
            [
                r#"{"role":"user","content":"Cursor 第一轮提问检查"}"#,
                r#"{"role":"assistant","content":"Cursor 第一轮回答检查"}"#,
                r#"{"role":"user","content":"Cursor 第二轮确认通过"}"#,
            ]
            .join("\n")
                + "\n",
        )
        .unwrap();
        let cur_scan = scan_tool_sessions(&home_s, "cursor", 10);
        assert_eq!(cur_scan.len(), 1);
        assert_eq!(cur_scan[0]["session_id"], "cur_sess_1");
        assert_eq!(parse_session_all_by_tool("cursor", &cf).len(), 3);

        // 3) ZCode rollout 去重在 limit=1 与 time_deleted 墓碑下不得复活旧 jsonl
        let zdb_dir = tmp.0.join(".zcode/cli/db");
        let zroll_dir = tmp.0.join(".zcode/cli/rollout");
        std::fs::create_dir_all(&zdb_dir).unwrap();
        std::fs::create_dir_all(&zroll_dir).unwrap();
        let zdb = zdb_dir.join("db.sqlite");
        {
            let c = rusqlite::Connection::open(&zdb).unwrap();
            c.execute_batch(
                "CREATE TABLE session (id TEXT PRIMARY KEY, parent_id TEXT, directory TEXT, time_created INTEGER, time_updated INTEGER, time_deleted INTEGER);
                 CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT, sequence INTEGER);
                 CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT, sequence INTEGER);
                 INSERT INTO session VALUES ('z_new', NULL, '/repo/z1', 2000000000000, 2000000005000, NULL);
                 INSERT INTO session VALUES ('z_old', NULL, '/repo/z2', 2000000000000, 2000000003000, NULL);
                 INSERT INTO session VALUES ('z_del', NULL, '/repo/z3', 2000000000000, 2000000009000, 2000000009500);",
            )
            .unwrap();
        }
        std::fs::write(zroll_dir.join("model-io-z_old.jsonl"), "{}\n").unwrap();
        std::fs::write(zroll_dir.join("model-io-z_del.jsonl"), "{}\n").unwrap();
        std::fs::write(zroll_dir.join("model-io-z_legacy_only.jsonl"), "{}\n").unwrap();
        let z_limited = scan_tool_sessions(&home_s, "zcode", 1);
        assert_eq!(z_limited.len(), 1);
        assert_eq!(z_limited[0]["session_id"], "model-io-z_new", "rollout 不得越过 limit 抢占或复活已删会话: {z_limited:?}");
        let z_all = scan_tool_sessions(&home_s, "zcode", 10);
        let sids: Vec<_> = z_all.iter().filter_map(|v| v["session_id"].as_str()).collect();
        assert!(!sids.contains(&"model-io-z_del"), "已删会话 rollout 不得复活: {sids:?}");
        assert!(sids.contains(&"model-io-z_legacy_only"), "仅存 rollout 的历史会话应保留: {sids:?}");

        // 4) ZCode rollout >10 MiB 超长行护栏
        let big_roll = tmp.0.join("big_zcode.jsonl");
        let giant = format!(
            "{{\"request\":{{\"messagesKind\":\"full\",\"messages\":[{{\"role\":\"user\",\"content\":\"{}\"}}]}},\"response\":{{\"text\":\"too big\"}}}}",
            "B".repeat(MAX_JSONL_LINE_BYTES + 128)
        );
        let ok_line = |u: &str, a: &str| {
            format!(
                "{{\"request\":{{\"messagesKind\":\"full\",\"messages\":[{{\"role\":\"user\",\"content\":\"{u}\"}}]}},\"response\":{{\"text\":\"{a}\"}}}}"
            )
        };
        std::fs::write(
            &big_roll,
            [
                giant,
                ok_line("第一条正常 ZCode rollout 消息", "第一条正常助手回复文本"),
                ok_line("第二条正常 ZCode rollout 消息", "第二条正常助手回复文本"),
            ]
            .join("\n")
                + "\n",
        )
        .unwrap();
        let zm = parse_zcode_model_io_all(&big_roll);
        assert_eq!(zm.len(), 4, "超过 10 MiB 行必须跳过并保底解析后续行: {zm:?}");

        // 5) Cindy preamble 超 8 行仍应识别 pi，全空白则返回空串不锁 dead jsonl
        let cp = tmp.0.join("cindy_preamble.jsonl");
        let mut c_lines: Vec<String> = (0..12)
            .map(|i| serde_json::json!({"preamble": i}).to_string())
            .collect();
        c_lines.push(serde_json::json!({"type": "session", "id": "pi_p", "cwd": "/repo"}).to_string());
        std::fs::write(&cp, c_lines.join("\n") + "\n").unwrap();
        assert_eq!(detect_cindy_subformat(&cp), "pi");
        let empty_cp = tmp.0.join("cindy_empty.jsonl");
        std::fs::write(&empty_cp, "{}\n{}\n").unwrap();
        assert_eq!(detect_cindy_subformat(&empty_cp), "");

        // 6) 只读目录（无 -shm）下 WAL 库的 immutable=1 兜底探测
        let wal_dir = tmp.0.join("wal_ro_dir");
        std::fs::create_dir_all(&wal_dir).unwrap();
        let wal_db = wal_dir.join("ro_wal.sqlite");
        {
            let wc = rusqlite::Connection::open(&wal_db).unwrap();
            wc.execute_batch(
                "PRAGMA journal_mode=WAL;
                 CREATE TABLE session (id TEXT PRIMARY KEY, parent_id TEXT, directory TEXT, time_created INTEGER, time_updated INTEGER, time_deleted INTEGER);
                 CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT, sequence INTEGER);
                 CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT, sequence INTEGER);
                 INSERT INTO session VALUES ('s_wal', NULL, '/repo/wal_ro', 1000, 2000, NULL);
                 INSERT INTO message VALUES ('wm1', 's_wal', 1000, 1000, '{\"role\":\"user\"}', 1);
                 INSERT INTO part VALUES ('wp1', 'wm1', 's_wal', 1000, 1000, '{\"type\":\"text\",\"text\":\"WAL 只读第一条消息\"}', 0);
                 INSERT INTO message VALUES ('wm2', 's_wal', 2000, 2000, '{\"role\":\"assistant\"}', 2);
                 INSERT INTO part VALUES ('wp2', 'wm2', 's_wal', 2000, 2000, '{\"type\":\"text\",\"text\":\"WAL 只读第二条消息\"}', 0);
                 INSERT INTO message VALUES ('wm3', 's_wal', 3000, 3000, '{\"role\":\"user\"}', 3);
                 INSERT INTO part VALUES ('wp3', 'wm3', 's_wal', 3000, 3000, '{\"type\":\"text\",\"text\":\"WAL 只读第三条消息\"}', 0);",
            )
            .unwrap();
        }
        let _ = std::fs::remove_file(wal_db.with_extension("sqlite-shm"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            struct PermRestore(std::path::PathBuf, u32);
            impl Drop for PermRestore {
                fn drop(&mut self) {
                    let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(self.1));
                }
            }
            let _perm_guard = PermRestore(wal_dir.clone(), 0o755);
            std::fs::set_permissions(&wal_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
            let msgs = parse_sqlite_session_all(&wal_db, "s_wal");
            assert_eq!(msgs.len(), 3, "只读目录缺失 -shm 时必须经 immutable=1 正常读取 WAL 库: {msgs:?}");
            assert!(!wal_db.with_extension("sqlite-shm").exists());
        }
    }

    #[test]
    fn cindy_sqlite_adapter_readonly_unwraps_json_and_skips_rewound_and_triggers() {
        let tmp = TempDir::new("cindy_sqlite_v3");
        let cdir = tmp.0.join("Library/Application Support/Cindy");
        let pi_dir = cdir.join("pi-agent-home/sessions");
        std::fs::create_dir_all(&pi_dir).unwrap();
        let cdb = cdir.join("cindy-testowner.db");
        {
            let c = rusqlite::Connection::open(&cdb).unwrap();
            c.execute_batch(
                "CREATE TABLE sessions (id TEXT PRIMARY KEY, title TEXT, working_dir TEXT, parent_session_id TEXT, status TEXT, created_at INTEGER, updated_at INTEGER);
                 CREATE TABLE messages (id TEXT PRIMARY KEY, session_id TEXT, role TEXT, content TEXT, created_at INTEGER, rewind_at INTEGER);
                 INSERT INTO sessions VALUES ('c_main', '主会话', '/repo/cindy_app', NULL, 'active', 2000000000000, 2000000005000);
                 INSERT INTO sessions VALUES ('c_sub', '子会话', NULL, 'c_main', 'active', 2000000000000, 2000000009000);
                 INSERT INTO sessions VALUES ('imp-codex-uuid999', 'Codex导入', '/repo/codex_imp', NULL, 'archived', 2000000000000, 2000000001000);
                 INSERT INTO sessions VALUES ('c_ignored', '非活跃', '/repo/x', NULL, 'deleted', 2000000000000, 2000000009999);
                 INSERT INTO messages VALUES ('m0', 'c_main', 'user', '[UI_ACTION_TRIGGER]The user invited you', 1000, NULL);
                 INSERT INTO messages VALUES ('m1', 'c_main', 'user', '{\"text\":\"请帮我检查 Cindy SQLite 导出功能\",\"images\":[]}', 2000, NULL);
                 INSERT INTO messages VALUES ('m1b', 'c_main', 'user', '{\"text\":null,\"images\":[{\"url\":\"x\"}]}', 2500, NULL);
                 INSERT INTO messages VALUES ('m2', 'c_main', 'tool_use', '{\"toolName\":\"x\"}', 3000, NULL);
                 INSERT INTO messages VALUES ('m3', 'c_main', 'assistant', '[{\"type\":\"thinking\",\"text\":\"内部思考\"},{\"type\":\"text\",\"text\":\"已经查清 `session_scan.rs` 支持只读查询。\"}]', 4000, NULL);
                 INSERT INTO messages VALUES ('m4', 'c_main', 'assistant', '这条被回滚掉的旧回答不应入库。', 4500, 4600);
                 INSERT INTO messages VALUES ('m5', 'c_main', 'user', '{\"text\":\"很好，请继续验证测试结果。\"}', 5000, NULL);",
            )
            .unwrap();
        }
        // 备份文件与同 sid / imp-codex 旧 jsonl 必须被忽略/去重
        std::fs::write(cdir.join("cindy-testowner.db.bak.2026-12-10"), "bak").unwrap();
        std::fs::write(pi_dir.join("2026-12-10_c_main.jsonl"), "{}\n").unwrap();
        std::fs::write(pi_dir.join("rollout-2026-12-10-uuid999.jsonl"), "{}\n").unwrap();
        std::fs::write(pi_dir.join("2026-12-10_c_legacy.jsonl"), "{}\n").unwrap();

        let home_s = tmp.0.to_string_lossy().to_string();
        let scanned_default = scan_tool_sessions(&home_s, "cindy", 20);
        let sids_default: Vec<_> = scanned_default.iter().filter_map(|v| v["session_id"].as_str()).collect();
        assert_eq!(
            sids_default,
            vec!["c_main", "imp-codex-uuid999", "2026-12-10_c_legacy"],
            "默认扫描过滤 c_sub: {scanned_default:?}"
        );
        assert_eq!(scanned_default[0]["title"], "主会话");
        let scanned = scan_tool_sessions_with_opts(&home_s, "cindy", 20, true);
        let sids: Vec<_> = scanned.iter().filter_map(|v| v["session_id"].as_str()).collect();
        assert_eq!(
            sids,
            vec!["c_main", "imp-codex-uuid999", "2026-12-10_c_legacy", "c_sub"],
            "显式 include_noise=true 主会话优先 + deleted过滤 + imp-codex/legacy去重: {scanned:?}"
        );
        let uri = std::path::PathBuf::from(scanned[0]["file"].as_str().unwrap());
        assert_eq!(extract_session_cwd("cindy", &uri).as_deref(), Some("/repo/cindy_app"));
        let sub_uri = std::path::PathBuf::from(scanned[3]["file"].as_str().unwrap());
        assert_eq!(extract_session_cwd("cindy", &sub_uri), None, "NULL working_dir 必须返回 None");

        let parsed = parse_session_all_by_tool("cindy", &uri);
        assert_eq!(parsed.len(), 3, "null text/UI_ACTION_TRIGGER/tool_use/rewind_at 必须剥除: {parsed:?}");
        assert_eq!(parsed[0]["content"], "请帮我检查 Cindy SQLite 导出功能");
        assert_eq!(parsed[1]["content"], "已经查清 `session_scan.rs` 支持只读查询。");
        assert_eq!(parsed[2]["content"], "很好，请继续验证测试结果。");
        assert!(!cdb.with_extension("db-wal").exists());
    }

    #[test]
    fn native_titles_and_noise_filters_cover_codex_ag_zcode_and_bots() {
        let tmp = TempDir::new("native_titles_noise");
        let home_s = tmp.0.to_string_lossy().to_string();

        // 1) Codex session_index.jsonl + 真实会话 vs Orca bot 会话 + 分叉 rollout UUID
        let u_real = "00000000-0000-7000-8000-000000000001";
        let u_fork_p = "00000000-0000-7000-8000-000000000002";
        let u_fork_c = "00000000-0000-7000-8000-000000000003";
        let u_bot = "00000000-0000-7000-8000-000000000004";
        let codex_dir = tmp.0.join(".codex/sessions/2026/12/16");
        std::fs::create_dir_all(&codex_dir).unwrap();
        std::fs::write(
            tmp.0.join(".codex/session_index.jsonl"),
            [
                json!({"id": u_real, "thread_name": "线上排障总结"}).to_string(),
                json!({"id": u_fork_c, "thread_name": "Redis 地区前缀排查"}).to_string(),
                json!({"id": u_bot, "thread_name": "Look around"}).to_string(),
            ]
            .join("\n")
                + "\n",
        )
        .unwrap();
        std::fs::write(
            codex_dir.join(format!("rollout-2026-12-16T10-00-00-{u_real}.jsonl")),
            format!("{}\n", json!({"type":"session_meta","payload":{"cwd":"/Users/alice/shutong"}})),
        )
        .unwrap();
        std::fs::write(
            codex_dir.join(format!("rollout-2026-12-16T10-01-00-{u_fork_p}_{u_fork_c}.jsonl")),
            format!("{}\n", json!({"type":"session_meta","payload":{"cwd":"/Users/alice/team"}})),
        )
        .unwrap();
        std::fs::write(
            codex_dir.join(format!("rollout-2026-12-16T10-02-00-{u_bot}.jsonl")),
            format!("{}\n", json!({"type":"session_meta","payload":{"cwd":"/Users/alice/.orca/bots/bot-3"}})),
        )
        .unwrap();

        let codex_scan = scan_tool_sessions(&home_s, "codex", 10);
        assert_eq!(codex_scan.len(), 2, "Orca bot 必须被默认过滤: {codex_scan:?}");
        let codex_titles: HashSet<String> = codex_scan
            .iter()
            .filter_map(|v| v["title"].as_str().map(str::to_string))
            .collect();
        assert!(codex_titles.contains("线上排障总结"), "{codex_titles:?}");
        assert!(codex_titles.contains("Redis 地区前缀排查"), "{codex_titles:?}");

        // 2) Antigravity conversation_summaries.db 主会话标题 + subagent 过滤
        let ag_dir = tmp.0.join(".gemini/antigravity");
        std::fs::create_dir_all(ag_dir.join("brain/ag-root/.system_generated/logs")).unwrap();
        std::fs::create_dir_all(ag_dir.join("brain/ag-sub/.system_generated/logs")).unwrap();
        std::fs::write(ag_dir.join("brain/ag-root/.system_generated/logs/transcript.jsonl"), "{}\n").unwrap();
        std::fs::write(ag_dir.join("brain/ag-sub/.system_generated/logs/transcript.jsonl"), "{}\n").unwrap();
        {
            let conn = rusqlite::Connection::open(ag_dir.join("conversation_summaries.db")).unwrap();
            conn.execute_batch(
                "CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, title TEXT, preview TEXT, parent_conversation_id TEXT, nesting_depth INTEGER);
                 CREATE TABLE conversation_parents (conversation_id TEXT PRIMARY KEY, parent_id TEXT);
                 INSERT INTO conversation_summaries VALUES ('ag-root', '黑客入侵排查', 'fallback preview', '', 0);
                 INSERT INTO conversation_summaries VALUES ('ag-sub', '子任务研究', '', 'ag-root', 1);
                 INSERT INTO conversation_parents VALUES ('ag-sub', 'ag-root');",
            )
            .unwrap();
        }
        let ag_scan = scan_tool_sessions(&home_s, "antigravity", 10);
        assert_eq!(ag_scan.len(), 1, "Antigravity subagent 必须被过滤: {ag_scan:?}");
        assert_eq!(ag_scan[0]["session_id"], "ag-root");
        assert_eq!(ag_scan[0]["title"], "黑客入侵排查");

        // 3) ZCode task_type != 'interactive' (selection_side_chat / subagent_child) 过滤 + title 提取
        let zdb_dir = tmp.0.join(".zcode/cli/db");
        std::fs::create_dir_all(&zdb_dir).unwrap();
        {
            let c = rusqlite::Connection::open(zdb_dir.join("db.sqlite")).unwrap();
            c.execute_batch(
                "CREATE TABLE session (id TEXT PRIMARY KEY, parent_id TEXT, task_type TEXT, title TEXT, directory TEXT, time_updated INTEGER, time_deleted INTEGER);
                 INSERT INTO session VALUES ('z_root', NULL, 'interactive', '任务调度', '/repo/demo', 2000, NULL);
                 INSERT INTO session VALUES ('z_child_task', NULL, 'subagent_child', '内部子任务', '/repo/demo', 3000, NULL);",
            )
            .unwrap();
        }
        let z_scan = scan_tool_sessions(&home_s, "zcode", 10);
        assert_eq!(z_scan.len(), 1, "非 interactive task_type 须过滤: {z_scan:?}");
        assert_eq!(z_scan[0]["title"], "任务调度");

        // 4) collect_local_session_meta 校验同步标题与清理清单
        let meta = collect_local_session_meta(&home_s);
        let dels: Vec<_> = meta["delete_keys"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(dels.contains(&format!("codex:rollout-2026-12-16T10-02-00-{u_bot}").as_str()), "{dels:?}");
        assert!(dels.contains(&"antigravity:ag-sub"), "{dels:?}");
        assert!(dels.contains(&"zcode:model-io-z_child_task"), "{dels:?}");
    }

    #[test]
    fn t71_search_capsule_db_is_offline_readonly_and_ranks_matches() {
        let tmp = TempDir::new("capsule_search");
        let db = tmp.0.join("work.capsule.db");
        {
            let c = rusqlite::Connection::open(&db).unwrap();
            c.execute_batch(
                "CREATE TABLE capsule_meta(key TEXT PRIMARY KEY, value TEXT);
                 INSERT INTO capsule_meta VALUES ('space', 'work'), ('format', 'shutong-capsule-v1');
                 CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT, importance REAL, labels TEXT, created_at TEXT, space_id TEXT);
                 INSERT INTO memories VALUES ('m1', 'FlatIndex Tuning', 'Use SIMD scan for resident FlatIndex', 'decision', 0.9, '', '2026-12-20', 'work');
                 INSERT INTO memories VALUES ('m2', 'Other Note', 'Unrelated coffee note', 'fact', 0.5, '', '2026-12-20', 'work');
                 CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT, text TEXT, space_id TEXT);
                 INSERT INTO chunks VALUES (1, 'arch.md', '检索', 'lib', '2026-12-21', '混合检索支持中文分词', 'work');
                 CREATE TABLE kg_entities(name TEXT PRIMARY KEY, type TEXT, desc TEXT, space_id TEXT);
                 INSERT INTO kg_entities VALUES ('FlatIndex', 'component', 'Resident SIMD vector index', 'work');"
            ).unwrap();
        }
        let res = search_capsule_db(&db, "FlatIndex", 5, "all").unwrap();
        assert_eq!(res["capsule"]["space"], "work");
        let arr = res["results"].as_array().unwrap();
        assert!(arr.len() >= 2);
        assert!(arr.iter().any(|r| r["kind"] == "memory" && r["id"] == "m1"));
        assert!(arr.iter().any(|r| r["kind"] == "entity" && r["name"] == "FlatIndex"));

        let zh = search_capsule_db(&db, "中文分词", 5, "chunk").unwrap();
        assert_eq!(zh["results"].as_array().unwrap().len(), 1);
        assert_eq!(zh["results"][0]["file"], "arch.md");

        assert!(!tmp.0.join("work.capsule.db-wal").exists());
        assert!(!tmp.0.join("work.capsule.db-shm").exists());
    }
}
