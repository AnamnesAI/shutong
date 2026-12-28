//! Phase 1：结构化会话聚合索引（`session_index` / `session_index_parts`）与 `/api/v2/sessions` 接口。
//!
//! 设计要点：
//! 保留 `corpus/inbox/*-session-*.md` 作为 RAG 分块、证据链与人可读投影，不改现有 frontmatter；
//! 在 `kernel.db` 建立轻量级结构化索引，将同一会话的分片（`-p2/-p3` 与跨天续写）自动聚合为一条逻辑会话；
//! 列表查询走索引 + 单页批量回填，彻底消除每次打开页面全量扫盘数千文件的延迟；
//! 懒回填按 `(mtime, size_bytes)` 增量跳过未变化文件，冷启秒级自愈。

use axum::{
    extract::{Path as AxumPath, Query},
    http::{HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Json, Response},
};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

const SYNC_COOLDOWN_SECS: u64 = 30;
const MSG_INDEX_MAX_CHARS: usize = 8_000;
const FTS_MERGE_INTERVAL_FILES: usize = 200;
static LAST_INBOX_SYNC_SECS: AtomicU64 = AtomicU64::new(0);
static FTS_MUTATED_FILES: AtomicUsize = AtomicUsize::new(0);

/// 幂等创建 `session_index_parts` 与 `session_index` 表及查询索引。
pub(crate) fn ensure_session_index_schema(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS session_index_parts (
            file TEXT PRIMARY KEY,
            session_key TEXT NOT NULL,
            tool TEXT NOT NULL,
            base_sid TEXT NOT NULL,
            part_num INTEGER NOT NULL,
            space TEXT NOT NULL DEFAULT 'default',
            date TEXT NOT NULL DEFAULT '',
            title TEXT NOT NULL DEFAULT '',
            summary TEXT NOT NULL DEFAULT '',
            msg_count INTEGER NOT NULL DEFAULT 0,
            size_bytes INTEGER NOT NULL DEFAULT 0,
            mtime INTEGER NOT NULL DEFAULT 0,
            updated_at TEXT NOT NULL DEFAULT (datetime('now'))
        );
        CREATE INDEX IF NOT EXISTS idx_sip_session_key
            ON session_index_parts(session_key, part_num, date, file);
        CREATE INDEX IF NOT EXISTS idx_sip_mtime
            ON session_index_parts(mtime DESC);
        CREATE INDEX IF NOT EXISTS idx_sip_lookup
            ON session_index_parts(tool, base_sid, part_num, space, mtime DESC);
        CREATE INDEX IF NOT EXISTS idx_sip_canonical
            ON session_index_parts(session_key, part_num, mtime DESC, file DESC);
        CREATE INDEX IF NOT EXISTS idx_sip_space_msg
            ON session_index_parts(space, msg_count, file);

        CREATE TABLE IF NOT EXISTS session_index (
            session_key TEXT PRIMARY KEY,
            tool TEXT NOT NULL,
            base_sid TEXT NOT NULL,
            space TEXT NOT NULL DEFAULT 'default',
            title TEXT NOT NULL DEFAULT '',
            summary TEXT NOT NULL DEFAULT '',
            msg_count INTEGER NOT NULL DEFAULT 0,
            part_count INTEGER NOT NULL DEFAULT 1,
            total_size INTEGER NOT NULL DEFAULT 0,
            latest_date TEXT NOT NULL DEFAULT '',
            latest_file TEXT NOT NULL DEFAULT '',
            latest_mtime INTEGER NOT NULL DEFAULT 0,
            updated_at TEXT NOT NULL DEFAULT (datetime('now'))
        );
        CREATE INDEX IF NOT EXISTS idx_si_mtime
            ON session_index(latest_mtime DESC);
        CREATE INDEX IF NOT EXISTS idx_si_mtime_key
            ON session_index(latest_mtime DESC, session_key DESC);
        CREATE INDEX IF NOT EXISTS idx_si_tool_mtime
            ON session_index(tool, latest_mtime DESC);
        CREATE INDEX IF NOT EXISTS idx_si_space_mtime
            ON session_index(space, latest_mtime DESC);

        CREATE TABLE IF NOT EXISTS session_messages (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            session_key TEXT NOT NULL,
            file TEXT NOT NULL,
            part_num INTEGER NOT NULL,
            file_index INTEGER NOT NULL,
            role TEXT NOT NULL,
            text TEXT NOT NULL,
            text_truncated INTEGER NOT NULL DEFAULT 0,
            mtime INTEGER NOT NULL DEFAULT 0,
            UNIQUE(file, file_index)
        );
        CREATE INDEX IF NOT EXISTS idx_sm_session_order
            ON session_messages(session_key, part_num ASC, file_index ASC);
        CREATE INDEX IF NOT EXISTS idx_sm_file
            ON session_messages(file);

        CREATE VIRTUAL TABLE IF NOT EXISTS session_messages_fts USING fts5(
            text,
            identifiers,
            zh_tokens,
            tokenize=\"unicode61 tokenchars '_'\",
            detail=full
        );

        CREATE TABLE IF NOT EXISTS session_index_meta (
            key TEXT PRIMARY KEY,
            val TEXT NOT NULL
        );
        INSERT OR IGNORE INTO session_index_meta (key, val) VALUES ('msg_fts_v1', '1');

        CREATE TABLE IF NOT EXISTS session_meta_overrides (
            session_key TEXT PRIMARY KEY,
            custom_title TEXT NOT NULL DEFAULT '',
            updated_at TEXT NOT NULL DEFAULT (datetime('now'))
        );",
    )
    .map_err(|e| format!("初始化 session_index 表失败: {e}"))
}

/// 将 `session_id` 拆分为 `(base_sid, part_num)`：
/// 仅当末尾为 `-p<1..=999>` 且前缀非空时识别为分片号，其余归为第 `1` 段。
pub(crate) fn split_base_sid_and_part(session_id: &str) -> (String, i64) {
    let trimmed = session_id.trim();
    if let Some((prefix, suffix)) = trimmed.rsplit_once("-p") {
        if !prefix.is_empty() && !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(num) = suffix.parse::<i64>() {
                if (1..=999).contains(&num) {
                    return (prefix.to_string(), num);
                }
            }
        }
    }
    (trimmed.to_string(), 1)
}

fn clean_prompt_text(raw: &str) -> String {
    const BLOCK_TAGS: &[(&str, &str)] = &[
        ("<ADDITIONAL_METADATA>", "</ADDITIONAL_METADATA>"),
        ("<environment_context>", "</environment_context>"),
        ("<permissions instructions>", "</permissions instructions>"),
        ("<collaboration_mode>", "</collaboration_mode>"),
        ("<recommended_plugins>", "</recommended_plugins>"),
        ("<turn_aborted>", "</turn_aborted>"),
        ("<INSTRUCTIONS>", "</INSTRUCTIONS>"),
        ("<CONTEXT_SUMMARY>", "</CONTEXT_SUMMARY>"),
        ("<system-reminder>", "</system-reminder>"),
        ("<SYSTEM_MESSAGE>", "</SYSTEM_MESSAGE>"),
        ("<skill>", "</skill>"),
        ("<user_action>", "</user_action>"),
    ];
    let effective = if let Some((_, after)) = raw.split_once("## My request:") {
        after
    } else {
        raw
    };
    let mut kept = vec![];
    let mut active_close: Option<&str> = None;
    let mut in_orca_ctx = false;
    let has_orca_end = effective.lines().any(|l| l.trim() == ">>>");
    for line in effective.lines().map(str::trim) {
        if in_orca_ctx {
            if line == ">>>" {
                in_orca_ctx = false;
            }
            continue;
        }
        if let Some(close) = active_close {
            if line.contains(close) {
                active_close = None;
            }
            continue;
        }
        if line.starts_with("[Orca:") && has_orca_ctx_marker(line, has_orca_end) {
            in_orca_ctx = true;
            continue;
        }
        let mut matched_block = false;
        for &(open, close) in BLOCK_TAGS {
            if line.starts_with(open) {
                if !line.contains(close) {
                    active_close = Some(close);
                }
                matched_block = true;
                break;
            }
        }
        if matched_block
            || line.is_empty()
            || line.starts_with("<USER_REQUEST>")
            || line.starts_with("</USER_REQUEST>")
            || line.starts_with("# AGENTS.md instructions")
            || line.starts_with("# Files mentioned by the user")
        {
            continue;
        }
        kept.push(line);
    }
    kept.join(" ").split_whitespace().collect::<Vec<_>>().join(" ")
}

fn has_orca_ctx_marker(line: &str, has_orca_end: bool) -> bool {
    has_orca_end && (line.starts_with("[Orca: your other chats") || !line.ends_with(']'))
}

pub(crate) fn sanitize_session_title(raw: &str) -> String {
    let single = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_title(&single, 72)
}

pub(crate) fn is_boilerplate_title(title: &str, base_sid: &str) -> bool {
    let t = title.trim();
    t.is_empty()
        || t == base_sid
        || t.starts_with("# AGENTS.md instructions")
        || t.starts_with("# Files mentioned by the user")
        || t.starts_with("You are working inside Orca")
        || t.starts_with("[Orca:")
        || t.starts_with("<environment_context>")
        || t.starts_with("<INSTRUCTIONS>")
        || t.starts_with("<CONTEXT_SUMMARY>")
        || t.starts_with("<recommended_plugins>")
        || t.starts_with("This session is being continued from a previous conversation")
        || t.starts_with("model-io-ses-")
        || t.starts_with("rollout-2026-")
        || t.starts_with("rollout-2025-")
}

pub(crate) fn is_noise_session_content(title: &str, first_user_msg: &str) -> bool {
    let t = title.trim();
    let m = first_user_msg.trim_start();
    if t == "Look around"
        || t.contains("/.orca/bots/")
        || m.contains("/.orca/bots/")
        || t.starts_with("You are working inside Orca, a multi-agent IDE.")
        || m.starts_with("You are working inside Orca, a multi-agent IDE.")
    {
        return true;
    }
    false
}

fn truncate_title(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

fn pick_session_title<'a, I>(msgs: I, fallback: &str) -> String
where
    I: Iterator<Item = (&'a str, &'a str)>,
{
    let mut short_fallback: Option<String> = None;
    let mut preamble_fallback: Option<String> = None;
    for (role, content) in msgs {
        if role != "user" {
            continue;
        }
        let cleaned = clean_prompt_text(content);
        if cleaned.is_empty() {
            continue;
        }
        if cleaned.starts_with("This session is being continued from a previous conversation")
            || cleaned.starts_with("You are working inside Orca, a multi-agent IDE.")
        {
            if preamble_fallback.is_none() {
                preamble_fallback = Some(truncate_title(&cleaned, 72));
            }
            continue;
        }
        if cleaned.chars().count() >= 4 {
            return truncate_title(&cleaned, 72);
        }
        if short_fallback.is_none() {
            short_fallback = Some(truncate_title(&cleaned, 72));
        }
    }
    short_fallback
        .or(preamble_fallback)
        .unwrap_or_else(|| truncate_title(fallback, 72))
}

/// 从 `[{"role":..,"content":..}]` 提取可读会话标题（优先首条 `>= 4` 字的用户提问）。
pub(crate) fn extract_session_title(messages: &[Value], fallback: &str) -> String {
    pick_session_title(
        messages.iter().map(|m| {
            (
                m["role"].as_str().unwrap_or(""),
                m["content"].as_str().unwrap_or(""),
            )
        }),
        fallback,
    )
}

#[derive(Clone)]
struct PartRow {
    file: String,
    tool: String,
    base_sid: String,
    part_num: i64,
    space: String,
    date: String,
    title: String,
    summary: String,
    msg_count: i64,
    size_bytes: i64,
    mtime: i64,
}

/// 依据 `session_index_parts` 聚合刷新单条逻辑会话；按 `part_num` 去重取最新快照，
/// 避免跨天重新上传第 1 批时重复累加消息数。
pub(crate) fn refresh_session_aggregate(conn: &Connection, session_key: &str) -> Result<(), String> {
    let mut stmt = conn
        .prepare(
            "SELECT file, tool, base_sid, part_num, space, date, title, summary,
                    msg_count, size_bytes, mtime
             FROM session_index_parts
             WHERE session_key = ?
             ORDER BY part_num ASC, mtime DESC, date DESC, file DESC",
        )
        .map_err(|e| format!("查询会话分片失败: {e}"))?;
    let rows: Vec<PartRow> = stmt
        .query_map([session_key], |r| {
            Ok(PartRow {
                file: r.get(0)?,
                tool: r.get(1)?,
                base_sid: r.get(2)?,
                part_num: r.get(3)?,
                space: r.get(4)?,
                date: r.get(5)?,
                title: r.get(6)?,
                summary: r.get(7)?,
                msg_count: r.get(8)?,
                size_bytes: r.get(9)?,
                mtime: r.get(10)?,
            })
        })
        .map_err(|e| format!("读取会话分片失败: {e}"))?
        .flatten()
        .collect();

    if rows.is_empty() {
        conn.execute(
            "DELETE FROM session_index WHERE session_key = ?",
            [session_key],
        )
        .map_err(|e| format!("清理空会话索引失败: {e}"))?;
        let _ = conn.execute(
            "DELETE FROM session_meta_overrides WHERE session_key = ?",
            [session_key],
        );
        return Ok(());
    }

    // 同一 part_num 若存在跨天重导文件，仅保留最新一份参与消息计数与合并展示
    let mut canonical: Vec<&PartRow> = vec![];
    let mut seen_parts: HashSet<i64> = HashSet::new();
    for row in &rows {
        if seen_parts.insert(row.part_num) {
            canonical.push(row);
        }
    }

    let first = canonical[0];
    let latest = rows
        .iter()
        .max_by(|a, b| {
            (a.mtime, &a.date, &a.file).cmp(&(b.mtime, &b.date, &b.file))
        })
        .unwrap_or(first);

    let custom_title: Option<String> = conn
        .query_row(
            "SELECT custom_title FROM session_meta_overrides WHERE session_key = ?",
            [session_key],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let title = custom_title.unwrap_or_else(|| {
        canonical
            .iter()
            .map(|r| r.title.trim())
            .find(|t| !t.is_empty() && !is_boilerplate_title(t, &first.base_sid))
            .or_else(|| {
                canonical
                    .iter()
                    .map(|r| r.title.trim())
                    .find(|t| !t.is_empty())
            })
            .unwrap_or(first.base_sid.as_str())
            .to_string()
    });
    let summary = canonical
        .iter()
        .rev()
        .map(|r| r.summary.trim())
        .find(|s| !s.is_empty())
        .unwrap_or("")
        .to_string();
    let msg_count: i64 = canonical.iter().map(|r| r.msg_count).sum();
    let part_count = canonical.len() as i64;
    let total_size: i64 = rows.iter().map(|r| r.size_bytes).sum();

    conn.execute(
        "INSERT OR REPLACE INTO session_index
         (session_key, tool, base_sid, space, title, summary, msg_count, part_count,
          total_size, latest_date, latest_file, latest_mtime, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, datetime('now'))",
        params![
            session_key,
            latest.tool,
            first.base_sid,
            latest.space,
            title,
            summary,
            msg_count,
            part_count,
            total_size,
            latest.date,
            latest.file,
            latest.mtime,
        ],
    )
    .map_err(|e| format!("更新 session_index 失败: {e}"))?;
    Ok(())
}

/// 预先提取好全文、代码标识符与中文分词的消息索引载荷（在开启 DB 写事务前完成 CPU 计算）。
#[derive(Clone)]
pub(crate) struct PreparedMessage {
    pub(crate) role: String,
    pub(crate) text: String,
    pub(crate) text_truncated: bool,
    pub(crate) identifiers: String,
    pub(crate) zh_tokens: String,
}

fn truncate_chars(s: &str, max_chars: usize) -> (String, bool) {
    for (idx, (byte_idx, _)) in s.char_indices().enumerate() {
        if idx == max_chars {
            return (s[..byte_idx].to_string(), true);
        }
    }
    (s.to_string(), false)
}

fn push_unique_token(out: &mut Vec<String>, seen: &mut HashSet<String>, tok: String, cap: usize) {
    if out.len() >= cap || tok.len() < 2 {
        return;
    }
    if seen.insert(tok.clone()) {
        out.push(tok);
    }
}

/// 提取路径、API 路由、flag、错误码、snake_case、kebab-case 与 CamelCase 拆分词写入 `identifiers` 列，
/// 使 `unicode61 tokenchars '_'` 之外的符号组合也能被精确召回。
pub(crate) fn extract_code_identifiers(text: &str) -> String {
    const CAP: usize = 64;
    let mut out: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for raw_word in text.split(|c: char| {
        !(c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '-' | ':'))
    }) {
        if out.len() >= CAP {
            break;
        }
        let cleaned = raw_word.trim_matches(|c: char| matches!(c, '.' | '/' | ':' | '-'));
        if cleaned.len() < 2 {
            continue;
        }
        let has_sep = cleaned
            .bytes()
            .any(|b| matches!(b, b'/' | b'.' | b':' | b'-' | b'_'));
        let has_mixed_case = cleaned.bytes().any(|b| b.is_ascii_uppercase())
            && cleaned.bytes().any(|b| b.is_ascii_lowercase());
        let has_digit = cleaned.bytes().any(|b| b.is_ascii_digit());
        if !(has_sep || has_mixed_case || (has_digit && cleaned.len() >= 3)) {
            continue;
        }
        push_unique_token(&mut out, &mut seen, cleaned.to_ascii_lowercase(), CAP);

        if cleaned.bytes().any(|b| matches!(b, b'/' | b'.' | b':' | b'-')) {
            for seg in cleaned.split(['/', '.', ':', '-']) {
                if seg.len() >= 2 {
                    push_unique_token(&mut out, &mut seen, seg.to_ascii_lowercase(), CAP);
                }
            }
        }
        if has_mixed_case {
            let mut cur = String::new();
            let mut prev_lower = false;
            for ch in cleaned.chars() {
                if !ch.is_ascii_alphanumeric() {
                    if cur.len() >= 2 {
                        push_unique_token(&mut out, &mut seen, cur.to_ascii_lowercase(), CAP);
                    }
                    cur.clear();
                    prev_lower = false;
                    continue;
                }
                if prev_lower && ch.is_ascii_uppercase() && cur.len() >= 2 {
                    push_unique_token(&mut out, &mut seen, cur.to_ascii_lowercase(), CAP);
                    cur.clear();
                }
                prev_lower = ch.is_ascii_lowercase() || ch.is_ascii_digit();
                cur.push(ch);
            }
            if cur.len() >= 2 {
                push_unique_token(&mut out, &mut seen, cur.to_ascii_lowercase(), CAP);
            }
        }
    }
    out.join(" ")
}

fn build_zh_tokens(text: &str) -> String {
    const CAP: usize = 512;
    let mut out: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for tok in crate::retrieval::tokenize_zh(text) {
        if out.len() >= CAP {
            break;
        }
        if seen.insert(tok.clone()) {
            out.push(tok);
        }
    }
    out.join(" ")
}

fn prepare_one_message(role: &str, text: &str) -> PreparedMessage {
    let r = role.trim().to_ascii_lowercase();
    let norm_role = if r.is_empty() { "user".to_string() } else { r };
    let (clipped, truncated) = truncate_chars(text, MSG_INDEX_MAX_CHARS);
    let identifiers = extract_code_identifiers(&clipped);
    let zh_tokens = build_zh_tokens(&clipped);
    PreparedMessage {
        role: norm_role,
        text: clipped,
        text_truncated: truncated,
        identifiers,
        zh_tokens,
    }
}

pub(crate) fn prepare_messages_for_index(
    msgs: &[crate::conn::SessionMessage],
) -> Vec<PreparedMessage> {
    msgs.iter()
        .map(|m| prepare_one_message(&m.role, &m.text))
        .collect()
}

pub(crate) fn prepare_raw_messages_for_index(msgs: &[Value]) -> Vec<PreparedMessage> {
    msgs.iter()
        .map(|m| {
            let role = m["role"].as_str().unwrap_or("user");
            let text = m["content"]
                .as_str()
                .or_else(|| m["text"].as_str())
                .unwrap_or("");
            prepare_one_message(role, text)
        })
        .collect()
}

fn delete_file_messages_tx(tx: &Connection, file: &str) -> Result<(), String> {
    tx.execute(
        "DELETE FROM session_messages_fts WHERE rowid IN (SELECT id FROM session_messages WHERE file = ?1)",
        [file],
    )
    .map_err(|e| format!("清理 session_messages_fts 失败: {e}"))?;
    tx.execute("DELETE FROM session_messages WHERE file = ?1", [file])
        .map_err(|e| format!("清理 session_messages 失败: {e}"))?;
    Ok(())
}

fn delete_session_key_messages_tx(tx: &Connection, session_key: &str) -> Result<(), String> {
    tx.execute(
        "DELETE FROM session_messages_fts WHERE rowid IN (SELECT id FROM session_messages WHERE session_key = ?1)",
        [session_key],
    )
    .map_err(|e| format!("按会话清理 session_messages_fts 失败: {e}"))?;
    tx.execute(
        "DELETE FROM session_messages WHERE session_key = ?1",
        [session_key],
    )
    .map_err(|e| format!("按会话清理 session_messages 失败: {e}"))?;
    Ok(())
}

fn maybe_optimize_fts_merge(conn: &Connection) {
    let cur = FTS_MUTATED_FILES.fetch_add(1, Ordering::Relaxed) + 1;
    if cur >= FTS_MERGE_INTERVAL_FILES {
        FTS_MUTATED_FILES.store(0, Ordering::Relaxed);
        let _ = conn.execute(
            "INSERT INTO session_messages_fts(session_messages_fts, rank) VALUES('merge', 64)",
            [],
        );
    }
}

fn replace_file_messages_tx(
    tx: &Connection,
    session_key: &str,
    file: &str,
    part_num: i64,
    mtime: i64,
    msgs: &[PreparedMessage],
) -> Result<bool, String> {
    let existing_mtime: i64 = tx
        .query_row(
            "SELECT COALESCE(MAX(mtime), -1) FROM session_messages WHERE file = ?1",
            [file],
            |r| r.get(0),
        )
        .unwrap_or(-1);
    if existing_mtime > mtime {
        return Ok(false);
    }
    delete_file_messages_tx(tx, file)?;
    if msgs.is_empty() {
        return Ok(true);
    }
    let mut ins_msg = tx
        .prepare(
            "INSERT INTO session_messages
             (session_key, file, part_num, file_index, role, text, text_truncated, mtime)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )
        .map_err(|e| format!("准备 session_messages 写入失败: {e}"))?;
    let mut ins_fts = tx
        .prepare(
            "INSERT INTO session_messages_fts (rowid, text, identifiers, zh_tokens)
             VALUES (?1, ?2, ?3, ?4)",
        )
        .map_err(|e| format!("准备 session_messages_fts 写入失败: {e}"))?;
    for (idx, m) in msgs.iter().enumerate() {
        ins_msg
            .execute(params![
                session_key,
                file,
                part_num,
                idx as i64,
                m.role,
                m.text,
                if m.text_truncated { 1i64 } else { 0i64 },
                mtime,
            ])
            .map_err(|e| format!("写入 session_messages 失败: {e}"))?;
        let rowid = tx.last_insert_rowid();
        ins_fts
            .execute(params![rowid, m.text, m.identifiers, m.zh_tokens])
            .map_err(|e| format!("写入 session_messages_fts 失败: {e}"))?;
    }
    Ok(true)
}

/// 写入单条分片索引时的结构化参数，避免超长位置参数列表。
pub(crate) struct SessionPartUpsert<'a> {
    pub(crate) file: &'a str,
    pub(crate) tool: &'a str,
    pub(crate) session_id: &'a str,
    pub(crate) space: &'a str,
    pub(crate) date: &'a str,
    pub(crate) title: &'a str,
    pub(crate) summary: &'a str,
    pub(crate) msg_count: usize,
    pub(crate) size_bytes: u64,
    pub(crate) mtime: u64,
}

#[allow(clippy::too_many_arguments)]
fn insert_part_row_tx(
    tx: &Connection,
    file: &str,
    session_key: &str,
    tool: &str,
    base_sid: &str,
    part_num: i64,
    space: &str,
    date: &str,
    title: &str,
    summary: &str,
    msg_count: i64,
    size_bytes: i64,
    mtime: i64,
) -> Result<(), String> {
    let eff_space = if space.trim().is_empty() {
        "default"
    } else {
        space.trim()
    };
    tx.execute(
        "INSERT OR REPLACE INTO session_index_parts
         (file, session_key, tool, base_sid, part_num, space, date, title, summary,
          msg_count, size_bytes, mtime, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, datetime('now'))",
        params![
            file,
            session_key,
            tool,
            base_sid,
            part_num,
            eff_space,
            date,
            title,
            summary,
            msg_count,
            size_bytes,
            mtime,
        ],
    )
    .map_err(|e| format!("写入 session_index_parts 失败: {e}"))?;
    Ok(())
}

