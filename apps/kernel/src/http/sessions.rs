//! 会话导入、自动扫描与回流 HTTP 处理函数（自 `lib.rs` 迁出，保持路由与响应契约不变）。

use crate::api_native::write_scope_spaces;
use crate::auth::{api_space_gate, identity_principal_of};
use crate::log::log_event;
use crate::session_scan::{
    self, extract_session_cwd, parse_session_all_by_tool, parse_session_by_tool,
    scan_tool_sessions, session_id_for_path, split_session_batches,
};
use crate::util::mem_db;
use crate::{ingest_session_markdown, session_import_allowed_path};

/// 按 cwd 查路由表并受允许空间集收口（纯查找，绝不落库/写日志）。
/// 命中返回 Some(space_id)；未命中或不在 allowed 内静默返回 None（不报错、不回显）。
pub(crate) fn resolve_session_route_space(cwd: Option<&str>, allowed: Option<&[String]>) -> Option<String> {
    let c = cwd.map(str::trim).filter(|s| !s.is_empty())?;
    let sid = crate::rules_api::route_space_for(&mem_db(), c)?;
    if allowed.map_or(true, |a| a.contains(&sid)) { Some(sid) } else { None }
}

/// I4+ ：会话写入落库空间解析：
/// 显式 space 永远优先于 cwd；
/// 未显式指定 space 且带 cwd 时：root 按路由表选空间（未命中回落 default）；
/// 身份/SCOPED 通道按路由表命中且在授权集内才用（否则静默回落 allowed[0]，不泄露未授权空间）；
/// 无 space 且无 cwd 时：行为与现状保持一致（身份→allowed[0]，root→default）。
pub(crate) fn session_write_space(headers: &axum::http::HeaderMap, uri: &axum::http::Uri,
    body: &serde_json::Value) -> Result<String, String> {
    let req_space = body["space"].as_str().map(str::trim).unwrap_or("");
    let cwd = body["cwd"].as_str().map(str::trim).filter(|s| !s.is_empty());
    match write_scope_spaces(headers, uri, body) {
        Some(allowed) => {
            if !req_space.is_empty() || cwd.is_none() {
                api_space_gate(req_space, &allowed)
            } else if allowed.is_empty() {
                api_space_gate("", &allowed)
            } else {
                Ok(resolve_session_route_space(cwd, Some(&allowed))
                    .unwrap_or_else(|| allowed[0].clone()))
            }
        }
        None => {
            if !req_space.is_empty() {
                Ok(req_space.to_string())
            } else if cwd.is_some() {
                Ok(resolve_session_route_space(cwd, None)
                    .unwrap_or_else(|| "default".to_string()))
            } else {
                Ok("default".to_string())
            }
        }
    }
}

/// 三 session handler 迁出（/ 纯结构
/// 搬移先例——adjudicate_plans_api/spaces_list_api 同款）升至 crate 级可测：
/// 会话写入空间透传/身份拒绝需编排级回归测试，serve 内嵌函数不可直达。函数体与
/// 路由表绑定零变化。
/// Stop 钩子一键入口：扫该 harness 最新会话 → 解析 → 入库（同会话文件名幂等，刷新安全）
/// I4 身份分支：身份 key 定性**拒**（运维动作最小暴露）——本端点扫**宿主** $HOME
/// 会话目录（读宿主文件系统+响应回带宿主绝对路径，受限身份观测表明/Users/... 外泄），
/// 属运维动作，viewer/editor 均不应触发；远端 Stop 钩子会话回流走 upload_session
///（skill.md 既有口径：远端会话文件不在主机上，远端扫描反而会误传主机会话）。
/// root/本机（identity_principal_of=None）保持原有行为（Stop 钩子本机链路照常）。
pub(crate) async fn session_autoimport_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String,String>>) -> axum::Json<serde_json::Value> {
    // ═══ ：session autoimport 暂停开关 ═══
    // 背景：eval/性能测量期间，宿主 Stop 钩子每轮自动 POST 本端点扫描落盘语料，
    // 并发更新期间测量会受到锁竞争影响。
    // 开关选 env 而非 config.json：测量窗是临时态，env 随进程即抛、免写盘免忘关
    //（项目 ST_* 环境变量惯例，ST_HOOK_LOCAL 同款判定式）。检查点在**自动链入口**
    //（本端点唯一消费者=Stop 钩子 + setup.rs 直连 curl，内核侧一处收口全覆盖）；
    // 手动导入（st-cli sessions import→session_import_api、upload_session→
    // session_upload_api）不检查不受影响。身份检查之前：静默窗是全局运维态，置位
    // 即整端点停摆（真实调用方是本机钩子，无身份头，语义无冲突）。
    if std::env::var("ST_PAUSE_SESSION_AUTOIMPORT").ok().as_deref() == Some("1") {
        session_autoimport_pause_log_throttled();
        return axum::Json(serde_json::json!({"ok": false, "paused": true,
            "error": "静默窗：session autoimport 已暂停（ST_PAUSE_SESSION_AUTOIMPORT=1）"}));
    }
    if identity_principal_of(&headers, &uri).is_some() {
        return axum::Json(serde_json::json!({"ok": false, "error":
            "会话自动扫描导入是宿主运维动作（扫描本机会话目录并回带宿主路径），身份 key 不可用；会话回流请用 upload_session 直接上传消息内容"}));
    }
    let tool = q.get("tool").cloned().unwrap_or_else(|| "zcode".into());
    if !["zcode", "claude_code", "openclaw", "codex", "antigravity", "cindy", "opencode", "gemini_cli", "cursor"]
        .contains(&tool.as_str())
    {
        return axum::Json(crate::api_err::err_json(
            "UNSUPPORTED_TOOL",
            format!("unsupported tool: {tool}"),
        ));
    }
    let home = std::env::var("HOME").unwrap_or_default();
    let req_cwd = q
        .get("cwd")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let t = tool.clone();
    let r = tokio::task::spawn_blocking(
        move || -> Result<(String, usize, usize, Vec<String>, String), serde_json::Value> {
            let latest = scan_tool_sessions(&home, &t, 1).into_iter().next().ok_or_else(|| {
                serde_json::json!({"ok": false, "error": "no sessions found"})
            })?;
            let filepath = latest["file"].as_str().unwrap_or_default().to_string();
            let path = std::path::PathBuf::from(&filepath);
            let messages = parse_session_by_tool(&t, &path);
            if messages.is_empty() {
                return Err(serde_json::json!({
                    "ok": false, "error": "no messages parsed", "file": filepath
                }));
            }
            let session_id = session_id_for_path(&t, &path);
            let meta = serde_json::json!({"session_id": session_id, "source_file": filepath});
            let n_msgs = messages.len();
            // messages 被 move 前扫出 assistant 回答引用的记忆 id（入库成功且无身份才落）
            let cited = crate::related::session_cited_ids(&messages);
            // I4 + ：root/本机无 cwd 时优先从会话头提取工作目录再查路由表
            let parsed_cwd = extract_session_cwd(&t, &path);
            let cwd = req_cwd.or(parsed_cwd);
            let space = resolve_session_route_space(cwd.as_deref(), None)
                .unwrap_or_else(|| "default".to_string());
            let s_key = format!("{t}:{session_id}");
            match ingest_session_markdown(&t, &session_id, &meta, &messages, &space) {
                Ok((file, chunks)) => Ok((file, n_msgs, chunks, cited, s_key)),
                Err(e) => Err(serde_json::json!({"ok": false, "error": e})),
            }
        },
    )
    .await;
    match r {
        Ok(Ok((file, n_msgs, chunks, cited, s_key))) => {
            // Ok(Ok) 才落（Ok(Err)/Err 不扫）；autoimport 本就拒身份，守卫恒真仍走
            // 同一收口（session_cites_log_for_request），三 handler 口径一致
            session_cites_log_for_request(&headers, &uri, &cited);
            axum::Json(serde_json::json!(
            {"ok": true, "file": file, "session_key": s_key, "messages": n_msgs, "chunks": chunks,
             "extraction": "deferred"}))
        }
        Ok(Err(err_json)) => axum::Json(err_json),
        Err(e) => axum::Json(crate::api_err::err_json("TASK_FAILED", e.to_string())),
    }
}

/// 静默窗跳过日志 60s 节流（util.rs probe 告警 60s 节流同口径）——Stop 钩子
/// 每轮 agent 回合触发一次本端点，无节流会刷屏 kernel.log。swap 原子换入当前时刻：
/// 60s 窗口内恰好第一个到达者看到旧时刻并落一行日志，其余调用者静默跳过。
fn session_autoimport_pause_log_throttled() {
    static LAST_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64).unwrap_or(0);
    let prev = LAST_MS.swap(now, std::sync::atomic::Ordering::Relaxed);
    if now.saturating_sub(prev) < 60_000 { return; }
    log_event("info", "session_autoimport",
        "静默窗：跳过 session autoimport（ST_PAUSE_SESSION_AUTOIMPORT=1）");
}

/// 会话上传日志脱敏：仅将 User-Agent 归类为安全状态值，不记录原始客户端字符串。
fn session_upload_ua(headers: &axum::http::HeaderMap) -> &'static str {
    let Some(val) = headers.get(axum::http::header::USER_AGENT) else {
        return "absent";
    };
    match val.to_str() {
        Ok(s) if !s.trim().is_empty() && s.chars().all(|c| c.is_ascii_graphic() || c == ' ') => "present",
        _ => "invalid",
    }
}

/// Log only known client names. Even simple ASCII identifiers can be private.
fn log_client(value: &str) -> &str {
    match value {
        "claude" | "claude_code" | "codex" | "cursor" | "opencode" | "gemini_cli"
        | "antigravity" | "zcode" | "cindy" | "openclaw" => value,
        _ => "unknown",
    }
}

pub(crate) fn session_upload_meta_summary(body: &serde_json::Value) -> String {
    let md = &body["metadata"];
    let mut parts = vec![];
    if let Some(source) = md["source"].as_str() {
        let label = if source == "stop-hook" { "stop-hook" } else { log_client(source) };
        parts.push(format!("meta.source={label}"));
    }
    if let Some(tool) = md["tool"].as_str() {
        parts.push(format!("meta.tool={}", log_client(tool)));
    }
    if let Some(b) = md["remote"].as_bool() {
        parts.push(format!("meta.remote={b}"));
    }
    parts.join(" ")
}