fn upsert_part_row_tx(
    tx: &Connection,
    part: &SessionPartUpsert<'_>,
) -> Result<(String, i64), String> {
    let (base_sid, part_num) = split_base_sid_and_part(part.session_id);
    let session_key = format!("{}:{base_sid}", part.tool);
    insert_part_row_tx(
        tx,
        part.file,
        &session_key,
        part.tool,
        &base_sid,
        part_num,
        part.space,
        part.date,
        part.title,
        part.summary,
        part.msg_count as i64,
        part.size_bytes as i64,
        part.mtime as i64,
    )?;
    refresh_session_aggregate(tx, &session_key)?;
    Ok((session_key, part_num))
}

/// 校验 ASCII `YYYY-MM-DD` 合法日期格式（非闰年细节不苛求，防脏字符写入文件名/frontmatter）。
pub(crate) fn is_valid_ymd(s: &str) -> bool {
    let trimmed = s.trim();
    if !trimmed.is_ascii() || trimmed.len() != 10 {
        return false;
    }
    let b = trimmed.as_bytes();
    if b[4] != b'-'
        || b[7] != b'-'
        || !b
            .iter()
            .enumerate()
            .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit())
    {
        return false;
    }
    let (Ok(y), Ok(m), Ok(d)) = (
        trimmed[0..4].parse::<u32>(),
        trimmed[5..7].parse::<u32>(),
        trimmed[8..10].parse::<u32>(),
    ) else {
        return false;
    };
    (1970..=2100).contains(&y) && (1..=12).contains(&m) && (1..=31).contains(&d)
}

/// 查找同一 `(tool, base_sid, part_num, space)` 已落盘的既往分片原文件与首创日期；
/// 命中时返回 `Some((file, date))` 以供跨天续写原地覆盖，避免生成重复日期副本。
pub(crate) fn find_existing_part_file(
    conn: &Connection,
    inbox: &Path,
    tool: &str,
    session_id: &str,
    space: &str,
) -> Option<(String, String)> {
    let (base_sid, part_num) = split_base_sid_and_part(session_id);
    if base_sid.is_empty() {
        return None;
    }
    let eff_space = if space.trim().is_empty() {
        "default"
    } else {
        space.trim()
    };
    let query_part = |q_base: &str, q_part: i64| -> Option<(String, String)> {
        if q_base.is_empty() {
            return None;
        }
        conn.query_row(
            "SELECT file, date FROM session_index_parts
             WHERE tool = ?1 AND base_sid = ?2 AND part_num = ?3 AND space = ?4
             ORDER BY mtime DESC, file DESC
             LIMIT 1",
            params![tool, q_base, q_part, eff_space],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok()
    };
    let row = query_part(&base_sid, part_num).or_else(|| {
        let fname_sid = crate::session_filename_sid(session_id);
        if fname_sid == session_id {
            return None;
        }
        let (alt_base, alt_part) = split_base_sid_and_part(&fname_sid);
        query_part(&alt_base, alt_part)
    });
    let (file, db_date) = row?;
    if !is_safe_inbox_filename(&file) || !inbox.join(&file).is_file() {
        return None;
    }
    let eff_date = if is_valid_ymd(&db_date) {
        db_date.trim().to_string()
    } else {
        infer_date_from_filename(&file)
    };
    Some((file, eff_date))
}

/// 写入单条分片索引并刷新对应逻辑会话聚合行（仅元数据）。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn upsert_session_part(
    conn: &Connection,
    part: &SessionPartUpsert<'_>,
) -> Result<String, String> {
    ensure_session_index_schema(conn)?;
    let (session_key, _) = upsert_part_row_tx(conn, part)?;
    Ok(session_key)
}

/// 写入单条分片索引并同步更新消息级 FTS5 全文索引（分片分词与标识符提取在开启写事务前完成）。
pub(crate) fn upsert_session_part_with_messages(
    conn: &mut Connection,
    part: &SessionPartUpsert<'_>,
    raw_messages: Option<&[Value]>,
) -> Result<String, String> {
    ensure_session_index_schema(conn)?;
    let prepared = raw_messages.map(prepare_raw_messages_for_index);
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    let (session_key, part_num) = upsert_part_row_tx(&tx, part)?;
    let mut touched_fts = false;
    if let Some(msgs) = &prepared {
        touched_fts = replace_file_messages_tx(
            &tx,
            &session_key,
            part.file,
            part_num,
            part.mtime as i64,
            msgs,
        )?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    if touched_fts {
        maybe_optimize_fts_merge(conn);
    }
    Ok(session_key)
}

/// 增量回填历史尚未进入 `session_messages` 的会话分片；文件读取与分词均在事务外完成。
pub(crate) fn backfill_session_messages_batch(
    conn: &mut Connection,
    inbox: &Path,
    batch_limit: usize,
) -> Result<usize, String> {
    ensure_session_index_schema(conn)?;
    let limit = batch_limit.clamp(1, 200) as i64;
    let mut pending: Vec<(String, String, i64, i64)> = Vec::new();
    {
        let mut st = conn
            .prepare(
                "SELECT sip.file, sip.session_key, sip.part_num, sip.mtime
                 FROM session_index_parts sip
                 WHERE sip.msg_count > 0
                   AND NOT EXISTS (SELECT 1 FROM session_messages sm WHERE sm.file = sip.file)
                 ORDER BY sip.mtime DESC
                 LIMIT ?1",
            )
            .map_err(|e| e.to_string())?;
        for r in st
            .query_map([limit], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })
            .map_err(|e| e.to_string())?
            .flatten()
        {
            pending.push(r);
        }
    }
    if pending.is_empty() {
        return Ok(0);
    }

    enum BackfillPrep {
        Messages {
            file: String,
            session_key: String,
            part_num: i64,
            mtime: i64,
            msgs: Vec<PreparedMessage>,
        },
        MarkEmpty {
            file: String,
            session_key: String,
        },
    }

    let mut preps: Vec<BackfillPrep> = Vec::with_capacity(pending.len());
    for (file, session_key, part_num, mtime) in pending {
        if file.is_empty() || file.contains("..") || file.contains('/') {
            preps.push(BackfillPrep::MarkEmpty { file, session_key });
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(inbox.join(&file)) else {
            preps.push(BackfillPrep::MarkEmpty { file, session_key });
            continue;
        };
        let (parsed, _) = crate::parse_session_messages(&raw);
        if parsed.is_empty() {
            preps.push(BackfillPrep::MarkEmpty { file, session_key });
            continue;
        }
        let msgs = prepare_messages_for_index(&parsed);
        preps.push(BackfillPrep::Messages {
            file,
            session_key,
            part_num,
            mtime,
            msgs,
        });
    }

    let mut indexed = 0usize;
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    for item in &preps {
        match item {
            BackfillPrep::MarkEmpty { file, session_key } => {
                let _ = tx.execute(
                    "UPDATE session_index_parts SET msg_count = 0 WHERE file = ?1",
                    [file],
                );
                let _ = refresh_session_aggregate(&tx, session_key);
            }
            BackfillPrep::Messages {
                file,
                session_key,
                part_num,
                mtime,
                msgs,
            } => {
                if replace_file_messages_tx(&tx, session_key, file, *part_num, *mtime, msgs)? {
                    indexed += 1;
                }
            }
        }
    }
    tx.commit().map_err(|e| e.to_string())?;
    for _ in 0..indexed {
        maybe_optimize_fts_merge(conn);
    }
    Ok(indexed)
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn infer_sid_from_md(meta: &HashMap<String, String>, tool: &str, file: &str) -> String {
    if let Some(raw_sid) = meta.get("session_id") {
        let trimmed = raw_sid.trim().trim_matches('"');
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Some(origin) = meta.get("origin") {
        let stripped = origin.trim().trim_matches('"');
        if let Some((_, rest)) = stripped.split_once(':') {
            let trimmed = rest.trim().trim_start_matches('/');
            let normalized = trimmed
                .strip_prefix("thread/")
                .unwrap_or(trimmed)
                .trim_start_matches('/');
            if !normalized.is_empty() {
                return normalized.to_string();
            }
        }
        if !stripped.is_empty() {
            return stripped.to_string();
        }
    }
    let stem = file.trim_end_matches(".md");
    let marker = format!("-session-{tool}-");
    if let Some((_, rest)) = stem.split_once(&marker) {
        if !rest.is_empty() {
            return rest.to_string();
        }
    }
    if let Some((_, rest)) = stem.split_once("-session-") {
        return rest.to_string();
    }
    stem.to_string()
}

fn infer_date_from_filename(file: &str) -> String {
    let bytes = file.as_bytes();
    if bytes.len() >= 10 && bytes[4] == b'-' && bytes[7] == b'-' {
        if let Some(d) = file.get(..10) {
            if d.bytes().enumerate().all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit()) {
                return d.to_string();
            }
        }
    }
    String::new()
}

/// 将 `corpus/inbox/*-session-*.md` 增量同步到 `session_index`：
/// `(mtime, size_bytes)` 未变的文件零读盘跳过，仅解析新增/变动文件，并清理已删文件残留。
pub(crate) fn sync_session_index_from_inbox(
    conn: &mut Connection,
    inbox: &Path,
    force: bool,
) -> Result<usize, String> {
    ensure_session_index_schema(conn)?;
    let existing_empty: bool = conn
        .query_row("SELECT 1 FROM session_index_parts LIMIT 1", [], |_| Ok(false))
        .unwrap_or(true);
    let dirty_healed: bool = conn
        .query_row(
            "SELECT 1 FROM session_index_meta WHERE key = 'dirty_heal_213' LIMIT 1",
            [],
            |_| Ok(true),
        )
        .unwrap_or(false);

    // 自愈旧脏行：仅在 force 或本库首次迁移时扫一次（随后置位 dirty_heal_213，避免冷却命中路径全表扫描）
    let mut stale_keys: Vec<String> = vec![];
    if !existing_empty && (force || !dirty_healed) {
        if let Ok(mut st) = conn.prepare(
            "SELECT DISTINCT session_key FROM session_index_parts
             WHERE base_sid LIKE '//%'
                OR (tool = 'nmem' AND msg_count = 0)
                OR title LIKE '<environment_context>%'
                OR title LIKE '<recommended_plugins>%'
                OR title LIKE 'This session is being continued%'",
        ) {
            for sk in st.query_map([], |r| r.get::<_, String>(0)).into_iter().flatten().flatten() {
                stale_keys.push(sk);
            }
        }
        if !stale_keys.is_empty() {
            let tx = conn.transaction().map_err(|e| e.to_string())?;
            for sk in &stale_keys {
                delete_session_key_messages_tx(&tx, sk)?;
                tx.execute("DELETE FROM session_index_parts WHERE session_key = ?", [sk])
                    .map_err(|e| e.to_string())?;
                tx.execute("DELETE FROM session_index WHERE session_key = ?", [sk])
                    .map_err(|e| e.to_string())?;
            }
            tx.commit().map_err(|e| e.to_string())?;
        }
        let _ = conn.execute(
            "INSERT OR REPLACE INTO session_index_meta (key, val) VALUES ('dirty_heal_213', '1')",
            [],
        );
    }

    let now = now_unix_secs();
    if !force && !existing_empty && stale_keys.is_empty() {
        let prev = LAST_INBOX_SYNC_SECS.load(Ordering::Relaxed);
        if now.saturating_sub(prev) < SYNC_COOLDOWN_SECS {
            return Ok(0);
        }
    }
    LAST_INBOX_SYNC_SECS.store(now, Ordering::Relaxed);

    let mut known: HashMap<String, (i64, i64, String)> = HashMap::new();
    {
        let mut st = conn
            .prepare("SELECT file, mtime, size_bytes, session_key FROM session_index_parts")
            .map_err(|e| e.to_string())?;
        for row in st
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })
            .map_err(|e| e.to_string())?
            .flatten()
        {
            known.insert(row.0, (row.1, row.2, row.3));
        }
    }

    let mut disk_files: HashSet<String> = HashSet::new();
    let mut to_upsert: Vec<(PartRow, Vec<PreparedMessage>)> = vec![];
    let mut affected_keys: HashSet<String> = HashSet::new();

    if let Ok(rd) = std::fs::read_dir(inbox) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if !name.contains("-session-") || !name.ends_with(".md") {
                continue;
            }
            let Ok(md) = e.metadata() else {
                continue;
            };
            let mtime = md
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let size_bytes = md.len() as i64;
            disk_files.insert(name.clone());

            if let Some((km, ks, _)) = known.get(&name) {
                if *km == mtime && *ks == size_bytes {
                    continue;
                }
            }

            let Ok(raw) = std::fs::read_to_string(e.path()) else {
                continue;
            };
            let (meta, _) = crate::parse_frontmatter(&raw);
            let tool = meta
                .get("source")
                .map(|s| s.trim_start_matches("session_").trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "custom".to_string());
            let space = meta
                .get("space")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "default".to_string());
            let date = meta
                .get("date")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| infer_date_from_filename(&name));

            let (msgs, parsed_summary) = crate::parse_session_messages(&raw);
            let summary = meta
                .get("summary")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .or(parsed_summary)
                .unwrap_or_default();

            let raw_sid = infer_sid_from_md(&meta, &tool, &name);
            let (base_sid, part_num) = split_base_sid_and_part(&raw_sid);
            let session_key = format!("{tool}:{base_sid}");
            let meta_title = meta
                .get("title")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(sanitize_session_title);
            let title = meta_title.unwrap_or_else(|| {
                pick_session_title(
                    msgs.iter().map(|m| (m.role.as_str(), m.text.as_str())),
                    &base_sid,
                )
            });
            if let Some((_, _, old_sk)) = known.get(&name) {
                if old_sk != &session_key {
                    affected_keys.insert(old_sk.clone());
                }
            }
            affected_keys.insert(session_key.clone());
            let prepared_msgs = prepare_messages_for_index(&msgs);
            to_upsert.push((
                PartRow {
                    file: name,
                    tool,
                    base_sid,
                    part_num,
                    space,
                    date,
                    title,
                    summary,
                    msg_count: msgs.len() as i64,
                    size_bytes,
                    mtime,
                },
                prepared_msgs,
            ));
        }
    }

    let mut to_delete: Vec<String> = vec![];
    for (file, (_, _, sk)) in &known {
        if !disk_files.contains(file) {
            to_delete.push(file.clone());
            affected_keys.insert(sk.clone());
        }
    }

    if to_upsert.is_empty() && to_delete.is_empty() {
        return Ok(0);
    }

    let updated = to_upsert.len();
    let mut fts_touches = 0usize;
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    for f in &to_delete {
        delete_file_messages_tx(&tx, f)?;
        tx.execute("DELETE FROM session_index_parts WHERE file = ?", [f])
            .map_err(|e| e.to_string())?;
        fts_touches += 1;
    }
    for (row, prepared_msgs) in &to_upsert {
        let sk = format!("{}:{}", row.tool, row.base_sid);
        insert_part_row_tx(
            &tx,
            &row.file,
            &sk,
            &row.tool,
            &row.base_sid,
            row.part_num,
            &row.space,
            &row.date,
            &row.title,
            &row.summary,
            row.msg_count,
            row.size_bytes,
            row.mtime,
        )?;
        if replace_file_messages_tx(&tx, &sk, &row.file, row.part_num, row.mtime, prepared_msgs)? {
            fts_touches += 1;
        }
    }
    for sk in &affected_keys {
        refresh_session_aggregate(&tx, sk)?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    for _ in 0..fts_touches {
        maybe_optimize_fts_merge(conn);
    }
    Ok(updated)
}

fn push_param(vals: &mut Vec<rusqlite::types::Value>, v: rusqlite::types::Value) -> String {
    vals.push(v);
    format!("?{}", vals.len())
}

fn query_sessions_list(
    conn: &Connection,
    allowed_spaces: Option<&[String]>,
    tool: Option<&str>,
    space: Option<&str>,
    q: Option<&str>,
    limit: usize,
    offset: usize,
    before_mtime: Option<i64>,
    before_key: Option<&str>,
) -> Result<Value, String> {
    let mut wheres: Vec<String> = vec![];
    let mut vals: Vec<rusqlite::types::Value> = vec![];

    if let Some(spaces) = allowed_spaces {
        if spaces.is_empty() {
            return Ok(json!({
                "total": 0,
                "tool_counts": {},
                "spaces": [],
                "items": [],
                "next_cursor": Value::Null,
            }));
        }
        let ph: Vec<String> = spaces
            .iter()
            .map(|s| push_param(&mut vals, rusqlite::types::Value::Text(s.clone())))
            .collect();
        wheres.push(format!("space IN ({})", ph.join(",")));
    }

    // 统计口径与授权空间同域（先取全工具计数、空间清单，不受单次 tool/q/游标筛选收窄）
    let scope_where = if wheres.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", wheres.join(" AND "))
    };
    let mut tool_counts: HashMap<String, i64> = HashMap::new();
    let mut all_total: i64 = 0;
    {
        let sql = format!("SELECT tool, COUNT(*) FROM session_index{scope_where} GROUP BY tool");
        let mut st = conn.prepare(&sql).map_err(|e| e.to_string())?;
        for r in st
            .query_map(rusqlite::params_from_iter(vals.iter()), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .map_err(|e| e.to_string())?
            .flatten()
        {
            all_total += r.1;
            tool_counts.insert(r.0, r.1);
        }
    }
    tool_counts.insert("all".to_string(), all_total);

    let mut spaces_list: Vec<String> = vec![];
    {
        let sql = format!("SELECT DISTINCT space FROM session_index{scope_where} ORDER BY space ASC");
        let mut st = conn.prepare(&sql).map_err(|e| e.to_string())?;
        for s in st
            .query_map(rusqlite::params_from_iter(vals.iter()), |row| {
                row.get::<_, String>(0)
            })
            .map_err(|e| e.to_string())?
            .flatten()
        {
            spaces_list.push(s);
        }
    }

    if let Some(t) = tool.map(str::trim).filter(|s| !s.is_empty() && *s != "all") {
        let p = push_param(&mut vals, rusqlite::types::Value::Text(t.to_string()));
        wheres.push(format!("tool = {p}"));
    }
    if let Some(sp) = space.map(str::trim).filter(|s| !s.is_empty() && *s != "all") {
        let p = push_param(&mut vals, rusqlite::types::Value::Text(sp.to_string()));
        wheres.push(format!("space = {p}"));
    }
    if let Some(kw) = q.map(str::trim).filter(|s| !s.is_empty()) {
        let pat = format!("%{kw}%");
        let p = push_param(&mut vals, rusqlite::types::Value::Text(pat));
        wheres.push(format!(
            "(title LIKE {p} OR base_sid LIKE {p} OR summary LIKE {p} OR latest_file LIKE {p})"
        ));
    }

    let full_where = if wheres.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", wheres.join(" AND "))
    };
    let filtered_total: i64 = {
        let sql = format!("SELECT COUNT(*) FROM session_index{full_where}");
        conn.query_row(&sql, rusqlite::params_from_iter(vals.iter()), |r| r.get(0))
            .unwrap_or(0)
    };

    let use_cursor = matches!(
        (before_mtime, before_key.map(str::trim).filter(|s| !s.is_empty())),
        (Some(_), Some(_))
    );
    if let (Some(bm), Some(bk)) = (before_mtime, before_key.map(str::trim).filter(|s| !s.is_empty())) {
        let pm1 = push_param(&mut vals, rusqlite::types::Value::Integer(bm));
        let pm2 = push_param(&mut vals, rusqlite::types::Value::Integer(bm));
        let pk = push_param(&mut vals, rusqlite::types::Value::Text(bk.to_string()));
        wheres.push(format!(
            "(latest_mtime < {pm1} OR (latest_mtime = {pm2} AND session_key < {pk}))"
        ));
    }

    let page_where = if wheres.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", wheres.join(" AND "))
    };
    let lim_plus_1 = limit.saturating_add(1);
    let p_lim = push_param(&mut vals, rusqlite::types::Value::Integer(lim_plus_1 as i64));
    let offset_clause = if use_cursor {
        String::new()
    } else {
        let p_off = push_param(&mut vals, rusqlite::types::Value::Integer(offset as i64));
        format!(" OFFSET {p_off}")
    };
    let sql = format!(
        "SELECT session_key, tool, base_sid, space, title, summary, msg_count, part_count,
                total_size, latest_date, latest_file, latest_mtime
         FROM session_index{page_where}
         ORDER BY latest_mtime DESC, session_key DESC
         LIMIT {p_lim}{offset_clause}"
    );
    let mut st = conn.prepare(&sql).map_err(|e| e.to_string())?;
    let mut page_rows: Vec<Value> = st
        .query_map(rusqlite::params_from_iter(vals.iter()), |r| {
            Ok(json!({
                "session_key": r.get::<_, String>(0)?,
                "tool": r.get::<_, String>(1)?,
                "base_sid": r.get::<_, String>(2)?,
                "space": r.get::<_, String>(3)?,
                "title": r.get::<_, String>(4)?,
                "summary": r.get::<_, String>(5)?,
                "msg_count": r.get::<_, i64>(6)?,
                "part_count": r.get::<_, i64>(7)?,
                "total_size": r.get::<_, i64>(8)?,
                "latest_date": r.get::<_, String>(9)?,
                "latest_file": r.get::<_, String>(10)?,
                "latest_mtime": r.get::<_, i64>(11)?,
            }))
        })
        .map_err(|e| e.to_string())?
        .flatten()
        .collect();

    let has_more = page_rows.len() > limit;
    if has_more {
        page_rows.truncate(limit);
    }
    let next_cursor = if has_more {
        page_rows.last().and_then(|last| {
            Some(json!({
                "before_mtime": last["latest_mtime"].as_i64()?,
                "before_key": last["session_key"].as_str()?,
            }))
        })
    } else {
        None
    };

    // 批量查回本页全部 session_key 的分片文件列表，零 N+1 查询
    if !page_rows.is_empty() {
        let keys: Vec<rusqlite::types::Value> = page_rows
            .iter()
            .filter_map(|r| r["session_key"].as_str().map(|s| rusqlite::types::Value::Text(s.to_string())))
            .collect();
        let ph: Vec<String> = (1..=keys.len()).map(|i| format!("?{i}")).collect();
        let parts_sql = format!(
            "SELECT session_key, file, part_num, msg_count, date
             FROM session_index_parts
             WHERE session_key IN ({})
             ORDER BY part_num ASC, date ASC, file ASC",
            ph.join(",")
        );
        let mut parts_map: HashMap<String, Vec<Value>> = HashMap::new();
        let mut pst = conn.prepare(&parts_sql).map_err(|e| e.to_string())?;
        for pr in pst
            .query_map(rusqlite::params_from_iter(keys.iter()), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    json!({
                        "file": r.get::<_, String>(1)?,
                        "part_num": r.get::<_, i64>(2)?,
                        "msg_count": r.get::<_, i64>(3)?,
                        "date": r.get::<_, String>(4)?,
                    }),
                ))
            })
            .map_err(|e| e.to_string())?
            .flatten()
        {
            parts_map.entry(pr.0).or_default().push(pr.1);
        }
        for row in &mut page_rows {
            if let Some(sk) = row["session_key"].as_str().map(str::to_string) {
                row["parts"] = Value::Array(parts_map.remove(&sk).unwrap_or_default());
            }
        }
    }

    Ok(json!({
        "total": filtered_total,
        "tool_counts": tool_counts,
        "spaces": spaces_list,
        "items": page_rows,
        "next_cursor": next_cursor,
    }))
}

struct SessionRow {
    session_key: String,
    tool: String,
    base_sid: String,
    space: String,
    title: String,
    summary: String,
    #[allow(dead_code)]
    msg_count: i64,
    part_count: i64,
    total_size: i64,
    latest_date: String,
    latest_file: String,
    latest_mtime: i64,
}

fn load_session_row(conn: &Connection, session_key: &str) -> Option<SessionRow> {
    conn.query_row(
        "SELECT session_key, tool, base_sid, space, title, summary, msg_count, part_count,
                total_size, latest_date, latest_file, latest_mtime
         FROM session_index WHERE session_key = ?",
        [session_key],
        |r| {
            Ok(SessionRow {
                session_key: r.get(0)?,
                tool: r.get(1)?,
                base_sid: r.get(2)?,
                space: r.get(3)?,
                title: r.get(4)?,
                summary: r.get(5)?,
                msg_count: r.get(6)?,
                part_count: r.get(7)?,
                total_size: r.get(8)?,
                latest_date: r.get(9)?,
                latest_file: r.get(10)?,
                latest_mtime: r.get(11)?,
            })
        },
    )
    .ok()
}