/// Resolve the authorized write space for uploaded messages. Logs contain
/// only known labels, presence flags, the remote flag and message counts.
pub(crate) async fn session_upload_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    axum::Json(body): axum::Json<serde_json::Value>) -> axum::Json<serde_json::Value> {
    let tool = body["tool"].as_str().unwrap_or("custom").to_string();
    let empty = vec![];
    let messages = body["messages"].as_array().unwrap_or(&empty).clone();
    if messages.is_empty() {
        return axum::Json(crate::api_err::err_json("MESSAGES_REQUIRED", "messages is required"));
    }
    // 空间闸置于模型检查前（纯参数校验先于环境检查，add_document 先例）——
    // 越权 space 在无嵌入模型环境亦可判（crit3_write_document 同款锚）；
    // （G-7，）：补条数闸（≥3/≤50，与工具描述「≥3 条消息入库、≤50 条」
    // 一致）——原仅查空数组，2/51 条均入库。置于空间闸后、模型检查前：同为纯参数校验
    //（无模型环境亦可判），闸序不动既有 i4 空间闸锚（2 条越权请求仍先报空间越权）。
    let space = match session_write_space(&headers, &uri, &body) {
        Ok(s) => s,
        Err(e) => return axum::Json(crate::api_err::err_json("SPACE_FORBIDDEN", e)),
    };
    let n_msgs_gate = messages.len();
    if n_msgs_gate < 3 {
        return axum::Json(crate::api_err::err_json(
            "MESSAGES_TOO_FEW",
            format!("at least 3 messages are required (got {n_msgs_gate})"),
        ));
    }
    if n_msgs_gate > 50 {
        return axum::Json(crate::api_err::err_json(
            "MESSAGES_TOO_MANY",
            format!("at most 50 messages are allowed per upload (got {n_msgs_gate})"),
        ));
    }
    // 脱敏观测：不记录原始 User-Agent、原始 session_id、文件名或私人路径
    let ua_state = session_upload_ua(&headers);
    let safe_tool = log_client(&tool);
    let sid_from_meta = body["metadata"]["session_id"].as_str().map(|s| s.to_string());
    let has_sid = sid_from_meta.is_some();
    let session_id = sid_from_meta
        .unwrap_or_else(|| chrono::Local::now().format("%Y%m%d%H%M%S").to_string());
    if !has_sid {
        log_event("warn", "session_upload", &format!(
            "upload missing session_id (using timestamp fallback): ua={ua_state} tool={safe_tool}"));
    }
    let meta_summary = session_upload_meta_summary(&body);
    let sid_mark = if has_sid { "present" } else { "missing_default" };
    let mut obs = vec![
        format!("ua={ua_state}"),
        format!("tool={safe_tool}"),
    ];
    if !meta_summary.is_empty() { obs.push(meta_summary); }
    obs.push(format!("sid={sid_mark}"));
    obs.push(format!("messages={n_msgs_gate}"));
    log_event("info", "session_upload", &format!("session_upload: {}", obs.join(" ")));
    let meta = body["metadata"].clone();
    let n_msgs = messages.len();
    // messages 被 move 前扫出 assistant 回答引用的记忆 id（入库成功且无身份才落）
    let cited = crate::related::session_cited_ids(&messages);
    let r = tokio::task::spawn_blocking(move ||
        ingest_session_markdown(&tool, &session_id, &meta, &messages, &space)).await;
    match r {
        Ok(Ok((file, chunks))) => {
            // Ok(Ok) 才落（Ok(Err)/Err 不扫）；有身份（远端/MCP）跳过，防污染全局信号
            session_cites_log_for_request(&headers, &uri, &cited);
            axum::Json(serde_json::json!(
            {"ok": true, "file": file, "messages": n_msgs, "chunks": chunks,
             "extraction": "deferred"}))
        }
        Ok(Err(e)) => axum::Json(serde_json::json!({"ok": false, "error": e})),
        Err(e) => axum::Json(crate::api_err::err_json("TASK_FAILED", e.to_string())),
    }
}

/// 通用 JSONL 会话解析（支持 zcode/antigravity/codex/cindy/通用 JSONL）
pub(crate) async fn session_import_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    axum::Json(body): axum::Json<serde_json::Value>) -> axum::Json<serde_json::Value> {
    let filepath = body["file"].as_str().unwrap_or_default().to_string();
    let tool = body["tool"].as_str().unwrap_or("custom").to_string();
    let is_root = identity_principal_of(&headers, &uri).is_none();
    let home = std::env::var("HOME").unwrap_or_default();
    let need_cwd = body["space"].as_str().map(str::trim).unwrap_or("").is_empty()
        && body["cwd"].as_str().map(str::trim).unwrap_or("").is_empty();
    let fp_clone = filepath.clone();
    let tool_clone = tool.clone();
    let parsed = tokio::task::spawn_blocking(
        move || -> Result<(std::path::PathBuf, Vec<serde_json::Value>, Option<String>, Option<String>), serde_json::Value> {
            let path = session_import_allowed_path(&fp_clone, &home, is_root)
                .map_err(|e| serde_json::json!({"error": e}))?;
            let messages = parse_session_by_tool(&tool_clone, &path);
            if messages.is_empty() {
                return Err(serde_json::json!({"error": "no messages parsed"}));
            }
            let extracted_cwd = if need_cwd {
                extract_session_cwd(&tool_clone, &path)
            } else {
                None
            };
            let extracted_title = session_scan::extract_session_title_for_path(&home, &tool_clone, &path);
            Ok((path, messages, extracted_cwd, extracted_title))
        },
    )
    .await;
    let (path, messages, extracted_cwd, extracted_title) = match parsed {
        Ok(Ok(v)) => v,
        Ok(Err(err_json)) => return axum::Json(err_json),
        Err(e) => return axum::Json(serde_json::json!({"error": e.to_string()})),
    };
    let mut eff_body = body.clone();
    if let Some(cwd) = extracted_cwd {
        eff_body["cwd"] = serde_json::json!(cwd);
    }
    // 空间闸置于解析之后（文件/解析错误优先如实回报），模型检查之前
    let space = match session_write_space(&headers, &uri, &eff_body) {
        Ok(s) => s,
        Err(e) => return axum::Json(serde_json::json!({"ok": false, "error": e})),
    };
    let session_id = session_id_for_path(&tool, &path);
    let mut meta = serde_json::json!({"session_id": session_id, "source_file": filepath});
    if let Some(t) = extracted_title {
        meta["title"] = serde_json::json!(t);
    }
    let n_msgs = messages.len();
    // messages 被 move 前扫出 assistant 回答引用的记忆 id（入库成功且无身份才落）
    let cited = crate::related::session_cited_ids(&messages);
    let r = tokio::task::spawn_blocking(move ||
        ingest_session_markdown(&tool, &session_id, &meta, &messages, &space)).await;
    match r {
        Ok(Ok((file, chunks))) => {
            // Ok(Ok) 才落（Ok(Err)/Err 不扫）；有身份（st-cli 直连身份 key）跳过
            session_cites_log_for_request(&headers, &uri, &cited);
            axum::Json(serde_json::json!(
            {"ok": true, "file": file, "messages": n_msgs, "chunks": chunks,
             "extraction": "deferred"}))
        }
        Ok(Err(e)) => axum::Json(serde_json::json!({"ok": false, "error": e})),
        Err(e) => axum::Json(crate::api_err::err_json("TASK_FAILED", e.to_string())),
    }
}