pub(crate) fn query_session_detail(
    conn: &Connection,
    inbox: &Path,
    key_or_file: &str,
    allowed_spaces: Option<&[String]>,
) -> Result<(u16, Value), String> {
    let Some(session_key) = resolve_session_key_on(conn, key_or_file) else {
        return Ok((404, json!({"error": "会话不存在"})));
    };
    let Some(row) = load_session_row(conn, &session_key) else {
        return Ok((404, json!({"error": "会话不存在"})));
    };

    if let Some(spaces) = allowed_spaces {
        if !spaces.iter().any(|s| s == &row.space) {
            return Ok((403, json!({"error": "无权访问该空间会话"})));
        }
    }

    let mut pst = conn
        .prepare(
            "SELECT file, part_num, date, mtime, size_bytes, msg_count
             FROM session_index_parts
             WHERE session_key = ?
             ORDER BY part_num ASC, mtime DESC, date DESC, file DESC",
        )
        .map_err(|e| e.to_string())?;
    let all_parts: Vec<(String, i64, String, i64, i64, i64)> = pst
        .query_map([&session_key], |r| {
            Ok((
                r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?,
            ))
        })
        .map_err(|e| e.to_string())?
        .flatten()
        .collect();

    // 同一 part_num 只展开最新一份（防止跨天重传时界面出现重复消息）
    let mut canonical_parts: Vec<(String, i64, String, i64, i64, i64)> = vec![];
    let mut seen_part_nums: HashSet<i64> = HashSet::new();
    for p in &all_parts {
        if seen_part_nums.insert(p.1) {
            canonical_parts.push(p.clone());
        }
    }

    let mut messages: Vec<Value> = vec![];
    let mut global_idx: usize = 0;
    for (file, part_num, _, _, _, _) in &canonical_parts {
        if !is_safe_inbox_filename(file) {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(inbox.join(file)) else {
            continue;
        };
        let (parsed, _) = crate::parse_session_messages(&raw);
        for (file_idx, m) in parsed.iter().enumerate() {
            messages.push(json!({
                "global_index": global_idx,
                "part_num": part_num,
                "file": file,
                "file_index": file_idx,
                "role": m.role,
                "chars": m.text.chars().count(),
                "hash": crate::message_distill_hash(file, file_idx, &m.text),
                "text": m.text,
            }));
            global_idx += 1;
        }
    }

    // 汇总全部分片（含历史天分片）关联的 chunks 与已提炼记忆
    let part_files: Vec<String> = all_parts.iter().map(|p| p.0.clone()).collect();
    let mut total_chunks: i64 = 0;
    let mut memories: Vec<Value> = vec![];
    let mut seen_mem_ids: HashSet<String> = HashSet::new();
    if !part_files.is_empty() {
        let ph: Vec<String> = (1..=part_files.len()).map(|i| format!("?{i}")).collect();
        let params_files: Vec<rusqlite::types::Value> = part_files
            .iter()
            .map(|f| rusqlite::types::Value::Text(f.clone()))
            .collect();
        let csql = format!("SELECT COUNT(*) FROM chunks WHERE file IN ({})", ph.join(","));
        total_chunks = conn
            .query_row(&csql, rusqlite::params_from_iter(params_files.iter()), |r| {
                r.get(0)
            })
            .unwrap_or(0);

        // 合并分片 source_ref 匹配为单次查询，消除 N+1 查库并按授权空间收窄
        let mut like_vals: Vec<rusqlite::types::Value> = Vec::new();
        let space_cond = sql_space_in_clause(allowed_spaces, &mut like_vals);
        let like_clauses: Vec<String> = part_files
            .iter()
            .map(|f| {
                let escaped = escape_like_literal(f);
                let p = push_param(
                    &mut like_vals,
                    rusqlite::types::Value::Text(format!("%corpus/inbox/{escaped}%")),
                );
                format!(r"source_ref LIKE {p} ESCAPE '\'")
            })
            .collect();
        let msql = format!(
            "SELECT id, title, type FROM memories
             WHERE status = 'active'{space_cond} AND ({})
             ORDER BY rowid DESC LIMIT 20",
            like_clauses.join(" OR ")
        );
        if let Ok(mut mst) = conn.prepare(&msql) {
            for r in mst
                .query_map(rusqlite::params_from_iter(like_vals.iter()), |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })
                .into_iter()
                .flatten()
                .flatten()
            {
                if seen_mem_ids.insert(r.0.clone()) {
                    memories.push(json!({"id": r.0, "title": r.1, "type": r.2}));
                }
            }
        }
    }

    let parts_json: Vec<Value> = canonical_parts
        .iter()
        .map(|p| {
            json!({
                "file": p.0,
                "part_num": p.1,
                "date": p.2,
                "mtime": p.3,
                "size": p.4,
                "msg_count": p.5,
            })
        })
        .collect();

    Ok((
        200,
        json!({
            "session_key": row.session_key,
            "tool": row.tool,
            "base_sid": row.base_sid,
            "space": row.space,
            "title": row.title,
            "summary": row.summary,
            "msg_count": messages.len(),
            "part_count": row.part_count,
            "total_size": row.total_size,
            "latest_date": row.latest_date,
            "latest_file": row.latest_file,
            "latest_mtime": row.latest_mtime,
            "chunks": total_chunks,
            "distilled": memories.len(),
            "memories": memories,
            "parts": parts_json,
            "messages": messages,
        }),
    ))
}

async fn spawn_kernel_db_task<F>(force_sync: bool, f: F) -> Response
where
    F: FnOnce(&mut Connection, &Path) -> Result<(u16, Value), String> + Send + 'static,
{
    let res = tokio::task::spawn_blocking(move || -> Result<(u16, Value), String> {
        let mut conn = Connection::open(crate::kernel_db()).map_err(|e| e.to_string())?;
        conn.execute_batch("PRAGMA busy_timeout=5000;")
            .map_err(|e| e.to_string())?;
        let inbox = crate::queue::corpus_inbox_dir();
        sync_session_index_from_inbox(&mut conn, &inbox, force_sync)?;
        f(&mut conn, &inbox)
    })
    .await;

    match res {
        Ok(Ok((200, v))) => Json(v).into_response(),
        Ok(Ok((400, v))) => (StatusCode::BAD_REQUEST, Json(v)).into_response(),
        Ok(Ok((403, v))) => (StatusCode::FORBIDDEN, Json(v)).into_response(),
        Ok(Ok((404, v))) => (StatusCode::NOT_FOUND, Json(v)).into_response(),
        Ok(Ok((_, v))) => (StatusCode::BAD_REQUEST, Json(v)).into_response(),
        Ok(Err(e)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": e})),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": e.to_string()})),
        )
            .into_response(),
    }
}

/// `GET /api/v2/sessions?tool=...&space=...&q=...&limit=40&before_mtime=...&before_key=...`
pub(crate) async fn sessions_v2_list_api(
    headers: HeaderMap,
    uri: Uri,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let allowed_spaces = crate::identity_principal_of(&headers, &uri).map(|p| p.spaces);
    let space_arg = q.get("space").cloned();
    if let (Some(allowed), Some(req_sp)) = (&allowed_spaces, &space_arg) {
        let req_sp = req_sp.trim();
        if !req_sp.is_empty() && req_sp != "all" && !allowed.iter().any(|s| s == req_sp) {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({"error": "无权访问该空间会话"})),
            )
                .into_response();
        }
    }
    let tool = q.get("tool").cloned();
    let keyword = q.get("q").cloned();
    let force_sync = q.get("sync").map(|s| s == "1").unwrap_or(false);
    let limit = q
        .get("limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(40)
        .clamp(1, 100);
    let offset = q
        .get("offset")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0)
        .clamp(0, 5000);
    let before_mtime = q.get("before_mtime").and_then(|v| v.parse::<i64>().ok());
    let before_key = q.get("before_key").filter(|s| !s.trim().is_empty()).cloned();

    spawn_kernel_db_task(force_sync, move |conn, _| {
        let v = query_sessions_list(
            conn,
            allowed_spaces.as_deref(),
            tool.as_deref(),
            space_arg.as_deref(),
            keyword.as_deref(),
            limit,
            offset,
            before_mtime,
            before_key.as_deref(),
        )?;
        Ok((200, v))
    })
    .await
}

fn validate_session_key(key: &str) -> bool {
    let trimmed = key.trim();
    !trimmed.is_empty() && trimmed.len() <= 512 && !trimmed.contains('\0')
}

async fn session_detail_response(headers: HeaderMap, uri: Uri, key: String) -> Response {
    if !validate_session_key(&key) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "非法会话标识"})),
        )
            .into_response();
    }
    let allowed_spaces = crate::identity_principal_of(&headers, &uri).map(|p| p.spaces);

    spawn_kernel_db_task(false, move |conn, inbox| {
        query_session_detail(conn, inbox, &key, allowed_spaces.as_deref())
    })
    .await
}

/// `GET /api/v2/sessions/{key}`
pub(crate) async fn session_v2_detail_api(
    headers: HeaderMap,
    uri: Uri,
    AxumPath(key): AxumPath<String>,
) -> Response {
    session_detail_response(headers, uri, key).await
}

/// `GET /api/v2/sessions/detail?key=...`（Query 传递 key，避免路径段中含 `%2F`/`%3A` 被反代拦截）
pub(crate) async fn session_v2_detail_query_api(
    headers: HeaderMap,
    uri: Uri,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let key = q.get("key").cloned().unwrap_or_default();
    session_detail_response(headers, uri, key).await
}

fn is_safe_inbox_filename(file: &str) -> bool {
    !file.is_empty()
        && !file.contains('\0')
        && !file.contains('/')
        && !file.contains('\\')
        && !file.contains("..")
        && file.ends_with(".md")
        && Path::new(file).components().count() == 1
}

fn escape_like_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn sql_space_in_clause(
    allowed_spaces: Option<&[String]>,
    params: &mut Vec<rusqlite::types::Value>,
) -> String {
    let Some(sps) = allowed_spaces else {
        return String::new();
    };
    if sps.is_empty() {
        return " AND 1 = 0".to_string();
    }
    let sph: Vec<String> = sps
        .iter()
        .map(|s| push_param(params, rusqlite::types::Value::Text(s.clone())))
        .collect();
    format!(" AND space_id IN ({})", sph.join(","))
}

fn resolve_session_key_on(conn: &Connection, key_or_file: &str) -> Option<String> {
    let trimmed = key_or_file.trim();
    if trimmed.is_empty() {
        return None;
    }
    if load_session_row(conn, trimmed).is_some() {
        return Some(trimmed.to_string());
    }
    conn.query_row(
        "SELECT session_key FROM session_index_parts WHERE file = ?1 LIMIT 1",
        [trimmed],
        |r| r.get::<_, String>(0),
    )
    .ok()
}

/// 导出/交接包脱敏：遮蔽 PEM 私钥、Authorization/Bearer/Basic 头、常见平台密钥、查询/KV 密码参数、家目录路径与内网 IP。
pub(crate) fn redact_session_text(input: &str) -> String {
    static RULES: OnceLock<Vec<(regex::Regex, &'static str)>> = OnceLock::new();
    let rules = RULES.get_or_init(|| {
        [
            (
                r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z0-9 ]*PRIVATE KEY-----",
                "[REDACTED_PRIVATE_KEY]",
            ),
            (
                r"(?i)(x-shutong-key|authorization)\s*[:=]\s*(?:(?:Bearer|Basic)\s+)?\S+",
                "$1: [REDACTED_SECRET]",
            ),
            (
                r"(?i)\bBearer\s+[A-Za-z0-9._~+/=-]{8,}",
                "Bearer [REDACTED_SECRET]",
            ),
            (
                r"(?i)\bBasic\s+[A-Za-z0-9+/=]{8,}",
                "Basic [REDACTED_SECRET]",
            ),
            (
                r"\b(?:sk-[A-Za-z0-9_-]{16,}|gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|(?:AKIA|ASIA)[A-Z0-9]{12,}|xox[baprs]-[A-Za-z0-9-]{12,}|AIza[A-Za-z0-9_-]{20,}|st_[A-Za-z0-9_-]{16,})\b",
                "[REDACTED_SECRET]",
            ),
            (
                r#"(?i)([?&]key=)[^\s&"'<>]+"#,
                "${1}[REDACTED]",
            ),
            (
                r#"(?i)(["']?(?:token|api_key|apikey|secret|password|access_token)["']?\s*[:=]\s*["']?)[^\s&"',}<>]+"#,
                "${1}[REDACTED]",
            ),
            (r"/(?:Users|home)/[A-Za-z0-9._-]+/", "~/"),
            (r"/(?:Users|home)/[A-Za-z0-9._-]+\b", "~"),
            (r"C:\\Users\\[^\\\s]+\\", "~\\"),
            (r"C:\\Users\\[^\\\s]+\b", "~"),
            (
                r"\b(?:10\.\d{1,3}\.\d{1,3}\.\d{1,3}|192\.168\.\d{1,3}\.\d{1,3}|172\.(?:1[6-9]|2\d|3[01])\.\d{1,3}\.\d{1,3})\b",
                "[REDACTED_IP]",
            ),
        ]
        .into_iter()
        .filter_map(|(pat, rep)| regex::Regex::new(pat).ok().map(|re| (re, rep)))
        .collect()
    });
    let mut out = input.to_string();
    for (re, rep) in rules {
        out = re.replace_all(&out, *rep).into_owned();
    }
    out
}

/// Symbolically offload bulky tool/build/JSON output (>1500 chars and >=25 lines or dense JSON/log)
/// into a compact diagnostic skeleton while keeping the verbatim turn intact in `session_messages`.
pub(crate) fn offload_bulky_tool_output(text: &str, msg_index: usize) -> Option<String> {
    offload_bulky_tool_output_with_budget(text, msg_index, 1150, false)
}

/// Budgeted variant of `offload_bulky_tool_output`.
/// When `strict_log_only` is true, bare `line_count >= 25` is not enough: the text must look
/// like a JSON dump, contain tool/compiler/traceback markers, or have >=50% log-structured lines
/// so normal prose documents are never shredded.
pub(crate) fn offload_bulky_tool_output_with_budget(
    text: &str,
    msg_index: usize,
    max_chars: usize,
    strict_log_only: bool,
) -> Option<String> {
    let char_count = text.chars().count();
    if char_count <= 1500 {
        return None;
    }
    let lines: Vec<&str> = text.lines().collect();
    let line_count = lines.len();
    let lower = text.to_ascii_lowercase();
    let trimmed_start = text.trim_start();
    let is_json_dump =
        (trimmed_start.starts_with('{') || trimmed_start.starts_with('[')) && line_count >= 10;
    let has_tool_marker = lower.contains("exit code")
        || lower.contains("traceback")
        || lower.contains("error[")
        || lower.contains("compiling ")
        || lower.contains("panicked at")
        || lower.contains("stack backtrace:")
        || (lower.contains("running ") && lower.contains("passed;"));

    let non_empty: Vec<(usize, &str)> = lines
        .iter()
        .enumerate()
        .map(|(i, l)| (i, l.trim_end()))
        .filter(|(_, l)| !l.trim().is_empty())
        .collect();
    if non_empty.is_empty() {
        return None;
    }

    let looks_like_tool_log = if strict_log_only {
        let log_like = non_empty
            .iter()
            .filter(|(_, l)| {
                let lt = l.trim_start();
                lt.starts_with('[')
                    || l.starts_with("   ")
                    || lt.starts_with("at ")
                    || lt.starts_with("Caused by:")
                    || lt.contains(" INFO ")
                    || lt.contains(" WARN ")
                    || lt.contains(" ERROR ")
                    || lt.contains(" DEBUG ")
                    || lt.contains(" | ")
            })
            .count();
        let log_line_ratio = non_empty.len() >= 15 && log_like * 2 >= non_empty.len();
        is_json_dump || has_tool_marker || log_line_ratio
    } else {
        line_count >= 25 || is_json_dump || has_tool_marker
    };
    if !looks_like_tool_log {
        return None;
    }

    let footer = format!(
        "[Tool output offloaded: {line_count} lines / {char_count} chars; verbatim preserved in session turn #{msg_index}]"
    );
    let body_budget = max_chars.saturating_sub(footer.chars().count() + 1);
    let (head_take, head_chars, diag_take, diag_chars, tail_take, tail_chars) = if max_chars < 1150 {
        (2usize, 90usize, 4usize, 100usize, 1usize, 90usize)
    } else {
        (3usize, 120usize, 6usize, 140usize, 2usize, 120usize)
    };
    let mut out: Vec<String> = Vec::new();
    let mut used_chars = 0usize;
    let mut push_budgeted = |line: String| -> bool {
        let len = line.chars().count();
        let extra = if out.is_empty() { len } else { len + 1 };
        if used_chars + extra > body_budget {
            return false;
        }
        used_chars += extra;
        out.push(line);
        true
    };

    let mut seen_idx = std::collections::HashSet::new();
    for &(i, l) in non_empty.iter().take(head_take) {
        if seen_idx.insert(i) {
            let line: String = l.chars().take(head_chars).collect();
            if !push_budgeted(line) {
                break;
            }
        }
    }

    const DIAG_KEYS: &[&str] = &[
        "error", "panic", "failed", "fatal", "exception", "exit code",
        "warn", "assert", "status:", "报错", "失败", "异常",
    ];
    let mut diag_lines: Vec<(usize, String)> = Vec::new();
    for &(i, l) in &non_empty {
        if seen_idx.contains(&i) {
            continue;
        }
        let ll = l.to_ascii_lowercase();
        if DIAG_KEYS.iter().any(|k| ll.contains(k) || l.contains(k)) {
            seen_idx.insert(i);
            diag_lines.push((i, l.chars().take(diag_chars).collect()));
            if diag_lines.len() >= diag_take {
                break;
            }
        }
    }
    if !diag_lines.is_empty() && push_budgeted("... [key diagnostic lines] ...".to_string()) {
        for (_, dl) in diag_lines {
            if !push_budgeted(dl) {
                break;
            }
        }
    }

    let tail_start = non_empty.len().saturating_sub(tail_take);
    if tail_start > head_take {
        let _ = push_budgeted("... [tail] ...".to_string());
    }
    for &(i, l) in &non_empty[tail_start..] {
        if seen_idx.insert(i) {
            let line: String = l.chars().take(tail_chars).collect();
            if !push_budgeted(line) {
                break;
            }
        }
    }

    out.push(footer);
    Some(out.join("\n"))
}

/// Offload bulky tool/build/JSON logs inside fenced code blocks, `## ` sections, or raw text
/// before background LLM extraction, leaving normal prose and on-disk verbatim files untouched.
pub(crate) fn offload_bulky_text_for_llm(text: &str, block_index: usize) -> String {
    offload_bulky_text_for_llm_budget(text, block_index, 1150)
}

/// Budget-parameterized variant of `offload_bulky_text_for_llm`.
pub(crate) fn offload_bulky_text_for_llm_budget(
    text: &str,
    block_index: usize,
    max_chars: usize,
) -> String {
    // Pass 1 (fence-first): compact bulky fenced blocks while keeping surrounding prose intact.
    let mut working = text.to_string();
    let mut any_fence_offloaded = false;
    if working.contains("```") {
        let mut out: Vec<String> = Vec::new();
        let mut in_fence = false;
        let mut open_line = String::new();
        let mut fence_lines: Vec<String> = Vec::new();
        let mut fence_idx = 0usize;
        for line in working.lines() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("```") {
                if !in_fence {
                    in_fence = true;
                    open_line = line.to_string();
                    fence_lines.clear();
                } else {
                    in_fence = false;
                    fence_idx += 1;
                    let inner = fence_lines.join("\n");
                    out.push(open_line.clone());
                    if let Some(compact) =
                        offload_bulky_tool_output_with_budget(&inner, fence_idx, max_chars, true)
                    {
                        any_fence_offloaded = true;
                        out.push(compact);
                    } else {
                        out.extend(fence_lines.drain(..));
                    }
                    out.push(line.to_string());
                    fence_lines.clear();
                }
            } else if in_fence {
                fence_lines.push(line.to_string());
            } else {
                out.push(line.to_string());
            }
        }
        if in_fence {
            out.push(open_line);
            out.extend(fence_lines);
        }
        if any_fence_offloaded {
            working = out.join("\n");
        }
    }

    // Pass 2 (`## ` sections outside fences): compact pure-log sections, never splitting inside fences.
    let mut section_starts: Vec<usize> = Vec::new();
    let mut in_fence = false;
    let mut offset = 0usize;
    for chunk in working.split_inclusive('\n') {
        let trimmed = chunk.trim_start();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
        } else if !in_fence && chunk.starts_with("## ") {
            section_starts.push(offset);
        }
        offset += chunk.len();
    }
    if !section_starts.is_empty() {
        let mut out = String::with_capacity(working.len());
        if section_starts[0] > 0 {
            out.push_str(&working[..section_starts[0]]);
        }
        let mut any_sec_offloaded = false;
        for (idx, &start) in section_starts.iter().enumerate() {
            let end = section_starts.get(idx + 1).copied().unwrap_or(working.len());
            let section = &working[start..end];
            if !section.contains("```") {
                if let Some(nl) = section.find('\n') {
                    let heading = &section[..nl];
                    let body = &section[nl + 1..];
                    if let Some(compact) =
                        offload_bulky_tool_output_with_budget(body, idx + 1, max_chars, true)
                    {
                        any_sec_offloaded = true;
                        out.push_str(heading);
                        out.push('\n');
                        out.push_str(&compact);
                        if end < working.len() {
                            out.push('\n');
                        }
                        continue;
                    }
                }
            }
            out.push_str(section);
        }
        if any_sec_offloaded {
            return out;
        }
        return working;
    }

    if any_fence_offloaded || working.contains("```") {
        return working;
    }

    offload_bulky_tool_output_with_budget(&working, block_index, max_chars, true)
        .unwrap_or(working)
}

/// Extract referenced file paths prioritizing the most recent turns.
/// Scans `texts[split..]` in reverse chronological order first, then backfills
/// from `texts[..split]` in reverse order if fewer than `limit` paths were found.
fn extract_recent_referenced_paths(texts: &[String], recent_window: usize, limit: usize) -> Vec<String> {
    static PATH_RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = PATH_RE.get_or_init(|| {
        regex::Regex::new(
            r"(?:~/|/)?(?:[A-Za-z0-9_.-]+/)+[A-Za-z0-9_.-]+\.[A-Za-z0-9]{1,8}|\b[A-Za-z0-9_.-]+\.(?:rs|ts|tsx|js|jsx|java|py|go|md|sql|json|toml|yml|yaml|sh)\b",
        )
        .expect("valid path regex")
    });
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let split = texts.len().saturating_sub(recent_window);
    for slice in [&texts[split..], &texts[..split]] {
        for src in slice.iter().rev() {
            for cap in re.find_iter(src) {
                let p = cap.as_str().trim_end_matches(['.', ',', ';', ':']).to_string();
                if seen.insert(p.clone()) {
                    out.push(p);
                    if out.len() >= limit {
                        return out;
                    }
                }
            }
        }
    }
    out
}

/// Detect pure assistant polling/waiting heartbeat messages that carry no milestone or error.
fn is_polling_heartbeat_turn(role: &str, text: &str) -> bool {
    if role != "assistant" {
        return false;
    }
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 160 || trimmed.contains("```") || trimmed.lines().count() > 2 {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    const SUBSTANTIVE_ZH: &[&str] = &[
        "已完成", "已通过", "已发布", "已升级", "已触发", "已成功", "已上传", "已合并",
        "修复", "结论", "失败", "报错", "错误", "异常",
    ];
    const SUBSTANTIVE_EN: &[&str] = &[
        "completed", "succeeded", "passed", "published", "merged", "failed", "error", "exception",
    ];
    if SUBSTANTIVE_ZH.iter().any(|k| trimmed.contains(k))
        || SUBSTANTIVE_EN.iter().any(|k| lower.contains(k))
    {
        return false;
    }
    const WAITING_ZH: &[&str] = &[
        "仍在等待", "正在等待", "继续等待", "等待构建", "等待编译",
        "等待部署", "等待发布", "等待流水线", "等待任务",
        "仍在编译", "仍在运行", "仍在构建", "仍在排队",
        "秒后复查", "分钟后复查", "定时任务唤醒", "轮询",
    ];
    const WAITING_EN: &[&str] = &[
        "waiting for", "still running", "still building", "still compiling",
        "still queued", "checking again", "re-check in", "polling",
    ];
    let wait_with_task_zh = trimmed.contains("等待")
        && ["完成", "构建", "编译", "运行", "排队", "唤醒", "复查"]
            .iter()
            .any(|c| trimmed.contains(c));
    wait_with_task_zh
        || WAITING_ZH.iter().any(|k| trimmed.contains(k))
        || WAITING_EN.iter().any(|k| lower.contains(k))
}

/// Select the starting turn index for handoff so polling heartbeats do not crowd out `keep_turns` substantive turns.
fn select_handoff_start_index(msgs: &[Value], clean_texts: &[String], keep_turns: usize) -> usize {
    if keep_turns == 0 {
        return msgs.len();
    }
    let max_lookback = keep_turns.saturating_mul(4).max(keep_turns);
    let floor = msgs.len().saturating_sub(max_lookback);
    let mut substantive = 0usize;
    let mut start = msgs.len();
    for idx in (floor..msgs.len()).rev() {
        start = idx;
        let role = msgs[idx]["role"].as_str().unwrap_or("user");
        if !is_polling_heartbeat_turn(role, &clean_texts[idx]) {
            substantive += 1;
            if substantive >= keep_turns {
                break;
            }
        }
    }
    start
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExportFormat {
    Md,
    Json,
    Handoff,
}

impl ExportFormat {
    fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "handoff" => Ok(Self::Handoff),
            "md" => Ok(Self::Md),
            "json" => Ok(Self::Json),
            other => Err(format!("不支持的导出格式: {other}（仅支持 md / json / handoff）")),
        }
    }
}

struct ExportOptions {
    format: String,
    redact: bool,
    recent: usize,
}