/// 批量导入本机外部 Agent Harness 会话（支持长对话按 3..=50 条分片幂等入库，仅限本机/root）
pub(crate) async fn sessions_import_batch_api(
    headers: axum::http::HeaderMap,
    uri: axum::http::Uri,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> axum::Json<serde_json::Value> {
    if identity_principal_of(&headers, &uri).is_some() {
        return axum::Json(serde_json::json!({
            "ok": false,
            "error": "批量扫描导入本机会话是宿主运维动作，身份 key 不可用；请用 st-cli sessions push 或 upload_session"
        }));
    }
    let Some(arr) = body["items"].as_array() else {
        return axum::Json(crate::api_err::err_json("ITEMS_REQUIRED", "items array is required"));
    };
    if arr.is_empty() || arr.len() > 50 {
        return axum::Json(crate::api_err::err_json(
            "ITEMS_OUT_OF_RANGE",
            format!("items count must be between 1 and 50 (got {})", arr.len()),
        ));
    }
    let items: Vec<(String, String)> = arr
        .iter()
        .map(|it| {
            (
                it["file"].as_str().unwrap_or_default().to_string(),
                it["tool"].as_str().unwrap_or("custom").to_string(),
            )
        })
        .collect();
    let explicit_space = body["space"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let home = std::env::var("HOME").unwrap_or_default();

    let res = tokio::task::spawn_blocking(move || -> serde_json::Value {
        let mut imported = 0usize;
        let mut skipped = 0usize;
        let mut failed = 0usize;
        let mut total_chunks = 0usize;
        let mut results: Vec<serde_json::Value> = Vec::with_capacity(items.len());

        for (filepath, tool) in items {
            let path = match session_import_allowed_path(&filepath, &home, true) {
                Ok(p) => p,
                Err(e) => {
                    failed += 1;
                    results.push(serde_json::json!({
                        "file": filepath, "tool": tool, "ok": false, "error": e
                    }));
                    continue;
                }
            };
            let messages = parse_session_all_by_tool(&tool, &path);
            let batches = split_session_batches(&messages, 50);
            if batches.is_empty() {
                skipped += 1;
                results.push(serde_json::json!({
                    "file": filepath, "tool": tool, "ok": true, "skipped": true, "reason": "消息不足 3 条"
                }));
                continue;
            }
            let base_sid = session_id_for_path(&tool, &path);
            let cwd = extract_session_cwd(&tool, &path);
            let native_title = session_scan::extract_session_title_for_path(&home, &tool, &path);
            let space = explicit_space
                .clone()
                .or_else(|| resolve_session_route_space(cwd.as_deref(), None))
                .unwrap_or_else(|| "default".to_string());
            let mut item_chunks = 0usize;
            let mut item_files: Vec<String> = Vec::new();
            let mut item_err: Option<String> = None;

            for (idx, batch) in batches.iter().enumerate() {
                let part_sid = if idx == 0 {
                    base_sid.clone()
                } else {
                    format!("{base_sid}-p{}", idx + 1)
                };
                let mut meta = serde_json::json!({"session_id": part_sid, "source_file": filepath});
                if let Some(ref t) = native_title {
                    meta["title"] = serde_json::json!(t);
                }
                match ingest_session_markdown(&tool, &part_sid, &meta, batch, &space) {
                    Ok((f, c)) => {
                        item_chunks += c;
                        item_files.push(f);
                    }
                    Err(e) => {
                        item_err = Some(e);
                        break;
                    }
                }
            }
            if let Some(e) = item_err {
                failed += 1;
                results.push(serde_json::json!({
                    "file": filepath, "tool": tool, "ok": false, "error": e
                }));
            } else if item_chunks == 0 {
                skipped += 1;
                results.push(serde_json::json!({
                    "file": filepath, "tool": tool, "ok": true, "skipped": true,
                    "chunks": 0, "files": item_files, "space": space, "reason": "内容未变已存在"
                }));
            } else {
                imported += 1;
                total_chunks += item_chunks;
                results.push(serde_json::json!({
                    "file": filepath, "tool": tool, "ok": true,
                    "messages": messages.len(), "batches": batches.len(),
                    "chunks": item_chunks, "files": item_files, "space": space
                }));
            }
        }
        serde_json::json!({
            "ok": true,
            "imported": imported,
            "skipped": skipped,
            "failed": failed,
            "chunks": total_chunks,
            "results": results,
        })
    })
    .await;

    match res {
        Ok(v) => axum::Json(v),
        Err(e) => axum::Json(serde_json::json!({"ok": false, "error": format!("批量导入工作线程异常: {e}")})),
    }
}

/// （利用率票包·隐式引用信号）：会话入库成功后的引用落库守卫——仅无身份（本机
/// root/Stop 钩子）请求落 access_log(source='cite')。身份请求跳过：cite 是全局
/// freshness 排序信号（last_access_days_memory 取 MAX(ts) 不分空间），带身份的远端
/// 回流若也落库，会把身份空间内的引用写进全局信号池，污染共享排序口径。无返回值、
/// 失败在 log_session_cites 线程内静默，对响应体零影响。
fn session_cites_log_for_request(headers: &axum::http::HeaderMap, uri: &axum::http::Uri,
    cited: &[String]) {
    if identity_principal_of(headers, uri).is_none() {
        crate::related::log_session_cites(cited);
    }
}

/// Normalize path separators and strip trailing slashes for cwd boundary matching.
fn normalize_cwd_path(raw: &str) -> String {
    let s = raw.trim().replace('\\', "/");
    if s == "/" {
        return s;
    }
    s.trim_end_matches('/').to_string()
}

/// Check whether `baton_cwd` and `req_cwd` share a directory boundary (exact, parent, or child).
/// Ensures `/repo` matches `/repo/api` without matching `/repo2`.
pub(crate) fn cwd_boundary_matches(baton_cwd: &str, req_cwd: &str) -> bool {
    let a = normalize_cwd_path(baton_cwd);
    let b = normalize_cwd_path(req_cwd);
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b {
        return true;
    }
    let is_prefix = |parent: &str, child: &str| -> bool {
        if parent == "/" || (parent.len() == 2 && parent.ends_with(':')) {
            return false;
        }
        child.strip_prefix(parent)
            .map(|rest| rest.starts_with('/'))
            .unwrap_or(false)
    };
    is_prefix(&a, &b) || is_prefix(&b, &a)
}

/// Idempotently ensure `session_handoffs` table exists in `memory.db`.
pub(crate) fn ensure_handoffs_schema(conn: &rusqlite::Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS session_handoffs(
           id TEXT PRIMARY KEY,
           space_id TEXT NOT NULL DEFAULT 'default',
           cwd TEXT NOT NULL DEFAULT '',
           from_tool TEXT NOT NULL DEFAULT '',
           session_key TEXT NOT NULL DEFAULT '',
           title TEXT NOT NULL DEFAULT '',
           payload_md TEXT NOT NULL,
           status TEXT NOT NULL DEFAULT 'pending',
           created_at TEXT NOT NULL,
           claimed_at TEXT NOT NULL DEFAULT '',
           claimed_by TEXT NOT NULL DEFAULT ''
         );
         CREATE INDEX IF NOT EXISTS idx_session_handoffs_lookup
           ON session_handoffs(status, space_id, created_at DESC);",
    )
    .map_err(|e| format!("session_handoffs schema init failed: {e}"))
}

/// Persist a new pending handoff baton on `conn`, superseding prior pending batons for the same `(space_id, cwd)`.
pub(crate) fn emit_handoff_on(
    conn: &mut rusqlite::Connection,
    space_id: &str,
    cwd: &str,
    from_tool: &str,
    session_key: &str,
    title: &str,
    payload_md: &str,
) -> Result<serde_json::Value, String> {
    let payload = payload_md.trim();
    if payload.is_empty() {
        return Err("payload_md is required and cannot be empty".to_string());
    }
    let norm_cwd = normalize_cwd_path(cwd);
    if norm_cwd.is_empty() {
        return Err("cwd is required for handoff baton".to_string());
    }
    ensure_handoffs_schema(conn)?;
    let id = format!("hoff_{}", &crate::obs::uuid_v4()[..16]);
    let now = crate::now_utc();
    let tx = conn.transaction().map_err(|e| format!("handoff tx begin failed: {e}"))?;
    tx.execute(
        "UPDATE session_handoffs SET status='superseded' WHERE status='pending' AND space_id=?1 AND cwd=?2",
        rusqlite::params![space_id, norm_cwd],
    )
    .map_err(|e| format!("supersede prior handoffs failed: {e}"))?;
    tx.execute(
        "INSERT INTO session_handoffs(id, space_id, cwd, from_tool, session_key, title, payload_md, status, created_at)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', ?8)",
        rusqlite::params![
            id,
            space_id,
            norm_cwd,
            from_tool.trim(),
            session_key.trim(),
            title.trim(),
            payload,
            now
        ],
    )
    .map_err(|e| format!("insert handoff failed: {e}"))?;
    tx.commit().map_err(|e| format!("handoff tx commit failed: {e}"))?;
    Ok(serde_json::json!({
        "ok": true,
        "id": id,
        "space_id": space_id,
        "cwd": norm_cwd,
        "status": "pending",
    }))
}

/// Atomically claim the newest pending handoff baton matching `cwd` within `allowed_spaces`.
pub(crate) fn claim_handoff_on(
    conn: &mut rusqlite::Connection,
    allowed_spaces: Option<&[String]>,
    cwd: &str,
    to_tool: &str,
) -> Result<serde_json::Value, String> {
    let norm_cwd = normalize_cwd_path(cwd);
    if norm_cwd.is_empty() {
        return Ok(serde_json::json!({"ok": true, "claimed": false}));
    }
    ensure_handoffs_schema(conn)?;
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| format!("claim tx begin failed: {e}"))?;

    let candidates: Vec<(String, String, String, String, String, String, String, String)> = {
        let mut stmt = tx
            .prepare(
                "SELECT id, space_id, cwd, from_tool, session_key, title, payload_md, created_at
                 FROM session_handoffs
                 WHERE status = 'pending'
                 ORDER BY created_at DESC, rowid DESC
                 LIMIT 64",
            )
            .map_err(|e| format!("query pending handoffs failed: {e}"))?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, String>(7)?,
                ))
            })
            .map_err(|e| format!("map pending handoffs failed: {e}"))?;
        rows.filter_map(|r| r.ok()).collect()
    };

    let matched = candidates.into_iter().find(|(_, sp, b_cwd, _, _, _, _, _)| {
        let space_ok = allowed_spaces.map_or(true, |allow| allow.iter().any(|a| a == sp));
        space_ok && cwd_boundary_matches(b_cwd, &norm_cwd)
    });

    let Some((id, space_id, baton_cwd, from_tool, session_key, title, payload_md, created_at)) = matched else {
        tx.commit().map_err(|e| format!("claim tx commit failed: {e}"))?;
        return Ok(serde_json::json!({"ok": true, "claimed": false}));
    };

    let now = crate::now_utc();
    let claimer = if to_tool.trim().is_empty() { "unknown" } else { to_tool.trim() };
    let changed = tx
        .execute(
            "UPDATE session_handoffs SET status='claimed', claimed_at=?1, claimed_by=?2
             WHERE id=?3 AND status='pending'",
            rusqlite::params![now, claimer, id],
        )
        .map_err(|e| format!("claim update failed: {e}"))?;
    tx.commit().map_err(|e| format!("claim tx commit failed: {e}"))?;

    if changed != 1 {
        return Ok(serde_json::json!({"ok": true, "claimed": false}));
    }

    Ok(serde_json::json!({
        "ok": true,
        "claimed": true,
        "handoff": {
            "id": id,
            "space_id": space_id,
            "cwd": baton_cwd,
            "from_tool": from_tool,
            "session_key": session_key,
            "title": title,
            "payload_md": payload_md,
            "created_at": created_at,
            "claimed_at": now,
            "claimed_by": claimer,
        }
    }))
}