fn parse_export_opts(q: &HashMap<String, String>) -> ExportOptions {
    ExportOptions {
        format: q
            .get("format")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "handoff".to_string()),
        redact: matches!(
            q.get("redact").map(|s| s.trim()),
            Some("1" | "true" | "TRUE")
        ),
        recent: q
            .get("recent")
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(12)
            .clamp(1, 40),
    }
}

/// 将 `query_session_detail` 产物构建为结构化导出（`md` / `json`）或轻量跨端交接包（`handoff`）。
pub(crate) fn build_session_export(
    detail: &Value,
    format: &str,
    redact: bool,
    recent_turns: usize,
) -> Result<Value, String> {
    let parsed_fmt = ExportFormat::parse(format)?;
    let keep_turns = recent_turns.clamp(1, 40);
    let maybe_redact = |s: &str| -> String {
        if redact {
            redact_session_text(s)
        } else {
            s.to_string()
        }
    };

    let session_key = detail["session_key"].as_str().unwrap_or("");
    let tool = detail["tool"].as_str().unwrap_or("");
    let base_sid = detail["base_sid"].as_str().unwrap_or("session");
    let space = detail["space"].as_str().unwrap_or("default");
    let latest_date = detail["latest_date"].as_str().unwrap_or("");
    let title = maybe_redact(detail["title"].as_str().unwrap_or(base_sid));
    let summary = maybe_redact(detail["summary"].as_str().unwrap_or(""));
    let msg_count = detail["msg_count"].as_u64().unwrap_or(0);
    let part_count = detail["part_count"].as_u64().unwrap_or(1);

    let msgs = detail["messages"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let memories = detail["memories"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let clean_texts: Vec<String> = msgs
        .iter()
        .map(|m| maybe_redact(m["text"].as_str().unwrap_or("")))
        .collect();
    let safe_sid: String = base_sid
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') { c } else { '_' })
        .collect();
    let safe_sid = if safe_sid.is_empty() { "session".to_string() } else { safe_sid };

    match parsed_fmt {
        ExportFormat::Json => {
            let exported_msgs: Vec<Value> = msgs
                .iter()
                .zip(clean_texts.iter())
                .map(|(m, text)| {
                    json!({
                        "global_index": m["global_index"],
                        "part_num": m["part_num"],
                        "role": m["role"],
                        "text": text,
                    })
                })
                .collect();
            let exported_mems: Vec<Value> = memories
                .iter()
                .map(|mm| {
                    json!({
                        "id": mm["id"],
                        "type": mm["type"],
                        "title": maybe_redact(mm["title"].as_str().unwrap_or("")),
                    })
                })
                .collect();
            let data = json!({
                "session_key": session_key,
                "tool": tool,
                "base_sid": base_sid,
                "space": space,
                "title": title,
                "summary": summary,
                "latest_date": latest_date,
                "msg_count": msg_count,
                "part_count": part_count,
                "redacted": redact,
                "memories": exported_mems,
                "messages": exported_msgs,
            });
            let content = serde_json::to_string_pretty(&data).map_err(|e| e.to_string())?;
            Ok(json!({
                "ok": true,
                "session_key": session_key,
                "format": "json",
                "redacted": redact,
                "filename": format!("{safe_sid}.json"),
                "content_type": "application/json; charset=utf-8",
                "content": content,
                "data": data,
            }))
        }
        ExportFormat::Md => {
            let mut lines = vec![
                format!("# {title}"),
                String::new(),
                format!("- 会话键: `{session_key}`"),
                format!("- 来源工具: {tool}"),
                format!("- 空间: {space}"),
                format!("- 日期: {latest_date}"),
                format!("- 消息数: {msg_count}（{part_count} 段合并）"),
                String::new(),
            ];
            if !summary.is_empty() {
                lines.push(format!("> AI 摘要：{summary}"));
                lines.push(String::new());
            }
            for (idx, (m, text)) in msgs.iter().zip(clean_texts.iter()).enumerate() {
                let role = m["role"].as_str().unwrap_or("user");
                let tag = if role == "user" { "👤 用户" } else { "🤖 助手" };
                lines.push(format!("## #{} {tag}\n\n{text}\n", idx + 1));
            }
            Ok(json!({
                "ok": true,
                "session_key": session_key,
                "format": "md",
                "redacted": redact,
                "filename": format!("{safe_sid}.md"),
                "content_type": "text/markdown; charset=utf-8",
                "content": lines.join("\n"),
            }))
        }
        ExportFormat::Handoff => {
            // handoff：轻量跨端/跨工具交接上下文（摘要 + 已提炼 L1 记忆 + 涉及路径 + 初始诉求 + 最近 N 轮）
            let mut lines = vec![
                format!("# 会话交接上下文：{title}"),
                String::new(),
                format!("- 归档来源: Shutong（书童） | 原宿主: `{tool}` | 会话键: `{session_key}` | 空间: `{space}` | 最近日期: {latest_date} | 总消息数: {msg_count}"),
                String::new(),
            ];
            if !summary.is_empty() {
                lines.push("## 摘要".to_string());
                lines.push(summary);
                lines.push(String::new());
            }
            if !memories.is_empty() {
                lines.push("## 已提炼记忆结论".to_string());
                for mm in memories.iter().take(12) {
                    let mt = mm["type"].as_str().unwrap_or("note");
                    let mtitle = maybe_redact(mm["title"].as_str().unwrap_or(""));
                    lines.push(format!("- [{mt}] {mtitle}"));
                }
                lines.push(String::new());
            }
            let paths = extract_recent_referenced_paths(&clean_texts, keep_turns.max(40), 20);
            if !paths.is_empty() {
                lines.push("## 涉及文件与路径".to_string());
                lines.push(paths.into_iter().map(|p| format!("`{p}`")).collect::<Vec<_>>().join(" · "));
                lines.push(String::new());
            }
            let start_idx = select_handoff_start_index(msgs, &clean_texts, keep_turns);
            if let Some((first_idx, first_text)) = msgs
                .iter()
                .zip(clean_texts.iter())
                .enumerate()
                .find(|(_, (m, _))| m["role"].as_str() == Some("user"))
                .map(|(i, (_, t))| (i, t))
            {
                if first_idx < start_idx {
                    let clipped: String = first_text.chars().take(600).collect();
                    if !clipped.is_empty() {
                        lines.push("## 初始诉求".to_string());
                        lines.push(clipped);
                        lines.push(String::new());
                    }
                }
            }
            // Render tail turns while folding consecutive (>=2) assistant polling heartbeats.
            let mut turn_blocks: Vec<String> = Vec::new();
            let mut substantive_shown = 0usize;
            let mut folded_count = 0usize;
            let mut idx = start_idx;
            while idx < msgs.len() {
                let role = msgs[idx]["role"].as_str().unwrap_or("user");
                if is_polling_heartbeat_turn(role, &clean_texts[idx]) {
                    let run_start = idx;
                    while idx < msgs.len()
                        && is_polling_heartbeat_turn(
                            msgs[idx]["role"].as_str().unwrap_or("user"),
                            &clean_texts[idx],
                        )
                    {
                        idx += 1;
                    }
                    let run_len = idx - run_start;
                    if run_len >= 2 {
                        folded_count += run_len;
                        turn_blocks.push(format!(
                            "> ⏳ 已折叠 #{}–#{}（{} 条等待/轮询状态消息）\n",
                            run_start + 1,
                            idx,
                            run_len
                        ));
                        continue;
                    }
                    idx = run_start;
                }
                let tag = if role == "user" { "用户" } else { "助手" };
                let body_raw = &clean_texts[idx];
                let offloaded = offload_bulky_tool_output(body_raw, idx + 1);
                let body_view = offloaded.as_deref().unwrap_or(body_raw);
                let mut clipped: String = body_view.chars().take(1200).collect();
                if body_view.chars().count() > 1200 {
                    clipped.push('…');
                }
                substantive_shown += 1;
                turn_blocks.push(format!("### #{} [{tag}]\n{clipped}\n", idx + 1));
                idx += 1;
            }
            if folded_count > 0 {
                lines.push(format!(
                    "## 最近 {} 轮有效对话（已折叠 {} 条轮询状态）",
                    substantive_shown, folded_count
                ));
            } else {
                lines.push(format!("## 最近 {} 轮对话", msgs.len().saturating_sub(start_idx)));
            }
            lines.extend(turn_blocks);
            lines.push(format!(
                "> 以上上下文由 Shutong（书童）归档导出，请直接基于此接手后续工作，无需在本地查找原 `{tool}` 会话文件；若需补充更早轮次或关联记忆，可回查书童（`st-cli sessions export \"{session_key}\" --format md` 或 MCP `search_sessions` / `search_work_memory`）。"
            ));
            Ok(json!({
                "ok": true,
                "session_key": session_key,
                "format": "handoff",
                "redacted": redact,
                "filename": format!("{safe_sid}-handoff.md"),
                "content_type": "text/markdown; charset=utf-8",
                "content": lines.join("\n"),
            }))
        }
    }
}

async fn export_response(
    allowed_spaces: Option<Vec<String>>,
    key: String,
    opts: ExportOptions,
) -> Response {
    if !validate_session_key(&key) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "非法会话标识"}))).into_response();
    }
    spawn_kernel_db_task(false, move |conn, inbox| {
        let (st, val) = query_session_detail(conn, inbox, &key, allowed_spaces.as_deref())?;
        if st != 200 {
            return Ok((st, val));
        }
        match build_session_export(&val, &opts.format, opts.redact, opts.recent) {
            Ok(out) => Ok((200, out)),
            Err(e) => Ok((400, json!({"error": e}))),
        }
    })
    .await
}

/// `GET /api/v2/sessions/export?key=...&format=handoff|md|json&redact=0|1&recent=12`
pub(crate) async fn session_v2_export_api(
    headers: HeaderMap,
    uri: Uri,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let allowed_spaces = match resolve_session_read_spaces(
        &headers,
        &uri,
        q.get("space").map(String::as_str),
        q.get("scope_spaces").map(String::as_str),
    ) {
        Ok(sp) => sp,
        Err((status, val)) => return (status, Json(val)).into_response(),
    };
    let key = q.get("key").cloned().unwrap_or_default();
    let opts = parse_export_opts(&q);
    export_response(allowed_spaces, key, opts).await
}

fn sqlite_table_exists(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1 LIMIT 1",
        [table],
        |_| Ok(true),
    )
    .unwrap_or(false)
}

/// 会话重命名（写入 `session_meta_overrides` 持久化，增量同步不覆盖；传空串恢复自动标题）。
pub(crate) fn rename_session_on(
    conn: &mut Connection,
    key_or_file: &str,
    raw_title: &str,
) -> Result<(u16, Value), String> {
    ensure_session_index_schema(conn)?;
    let trimmed_key = key_or_file.trim();
    if !validate_session_key(trimmed_key) {
        return Ok((400, json!({"error": "非法会话标识"})));
    }
    let clean_title: String = raw_title
        .chars()
        .map(|c| if matches!(c, '\r' | '\n' | '\t') { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_string();
    if clean_title.chars().count() > 200 {
        return Ok((400, json!({"error": "会话标题不能超过 200 字"})));
    }

    let Some(resolved_key) = resolve_session_key_on(conn, trimmed_key) else {
        return Ok((404, json!({"error": "会话不存在"})));
    };

    let tx = conn.transaction().map_err(|e| e.to_string())?;
    if clean_title.is_empty() {
        tx.execute(
            "DELETE FROM session_meta_overrides WHERE session_key = ?1",
            [&resolved_key],
        )
        .map_err(|e| format!("清除自定义标题失败: {e}"))?;
        refresh_session_aggregate(&tx, &resolved_key)?;
    } else {
        tx.execute(
            "INSERT OR REPLACE INTO session_meta_overrides (session_key, custom_title, updated_at)
             VALUES (?1, ?2, datetime('now'))",
            params![&resolved_key, &clean_title],
        )
        .map_err(|e| format!("写入自定义标题失败: {e}"))?;
        tx.execute(
            "UPDATE session_index SET title = ?1, updated_at = datetime('now') WHERE session_key = ?2",
            params![&clean_title, &resolved_key],
        )
        .map_err(|e| format!("更新会话标题失败: {e}"))?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    LAST_INBOX_SYNC_SECS.store(0, Ordering::Relaxed);
    let eff_title = load_session_row(conn, &resolved_key)
        .map(|r| r.title)
        .unwrap_or(clean_title);
    Ok((
        200,
        json!({
            "ok": true,
            "session_key": resolved_key,
            "title": eff_title,
        }),
    ))
}

/// 删除整条会话（清理索引/FTS5/chunks/账本及 inbox `.md` 文件，绝不删除已提炼的 `memories`）。
/// 先将盘上 `.md` 暂移为 `.deleting`（不以 `.md` 结尾，阻止并发同步重建），事务提交后再物理摘除；失败时回滚文件名。
pub(crate) fn delete_session_on(
    conn: &mut Connection,
    inbox: &Path,
    key_or_file: &str,
) -> Result<(u16, Value), String> {
    ensure_session_index_schema(conn)?;
    let trimmed_key = key_or_file.trim();
    if !validate_session_key(trimmed_key) {
        return Ok((400, json!({"error": "非法会话标识"})));
    }
    let Some(resolved_key) = resolve_session_key_on(conn, trimmed_key) else {
        return Ok((404, json!({"error": "会话不存在"})));
    };

    let mut files: Vec<String> = {
        let mut st = conn
            .prepare("SELECT file FROM session_index_parts WHERE session_key = ?1")
            .map_err(|e| e.to_string())?;
        let rows: Vec<String> = st
            .query_map([&resolved_key], |r| r.get::<_, String>(0))
            .map_err(|e| e.to_string())?
            .flatten()
            .collect();
        rows
    };
    if let Some(row) = load_session_row(conn, &resolved_key) {
        if !row.latest_file.is_empty() && !files.contains(&row.latest_file) {
            files.push(row.latest_file);
        }
    }
    for f in &files {
        if !is_safe_inbox_filename(f) {
            return Ok((400, json!({"error": format!("会话包含非法分片文件名，拒绝删除: {f}")})));
        }
    }

    // 预暂移盘上原文件，防止 commit 后 unlink 失败导致静默复活
    let mut staged_files: Vec<(std::path::PathBuf, std::path::PathBuf)> = Vec::new();
    for f in &files {
        let orig = inbox.join(f);
        if orig.is_file() {
            let tmp = inbox.join(format!(".{f}.deleting"));
            if let Err(e) = std::fs::rename(&orig, &tmp) {
                for (o, t) in &staged_files {
                    let _ = std::fs::rename(t, o);
                }
                return Err(format!("暂移会话文件失败（已中止删除）: {f}: {e}"));
            }
            staged_files.push((orig, tmp));
        }
    }
    let restore_staged = |staged: &[(std::path::PathBuf, std::path::PathBuf)]| {
        for (o, t) in staged {
            let _ = std::fs::rename(t, o);
        }
    };

    let has_chunks = sqlite_table_exists(conn, "chunks");
    let has_import_ledger = sqlite_table_exists(conn, "session_import_ledger");
    let has_ingest_ledger = sqlite_table_exists(conn, "ingest_ledger");
    let tx = match conn.transaction() {
        Ok(t) => t,
        Err(e) => {
            restore_staged(&staged_files);
            return Err(e.to_string());
        }
    };
    if let Err(e) = delete_session_key_messages_tx(&tx, &resolved_key) {
        drop(tx);
        restore_staged(&staged_files);
        return Err(e);
    }

    let mut chunks_removed = 0usize;
    let esc_key = escape_like_literal(&resolved_key);
    let key_colon_pat = format!("{esc_key}:%");
    let key_part_pat = format!("{esc_key}-p%:%");
    if has_import_ledger {
        if let Err(e) = tx.execute(
            r"DELETE FROM session_import_ledger
              WHERE session_key = ?1
                 OR session_key LIKE ?2 ESCAPE '\'
                 OR session_key LIKE ?3 ESCAPE '\'",
            params![&resolved_key, &key_colon_pat, &key_part_pat],
        ) {
            drop(tx);
            restore_staged(&staged_files);
            return Err(format!("清理会话导入账本失败: {e}"));
        }
    }
    if !files.is_empty() {
        for chunk in files.chunks(80) {
            let ph: Vec<String> = (1..=chunk.len()).map(|i| format!("?{i}")).collect();
            let in_expr = ph.join(",");
            let fparams: Vec<rusqlite::types::Value> = chunk
                .iter()
                .map(|f| rusqlite::types::Value::Text(f.clone()))
                .collect();
            if has_chunks {
                let csql = format!("DELETE FROM chunks WHERE file IN ({in_expr})");
                match tx.execute(&csql, rusqlite::params_from_iter(fparams.iter())) {
                    Ok(n) => chunks_removed += n,
                    Err(e) => {
                        drop(tx);
                        restore_staged(&staged_files);
                        return Err(format!("清理会话 chunks 失败: {e}"));
                    }
                }
            }
            if has_import_ledger {
                let lsql = format!("DELETE FROM session_import_ledger WHERE file IN ({in_expr})");
                if let Err(e) = tx.execute(&lsql, rusqlite::params_from_iter(fparams.iter())) {
                    drop(tx);
                    restore_staged(&staged_files);
                    return Err(format!("清理会话导入账本失败: {e}"));
                }
            }
            if has_ingest_ledger {
                let isql = format!("DELETE FROM ingest_ledger WHERE file IN ({in_expr})");
                if let Err(e) = tx.execute(&isql, rusqlite::params_from_iter(fparams.iter())) {
                    drop(tx);
                    restore_staged(&staged_files);
                    return Err(format!("清理 ingest_ledger 失败: {e}"));
                }
            }
        }
    }
    for sql in [
        "DELETE FROM session_index_parts WHERE session_key = ?1",
        "DELETE FROM session_index WHERE session_key = ?1",
        "DELETE FROM session_meta_overrides WHERE session_key = ?1",
    ] {
        if let Err(e) = tx.execute(sql, [&resolved_key]) {
            drop(tx);
            restore_staged(&staged_files);
            return Err(e.to_string());
        }
    }
    if let Err(e) = tx.commit() {
        restore_staged(&staged_files);
        return Err(e.to_string());
    }

    let mut files_removed = 0usize;
    for (_, tmp) in &staged_files {
        if !tmp.exists() || std::fs::remove_file(tmp).is_ok() {
            files_removed += 1;
        }
    }
    if chunks_removed > 0 {
        crate::resident_flat::resident_mark_reload();
    }
    LAST_INBOX_SYNC_SECS.store(0, Ordering::Relaxed);
    Ok((
        200,
        json!({
            "ok": true,
            "session_key": resolved_key,
            "files_removed": files_removed,
            "chunks_removed": chunks_removed,
        }),
    ))
}

/// `POST /api/v2/sessions/rename` `{ "key": "...", "title": "..." }`
pub(crate) async fn session_v2_rename_api(
    headers: HeaderMap,
    uri: Uri,
    Json(body): Json<Value>,
) -> Response {
    if crate::identity_principal_of(&headers, &uri).is_some() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"ok": false, "error": "重命名会话需本机或管理员身份"})),
        )
            .into_response();
    }
    let key = body["key"].as_str().unwrap_or("").to_string();
    let Some(title) = body.get("title").and_then(|v| v.as_str()).map(str::to_string) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "缺少字符串参数 title（传空串恢复自动标题）"})),
        )
            .into_response();
    };
    spawn_kernel_db_task(false, move |conn, _inbox| {
        let out = rename_session_on(conn, &key, &title)?;
        if out.0 == 200 {
            crate::audit("sessions.rename", &key, &out.1.to_string());
        }
        Ok(out)
    })
    .await
}

/// `POST /api/v2/sessions/delete` `{ "key": "...", "confirm": true }`
pub(crate) async fn session_v2_delete_api(
    headers: HeaderMap,
    uri: Uri,
    Json(body): Json<Value>,
) -> Response {
    if crate::identity_principal_of(&headers, &uri).is_some() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"ok": false, "error": "删除会话需本机或管理员身份"})),
        )
            .into_response();
    }
    if body["confirm"].as_bool() != Some(true) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "删除会话需传 confirm=true 明确确认"})),
        )
            .into_response();
    }
    let key = body["key"].as_str().unwrap_or("").to_string();
    spawn_kernel_db_task(false, move |conn, inbox| {
        let out = delete_session_on(conn, inbox, &key)?;
        if out.0 == 200 {
            crate::audit("sessions.delete", &key, &out.1.to_string());
        }
        Ok(out)
    })
    .await
}

fn is_hashed_fragment_sid(base_sid: &str) -> Option<&str> {
    let (prefix, suf) = base_sid.rsplit_once('-')?;
    if !prefix.is_empty()
        && (suf.len() == 8 || suf.len() == 16)
        && suf.bytes().all(|b| b.is_ascii_hexdigit())
    {
        Some(prefix)
    } else {
        None
    }
}

fn recompute_clean_title_for_session(
    conn: &Connection,
    inbox: &Path,
    session_key: &str,
    base_sid: &str,
) -> Option<String> {
    let mut user_texts: Vec<String> = Vec::new();
    if let Ok(mut st) = conn.prepare(
        "SELECT text FROM session_messages
         WHERE session_key = ?1 AND role = 'user'
         ORDER BY part_num ASC, file_index ASC
         LIMIT 24",
    ) {
        if let Ok(it) = st.query_map([session_key], |r| r.get::<_, String>(0)) {
            user_texts.extend(it.flatten());
        }
    }
    if !user_texts.is_empty() {
        let t = pick_session_title(
            user_texts.iter().map(|s| ("user", s.as_str())),
            base_sid,
        );
        if !t.is_empty() && !is_boilerplate_title(&t, base_sid) {
            return Some(t);
        }
    }
    let part1_file: Option<String> = conn
        .query_row(
            "SELECT file FROM session_index_parts
             WHERE session_key = ?1
             ORDER BY part_num ASC, mtime DESC
             LIMIT 1",
            [session_key],
            |r| r.get(0),
        )
        .ok();
    if let Some(f) = part1_file {
        if is_safe_inbox_filename(&f) {
            if let Ok(raw) = std::fs::read_to_string(inbox.join(&f)) {
                let (msgs, _) = crate::parse_session_messages(&raw);
                let t = pick_session_title(
                    msgs.iter().map(|m| (m.role.as_str(), m.text.as_str())),
                    base_sid,
                );
                if !t.is_empty() && !is_boilerplate_title(&t, base_sid) {
                    return Some(t);
                }
            }
        }
    }
    None
}

/// 批量治理会话标题与清理噪声/分裂幽灵分片（支持 `dry_run` 预览，跳过已有 `custom_title` 的手改会话）。
pub(crate) fn sync_session_meta_on(
    conn: &mut Connection,
    inbox: &Path,
    body: &Value,
) -> Result<(u16, Value), String> {
    ensure_session_index_schema(conn)?;
    let dry_run = body.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(true);
    let cleanup_noise = body.get("cleanup_noise").and_then(|v| v.as_bool()).unwrap_or(true);
    let cleanup_ghosts = body.get("cleanup_ghosts").and_then(|v| v.as_bool()).unwrap_or(true);
    let retitle_dirty = body.get("retitle_dirty").and_then(|v| v.as_bool()).unwrap_or(true);

    struct IndexSnap {
        session_key: String,
        tool: String,
        base_sid: String,
        title: String,
        part_rows: i64,
    }
    let snaps: Vec<IndexSnap> = {
        let mut st = conn
            .prepare(
                "SELECT si.session_key, si.tool, si.base_sid, si.title,
                        (SELECT COUNT(*) FROM session_index_parts sp WHERE sp.session_key = si.session_key)
                 FROM session_index si",
            )
            .map_err(|e| format!("读取会话快照失败: {e}"))?;
        let rows = st
            .query_map([], |r| {
                Ok(IndexSnap {
                    session_key: r.get(0)?,
                    tool: r.get(1)?,
                    base_sid: r.get(2)?,
                    title: r.get(3)?,
                    part_rows: r.get(4)?,
                })
            })
            .map_err(|e| format!("查询会话快照失败: {e}"))?
            .flatten()
            .collect();
        rows
    };

    let existing_keys: HashSet<String> = snaps.iter().map(|s| s.session_key.clone()).collect();
    let custom_keys: HashSet<String> = {
        let mut st = conn
            .prepare("SELECT session_key FROM session_meta_overrides WHERE TRIM(custom_title) != ''")
            .map_err(|e| e.to_string())?;
        let out: HashSet<String> = st
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| e.to_string())?
            .flatten()
            .collect();
        out
    };

    // 非哈希前缀集合：仅当同 tool 下存在真实非哈希长 sid（前 12 字匹配）时，才判定 hashed row 为分裂残片
    let mut canonical_prefixes: HashSet<(String, String)> = HashSet::new();
    for s in &snaps {
        if is_hashed_fragment_sid(&s.base_sid).is_none() && s.base_sid.chars().count() > 12 {
            let p12: String = s.base_sid.chars().take(12).collect();
            canonical_prefixes.insert((s.tool.clone(), p12));
        }
    }

    let mut delete_noise_keys: Vec<String> = Vec::new();
    let mut delete_ghost_keys: Vec<String> = Vec::new();
    let mut planned_delete_set: HashSet<String> = HashSet::new();

    if let Some(arr) = body.get("delete_keys").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(k) = item.as_str().map(str::trim).filter(|k| !k.is_empty()) {
                if existing_keys.contains(k) && planned_delete_set.insert(k.to_string()) {
                    delete_noise_keys.push(k.to_string());
                }
            }
        }
    }

    if cleanup_noise {
        for s in &snaps {
            if planned_delete_set.contains(&s.session_key) {
                continue;
            }
            let first_user: String = conn
                .query_row(
                    "SELECT text FROM session_messages WHERE session_key = ?1 AND role = 'user'
                     ORDER BY part_num ASC, file_index ASC LIMIT 1",
                    [&s.session_key],
                    |r| r.get(0),
                )
                .unwrap_or_default();
            if is_noise_session_content(&s.title, &first_user)
                && planned_delete_set.insert(s.session_key.clone())
            {
                delete_noise_keys.push(s.session_key.clone());
            }
        }
    }

    if cleanup_ghosts {
        for s in &snaps {
            if planned_delete_set.contains(&s.session_key) {
                continue;
            }
            let is_dangling = s.part_rows == 0;
            let is_split_ghost = is_hashed_fragment_sid(&s.base_sid)
                .map(|p| {
                    let p12: String = p.chars().take(12).collect();
                    canonical_prefixes.contains(&(s.tool.clone(), p12))
                })
                .unwrap_or(false);
            if (is_dangling || is_split_ghost) && planned_delete_set.insert(s.session_key.clone()) {
                delete_ghost_keys.push(s.session_key.clone());
            }
        }
    }

    // 收集待更新标题：原生 harness 映射（优先生效）+ 脏标题本地重算（兜底）
    let mut native_title_updates: Vec<(String, String)> = Vec::new();
    let mut dirty_retitles: Vec<(String, String)> = Vec::new();
    let mut updated_title_set: HashSet<String> = HashSet::new();
    let mut skipped_custom = 0usize;

    if let Some(arr) = body.get("titles").and_then(|v| v.as_array()) {
        for item in arr {
            let key = item["key"].as_str().unwrap_or("").trim();
            let raw_t = item["title"].as_str().unwrap_or("").trim();
            if key.is_empty()
                || raw_t.is_empty()
                || !existing_keys.contains(key)
                || planned_delete_set.contains(key)
            {
                continue;
            }
            if custom_keys.contains(key) {
                skipped_custom += 1;
                continue;
            }
            let clean = sanitize_session_title(raw_t);
            if clean.is_empty() {
                continue;
            }
            if let Some(cur) = snaps.iter().find(|s| s.session_key == key) {
                if cur.title != clean && updated_title_set.insert(key.to_string()) {
                    native_title_updates.push((key.to_string(), clean));
                }
            }
        }
    }

    if retitle_dirty {
        for s in &snaps {
            if planned_delete_set.contains(&s.session_key)
                || updated_title_set.contains(&s.session_key)
                || custom_keys.contains(&s.session_key)
            {
                continue;
            }
            if is_boilerplate_title(&s.title, &s.base_sid) {
                if let Some(clean) = recompute_clean_title_for_session(conn, inbox, &s.session_key, &s.base_sid) {
                    if clean != s.title && updated_title_set.insert(s.session_key.clone()) {
                        dirty_retitles.push((s.session_key.clone(), clean));
                    }
                }
            }
        }
    }

    let mut deleted_noise = 0usize;
    let mut deleted_ghosts = 0usize;
    let mut titles_updated = 0usize;
    let mut dirty_retitled = 0usize;

    if !dry_run {
        for k in &delete_noise_keys {
            if let Ok((200, _)) = delete_session_on(conn, inbox, k) {
                deleted_noise += 1;
            }
        }
        for k in &delete_ghost_keys {
            let has_parts: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM session_index_parts WHERE session_key = ?1",
                    [k],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            if has_parts == 0 {
                let tx = conn.transaction().map_err(|e| e.to_string())?;
                delete_session_key_messages_tx(&tx, k)?;
                tx.execute("DELETE FROM session_index WHERE session_key = ?1", [k])
                    .map_err(|e| e.to_string())?;
                tx.execute("DELETE FROM session_meta_overrides WHERE session_key = ?1", [k])
                    .map_err(|e| e.to_string())?;
                tx.commit().map_err(|e| e.to_string())?;
                deleted_ghosts += 1;
            } else if let Ok((200, _)) = delete_session_on(conn, inbox, k) {
                deleted_ghosts += 1;
            }
        }
        if !native_title_updates.is_empty() || !dirty_retitles.is_empty() {
            let tx = conn.transaction().map_err(|e| e.to_string())?;
            for (k, t) in &native_title_updates {
                tx.execute(
                    "UPDATE session_index_parts SET title = ?1 WHERE session_key = ?2",
                    params![t, k],
                )
                .map_err(|e| e.to_string())?;
                refresh_session_aggregate(&tx, k)?;
                titles_updated += 1;
            }
            for (k, t) in &dirty_retitles {
                tx.execute(
                    "UPDATE session_index_parts SET title = ?1 WHERE session_key = ?2",
                    params![t, k],
                )
                .map_err(|e| e.to_string())?;
                refresh_session_aggregate(&tx, k)?;
                dirty_retitled += 1;
            }
            tx.commit().map_err(|e| e.to_string())?;
        }
        LAST_INBOX_SYNC_SECS.store(0, Ordering::Relaxed);
    } else {
        deleted_noise = delete_noise_keys.len();
        deleted_ghosts = delete_ghost_keys.len();
        titles_updated = native_title_updates.len();
        dirty_retitled = dirty_retitles.len();
    }

    let sample_titles: Vec<Value> = native_title_updates
        .iter()
        .chain(dirty_retitles.iter())
        .take(15)
        .map(|(k, t)| json!({"key": k, "title": t}))
        .collect();
    let sample_deletes: Vec<&str> = delete_noise_keys
        .iter()
        .chain(delete_ghost_keys.iter())
        .take(15)
        .map(String::as_str)
        .collect();

    Ok((
        200,
        json!({
            "ok": true,
            "dry_run": dry_run,
            "deleted_total": deleted_noise + deleted_ghosts,
            "deleted_noise": deleted_noise,
            "deleted_ghosts": deleted_ghosts,
            "titles_updated": titles_updated,
            "dirty_retitled": dirty_retitled,
            "skipped_custom": skipped_custom,
            "samples": {
                "titles": sample_titles,
                "deletes": sample_deletes,
            }
        }),
    ))
}

/// `POST /api/v2/sessions/sync_meta` — 批量同步原生标题 + 清理子 Agent/自动化 Bot 与幽灵分片（需管理员/本机）
pub(crate) async fn sessions_v2_sync_meta_api(
    headers: HeaderMap,
    uri: Uri,
    Json(body): Json<Value>,
) -> Response {
    if crate::identity_principal_of(&headers, &uri).is_some() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"ok": false, "error": "批量治理会话元数据需本机或管理员身份"})),
        )
            .into_response();
    }
    spawn_kernel_db_task(false, move |conn, inbox| {
        let out = sync_session_meta_on(conn, inbox, &body)?;
        if out.0 == 200 && out.1["dry_run"] == false {
            crate::audit("sessions.sync_meta", "batch", &out.1.to_string());
        }
        Ok(out)
    })
    .await
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SearchScope {
    All,
    Conversation,
    User,
}

impl SearchScope {
    fn parse(raw: Option<&str>) -> Result<Self, String> {
        match raw.map(str::trim).unwrap_or("") {
            "" | "all" => Ok(Self::All),
            "conversation" => Ok(Self::Conversation),
            "user" => Ok(Self::User),
            other => Err(format!(
                "无效 scope 参数: {other}（仅支持 all / conversation / user）"
            )),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Conversation => "conversation",
            Self::User => "user",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SearchSort {
    Relevance,
    Recent,
}

impl SearchSort {
    fn parse(raw: Option<&str>) -> Result<Self, String> {
        match raw.map(str::trim).unwrap_or("") {
            "" | "relevance" => Ok(Self::Relevance),
            "newest" | "recent" => Ok(Self::Recent),
            other => Err(format!(
                "无效 sort 参数: {other}（仅支持 relevance / newest）"
            )),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Relevance => "relevance",
            Self::Recent => "newest",
        }
    }
}

fn resolve_spaces_inner(
    principal_spaces: Option<Vec<String>>,
    raw_space: Option<&str>,
    raw_scope_spaces: Option<&str>,
) -> Result<Option<Vec<String>>, (StatusCode, Value)> {
    let auth_spaces: Option<Vec<String>> = match principal_spaces {
        Some(sps) => Some(sps),
        None => raw_scope_spaces
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(crate::api_rules::scope_spaces_parse),
    };

    let req_norm = raw_space.map(str::trim).filter(|s| !s.is_empty());
    let req_spaces: Option<Vec<String>> = match req_norm {
        None | Some("all") => None,
        Some(raw) => crate::api_rules::scope_spaces_parse(raw),
    };

    match (auth_spaces, req_spaces) {
        (Some(allowed), Some(req)) => {
            if req.iter().any(|r| !allowed.iter().any(|a| a == r)) {
                return Err((
                    StatusCode::FORBIDDEN,
                    json!({"error": "无权访问该空间会话"}),
                ));
            }
            Ok(Some(req))
        }
        (None, Some(req)) => Ok(Some(req)),
        (auth, None) => Ok(auth),
    }
}

fn resolve_session_read_spaces(
    headers: &HeaderMap,
    uri: &Uri,
    raw_space: Option<&str>,
    raw_scope_spaces: Option<&str>,
) -> Result<Option<Vec<String>>, (StatusCode, Value)> {
    let principal_spaces = crate::identity_principal_of(headers, uri).map(|p| p.spaces);
    resolve_spaces_inner(principal_spaces, raw_space, raw_scope_spaces)
}

const B64U: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn b64url_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity((input.len() + 2) / 3 * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64U[((n >> 18) & 0x3f) as usize] as char);
        out.push(B64U[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64U[((n >> 6) & 0x3f) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(B64U[(n & 0x3f) as usize] as char);
        }
    }
    out
}

fn b64url_val(b: u8) -> Option<u32> {
    match b {
        b'A'..=b'Z' => Some((b - b'A') as u32),
        b'a'..=b'z' => Some((b - b'a' + 26) as u32),
        b'0'..=b'9' => Some((b - b'0' + 52) as u32),
        b'-' => Some(62),
        b'_' => Some(63),
        _ => None,
    }
}

fn b64url_decode(s: &str) -> Result<Vec<u8>, ()> {
    let bytes = s.trim().trim_end_matches('=').as_bytes();
    if bytes.is_empty() || bytes.len() % 4 == 1 {
        return Err(());
    }
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let v0 = b64url_val(chunk[0]).ok_or(())?;
        let v1 = b64url_val(chunk[1]).ok_or(())?;
        let v2 = if chunk.len() > 2 {
            b64url_val(chunk[2]).ok_or(())?
        } else {
            0
        };
        let v3 = if chunk.len() > 3 {
            b64url_val(chunk[3]).ok_or(())?
        } else {
            0
        };
        let n = (v0 << 18) | (v1 << 12) | (v2 << 6) | v3;
        out.push(((n >> 16) & 0xff) as u8);
        if chunk.len() > 2 {
            out.push(((n >> 8) & 0xff) as u8);
        }
        if chunk.len() > 3 {
            out.push((n & 0xff) as u8);
        }
    }
    Ok(out)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// 解析 `since`（支持 `24h`/`7d`/`30d`/`90d`、`YYYY-MM-DD` 与 Unix 秒戳），返回下界秒戳。
pub(crate) fn parse_since_secs(raw: Option<&str>, now_secs: i64) -> Result<Option<i64>, String> {
    let Some(s) = raw.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    if let Some(num_s) = s.strip_suffix('h').or_else(|| s.strip_suffix('H')) {
        if let Ok(hours) = num_s.parse::<i64>() {
            if (1..=24 * 3650).contains(&hours) {
                return Ok(Some(now_secs.saturating_sub(hours * 3600)));
            }
        }
    }
    if let Some(num_s) = s.strip_suffix('d').or_else(|| s.strip_suffix('D')) {
        if let Ok(days) = num_s.parse::<i64>() {
            if (1..=3650).contains(&days) {
                return Ok(Some(now_secs.saturating_sub(days * 86_400)));
            }
        }
    }
    if s.is_ascii() && s.len() == 10 && s.as_bytes()[4] == b'-' && s.as_bytes()[7] == b'-' {
        if let (Ok(y), Ok(m), Ok(d)) = (
            s[0..4].parse::<i64>(),
            s[5..7].parse::<i64>(),
            s[8..10].parse::<i64>(),
        ) {
            if (1970..=2100).contains(&y) && (1..=12).contains(&m) && (1..=31).contains(&d) {
                return Ok(Some(days_from_civil(y, m, d) * 86_400));
            }
        }
    }
    if s.bytes().all(|b| b.is_ascii_digit()) {
        if let Ok(ts) = s.parse::<i64>() {
            if ts >= 0 {
                return Ok(Some(ts));
            }
        }
    }
    Err(format!(
        "无效 since 参数: {s}（支持如 24h / 7d / 30d / YYYY-MM-DD / Unix 秒）"
    ))
}

fn build_query_terms(raw_q: &str) -> Vec<String> {
    const MAX_TERMS: usize = 16;
    let mut terms: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for id_tok in extract_code_identifiers(raw_q).split_whitespace() {
        push_unique_token(&mut terms, &mut seen, id_tok.to_string(), MAX_TERMS);
    }
    for word in raw_q.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
        if word.len() >= 2 {
            push_unique_token(&mut terms, &mut seen, word.to_ascii_lowercase(), MAX_TERMS);
        }
    }
    for tok in crate::retrieval::tokenize_zh(raw_q) {
        if tok.chars().count() >= 2 || tok.chars().any(|c| !c.is_ascii()) {
            push_unique_token(&mut terms, &mut seen, tok, MAX_TERMS);
        }
    }
    for ws in raw_q.split_whitespace() {
        if ws.chars().any(|c| !c.is_ascii()) && ws.chars().count() >= 2 {
            push_unique_token(&mut terms, &mut seen, ws.to_ascii_lowercase(), MAX_TERMS);
        }
    }
    terms
}

/// 将查询词组装为防注入的 FTS5 `OR` 表达式（每项加双引号转义 `NEAR/AND/OR/NOT/*/:/`）。
pub(crate) fn build_fts_or_query(terms: &[String], scope: SearchScope) -> Option<String> {
    if terms.is_empty() {
        return None;
    }
    let quoted: Vec<String> = terms
        .iter()
        .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
        .collect();
    let expr = quoted.join(" OR ");
    match scope {
        SearchScope::Conversation => Some(format!("{{text zh_tokens}} : ({expr})")),
        SearchScope::All | SearchScope::User => Some(expr),
    }
}

/// 在 Rust 侧基于字符下标裁剪并生成居中结构化高亮片段（零 HTML 字符串注入风险）。
pub(crate) fn build_centered_highlights(text: &str, raw_q: &str, terms: &[String]) -> Vec<Value> {
    const WINDOW_CHARS: usize = 180;
    const BEFORE_CHARS: usize = 68;
    let orig_chars: Vec<char> = text.chars().collect();
    if orig_chars.is_empty() {
        return vec![];
    }
    let lower_chars: Vec<char> = orig_chars.iter().map(|c| c.to_ascii_lowercase()).collect();

    let mut needles: Vec<Vec<char>> = Vec::new();
    let trimmed_q = raw_q.trim();
    if trimmed_q.chars().count() >= 2 {
        needles.push(trimmed_q.chars().map(|c| c.to_ascii_lowercase()).collect());
    }
    for ws in trimmed_q.split_whitespace() {
        if ws.chars().count() >= 2 {
            needles.push(ws.chars().map(|c| c.to_ascii_lowercase()).collect());
        }
    }
    for t in terms {
        if t.chars().count() >= 2 {
            needles.push(t.chars().map(|c| c.to_ascii_lowercase()).collect());
        }
    }
    needles.sort_by(|a, b| b.len().cmp(&a.len()));
    needles.dedup();

    let mut raw_spans: Vec<(usize, usize)> = Vec::new();
    for needle in &needles {
        let nlen = needle.len();
        if nlen == 0 || nlen > lower_chars.len() {
            continue;
        }
        let mut i = 0usize;
        while i + nlen <= lower_chars.len() {
            if &lower_chars[i..i + nlen] == needle.as_slice() {
                raw_spans.push((i, i + nlen));
                if raw_spans.len() >= 24 {
                    break;
                }
                i += nlen;
            } else {
                i += 1;
            }
        }
        if raw_spans.len() >= 24 {
            break;
        }
    }

    raw_spans.sort_by_key(|&(s, e)| (s, std::cmp::Reverse(e)));
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (s, e) in raw_spans {
        if let Some(last) = merged.last_mut() {
            if s <= last.1 {
                last.1 = last.1.max(e);
                continue;
            }
        }
        merged.push((s, e));
    }

    let first_hit = merged.first().map(|&(s, _)| s).unwrap_or(0);
    let win_start = if merged.is_empty() {
        0
    } else {
        first_hit.saturating_sub(BEFORE_CHARS)
    };
    let win_end = (win_start + WINDOW_CHARS).min(orig_chars.len());
    let win_start = if win_end == orig_chars.len() && win_end > WINDOW_CHARS {
        win_end - WINDOW_CHARS
    } else {
        win_start
    };

    let mut out: Vec<Value> = Vec::new();
    if win_start > 0 {
        out.push(json!({"text": "…", "match": false}));
    }
    let mut cursor = win_start;
    for (ms, me) in merged {
        if me <= win_start || ms >= win_end {
            continue;
        }
        let cs = ms.max(win_start);
        let ce = me.min(win_end);
        if cs > cursor {
            let seg: String = orig_chars[cursor..cs].iter().collect();
            if !seg.is_empty() {
                out.push(json!({"text": seg, "match": false}));
            }
        }
        if ce > cs {
            let seg: String = orig_chars[cs..ce].iter().collect();
            out.push(json!({"text": seg, "match": true}));
            cursor = ce;
        }
    }
    if cursor < win_end {
        let seg: String = orig_chars[cursor..win_end].iter().collect();
        if !seg.is_empty() {
            out.push(json!({"text": seg, "match": false}));
        }
    }
    if win_end < orig_chars.len() {
        out.push(json!({"text": "…", "match": false}));
    }
    out
}

fn compute_filter_hash(
    q: &str,
    tool: Option<&str>,
    allowed_spaces: Option<&[String]>,
    scope: SearchScope,
    raw_since: Option<&str>,
    sort: SearchSort,
) -> String {
    let mut h = Sha256::new();
    h.update(q.trim().as_bytes());
    h.update(b"\0");
    h.update(tool.unwrap_or("").trim().as_bytes());
    h.update(b"\0");
    if let Some(sps) = allowed_spaces {
        let mut sorted = sps.to_vec();
        sorted.sort();
        h.update(sorted.join(",").as_bytes());
    } else {
        h.update(b"*");
    }
    h.update(b"\0");
    h.update(scope.as_str().as_bytes());
    h.update(b"\0");
    h.update(raw_since.unwrap_or("").trim().to_ascii_lowercase().as_bytes());
    h.update(b"\0");
    h.update(sort.as_str().as_bytes());
    let digest = h.finalize();
    digest[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>()
}

struct SearchCursor {
    filter_hash: String,
    sort: String,
    primary: i64,
    secondary: i64,
    session_key: String,
    since_ts: Option<i64>,
}

fn encode_search_cursor(c: &SearchCursor) -> String {
    let v = json!({
        "ver": 1,
        "filter_hash": c.filter_hash,
        "sort": c.sort,
        "primary": c.primary,
        "secondary": c.secondary,
        "session_key": c.session_key,
        "since_ts": c.since_ts,
    });
    b64url_encode(v.to_string().as_bytes())
}

fn decode_search_cursor(raw: &str, expected_hash: &str, expected_sort: SearchSort) -> Result<SearchCursor, String> {
    let bytes = b64url_decode(raw).map_err(|_| "搜索游标格式无效".to_string())?;
    let v: Value = serde_json::from_slice(&bytes).map_err(|_| "搜索游标解析失败".to_string())?;
    if v["ver"].as_i64() != Some(1) {
        return Err("搜索游标版本不匹配".to_string());
    }
    let f = v["filter_hash"].as_str().unwrap_or("");
    let s = v["sort"].as_str().unwrap_or("");
    let p = v["primary"].as_i64().ok_or_else(|| "搜索游标缺少排序键".to_string())?;
    let q = v["secondary"].as_i64().ok_or_else(|| "搜索游标缺少次排序键".to_string())?;
    let k = v["session_key"].as_str().ok_or_else(|| "搜索游标缺少会话键".to_string())?;
    let since_ts = v["since_ts"].as_i64();
    if f != expected_hash || s != expected_sort.as_str() {
        return Err("搜索游标已失效（筛选条件已变更）".to_string());
    }
    Ok(SearchCursor {
        filter_hash: f.to_string(),
        sort: s.to_string(),
        primary: p,
        secondary: q,
        session_key: k.to_string(),
        since_ts,
    })
}

/// 查询当前会话消息级 FTS5 索引覆盖状态（严格遵循空间隔离）。
pub(crate) fn query_sessions_status(
    conn: &Connection,
    allowed_spaces: Option<&[String]>,
) -> Result<Value, String> {
    ensure_session_index_schema(conn)?;
    let last_sync_at = LAST_INBOX_SYNC_SECS.load(Ordering::Relaxed);
    if let Some(sps) = allowed_spaces {
        if sps.is_empty() {
            return Ok(json!({
                "enabled": true,
                "total_parts": 0,
                "indexed_parts": 0,
                "pending_backfill_parts": 0,
                "total_messages": 0,
                "sessions_indexed": 0,
                "sessions_by_tool": {},
                "last_sync_at": last_sync_at,
                "ready": true,
                "phase": "current",
            }));
        }
    }

    let mut vals: Vec<rusqlite::types::Value> = Vec::new();
    let (space_sip, space_si) = if let Some(sps) = allowed_spaces {
        let ph: Vec<String> = sps
            .iter()
            .map(|s| push_param(&mut vals, rusqlite::types::Value::Text(s.clone())))
            .collect();
        let in_list = ph.join(",");
        (
            format!(" AND sip.space IN ({in_list})"),
            format!(" WHERE space IN ({in_list})"),
        )
    } else {
        (String::new(), String::new())
    };

    let sql_parts = format!(
        "SELECT
            COUNT(*) AS total_parts,
            COALESCE(SUM(CASE WHEN EXISTS (SELECT 1 FROM session_messages sm WHERE sm.file = sip.file) THEN 1 ELSE 0 END), 0) AS indexed_parts
         FROM session_index_parts sip
         WHERE sip.msg_count > 0{space_sip}"
    );
    let (total_parts, indexed_parts): (i64, i64) = conn
        .query_row(&sql_parts, rusqlite::params_from_iter(vals.iter()), |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .map_err(|e| e.to_string())?;

    let mut sessions_by_tool: HashMap<String, i64> = HashMap::new();
    let mut sessions_indexed: i64 = 0;
    {
        let sql_tools = format!("SELECT tool, COUNT(*) FROM session_index{space_si} GROUP BY tool");
        if let Ok(mut tst) = conn.prepare(&sql_tools) {
            for r in tst
                .query_map(rusqlite::params_from_iter(vals.iter()), |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })
                .into_iter()
                .flatten()
                .flatten()
            {
                sessions_indexed += r.1;
                sessions_by_tool.insert(r.0, r.1);
            }
        }
    }

    let sql_msgs = if let Some(sps) = allowed_spaces {
        let mut mvals: Vec<rusqlite::types::Value> = Vec::new();
        let ph: Vec<String> = sps
            .iter()
            .map(|s| push_param(&mut mvals, rusqlite::types::Value::Text(s.clone())))
            .collect();
        let sql = format!(
            "SELECT COUNT(*) FROM session_messages sm
             JOIN session_index_parts sip ON sip.file = sm.file
             WHERE sip.space IN ({})",
            ph.join(",")
        );
        conn.query_row(&sql, rusqlite::params_from_iter(mvals.iter()), |r| r.get::<_, i64>(0))
            .unwrap_or(0)
    } else {
        conn.query_row("SELECT COUNT(*) FROM session_messages", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0)
    };

    let pending = (total_parts - indexed_parts).max(0);
    Ok(json!({
        "enabled": true,
        "total_parts": total_parts,
        "indexed_parts": indexed_parts,
        "pending_backfill_parts": pending,
        "total_messages": sql_msgs,
        "sessions_indexed": sessions_indexed,
        "sessions_by_tool": sessions_by_tool,
        "last_sync_at": last_sync_at,
        "ready": pending == 0,
        "phase": if pending > 0 { "backfilling" } else { "current" },
    }))
}

pub(crate) struct SessionSearchQuery<'a> {
    pub(crate) allowed_spaces: Option<&'a [String]>,
    pub(crate) raw_q: &'a str,
    pub(crate) tool: Option<&'a str>,
    pub(crate) scope: SearchScope,
    pub(crate) sort: SearchSort,
    pub(crate) raw_since: Option<&'a str>,
    pub(crate) since_ts: Option<i64>,
    pub(crate) limit: usize,
    pub(crate) cursor: Option<&'a str>,
}

pub(crate) fn query_sessions_search(
    conn: &Connection,
    opts: &SessionSearchQuery<'_>,
) -> Result<(u16, Value), String> {
    ensure_session_index_schema(conn)?;
    let lim = opts.limit.clamp(1, 50);
    let trimmed_q = opts.raw_q.trim();
    let norm_tool = opts
        .tool
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "all");
    let filter_hash = compute_filter_hash(
        trimmed_q,
        norm_tool,
        opts.allowed_spaces,
        opts.scope,
        opts.raw_since,
        opts.sort,
    );

    let parsed_cursor = match opts.cursor.map(str::trim).filter(|s| !s.is_empty()) {
        Some(c) => match decode_search_cursor(c, &filter_hash, opts.sort) {
            Ok(ok) => Some(ok),
            Err(msg) => return Ok((400, json!({"error": msg}))),
        },
        None => None,
    };
    let effective_since_ts = parsed_cursor
        .as_ref()
        .and_then(|c| c.since_ts)
        .or(opts.since_ts);

    let indexing = query_sessions_status(conn, opts.allowed_spaces)?;

    if let Some(sps) = opts.allowed_spaces {
        if sps.is_empty() {
            return Ok((
                200,
                json!({
                    "query": trimmed_q,
                    "scope": opts.scope.as_str(),
                    "sort": opts.sort.as_str(),
                    "total_sessions": 0,
                    "total_matched_sessions": 0,
                    "total_matches": 0,
                    "incomplete": false,
                    "items": [],
                    "next_cursor": Value::Null,
                    "indexing": indexing,
                }),
            ));
        }
    }

    let terms = build_query_terms(trimmed_q);
    let Some(fts_query) = build_fts_or_query(&terms, opts.scope) else {
        return Ok((
            200,
            json!({
                "query": trimmed_q,
                "scope": opts.scope.as_str(),
                "sort": opts.sort.as_str(),
                "total_sessions": 0,
                "total_matched_sessions": 0,
                "total_matches": 0,
                "incomplete": false,
                "items": [],
                "next_cursor": Value::Null,
                "indexing": indexing,
            }),
        ));
    };

    let mut vals: Vec<rusqlite::types::Value> = Vec::new();
    let p_fts = push_param(&mut vals, rusqlite::types::Value::Text(fts_query));
    let mut wheres: Vec<String> = vec![
        format!("session_messages_fts MATCH {p_fts}"),
        "NOT EXISTS (
            SELECT 1 FROM session_index_parts p2
            WHERE p2.session_key = sip.session_key
              AND p2.part_num = sip.part_num
              AND (p2.mtime > sip.mtime OR (p2.mtime = sip.mtime AND p2.file > sip.file))
        )"
        .to_string(),
    ];