/// `POST /api/v2/handoffs/emit`: Emit a cross-agent handoff baton scoped by `cwd` and authorized space.
pub(crate) async fn handoff_emit_api(
    headers: axum::http::HeaderMap,
    uri: axum::http::Uri,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let space = match session_write_space(&headers, &uri, &body) {
        Ok(s) => s,
        Err(e) => {
            return (
                axum::http::StatusCode::FORBIDDEN,
                axum::Json(serde_json::json!({"ok": false, "error": e})),
            )
                .into_response();
        }
    };
    let cwd = body["cwd"].as_str().unwrap_or_default().to_string();
    let from_tool = body["from_tool"].as_str().unwrap_or("unknown").to_string();
    let session_key = body["session_key"].as_str().unwrap_or_default().to_string();
    let title = body["title"].as_str().unwrap_or_default().to_string();
    let explicit_payload = body["payload_md"].as_str().unwrap_or_default().to_string();

    let res = tokio::task::spawn_blocking(
        move || -> Result<serde_json::Value, (axum::http::StatusCode, String)> {
            let mut payload = explicit_payload;
            if payload.trim().is_empty() && !session_key.trim().is_empty() {
                let mut kconn = rusqlite::Connection::open(crate::conn::kernel_db())
                    .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, format!("open kernel.db failed: {e}")))?;
                kconn
                    .execute_batch("PRAGMA busy_timeout=5000;")
                    .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, format!("busy_timeout failed: {e}")))?;
                let inbox = crate::memhealth::corpus_inbox_dir();
                crate::session_index::sync_session_index_from_inbox(&mut kconn, &inbox, false)
                    .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e))?;
                let (st, detail) = crate::session_index::query_session_detail(
                    &kconn,
                    &inbox,
                    session_key.trim(),
                    Some(&[space.clone()]),
                )
                .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e))?;
                if st != 200 {
                    let status = axum::http::StatusCode::from_u16(st)
                        .unwrap_or(axum::http::StatusCode::BAD_REQUEST);
                    let msg = detail["error"]
                        .as_str()
                        .unwrap_or("session lookup failed")
                        .to_string();
                    return Err((status, msg));
                }
                let exp = crate::session_index::build_session_export(&detail, "handoff", true, 12)
                    .map_err(|e| (axum::http::StatusCode::BAD_REQUEST, e))?;
                payload = exp["content"].as_str().unwrap_or_default().to_string();
            }
            let mut mconn = mem_db();
            emit_handoff_on(&mut mconn, &space, &cwd, &from_tool, &session_key, &title, &payload)
                .map_err(|e| (axum::http::StatusCode::BAD_REQUEST, e))
        },
    )
    .await;

    match res {
        Ok(Ok(v)) => (axum::http::StatusCode::OK, axum::Json(v)).into_response(),
        Ok(Err((st, e))) => (st, axum::Json(crate::api_err::err_json("HANDOFF_FAILED", e))).into_response(),
        Err(e) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(crate::api_err::err_json("TASK_FAILED", format!("handoff emit worker error: {e}"))),
        )
            .into_response(),
    }
}