    if let Some(sps) = opts.allowed_spaces {
        let ph: Vec<String> = sps
            .iter()
            .map(|s| push_param(&mut vals, rusqlite::types::Value::Text(s.clone())))
            .collect();
        wheres.push(format!("si.space IN ({})", ph.join(",")));
    }
    if let Some(t) = norm_tool {
        let pt = push_param(&mut vals, rusqlite::types::Value::Text(t.to_string()));
        wheres.push(format!("si.tool = {pt}"));
    }
    if let Some(sts) = effective_since_ts {
        let ps = push_param(&mut vals, rusqlite::types::Value::Integer(sts));
        wheres.push(format!("si.latest_mtime >= {ps}"));
    }
    match opts.scope {
        SearchScope::User => wheres.push("m.role = 'user'".to_string()),
        SearchScope::Conversation => wheres.push("m.role IN ('user', 'assistant')".to_string()),
        SearchScope::All => {}
    }

    let order_sql = match opts.sort {
        SearchSort::Relevance => "bm25(session_messages_fts, 1.0, 1.5, 0.9) ASC",
        SearchSort::Recent => "si.latest_mtime DESC, bm25(session_messages_fts, 1.0, 1.5, 0.9) ASC",
    };

    let sql = format!(
        "SELECT
            m.session_key, m.file, m.part_num, m.file_index, m.role, m.text,
            si.tool, si.base_sid, si.space, si.title, si.summary,
            si.msg_count, si.part_count, si.latest_date, si.latest_mtime,
            bm25(session_messages_fts, 1.0, 1.5, 0.9) AS raw_bm25
         FROM session_messages_fts
         JOIN session_messages m ON m.id = session_messages_fts.rowid
         JOIN session_index_parts sip ON sip.file = m.file
         JOIN session_index si ON si.session_key = m.session_key
         WHERE {}
         ORDER BY {order_sql}
         LIMIT 1500",
        wheres.join(" AND ")
    );

    struct RawHit {
        file: String,
        part_num: i64,
        file_index: i64,
        role: String,
        text: String,
        hit_score: i64,
    }
    struct SessionAgg {
        session_key: String,
        tool: String,
        base_sid: String,
        space: String,
        title: String,
        summary: String,
        msg_count: i64,
        part_count: i64,
        latest_date: String,
        latest_mtime: i64,
        exact_hit: bool,
        ident_hit: bool,
        matched_terms: HashSet<usize>,
        best_pos_bm25: f64,
        match_count: usize,
        hits: Vec<RawHit>,
        rank_score: i64,
    }

    let q_lower = trimmed_q.to_ascii_lowercase();
    let q_long_enough = trimmed_q.chars().count() >= 2;
    let terms_lower: Vec<String> = terms.iter().map(|t| t.to_ascii_lowercase()).collect();
    let id_terms_lower: Vec<String> = extract_code_identifiers(trimmed_q)
        .split_whitespace()
        .map(str::to_string)
        .collect();

    let mut sessions_map: HashMap<String, SessionAgg> = HashMap::new();
    let mut total_matches = 0usize;
    let mut st = conn.prepare(&sql).map_err(|e| e.to_string())?;
    let rows = st
        .query_map(rusqlite::params_from_iter(vals.iter()), |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, String>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, String>(9)?,
                r.get::<_, String>(10)?,
                r.get::<_, i64>(11)?,
                r.get::<_, i64>(12)?,
                r.get::<_, String>(13)?,
                r.get::<_, i64>(14)?,
                r.get::<_, f64>(15)?,
            ))
        })
        .map_err(|e| e.to_string())?;

    for row in rows.flatten() {
        let (
            session_key,
            file,
            part_num,
            file_index,
            role,
            text,
            row_tool,
            base_sid,
            row_space,
            title,
            summary,
            msg_count,
            part_count,
            latest_date,
            latest_mtime,
            raw_bm25,
        ) = row;
        total_matches += 1;
        let pos_bm25 = (-raw_bm25).max(0.0);
        let text_lower = text.to_ascii_lowercase();
        let title_lower = title.to_ascii_lowercase();
        let msg_exact = q_long_enough && text_lower.contains(&q_lower);
        let msg_ident_hit = !id_terms_lower.is_empty()
            && id_terms_lower.iter().any(|t| text_lower.contains(t.as_str()));

        let mut msg_terms = 0usize;
        let agg = sessions_map
            .entry(session_key.clone())
            .or_insert_with(|| SessionAgg {
                session_key,
                tool: row_tool,
                base_sid,
                space: row_space,
                title,
                summary,
                msg_count,
                part_count,
                latest_date,
                latest_mtime,
                exact_hit: false,
                ident_hit: false,
                matched_terms: HashSet::new(),
                best_pos_bm25: 0.0,
                match_count: 0,
                hits: Vec::new(),
                rank_score: 0,
            });
        for (ti, term) in terms_lower.iter().enumerate() {
            if text_lower.contains(term.as_str()) || title_lower.contains(term.as_str()) {
                agg.matched_terms.insert(ti);
                msg_terms += 1;
            }
        }
        if msg_exact || (q_long_enough && title_lower.contains(&q_lower)) {
            agg.exact_hit = true;
        }
        if msg_ident_hit {
            agg.ident_hit = true;
        }
        if pos_bm25 > agg.best_pos_bm25 {
            agg.best_pos_bm25 = pos_bm25;
        }
        agg.match_count += 1;
        let hit_score = (if msg_exact { 10_000 } else { 0 })
            + (msg_terms as i64) * 1_000
            + (pos_bm25.clamp(0.0, 100.0) * 10.0).round() as i64;
        agg.hits.push(RawHit {
            file,
            part_num,
            file_index,
            role,
            text,
            hit_score,
        });
    }

    let incomplete = total_matches >= 1500;
    let mut aggregated: Vec<SessionAgg> = sessions_map
        .into_values()
        .map(|mut s| {
            let tier: i64 = if s.exact_hit {
                3
            } else if terms.len() > 1 && s.matched_terms.len() >= terms.len() {
                2
            } else {
                1
            };
            let matched_pct =
                ((s.matched_terms.len().max(1) * 100) / terms.len().max(1)).min(100) as i64;
            let ident_boost: i64 = if s.ident_hit { 500_000 } else { 0 };
            let bm25_fp = (s.best_pos_bm25.clamp(0.0, 400.0) * 1000.0).round() as i64;
            let hit_bonus = (s.match_count.min(20) as i64) * 1_000;
            // 定点层级严格单调：tier*1e9 + pct*1e6(<=1e8) + ident(5e5) + bm25(<=4e5) + hits(<=2e4)
            s.rank_score =
                tier * 1_000_000_000 + matched_pct * 1_000_000 + ident_boost + bm25_fp + hit_bonus;
            s.hits.sort_by(|a, b| {
                b.hit_score
                    .cmp(&a.hit_score)
                    .then_with(|| a.part_num.cmp(&b.part_num))
                    .then_with(|| a.file_index.cmp(&b.file_index))
            });
            s.hits.truncate(3);
            s
        })
        .collect();

    match opts.sort {
        SearchSort::Relevance => aggregated.sort_by(|a, b| {
            b.rank_score
                .cmp(&a.rank_score)
                .then_with(|| b.latest_mtime.cmp(&a.latest_mtime))
                .then_with(|| b.session_key.cmp(&a.session_key))
        }),
        SearchSort::Recent => aggregated.sort_by(|a, b| {
            b.latest_mtime
                .cmp(&a.latest_mtime)
                .then_with(|| b.rank_score.cmp(&a.rank_score))
                .then_with(|| b.session_key.cmp(&a.session_key))
        }),
    }

    let total_sessions = aggregated.len();
    let after_cursor: Vec<SessionAgg> = if let Some(cur) = &parsed_cursor {
        aggregated
            .into_iter()
            .filter(|s| {
                let (prim, sec) = match opts.sort {
                    SearchSort::Relevance => (s.rank_score, s.latest_mtime),
                    SearchSort::Recent => (s.latest_mtime, s.rank_score),
                };
                (prim < cur.primary)
                    || (prim == cur.primary && sec < cur.secondary)
                    || (prim == cur.primary
                        && sec == cur.secondary
                        && s.session_key.as_str() < cur.session_key.as_str())
            })
            .collect()
    } else {
        aggregated
    };

    let has_more = after_cursor.len() > lim;
    let page: Vec<SessionAgg> = after_cursor.into_iter().take(lim).collect();

    // 仅对当前页（<= 50 条）用有界参数化 OR 精确匹配 page 文件反查已提炼记忆，按 space_id 隔离
    let mut distilled_counts: HashMap<String, i64> = HashMap::new();
    if !page.is_empty() {
        let mut file_to_sk: HashMap<String, String> = HashMap::new();
        let page_keys: Vec<rusqlite::types::Value> = page
            .iter()
            .map(|s| rusqlite::types::Value::Text(s.session_key.clone()))
            .collect();
        let ph: Vec<String> = (1..=page_keys.len()).map(|i| format!("?{i}")).collect();
        let pf_sql = format!(
            "SELECT file, session_key FROM session_index_parts WHERE session_key IN ({})",
            ph.join(",")
        );
        if let Ok(mut pst) = conn.prepare(&pf_sql) {
            for r in pst
                .query_map(rusqlite::params_from_iter(page_keys.iter()), |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .into_iter()
                .flatten()
                .flatten()
            {
                file_to_sk.insert(r.0, r.1);
            }
        }
        if !file_to_sk.is_empty() {
            let page_files: Vec<String> = file_to_sk.keys().cloned().collect();
            let mut seen_per_sk: HashMap<String, HashSet<String>> = HashMap::new();
            for chunk in page_files.chunks(80) {
                let mut mvals: Vec<rusqlite::types::Value> = Vec::new();
                let space_cond = if let Some(sps) = opts.allowed_spaces {
                    let sph: Vec<String> = sps
                        .iter()
                        .map(|s| push_param(&mut mvals, rusqlite::types::Value::Text(s.clone())))
                        .collect();
                    format!(" AND space_id IN ({})", sph.join(","))
                } else {
                    String::new()
                };
                let like_clauses: Vec<String> = chunk
                    .iter()
                    .map(|fname| {
                        let p = push_param(
                            &mut mvals,
                            rusqlite::types::Value::Text(format!("%corpus/inbox/{fname}%")),
                        );
                        format!("source_ref LIKE {p}")
                    })
                    .collect();
                let msql = format!(
                    "SELECT id, source_ref FROM memories
                     WHERE status = 'active'{space_cond} AND ({})",
                    like_clauses.join(" OR ")
                );
                if let Ok(mut mst) = conn.prepare(&msql) {
                    for r in mst
                        .query_map(rusqlite::params_from_iter(mvals.iter()), |row| {
                            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                        })
                        .into_iter()
                        .flatten()
                        .flatten()
                    {
                        for fname in chunk {
                            if r.1.contains(fname.as_str()) {
                                if let Some(sk) = file_to_sk.get(fname) {
                                    seen_per_sk
                                        .entry(sk.clone())
                                        .or_default()
                                        .insert(r.0.clone());
                                }
                            }
                        }
                    }
                }
            }
            for (sk, ids) in seen_per_sk {
                distilled_counts.insert(sk, ids.len() as i64);
            }
        }
    }

    let next_cursor = if has_more {
        page.last().map(|last| {
            let (prim, sec) = match opts.sort {
                SearchSort::Relevance => (last.rank_score, last.latest_mtime),
                SearchSort::Recent => (last.latest_mtime, last.rank_score),
            };
            Value::String(encode_search_cursor(&SearchCursor {
                filter_hash: filter_hash.clone(),
                sort: opts.sort.as_str().to_string(),
                primary: prim,
                secondary: sec,
                session_key: last.session_key.clone(),
                since_ts: effective_since_ts,
            }))
        })
    } else {
        None
    };

    let items: Vec<Value> = page
        .into_iter()
        .map(|s| {
            let distilled = distilled_counts.get(&s.session_key).copied().unwrap_or(0);
            let hits_json: Vec<Value> = s
                .hits
                .into_iter()
                .map(|h| {
                    let highlights = build_centered_highlights(&h.text, trimmed_q, &terms);
                    json!({
                        "file": h.file,
                        "part_num": h.part_num,
                        "file_index": h.file_index,
                        "role": h.role,
                        "highlights": highlights,
                    })
                })
                .collect();
            json!({
                "session_key": s.session_key,
                "tool": s.tool,
                "base_sid": s.base_sid,
                "space": s.space,
                "title": s.title,
                "summary": s.summary,
                "msg_count": s.msg_count,
                "part_count": s.part_count,
                "latest_date": s.latest_date,
                "latest_mtime": s.latest_mtime,
                "distilled_count": distilled,
                "rank_score": s.rank_score,
                "match_count": s.match_count,
                "hits": hits_json,
            })
        })
        .collect();

    Ok((
        200,
        json!({
            "query": trimmed_q,
            "scope": opts.scope.as_str(),
            "sort": opts.sort.as_str(),
            "total_sessions": total_sessions,
            "total_matched_sessions": total_sessions,
            "total_matches": total_matches,
            "incomplete": incomplete,
            "items": items,
            "next_cursor": next_cursor,
            "indexing": indexing,
        }),
    ))
}

/// `GET /api/v2/sessions/search`（或 `?status=1|true` 透传索引状态，兼容只配置单路由的远端接入）
pub(crate) async fn sessions_v2_search_api(
    headers: HeaderMap,
    uri: Uri,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let allowed_spaces = match resolve_session_read_spaces(
        &headers,
        &uri,
        q.get("space").map(String::as_str),
        q.get("scope_spaces").map(String::as_str),
    ) {
        Ok(sp) => sp,
        Err((status, val)) => return (status, Json(val)).into_response(),
    };

    if matches!(
        q.get("status").map(|s| s.trim()),
        Some("1" | "true" | "TRUE")
    ) {
        return status_response(allowed_spaces).await;
    }

    if let Some(export_key) = q.get("export_key").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        let opts = parse_export_opts(&q);
        return export_response(allowed_spaces, export_key.to_string(), opts).await;
    }

    let query_text = q.get("q").cloned().unwrap_or_default();
    let q_chars = query_text.trim().chars().count();
    if q_chars == 0 || q_chars > 256 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "检索关键词不能为空且不超过 256 字"})),
        )
            .into_response();
    }
    let scope = match SearchScope::parse(q.get("scope").map(String::as_str)) {
        Ok(s) => s,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response(),
    };
    let sort = match SearchSort::parse(q.get("sort").map(String::as_str)) {
        Ok(s) => s,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response(),
    };
    let raw_since = q.get("since").cloned();
    let now_secs = now_unix_secs() as i64;
    let since_ts = match parse_since_secs(raw_since.as_deref(), now_secs) {
        Ok(ts) => ts,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response(),
    };
    let fresh = matches!(
        q.get("fresh").map(|s| s.trim()),
        Some("1" | "true" | "TRUE")
    );
    let limit = q
        .get("limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(20)
        .clamp(1, 50);
    let tool = q.get("tool").cloned();
    let cursor = q.get("cursor").cloned();

    spawn_kernel_db_task(fresh, move |conn, inbox| {
        if fresh {
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(5_000);
            while std::time::Instant::now() < deadline {
                if backfill_session_messages_batch(conn, inbox, 25)? == 0 {
                    break;
                }
            }
        }
        query_sessions_search(
            conn,
            &SessionSearchQuery {
                allowed_spaces: allowed_spaces.as_deref(),
                raw_q: &query_text,
                tool: tool.as_deref(),
                scope,
                sort,
                raw_since: raw_since.as_deref(),
                since_ts,
                limit,
                cursor: cursor.as_deref(),
            },
        )
    })
    .await
}

async fn status_response(allowed_spaces: Option<Vec<String>>) -> Response {
    spawn_kernel_db_task(false, move |conn, _| {
        let v = query_sessions_status(conn, allowed_spaces.as_deref())?;
        Ok((200, v))
    })
    .await
}

/// `GET /api/v2/sessions/status`
pub(crate) async fn sessions_v2_status_api(
    headers: HeaderMap,
    uri: Uri,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let allowed_spaces = match resolve_session_read_spaces(
        &headers,
        &uri,
        q.get("space").map(String::as_str),
        q.get("scope_spaces").map(String::as_str),
    ) {
        Ok(sp) => sp,
        Err((status, val)) => return (status, Json(val)).into_response(),
    };
    status_response(allowed_spaces).await
}

#[cfg(test)]
mod session_index_tests {
    use super::*;