/// `POST /api/v2/handoffs/claim`: Atomically claim the newest pending handoff baton for `cwd`.
pub(crate) async fn handoff_claim_api(
    headers: axum::http::HeaderMap,
    uri: axum::http::Uri,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let allowed = write_scope_spaces(&headers, &uri, &body);
    let cwd = body["cwd"].as_str().unwrap_or_default().to_string();
    let to_tool = body["to_tool"].as_str().unwrap_or("unknown").to_string();
    let res = tokio::task::spawn_blocking(move || -> Result<serde_json::Value, String> {
        let mut mconn = mem_db();
        claim_handoff_on(&mut mconn, allowed.as_deref(), &cwd, &to_tool)
    })
    .await;

    match res {
        Ok(Ok(v)) => (axum::http::StatusCode::OK, axum::Json(v)).into_response(),
        Ok(Err(e)) => (
            axum::http::StatusCode::BAD_REQUEST,
            axum::Json(crate::api_err::err_json("HANDOFF_CLAIM_FAILED", e)),
        )
            .into_response(),
        Err(e) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(crate::api_err::err_json("TASK_FAILED", format!("handoff claim worker error: {e}"))),
        )
            .into_response(),
    }
}

/// List recent handoff batons strictly read-only without creating `session_handoffs`.
pub(crate) fn list_handoffs_on(
    conn: &rusqlite::Connection,
    allowed_spaces: Option<&[String]>,
    limit: usize,
) -> Vec<serde_json::Value> {
    let has_table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='session_handoffs')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if !has_table {
        return vec![];
    }
    let cap = limit.clamp(1, 50) as i64;
    let (sql, params): (String, Vec<Box<dyn rusqlite::ToSql>>) = match allowed_spaces {
        Some(spaces) if spaces.is_empty() => return vec![],
        Some(spaces) => {
            let ph = std::iter::repeat("?").take(spaces.len()).collect::<Vec<_>>().join(",");
            let mut p: Vec<Box<dyn rusqlite::ToSql>> = spaces
                .iter()
                .map(|s| Box::new(s.clone()) as Box<dyn rusqlite::ToSql>)
                .collect();
            p.push(Box::new(cap));
            (
                format!(
                    "SELECT id, space_id, cwd, from_tool, session_key, title, status, created_at, claimed_at, claimed_by \
                     FROM session_handoffs WHERE space_id IN ({ph}) ORDER BY created_at DESC, rowid DESC LIMIT ?"
                ),
                p,
            )
        }
        None => (
            "SELECT id, space_id, cwd, from_tool, session_key, title, status, created_at, claimed_at, claimed_by \
             FROM session_handoffs ORDER BY created_at DESC, rowid DESC LIMIT ?"
                .to_string(),
            vec![Box::new(cap)],
        ),
    };
    let refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|b| b.as_ref()).collect();
    let Ok(mut st) = conn.prepare(&sql) else {
        return vec![];
    };
    st.query_map(refs.as_slice(), |r| {
        Ok(serde_json::json!({
            "id": r.get::<_, String>(0)?,
            "space_id": r.get::<_, String>(1)?,
            "cwd": r.get::<_, String>(2)?,
            "from_tool": r.get::<_, String>(3)?,
            "session_key": r.get::<_, String>(4)?,
            "title": r.get::<_, String>(5)?,
            "status": r.get::<_, String>(6)?,
            "created_at": r.get::<_, String>(7)?,
            "claimed_at": r.get::<_, String>(8)?,
            "claimed_by": r.get::<_, String>(9)?,
        }))
    })
    .map(|it| it.filter_map(|x| x.ok()).collect())
    .unwrap_or_default()
}