    struct TempDir(std::path::PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "st_sidx_{tag}_{}_{}",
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

    #[test]
    fn split_base_sid_and_part_cases() {
        assert_eq!(split_base_sid_and_part("abc-123"), ("abc-123".into(), 1));
        assert_eq!(
            split_base_sid_and_part("11111111-2222-4333-8444-555555555555-p2"),
            ("11111111-2222-4333-8444-555555555555".into(), 2)
        );
        assert_eq!(
            split_base_sid_and_part("rollout-2026-12-09-p10"),
            ("rollout-2026-12-09".into(), 10)
        );
        assert_eq!(split_base_sid_and_part("-p2"), ("-p2".into(), 1));
        assert_eq!(split_base_sid_and_part("foo-p0"), ("foo-p0".into(), 1));
    }

    #[test]
    fn extract_session_title_skips_short_filler_and_strips_tags() {
        let msgs = vec![
            json!({"role": "user", "content": "嗯"}),
            json!({"role": "assistant", "content": "你好，请问要做什么？"}),
            json!({"role": "user", "content": "<USER_REQUEST>\n  如何优化 session 列表与 Markdown 展示  \n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nOS: mac\n</ADDITIONAL_METADATA>"}),
        ];
        assert_eq!(
            extract_session_title(&msgs, "fallback"),
            "如何优化 session 列表与 Markdown 展示"
        );

        let only_short = vec![json!({"role": "user", "content": "继续"})];
        assert_eq!(extract_session_title(&only_short, "fallback"), "继续");

        let no_user = vec![json!({"role": "assistant", "content": "系统消息"})];
        assert_eq!(extract_session_title(&no_user, "fallback-sid"), "fallback-sid");
    }

    #[test]
    fn upsert_and_aggregate_merges_multipart_sessions_and_preserves_order() {
        let conn = Connection::open_in_memory().unwrap();
        upsert_session_part(
            &conn,
            &SessionPartUpsert {
                file: "2026-12-09-session-codex-s1-a.md",
                tool: "codex",
                session_id: "rollout-long-uuid",
                space: "sp_shutong",
                date: "2026-12-09",
                title: "第一段用户提问标题",
                summary: "",
                msg_count: 50,
                size_bytes: 12000,
                mtime: 1000,
            },
        )
        .unwrap();
        upsert_session_part(
            &conn,
            &SessionPartUpsert {
                file: "2026-12-09-session-codex-s1-b.md",
                tool: "codex",
                session_id: "rollout-long-uuid-p2",
                space: "sp_shutong",
                date: "2026-12-09",
                title: "第二段首条提问",
                summary: "AI 阶段摘要",
                msg_count: 18,
                size_bytes: 5400,
                mtime: 1200,
            },
        )
        .unwrap();

        let list = query_sessions_list(&conn, None, None, None, None, 20, 0, None, None).unwrap();
        assert_eq!(list["total"], 1);
        let item = &list["items"][0];
        assert_eq!(item["session_key"], "codex:rollout-long-uuid");
        assert_eq!(item["title"], "第一段用户提问标题");
        assert_eq!(item["summary"], "AI 阶段摘要");
        assert_eq!(item["msg_count"], 68);
        assert_eq!(item["part_count"], 2);
        assert_eq!(item["total_size"], 17400);
        assert_eq!(item["space"], "sp_shutong");
        assert_eq!(item["parts"][0]["part_num"], 1);
        assert_eq!(item["parts"][1]["part_num"], 2);
    }

    #[test]
    fn sync_from_inbox_backfills_once_and_skips_unchanged_and_prunes_deleted() {
        let tmp = TempDir::new("sync");
        let inbox = tmp.0.join("inbox");
        std::fs::create_dir_all(&inbox).unwrap();
        let f1 = inbox.join("2026-12-09-session-antigravity-abc123.md");
        std::fs::write(
            &f1,
            "---\nsource: session_antigravity\ntype: session\ndate: 2026-12-09\nspace: sp_work\norigin: \"antigravity:abc123\"\n---\n\n# antigravity 会话 abc123\n\n## 👤 user\n请帮忙排查会话展示问题\n\n## 🤖 assistant\n好的，先看后端接口\n",
        )
        .unwrap();

        let mut conn = Connection::open_in_memory().unwrap();
        let n1 = sync_session_index_from_inbox(&mut conn, &inbox, true).unwrap();
        assert_eq!(n1, 1);
        let n2 = sync_session_index_from_inbox(&mut conn, &inbox, true).unwrap();
        assert_eq!(n2, 0, "未变化文件第二次同步不得重复解析");

        let list = query_sessions_list(&conn, None, None, None, None, 10, 0, None, None).unwrap();
        assert_eq!(list["total"], 1);
        assert_eq!(list["items"][0]["title"], "请帮忙排查会话展示问题");
        assert_eq!(list["items"][0]["space"], "sp_work");

        std::fs::remove_file(&f1).unwrap();
        let _ = sync_session_index_from_inbox(&mut conn, &inbox, true).unwrap();
        let list_after = query_sessions_list(&conn, None, None, None, None, 10, 0, None, None).unwrap();
        assert_eq!(list_after["total"], 0, "删除磁盘文件后索引须同步清理");
    }

    #[test]
    fn sessions_v2_list_and_detail_query_filters_and_merges_messages() {
        let tmp = TempDir::new("detail");
        let inbox = tmp.0.join("inbox");
        std::fs::create_dir_all(&inbox).unwrap();

        let p1 = "2026-12-09-session-zcode-sess1.md";
        let p2 = "2026-12-09-session-zcode-sess1-p2.md";
        std::fs::write(
            inbox.join(p1),
            "---\nsource: session_zcode\ntype: session\ndate: 2026-12-09\norigin: \"zcode:sess1\"\n---\n\n## 👤 user\n第一段问题：代码怎么组织\n\n## 🤖 assistant\n第一段回答内容\n",
        )
        .unwrap();
        std::fs::write(
            inbox.join(p2),
            "---\nsource: session_zcode\ntype: session\ndate: 2026-12-09\norigin: \"zcode:sess1-p2\"\n---\n\n## 👤 user\n第二段追问：测试怎么跑\n\n## 🤖 assistant\n第二段回答：cargo test\n",
        )
        .unwrap();

        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, text TEXT);
             CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, type TEXT, status TEXT, source_ref TEXT);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO chunks(file, text) VALUES(?, 'chunk1'), (?, 'chunk2')",
            params![p1, p2],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO memories(id, title, type, status, source_ref) VALUES('m1', '提炼记忆1', 'fact', 'active', ?)",
            [format!("corpus/inbox/{p2}")],
        )
        .unwrap();

        upsert_session_part(
            &conn,
            &SessionPartUpsert {
                file: p1,
                tool: "zcode",
                session_id: "sess1",
                space: "default",
                date: "2026-12-09",
                title: "第一段问题：代码怎么组织",
                summary: "",
                msg_count: 2,
                size_bytes: 100,
                mtime: 100,
            },
        )
        .unwrap();
        upsert_session_part(
            &conn,
            &SessionPartUpsert {
                file: p2,
                tool: "zcode",
                session_id: "sess1-p2",
                space: "default",
                date: "2026-12-09",
                title: "第二段追问：测试怎么跑",
                summary: "",
                msg_count: 2,
                size_bytes: 110,
                mtime: 200,
            },
        )
        .unwrap();

        // 关键词与空间权限验证
        let hit = query_sessions_list(&conn, None, Some("zcode"), None, Some("组织"), 20, 0, None, None).unwrap();
        assert_eq!(hit["total"], 1);
        let denied = query_sessions_list(&conn, Some(&["other_space".into()]), None, None, None, 20, 0, None, None).unwrap();
        assert_eq!(denied["total"], 0);

        let (code_deny, _) =
            query_session_detail(&conn, &inbox, "zcode:sess1", Some(&["other_space".into()])).unwrap();
        assert_eq!(code_deny, 403);

        let (code, detail) = query_session_detail(&conn, &inbox, "zcode:sess1", None).unwrap();
        assert_eq!(code, 200);
        assert_eq!(detail["msg_count"], 4);
        assert_eq!(detail["chunks"], 2);
        assert_eq!(detail["distilled"], 1);
        assert_eq!(detail["messages"][0]["file"], p1);
        assert_eq!(detail["messages"][0]["file_index"], 0);
        assert_eq!(detail["messages"][2]["file"], p2);
        assert_eq!(detail["messages"][2]["file_index"], 0);
        assert_eq!(detail["messages"][2]["global_index"], 2);
    }

    #[test]
    fn nmem_origin_uri_and_bold_turn_messages_and_frontmatter_title_work() {
        let tmp = TempDir::new("nmem");
        let inbox = tmp.0.join("inbox");
        std::fs::create_dir_all(&inbox).unwrap();
        let f = "2026-09-26-session-nmem-zcode-sess_00000001-0001.md";
        std::fs::write(
            inbox.join(f),
            "---\nsource: session_nmem\ntype: session\ndate: 2026-09-26\norigin: nmem://thread/zcode-sess_00000001\ntitle: 索引同步排查记录\ntool_src: zcode\n---\n\n# 索引同步排查记录\n\n**[1] user**\n\n索引同步排查记录\n\n**[2] assistant**\n\n答案：crystallized_from 占 99%。\n",
        )
        .unwrap();

        let mut conn = Connection::open_in_memory().unwrap();
        // 先预埋一条模拟 遗留脏行（含 //thread/ 与 msg_count=0），验证自动自愈
        ensure_session_index_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO session_index_parts
             (file, session_key, tool, base_sid, part_num, space, date, title, summary, msg_count, size_bytes, mtime)
             VALUES (?, 'nmem://thread/zcode-sess_00000001', 'nmem', '//thread/zcode-sess_00000001', 1, 'default', '2026-09-26', 'bad', '', 0, 10, 1)",
            [f],
        )
        .unwrap();

        let synced = sync_session_index_from_inbox(&mut conn, &inbox, false).unwrap();
        assert_eq!(synced, 1, "脏行自愈须绕过冷却重新解析写入");

        let list = query_sessions_list(&conn, None, Some("nmem"), None, None, 10, 0, None, None).unwrap();
        assert_eq!(list["total"], 1);
        let it = &list["items"][0];
        assert_eq!(it["session_key"], "nmem:zcode-sess_00000001");
        assert_eq!(it["base_sid"], "zcode-sess_00000001");
        assert_eq!(it["title"], "索引同步排查记录");
        assert_eq!(it["msg_count"], 2);

        let (code, detail) =
            query_session_detail(&conn, &inbox, "nmem:zcode-sess_00000001", None).unwrap();
        assert_eq!(code, 200);
        assert_eq!(detail["msg_count"], 2);
        assert_eq!(detail["messages"][0]["role"], "user");
        assert_eq!(detail["messages"][1]["role"], "assistant");
    }

    #[test]
    fn extract_session_title_skips_environment_context_and_compaction_preamble() {
        let msgs = vec![
            json!({"role": "user", "content": "<environment_context>\n  <cwd>/Users/x/repo</cwd>\n</environment_context>\n\n真正的第一个业务问题是什么"}),
        ];
        assert_eq!(
            extract_session_title(&msgs, "fallback"),
            "真正的第一个业务问题是什么"
        );

        let recommended = vec![
            json!({"role": "user", "content": "<recommended_plugins>\n- foo\n</recommended_plugins>\n\n请帮忙定位网关超时问题"}),
        ];
        assert_eq!(
            extract_session_title(&recommended, "fallback"),
            "请帮忙定位网关超时问题"
        );

        let compacted = vec![
            json!({"role": "user", "content": "This session is being continued from a previous conversation that ran out of context."}),
            json!({"role": "assistant", "content": "收到"}),
            json!({"role": "user", "content": "继续排查索引增量同步问题"}),
        ];
        assert_eq!(
            extract_session_title(&compacted, "fallback"),
            "继续排查索引增量同步问题"
        );
    }

    #[test]
    fn keyset_cursor_pagination_handles_equal_mtime_without_duplicates() {
        let conn = Connection::open_in_memory().unwrap();
        let rows = [
            ("f1.md", "s_a", 100u64),
            ("f2.md", "s_b", 200u64),
            ("f3.md", "s_c", 200u64),
            ("f4.md", "s_d", 200u64),
            ("f5.md", "s_e", 300u64),
        ];
        for (file, sid, mtime) in rows {
            upsert_session_part(
                &conn,
                &SessionPartUpsert {
                    file,
                    tool: "codex",
                    session_id: sid,
                    space: "default",
                    date: "2026-12-09",
                    title: sid,
                    summary: "",
                    msg_count: 1,
                    size_bytes: 50,
                    mtime,
                },
            )
            .unwrap();
        }

        let mut seen: Vec<String> = vec![];
        let mut bm: Option<i64> = None;
        let mut bk: Option<String> = None;
        loop {
            let page = query_sessions_list(&conn, None, None, None, None, 2, 0, bm, bk.as_deref()).unwrap();
            assert_eq!(page["total"], 5);
            for it in page["items"].as_array().unwrap() {
                seen.push(it["session_key"].as_str().unwrap().to_string());
            }
            if page["next_cursor"].is_null() {
                break;
            }
            bm = page["next_cursor"]["before_mtime"].as_i64();
            bk = page["next_cursor"]["before_key"].as_str().map(str::to_string);
        }
        assert_eq!(
            seen,
            vec!["codex:s_e", "codex:s_d", "codex:s_c", "codex:s_b", "codex:s_a"]
        );
    }

    #[test]
    fn sync_prunes_orphan_session_key_when_file_changes_key() {
        let tmp = TempDir::new("orphan");
        let inbox = tmp.0.join("inbox");
        std::fs::create_dir_all(&inbox).unwrap();
        let file_path = inbox.join("2026-12-09-session-codex-item1.md");
        std::fs::write(
            &file_path,
            "---\nsource: session_codex\ntype: session\ndate: 2026-12-09\norigin: \"codex:old_key\"\n---\n\n## 👤 user\n初始问题排查\n",
        )
        .unwrap();

        let mut conn = Connection::open_in_memory().unwrap();
        assert_eq!(sync_session_index_from_inbox(&mut conn, &inbox, true).unwrap(), 1);
        assert_eq!(
            query_sessions_list(&conn, None, None, None, None, 10, 0, None, None).unwrap()["total"],
            1
        );

        // 重写同文件为新 origin 且保证 size 变化
        std::fs::write(
            &file_path,
            "---\nsource: session_codex\ntype: session\ndate: 2026-12-09\norigin: \"codex:new_key_updated\"\n---\n\n## 👤 user\n修改后的新会话标识问题\n",
        )
        .unwrap();
        assert_eq!(sync_session_index_from_inbox(&mut conn, &inbox, true).unwrap(), 1);

        let list = query_sessions_list(&conn, None, None, None, None, 10, 0, None, None).unwrap();
        assert_eq!(list["total"], 1, "旧孤儿 session_key 必须清理，不得残留两条");
        assert_eq!(list["items"][0]["session_key"], "codex:new_key_updated");
    }

    #[test]
    fn detail_query_accepts_slash_in_legacy_key_without_400() {
        assert!(validate_session_key("nmem://thread/zcode-sess_123"));
        assert!(validate_session_key("codex:rollout-abc"));
        assert!(!validate_session_key("   "));
        assert!(!validate_session_key("bad\0key"));
    }

    fn test_search_simple(
        conn: &Connection,
        allowed_spaces: Option<&[String]>,
        q: &str,
        scope: SearchScope,
        sort: SearchSort,
        limit: usize,
        cursor: Option<&str>,
    ) -> Result<(u16, Value), String> {
        query_sessions_search(
            conn,
            &SessionSearchQuery {
                allowed_spaces,
                raw_q: q,
                tool: None,
                scope,
                sort,
                raw_since: None,
                since_ts: None,
                limit,
                cursor,
            },
        )
    }

    #[test]
    fn fts_search_handles_zh_and_code_identifiers() {
        let tmp = TempDir::new("fts_zh_id");
        let inbox = tmp.0.join("inbox");
        std::fs::create_dir_all(&inbox).unwrap();
        std::fs::write(
            inbox.join("2026-12-10-session-codex-alpha.md"),
            "---\nsource: session_codex\ntype: session\ndate: 2026-12-10\norigin: \"codex:alpha\"\n---\n\n## 👤 user\n请帮我排查 GET /api/v2/sessions/search 返回 ERR_CONNECTION_RESET 的问题。\n\n## 🤖 assistant\n已定位是 SessionConversationView 组件未自动展开导致。\n",
        )
        .unwrap();

        let mut conn = Connection::open_in_memory().unwrap();
        sync_session_index_from_inbox(&mut conn, &inbox, true).unwrap();

        let (st, r1) = test_search_simple(&conn, None, "ERR_CONNECTION_RESET", SearchScope::All, SearchSort::Relevance, 20, None).unwrap();
        assert_eq!(st, 200);
        assert_eq!(r1["total_sessions"], 1);
        assert_eq!(r1["total_matched_sessions"], 1);
        assert!(r1["items"][0]["rank_score"].as_i64().unwrap() > 0);

        let (_, r2) = test_search_simple(&conn, None, "SessionConversationView", SearchScope::All, SearchSort::Relevance, 20, None).unwrap();
        assert_eq!(r2["total_sessions"], 1);

        let (_, r3) = test_search_simple(&conn, None, "/api/v2/sessions/search", SearchScope::All, SearchSort::Relevance, 20, None).unwrap();
        assert_eq!(r3["total_sessions"], 1);
    }

    #[test]
    fn fts_search_sanitizes_injection_tokens() {
        let mut conn = Connection::open_in_memory().unwrap();
        upsert_session_part_with_messages(
            &mut conn,
            &SessionPartUpsert {
                file: "2026-12-10-session-codex-safe.md",
                tool: "codex",
                session_id: "safe1",
                space: "default",
                date: "2026-12-10",
                title: "安全测试",
                summary: "",
                msg_count: 1,
                size_bytes: 60,
                mtime: 1000,
            },
            Some(&[json!({"role": "user", "content": "排查 foo:bar NEAR(1,2) OR NOT 异常"})]),
        )
        .unwrap();

        for bad_q in [
            "NEAR/5 foo:bar (a OR b)* ^title",
            "\"\"\" OR AND NOT",
            "!!! ??? ...",
        ] {
            let (st, res) = test_search_simple(&conn, None, bad_q, SearchScope::All, SearchSort::Relevance, 20, None).unwrap();
            assert_eq!(st, 200, "查询 {bad_q} 不得因 FTS5 语法报错: {res}");
        }
    }

    #[test]
    fn fts_search_respects_user_scope_and_space_isolation() {
        let mut conn = Connection::open_in_memory().unwrap();
        upsert_session_part_with_messages(
            &mut conn,
            &SessionPartUpsert {
                file: "2026-12-10-session-codex-u1.md",
                tool: "codex",
                session_id: "u1",
                space: "work",
                date: "2026-12-10",
                title: "work 会话",
                summary: "",
                msg_count: 2,
                size_bytes: 100,
                mtime: 1000,
            },
            Some(&[
                json!({"role": "user", "content": "用户提问包含 deploy_alpha_keyword"}),
                json!({"role": "assistant", "content": "助手回复包含 only_assistant_secret"}),
            ]),
        )
        .unwrap();
        upsert_session_part_with_messages(
            &mut conn,
            &SessionPartUpsert {
                file: "2026-12-10-session-codex-u2.md",
                tool: "codex",
                session_id: "u2",
                space: "personal",
                date: "2026-12-10",
                title: "personal 会话",
                summary: "",
                msg_count: 1,
                size_bytes: 80,
                mtime: 1100,
            },
            Some(&[
                json!({"role": "user", "content": "个人空间也有 deploy_alpha_keyword"}),
            ]),
        )
        .unwrap();

        let (_, r_user_miss) = test_search_simple(
            &conn,
            Some(&["work".to_string()]),
            "only_assistant_secret",
            SearchScope::User,
            SearchSort::Relevance,
            20,
            None,
        )
        .unwrap();
        assert_eq!(r_user_miss["total_sessions"], 0);

        let (_, r_space) = test_search_simple(
            &conn,
            Some(&["work".to_string()]),
            "deploy_alpha_keyword",
            SearchScope::User,
            SearchSort::Relevance,
            20,
            None,
        )
        .unwrap();
        assert_eq!(r_space["total_sessions"], 1);
        assert_eq!(r_space["items"][0]["session_key"], "codex:u1");
    }

    #[test]
    fn fts_search_deletes_sync_pruned_files_and_guards_mtime() {
        let tmp = TempDir::new("fts_delete_mtime");
        let inbox = tmp.0.join("inbox");
        std::fs::create_dir_all(&inbox).unwrap();
        let fpath = inbox.join("2026-12-10-session-codex-del1.md");
        std::fs::write(
            &fpath,
            "---\nsource: session_codex\ntype: session\ndate: 2026-12-10\norigin: \"codex:del1\"\n---\n\n## 👤 user\nunique_vanishing_token 排查\n",
        )
        .unwrap();

        let mut conn = Connection::open_in_memory().unwrap();
        sync_session_index_from_inbox(&mut conn, &inbox, true).unwrap();
        assert_eq!(
            test_search_simple(&conn, None, "unique_vanishing_token", SearchScope::All, SearchSort::Relevance, 20, None)
                .unwrap()
                .1["total_sessions"],
            1
        );

        let new_time = PreparedMessage {
            role: "user".to_string(),
            text: "newer_live_ingest_token".to_string(),
            text_truncated: false,
            identifiers: "newer_live_ingest_token".to_string(),
            zh_tokens: String::new(),
        };
        let stale = PreparedMessage {
            role: "user".to_string(),
            text: "stale_backfill_token".to_string(),
            text_truncated: false,
            identifiers: "stale_backfill_token".to_string(),
            zh_tokens: String::new(),
        };
        let tx = conn.transaction().unwrap();
        assert!(replace_file_messages_tx(&tx, "codex:del1", "race.md", 1, 500, &[new_time]).unwrap());
        assert!(!replace_file_messages_tx(&tx, "codex:del1", "race.md", 1, 400, &[stale]).unwrap());
        tx.commit().unwrap();

        std::fs::remove_file(&fpath).unwrap();
        sync_session_index_from_inbox(&mut conn, &inbox, true).unwrap();
        assert_eq!(
            test_search_simple(&conn, None, "unique_vanishing_token", SearchScope::All, SearchSort::Relevance, 20, None)
                .unwrap()
                .1["total_sessions"],
            0
        );
    }

    #[test]
    fn fts_search_cursor_pagination_and_relative_since_stability() {
        let mut conn = Connection::open_in_memory().unwrap();
        let now = 1_765_000_000i64;
        for i in 1..=5u64 {
            upsert_session_part_with_messages(
                &mut conn,
                &SessionPartUpsert {
                    file: &format!("2026-12-10-session-codex-pg{i}.md"),
                    tool: "codex",
                    session_id: &format!("pg{i}"),
                    space: "default",
                    date: "2026-12-10",
                    title: &format!("分页测试 {i}"),
                    summary: "",
                    msg_count: 1,
                    size_bytes: 60,
                    mtime: (now as u64) - 100 + i,
                },
                Some(&[json!({"role": "user", "content": "shared_cursor_probe 调试"})]),
            )
            .unwrap();
        }

        // 第 1 页在 T1 解析 since=24h，第 2 页在 T1+120s 翻页：游标不得因时间推进而 400 失效
        let since_ts_t1 = parse_since_secs(Some("24h"), now).unwrap();
        let since_ts_t2 = parse_since_secs(Some("24h"), now + 120).unwrap();
        assert_ne!(since_ts_t1, since_ts_t2);

        let (st1, p1) = query_sessions_search(
            &conn,
            &SessionSearchQuery {
                allowed_spaces: None,
                raw_q: "shared_cursor_probe",
                tool: None,
                scope: SearchScope::All,
                sort: SearchSort::Recent,
                raw_since: Some("24h"),
                since_ts: since_ts_t1,
                limit: 2,
                cursor: None,
            },
        )
        .unwrap();
        assert_eq!(st1, 200);
        assert_eq!(p1["sort"], "newest");
        assert_eq!(p1["total_sessions"], 5);
        let cur1 = p1["next_cursor"].as_str().unwrap().to_string();

        // 游标换用不同 query 时必须返回 400
        let (st_bad, _) = test_search_simple(&conn, None, "other_query", SearchScope::All, SearchSort::Recent, 2, Some(&cur1)).unwrap();
        assert_eq!(st_bad, 400);

        let mut keys = Vec::new();
        let mut cur: Option<String> = None;
        let mut tick = 0i64;
        loop {
            let cur_since = parse_since_secs(Some("24h"), now + tick * 60).unwrap();
            let (st_page, page) = query_sessions_search(
                &conn,
                &SessionSearchQuery {
                    allowed_spaces: None,
                    raw_q: "shared_cursor_probe",
                    tool: None,
                    scope: SearchScope::All,
                    sort: SearchSort::Recent,
                    raw_since: Some("24h"),
                    since_ts: cur_since,
                    limit: 2,
                    cursor: cur.as_deref(),
                },
            )
            .unwrap();
            assert_eq!(st_page, 200, "相对时间 24h 跨秒翻页必须保持 200: {page}");
            for item in page["items"].as_array().unwrap() {
                keys.push(item["session_key"].as_str().unwrap().to_string());
            }
            match page["next_cursor"].as_str() {
                Some(c) => {
                    cur = Some(c.to_string());
                    tick += 1;
                }
                None => break,
            }
        }
        assert_eq!(
            keys,
            vec!["codex:pg5", "codex:pg4", "codex:pg3", "codex:pg2", "codex:pg1"]
        );
    }

    #[test]
    fn fts_search_status_and_backfill_batch_preserve_spaces() {
        let tmp = TempDir::new("fts_backfill");
        let inbox = tmp.0.join("inbox");
        std::fs::create_dir_all(&inbox).unwrap();
        std::fs::write(
            inbox.join("2026-12-10-session-codex-bf1.md"),
            "---\nsource: session_codex\ntype: session\ndate: 2026-12-10\nspace: team_a\norigin: \"codex:bf1\"\n---\n\n## 👤 user\n历史回填测试 bf_keyword_one\n",
        )
        .unwrap();

        let mut conn = Connection::open_in_memory().unwrap();
        upsert_session_part(
            &conn,
            &SessionPartUpsert {
                file: "2026-12-10-session-codex-bf1.md",
                tool: "codex",
                session_id: "bf1",
                space: "team_a",
                date: "2026-12-10",
                title: "历史回填",
                summary: "",
                msg_count: 1,
                size_bytes: 120,
                mtime: 900,
            },
        )
        .unwrap();

        let st_before = query_sessions_status(&conn, Some(&["team_a".to_string()])).unwrap();
        assert_eq!(st_before["enabled"], true);
        assert_eq!(st_before["pending_backfill_parts"], 1);
        assert_eq!(st_before["ready"], false);
        assert_eq!(st_before["phase"], "backfilling");
        let st_other = query_sessions_status(&conn, Some(&["default".to_string()])).unwrap();
        assert_eq!(st_other["pending_backfill_parts"], 0);
        assert_eq!(st_other["phase"], "current");

        let done = backfill_session_messages_batch(&mut conn, &inbox, 10).unwrap();
        assert_eq!(done, 1);

        let st_after = query_sessions_status(&conn, Some(&["team_a".to_string()])).unwrap();
        assert_eq!(st_after["pending_backfill_parts"], 0);
        assert_eq!(st_after["ready"], true);
        assert_eq!(st_after["phase"], "current");

        let (_, found) = test_search_simple(&conn, Some(&["team_a".to_string()]), "bf_keyword_one", SearchScope::All, SearchSort::Relevance, 20, None).unwrap();
        assert_eq!(found["total_sessions"], 1);
    }

    #[test]
    fn centered_highlights_emit_valid_char_slices_on_cjk_and_parse_since() {
        let text = format!("{}这里出现核心故障代码 timeout_retry 后需要重试{}", "背景".repeat(80), "结束".repeat(80));
        let terms = build_query_terms("timeout_retry");
        let hl = build_centered_highlights(&text, "timeout_retry", &terms);
        assert!(hl.iter().any(|seg| seg["match"] == true && seg["text"] == "timeout_retry"));

        let now = 1_765_000_000i64;
        assert_eq!(parse_since_secs(Some("24h"), now).unwrap(), Some(now - 86_400));
        assert_eq!(parse_since_secs(Some("7d"), now).unwrap(), Some(now - 7 * 86_400));
        assert!(parse_since_secs(Some("2026-12-01"), now).unwrap().unwrap() > 1_700_000_000);
        assert!(parse_since_secs(Some("bad_since"), now).is_err());
        assert!(parse_since_secs(Some("2026-12-十"), now).is_err());
    }

    #[test]
    fn resolve_spaces_enforces_principal_blocks_forged_scope_and_allows_all() {
        let res = resolve_spaces_inner(Some(vec!["work".to_string()]), None, Some("*,personal")).unwrap();
        assert_eq!(res, Some(vec!["work".to_string()]));

        let res_all = resolve_spaces_inner(Some(vec!["work".to_string(), "team".to_string()]), Some("all"), Some("default")).unwrap();
        assert_eq!(res_all, Some(vec!["work".to_string(), "team".to_string()]));

        let err = resolve_spaces_inner(Some(vec!["work".to_string()]), Some("personal"), None).unwrap_err();
        assert_eq!(err.0, StatusCode::FORBIDDEN);
    }

    #[test]
    fn fts_search_ranks_tier3_above_tier2_without_collision_and_counts_distilled_by_space() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE memories(
                id TEXT PRIMARY KEY,
                status TEXT DEFAULT 'active',
                source_ref TEXT DEFAULT '',
                space_id TEXT DEFAULT 'default'
            );",
        )
        .unwrap();
        upsert_session_part_with_messages(
            &mut conn,
            &SessionPartUpsert {
                file: "2026-12-10-session-codex-bm_low.md",
                tool: "codex",
                session_id: "bm_low",
                space: "default",
                date: "2026-12-10",
                title: "全词非连续分散命中",
                summary: "",
                msg_count: 1,
                size_bytes: 80,
                mtime: 1200,
            },
            Some(&[json!({"role": "user", "content": "先看 session_index.rs，中间隔着很多上下文后再看 结晶演进"})]),
        )
        .unwrap();
        upsert_session_part_with_messages(
            &mut conn,
            &SessionPartUpsert {
                file: "2026-12-10-session-codex-bm_high.md",
                tool: "codex",
                session_id: "bm_high",
                space: "default",
                date: "2026-12-10",
                title: "session_index.rs 结晶演进",
                summary: "",
                msg_count: 1,
                size_bytes: 120,
                mtime: 1000,
            },
            Some(&[json!({"role": "user", "content": "err in session_index.rs. 触发 结晶演进"})]),
        )
        .unwrap();
        conn.execute(
            "INSERT INTO memories (id, status, source_ref, space_id) VALUES
             ('m_match', 'active', 'corpus/inbox/2026-12-10-session-codex-bm_high.md', 'default'),
             ('m_other_space', 'active', 'corpus/inbox/2026-12-10-session-codex-bm_high.md', 'secret'),
             ('m_unrelated', 'active', 'corpus/inbox/2026-12-10-session-codex-other.md', 'default')",
            [],
        )
        .unwrap();

        let (st, res) = test_search_simple(&conn, Some(&["default".to_string()]), "session_index.rs 结晶演进", SearchScope::All, SearchSort::Relevance, 20, None).unwrap();
        assert_eq!(st, 200);
        let items = res["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["session_key"], "codex:bm_high", "Tier 3 精确命中必须严格高于 Tier 2: {res}");
        assert!(items[0]["rank_score"].as_i64().unwrap() >= 3_000_000_000);
        assert!(items[1]["rank_score"].as_i64().unwrap() < 3_000_000_000);
        assert_eq!(items[0]["distilled_count"], 1, "只计同空间匹配页文件的 active 记忆");

        let (_, r_file) = test_search_simple(&conn, None, "session_index.rs", SearchScope::All, SearchSort::Relevance, 20, None).unwrap();
        assert_eq!(r_file["total_sessions"], 2);
    }

    #[test]
    fn v3_redact_and_export_handoff_rename_and_delete_preserve_memories() {
        let fake_sk = ["sk", "-proj-", "1234567890abcdefgh"].concat();
        let fake_gh = ["github", "_pat_", "1234567890abcdefghij"].concat();
        let raw = format!(
            "Authorization: Bearer example-authorization-header.payload+1/2= \
             key={fake_sk} tok={fake_gh} \
             \"api_key\": \"secret_json_val\" password=\"pw12345\" \
             url=https://example.com/x?token=secret999&a=1 path=/Users/alice/code/app.rs bare=/Users/alice ip=192.168.1.42 \
             -----BEGIN {key_type} PRIVATE KEY-----\nexample-pem-body\n-----END RSA PRIVATE KEY-----",
            key_type = "RSA",
        );
        let red = redact_session_text(&raw);
        assert!(!red.contains("example-authorization-header"), "Authorization Bearer 不得截断泄漏: {red}");
        assert!(!red.contains("1234567890abcdefgh"), "{red}");
        assert!(!red.contains("secret_json_val"), "JSON api_key 不得泄漏: {red}");
        assert!(!red.contains("pw12345"), "quoted password 不得泄漏: {red}");
        assert!(!red.contains("secret999"), "{red}");
        assert!(!red.contains("/Users/alice"), "{red}");
        assert!(!red.contains("192.168.1.42"), "{red}");
        assert!(!red.contains("example-pem-body"), "PEM 私钥体不得泄漏: {red}");
        assert!(red.contains("~/code/app.rs"), "{red}");

        let tmp = TempDir::new("v3_gov_export");
        let inbox = tmp.0.join("inbox");
        std::fs::create_dir_all(&inbox).unwrap();
        let f1 = "2026-12-10-session-codex-gov1.md";
        std::fs::write(
            inbox.join(f1),
            "---\nsource: session_codex\ntype: session\ndate: 2026-12-10\norigin: \"codex:gov1\"\n---\n\n# codex 会话 gov1\n\n## 👤 user\n请检查 desktop/src/session_index.rs 里的 token=abc12345\n\n## 🤖 assistant\n已查明是 /Users/alice/workspace/shutong/desktop/src/lib.rs 导致。\n\n## 👤 user\n好的，继续修复。\n",
        )
        .unwrap();

        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, text TEXT, space_id TEXT DEFAULT 'default');
             CREATE TABLE session_import_ledger(session_key TEXT PRIMARY KEY, content_hash TEXT, file TEXT, imported_at TEXT, chunks INTEGER);
             CREATE TABLE ingest_ledger(file TEXT PRIMARY KEY, sig TEXT, updated_at TEXT);
             CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, type TEXT, status TEXT, source_ref TEXT, space_id TEXT DEFAULT 'default');
             INSERT INTO chunks(file, text) VALUES ('2026-12-10-session-codex-gov1.md', 'chunk text');
             INSERT INTO session_import_ledger VALUES ('codex:gov1:default', 'h1', '2026-12-10-session-codex-gov1.md', 'now', 1);
             INSERT INTO session_import_ledger VALUES ('codex:gov1-p2:default', 'h2', 'orphan-old-name.md', 'now', 1);
             INSERT INTO ingest_ledger VALUES ('2026-12-10-session-codex-gov1.md', 'sig1', 'now');
             INSERT INTO memories VALUES ('mem_keep1', '保留记忆结论A', 'decision', 'active', 'corpus/inbox/2026-12-10-session-codex-gov1.md', 'default');
             INSERT INTO memories VALUES ('mem_other_sp', '其他空间记忆B', 'decision', 'active', 'corpus/inbox/2026-12-10-session-codex-gov1.md', 'work');",
        )
        .unwrap();
        sync_session_index_from_inbox(&mut conn, &inbox, true).unwrap();

        // 0) 空间过滤测试：仅允许 default 空间时，memories 不得混入 work 空间记忆
        let (st_sp, det_default) = query_session_detail(&conn, &inbox, "codex:gov1", Some(&["default".to_string()])).unwrap();
        assert_eq!(st_sp, 200);
        let mems_sp = det_default["memories"].as_array().unwrap();
        assert_eq!(mems_sp.len(), 1);
        assert_eq!(mems_sp[0]["id"], "mem_keep1");

        // 1) 重命名持久化：重跑 sync_session_index_from_inbox 仍保留自定义标题；传空恢复
        let (st_r, res_r) = rename_session_on(&mut conn, "codex:gov1", "V3 治理与交接专项\n换行剥除").unwrap();
        assert_eq!(st_r, 200);
        assert_eq!(res_r["title"], "V3 治理与交接专项 换行剥除");
        sync_session_index_from_inbox(&mut conn, &inbox, true).unwrap();
        let (st_d, detail) = query_session_detail(&conn, &inbox, "codex:gov1", None).unwrap();
        assert_eq!(st_d, 200);
        assert_eq!(detail["title"], "V3 治理与交接专项 换行剥除");

        // 2) Handoff 与 JSON 导出（含已提炼记忆、路径抽取与脱敏）
        let handoff = build_session_export(&detail, "handoff", true, 1).unwrap();
        let h_txt = handoff["content"].as_str().unwrap();
        assert!(h_txt.contains("归档来源: Shutong（书童）"), "应标明 Shutong 来源: {h_txt}");
        assert!(h_txt.contains("search_sessions"), "应提示回查书童指引: {h_txt}");
        assert!(h_txt.contains("## 已提炼记忆结论"));
        assert!(h_txt.contains("保留记忆结论A"));
        assert!(h_txt.contains("session_index.rs"));
        assert!(h_txt.contains("## 初始诉求"));
        assert!(!h_txt.contains("abc12345"), "脱敏后不得泄露 query token: {h_txt}");
        assert!(!h_txt.contains("/Users/alice"), "脱敏后不得泄露本地家目录: {h_txt}");

        let exp_json = build_session_export(&detail, "json", true, 12).unwrap();
        assert_eq!(exp_json["format"], "json");
        assert!(exp_json["data"]["messages"].as_array().unwrap().len() == 3);

        // 恢复自动标题
        let (_, res_rst) = rename_session_on(&mut conn, "codex:gov1", "   ").unwrap();
        assert_ne!(res_rst["title"], "V3 治理与交接专项 换行剥除");

        // 3) 删除会话：清理盘上 .md、chunks、ledger、ingest_ledger、index 与 FTS5，但保留已提炼 L1 memories
        let (st_del, res_del) = delete_session_on(&mut conn, &inbox, "codex:gov1").unwrap();
        assert_eq!(st_del, 200);
        assert_eq!(res_del["files_removed"], 1);
        assert_eq!(res_del["chunks_removed"], 1);
        assert!(!inbox.join(f1).exists());
        assert!(!inbox.join(format!(".{f1}.deleting")).exists());
        let left_chunks: i64 = conn.query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0)).unwrap();
        let left_ledger: i64 = conn.query_row("SELECT COUNT(*) FROM session_import_ledger", [], |r| r.get(0)).unwrap();
        let left_ingest: i64 = conn.query_row("SELECT COUNT(*) FROM ingest_ledger", [], |r| r.get(0)).unwrap();
        let left_idx: i64 = conn.query_row("SELECT COUNT(*) FROM session_index", [], |r| r.get(0)).unwrap();
        let left_fts: i64 = conn.query_row("SELECT COUNT(*) FROM session_messages", [], |r| r.get(0)).unwrap();
        let kept_mem: i64 = conn.query_row("SELECT COUNT(*) FROM memories WHERE id='mem_keep1'", [], |r| r.get(0)).unwrap();
        assert_eq!((left_chunks, left_ledger, left_ingest, left_idx, left_fts, kept_mem), (0, 0, 0, 0, 0, 1));
    }

    #[test]
    fn t31_offload_bulky_tool_output_compresses_logs_and_keeps_verbatim_in_md() {
        let mut log_lines = vec!["Compiling shutong-kernel v0.6.238".to_string()];
        for i in 1..=30 {
            if i == 15 {
                log_lines.push("error[E0308]: mismatched types in session_index.rs".to_string());
            } else if i > 15 && i <= 25 {
                log_lines.push(format!("error[E0999]: secondary verbose diagnostic line {i} padded with extra context to verify strict 1150-char offload budget"));
            } else {
                log_lines.push(format!("   info line {i}: building module_{i:02} with verbose diagnostics padding text to exceed threshold"));
            }
        }
        log_lines.push("exit code: 101".to_string());
        let bulky = log_lines.join("\n");
        assert!(bulky.chars().count() > 1500);

        let detail = json!({
            "session_key": "codex:t31",
            "tool": "codex",
            "base_sid": "t31",
            "space": "default",
            "latest_date": "2026-12-28",
            "title": "Tool offload test",
            "summary": "",
            "msg_count": 2,
            "part_count": 1,
            "memories": [],
            "messages": [
                {"global_index": 1, "part_num": 1, "role": "user", "text": "Run cargo check"},
                {"global_index": 2, "part_num": 1, "role": "assistant", "text": bulky}
            ]
        });

        let handoff = build_session_export(&detail, "handoff", false, 12).unwrap();
        let h_txt = handoff["content"].as_str().unwrap();
        assert!(h_txt.contains("error[E0308]"), "diagnostic line must survive offload: {h_txt}");
        assert!(h_txt.contains("Tool output offloaded:"), "pointer must be present: {h_txt}");
        assert!(h_txt.contains("turn #2"));

        let md = build_session_export(&detail, "md", false, 12).unwrap();
        let md_txt = md["content"].as_str().unwrap();
        assert!(md_txt.contains("info line 10"), "md export must stay verbatim");
    }

    #[test]
    fn t51_offload_bulky_text_for_llm_handles_sections_fences_and_prose() {
        let mut log_lines = vec!["Compiling shutong-kernel v0.6.238".to_string()];
        for i in 1..=30 {
            if i == 20 {
                log_lines.push("error[E0308]: mismatched types in hook.rs".to_string());
            } else {
                log_lines.push(format!("   info line {i}: building crate_{i:02} with extra verbose padding to cross 1500 chars"));
            }
        }
        log_lines.push("exit code: 101".to_string());
        let bulky = log_lines.join("\n");

        // 1) Multi-turn session markdown: bulky section offloaded, prose section verbatim
        let session_md = format!(
            "# Session\n\n## 👤 User\nPlease check the build.\n\n## 🤖 Assistant\n{bulky}\n\n## 👤 User\nKeep normal prose untouched.\n"
        );
        let compacted_md = offload_bulky_text_for_llm(&session_md, 1);
        assert!(compacted_md.contains("[Tool output offloaded:"), "{compacted_md}");
        assert!(compacted_md.contains("turn #2]"), "{compacted_md}");
        assert!(compacted_md.contains("error[E0308]"), "{compacted_md}");
        assert!(compacted_md.contains("Keep normal prose untouched."), "{compacted_md}");
        assert!(!compacted_md.contains("info line 10"), "{compacted_md}");

        // 2) Fenced code block: offloaded inside fence while surrounding text remains
        let fenced = format!("Summary before\n```text\n{bulky}\n```\nSummary after");
        let compacted_fenced = offload_bulky_text_for_llm(&fenced, 1);
        assert!(compacted_fenced.contains("Summary before"));
        assert!(compacted_fenced.contains("Summary after"));
        assert!(compacted_fenced.contains("[Tool output offloaded:"));
        assert!(compacted_fenced.contains("error[E0308]"));

        // 3) Normal prose: byte-identical (even >1500 chars and >=25 lines with ## headings)
        let prose = "This is a normal architectural note without bulky logs.\nSecond line.";
        assert_eq!(offload_bulky_text_for_llm(prose, 1), prose);

        let long_prose = format!(
            "## Architecture\n{}",
            (1..=35)
                .map(|i| format!("Paragraph {i}: Shutong separates memory.db truth from kernel.db indexes for fast retrieval."))
                .collect::<Vec<_>>()
                .join("\n")
        );
        assert!(long_prose.chars().count() > 1500);
        assert_eq!(offload_bulky_text_for_llm(&long_prose, 1), long_prose);

        // 4) Mixed ## section with prose + fenced log, and ## inside fence does NOT split
        let mixed = format!(
            "## Build Report\nWe ran cargo check before merging.\n```log\n## ignored heading inside fence\n{bulky}\n```\nPlease review."
        );
        let compacted_mixed = offload_bulky_text_for_llm(&mixed, 1);
        assert!(compacted_mixed.contains("## Build Report"));
        assert!(compacted_mixed.contains("We ran cargo check before merging."));
        assert!(compacted_mixed.contains("Please review."));
        assert!(compacted_mixed.contains("[Tool output offloaded:"));
        assert!(compacted_mixed.contains("error[E0308]"));
    }

    #[test]
    fn t11_handoff_prioritizes_recent_paths_in_long_session() {
        let mut messages = Vec::new();
        for i in 1..=25 {
            messages.push(json!({
                "global_index": i,
                "part_num": 1,
                "role": "assistant",
                "text": format!("Reviewed src/early_{i:02}.rs during initial exploration.")
            }));
        }
        for i in 26..=32 {
            messages.push(json!({
                "global_index": i,
                "part_num": 1,
                "role": "user",
                "text": format!("Continue step {i}")
            }));
        }
        messages.push(json!({
            "global_index": 33,
            "part_num": 1,
            "role": "assistant",
            "text": "Updated apps/kernel/src/recent_fix.rs and apps/cli/src/new_hook.rs."
        }));
        let detail = json!({
            "session_key": "codex:long_paths",
            "tool": "codex",
            "base_sid": "long_paths",
            "space": "default",
            "latest_date": "2026-12-28",
            "title": "Long session path test",
            "summary": "",
            "msg_count": messages.len(),
            "part_count": 1,
            "memories": [],
            "messages": messages,
        });
        let handoff = build_session_export(&detail, "handoff", false, 4).unwrap();
        let txt = handoff["content"].as_str().unwrap();
        assert!(txt.contains("apps/kernel/src/recent_fix.rs"), "recent path missing: {txt}");
        assert!(txt.contains("apps/cli/src/new_hook.rs"), "recent path missing: {txt}");
        assert!(!txt.contains("src/early_01.rs"), "oldest turn-1 path should be evicted once capped at 20: {txt}");
    }

    #[test]
    fn t11_handoff_folds_consecutive_polling_heartbeats_and_preserves_substantive_turns() {
        let messages = vec![
            json!({"global_index": 1, "part_num": 1, "role": "user", "text": "开始发布 v0.6.238-beta.11"}),
            json!({"global_index": 2, "part_num": 1, "role": "user", "text": "等待你确认后继续"}),
            json!({"global_index": 3, "part_num": 1, "role": "assistant", "text": "已触发 publish-linux-draft，开始监控构建。"}),
            json!({"global_index": 4, "part_num": 1, "role": "assistant", "text": "等待 `linux-only-draft` 完成。"}),
            json!({"global_index": 5, "part_num": 1, "role": "assistant", "text": "仍在编译中，60 秒后复查。"}),
            json!({"global_index": 6, "part_num": 1, "role": "assistant", "text": "正在等待定时任务唤醒以复查构建。"}),
            json!({"global_index": 7, "part_num": 1, "role": "assistant", "text": "仍在排队中，继续轮询。"}),
            json!({"global_index": 8, "part_num": 1, "role": "assistant", "text": "build-linux-x64 已通过，正在上传产物。"}),
            json!({"global_index": 9, "part_num": 1, "role": "assistant", "text": "等待 finalize-draft 完成。"}),
            json!({"global_index": 10, "part_num": 1, "role": "assistant", "text": "仍在运行中，60 秒后复查。"}),
            json!({"global_index": 11, "part_num": 1, "role": "assistant", "text": "v0.6.238-beta.11 已正式发布并完成客户端升级。"}),
        ];
        let detail = json!({
            "session_key": "antigravity:hb_test",
            "tool": "antigravity",
            "base_sid": "hb_test",
            "space": "default",
            "latest_date": "2026-12-28",
            "title": "Heartbeat fold test",
            "summary": "",
            "msg_count": messages.len(),
            "part_count": 1,
            "memories": [],
            "messages": messages,
        });
        let handoff = build_session_export(&detail, "handoff", false, 4).unwrap();
        let txt = handoff["content"].as_str().unwrap();
        assert!(txt.contains("已折叠 #4–#7（4 条等待/轮询状态消息）"), "expected first run folded: {txt}");
        assert!(txt.contains("已折叠 #9–#10（2 条等待/轮询状态消息）"), "expected second run folded: {txt}");
        assert!(txt.contains("已折叠 6 条轮询状态"), "expected folded count in heading: {txt}");
        assert!(txt.contains("等待你确认后继续"), "user turns must never be folded: {txt}");
        assert!(txt.contains("build-linux-x64 已通过"), "milestone turn must be preserved: {txt}");
        assert!(txt.contains("v0.6.238-beta.11 已正式发布"), "final turn must be preserved: {txt}");
        assert!(!is_polling_heartbeat_turn("assistant", "请确认，我等待你的反馈。"));
        assert_eq!(select_handoff_start_index(&[], &[], 0), 0);
        let one_msg = vec![json!({"role": "user"})];
        let one_txt = vec!["hi".to_string()];
        assert_eq!(select_handoff_start_index(&one_msg, &one_txt, 0), 1);
    }

    #[test]
    fn prompt_cleaner_and_sync_meta_clean_dirty_titles_ghosts_and_bots() {
        let dir = TempDir::new("sync_meta_fix");
        let inbox = dir.0.join("corpus/inbox");
        std::fs::create_dir_all(&inbox).unwrap();
        let db_path = dir.0.join("kernel.db");
        let mut conn = Connection::open(&db_path).unwrap();
        ensure_session_index_schema(&conn).unwrap();

        // 1) clean_prompt_text 清洗 Codex/Orca/Antigravity 系统模板与多消息提取
        let raw_agents = "# AGENTS.md instructions for /repo\n\n<INSTRUCTIONS>\nsecret developer rules\n</INSTRUCTIONS>";
        let raw_files_wrap = "# Files mentioned by the user:\n\n## 日报.xlsx: /tmp/a.xlsx\n\n## My request:\n帮我整理本周日报";
        let raw_orca = "[Orca: your other chats active]\n<<<\nchat:123\n>>>\n帮我核实上周索引统计数据";
        let raw_ag_ctx = "<CONTEXT_SUMMARY>\nlong truncated summary\n</CONTEXT_SUMMARY>\n补齐100%界面风格";
        assert_eq!(clean_prompt_text(raw_agents), "");
        assert_eq!(clean_prompt_text(raw_files_wrap), "帮我整理本周日报");
        assert_eq!(clean_prompt_text(raw_orca), "帮我核实上周索引统计数据");
        assert_eq!(clean_prompt_text(raw_ag_ctx), "补齐100%界面风格");

        let msgs = vec![
            json!({"role": "user", "content": raw_agents}),
            json!({"role": "user", "content": raw_files_wrap}),
        ];
        assert_eq!(extract_session_title(&msgs, "fallback"), "帮我整理本周日报");

        // 2) infer_sid_from_md 优先读取 frontmatter session_id（防 -p2 丢片变成哈希残片）
        let mut fm = HashMap::new();
        fm.insert("origin".into(), "codex:rollout-2026--deadbeef".into());
        fm.insert("session_id".into(), "rollout-2026-12-16T01-uuid-p2".into());
        assert_eq!(
            infer_sid_from_md(&fm, "codex", "2026-12-16-session-codex-rollout-2026--deadbeef.md"),
            "rollout-2026-12-16T01-uuid-p2"
        );

        // 3) sync_session_meta_on 全链路治理：
        // zcode:z_root 接受原生标题
        // zcode:z_custom 已有手改标题 custom_title，不被覆盖
        // codex:c_dirty 标题是 # AGENTS.md...，重算为第 2 条真实用户提问
        // codex:rollout--uuid_real + 分裂幽灵 codex:rollout-2026-a1b2c3d4（清理幽灵）
        // pi:pi_bot（Orca bot 噪声）与 zcode:z_sub（传入 delete_keys）一并清理
        let write_part = |conn: &mut Connection, tool: &str, sid: &str, file: &str, title: &str, m: &[Value]| {
            std::fs::write(inbox.join(file), "---\n---\nbody\n").unwrap();
            upsert_session_part_with_messages(
                conn,
                &SessionPartUpsert {
                    file,
                    tool,
                    session_id: sid,
                    space: "default",
                    date: "2026-12-16",
                    title,
                    summary: "",
                    msg_count: m.len(),
                    size_bytes: 128,
                    mtime: 1000,
                },
                Some(m),
            )
            .unwrap();
        };

        write_part(&mut conn, "zcode", "z_root", "2026-12-16-session-zcode-z_root.md", "原始长首句", &[json!({"role":"user","content":"原始长首句问题详情"})]);
        write_part(&mut conn, "zcode", "z_custom", "2026-12-16-session-zcode-z_custom.md", "原题", &[json!({"role":"user","content":"某问题"})]);
        rename_session_on(&mut conn, "zcode:z_custom", "我的置顶名称").unwrap();
        write_part(
            &mut conn,
            "codex",
            "c_dirty",
            "2026-12-16-session-codex-c_dirty.md",
            "# AGENTS.md instructions <INSTRUCTIONS>",
            &msgs,
        );
        write_part(
            &mut conn,
            "codex",
            "rollout-2026-12-16-uuid_real",
            "2026-12-16-session-codex-rollout-2026-11223344.md",
            "真实主会话",
            &[json!({"role":"user","content":"真实主会话首问"})],
        );
        write_part(
            &mut conn,
            "codex",
            "rollout-2026-a1b2c3d4",
            "2026-12-16-session-codex-rollout-2026-deadbeef.md",
            "中间碎句",
            &[json!({"role":"user","content":"中间碎句内容"})],
        );
        write_part(
            &mut conn,
            "pi",
            "pi_bot",
            "2026-12-16-session-pi-pi_bot.md",
            "You are working inside Orca, a multi-agent IDE. Look around",
            &[json!({"role":"user","content":"You are working inside Orca, a multi-agent IDE. Task"})],
        );
        write_part(
            &mut conn,
            "zcode",
            "z_sub",
            "2026-12-16-session-zcode-z_sub.md",
            "子Agent任务",
            &[json!({"role":"user","content":"执行子任务"})],
        );

        let payload = json!({
            "dry_run": true,
            "titles": [
                {"key": "zcode:z_root", "title": "任务调度"},
                {"key": "zcode:z_custom", "title": "不该覆盖手改名"}
            ],
            "delete_keys": ["zcode:z_sub"]
        });
        let (st_dry, res_dry) = sync_session_meta_on(&mut conn, &inbox, &payload).unwrap();
        assert_eq!(st_dry, 200);
        assert_eq!(res_dry["deleted_noise"], 2, "dry-run 应命中 z_sub 与 pi_bot: {res_dry}");
        assert_eq!(res_dry["deleted_ghosts"], 1, "dry-run 应命中 rollout-2026-a1b2c3d4: {res_dry}");
        assert_eq!(res_dry["titles_updated"], 1);
        assert_eq!(res_dry["dirty_retitled"], 1);
        assert_eq!(res_dry["skipped_custom"], 1);

        let mut apply_payload = payload.clone();
        apply_payload["dry_run"] = json!(false);
        let (st_app, res_app) = sync_session_meta_on(&mut conn, &inbox, &apply_payload).unwrap();
        assert_eq!(st_app, 200);
        assert_eq!(res_app["deleted_total"], 3);

        assert_eq!(load_session_row(&conn, "zcode:z_root").unwrap().title, "任务调度");
        assert_eq!(load_session_row(&conn, "zcode:z_custom").unwrap().title, "我的置顶名称");
        assert_eq!(load_session_row(&conn, "codex:c_dirty").unwrap().title, "帮我整理本周日报");
        assert!(load_session_row(&conn, "codex:rollout-2026-12-16-uuid_real").is_some());
        assert!(load_session_row(&conn, "codex:rollout-2026-a1b2c3d4").is_none());
        assert!(load_session_row(&conn, "pi:pi_bot").is_none());
        assert!(load_session_row(&conn, "zcode:z_sub").is_none());
    }
}