/// Read-only `GET /api/v2/handoffs` endpoint respecting identity space scope.
pub(crate) async fn handoffs_list_api(
    headers: axum::http::HeaderMap,
    uri: axum::http::Uri,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let allowed: Option<Vec<String>> =
        crate::identity_principal_of(&headers, &uri).map(|p| p.spaces);
    let limit = q
        .get("limit")
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(20)
        .clamp(1, 50);
    let res = tokio::task::spawn_blocking(move || -> Result<Vec<serde_json::Value>, String> {
        let mdb = crate::data_file("memory.db");
        if !std::path::Path::new(&mdb).exists() {
            return Ok(vec![]);
        }
        let conn = rusqlite::Connection::open_with_flags(
            &mdb,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| format!("memory.db read-only open failed: {e}"))?;
        let _ = conn.busy_timeout(std::time::Duration::from_millis(2000));
        Ok(list_handoffs_on(&conn, allowed.as_deref(), limit))
    })
    .await;
    match res {
        Ok(Ok(items)) => axum::Json(serde_json::json!({ "ok": true, "handoffs": items })).into_response(),
        Ok(Err(e)) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(serde_json::json!({ "ok": false, "error": e })),
        )
            .into_response(),
        Err(e) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(serde_json::json!({ "ok": false, "error": format!("handoffs worker error: {e}") })),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod t12_handoff_tests {
    use super::*;

    #[test]
    fn cwd_boundary_matching_respects_directory_segments() {
        assert!(cwd_boundary_matches("/Users/dev/repo", "/Users/dev/repo"));
        assert!(cwd_boundary_matches("/Users/dev/repo/", "/Users/dev/repo/api"));
        assert!(cwd_boundary_matches("/Users/dev/repo/api", "/Users/dev/repo"));
        assert!(!cwd_boundary_matches("/Users/dev/repo", "/Users/dev/repo2"));
        assert!(!cwd_boundary_matches("/", "/Users/dev/repo"));
        assert!(cwd_boundary_matches("/", "/"));
        assert!(!cwd_boundary_matches("", "/Users/dev/repo"));
    }

    #[test]
    fn emit_and_claim_handoff_is_atomic_once_and_space_scoped() {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        let e1 = emit_handoff_on(
            &mut conn,
            "work",
            "/repo/app",
            "claude_code",
            "claude_code:s1",
            "First",
            "Initial baton",
        )
        .unwrap();
        assert_eq!(e1["ok"], true);

        let e2 = emit_handoff_on(
            &mut conn,
            "work",
            "/repo/app",
            "codex",
            "codex:s2",
            "Second",
            "Latest baton",
        )
        .unwrap();
        assert_eq!(e2["ok"], true);

        // Unauthorized space cannot claim
        let denied = claim_handoff_on(&mut conn, Some(&["personal".to_string()]), "/repo/app", "cursor").unwrap();
        assert_eq!(denied["claimed"], false);

        // Authorized space claims latest baton once
        let claimed = claim_handoff_on(&mut conn, Some(&["work".to_string()]), "/repo/app/sub", "cursor").unwrap();
        assert_eq!(claimed["claimed"], true);
        assert_eq!(claimed["handoff"]["payload_md"], "Latest baton");
        assert_eq!(claimed["handoff"]["claimed_by"], "cursor");

        // Second claim sees nothing (prior baton superseded, latest already claimed)
        let second = claim_handoff_on(&mut conn, Some(&["work".to_string()]), "/repo/app", "zcode").unwrap();
        assert_eq!(second["claimed"], false);

        // Read-only listing respects spaces and returns both claimed & superseded history
        let work_list = list_handoffs_on(&conn, Some(&["work".to_string()]), 10);
        assert_eq!(work_list.len(), 2);
        assert!(list_handoffs_on(&conn, Some(&["other".to_string()]), 10).is_empty());
        let empty_conn = rusqlite::Connection::open_in_memory().unwrap();
        assert!(list_handoffs_on(&empty_conn, None, 10).is_empty());
    }
}

