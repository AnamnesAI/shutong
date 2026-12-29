// ═══ 结构重构 自 kernel 单体按横幅分区搬移（保持原有行为）═══
// 模块：rules_api
// 去 `use crate:*;` 过渡 glob，显式导入真实引用项（依赖：根/agent/alias/
// auth/conn/kg/obs/queue/retrieval/util 十处）；预导入的 axum Json/Html/any/
// delete/get/post 在本模块均为死代码（路由表在 lib.rs），一并清退
use crate::{Connection, Path, gguf_path};
use crate::bootstrap::device_id;
use crate::alias::repo_root;
use crate::util::now_utc;
use crate::auth::{audit_on, latest_briefing, read_config};
use crate::conn::{data_file, kernel_db};
use crate::kg::detect_communities;
use crate::obs::uuid_v4;
use crate::queue::still_valid_at;
use crate::retrieval::{do_hybrid, do_memory_hybrid_hits, tokenize_zh};
use crate::util::{mem_db, qr_noise, row_ok};
use crate::log::log_event;


// ═══ ：规则栈 + 上下文包 ═══
/// 三层 guidance 规则（global/owner/space）。learned 候选带证据记忆与置信度，人工确认后才入栈。
pub(crate) fn guidance_ensure(conn: &Connection) {
    let _ = conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS guidance_rules(
           id TEXT PRIMARY KEY, scope TEXT NOT NULL, space_id TEXT NOT NULL DEFAULT '',
           kind TEXT NOT NULL DEFAULT 'manual', title TEXT NOT NULL DEFAULT '',
           content TEXT NOT NULL, status TEXT NOT NULL DEFAULT 'candidate',
           confidence REAL NOT NULL DEFAULT 0, evidence TEXT NOT NULL DEFAULT '[]',
           created_by TEXT NOT NULL DEFAULT '', created_at TEXT NOT NULL, updated_at TEXT NOT NULL);");
}

// ═══ 规则按项目路由——工作目录前缀 → 空间 ═══
// D1 路由表：纯新增一张表不动既有表。为什么单独一张表而不是给 spaces 加列：一个
// 空间要绑多个目录（「工作空间」↔ app-core / app-merge / api-gateway …）。

/// 路由表惰性建表（照 guidance_ensure 方式，在 guidance_ensure 旁）
pub(crate) fn routes_ensure(conn: &Connection) {
    let _ = conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS guidance_rule_routes(
           prefix     TEXT PRIMARY KEY,     -- 工作目录前缀，绝对路径，无尾斜杠
           space_id   TEXT NOT NULL,        -- 命中后追加进上下文包的空间
           created_at TEXT NOT NULL);");
}

/// 前缀匹配（纯函数可测）。cwd 去首尾空白、去尾 / 后为空 → None；
/// 命中=精确相等或以「prefix + "/"」开头（必须落在路径分量边界——/a/b 不匹配 /a/bc）；
/// 多条命中取 prefix 最长者（主键保证无同长）；大小写敏感、不做 .. / 符号链接归一。
pub(crate) fn route_match(cwd: &str, routes: &[(String, String)]) -> Option<String> {
    let cwd = cwd.trim().trim_end_matches('/');
    if cwd.is_empty() { return None; }
    let mut best: Option<(&str, &str)> = None; // (prefix, space_id)
    for (p, s) in routes {
        // 分量边界判定：cwd == p，或 cwd 比 p 长且紧随字节是 /（starts_with 已保证
        // p.len 是 cwd 的字符边界，按字节取下一位安全）
        let hit = cwd == p.as_str()
            || (cwd.len() > p.len() && cwd.starts_with(p.as_str())
                && cwd.as_bytes()[p.len()] == b'/');
        if hit && best.map_or(true, |(bp, _)| p.len() > bp.len()) {
            best = Some((p.as_str(), s.as_str()));
        }
    }
    best.map(|(_, s)| s.to_string())
}

/// 解析入口——读路由表 JOIN spaces，空间已被删除的路由视为不存在。
/// cwd 只作匹配输入：不落库、不写日志、不进审计行（安全红线，先例 context_pack 的
/// diff_text/ticket「只作查询输入」）。
pub(crate) fn route_space_for(conn: &Connection, cwd: &str) -> Option<String> {
    routes_ensure(conn);
    let mut rows: Vec<(String, String)> = Vec::new();
    if let Ok(mut st) = conn.prepare(
        "SELECT r.prefix, r.space_id FROM guidance_rule_routes r
         JOIN spaces s ON s.id = r.space_id") {
        if let Ok(it) = st.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)) }) {
            rows.extend(it.filter_map(row_ok));
        }
    }
    route_match(cwd, &rows)
}

/// 路由清单（st-kernel rules-route list）——[{prefix, space_id,
/// space_name, created_at}]，按 prefix 字典序（确定性输出）；空间已删时 name 回落 id
pub(crate) fn routes_list_on(conn: &Connection) -> Vec<serde_json::Value> {
    routes_ensure(conn);
    let mut out = Vec::new();
    if let Ok(mut st) = conn.prepare(
        "SELECT r.prefix, r.space_id, COALESCE(s.name, r.space_id), r.created_at
         FROM guidance_rule_routes r LEFT JOIN spaces s ON s.id = r.space_id
         ORDER BY r.prefix") {
        if let Ok(it) = st.query_map([], |r| Ok(serde_json::json!({
            "prefix": r.get::<_, String>(0)?, "space_id": r.get::<_, String>(1)?,
            "space_name": r.get::<_, String>(2)?, "created_at": r.get::<_, String>(3)? }))) {
            out.extend(it.filter_map(row_ok));
        }
    }
    out
}

/// 路由登记——前缀非空、绝对路径、去尾 /；空间必须存在（否则报错，
/// 表不变）；同前缀重复 add = 覆盖。审计行与 rules_act_on 同表同写法。
pub(crate) fn routes_add_on(conn: &Connection, prefix: &str, space_id: &str)
    -> Result<serde_json::Value, String> {
    routes_ensure(conn);
    let prefix = prefix.trim().trim_end_matches('/');
    if prefix.is_empty() { return Err("前缀必填".into()); }
    if !prefix.starts_with('/') { return Err(format!("前缀须为绝对路径（以 / 开头）: {prefix}")); }
    conn.query_row("SELECT id FROM spaces WHERE id=?", [space_id], |r| r.get::<_, String>(0))
        .map_err(|_| format!("空间不存在: {space_id}"))?;
    conn.execute(
        "INSERT OR REPLACE INTO guidance_rule_routes(prefix,space_id,created_at) VALUES(?,?,?)",
        rusqlite::params![prefix, space_id, now_utc()]).map_err(|e| e.to_string())?;
    audit_on(conn, "cli", "rules_route.add", prefix,
        &serde_json::json!({"space_id": space_id}).to_string());
    Ok(serde_json::json!({"ok": true, "prefix": prefix, "space_id": space_id}))
}

/// 路由删除——不存在的前缀 removed:0 不报错；删到行才留审计（no-op
/// 不写审计，免噪声）；rm 输入同样去尾 / 与 add 的归一口径对齐（rm /ws/ 能删掉 /ws）。
pub(crate) fn routes_rm_on(conn: &Connection, prefix: &str)
    -> Result<serde_json::Value, String> {
    routes_ensure(conn);
    let prefix = prefix.trim().trim_end_matches('/');
    if prefix.is_empty() { return Err("前缀必填".into()); }
    let n = conn.execute("DELETE FROM guidance_rule_routes WHERE prefix=?", [prefix])
        .map_err(|e| e.to_string())?;
    if n > 0 {
        audit_on(conn, "cli", "rules_route.rm", prefix, &serde_json::json!({}).to_string());
    }
    Ok(serde_json::json!({"ok": true, "removed": n}))
}

/// 生效规则栈：global→owner→space 注入序（字典序恰同）；space 层仅匹配空间入栈
/// 多空间版规则栈——space 层按授权集 IN 展开（单空间 IN(?1) 与
/// 等值谓词同结果，rules_stack 委托本函数单源防漂移；排序键 scope,updated_at 不变）。
pub(crate) fn rules_stack_multi(conn: &Connection, spaces: &[String]) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    if spaces.is_empty() { return out }
    let ph = (0..spaces.len()).map(|i| format!("?{}", i + 1)).collect::<Vec<_>>().join(",");
    let Ok(mut st) = conn.prepare(&format!(
        "SELECT id,scope,space_id,kind,title,content,confidence,evidence,updated_at,created_by
         FROM guidance_rules WHERE status='active' AND (scope!='space' OR space_id IN ({ph}))
         ORDER BY scope, updated_at")) else { return out };
    let params: Vec<&dyn rusqlite::ToSql> = spaces.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
    // 补 created_by（纯增键）——钩子侧排序要与内核同规则，nmem-import 批量导入
    // 靠后的优先级判定需要它；排序与其它字段原样不动
    if let Ok(rows) = st.query_map(params.as_slice(), |r| Ok(serde_json::json!({
        "id": r.get::<_,String>(0)?, "scope": r.get::<_,String>(1)?, "space_id": r.get::<_,String>(2)?,
        "kind": r.get::<_,String>(3)?, "title": r.get::<_,String>(4)?, "content": r.get::<_,String>(5)?,
        "confidence": r.get::<_,f64>(6)?,
        "evidence": serde_json::from_str::<serde_json::Value>(&r.get::<_,String>(7)?).unwrap_or(serde_json::json!([])),
        "updated_at": r.get::<_,String>(8)?, "created_by": r.get::<_,String>(9)? }))) {
        out.extend(rows.filter_map(row_ok));
    }
    out
}

pub(crate) fn rules_stack(conn: &Connection, space: &str) -> Vec<serde_json::Value> {
    rules_stack_multi(conn, std::slice::from_ref(&space.to_string()))
}

pub(crate) fn rules_add_on(conn: &Connection, p: &serde_json::Value, actor: &str) -> Result<serde_json::Value, String> {
    guidance_ensure(conn);
    let scope = p["scope"].as_str().unwrap_or("global").trim().to_string();
    if !["global", "owner", "space"].contains(&scope.as_str()) { return Err("scope 须为 global/owner/space".into()); }
    let space_id = p["space_id"].as_str().unwrap_or("").trim().to_string();
    if scope == "space" {
        if space_id.is_empty() { return Err("scope=space 须带 space_id".into()); }
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM spaces WHERE id=?", [&space_id], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
        if n == 0 { return Err(format!("空间不存在: {space_id}")); }
    }
    let kind = p["kind"].as_str().unwrap_or("manual").to_string();
    if !["manual", "learned"].contains(&kind.as_str()) { return Err("kind 须为 manual/learned".into()); }
    let title = p["title"].as_str().unwrap_or("").trim().to_string();
    let content = p["content"].as_str().unwrap_or("").trim().to_string();
    if title.is_empty() || content.is_empty() { return Err("title/content 不能为空".into()); }
    let evidence = match &p["evidence"] {
        serde_json::Value::Array(a) => serde_json::Value::Array(a.iter()
            .map(|v| serde_json::Value::String(v.as_str().unwrap_or("").to_string())).collect()),
        _ => serde_json::json!([]),
    };
    let confidence = p["confidence"].as_f64().unwrap_or(0.0).clamp(0.0, 1.0);
    if kind == "learned" && evidence.as_array().map_or(true, |a| a.is_empty()) {
        return Err("learned 候选必须携带证据记忆 id".into());
    }
    // manual 即建即生效；learned 只进候选——机器建议不经人工确认不入栈（ 红线）
    let status = if kind == "learned" { "candidate" } else { "active" };
    let id = uuid_v4();
    let now = now_utc();
    conn.execute(
        "INSERT INTO guidance_rules(id,scope,space_id,kind,title,content,status,confidence,evidence,created_by,created_at,updated_at)
         VALUES(?,?,?,?,?,?,?,?,?,?,?,?)",
        rusqlite::params![id, scope, space_id, kind, title, content, status, confidence,
            evidence.to_string(), actor, now, now]).map_err(|e| e.to_string())?;
    // L2 操作审计：规则创建（只记标题+分层，不存规则正文全文）
    let t60: String = title.chars().take(60).collect();
    audit_on(conn, actor, "rules.create", &id,
             &serde_json::json!({"title": t60, "scope": scope.clone(),
                 "kind": kind.clone(), "status": status}).to_string());
    if status == "active" { rules_sync_hosts(); }
    Ok(serde_json::json!({"id": id, "status": status}))
}

/// 候选处置：activate/dismiss/delete；expected_status 乐观锁防双击与他端并发
pub(crate) fn rules_act_on(conn: &Connection, id: &str, action: &str, expected_status: &str, actor: &str)
    -> Result<serde_json::Value, String> {
    guidance_ensure(conn);
    let now = now_utc();
    let n = match action {
        "activate" => conn.execute("UPDATE guidance_rules SET status='active', updated_at=? WHERE id=? AND status=?",
            rusqlite::params![now, id, expected_status]),
        "dismiss" => conn.execute("UPDATE guidance_rules SET status='dismissed', updated_at=? WHERE id=? AND status=?",
            rusqlite::params![now, id, expected_status]),
        "delete" => conn.execute("DELETE FROM guidance_rules WHERE id=? AND status=?",
            rusqlite::params![id, expected_status]),
        _ => return Err("action 须为 activate/dismiss/delete".into()),
    }.map_err(|e| e.to_string())?;
    if n == 0 { return Err(format!("规则不存在或状态已变（期望 {expected_status}）——可能已被处理")); }
    let _ = conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS audit_log(id INTEGER PRIMARY KEY AUTOINCREMENT,
           ts TEXT, user TEXT, action TEXT, target_id TEXT, details TEXT);");
    let _ = conn.execute("INSERT INTO audit_log(ts,user,action,target_id,details) VALUES(datetime('now'),?,?,?,?)",
        rusqlite::params![actor, format!("rules.{action}"), id,
            serde_json::json!({"expected_status": expected_status}).to_string()]);
    if action != "dismiss" { rules_sync_hosts(); }
    Ok(serde_json::json!({"ok": true, "action": action, "id": id}))
}

/// owner/agent 身份解析：remote_access.json 单一身份源（owner=首个 owner 角色用户）
pub(crate) fn remote_identities(agent_id: &str) -> (serde_json::Value, serde_json::Value) {
    let doc: serde_json::Value = std::fs::read_to_string(data_file("remote_access.json"))
        .ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(serde_json::json!({}));
    let users = doc["users"].as_object().cloned().unwrap_or_default();
    let mut owner = serde_json::json!({"user": "", "role": ""});
    for (u, c) in &users {
        if c["role"].as_str() == Some("owner") { owner = serde_json::json!({"user": u, "role": "owner"}); break; }
    }
    let agent = match users.get(agent_id) {
        Some(c) if c["enabled"].as_bool().unwrap_or(false) => serde_json::json!({
            "id": agent_id, "resolved": true, "role": c["role"].clone(), "spaces": c["spaces"].clone() }),
        _ => serde_json::json!({"id": agent_id, "resolved": false}),
    };
    (owner, agent)
}

/// 上下文包：会话启动一次拉齐 owner/agent 身份、空间、生效规则栈、简报预览（briefing 的编译升级）
/// scope=Some(授权空间集) 时逐段收口——
/// 规则栈仅注入授权空间 space 层（global/owner 为跨空间治理栈，身份下省略并标注
/// rules_note）；简报预览不再读全局 briefing 文件（其中跨空间记忆标题/近 7 天语料
/// 文件名/洞察/待处理标记为全库产物），改按授权空间现场渲染可过滤段。scope=None
/// （root/本机）走原路径，保持原有行为（兼容锚）。
/// 多空间版上下文包——spaces 支持多空间（规则栈/简报预览并集）；
/// 单空间切片保持原有行为（"space" 锚字段=首空间；>1 时另附 "spaces" 数组——仅多空间
/// 新增键，单空间/root 键集零变化）。
/// Extract up to `max` verbatim code anchors (paths, snake_case, CamelCase, tickets) for L0 index cards.
pub(crate) fn extract_code_anchors(text: &str, max: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for tok in text.split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '(' | ')' | '[' | ']' | '"' | '\'' | '`' | '：' | '，' | '。')) {
        let t = tok.trim_matches(|c: char| matches!(c, '.' | ':' | '!' | '?'));
        if t.len() < 4 || t.len() > 64 {
            continue;
        }
        let is_path = (t.contains('/') || t.contains('.')) && t.chars().any(|c| c.is_ascii_alphabetic());
        let is_snake = t.contains('_') && t.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && t.split('_').filter(|s| !s.is_empty()).count() >= 2;
        let bytes = t.as_bytes();
        let is_camel = bytes.first().map_or(false, |b| b.is_ascii_uppercase())
            && bytes.iter().filter(|b| b.is_ascii_uppercase()).count() >= 2
            && bytes.iter().any(|b| b.is_ascii_lowercase())
            && t.chars().all(|c| c.is_ascii_alphanumeric());
        if (is_path || is_snake || is_camel) && seen.insert(t.to_string()) {
            out.push(t.to_string());
            if out.len() >= max {
                break;
            }
        }
    }
    out
}

/// Build compact, recomputable L0 index cards across authorized `spaces` for progressive disclosure.
pub(crate) fn build_l0_index(mconn: &Connection, spaces: &[String], limit: usize) -> Vec<serde_json::Value> {
    if spaces.is_empty() || limit == 0 {
        return vec![];
    }
    let has_valid_until: bool = mconn
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('memories') WHERE name='valid_until'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0)
        > 0;
    let ph = std::iter::repeat("?").take(spaces.len()).collect::<Vec<_>>().join(",");
    let validity_clause = if has_valid_until {
        " AND (COALESCE(valid_until,'')='' OR valid_until >= ?)"
    } else {
        ""
    };
    let sql = format!(
        "SELECT id, type, title, content, COALESCE(created_at,''), COALESCE(space_id,'default') \
         FROM memories WHERE status='active' AND COALESCE(is_latest,1)=1 \
         AND COALESCE(space_id,'default') IN ({ph}){validity_clause} \
         ORDER BY importance DESC, rowid DESC LIMIT ?"
    );
    let mut params: Vec<Box<dyn rusqlite::ToSql>> = spaces
        .iter()
        .map(|s| Box::new(s.clone()) as Box<dyn rusqlite::ToSql>)
        .collect();
    if has_valid_until {
        params.push(Box::new(now_utc()));
    }
    params.push(Box::new(limit as i64));
    let refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|b| b.as_ref()).collect();
    let Ok(mut st) = mconn.prepare(&sql) else { return vec![]; };
    st.query_map(refs.as_slice(), |r| {
        let id: String = r.get(0)?;
        let mtype: String = r.get(1)?;
        let title: String = r.get(2)?;
        let content: String = r.get(3)?;
        let created_at: String = r.get(4)?;
        let space_id: String = r.get(5)?;
        let anchors = extract_code_anchors(&format!("{title} {content}"), 4);
        Ok(serde_json::json!({
            "uri": format!("mem://memory/{id}"),
            "kind": mtype,
            "title": title,
            "anchors": anchors,
            "updated_at": created_at,
            "space_id": space_id,
        }))
    })
    .map(|it| it.filter_map(row_ok).collect())
    .unwrap_or_default()
}

/// Build space-scoped project entity hints from `kg_entities` (strictly read-only).
/// Returns empty when `space_id` is absent or `spaces` is empty to prevent cross-space leaks.
pub(crate) fn build_top_entities_from_conn(
    kconn: &Connection,
    spaces: &[String],
    limit: usize,
) -> Vec<String> {
    if spaces.is_empty() || limit == 0 {
        return vec![];
    }
    let cols: std::collections::HashSet<String> = kconn
        .prepare("PRAGMA table_info(kg_entities)")
        .and_then(|mut st| {
            st.query_map([], |r| r.get::<_, String>(1))
                .map(|it| it.filter_map(row_ok).collect())
        })
        .unwrap_or_default();
    if !cols.contains("name") || !cols.contains("space_id") {
        return vec![];
    }
    let ph = std::iter::repeat("?")
        .take(spaces.len())
        .collect::<Vec<_>>()
        .join(",");
    let mut sql = format!(
        "SELECT name FROM kg_entities WHERE COALESCE(space_id,'default') IN ({ph})"
    );
    if cols.contains("archived") {
        sql.push_str(" AND COALESCE(archived, 0) = 0");
    }
    if cols.contains("merged_into") {
        sql.push_str(" AND COALESCE(merged_into, '') = ''");
    }
    if cols.contains("pagerank") {
        sql.push_str(" ORDER BY COALESCE(pagerank, 0) DESC, rowid DESC");
    } else {
        sql.push_str(" ORDER BY rowid DESC");
    }
    sql.push_str(" LIMIT ?");

    let fetch_limit = ((limit * 2).min(120)) as i64;
    let mut params: Vec<Box<dyn rusqlite::ToSql>> = spaces
        .iter()
        .map(|s| Box::new(s.clone()) as Box<dyn rusqlite::ToSql>)
        .collect();
    params.push(Box::new(fetch_limit));
    let refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|b| b.as_ref()).collect();

    let Ok(mut st) = kconn.prepare(&sql) else {
        return vec![];
    };
    let names: Vec<String> = st
        .query_map(refs.as_slice(), |r| r.get::<_, String>(0))
        .map(|it| it.filter_map(row_ok).collect())
        .unwrap_or_default();

    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for raw in names {
        let Some(trimmed) = valid_entity_hint(&raw) else {
            continue;
        };
        if seen.insert(trimmed.to_lowercase()) {
            out.push(trimmed.to_string());
            if out.len() >= limit {
                break;
            }
        }
    }
    out
}

fn valid_entity_hint(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 64 || trimmed.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let min_chars = if trimmed.is_ascii() { 3 } else { 2 };
    if trimmed.chars().count() < min_chars {
        return None;
    }
    Some(trimmed)
}

/// Open `kernel.db` strictly read-only to extract top entity hints for authorized spaces.
pub(crate) fn build_top_entities(spaces: &[String], limit: usize) -> Vec<String> {
    if spaces.is_empty() || limit == 0 {
        return vec![];
    }
    let kdb = crate::conn::kernel_db();
    if !std::path::Path::new(&kdb).exists() {
        return vec![];
    }
    let Ok(kconn) = Connection::open_with_flags(
        &kdb,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return vec![];
    };
    let _ = kconn.busy_timeout(std::time::Duration::from_millis(2000));
    build_top_entities_from_conn(&kconn, spaces, limit)
}

pub(crate) fn context_bundle(spaces: &[String], agent_id: &str, scope: Option<&[String]>) -> serde_json::Value {
    let conn = mem_db(); guidance_ensure(&conn);
    let (owner, agent) = remote_identities(agent_id);
    let primary = spaces.first().cloned().unwrap_or_else(|| "default".into());
    let space_name: String = conn.query_row("SELECT name FROM spaces WHERE id=?", [&primary], |r| r.get(0))
        .unwrap_or_else(|_| primary.to_string());
    let spaces_field = |conn: &Connection| -> serde_json::Value {
        if spaces.len() <= 1 { return serde_json::Value::Null; }
        serde_json::Value::Array(spaces.iter().map(|sid| {
            let name: String = conn.query_row("SELECT name FROM spaces WHERE id=?", [sid], |r| r.get(0))
                .unwrap_or_else(|_| sid.clone());
            serde_json::json!({"id": sid, "name": name})
        }).collect())
    };
    let mut base = match scope {
        None => {
            let briefing = latest_briefing();
            // 预览限幅改按行边界截断（原 take(2000) 硬切会留半行）
            let preview = briefing_preview_clip(&briefing, BRIEFING_PREVIEW_CHARS);
            serde_json::json!({
                "owner": owner, "agent": agent,
                "space": {"id": primary, "name": space_name},
                "rules": rules_stack_multi(&conn, spaces),
                "briefing_preview": preview,
                "generated_at": now_utc(),
            })
        }
        Some(allowed) => {
            // 身份分支预览同样过行边界限幅（原现场渲染不截，超长简报直灌会话）
            let (raw_preview, notes) = identity_briefing_preview(&conn, spaces);
            let preview = briefing_preview_clip(&raw_preview, BRIEFING_PREVIEW_CHARS);
            serde_json::json!({
                "owner": owner, "agent": agent,
                "space": {"id": primary, "name": space_name},
                "rules": rules_stack_scoped(&conn, spaces, allowed),
                "rules_note": RULES_IDENTITY_NOTE,
                "briefing_preview": preview,
                "briefing_notes": notes,
                "generated_at": now_utc(),
            })
        }
    };
    let sp = spaces_field(&conn);
    if !sp.is_null() {
        if let Some(obj) = base.as_object_mut() { obj.insert("spaces".into(), sp); }
    }
    let effective_l0_spaces: Vec<String> = match scope {
        Some(allowed) => spaces
            .iter()
            .filter(|s| allowed.iter().any(|a| a == *s))
            .cloned()
            .collect(),
        None => spaces.to_vec(),
    };
    let l0 = build_l0_index(&conn, &effective_l0_spaces, 12);
    if !l0.is_empty() {
        if let Some(obj) = base.as_object_mut() {
            obj.insert("l0_index".into(), serde_json::Value::Array(l0));
        }
    }
    let top_entities = build_top_entities(&effective_l0_spaces, 30);
    if !top_entities.is_empty() {
        if let Some(obj) = base.as_object_mut() {
            obj.insert("top_entities".into(), serde_json::json!(top_entities));
        }
    }
    base
}

/// 身份作用域下规则栈省略段的统一标注文案（规范授权语义决策——规则栈三层中
/// 仅 space 层有空间属性，global/owner 为跨空间全局治理层， 先例
/// 「全局层身份下省略」收口；root/本机不受影响）
pub(crate) const RULES_IDENTITY_NOTE: &str =
    "全局规则对身份不可见（global/owner 层为跨空间治理栈，身份下仅注入授权空间 space 层规则）";

/// 身份作用域生效规则栈——仅保留授权空间集内的 space 层规则。
/// 与 rules_stack（root 全层）并存：组装层按 scope 二选一。
pub(crate) fn rules_stack_scoped(conn: &Connection, spaces: &[String], allowed: &[String]) -> Vec<serde_json::Value> {
    rules_stack_multi(conn, spaces).into_iter()
        .filter(|r| r["scope"].as_str() == Some("space")
            && r["space_id"].as_str().map(|sid| allowed.iter().any(|a| a == sid)).unwrap_or(false))
        .collect()
}

/// 身份作用域简报预览——两段可过滤内容按空间渲染（近 7 天语料分组×chunks.space_id、
/// 高重要性记忆×memories.space_id）；无空间维度的全局段省略并以 notes 标注
///（insights 无空间列、flags 为全局治理面、crystals 无空间列——加列属 schema 变更
/// 超此处边界，记遗留）。root/本机不走本函数（仍读全局 briefing 文件）。
/// 多空间版身份简报预览——三段查询（近 7 天记忆计数/语料分组/
/// 高重要性记忆）space 谓词 IN 展开；单空间 IN(?2) 与等值谓词同结果（显式单空间
/// 与单空间身份零变化锚，r_mac_fix/i1 既有测试兼任）。排序键不变（语料按 n DESC、
/// 记忆按 created_at DESC），多空间并集同键全局排序。
pub(crate) fn identity_briefing_preview(mconn: &Connection, spaces: &[String]) -> (String, Vec<String>) {
    let since7_rfc = (chrono::Local::now() - chrono::Duration::days(7))
        .format("%Y-%m-%dT%H:%M:%S").to_string();
    let since7_day = (chrono::Local::now() - chrono::Duration::days(7))
        .format("%Y-%m-%d").to_string();
    let ph2 = |start: usize, n: usize| (0..n).map(|i| format!("?{}", start + i))
        .collect::<Vec<_>>().join(",");
    // 参数构造（前缀日期 + 空间集）：&dyn ToSql 统一借用（各使用点内联即弃，
    // 无生命周期外溢——闭包双借用期统一在 rustc 下不成立）
    let in_clause = ph2(2, spaces.len());
    // 近 7 天新增记忆（授权空间并集）
    let mem_new: i64 = if spaces.is_empty() { 0 } else {
        let mut sp: Vec<&dyn rusqlite::ToSql> = vec![&since7_rfc];
        sp.extend(spaces.iter().map(|s| s as &dyn rusqlite::ToSql));
        mconn.query_row(
            &format!("SELECT COUNT(*) FROM memories WHERE created_at>=?1 AND COALESCE(space_id,'default') IN ({in_clause})"),
            sp.as_slice(), |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0) };
    // 近 7 天新增语料分组（kernel.db chunks 按 space_id 并集过滤；库不可开=0 降级不阻塞）
    let kconn = Connection::open(crate::conn::kernel_db()).ok();
    let mut corpus_new: i64 = 0;
    let mut corpus_lines = String::new();
    if let Some(k) = &kconn {
        if !spaces.is_empty() {
            let mut sp: Vec<&dyn rusqlite::ToSql> = vec![&since7_day];
            sp.extend(spaces.iter().map(|s| s as &dyn rusqlite::ToSql));
            corpus_new = k.query_row(
                &format!("SELECT COUNT(DISTINCT file) FROM chunks WHERE date>=?1 AND space_id IN ({in_clause})"),
                sp.as_slice(), |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
            if let Ok(mut st) = k.prepare(
                &format!("SELECT type, COUNT(DISTINCT file) AS n, MIN(file) AS sample FROM chunks \
                 WHERE date>=?1 AND space_id IN ({in_clause}) GROUP BY type ORDER BY n DESC LIMIT 10")) {
                let mut sp2: Vec<&dyn rusqlite::ToSql> = vec![&since7_day];
                sp2.extend(spaces.iter().map(|s| s as &dyn rusqlite::ToSql));
                if let Ok(it) = st.query_map(sp2.as_slice(), |r| {
                    Ok((r.get::<_,String>(0)?, r.get::<_,i64>(1)?, r.get::<_,String>(2)?))
                }) {
                    for row in it.filter_map(row_ok) {
                        let sample: String = row.2.chars().take(60).collect();
                        corpus_lines.push_str(&format!("- **{}** ×{}：{}\n", row.0, row.1, sample));
                    }
                }
            }
        }
    }
    // 高重要性记忆（授权空间并集）
    let mut top_lines = String::new();
    if !spaces.is_empty() {
        if let Ok(mut st) = mconn.prepare(
            &format!("SELECT type, importance, title, substr(created_at,1,10) AS d FROM memories \
             WHERE importance>=0.8 AND COALESCE(space_id,'default') IN ({}) \
             ORDER BY created_at DESC LIMIT 8", ph2(1, spaces.len()))) {
            if let Ok(it) = st.query_map(spaces.iter().map(|s| s as &dyn rusqlite::ToSql)
                .collect::<Vec<_>>().as_slice(), |r| {
                Ok((r.get::<_,String>(0)?, r.get::<_,f64>(1)?, r.get::<_,String>(2)?, r.get::<_,String>(3)?))
            }) {
                for row in it.filter_map(row_ok) {
                    let title: String = row.2.chars().take(50).collect();
                    top_lines.push_str(&format!("- [{}|{}] {} ({})\n", row.0, row.1, title, row.3));
                }
            }
        }
    }
    let space_label = spaces.join(",");
    let md = format!(
        "# 简报（空间 {space_label} · 身份视角）\n\n## 近 7 天动态\n\
         - 新增记忆 {mem_new} 条；新增语料 {corpus_new} 份\n\n\
         ## 近 7 天语料（按类型）\n{corpus_lines}\n## 高重要性记忆\n{top_lines}");
    (md, vec![
        "全局简报文件对身份不可见：本预览按授权空间渲染（root/本机仍读全局文件）".to_string(),
        "洞察（insights）无空间维度，身份下省略".to_string(),
        "待处理标记（flags）为全局治理面，身份下省略".to_string(),
        "结晶计数（crystals）无空间维度，身份下省略".to_string(),
    ])
}

pub(crate) const RULES_BLOCK_BEGIN: &str = "<!-- SHUTONG:RULES:START -->";
pub(crate) const RULES_BLOCK_END: &str = "<!-- SHUTONG:RULES:END -->";

/// 纯渲染：global+owner 层生效规则 → AGENTS.md 托管区块（空间层随上下文包按需注入，不进全局文件）
pub(crate) fn rules_block_markdown(stack: &[(String, String, String)]) -> String {
    let mut body = String::new();
    let mut last = String::new();
    for (scope, title, content) in stack {
        if *scope != last { body.push_str(&format!("\n### {scope} 层\n")); last = scope.clone(); }
        body.push_str(&format!("- **{title}**：{content}\n"));
    }
    if body.is_empty() { body = "\n（暂无生效规则）\n".into(); }
    format!("\n{RULES_BLOCK_BEGIN}\n## Shutong 规则栈（自动同步，勿手改本区块）\n{body}{RULES_BLOCK_END}\n")
}

// 限制宿主规则区块的字符数，减少每次会话的上下文开销。

/// 宿主注入行——比旧三元组 (scope,title,content) 多带取舍所需元数据（id 上报
/// dropped、kind/created_by/confidence/updated_at 供 rules_priority_cmp 排序）。
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RuleRow {
    pub(crate) id: String,
    pub(crate) scope: String,
    pub(crate) kind: String,
    pub(crate) title: String,
    pub(crate) content: String,
    pub(crate) confidence: f64,
    pub(crate) created_by: String,
    pub(crate) updated_at: String,
}

/// 区块预算解析（纯函数可测）——缺省 6000 字符；`0`=不限（等价旧全量注入）；
/// 非法值回落缺省。入口 rules_budget 读环境变量（测试一律走本函数或带 budget 参数的
/// 函数，不要在测试里 set_var——测试进程多线程共享环境变量）。
pub(crate) fn rules_budget_from(raw: Option<&str>) -> usize {
    match raw {
        None => 6000,
        Some(s) => s.trim().parse::<usize>().unwrap_or(6000),
    }
}

/// 区块预算入口（ST_RULES_BUDGET_CHARS，先例 ST_QUEUE_TIMEOUT_SECS / ST_LLM_DAILY_BUDGET）
pub(crate) fn rules_budget() -> usize {
    rules_budget_from(std::env::var("ST_RULES_BUDGET_CHARS").ok().as_deref())
}

/// 预算取舍的保真优先序（纯函数可测）——与 st-cli 钩子侧 hook_rules_priority_cmp
/// 为同一取舍规则的两份实现（内核侧基于 RuleRow、钩子侧基于 context_bundle 的 JSON
/// 字段，st-cli 独立 bin 读不到内核 rules_api），改动须同步：
/// 层序 scope 升序（global 先于 owner，同旧注入序）→ 层内 manual 先于 learned →
/// manual 层内 nmem-import 批量导入排其它 manual 之后（人工规则优先保真）→
/// learned 层内 confidence 降序 → updated_at 降序 → 键全等按 id 升序（确定性兜底）。
pub(crate) fn rules_priority_cmp(a: &RuleRow, b: &RuleRow) -> std::cmp::Ordering {
    use std::cmp::Ordering as O;
    // 1) 层序：字典序恰同注入序（global < owner）
    match a.scope.cmp(&b.scope) { O::Equal => {} o => return o }
    // 2) kind：manual(0) 先于 learned(1)
    let k = |r: &RuleRow| if r.kind == "learned" { 1u8 } else { 0u8 };
    match k(a).cmp(&k(b)) { O::Equal => {} o => return o }
    // 3) manual 层内：nmem-import 批量导入靠后
    let imp = |r: &RuleRow| (r.kind != "learned" && r.created_by == "nmem-import") as u8;
    match imp(a).cmp(&imp(b)) { O::Equal => {} o => return o }
    // 4) learned 层内：confidence 降序（f64 无 Ord，partial_cmp 兜底 Equal）
    let c = |r: &RuleRow| if r.kind == "learned" { r.confidence } else { 0.0 };
    match c(b).partial_cmp(&c(a)) { Some(O::Equal) | None => {} Some(o) => return o }
    // 5) updated_at 降序
    match b.updated_at.cmp(&a.updated_at) { O::Equal => {} o => return o }
    // 6) 键全等：id 升序（输出完全确定，测试可锁定）
    a.id.cmp(&b.id)
}

/// 宿主注入行选取（global/owner 层 active 规则）。budget=0 保持旧 SQL 序与行序
/// （保持原有行为锚，渲染须与旧路径逐字节一致）；budget>0 取回后按 rules_priority_cmp
/// 稳定排序（预算态以保真优先级为准，不再同旧 updated_at 升序）。
pub(crate) fn rules_host_rows(conn: &Connection, budget: usize) -> Vec<RuleRow> {
    let mut rows: Vec<RuleRow> = Vec::new();
    if let Ok(mut st) = conn.prepare(
        "SELECT id,scope,kind,title,content,confidence,created_by,updated_at FROM guidance_rules
         WHERE status='active' AND scope IN ('global','owner') ORDER BY scope, updated_at") {
        if let Ok(it) = st.query_map([], |r| Ok(RuleRow {
            id: r.get(0)?, scope: r.get(1)?, kind: r.get(2)?, title: r.get(3)?,
            content: r.get(4)?, confidence: r.get(5)?, created_by: r.get(6)?,
            updated_at: r.get(7)? })) {
            rows.extend(it.filter_map(row_ok));
        }
    }
    if budget > 0 { rows.sort_by(rules_priority_cmp); } // sort_by 稳定：等键保持取回序
    rows
}

/// rules_stack JSON 行 → RuleRow（缺字段按空串/0 处理，与钩子侧比较器同口径；
/// bootstrap 的 rules-list/rules-render 预算元信息经此复用同一套取舍）。
pub(crate) fn rule_row_from_json(v: &serde_json::Value) -> RuleRow {
    RuleRow {
        id: v["id"].as_str().unwrap_or("").to_string(),
        scope: v["scope"].as_str().unwrap_or("").to_string(),
        kind: v["kind"].as_str().unwrap_or("").to_string(),
        title: v["title"].as_str().unwrap_or("").to_string(),
        content: v["content"].as_str().unwrap_or("").to_string(),
        confidence: v["confidence"].as_f64().unwrap_or(0.0),
        created_by: v["created_by"].as_str().unwrap_or("").to_string(),
        updated_at: v["updated_at"].as_str().unwrap_or("").to_string(),
    }
}

/// 带尾注的预算版区块渲染（内部复用 rules_block_markdown——旧函数签名与既有输入
/// 的输出保持原样，alias.rs r13_2_tests 直接断言它）。dropped 非空时在 END 标记之前
/// 插单独一行尾注；kept 为空时沿用旧「（暂无生效规则）」占位再接尾注。
pub(crate) fn rules_block_markdown_budgeted(kept: &[RuleRow], dropped_ids: &[String], budget: usize) -> String {
    let stack: Vec<(String, String, String)> = kept.iter()
        .map(|r| (r.scope.clone(), r.title.clone(), r.content.clone())).collect();
    let base = rules_block_markdown(&stack);
    if dropped_ids.is_empty() { return base; }
    let footer = format!(
        "> 另有 {} 条规则未注入（预算 {} 字符）；完整栈见 `GET /api/v2/rules` 或 context_bundle\n",
        dropped_ids.len(), budget);
    // base 以 "{END}\n" 结尾——截掉后重拼，尾注单独一行且在 END 之前
    let cut = base.len() - RULES_BLOCK_END.len() - 1;
    format!("{}{}{RULES_BLOCK_END}\n", &base[..cut], footer)
}

/// 整个托管区块（含标记/层标题/尾注）的字符数——取舍口径的度量单位（按字符不按
/// 字节，中英混排同口径）。dropped 只参与计数，占位空串即可。
fn rules_block_chars(kept: &[RuleRow], dropped_n: usize, budget: usize) -> usize {
    let dropped = vec![String::new(); dropped_n];
    rules_block_markdown_budgeted(kept, &dropped, budget).chars().count()
}

/// 预算取舍（纯函数可测）。budget=0 不限全保；budget>0 按序逐条试放——追加候选后
/// 用 rules_block_markdown 实际渲染量字符数，放得下留、放不下跳过继续（确定性、尽量
/// 填满）；看完全部若 dropped 非空须补尾注，尾注挤爆预算时从 kept 尾部逐条回挪
/// dropped 直到放得下（kept 空且仍超=预算连空栈加尾注都容不下，无更优解，原样输出）。
/// dropped_ids 按原序输出（以原下标重排，回挪不乱序）。
pub(crate) fn rules_budget_select(rows: &[RuleRow], budget: usize) -> (Vec<RuleRow>, Vec<String>) {
    // 试放以「下标集」记账，度量时才物化 kept 行（免中间 clone 传染主循环）；
    // 主体外提为 budget_select_by（与空间子块共用骨架，本函数保持原有行为）
    let measure = |kept_idx: &[usize], dropped_n: usize| -> usize {
        let kept: Vec<RuleRow> = kept_idx.iter().map(|&k| rows[k].clone()).collect();
        rules_block_chars(&kept, dropped_n, budget)
    };
    budget_select_by(rows, budget, measure)
}

/// 空间子块预算解析（纯函数可测）——缺省 3000 字符；`0`=不限；
/// 非法值回落缺省（口径同 rules_budget_from；入口 rules_space_budget 读
/// ST_RULES_SPACE_BUDGET_CHARS，测试一律走本函数或带 budget 参数的函数）。
pub(crate) fn rules_space_budget_from(raw: Option<&str>) -> usize {
    match raw {
        None => 3000,
        Some(s) => s.trim().parse::<usize>().unwrap_or(3000),
    }
}

/// 空间子块预算入口（ST_RULES_SPACE_BUDGET_CHARS）
pub(crate) fn rules_space_budget() -> usize {
    rules_space_budget_from(std::env::var("ST_RULES_SPACE_BUDGET_CHARS").ok().as_deref())
}

/// 空间子块候选行——status='active' AND scope='space' AND space_id=?。
/// budget>0 按规则栈保真优先序稳定排序（与 rules_host_rows 预算态同口径）；budget=0
/// 保持 SQL 序（保持原有行为锚同款）。
pub(crate) fn rules_space_rows(conn: &Connection, space_id: &str, budget: usize) -> Vec<RuleRow> {
    let mut rows: Vec<RuleRow> = Vec::new();
    if let Ok(mut st) = conn.prepare(
        "SELECT id,scope,kind,title,content,confidence,created_by,updated_at FROM guidance_rules
         WHERE status='active' AND scope='space' AND space_id=? ORDER BY scope, updated_at") {
        if let Ok(it) = st.query_map([space_id], |r| Ok(RuleRow {
            id: r.get(0)?, scope: r.get(1)?, kind: r.get(2)?, title: r.get(3)?,
            content: r.get(4)?, confidence: r.get(5)?, created_by: r.get(6)?,
            updated_at: r.get(7)? })) {
            rows.extend(it.filter_map(row_ok));
        }
    }
    if budget > 0 { rows.sort_by(rules_priority_cmp); }
    rows
}

/// 空间子块渲染（纯函数可测）——`\n### 项目规则（空间：<名>）\n` 标题 +
/// kept 行 `- **<title>**：<content>\n` + 被裁尾注（仅当有被裁）。绑定空间没有生效
/// 规则（kept/dropped 皆空）→ 标题 + 「（该空间暂无生效规则）」一行（运维同步后一眼
/// 能看出绑定已生效）。
pub(crate) fn rules_space_block_markdown(kept: &[RuleRow], dropped_ids: &[String],
    space_name: &str, budget: usize) -> String {
    let mut b = format!("\n### 项目规则（空间：{space_name}）\n");
    if kept.is_empty() && dropped_ids.is_empty() {
        b.push_str("（该空间暂无生效规则）\n");
        return b;
    }
    for r in kept {
        b.push_str(&format!("- **{}**：{}\n", r.title, r.content));
    }
    if !dropped_ids.is_empty() {
        b.push_str(&format!(
            "> 另有 {} 条项目规则未注入（预算 {budget} 字符）；完整栈见 `GET /api/v2/rules` 或 context_bundle\n",
            dropped_ids.len()));
    }
    b
}

/// 空间子块预算取舍——算法与 rules_budget_select 完全同一套（共用
/// budget_select_by），度量只算子块自身（从 `\n### 项目规则` 到它的尾注）。
pub(crate) fn rules_space_budget_select(rows: &[RuleRow], budget: usize, space_name: &str)
    -> (Vec<RuleRow>, Vec<String>) {
    let measure = |kept_idx: &[usize], dropped_n: usize| -> usize {
        let kept: Vec<RuleRow> = kept_idx.iter().map(|&k| rows[k].clone()).collect();
        let dropped = vec![String::new(); dropped_n];
        rules_space_block_markdown(&kept, &dropped, space_name, budget).chars().count()
    };
    budget_select_by(rows, budget, measure)
}

/// 把空间子块插进基础区块的 END 标记之前（纯函数可测；base 以
/// `{RULES_BLOCK_END}\n` 结尾——与 rules_block_markdown_budgeted 同款截拼）。
pub(crate) fn rules_block_with_space_subblock(base_section: &str, subblock: &str) -> String {
    let cut = base_section.len() - RULES_BLOCK_END.len() - 1;
    format!("{}{}{RULES_BLOCK_END}\n", &base_section[..cut], subblock)
}

/// 试放-跳过-尾注回挪的共用骨架（原 rules_budget_select 主体外提——
/// 基础区块与空间子块两处共用同一套整条取舍算法；budget=0 不限全保行为同旧）。
fn budget_select_by<F>(rows: &[RuleRow], budget: usize, measure: F) -> (Vec<RuleRow>, Vec<String>)
where F: Fn(&[usize], usize) -> usize {
    if budget == 0 { return (rows.to_vec(), Vec::new()); }
    let mut kept: Vec<usize> = Vec::new();
    let mut dropped: Vec<usize> = Vec::new();
    for i in 0..rows.len() {
        kept.push(i);
        if measure(&kept, dropped.len()) > budget { kept.pop(); dropped.push(i); }
    }
    while !dropped.is_empty() && measure(&kept, dropped.len()) > budget {
        match kept.pop() { Some(i) => dropped.push(i), None => break }
    }
    dropped.sort_unstable();
    let kept_rows: Vec<RuleRow> = kept.iter().map(|&k| rows[k].clone()).collect();
    let dropped_ids: Vec<String> = dropped.iter().map(|&k| rows[k].id.clone()).collect();
    (kept_rows, dropped_ids)
}

/// 预算元信息（bootstrap rules-list/rules-render 共用）——对给定规则栈（JSON 形态）
/// 施加同一套取舍（budget>0 先按 rules_priority_cmp 稳定排序，同 rules_host_rows 预算态），
/// 回报 limit/kept_chars（预算版区块字符数）/dropped_ids。
pub(crate) fn rules_budget_info(stack: &[serde_json::Value], budget: usize) -> serde_json::Value {
    let mut rows: Vec<RuleRow> = stack.iter().map(rule_row_from_json).collect();
    if budget > 0 { rows.sort_by(rules_priority_cmp); }
    let (kept, dropped) = rules_budget_select(&rows, budget);
    let kept_chars = rules_block_markdown_budgeted(&kept, &dropped, budget).chars().count();
    serde_json::json!({"limit": budget, "kept_chars": kept_chars,
        "dropped_ids": dropped})
}

/// 简报预览限幅常量（context_bundle 两分支共用；root 分支原硬编码 2000）
pub(crate) const BRIEFING_PREVIEW_CHARS: usize = 2000;

/// 简报预览按行边界截断（纯函数可测）——字符数 ≤ max 原样返回；超长截前 max 字符
/// 后回退到最后一个换行（不留半行）、去掉尾部空行，末尾补一行说明；前 max 字符内无
/// 换行则硬切后直接补说明行。替代旧 take(2000) 硬切（半行灌会话上下文难读难归因）。
pub(crate) fn briefing_preview_clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max { return text.to_string(); }
    let head: String = text.chars().take(max).collect();
    let cut = match head.rfind('\n') {
        Some(i) => &head[..i],
        None => head.as_str(),
    };
    let cut = cut.trim_end_matches(['\n', '\r', ' ', '\t']);
    if cut.is_empty() { return "…（简报预览已截断）".into(); }
    format!("{cut}\n…（简报预览已截断）")
}

/// 宿主注入：规则变更时同步 AGENTS.md 托管区块（与 st-cli 的 SHUTONG:SKILLS 技能区块同文件不同区块，互不干扰）。
/// 只维护已存在文件；无区块且无生效规则时不追加（不污染空栈宿主）。
/// 拆出可注入版 rules_sync_hosts_to（落点/预算外提为参数，可测）；本入口保持现
/// 调用签名，读环境变量预算与全部配置落点，返回同步报告（原调用点忽略返回值）。
/// 落点集改走 rules_sync_host_specs（ST_RULES_HOSTS 段可带 =空间 绑定；
/// 全部段不带绑定时与旧落点集逐项相同）。
pub(crate) fn rules_sync_hosts() -> Vec<SyncReport> {
    rules_sync_hosts_to_specs(&rules_sync_host_specs(), rules_budget(), rules_space_budget())
}

/// `ST_RULES_HOSTS` 解析——逗号分隔的额外落点，逐段去首尾空白、空段丢弃、保序。
/// 纯函数可测；不设或空串 = 无额外落点（落点集与此前逐字节相同）。
/// 保留为纯路径形态（规范「或并存」项：纯路径解析的既有测试仍锁它；
/// lib 侧由 rules_sync_host_specs 间接派生，本体仅测试引用——同款 allow）。
#[allow(dead_code)]
pub(crate) fn rules_extra_hosts_from(raw: Option<&str>) -> Vec<std::path::PathBuf> {
    raw.map(|s| s.split(',')
        .map(|x| x.trim())
        .filter(|x| !x.is_empty())
        .map(std::path::PathBuf::from)
        .collect())
        .unwrap_or_default()
}

// ═══ 落点支持 `路径=空间` 绑定 ═══

/// 落点段解析形态——路径 + 可选空间绑定（`<路径>=<空间id>`）
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SyncHost {
    pub(crate) path: std::path::PathBuf,
    pub(crate) space: Option<String>,
}

/// 单段解析（纯函数可测）——按最后一个 `=` 切分，右侧非空才算绑定；
/// 右侧为空 = 不绑定、取左侧为路径（路径不含 `=`）。路径本身含 `=` 的落点用不了
/// 绑定语法（CLI-GUIDE 声明）；空段 / 无路径的绑定段报错（调用方丢弃）。
pub(crate) fn rules_host_spec_parse(seg: &str) -> Result<SyncHost, String> {
    let s = seg.trim();
    if s.is_empty() { return Err("落点段为空".into()); }
    let (path, space) = match s.rsplit_once('=') {
        Some((p, right)) if !right.trim().is_empty() => (p.trim(), Some(right.trim().to_string())),
        Some((p, _)) => (p.trim(), None),
        None => (s, None),
    };
    if path.is_empty() { return Err(format!("落点路径为空: {seg}")); }
    Ok(SyncHost { path: std::path::PathBuf::from(path), space })
}

/// `ST_RULES_HOSTS` 段解析（SyncHost 形态）——逗号分隔、逐段去首尾
/// 空白、空段丢弃、保序（旧 rules_extra_hosts_from 的外延：段可带 =空间 绑定）。
pub(crate) fn rules_host_specs_from(raw: Option<&str>) -> Vec<SyncHost> {
    raw.map(|s| s.split(',')
        .map(|x| x.trim())
        .filter(|x| !x.is_empty())
        .filter_map(|x| rules_host_spec_parse(x).ok())
        .collect())
        .unwrap_or_default()
}

/// ROUTE `st-kernel rules-sync` 的命令行参数 → 落点段。空参 / 纯空白参保持
/// 旧语义——当空路径处理（读不到即静默跳过、不中止其余点名段）。不能滤掉：
/// only 一旦为空，rules_sync_selected_specs 会走「全部配置落点」分支（含机器人宿主
/// 文件），与操作者「点名同步」的意图相反。其余解析错误（如绑定语法缺路径）原样上抛，
/// 由调用方报错退出（绑定是新语法，无旧行为可守）。
pub(crate) fn rules_sync_args_specs(args: &[String]) -> Result<Vec<SyncHost>, String> {
    args.iter().map(|seg| {
        if seg.trim().is_empty() {
            Ok(SyncHost { path: std::path::PathBuf::from(seg), space: None })
        } else {
            rules_host_spec_parse(seg)
        }
    }).collect()
}

/// 全部配置落点（SyncHost 形态）= 内置两落点 + `ST_RULES_HOSTS` 各段
///（排在内置之后）。同一路径既有内置条目又有 `ST_RULES_HOSTS` 条目时，`ST_RULES_HOSTS`
/// 那条生效、内置的同路径条目丢弃（无论是否带绑定）——机器人宿主文件可经 plist 绑到
/// 机器人空间。路径相等按字符串精确比较（不做规范化）。
/// 内置两落点 = `{repo_root}/../AGENTS.md`、`$HOME/.openclaw/workspace/AGENTS.md`。
/// 为什么要追加落点（U1b 沿革）：内置第一落点由 `repo_root` 推导，而 `repo_root` =
/// `{data_root}/..`——生产内核 `ST_HOME=~/.shutong` 时它解析到家目录，首落点算成
/// `/Users/AGENTS.md`（不存在 → 跳过），项目目录的 AGENTS.md 自数据迁正后无人同步
/// 。落点因机而异，故用环境变量由 launchd plist 配置。
pub(crate) fn rules_sync_host_specs() -> Vec<SyncHost> {
    let home = std::env::var("HOME").unwrap_or_default();
    let mut hosts = vec![
        SyncHost { path: std::path::PathBuf::from(format!("{}/../AGENTS.md", repo_root())), space: None },
        SyncHost { path: std::path::PathBuf::from(format!("{home}/.openclaw/workspace/AGENTS.md")), space: None },
    ];
    for spec in rules_host_specs_from(std::env::var("ST_RULES_HOSTS").ok().as_deref()) {
        hosts.retain(|h| h.path != spec.path);
        hosts.push(spec);
    }
    hosts
}

/// 全部配置落点（纯路径形态）——ROUTE 票起由 rules_sync_host_specs 派生；
/// 全部段不带绑定时路径序列与 逐项相同（/ 锚）。本体仅测试引用
/// （/W4 序列锚与运维排查面），lib 侧调用点已改走 specs——同款 allow。
#[allow(dead_code)]
pub(crate) fn rules_sync_host_paths() -> Vec<std::path::PathBuf> {
    rules_sync_host_specs().into_iter().map(|h| h.path).collect()
}

/// `st-kernel rules-sync` 的落点选择——点名了落点就只同步这些（运维定点写一个
/// 宿主、不碰其余落点）；一个没点 = 全部配置落点（规则新建/激活与每日老化任务同一路径）。
/// 保留纯路径形态（不带绑定的点名保持原有行为， 锚）；带绑定走 _specs 版。
/// lib 侧调用点已改走 rules_sync_selected_specs（bootstrap rules-sync 分支
/// 吃新解析器）；本纯路径形态保留给既有测试（ 锚与 U1b 点名落点测试）——test-only
/// 活代码，同款 allow。
#[allow(dead_code)]
pub(crate) fn rules_sync_selected(only: &[std::path::PathBuf]) -> Vec<SyncReport> {
    if only.is_empty() { rules_sync_hosts() }
    else { rules_sync_hosts_to(only, rules_budget()) }
}

/// 落点选择（SyncHost 形态）——点名了绑定落点就只同步这些；一个没点 =
/// 全部配置落点（含 ST_RULES_HOSTS 绑定段）。
pub(crate) fn rules_sync_selected_specs(only: &[SyncHost]) -> Vec<SyncReport> {
    if only.is_empty() { rules_sync_hosts() }
    else { rules_sync_hosts_to_specs(only, rules_budget(), rules_space_budget()) }
}

/// 单宿主同步结果——before/after_chars 按宿主文件全文字符计；dropped_ids=本次预算
/// 裁掉的规则 id（bootstrap rules-sync 子命令逐行打印的就是它）。
/// 增三键：space=绑定空间 id（未绑定 None）；dropped_space_ids=空间子块
/// 被裁的规则 id；error=落点级错误（如绑定空间不存在——该落点跳过不写）。未绑定
/// 落点三键恒 None/空（ 锚）。
#[derive(Clone, Debug)]
pub(crate) struct SyncReport {
    pub(crate) path: std::path::PathBuf,
    pub(crate) changed: bool,
    pub(crate) before_chars: usize,
    pub(crate) after_chars: usize,
    pub(crate) dropped_ids: Vec<String>,
    pub(crate) space: Option<String>,
    pub(crate) dropped_space_ids: Vec<String>,
    pub(crate) error: Option<String>,
}

/// 宿主注入可测版（纯路径形态）——委托 specs 版（全部按未绑定处理），行为与
/// 逐字节一致（/ 锚）。lib 侧调用点已改走 specs 版，本体仅既有测试引用
///（u1 sync 三测）——test-only 活代码，同款 allow。
#[allow(dead_code)]
pub(crate) fn rules_sync_hosts_to(hosts: &[std::path::PathBuf], budget: usize) -> Vec<SyncReport> {
    let specs: Vec<SyncHost> = hosts.iter()
        .map(|p| SyncHost { path: p.clone(), space: None }).collect();
    rules_sync_hosts_to_specs(&specs, budget, rules_space_budget())
}

/// 宿主注入（SyncHost 形态）——未绑定落点走旧实现保持一致（ 锚）；
/// 绑定落点在基础区块 END 标记之前插入空间子块（候选=绑定空间 active 的 space 层规则，
/// 预算入参 space_budget 对应 ST_RULES_SPACE_BUDGET_CHARS 缺省 3000、0=不限，度量只算
/// 子块自身；基础区块的选取与渲染不受绑定影响）。绑定的空间不存在 → 该落点跳过不写、
/// 报告带错误、运行日志 warn（不许悄悄当未绑定处理）。空间预算作入参而非读 env——
/// 测试不 set_var（纪律 5），入口函数代读。
pub(crate) fn rules_sync_hosts_to_specs(hosts: &[SyncHost], budget: usize, space_budget: usize)
    -> Vec<SyncReport> {
    let conn = mem_db(); guidance_ensure(&conn);
    let rows = rules_host_rows(&conn, budget);
    let (kept, dropped_ids) = rules_budget_select(&rows, budget);
    let section = rules_block_markdown_budgeted(&kept, &dropped_ids, budget);
    let mut reports: Vec<SyncReport> = Vec::new();
    for h in hosts {
        // 事故护栏（仅测试构建）：同步只许写临时目录下的落点，越界当场失败。
        // 内置第二落点在 $HOME 下——测试若只钉 ST_HOME 不钉 HOME，全落点同步会把空栈区块
        // 写进真实的机器人宿主文件（「空栈写进真实 AGENTS.md」、发版门
        // 测试门每次跑都清空 16 条规则的区块，两次同根）。此前是静默改写，无从察觉；改为
        // 失败即响，漏钉 HOME 的夹具过不了测试门。发布件不编译此检查，生产行为不变。
        // 空路径豁免：它不可能是真实宿主文件（读不到即跳过），rules-sync 空参占位的
        // 回归测试（sync_args_empty_keeps_placeholder_never_means_all_hosts）靠它走同步。
        #[cfg(test)]
        if !h.path.as_os_str().is_empty() && !test_host_within_temp(&h.path) {
            panic!("测试禁止同步写临时目录之外的宿主文件: {}（测试夹具须同时钉住 HOME 与 ST_HOME，\
                    见 u1_rules_budget_tests::U1bEnv）", h.path.display());
        }
        // 绑定落点先验空间存在性——不存在则跳过不写（不许悄悄当未绑定处理）
        if let Some(sid) = &h.space {
            let exists: i64 = conn.query_row("SELECT COUNT(*) FROM spaces WHERE id=?", [sid],
                |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
            if exists == 0 {
                let msg = format!("绑定空间不存在，落点跳过不写: {sid}");
                log_event("warn", "rules-sync", &format!("host={} {}", h.path.display(), msg));
                reports.push(SyncReport { path: h.path.clone(), changed: false,
                    before_chars: 0, after_chars: 0, dropped_ids: Vec::new(),
                    space: Some(sid.clone()), dropped_space_ids: Vec::new(), error: Some(msg) });
                continue;
            }
        }
        let (section_h, sub_dropped) = match &h.space {
            None => (section.clone(), Vec::new()),
            Some(sid) => {
                // 空间名取 spaces.name（缺则用 id）；子块整条取舍复用 rules_budget_select
                // 同一套算法，度量只算子块自身；基础区块选取与渲染不受绑定影响
                let space_name: String = conn.query_row(
                    "SELECT name FROM spaces WHERE id=?", [sid], |r| r.get(0))
                    .unwrap_or_else(|_| sid.clone());
                let srows = rules_space_rows(&conn, sid, space_budget);
                let (skept, sdropped) = rules_space_budget_select(&srows, space_budget, &space_name);
                let sub = rules_space_block_markdown(&skept, &sdropped, &space_name, space_budget);
                (rules_block_with_space_subblock(&section, &sub), sdropped)
            }
        };
        let kept_base_empty = kept.is_empty() && sub_dropped.is_empty()
            && h.space.as_ref().map_or(true, |sid| {
                rules_space_rows(&conn, sid, space_budget).is_empty()
            });
        let mut rep_space = h.space.clone();
        let rep_dropped_space: Vec<String> = sub_dropped.clone();
        let rep_error: Option<String> = None;
        let Ok(old) = std::fs::read_to_string(&h.path) else { continue };
        let new = if let Some((pre, rest)) = old.split_once(RULES_BLOCK_BEGIN) {
            let post = rest.split_once(RULES_BLOCK_END).map(|(_, t)| t).unwrap_or("");
            format!("{}{}{}", pre.trim_end_matches('\n'), section_h, post.trim_start_matches('\n'))
        } else if kept_base_empty {
            // 旧口径：宿主无区块且（基础栈空 + 空间子块也空）时不追加——不写不日志，
            // 但回报一条 changed=false
            reports.push(SyncReport { path: h.path.clone(), changed: false,
                before_chars: old.chars().count(), after_chars: old.chars().count(),
                dropped_ids: dropped_ids.clone(), space: rep_space.take(),
                dropped_space_ids: Vec::new(), error: None });
            continue;
        } else {
            format!("{}\n{}", old.trim_end_matches('\n'), section_h)
        };
        let changed = new != old;
        if changed { let _ = std::fs::write(&h.path, &new); }
        // 同步留痕（日志可丢，服务不可僵）——ROUTE 票起绑定落点行尾追加
        // space=/dropped_space=（未绑定落点日志行格式不变）
        let suffix = rep_space.as_ref().map(|sid|
            format!(" space={sid} dropped_space={}", sub_dropped.len())).unwrap_or_default();
        log_event("info", "rules-sync", &format!(
            "host={} changed={} before_chars={} after_chars={} dropped={} ids={}{}",
            h.path.display(), changed, old.chars().count(), new.chars().count(),
            dropped_ids.len(), dropped_ids.join(","), suffix));
        reports.push(SyncReport { path: h.path.clone(), changed,
            before_chars: old.chars().count(), after_chars: new.chars().count(),
            dropped_ids: dropped_ids.clone(), space: rep_space,
            dropped_space_ids: rep_dropped_space, error: rep_error });
    }
    reports
}

/// 事故护栏的判定（仅测试构建）：落点是否在临时目录下。两侧都再按规范化
/// 路径比一次——macOS 的 /var 是 /private/var 的符号链接，夹具若经 canonicalize 得到的
/// 是真实路径，不规范化会误判成越界。
#[cfg(test)]
fn test_host_within_temp(p: &std::path::Path) -> bool {
    let t = std::env::temp_dir();
    if p.starts_with(&t) { return true; }
    let pc = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    t.canonicalize().map_or(false, |tc| pc.starts_with(tc))
}

/// AGENTS.md 注入段（SHUTONG:RULES block）：生效规则栈编译为 markdown
pub(crate) fn rules_render_markdown(space: &str) -> String {
    let conn = mem_db(); guidance_ensure(&conn);
    let stack = rules_stack(&conn, space);
    let mut md = String::from("<!-- SHUTONG:RULES:START -->\n## Shutong 规则栈（自动同步，勿手改本区块）\n");
    let mut last_scope = "";
    for r in &stack {
        let scope = r["scope"].as_str().unwrap_or("");
        if scope != last_scope {
            md.push_str(&format!("\n### {scope} 层\n\n"));
            last_scope = scope;
        }
        md.push_str(&format!("- **{}**：{}\n", r["title"].as_str().unwrap_or(""), r["content"].as_str().unwrap_or("")));
    }
    if stack.is_empty() { md.push_str("\n（暂无生效规则）\n"); }
    md.push_str("<!-- SHUTONG:RULES:END -->\n");
    md
}

// ═══ 变更影响知识包（diff-aware context pack）═══
// 安全红线：diff_text/ticket 只作查询输入合成关键词，绝不落库、不写日志
// （不进 query_log/audit_log，不 println——评审代码全文不进记忆库）。

pub(crate) fn pack_push_keyword(out: &mut Vec<String>, seen: &mut std::collections::HashSet<String>, k: &str) {
    let k = k.trim().to_lowercase();
    if k.chars().count() < 2 || k.len() > 64 || seen.contains(&k) { return; }
    seen.insert(k.clone());
    out.push(k);
}

/// 关键词抽取（纯函数可测）：ASCII 词段扫描——路径拆段+文件名词干、git SHA（≥7 位十六进制）、
/// 标识符/类名/工单号（≥4，对齐 tokenize_zh 口径）；中文残段 jieba 分词收 ≥2 字词。
/// 去重保序，上限 24。输入源：diff_text → ticket → query（顺序即优先级）。
pub(crate) fn extract_pack_keywords(query: &str, diff_text: &str, ticket: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let scan = |text: &str, out: &mut Vec<String>, seen: &mut std::collections::HashSet<String>| {
        let bytes = text.as_bytes();
        let is_word = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/');
        let mut i = 0usize;
        while i < bytes.len() {
            if !is_word(bytes[i]) { i += 1; continue; }
            let start = i;
            while i < bytes.len() && is_word(bytes[i]) { i += 1; }
            let w = &text[start..i];
            if w.contains('/') {
                // 路径：收各段与文件名词干（kernel.rs → kernel）
                for seg in w.split('/').filter(|s| !s.is_empty()) {
                    let stem = seg.split_once('.').map(|(s, _)| s).unwrap_or(seg);
                    if stem.chars().next().is_some_and(|c| c.is_ascii_alphanumeric()) {
                        pack_push_keyword(out, seen, stem);
                    }
                }
            } else if w.len() >= 7 && w.chars().all(|c| c.is_ascii_hexdigit()) {
                pack_push_keyword(out, seen, w); // git SHA / 十六进制提交号（a1b2c3d4e）
            } else if w.len() >= 4 {
                pack_push_keyword(out, seen, w); // 类名/工单号/标识符（1000001）
            }
        }
    };
    scan(diff_text, &mut out, &mut seen);
    scan(ticket, &mut out, &mut seen);
    scan(query, &mut out, &mut seen);
    let cjk: String = format!("{diff_text} {ticket} {query}").chars()
        .filter(|c| !c.is_ascii()).collect();
    for tok in tokenize_zh(&cjk) {
        if tok.chars().count() >= 2 && !tok.chars().all(|c| c.is_ascii()) {
            pack_push_keyword(&mut out, &mut seen, &tok);
        }
    }
    out.truncate(24);
    out
}

/// 规则栈关键词匹配（纯函数可测）：title+content 命中 ≥1 关键词才收，按命中数降序（命中数=权重）。
pub(crate) fn rules_keyword_matches(stack: &[serde_json::Value], keywords: &[String])
    -> Vec<(serde_json::Value, usize)> {
    let mut out: Vec<(serde_json::Value, usize)> = stack.iter().filter_map(|r| {
        let hay = format!("{} {}", r["title"].as_str().unwrap_or(""),
            r["content"].as_str().unwrap_or("")).to_lowercase();
        let n = keywords.iter().filter(|k| hay.contains(k.as_str())).count();
        (n > 0).then(|| (r.clone(), n))
    }).collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then(b.0["updated_at"].as_str().cmp(&a.0["updated_at"].as_str())));
    out
}

/// 检索结果三级分桶（纯函数可测）：lesson/decision→must_read，context→background，其余→related。
/// 各桶内部按检索得分降序（lesson/decision 加权体现在必读位次，规则条目由组装层前置）。
pub(crate) fn pack_partition_memories(results: &[serde_json::Value])
    -> (Vec<serde_json::Value>, Vec<serde_json::Value>, Vec<serde_json::Value>) {
    // 出处 uri 随条目下沉（mem://memory/{id}）——三级包消费方免得再自己拼
    let slim = |r: &serde_json::Value| serde_json::json!({
        "kind": "memory", "id": r["id"],
        "uri": format!("mem://memory/{}", r["id"].as_str().unwrap_or("")),
        "title": r["title"], "type": r["type"],
        "text": r["text"], "score": r["score"], "date": r["date"]});
    let mut must: Vec<serde_json::Value> = vec![];
    let mut rel: Vec<serde_json::Value> = vec![];
    let mut bg: Vec<serde_json::Value> = vec![];
    for r in results {
        match r["type"].as_str().unwrap_or("") {
            "lesson" | "decision" => must.push(slim(r)),
            "context" => bg.push(slim(r)),
            _ => rel.push(slim(r)),
        }
    }
    let by_score = |a: &serde_json::Value, b: &serde_json::Value| {
        b["score"].as_f64().partial_cmp(&a["score"].as_f64()).unwrap_or(std::cmp::Ordering::Equal)
    };
    must.sort_by(|a, b| by_score(a, b));
    rel.sort_by(|a, b| by_score(a, b));
    (must, rel, bg)
}

/// 图谱邻域路：种子关键词逐个试（命中 ≤5 个种子），节点/边按 key 去重合并。
/// 图谱空结果不阻塞（部分语料边稀疏兜底靠检索路，见调研文档风险节）。
pub(crate) fn pack_graph_lane(kconn: &Connection, seeds: &[String], depth: usize, limit: usize)
    -> (Vec<serde_json::Value>, Vec<serde_json::Value>, usize) {
    let mut nodes: Vec<serde_json::Value> = vec![];
    let mut edges: Vec<serde_json::Value> = vec![];
    let mut seen_n: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut seen_e: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut hits = 0usize;
    for seed in seeds {
        if hits >= 5 { break; }
        let nb = graph_neighborhood_asof(kconn, seed, depth, limit, None);
        if nb["error"].is_string() { continue; }
        hits += 1;
        for n in nb["nodes"].as_array().into_iter().flatten() {
            let Some(name) = n["name"].as_str() else { continue };
            if seen_n.insert(name.to_string()) { nodes.push(n.clone()); }
        }
        for e in nb["edges"].as_array().into_iter().flatten() {
            let key = format!("{}|{}|{}|{}", e["a"].as_str().unwrap_or(""),
                e["b"].as_str().unwrap_or(""), e["type"].as_str().unwrap_or(""),
                e["source"].as_str().unwrap_or(""));
            if seen_e.insert(key) { edges.push(e.clone()); }
        }
    }
    (nodes, edges, hits)
}

/// 三级包合成（纯函数可测）：must_read=规则栈命中（生效序前置）+lesson/decision 加权；
/// related=其余检索记忆+图谱邻域实体与边；background=context 记忆+语料源 chunk。
pub(crate) fn context_pack_assemble(rule_hits: &[(serde_json::Value, usize)], skill_hits: &[(serde_json::Value, usize)],
                         mem_results: &[serde_json::Value],
                         gnodes: &[serde_json::Value], gedges: &[serde_json::Value],
                         chunks: &[serde_json::Value], depth: usize, took_ms: f64)
                         -> serde_json::Value {
    let (must_mem, related_mem, mut background) = pack_partition_memories(mem_results);
    // 规则栈条目按命中权重序整体前置（保持 rule_hits 相对顺序），lesson/decision 随后
    let mut must_read: Vec<serde_json::Value> = rule_hits.iter().map(|(r, n)| serde_json::json!({
        "kind": "rule", "id": r["id"], "scope": r["scope"], "kind_rule": r["kind"],
        "title": r["title"], "content": r["content"],
        "keyword_hits": n, "updated_at": r["updated_at"]})).collect();
    // 团队技能命中紧跟规则栈之后（must_read 语义=必读约束源，）
    for (sk, n) in skill_hits {
        must_read.push(serde_json::json!({
            "kind": "skill", "id": sk["id"], "title": sk["title"], "content": sk["content"],
            "keyword_hits": n}));
    }
    must_read.extend(must_mem);
    let mut related = related_mem;
    for n in gnodes {
        // title 与 name 同出：UI 侧 title 兜底链不再出现「（无标题）」
        related.push(serde_json::json!({"kind": "entity", "name": n["name"], "title": n["name"], "count": n["count"]}));
    }
    for e in gedges {
        related.push(serde_json::json!({"kind": "edge", "a": e["a"], "b": e["b"],
            "type": e["type"], "source": e["source"]}));
    }
    for c in chunks {
        // 补 id（chunks.rowid，do_hybrid 命中项自带同值）+ 出处 uri——历史调用形状
        // 无 id 时落 null 不阻塞（file/uri 照出）；uri 过 mem_uri_encode 同检索面口径
        background.push(serde_json::json!({"kind": "chunk", "id": c["id"],
            "uri": format!("mem://source/{}", mem_uri_encode(c["file"].as_str().unwrap_or(""))),
            "file": c["file"],
            "section": c["section"], "type": c["type"], "date": c["date"],
            "text": c["text"], "score": c["score"]}));
    }
    must_read.truncate(10);
    related.truncate(20);
    background.truncate(10);
    serde_json::json!({
        "must_read": must_read, "related": related, "background": background,
        "meta": {"took_ms": took_ms, "depth": depth,
            "sources": {"search": mem_results.len() + chunks.len(),
                "graph": gnodes.len(), "rules": rule_hits.len(), "skills": skill_hits.len()}}})
}

/// 图谱邻域路身份收口——节点按 entities.space_id（多空间=逗号集合，kg.rs 定形）
/// 与授权集交集过滤；边保留当且仅当两端均可见（kg_relations 无空间列，按端点实体
/// 归属判）。图谱空结果不阻塞语义不变；过滤后 related/meta.sources.graph 计数自动同口径。
pub(crate) fn pack_graph_scope_filter(kconn: &Connection, nodes: Vec<serde_json::Value>,
    edges: Vec<serde_json::Value>, allowed: &[String]) -> (Vec<serde_json::Value>, Vec<serde_json::Value>) {
    let mut space_of: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    if let Ok(mut st) = kconn.prepare("SELECT name, COALESCE(space_id,'default') FROM entities") {
        if let Ok(it) = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) {
            for (n, s) in it.filter_map(row_ok) { space_of.insert(n, s); }
        }
    }
    let visible = |name: &str| space_of.get(name).map_or(false, |s| {
        s.split(',').any(|sid| allowed.iter().any(|a| a == sid.trim()))
    });
    let nodes: Vec<serde_json::Value> = nodes.into_iter()
        .filter(|n| n["name"].as_str().map(visible).unwrap_or(false)).collect();
    let edges: Vec<serde_json::Value> = edges.into_iter()
        .filter(|e| e["a"].as_str().map(visible).unwrap_or(false)
            && e["b"].as_str().map(visible).unwrap_or(false)).collect();
    (nodes, edges)
}

/// 变更影响知识包核心：关键词抽取 → 三路（混合检索/图谱邻域/规则栈）→ 三级包。
/// 检索路模型缺位时降级跳过（图谱+规则两路仍可用），绝不报错。
/// scope=Some(授权空间集) 时规则栈仅 space 层（同 bundle
/// rules_note 语义）、全局技能段省略（skills 无空间维度）、图谱邻域按授权集过滤
///（节点按 entities 空间集/边按端点），meta 加 identity_scope 标注；root/本机
/// （scope=None）各路保持原有行为。
pub(crate) fn context_pack_core(space: &str, query: &str, diff_text: &str, ticket: &str, depth: usize,
                                scope: Option<&[String]>) -> serde_json::Value {
    let t0 = std::time::Instant::now();
    let keywords = extract_pack_keywords(query, diff_text, ticket);
    let q = if query.trim().is_empty() { keywords.join(" ") } else { query.trim().to_string() };
    // 路 1：规则栈关键词匹配（memory.db 真相源）；：身份作用域仅授权空间 space 层
    let mconn = mem_db(); guidance_ensure(&mconn);
    // rules_stack_scoped 已多空间化（&[String]）——本 POST 面单空间原样包切片，
    // 保持原有行为（IN(?1) 与等值谓词同结果）
    let stack = match scope {
        Some(allowed) => rules_stack_scoped(&mconn, &[space.to_string()], allowed),
        None => rules_stack(&mconn, space),
    };
    let rule_hits = rules_keyword_matches(&stack, &keywords);
    // 路 2：图谱邻域（kernel.db entities/cooccur/kg_relations）；：身份按授权集过滤
    let kconn = Connection::open(&kernel_db()).ok();
    let (gnodes, gedges, _graph_seeds) = match &kconn {
        Some(k) if !keywords.is_empty() => {
            let (n, e, h) = pack_graph_lane(k, &keywords, depth, 20);
            match scope {
                Some(allowed) => {
                    let (n2, e2) = pack_graph_scope_filter(k, n, e, allowed);
                    (n2, e2, h)
                }
                None => (n, e, h),
            }
        }
        _ => (vec![], vec![], 0),
    };
    // 路 2.5：团队技能关键词匹配（enabled 技能是最强约束源——评审七步法/字段对齐法等， 补）
    // skills 表无空间维度（全局治理栈，与规则栈 global/owner 层同性质）——身份下省略
    let mut skill_hits: Vec<(serde_json::Value, usize)> = vec![];
    if scope.is_none() && !keywords.is_empty() {
        if let Ok(mut st) = mconn.prepare("SELECT id,name,body FROM skills WHERE enabled=1") {
            if let Ok(rows) = st.query_map([], |r| Ok(serde_json::json!({
                "id": r.get::<_, String>(0)?, "title": r.get::<_, String>(1)?,
                "content": r.get::<_, String>(2)?}))) {
                for sk in rows.flatten() {
                    let hay = format!("{} {}", sk["title"].as_str().unwrap_or(""),
                        sk["content"].as_str().unwrap_or("")).to_lowercase();
                    let n = keywords.iter().filter(|k| hay.contains(k.as_str())).count();
                    if n > 0 { skill_hits.push((sk, n)); }
                }
            }
        }
        skill_hits.sort_by(|a, b| b.1.cmp(&a.1));
        skill_hits.truncate(3);
    }
    // 路 3：混合检索（记忆 top8 + 语料 top4；模型缺位静默降级）——已按 space 过滤
    let mut mem_results: Vec<serde_json::Value> = vec![];
    let mut chunks: Vec<serde_json::Value> = vec![];
    if !q.is_empty() && Path::new(&gguf_path()).exists() {
        if let Some(k) = &kconn {
            mem_results = do_memory_hybrid_hits(k, &mconn, &q, 8, Some(space), true, false, false, false, None);
        }
        chunks = do_hybrid(&q, 4, Some("hybrid"), Some(space), false, false);
    }
    let took = (t0.elapsed().as_secs_f64() * 10000.0).round() / 10.0;
    let mut pack = context_pack_assemble(&rule_hits, &skill_hits, &mem_results, &gnodes, &gedges, &chunks, depth, took);
    if scope.is_some() {
        pack["meta"]["identity_scope"] = serde_json::json!({
            "rules": "space-layer-only（全局规则对身份不可见）",
            "skills": "omitted（全局技能栈无空间维度，身份下省略）",
            "graph": "authorized-spaces-only（节点按 entities 空间集，边按端点归属）",
        });
    }
    pack
}

// ═══ 规则 outcome 追踪（技能闭环推广到规则栈）═══

pub(crate) const RULE_OUTCOME_SET: &[&str] = &["有效", "带偏差", "失效", "放弃"];

pub(crate) fn rule_outcomes_ensure(conn: &Connection) {
    let _ = conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS rule_outcomes(
           id INTEGER PRIMARY KEY AUTOINCREMENT,
           rule_id TEXT NOT NULL, outcome TEXT NOT NULL,
           evidence_uri TEXT NOT NULL DEFAULT '', ts TEXT NOT NULL);");
}

/// 规则 outcome 回填（写路径唯一入口，ensure 挂此）。
/// 同一 rule_id 失效累计 ≥2 → 自动生成 flag（复用 flags 机制，kind=rule_deprecated 走审阅降级；
/// 同规则已有 open 同类 flag 不重复生成）。
pub(crate) fn rule_outcome_record(conn: &Connection, rule_id: &str, outcome: &str, evidence_uri: &str)
    -> Result<serde_json::Value, String> {
    if !RULE_OUTCOME_SET.contains(&outcome) {
        return Err(format!("outcome 须为 {} 之一", RULE_OUTCOME_SET.join("/")));
    }
    guidance_ensure(conn);
    rule_outcomes_ensure(conn);
    let title: String = conn.query_row("SELECT title FROM guidance_rules WHERE id=?",
        [rule_id], |r| r.get(0)).map_err(|_| "规则不存在".to_string())?;
    conn.execute("INSERT INTO rule_outcomes(rule_id,outcome,evidence_uri,ts) VALUES(?,?,?,?)",
        rusqlite::params![rule_id, outcome, evidence_uri.trim(), now_utc()])
        .map_err(|e| e.to_string())?;
    let fail_n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM rule_outcomes WHERE rule_id=?1 AND outcome='失效'",
        [rule_id], |r| r.get(0)).unwrap_or(0);
    let mut flag_id = String::new();
    if fail_n >= 2 {
        let dup: i64 = conn.query_row(
            "SELECT COUNT(*) FROM flags WHERE kind='rule_deprecated' AND status='open' AND mem_ids=?",
            [rule_id], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
        if dup == 0 {
            flag_id = format!("f_{}", &uuid_v4()[..10]);
            let reason = format!("规则「{title}」({rule_id}) 实战失效累计 {fail_n} 次——建议审阅降级/修订（规则栈页处置）");
            let _ = conn.execute(
                "INSERT INTO flags(id,kind,mem_ids,reason,status,created_at,expires_at) \
                 VALUES(?,'rule_deprecated',?,?,'open',?,?)",
                rusqlite::params![flag_id, rule_id, reason, now_utc(),
                    (chrono::Utc::now() + chrono::Duration::days(14)).to_rfc3339()]);
        }
    }
    // L2 操作审计：outcome 回填（失效累计触发自动 flag 时，flag 生成也单独留痕一条）
    let t60: String = title.chars().take(60).collect();
    audit_on(conn, "app", "rule.outcome", rule_id,
             &serde_json::json!({"outcome": outcome, "failures": fail_n,
                 "title": t60.clone(), "flag_created": !flag_id.is_empty()}).to_string());
    if !flag_id.is_empty() {
        audit_on(conn, "app", "rule.flag", &flag_id,
                 &serde_json::json!({"rule_id": rule_id, "title": t60, "failures": fail_n}).to_string());
    }
    Ok(serde_json::json!({"ok": true, "rule_id": rule_id, "outcome": outcome,
        "failures": fail_n,
        "flag_created": !flag_id.is_empty(),
        "flag_id": if flag_id.is_empty() { serde_json::Value::Null } else { serde_json::json!(flag_id) }}))
}

/// 规则 outcome 四态计数（徽标数据）：rule_id → {"有效":n,"带偏差":n,"失效":n,"放弃":n}
pub(crate) fn rule_outcome_counts(conn: &Connection, rule_id: &str) -> serde_json::Value {
    let mut d = serde_json::Map::new();
    for k in RULE_OUTCOME_SET { d.insert(k.to_string(), serde_json::json!(0)); }
    if let Ok(mut st) = conn.prepare(
        "SELECT outcome, COUNT(*) FROM rule_outcomes WHERE rule_id=? GROUP BY outcome") {
        let rows: Vec<(String, i64)> = st.query_map([rule_id], |r|
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
            .map(|it| it.filter_map(row_ok).collect()).unwrap_or_default();
        for (k, n) in rows {
            if let Some(v) = d.get_mut(k.as_str()) { *v = serde_json::json!(n); }
        }
    }
    serde_json::Value::Object(d)
}

// ═══ 角色化视图（保存的过滤器）═══

pub(crate) fn views_ensure(conn: &Connection) {
    let _ = conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS views(
           id TEXT PRIMARY KEY, name TEXT NOT NULL,
           filter_json TEXT NOT NULL DEFAULT '{}', created_at TEXT NOT NULL DEFAULT '');");
}

/// 视图清单：filter_json 原样存取不校验结构（存什么还什么，解析失败回落 {}）
pub(crate) fn views_list_on(conn: &Connection) -> Vec<serde_json::Value> {
    views_ensure(conn);
    let mut out = vec![];
    if let Ok(mut st) = conn.prepare(
        "SELECT id,name,filter_json,created_at FROM views ORDER BY created_at DESC, rowid DESC") {
        if let Ok(rows) = st.query_map([], |r| Ok(serde_json::json!({
            "id": r.get::<_,String>(0)?, "name": r.get::<_,String>(1)?,
            "filter_json": serde_json::from_str::<serde_json::Value>(&r.get::<_,String>(2)?)
                .unwrap_or(serde_json::json!({})),
            "created_at": r.get::<_,String>(3)? }))) {
            out.extend(rows.filter_map(row_ok));
        }
    }
    out
}

pub(crate) fn views_create_on(conn: &Connection, p: &serde_json::Value) -> Result<serde_json::Value, String> {
    views_ensure(conn);
    let name = p["name"].as_str().unwrap_or("").trim().to_string();
    if name.is_empty() { return Err("name 必填".into()); }
    // filter（任意 JSON 值）或 filter_json（原始串）二选一，均原样落库
    let filter_json = match (&p["filter"], p["filter_json"].as_str()) {
        (f, _) if !f.is_null() => f.to_string(),
        (_, Some(s)) if !s.trim().is_empty() => s.to_string(),
        _ => return Err("filter/filter_json 必填其一".into()),
    };
    let id = uuid_v4();
    conn.execute("INSERT INTO views(id,name,filter_json,created_at) VALUES(?,?,?,?)",
        rusqlite::params![id, name, filter_json, now_utc()]).map_err(|e| e.to_string())?;
    // L2 操作审计：视图创建（filter_json 不入审计——可能含任意过滤条件）
    let n60: String = name.chars().take(60).collect();
    audit_on(conn, "app", "views.create", &id, &serde_json::json!({"name": n60}).to_string());
    Ok(serde_json::json!({"ok": true, "id": id, "name": name}))
}

pub(crate) fn views_delete_on(conn: &Connection, id: &str) -> Result<serde_json::Value, String> {
    views_ensure(conn);
    let n = conn.execute("DELETE FROM views WHERE id=?", [id]).map_err(|e| e.to_string())?;
    if n == 0 { return Err("视图不存在".into()); }
    // L2 操作审计：视图删除
    audit_on(conn, "app", "views.delete", id, &serde_json::json!({}).to_string());
    Ok(serde_json::json!({"ok": true, "id": id}))
}

/// 共现邻接图（kernel.db entities/cooccur，n>=2）——图分析三件与桥检测共用
pub(crate) fn cooccur_adj() -> std::collections::HashMap<String, Vec<String>> {
    let conn = Connection::open(&kernel_db()).expect("kernel.db");
    let mut adj: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
    let mut stmt = conn.prepare("SELECT a,b FROM cooccur WHERE n>=2").unwrap();
    for r in stmt.query_map([], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    }).unwrap().flatten() {
        adj.entry(r.0.clone()).or_default().push(r.1.clone());
        adj.entry(r.1).or_default().push(r.0);
    }
    adj
}

/// 图分析三件（graph_lite 语义，社区=标签传播版）：
/// 桥 = 跨社区邻居≥2 的节点；rank = 子图幂迭代 PageRank；path = BFS 最短路
pub(crate) fn graph_bridges(top_n: usize) -> Vec<serde_json::Value> {
    let comms = detect_communities();
    let adj = cooccur_adj();
    // label 映射：社区成员 → 社区 hubs 键
    let mut label: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for (ci, c) in comms.iter().enumerate() {
        if let Some(members) = c["members"].as_array() {
            for m in members {
                if let Some(s) = m.as_str() {
                    label.insert(s.to_string(), ci);
                }
            }
        }
    }
    let mut out: Vec<serde_json::Value> = vec![];
    for (name, nbs) in &adj {
        let own = label.get(name);
        let mut cross: std::collections::HashSet<usize> = std::collections::HashSet::new();
        for nb in nbs {
            if let Some(l) = label.get(nb) {
                if own != Some(l) { cross.insert(*l); }
            }
        }
        if cross.len() >= 2 {
            out.push(serde_json::json!({
                "entity": name, "bridge_communities": cross.len() + 1,
                "sem_degree": nbs.len(),
            }));
        }
    }
    out.sort_by(|a, b| b["bridge_communities"].as_u64().cmp(&a["bridge_communities"].as_u64())
        .then(b["sem_degree"].as_u64().cmp(&a["sem_degree"].as_u64())));
    out.truncate(top_n);
    out
}

pub(crate) fn graph_shortest_path(a: &str, b: &str) -> serde_json::Value {
    let adj = cooccur_adj();
    if !adj.contains_key(a) || !adj.contains_key(b) {
        return serde_json::json!({"a": a, "b": b, "path": serde_json::Value::Null});
    }
    let mut prev: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut queue = std::collections::VecDeque::new();
    queue.push_back(a);
    seen.insert(a);
    while let Some(cur) = queue.pop_front() {
        if cur == b { break; }
        if let Some(nbs) = adj.get(cur) {
            for nb in nbs {
                if seen.insert(nb.as_str()) {
                    prev.insert(nb, cur);
                    queue.push_back(nb);
                }
            }
        }
    }
    if !seen.contains(b) {
        return serde_json::json!({"a": a, "b": b, "path": serde_json::Value::Null});
    }
    let mut path = vec![b];
    let mut cur = b;
    while cur != a {
        match prev.get(cur) {
            Some(p) => { path.push(p); cur = p; }
            None => break,
        }
    }
    path.reverse();
    serde_json::json!({"a": a, "b": b, "path": path, "hops": path.len() - 1})
}

/// BE-GRAPH-01：mem:// URI 标识段百分号编码（仅保留 URL 安全字符）。
pub(crate) fn mem_uri_encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// 与 mem_uri_encode 互逆的百分号解码（仅 %XX，+ 不当空格）
pub(crate) fn mem_uri_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = vec![];
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(std::str::from_utf8(&bytes[i+1..i+3]).unwrap_or(""), 16) {
                out.push(v); i += 3; continue;
            }
        }
        out.push(bytes[i]); i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ════ 首批：mem_fs 谓词面（ls/cat/grep 只读——agent 最易教学的第三入口；recall 复用统一检索；write 暂缓）
// 虚拟路径：/ 五桶（memories/sources/entities/crystals/skills）；叶 cat 带 mem:// URI。
pub(crate) fn fs_ls(m: &Connection, k: &Connection, path: &str) -> Result<Vec<serde_json::Value>, String> {
    let p = path.trim_end_matches('/');
    let one = |c: &Connection, sql: &str| -> i64 { c.query_row(sql, [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0) };
    if p.is_empty() || p == "/" {
        return Ok(vec![
            serde_json::json!({"type": "dir", "path": "/memories", "label": "记忆",
                "count": one(m, "SELECT COUNT(*) FROM memories WHERE status='active'")}),
            serde_json::json!({"type": "dir", "path": "/sources", "label": "语料源",
                "count": one(k, "SELECT COUNT(DISTINCT file) FROM chunks")}),
            serde_json::json!({"type": "dir", "path": "/entities", "label": "实体",
                "count": one(k, "SELECT COUNT(*) FROM entities")}),
            serde_json::json!({"type": "dir", "path": "/crystals", "label": "结晶",
                "count": one(m, "SELECT COUNT(*) FROM crystals")}),
            serde_json::json!({"type": "dir", "path": "/skills", "label": "技能",
                "count": one(m, "SELECT COUNT(*) FROM skills")}),
        ]);
    }
    let segs: Vec<&str> = p.trim_start_matches('/').splitn(2, '/').collect();
    let (bucket, leaf) = (segs[0], segs.get(1).copied().unwrap_or(""));
    let leaves = |sql: &str, map: fn(&rusqlite::Row) -> rusqlite::Result<serde_json::Value>, c: &Connection|
        -> Vec<serde_json::Value> {
        c.prepare(sql).and_then(|mut st| st.query_map([], map)
            .map(|it| it.filter_map(row_ok).collect())).unwrap_or_default()
    };
    match bucket {
        "memories" if leaf.is_empty() => Ok(leaves(
            "SELECT id,title,LENGTH(content) FROM memories WHERE status='active' ORDER BY rowid DESC LIMIT 100",
            |r| Ok(serde_json::json!({"type": "leaf", "path": format!("/memories/{}", r.get::<_,String>(0)?),
                "label": r.get::<_,String>(1)?, "size": r.get::<_,i64>(2)?,
                "uri": format!("mem://memory/{}", r.get::<_,String>(0)?)})), m)),
        "sources" if leaf.is_empty() => Ok(leaves(
            "SELECT file, COUNT(*), SUM(LENGTH(text)) FROM chunks GROUP BY file ORDER BY file LIMIT 200",
            |r| Ok(serde_json::json!({"type": "leaf", "path": format!("/sources/{}", r.get::<_,String>(0)?),
                "label": r.get::<_,String>(0)?, "chunks": r.get::<_,i64>(1)?, "size": r.get::<_,i64>(2)?,
                "uri": format!("mem://source/{}", mem_uri_encode(&r.get::<_,String>(0)?))})), k)),
        "entities" if leaf.is_empty() => Ok(leaves(
            "SELECT name,count FROM entities ORDER BY count DESC LIMIT 100",
            |r| Ok(serde_json::json!({"type": "leaf", "path": format!("/entities/{}", mem_uri_encode(&r.get::<_,String>(0)?)),
                "label": r.get::<_,String>(0)?, "count": r.get::<_,i64>(1)?,
                "uri": format!("mem://entity/{}", mem_uri_encode(&r.get::<_,String>(0)?))})), k)),
        "crystals" if leaf.is_empty() => Ok(leaves(
            "SELECT id,title FROM crystals WHERE COALESCE(archived,0)=0 ORDER BY rowid DESC LIMIT 100",
            |r| Ok(serde_json::json!({"type": "leaf", "path": format!("/crystals/{}", r.get::<_,String>(0)?),
                "label": r.get::<_,String>(1)?, "uri": format!("mem://crystal/{}", r.get::<_,String>(0)?)})), m)),
        "skills" if leaf.is_empty() => Ok(leaves(
            "SELECT id,name FROM skills ORDER BY rowid DESC LIMIT 100",
            |r| Ok(serde_json::json!({"type": "leaf", "path": format!("/skills/{}", r.get::<_,String>(0)?),
                "label": r.get::<_,String>(1)?, "uri": format!("mem://skill/{}", r.get::<_,String>(0)?)})), m)),
        _ => Err(format!("/{bucket} 不是可列目录（支持 /memories /sources /entities /crystals /skills）")),
    }
}

pub(crate) fn fs_cat(m: &Connection, k: &Connection, path: &str) -> Result<serde_json::Value, String> {
    let p = path.trim_end_matches('/');
    if p == "/overview" {
        let ov = crate::http::wiki_gen::build_space_l1_overview(
            m,
            Some(k),
            &["default".to_string()],
            8,
        );
        return Ok(serde_json::json!({
            "path": "/overview",
            "uri": "mem://overview/default",
            "derived": true,
            "recomputable": true,
            "body": ov["overview_md"],
            "topics": ov["topics"],
        }));
    }
    let segs: Vec<&str> = p.trim_start_matches('/').splitn(2, '/').collect();
    if segs.len() < 2 || segs[1].is_empty() { return Err("cat 需要叶路径，如 /memories/{id}".into()); }
    let (bucket, leaf) = (segs[0], segs[1]);
    match bucket {
        "memories" => m.query_row(
            "SELECT id,title,content,type,status,COALESCE(created_at,''),COALESCE(labels,'') FROM memories WHERE id=?",
            [leaf], |r| Ok(serde_json::json!({"id": r.get::<_,String>(0)?, "title": r.get::<_,String>(1)?,
                "body": r.get::<_,String>(2)?, "type": r.get::<_,String>(3)?, "status": r.get::<_,String>(4)?,
                "created_at": r.get::<_,String>(5)?, "labels": r.get::<_,String>(6)?,
                "uri": format!("mem://memory/{leaf}")})))
            .map_err(|_| format!("记忆 {leaf} 不存在")),
        "entities" => {
            let name = mem_uri_decode(leaf);
            let cnt: i64 = k.query_row("SELECT count FROM entities WHERE name=?",
                [&name], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
            if cnt == 0 { return Err(format!("实体 {name} 不存在")); }
            let mut edges = vec![];
            if let Ok(mut st) = k.prepare(
                "SELECT a,b,type,COALESCE(source,''),COALESCE(invalid_at,'') FROM kg_relations WHERE a=? OR b=? ORDER BY weight DESC LIMIT 40") {
                edges = st.query_map([&name, &name], |r| Ok(serde_json::json!({
                    "a": r.get::<_,String>(0)?, "b": r.get::<_,String>(1)?, "type": r.get::<_,String>(2)?,
                    "source": r.get::<_,String>(3)?, "invalid_at": r.get::<_,String>(4)?})))
                    .map(|it| it.filter_map(row_ok).collect()).unwrap_or_default();
            }
            Ok(serde_json::json!({"id": name, "count": cnt, "edges": edges,
                "uri": format!("mem://entity/{}", mem_uri_encode(&name))}))
        }
        "sources" => {
            let file = mem_uri_decode(leaf);
            let mut parts: Vec<String> = vec![];
            if let Ok(mut st) = k.prepare("SELECT text FROM chunks WHERE file=? ORDER BY rowid LIMIT 5") {
                parts = st.query_map([&file], |r| r.get::<_, String>(0))
                    .map(|it| it.filter_map(row_ok).collect()).unwrap_or_default();
            }
            if parts.is_empty() { return Err(format!("语料源 {file} 不存在或无块")); }
            let full: String = parts.join("\n\n");
            let body = if full.chars().count() > 6000 {
                format!("{}\n…（截断，全文 {} 字）", full.chars().take(6000).collect::<String>(), full.chars().count())
            } else { full };
            Ok(serde_json::json!({"id": file, "body": body, "note": "前 5 块拼接",
                "uri": format!("mem://source/{}", mem_uri_encode(&file))}))
        }
        "crystals" => m.query_row(
            "SELECT id,title,content FROM crystals WHERE id=?", [leaf], |r|
            Ok(serde_json::json!({"id": r.get::<_,String>(0)?, "title": r.get::<_,String>(1)?,
                "body": r.get::<_,String>(2)?, "uri": format!("mem://crystal/{leaf}")})))
            .map_err(|_| format!("结晶 {leaf} 不存在")),
        "skills" => m.query_row(
            "SELECT id,name,body FROM skills WHERE id=?", [leaf], |r|
            Ok(serde_json::json!({"id": r.get::<_,String>(0)?, "name": r.get::<_,String>(1)?,
                "body": r.get::<_,String>(2)?, "uri": format!("mem://skill/{leaf}")})))
            .map_err(|_| format!("技能 {leaf} 不存在")),
        _ => Err(format!("/{bucket} 不是可读目录")),
    }
}

/// write 目标白名单解析——只放行 /memories/{id}
pub(crate) fn fs_write_target(path: &str) -> Result<String, String> {
    let p = path.trim().trim_end_matches('/');
    let id = p.strip_prefix("/memories/").filter(|x| !x.is_empty() && !x.contains('/'))
        .ok_or_else(|| format!("write 仅支持 /memories/{{id}}（收到 {path:?}）"))?;
    Ok(id.to_string())
}

/// write 闸门——env ST_FS_WRITE=1 或 config.json fs_write=true 显式开启（fs 只读安全口径的例外门）
pub(crate) fn fs_write_enabled() -> bool {
    std::env::var("ST_FS_WRITE").map(|v| v == "1").unwrap_or(false)
        || read_config()["fs_write"].as_bool().unwrap_or(false)
}

/// Phase E2：幂等建表 `memory_revisions`（仅写入口调用；读入口先查表存在性以保持只读）。
pub(crate) fn ensure_memory_revisions_schema(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS memory_revisions (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            memory_id TEXT NOT NULL,
            rev_num INTEGER NOT NULL,
            op TEXT NOT NULL DEFAULT 'edit',
            title TEXT NOT NULL,
            content TEXT NOT NULL,
            labels TEXT NOT NULL DEFAULT '',
            actor TEXT NOT NULL DEFAULT 'root',
            reason TEXT NOT NULL DEFAULT '',
            created_at TEXT NOT NULL,
            UNIQUE(memory_id, rev_num)
        );
        CREATE INDEX IF NOT EXISTS idx_mem_rev_id ON memory_revisions(memory_id, rev_num DESC);",
    )
    .map_err(|e| format!("memory_revisions 建表失败: {e}"))
}

/// Phase E2：读取单条记忆的显式修订历史（按 rev_num 升序；表尚不存在时只读返回空数组）。
pub(crate) fn list_memory_revisions(conn: &Connection, memory_id: &str) -> Vec<serde_json::Value> {
    let has_tbl: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='memory_revisions')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if !has_tbl {
        return vec![];
    }
    let Ok(mut st) = conn.prepare(
        "SELECT rev_num, COALESCE(op,'edit'), COALESCE(title,''), COALESCE(content,''),
                COALESCE(labels,''), COALESCE(actor,'root'), COALESCE(reason,''), COALESCE(created_at,'')
         FROM memory_revisions WHERE memory_id = ?1 ORDER BY rev_num ASC LIMIT 50",
    ) else {
        return vec![];
    };
    st.query_map([memory_id], |r| {
        Ok(serde_json::json!({
            "rev_num": r.get::<_, i64>(0)?,
            "op": r.get::<_, String>(1)?,
            "title": r.get::<_, String>(2)?,
            "content": r.get::<_, String>(3)?,
            "labels": r.get::<_, String>(4)?,
            "actor": r.get::<_, String>(5)?,
            "reason": r.get::<_, String>(6)?,
            "created_at": r.get::<_, String>(7)?,
        }))
    })
    .ok()
    .into_iter()
    .flatten()
    .flatten()
    .collect()
}

/// S2 可测核心 + Phase E2 显式编辑快照：memory 就地更新（真相源同事务留存初版/新快照 + 镜像同列+向量 + outbox）。
/// 夜间自动提炼/结晶严禁调用本函数，仅显式编辑/fs_write/回滚入口可用。
pub(crate) fn fs_write_memory_in(m: &Connection, k: &Connection, id: &str,
                      patch: &serde_json::Value, vec: Option<Vec<u8>>) -> Result<serde_json::Value, String> {
    let new_body = patch["body"].as_str().map(str::to_string);
    let new_title = patch["title"].as_str().map(str::to_string);
    let new_labels = patch["labels"].as_str().map(str::to_string);
    let new_scope = patch["scope"].as_str().map(crate::adjudicate::normalize_scope);
    if new_body.is_none() && new_title.is_none() && new_labels.is_none() && new_scope.is_none() {
        return Err("无变更字段（可写：body/title/labels/scope）".into());
    }
    let op = match patch["op"].as_str().unwrap_or("edit").trim() {
        "rollback" => "rollback",
        _ => "edit",
    };
    let actor = patch["actor"].as_str().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("root");
    let reason = patch["reason"].as_str().map(str::trim).unwrap_or("");

    ensure_memory_revisions_schema(m)?;
    let has_created_at = m.prepare("SELECT created_at FROM memories WHERE 1=0").is_ok();
    let has_scope = m.prepare("SELECT scope FROM memories WHERE 1=0").is_ok();
    if new_scope.is_some() && !has_scope {
        return Err("memories 表缺少 scope 列".into());
    }
    let sel_created = if has_created_at { "COALESCE(created_at,'')" } else { "''" };
    let sel_scope = if has_scope { "COALESCE(scope,'')" } else { "''" };
    let sel_sql = format!(
        "SELECT content,COALESCE(title,''),COALESCE(labels,''),{sel_scope},\
                COALESCE(space_id,'default'),COALESCE(type,'fact'),COALESCE(importance,0.5),{sel_created} \
         FROM memories WHERE id=?"
    );

    let mtx = m.unchecked_transaction().map_err(|e| format!("memory 事务开启失败: {e}"))?;
    let (old_body, old_title, old_labels, old_scope, space, mtype, imp, old_created_at): (String, String, String, String, String, String, f64, String) = mtx
        .query_row(&sel_sql, [id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?))
        })
        .map_err(|_| format!("记忆 {id} 不存在"))?;

    let body = new_body.unwrap_or_else(|| old_body.clone());
    let title = new_title.unwrap_or_else(|| old_title.clone());
    let labels = new_labels.unwrap_or_else(|| old_labels.clone());
    let scope = new_scope.unwrap_or_else(|| old_scope.clone());
    let text_changed = body != old_body || title != old_title || labels != old_labels;
    let scope_changed = has_scope && scope != old_scope;
    if !text_changed && !scope_changed {
        mtx.commit().map_err(|e| format!("memory 事务提交失败: {e}"))?;
        let mut resp = serde_json::json!({"ok": true, "id": id, "mirrored": false, "unchanged": true});
        if has_scope { resp["scope"] = serde_json::json!(scope); }
        return Ok(resp);
    }
    if !text_changed && scope_changed {
        mtx.execute("UPDATE memories SET scope=? WHERE id=?", rusqlite::params![scope, id])
            .map_err(|e| format!("更新 scope 失败: {e}"))?;
        mtx.commit().map_err(|e| format!("memory 事务提交失败: {e}"))?;
        return Ok(serde_json::json!({"ok": true, "id": id, "scope": scope, "mirrored": false, "unchanged": false}));
    }

    let max_rev: i64 = mtx
        .query_row("SELECT COALESCE(MAX(rev_num), 0) FROM memory_revisions WHERE memory_id=?", [id], |r| r.get(0))
        .unwrap_or(0);
    let next_rev = if max_rev == 0 {
        if old_created_at.trim().is_empty() {
            mtx.execute(
                "INSERT INTO memory_revisions(memory_id,rev_num,op,title,content,labels,actor,reason,created_at)
                 VALUES(?,1,'baseline',?,?,?,'system','首次显式修订前留存初版',datetime('now'))",
                rusqlite::params![id, old_title, old_body, old_labels],
            )
            .map_err(|e| format!("留存初版快照失败: {e}"))?;
        } else {
            mtx.execute(
                "INSERT INTO memory_revisions(memory_id,rev_num,op,title,content,labels,actor,reason,created_at)
                 VALUES(?,1,'baseline',?,?,?,'system','首次显式修订前留存初版',?)",
                rusqlite::params![id, old_title, old_body, old_labels, old_created_at],
            )
            .map_err(|e| format!("留存初版快照失败: {e}"))?;
        }
        2
    } else {
        max_rev + 1
    };

    if has_scope {
        mtx.execute("UPDATE memories SET content=?,title=?,labels=?,scope=? WHERE id=?",
            rusqlite::params![body, title, labels, scope, id]).map_err(|e| format!("真相源写入失败: {e}"))?;
    } else {
        mtx.execute("UPDATE memories SET content=?,title=?,labels=? WHERE id=?",
            rusqlite::params![body, title, labels, id]).map_err(|e| format!("真相源写入失败: {e}"))?;
    }
    mtx.execute(
        "INSERT INTO memory_revisions(memory_id,rev_num,op,title,content,labels,actor,reason,created_at)
         VALUES(?,?,?,?,?,?,?,?,datetime('now'))",
        rusqlite::params![id, next_rev, op, title, body, labels, actor, reason],
    )
    .map_err(|e| format!("写入修订快照失败: {e}"))?;
    mtx.commit().map_err(|e| format!("memory 修订事务提交失败: {e}"))?;

    let mirrored;
    if let Some(blob) = &vec {
        let rev: i64 = k.query_row("SELECT COALESCE(rev,1) FROM memories WHERE id=?", [id],
            |r| r.get(0)).inspect_err(qr_noise).unwrap_or(1);
        // kernel 侧镜像 UPDATE + outbox INSERT 收进同一事务（unchecked_transaction
        // 支持 &Connection，先例 compact_memories_native）——镜像写成功而 outbox 失败
        // 不再留下「数据已改、同步事件丢失」的半态；事务失败提前返回时 tx drop 整体回滚。
        // outbox 直写 + ? 上抛（enqueue_outbox 吞错不适于事务内）。
        let tx = k.unchecked_transaction().map_err(|e| format!("kernel 事务开启失败: {e}"))?;
        mirrored = tx.execute(
            "UPDATE memories SET content=?,title=?,labels=?,vector=?,rev=? WHERE id=?",
            rusqlite::params![body, title, labels, blob, rev + 1, id]).unwrap_or(0) > 0;
        if mirrored {
            let event_id = format!("{}:{}", device_id(), uuid_v4());
            // 现出处（列不存在或读不出按空串，对端按「没带」保留原值）
            let grounding: String = m.query_row(
                "SELECT COALESCE(source_grounding,'') FROM memories WHERE id=?", [id], |r| r.get(0))
                .ok().unwrap_or_default();
            tx.execute(
                "INSERT OR IGNORE INTO outbox(event_id,space_id,object_type,object_id,op,base_revision,revision,payload,created_at)
                 VALUES(?,?,?,?,?,?,?,?, datetime('now'))",
                rusqlite::params![event_id, space, "memory", id, "upsert", rev, rev + 1,
                                  // payload 补齐 content/type/importance/labels——
                                  // 对端 apply 按 pj["content"]/pj["type"]/pj["importance"] 取值，
                                  // 原先只有 title/labels 会把对端正文清空、type 回落 fact、
                                  // importance 回落 0.5（对照 agent.rs remember_event_persist
                                  // 的事件形态补全）
                                  // 增强项：op 由 update 改 upsert——对端 apply 只认
                                  // upsert 与 delete，update 落兜底分支不写库却回已接收
                                  // EXP 带上出处，随同步带到对端
                                  serde_json::json!({"title": title, "content": body, "type": mtype,
                                                      "importance": imp, "labels": labels,
                                                      "source_grounding": grounding}).to_string()])
                .map_err(|e| format!("outbox 入队失败（与镜像一同回滚）: {e}"))?;
        }
        tx.commit().map_err(|e| format!("kernel 镜像事务提交失败: {e}"))?;
        // 跨库剩余窗口：memory.db 真相源写与 kernel.db 镜像属两库两连接，
        // 真相源已提交而本事务失败时镜像暂时落后，由 refresh_kernel 全量重建兜底（声明）。
    } else {
        mirrored = k.execute(
            "UPDATE memories SET content=?,title=?,labels=? WHERE id=?",
            rusqlite::params![body, title, labels, id]).unwrap_or(0) > 0;
    }
    let mut resp = serde_json::json!({"ok": true, "id": id, "mirrored": mirrored, "rev_num": next_rev,
        "updated": ["content(title/labels 按需)"]});
    if has_scope { resp["scope"] = serde_json::json!(scope); }
    Ok(resp)
}

/// Phase E2：安全回滚（「回滚即新版本」——永不覆盖或删除历史修订行）。
pub(crate) fn rollback_memory_revision_in(
    m: &Connection,
    k: &Connection,
    id: &str,
    target_rev: i64,
    actor: &str,
    reason: &str,
    vec: Option<Vec<u8>>,
) -> Result<serde_json::Value, String> {
    if target_rev < 1 {
        return Err("target_rev 必须是 >= 1 的整数".into());
    }
    ensure_memory_revisions_schema(m)?;
    let (title, body, labels): (String, String, String) = m
        .query_row(
            "SELECT COALESCE(title,''), COALESCE(content,''), COALESCE(labels,'')
             FROM memory_revisions WHERE memory_id=?1 AND rev_num=?2",
            rusqlite::params![id, target_rev],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(|_| format!("修订版本 v{target_rev} 不存在"))?;
    let eff_reason = if reason.trim().is_empty() {
        format!("回滚至 v{target_rev}")
    } else {
        reason.trim().to_string()
    };
    let patch = serde_json::json!({
        "title": title,
        "body": body,
        "labels": labels,
        "op": "rollback",
        "actor": actor,
        "reason": eff_reason,
    });
    let mut res = fs_write_memory_in(m, k, id, &patch, vec)?;
    if let Some(obj) = res.as_object_mut() {
        obj.insert("rolled_back_to".into(), serde_json::json!(target_rev));
    }
    Ok(res)
}

/// find 谓词——type×label×时间窗×mentions 组合筛选，返回 mem_fs 路径形态
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn fs_find(m: &Connection, k: &Connection, ftype: &str, label: &str,
           since: &str, until: &str, mentions: &str, limit: usize) -> Vec<serde_json::Value> {
    fs_find_with_prefix(m, k, ftype, label, since, until, mentions, "", limit)
}

/// Subtree-scoped `fs_find` supporting optional `prefix` filter on path/label/space_id.
pub(crate) fn fs_find_with_prefix(m: &Connection, k: &Connection, ftype: &str, label: &str,
           since: &str, until: &str, mentions: &str, prefix: &str, limit: usize) -> Vec<serde_json::Value> {
    let mut out: Vec<serde_json::Value> = vec![];
    let want = |t: &str| ftype.is_empty() || ftype == t;
    let pfx = prefix.trim();
    let pfx_escaped = pfx
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    let pfx_like = format!("{pfx_escaped}%");
    if want("memory") {
        let mut sql = "SELECT id,title,COALESCE(labels,''),COALESCE(created_at,'') FROM memories WHERE status='active'".to_string();
        let mut params: Vec<Box<dyn rusqlite::ToSql>> = vec![];
        if !label.is_empty() { sql.push_str(" AND labels LIKE ?"); params.push(Box::new(format!("%{label}%"))); }
        if !since.is_empty() { sql.push_str(" AND datetime(created_at)>=datetime(?)"); params.push(Box::new(since.to_string())); }
        if !until.is_empty() { sql.push_str(" AND datetime(created_at)<=datetime(?)"); params.push(Box::new(until.to_string())); }
        if !mentions.is_empty() { sql.push_str(" AND content LIKE ?"); params.push(Box::new(format!("%{mentions}%"))); }
        if !pfx.is_empty() {
            sql.push_str(" AND (title LIKE ? ESCAPE '\\' OR COALESCE(space_id,'') LIKE ? ESCAPE '\\')");
            params.push(Box::new(pfx_like.clone()));
            params.push(Box::new(pfx_like.clone()));
        }
        sql.push_str(&format!(" ORDER BY rowid DESC LIMIT {limit}"));
        if let Ok(rows) = m.prepare(&sql).and_then(|mut st| {
            let refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|b| b.as_ref()).collect();
            st.query_map(refs.as_slice(), |r| Ok(serde_json::json!({
                "path": format!("/memories/{}", r.get::<_,String>(0)?),
                "label": r.get::<_,String>(1)?, "labels": r.get::<_,String>(2)?,
                "date": r.get::<_,String>(3)?, "bucket": "memories",
                "uri": format!("mem://memory/{}", r.get::<_,String>(0)?),
            }))).map(|it| it.filter_map(row_ok).collect::<Vec<_>>())
        }) { out.extend(rows); }
    }
    if want("crystal") {
        let mut sql = "SELECT id,title,COALESCE(updated_at,'') FROM crystals WHERE COALESCE(archived,0)=0".to_string();
        let mut params: Vec<Box<dyn rusqlite::ToSql>> = vec![];
        if !label.is_empty() { sql.push_str(" AND title LIKE ?"); params.push(Box::new(format!("%{label}%"))); }
        if !since.is_empty() { sql.push_str(" AND datetime(updated_at)>=datetime(?)"); params.push(Box::new(since.to_string())); }
        if !until.is_empty() { sql.push_str(" AND datetime(updated_at)<=datetime(?)"); params.push(Box::new(until.to_string())); }
        if !mentions.is_empty() { sql.push_str(" AND content LIKE ?"); params.push(Box::new(format!("%{mentions}%"))); }
        if !pfx.is_empty() {
            sql.push_str(" AND (title LIKE ? ESCAPE '\\' OR id LIKE ? ESCAPE '\\')");
            params.push(Box::new(pfx_like.clone()));
            params.push(Box::new(pfx_like.clone()));
        }
        sql.push_str(&format!(" ORDER BY rowid DESC LIMIT {limit}"));
        if let Ok(rows) = m.prepare(&sql).and_then(|mut st| {
            let refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|b| b.as_ref()).collect();
            st.query_map(refs.as_slice(), |r| Ok(serde_json::json!({
                "path": format!("/crystals/{}", r.get::<_,String>(0)?),
                "label": r.get::<_,String>(1)?, "date": r.get::<_,String>(2)?, "bucket": "crystals",
                "uri": format!("mem://crystal/{}", r.get::<_,String>(0)?),
            }))).map(|it| it.filter_map(row_ok).collect::<Vec<_>>())
        }) { out.extend(rows); }
    }
    if want("entity") && !mentions.is_empty() {
        let like = format!("%{mentions}%");
        let (sql, params): (&str, Vec<Box<dyn rusqlite::ToSql>>) = if pfx.is_empty() {
            (
                "SELECT name,count FROM entities WHERE name LIKE ?1 ORDER BY count DESC LIMIT ?2",
                vec![Box::new(like), Box::new(limit as i64)],
            )
        } else {
            (
                "SELECT name,count FROM entities WHERE name LIKE ?1 AND name LIKE ?2 ESCAPE '\\' ORDER BY count DESC LIMIT ?3",
                vec![Box::new(like), Box::new(pfx_like), Box::new(limit as i64)],
            )
        };
        if let Ok(rows) = k.prepare(sql).and_then(|mut st| {
            let refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|b| b.as_ref()).collect();
            st.query_map(refs.as_slice(), |r| Ok(serde_json::json!({
                "path": format!("/entities/{}", mem_uri_encode(&r.get::<_,String>(0)?)),
                "label": r.get::<_,String>(0)?, "count": r.get::<_,i64>(1)?, "bucket": "entities",
                "uri": format!("mem://entity/{}", mem_uri_encode(&r.get::<_,String>(0)?)),
            }))).map(|it| it.filter_map(row_ok).collect::<Vec<_>>())
        }) { out.extend(rows); }
    }
    out
}

/// grep：词面跨桶检索（memory 标题/正文、entity 名、skill/crystal 正文），命中带上下文片段
pub(crate) fn fs_grep(m: &Connection, k: &Connection, q: &str, limit: usize) -> Vec<serde_json::Value> {
    let like = format!("%{q}%");
    let mut out: Vec<serde_json::Value> = vec![];
    let snippet = |text: &str| -> String {
        match text.find(q) {
            Some(i) => { let skip = text.chars().take(i).count().saturating_sub(40);
                let mut s: String = text.chars().skip(skip).take(140).collect();
                if s.chars().count() < text.chars().count() { s.push('…'); } s }
            None => text.chars().take(120).collect(),
        }
    };
    if let Ok(mut st) = m.prepare(
        "SELECT id,title,content FROM memories WHERE status='active' AND (title LIKE ?1 OR content LIKE ?1) ORDER BY rowid DESC LIMIT ?2") {
        for (id, title, content) in st.query_map(rusqlite::params![like, limit as i64], |r|
            Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?, r.get::<_,String>(2)?)))
            .unwrap().filter_map(row_ok) {
            out.push(serde_json::json!({"bucket": "memories", "path": format!("/memories/{id}"),
                "label": title, "snippet": snippet(&content), "uri": format!("mem://memory/{id}")}));
            if out.len() >= limit { return out; }
        }
    }
    if let Ok(mut st) = k.prepare("SELECT name FROM entities WHERE name LIKE ?1 ORDER BY count DESC LIMIT ?2") {
        for name in st.query_map(rusqlite::params![like, limit as i64], |r| r.get::<_,String>(0))
            .unwrap().filter_map(row_ok) {
            out.push(serde_json::json!({"bucket": "entities", "path": format!("/entities/{}", mem_uri_encode(&name)),
                "label": name, "snippet": "", "uri": format!("mem://entity/{}", mem_uri_encode(&name))}));
            if out.len() >= limit { return out; }
        }
    }
    for (bucket, sql, uri_pfx) in [
        ("skills", "SELECT id,name,body FROM skills WHERE name LIKE ?1 OR body LIKE ?1 LIMIT ?2", "skill"),
        ("crystals", "SELECT id,title,content FROM crystals WHERE COALESCE(archived,0)=0 AND (title LIKE ?1 OR content LIKE ?1) LIMIT ?2", "crystal"),
    ] {
        if let Ok(mut st) = m.prepare(sql) {
            let rows: Vec<(String, String, String)> = st.query_map(rusqlite::params![like, limit as i64], |r|
                Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?, r.get::<_,String>(2)?)))
                .map(|it| it.filter_map(row_ok).collect()).unwrap_or_default();
            for (id, label, body) in rows {
                out.push(serde_json::json!({"bucket": bucket, "path": format!("/{bucket}/{id}"),
                    "label": label, "snippet": snippet(&body), "uri": format!("mem://{uri_pfx}/{id}")}));
                if out.len() >= limit { return out; }
            }
        }
    }
    out
}

/// BE-GRAPH-01：合并邻接表——cooccur（无向共现）+ kg_relations（有向语义关系，带类型/来源/权重）。
pub(crate) struct GraphEdgeMeta { pub(crate) to: String, pub(crate) kind: String, pub(crate) source: String, pub(crate) weight: f64 }

#[allow(dead_code)] // 仅供测试或独立二进制使用。
pub(crate) fn graph_adjacency_full() -> std::collections::HashMap<String, Vec<GraphEdgeMeta>> {
    graph_adjacency_of(&Connection::open(&kernel_db()).expect("kernel.db"))
}

pub(crate) fn graph_adjacency_of(conn: &Connection) -> std::collections::HashMap<String, Vec<GraphEdgeMeta>> {
    graph_adjacency_asof(conn, None)
}
/// 二批：as-of 邻接表——kg 边按 invalid_at 过滤（at 时点已失效的不进图；cooccur 无时效恒在）。
pub(crate) fn graph_adjacency_asof(conn: &Connection, at: Option<chrono::DateTime<chrono::Utc>>)
    -> std::collections::HashMap<String, Vec<GraphEdgeMeta>> {
    let mut adj: std::collections::HashMap<String, Vec<GraphEdgeMeta>> = std::collections::HashMap::new();
    if let Ok(mut stmt) = conn.prepare("SELECT a,b,n FROM cooccur WHERE n>=2") {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?))
        }) {
            for (a, b, n) in rows.filter_map(row_ok) {
                adj.entry(a.clone()).or_default().push(GraphEdgeMeta {
                    to: b.clone(), kind: "cooccur".into(), source: String::new(), weight: n as f64,
                });
                adj.entry(b).or_default().push(GraphEdgeMeta {
                    to: a, kind: "cooccur".into(), source: String::new(), weight: n as f64,
                });
            }
        }
    }
    if let Ok(mut stmt) = conn.prepare("SELECT a,b,type,source,weight,COALESCE(invalid_at,'') FROM kg_relations") {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?,
                r.get::<_, String>(3)?, r.get::<_, f64>(4)?, r.get::<_, String>(5)?))
        }) {
            for (a, b, kind, source, weight, invalid_at) in rows.filter_map(row_ok) {
                if let Some(at) = at {
                    if !still_valid_at(&invalid_at, at) { continue; }  // at 时点已失效
                }
                adj.entry(a).or_default().push(GraphEdgeMeta { to: b, kind, source, weight });
            }
        }
    }
    adj
}

/// BE-GRAPH-01：按需邻域——从指定实体 BFS 扩图（depth 1..=5，节点上限防大图全量渲染）。
#[allow(dead_code)] // 仅供测试或独立二进制使用。
pub(crate) fn graph_neighborhood(node: &str, depth: usize, limit: usize) -> serde_json::Value {
    graph_neighborhood_asof(&Connection::open(&kernel_db()).expect("kernel.db"), node, depth, limit, None)
}

#[allow(dead_code)] // 仅供测试或独立二进制使用。
pub(crate) fn graph_neighborhood_in(conn: &Connection, node: &str, depth: usize, limit: usize) -> serde_json::Value {
    graph_neighborhood_asof(conn, node, depth, limit, None)
}

pub(crate) fn graph_neighborhood_asof(conn: &Connection, node: &str, depth: usize, limit: usize,
    at: Option<chrono::DateTime<chrono::Utc>>) -> serde_json::Value {
    let counts: std::collections::HashMap<String, i64> = conn
        .prepare("SELECT name,count FROM entities")
        .and_then(|mut s| {
            s.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
                .map(|rows| rows.filter_map(row_ok).collect())
        })
        .unwrap_or_default();
    let adj = graph_adjacency_asof(conn, at);
    if !adj.contains_key(node) {
        return serde_json::json!({"error": "entity not found", "node": node});
    }
    let depth = depth.clamp(1, 5);
    let limit = limit.clamp(1, 300);
    let mut visited: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut edge_seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut edges_json = vec![];
    let mut frontier = vec![node.to_string()];
    visited.insert(node.to_string());
    let mut truncated = false;
    'outer: for _ in 0..depth {
        let mut next = vec![];
        for cur in &frontier {
            for e in adj.get(cur).into_iter().flatten() {
                let edge_key = if e.kind == "cooccur" {
                    let (a, b) = if cur.as_str() <= e.to.as_str() { (cur.clone(), e.to.clone()) } else { (e.to.clone(), cur.clone()) };
                    format!("cooccur|{a}|{b}")
                } else {
                    format!("{}|{}|{}|{}", e.kind, cur, e.to, e.source)
                };
                if edge_seen.insert(edge_key) {
                    edges_json.push(serde_json::json!({"a": cur, "b": e.to, "type": e.kind,
                        "source": e.source, "weight": e.weight}));
                }
                if !visited.contains(&e.to) {
                    if visited.len() >= limit {
                        truncated = true;
                        break 'outer;
                    }
                    visited.insert(e.to.clone());
                    next.push(e.to.clone());
                }
            }
        }
        frontier = next;
        if frontier.is_empty() { break; }
    }
    let mut names: Vec<&String> = visited.iter().collect();
    names.sort();
    let nodes_json: Vec<serde_json::Value> = names.iter()
        .map(|name| serde_json::json!({"name": name, "count": counts.get(*name).copied().unwrap_or(0)}))
        .collect();
    serde_json::json!({"node": node, "depth": depth, "nodes": nodes_json, "edges": edges_json,
        "truncated": truncated,
        "as_of": at.map(|a| a.to_rfc3339()).unwrap_or_default()})
}

/// BE-GRAPH-01：最短路升级版——BFS 记录父边，返回节点路径 + 每跳边元数据（类型/来源/权重）+ 证据 URI。
pub(crate) fn graph_path_rich(from: &str, to: &str) -> serde_json::Value {
    graph_path_rich_in(&Connection::open(&kernel_db()).expect("kernel.db"), from, to)
}

pub(crate) fn graph_path_rich_in(conn: &Connection, from: &str, to: &str) -> serde_json::Value {
    let adj = graph_adjacency_of(conn);
    let missing = |what: &str| serde_json::json!({"error": format!("{what} not found"), "from": from, "to": to});
    if !adj.contains_key(from) { return missing("from"); }
    if !adj.contains_key(to) { return missing("to"); }
    let mut prev: std::collections::HashMap<String, (String, String, String, String, f64)> =
        std::collections::HashMap::new(); // node -> (parent, kind, source, direction_parent, weight)
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut queue = std::collections::VecDeque::new();
    queue.push_back(from.to_string());
    seen.insert(from.to_string());
    while let Some(cur) = queue.pop_front() {
        if cur == to { break; }
        for e in adj.get(&cur).into_iter().flatten() {
            if seen.insert(e.to.clone()) {
                prev.insert(e.to.clone(), (cur.clone(), e.kind.clone(), e.source.clone(), cur.clone(), e.weight));
                queue.push_back(e.to.clone());
            }
        }
    }
    if !seen.contains(to) {
        return serde_json::json!({"from": from, "to": to, "path": serde_json::Value::Null, "edges": []});
    }
    let mut path = vec![to.to_string()];
    let mut edges = vec![];
    let mut cur = to.to_string();
    while cur != from {
        let Some((parent, kind, source, _dir, weight)) = prev.get(&cur) else { break };
        edges.push(serde_json::json!({"a": parent, "b": cur, "type": kind, "source": source, "weight": weight}));
        path.push(parent.clone());
        cur = parent.clone();
    }
    path.reverse();
    edges.reverse();
    let evidence: Vec<String> = path.iter()
        .map(|name| format!("mem://entity/{}", mem_uri_encode(name)))
        .collect();
    serde_json::json!({"from": from, "to": to, "hops": path.len() - 1,
        "path": path, "edges": edges, "evidence": evidence})
}

pub(crate) fn subgraph_pagerank(entities: &[String]) -> serde_json::Value {
    let adj = cooccur_adj();
    let set: std::collections::HashSet<&str> = entities.iter().map(|s| s.as_str()).collect();
    let nodes: Vec<&String> = adj.keys().filter(|k| set.contains(k.as_str())).collect();
    if nodes.len() < 2 {
        return serde_json::json!({"nodes": entities, "scores": {}});
    }
    let idx: std::collections::HashMap<&str, usize> =
        nodes.iter().enumerate().map(|(i, n)| (n.as_str(), i)).collect();
    let n = nodes.len() as f64;
    let mut ranks = vec![1.0 / n; nodes.len()];
    let d = 0.85;
    for _ in 0..20 {
        let mut next = vec![(1.0 - d) / n; nodes.len()];
        for (i, node) in nodes.iter().enumerate() {
            let nbs: Vec<usize> = adj[*node].iter()
                .filter_map(|nb| idx.get(nb.as_str()).copied()).collect();
            if nbs.is_empty() { continue; }
            let share = ranks[i] * d / nbs.len() as f64;
            for j in nbs { next[j] += share; }
        }
        ranks = next;
    }
    let mut scores = serde_json::Map::new();
    let mut order: Vec<(usize, f64)> = ranks.iter().cloned().enumerate().collect();
    order.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
    for (i, s) in order {
        scores.insert(nodes[i].clone(), ((s * 10_000.0).round() / 10_000.0).into());
    }
    serde_json::json!({"nodes": entities, "scores": scores})
}

// ═══ 变更影响包、信号回流、规则 outcome 与视图单元测试 ═══
#[cfg(test)]
pub(crate) mod context_pack_and_rules_tests {
    use super::*;
    // 测试专用符号：非测试代码不引用，头部导入会在 lib 构建下报 unused
    use crate::retrieval::{idle_refr, touch_memory_hits};

    // ── ：变更影响知识包 ──

    #[test]
    fn pack_keyword_extraction_pulls_idents_paths_tickets() {
        // diff 里的类名/路径/工单号/git SHA/中文词全部要出来
        let kw = extract_pack_keywords("",
            "修改 src/main/java/com/example/sync/IndexSyncWorkerImpl.java 时删除了 @Override 注解\n",
            "1000001 a1b2c3d4e 熔断兜底");
        assert!(kw.contains(&"indexsyncworkerimpl".to_string()), "类名词干: {kw:?}");
        assert!(!kw.contains(&"indexsyncworkerimpl.java".to_string()), "不带扩展名");
        assert!(kw.contains(&"sync".to_string()) && kw.contains(&"src".to_string()), "路径段: {kw:?}");
        assert!(kw.contains(&"1000001".to_string()), "工单号: {kw:?}");
        assert!(kw.contains(&"a1b2c3d4e".to_string()), "git SHA: {kw:?}");
        assert!(kw.contains(&"熔断".to_string()) && kw.contains(&"兜底".to_string()), "中文分词: {kw:?}");
        // query 原文也参与抽取（jieba 切出 检索/评审）；上限 24；全空输入 → 空
        let kw2 = extract_pack_keywords("检索评审 IndexSyncWorkerImpl", "", "");
        assert!(kw2.contains(&"检索".to_string()) && kw2.contains(&"评审".to_string()),
            "query 抽取: {kw2:?}");
        assert!(kw2.contains(&"indexsyncworkerimpl".to_string()));
        let many = extract_pack_keywords("", &"aaaaaaaa ".repeat(40), "");
        assert!(many.len() <= 24, "关键词上限: {}", many.len());
        assert!(extract_pack_keywords("", "", "").is_empty());
    }

    #[test]
    fn pack_rules_match_partition_and_assemble() {
        let stack = vec![
            serde_json::json!({"id":"r1","scope":"global","kind":"manual","title":"安全红线",
                "content":"禁止输出密钥","updated_at":"2026-09-01"}),
            serde_json::json!({"id":"r2","scope":"owner","kind":"manual","title":"检索评审",
                "content":"IndexSyncWorkerImpl 改动必须核对 @Override 注解","updated_at":"2026-09-02"}),
            serde_json::json!({"id":"r3","scope":"global","kind":"manual","title":"无关规则",
                "content":"每日看简报","updated_at":"2026-09-03"}),
            serde_json::json!({"id":"r4","scope":"global","kind":"manual","title":"检索",
                "content":"检索 领域规则","updated_at":"2026-09-04"}),
        ];
        let kw = vec!["indexsyncworkerimpl".to_string(), "检索".to_string()];
        let hits = rules_keyword_matches(&stack, &kw);
        let hit_ids: Vec<&str> = hits.iter().filter_map(|(r, _)| r["id"].as_str()).collect();
        assert_eq!(hit_ids, vec!["r2", "r4"], "r1/r3 不收，命中数多的前置: {hit_ids:?}");

        let mem_results = vec![
            serde_json::json!({"kind":"memory","id":"m1","title":"教训","type":"lesson","text":"t","score":0.9,"date":"d"}),
            serde_json::json!({"kind":"memory","id":"m2","title":"背景","type":"context","text":"t","score":0.8,"date":"d"}),
            serde_json::json!({"kind":"memory","id":"m3","title":"事实","type":"fact","text":"t","score":0.7,"date":"d"}),
        ];
        let gnodes = vec![serde_json::json!({"name":"熔断","count":9})];
        let gedges = vec![serde_json::json!({"a":"熔断","b":"限流","type":"cooccur","source":""})];
        let chunks = vec![serde_json::json!({"id":7,"file":"f.md","section":"s","type":"review","date":"d","text":"x","score":0.5})];
        let pack = context_pack_assemble(&hits, &[], &mem_results, &gnodes, &gedges, &chunks, 2, 42.5);
        // 契约固定三级结构 + meta
        for k in ["must_read", "related", "background"] {
            assert!(pack[k].is_array(), "缺 {k}");
        }
        assert_eq!(pack["meta"]["sources"]["rules"], 2);
        assert_eq!(pack["meta"]["sources"]["graph"], 1);
        assert_eq!(pack["meta"]["sources"]["search"], 4, "记忆3+语料1");
        assert_eq!(pack["meta"]["took_ms"], 42.5);
        // must_read：规则前置，lesson/decision 随后；context 进 background；fact 进 related
        let must = pack["must_read"].as_array().unwrap();
        assert_eq!(must[0]["kind"], "rule");
        assert_eq!(must[0]["id"], "r2");
        assert!(must.iter().any(|m| m["id"] == "m1"), "lesson 进 must_read");
        assert!(pack["background"].as_array().unwrap().iter().any(|m| m["id"] == "m2"), "context 进 background");
        assert!(pack["background"].as_array().unwrap().iter().any(|c| c["kind"] == "chunk"), "语料源进 background");
        // B1 出处锚：memory 条目 uri=mem://memory/{id}；chunk 条目 id（rowid 原样透传）+uri
        let bg = pack["background"].as_array().unwrap();
        let m2 = bg.iter().find(|m| m["id"] == "m2").unwrap();
        assert_eq!(m2["uri"], serde_json::json!("mem://memory/m2"), "memory 条目带出处 uri: {m2:?}");
        let c7 = bg.iter().find(|c| c["kind"] == "chunk").unwrap();
        assert_eq!(c7["id"], serde_json::json!(7), "chunk 条目带 rowid id: {c7:?}");
        assert_eq!(c7["uri"], serde_json::json!("mem://source/f.md"),
            "chunk 条目带出处 uri（mem://source/文件名）: {c7:?}");
        let must1 = pack["must_read"].as_array().unwrap().iter()
            .find(|m| m["id"] == "m1").unwrap();
        assert_eq!(must1["uri"], serde_json::json!("mem://memory/m1"), "必读记忆同样带 uri: {must1:?}");
        let rel = pack["related"].as_array().unwrap();
        assert!(rel.iter().any(|r| r["kind"] == "entity" && r["name"] == "熔断"), "图谱实体进 related");
        assert!(rel.iter().any(|r| r["kind"] == "edge"), "图谱边进 related");
        assert!(rel.iter().any(|r| r["id"] == "m3"), "fact 记忆进 related");
    }

    #[test]
    fn pack_graph_lane_merges_and_skips_unknown_seeds() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE entities(name TEXT PRIMARY KEY, count INTEGER);
             CREATE TABLE cooccur(a TEXT, b TEXT, n INTEGER, PRIMARY KEY(a,b));
             CREATE TABLE kg_relations(a TEXT, b TEXT, type TEXT, source TEXT, weight REAL, invalid_at TEXT NOT NULL DEFAULT '');
             INSERT INTO entities VALUES('熔断',9),('限流',5),('校验',3);
             INSERT INTO cooccur VALUES('熔断','限流',7),('限流','校验',4);
             INSERT INTO kg_relations VALUES('熔断','校验','affects','nmem',0.8,'');").unwrap();
        let seeds = vec!["不存在".to_string(), "熔断".to_string()];
        let (nodes, edges, hits) = pack_graph_lane(&conn, &seeds, 2, 50);
        assert_eq!(hits, 1, "未知种子跳过不计数");
        let names: Vec<&str> = nodes.iter().filter_map(|n| n["name"].as_str()).collect();
        assert!(names.contains(&"熔断") && names.contains(&"限流") && names.contains(&"校验"), "{names:?}");
        assert!(edges.len() >= 2, "cooccur 边 + kg 边合并: {edges:?}");
        // 空种子 → 空结果不阻塞
        let (n0, e0, h0) = pack_graph_lane(&conn, &[], 2, 50);
        assert!((n0.len(), e0.len(), h0) == (0, 0, 0));
    }

    // ── ：使用信号回流 ──

    #[test]
    fn touch_memory_hits_updates_and_swallows_errors() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, hit_count INTEGER NOT NULL DEFAULT 0,
               last_accessed_at TEXT NOT NULL DEFAULT '');
             INSERT INTO memories(id) VALUES('a'),('b');").unwrap();
        let results = vec![
            serde_json::json!({"kind":"memory","id":"a"}),
            serde_json::json!({"kind":"memory","id":"b"}),
            serde_json::json!({"kind":"memory","id":"ghost"}),   // 不存在的 id：0 行受影响不计
            serde_json::json!({"kind":"chunk","id":1}),          // 非 memory 不写回
        ];
        let n = touch_memory_hits(&conn, &results);
        assert_eq!(n, 2, "仅存在的 memory 命中写回: {n}");
        let (ha, ta): (i64, String) = conn.query_row(
            "SELECT hit_count, last_accessed_at FROM memories WHERE id='a'", [],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(ha, 1);
        assert!(!ta.is_empty(), "last_accessed_at 已刷新");
        // 命中两次 → 计数累加（衰减续期信号）
        touch_memory_hits(&conn, &results);
        let h2: i64 = conn.query_row("SELECT hit_count FROM memories WHERE id='b'", [], |r| r.get(0)).unwrap();
        assert_eq!(h2, 2);
        // 缺列的旧表：写回静默失败不 panic（护栏红线）
        let old = Connection::open_in_memory().unwrap();
        old.execute_batch("CREATE TABLE memories(id TEXT PRIMARY KEY); INSERT INTO memories(id) VALUES('a');").unwrap();
        assert_eq!(touch_memory_hits(&old, &results), 0, "缺列吞错返回 0");
    }

    #[test]
    fn idle_refr_prefers_confirmed_then_accessed_then_created() {
        // 闲置基准：COALESCE(last_accessed_at, created_at)，人工确认仍最高优先
        assert_eq!(idle_refr("", "", "created-1"), "created-1", "无信号回落 created_at");
        assert_eq!(idle_refr("", "accessed-1", "created-1"), "accessed-1", "命中续期覆盖 created_at");
        assert_eq!(idle_refr("confirmed-1", "accessed-1", "created-1"), "confirmed-1", "人工确认最高优先");
        assert_eq!(idle_refr("confirmed-1", "", "created-1"), "confirmed-1");
    }

    // ── ：规则 outcome ──

    fn outcome_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE flags(id TEXT PRIMARY KEY, kind TEXT, mem_ids TEXT, reason TEXT,
               status TEXT DEFAULT 'open', created_at TEXT, expires_at TEXT DEFAULT '');").unwrap();
        conn
    }

    #[test]
    fn rule_outcome_records_and_auto_flags_on_double_failure() {
        // 快修票根治间歇失败：旧版 g6_pin_home 短持锁（钉完即释）——
        // 本测试体经 rules_add_on(manual→active)→rules_sync_hosts→mem_db 晚绑定
        // 读 ST_HOME，无锁裸奔窗口内并行邻居夹具（bug_no_table_still_none 的
        // st_rnt_notbl_* 同族）重钉后 Drop 清目录（粘性不摘 env），mem_db 打开已删
        // 目录的 memory.db → CannotOpen panic（统筹验收 2 次/841 跑中 1 次间歇失败，
        // 探针确定性复现同签名）。改 m4/m5「合流修」同款：全程持锁 + 内联钉定
        // （std:Mutex 不可重入故不能包 g6_pin_home；log 钉定一并内联）。
        let _g6 = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = std::env::temp_dir().join(format!("st_jdh_ro_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("ST_HOME", home.to_str().unwrap());
        crate::log::log_path_override_set(
            Some(home.join("logs/kernel.log").to_str().unwrap().to_string()));
        struct RoEnv<'a> {
            _g: std::sync::MutexGuard<'a, ()>,
            dir: std::path::PathBuf,
        }
        impl Drop for RoEnv<'_> {
            fn drop(&mut self) {
                // 粘性口径（RntEnv 先例）：Drop 只清临时目录不摘 ST_HOME——摘 env 开
                // 「未钉窗口」，并行无锁测试经 log_event→data_root 撞 G6 守卫 panic
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }
        let _ro = RoEnv { _g: _g6, dir: home.clone() };
        // 事故补钉：上面注释已写明本测试经 rules_add_on(manual→active)→
        // rules_sync_hosts 走全落点同步，而内置第二落点在 $HOME 下——原先只钉 ST_HOME
        // 不钉 HOME，每次跑测试都把空栈区块写进真实的机器人宿主文件（发版门测试门亦然）。
        // HOME 钉到同一临时假壳，Drop 还原（U1bEnv / auth.rs HomePin 同款）。
        struct HomePin(String);
        impl Drop for HomePin {
            fn drop(&mut self) { std::env::set_var("HOME", &self.0); }
        }
        let _hp = HomePin(std::env::var("HOME").unwrap_or_default());
        std::env::set_var("HOME", home.to_str().unwrap());
        let conn = outcome_conn();
        assert_eq!(rule_outcome_record(&conn, "nope", "有效", "").unwrap_err(), "规则不存在");
        // 建一条 manual 生效规则
        let r = rules_add_on(&conn, &serde_json::json!({"scope":"global",
            "title":"Schema 变更必须集成验证","content":"schema 过滤上线前须集成测试验证"}), "t").unwrap();
        let rid = r["id"].as_str().unwrap().to_string();
        // 非法 outcome 拒绝（四态：有效/带偏差/失效/放弃）
        assert!(rule_outcome_record(&conn, &rid, "amazing", "").is_err());
        // 一次失效：不出 flag
        let v1 = rule_outcome_record(&conn, &rid, "失效", "git://repo/1000001").unwrap();
        assert_eq!(v1["failures"], 1);
        assert_eq!(v1["flag_created"], false);
        // 第二次失效：自动出 flag（复用 flags 机制）
        let v2 = rule_outcome_record(&conn, &rid, "失效", "").unwrap();
        assert_eq!(v2["failures"], 2);
        assert_eq!(v2["flag_created"], true);
        let (kind, status, mem_ids): (String, String, String) = conn.query_row(
            "SELECT kind,status,mem_ids FROM flags WHERE id=?",
            [v2["flag_id"].as_str().unwrap()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!((kind.as_str(), status.as_str()), ("rule_deprecated", "open"));
        assert_eq!(mem_ids, rid, "mem_ids 存规则 id 供去重");
        // 第三次失效：已有 open 同类 flag，不重复生成
        let v3 = rule_outcome_record(&conn, &rid, "失效", "").unwrap();
        assert_eq!(v3["failures"], 3);
        assert_eq!(v3["flag_created"], false);
        let n_flags: i64 = conn.query_row("SELECT COUNT(*) FROM flags WHERE kind='rule_deprecated'",
            [], |r| r.get(0)).unwrap();
        assert_eq!(n_flags, 1);
        // 四态计数徽标数据 + outcome 落库走 ensure 后的表（生产建表缺口闭环）
        let counts = rule_outcome_counts(&conn, &rid);
        assert_eq!(counts["失效"], 3);
        assert_eq!(counts["有效"], 0);
        assert_eq!(counts["放弃"], 0);
        assert!(conn.query_row("SELECT COUNT(*) FROM rule_outcomes", [], |r| r.get::<_, i64>(0)).unwrap() >= 3);
        // 绊线（快修票）：env 依赖调用全部落定后 ST_HOME 仍须是本测试钉定的目录——
        // 若夹具退回短持锁/被邻居重钉撕裂，此处与 mem_db panic 一起显形
        assert_eq!(std::env::var("ST_HOME").unwrap_or_default(), home.to_str().unwrap(),
            "全程持锁下 ST_HOME 不得被并行邻居重钉");
    }

    // ── ：角色化视图 ──

    #[test]
    fn views_crud_stores_filter_verbatim() {
        let conn = Connection::open_in_memory().unwrap();
        // filter 对象形态
        let v1 = views_create_on(&conn, &serde_json::json!({"name":"评审视角",
            "filter":{"type":["decision","lesson","rule"],"labels":["app-core"]}})).unwrap();
        assert_eq!(v1["ok"], true);
        // filter_json 原始串形态（原样存取不校验结构）
        let v2 = views_create_on(&conn, &serde_json::json!({"name":"测试视角",
            "filter_json":"{\"kind\":\"qa\",\"raw\":true}"})).unwrap();
        assert!(views_create_on(&conn, &serde_json::json!({"name":"无过滤器"})).is_err());
        assert!(views_create_on(&conn, &serde_json::json!({"name":" ","filter":{}})).is_err(), "空名拒绝");
        let list = views_list_on(&conn);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["name"], "测试视角", "新视图在前");
        assert_eq!(list[1]["filter_json"]["type"].as_array().unwrap().len(), 3, "filter 对象原样还原");
        assert_eq!(list[0]["filter_json"]["raw"], true, "filter_json 串原样存取");
        // 删除：不存在报错，存在 ok
        assert!(views_delete_on(&conn, "ghost").is_err());
        let d = views_delete_on(&conn, v1["id"].as_str().unwrap()).unwrap();
        assert_eq!(d["ok"], true);
        assert_eq!(views_list_on(&conn).len(), 1);
        let _ = v2;
    }
}

/// #1：ST_HOME 是进程级 env——所有钉临时目录的测试共用此锁串行化，
/// 防 attempt 重试只保自己不保邻居的跨模块竞态（log_audit / log_rotation / e_i6 等）。
#[cfg(test)]
#[allow(dead_code)] // 仅供测试或独立二进制使用。
pub(crate) static ST_HOME_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
// （后删除同名 not(test) 兜底：18 个未门控测试 mod 已全部挂 #[cfg(test)]，
// 兜底的消费者清零；如未来再出现未门控测试 mod 引用此锁，恢复此兜底或直接给该 mod 挂门控。）

/// ═══ fs write outbox payload 补全——对端 apply 不丢正文 ═══
#[cfg(test)]
pub(crate) mod t3_fs_write_payload_tests {
    use super::*;

    /// 手搭 fs_write_memory_in 所需双库 schema（alias.rs s2 同款子集，in-memory 免 env）
    fn dbs() -> (Connection, Connection) {
        let m = Connection::open_in_memory().unwrap();
        m.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
             importance REAL, labels TEXT, source_ref TEXT, created_at TEXT, status TEXT, space_id TEXT);").unwrap();
        let k = Connection::open_in_memory().unwrap();
        k.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
             importance REAL, labels TEXT, status TEXT, vector BLOB, origin TEXT,
             space_id TEXT, rev INTEGER DEFAULT 1, source_ref TEXT);
             CREATE TABLE outbox(event_id TEXT PRIMARY KEY, space_id TEXT, object_type TEXT,
             object_id TEXT, op TEXT, base_revision INTEGER, revision INTEGER,
             payload TEXT, created_at TEXT);").unwrap();
        // 真相源行：type=decision、importance=0.7（与 apply 侧回落值 fact/0.5 刻意错开，
        // 缺列即断言失败——防回落口径静默复燃）
        m.execute("INSERT INTO memories(id,title,content,type,importance,labels,space_id)
             VALUES('mem_a','标题A','旧正文','decision',0.7,'work,核心','default')", []).unwrap();
        k.execute("INSERT INTO memories(id,title,content,type,importance,labels,status,origin,space_id,rev)
             VALUES('mem_a','标题A','旧正文','decision',0.7,'work,核心','active','python','default',3)", []).unwrap();
        (m, k)
    }

    #[test]
    fn fs_write_outbox_payload_carries_content_type_importance_labels() {
        let (m, k) = dbs();
        let r = fs_write_memory_in(&m, &k, "mem_a",
            &serde_json::json!({"body": "新正文"}), Some(vec![1u8, 2, 3, 4])).unwrap();
        assert_eq!(r["ok"], true, "{r}");
        // 增强项：事件的 op 必须是 upsert——对端 apply 只认 upsert 与 delete，
        // 原先发 update 会对端不写库却回已接收
        let (op, payload): (String, String) = k.query_row(
            "SELECT op,payload FROM outbox WHERE object_id='mem_a'", [],
            |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
        assert_eq!(op, "upsert", "记忆改写的同步事件 op 不得是 update");
        let stale: i64 = k.query_row("SELECT COUNT(*) FROM outbox WHERE op='update'", [],
            |row| row.get(0)).unwrap();
        assert_eq!(stale, 0);
        let pj: serde_json::Value = serde_json::from_str(&payload).unwrap();
        // 对端 apply 取值口径逐列核对（api_sync push 应用段同款表达式）
        assert_eq!(pj["content"].as_str().unwrap_or_default(), "新正文",
            "对端 apply pj[\"content\"] 不得再被清空（原 payload 只有 title/labels）");
        assert_eq!(pj["title"].as_str().unwrap_or_default(), "标题A");
        assert_eq!(pj["type"].as_str().unwrap_or("fact"), "decision",
            "type 不得回落 fact");
        assert!((pj["importance"].as_f64().unwrap_or(0.5) - 0.7).abs() < 1e-9,
            "importance 不得回落 0.5");
        assert_eq!(pj["labels"].as_str().unwrap_or_default(), "work,核心");
        // 事件形态对照 agent.rs remember_event_persist：字段名/类型一致
        for key in ["title", "content", "type", "importance", "labels"] {
            assert!(pj.get(key).is_some(), "payload 缺 {key}: {pj}");
        }
    }

    #[test]
    fn fs_write_labels_patch_flows_into_payload() {
        let (m, k) = dbs();
        // vec=None 走无 outbox 的降级分支（既有口径），带向量才产事件
        fs_write_memory_in(&m, &k, "mem_a",
            &serde_json::json!({"labels": "改过"}), Some(vec![1u8, 2, 3, 4])).unwrap();
        let payload: String = k.query_row(
            "SELECT payload FROM outbox WHERE object_id='mem_a' ORDER BY rowid DESC LIMIT 1", [],
            |row| row.get(0)).unwrap();
        let pj: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(pj["labels"].as_str().unwrap_or_default(), "改过");
        assert_eq!(pj["content"].as_str().unwrap_or_default(), "旧正文",
            "未改 body 时 payload 携带现值正文（对端不丢正文）");
    }
}

// ═══ ：上下文面空间收口——context_bundle/context_pack 逐段 ═══
// 审计定性最大泄漏面：身份 key 调 bundle 一次性带出全库规则全文（global/owner 层）+
// 跨空间高重要性记忆标题 + 近 7 天语料文件名 + 全库洞察（均经全局简报文件 preview 段）。
// 语义：有空间语义的面→过滤；全局层→身份下省略并标注；root/本机零变化。
#[cfg(test)]
pub(crate) mod i1_context_scope_tests {
    use super::*;
    use crate::api_rules::{context_bundle_api, context_pack_api};

    /// 夹具：钉 ST_HOME + 双库（memory.db：spaces/memories/guidance_rules/insights/skills；
    /// kernel.db：chunks/entities/cooccur）+ 身份 key（ed_i1/editor/spaces=[alpha]）+
/// 全局简报文件（混入 alpha 与 beta 秘密内容，模拟生产 briefing 全库产物）。
    struct Fx {
        _g: std::sync::MutexGuard<'static, ()>,
        dir: std::path::PathBuf,
    }
    impl Drop for Fx {
        fn drop(&mut self) {
            // 粘性口径：只清临时目录，不摘 ST_HOME（纪律 2）
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
    fn fx(tag: &str) -> Fx {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_i1_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        let now = now_utc();
        // kernel.db：chunks（space_id 有列）/entities（space_id 逗号集合）/cooccur
        let k = Connection::open(dir.join("kernel.db")).unwrap();
        k.execute_batch(&format!(
            "CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, section TEXT, text TEXT,
               type TEXT DEFAULT '', date TEXT DEFAULT '', space_id TEXT NOT NULL DEFAULT 'default');
             CREATE TABLE entities(name TEXT PRIMARY KEY, count INTEGER DEFAULT 0,
               space_id TEXT NOT NULL DEFAULT 'default');
             CREATE TABLE cooccur(a TEXT, b TEXT, n INTEGER DEFAULT 2,
               space_id TEXT NOT NULL DEFAULT 'default');
             CREATE TABLE kg_relations(a TEXT, b TEXT, type TEXT, source TEXT DEFAULT '',
               weight REAL DEFAULT 0.5, invalid_at TEXT NOT NULL DEFAULT '');
             INSERT INTO chunks(file,section,text,type,date,space_id) VALUES
               ('alpha-corpus.md','s1','alpha 语料正文','review','{today}','alpha'),
               ('beta-secret-corpus.md','s1','beta 秘密语料','review','{today}','beta');
             INSERT INTO entities(name,count,space_id) VALUES('检索',9,'beta'),('检索网关',5,'alpha');
             INSERT INTO cooccur(a,b,n,space_id) VALUES('检索','检索网关',3,'beta');")).unwrap();
        drop(k);
        // memory.db：真源超集（guidance_rules 三层 + insights 无空间列 + skills 全局）
        let m = Connection::open(dir.join("memory.db")).unwrap();
        m.execute_batch(&format!(
            "CREATE TABLE spaces(id TEXT PRIMARY KEY, name TEXT DEFAULT '',
               sharing TEXT DEFAULT 'strict', archived INTEGER DEFAULT 0);
             CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT,
               type TEXT DEFAULT 'fact', importance REAL DEFAULT 0.5, labels TEXT DEFAULT '',
               created_at TEXT DEFAULT '', status TEXT DEFAULT 'active',
               space_id TEXT DEFAULT 'default');
             CREATE TABLE insights(id INTEGER PRIMARY KEY, content TEXT, created_at TEXT);
             CREATE TABLE skills(id TEXT PRIMARY KEY, name TEXT, body TEXT, enabled INTEGER DEFAULT 1);
             CREATE TABLE guidance_rules(id TEXT PRIMARY KEY, scope TEXT NOT NULL,
               space_id TEXT NOT NULL DEFAULT '', kind TEXT NOT NULL DEFAULT 'manual',
               title TEXT NOT NULL DEFAULT '', content TEXT NOT NULL,
               status TEXT NOT NULL DEFAULT 'candidate', confidence REAL NOT NULL DEFAULT 0,
               evidence TEXT NOT NULL DEFAULT '[]', created_by TEXT NOT NULL DEFAULT '',
               created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
             INSERT INTO spaces(id,name) VALUES('alpha','甲空间'),('beta','乙空间');
             INSERT INTO memories(id,title,content,type,importance,created_at,space_id) VALUES
               ('m_a','ALPHA-MEM-TITLE','alpha 内容','fact',0.9,'{now}','alpha'),
               ('m_b','BETA-SECRET-MEM-TITLE','beta 秘密','fact',0.9,'{now}','beta');
             INSERT INTO insights(content,created_at) VALUES(
               '{{\"kind\":\"矛盾\",\"insight\":\"BETA-INSIGHT-SECRET\",\"evidence\":\"beta 证据\"}}','{now}');
             INSERT INTO skills(id,name,body,enabled) VALUES
               ('sk_search','检索技能','检索 技能正文 SKILL-SECRET',1);
             INSERT INTO guidance_rules(id,scope,space_id,kind,title,content,status,created_at,updated_at) VALUES
               ('g_search','global','','manual','全局检索红线','检索 领域全局规则正文 GLOBAL-RULE-SECRET','active','2026-10-01','2026-10-01'),
               ('g_own','owner','','manual','owner 层规则','OWNER-RULE-SECRET','active','2026-10-02','2026-10-02'),
               ('r_alpha','space','alpha','manual','alpha 检索规则','检索 alpha 空间规则正文','active','2026-10-03','2026-10-03'),
               ('r_beta','space','beta','manual','beta 秘密规则','BETA-RULE-SECRET','active','2026-10-04','2026-10-04');")).unwrap();
        drop(m);
        // 全局简报文件（默认部署形态：全库混编——beta 秘密三段俱全）
        std::fs::write(dir.join(format!("briefing-{today}.md")), format!(
            "# 工作简报 {today}\n\n## 高重要性记忆\n\
             - [fact|0.9] BETA-SECRET-MEM-TITLE ({today})\n\
             - [fact|0.9] ALPHA-MEM-TITLE ({today})\n\n## 近 7 天语料\n\
             - **review** ×1：beta-secret-corpus.md\n\n## 洞察\n\
             - [矛盾] BETA-INSIGHT-SECRET（beta 证据）\n")).unwrap();
        // 身份 key（明文形态，与 key_matches sha256 等值比对互通——crit1 先例）
        std::fs::write(dir.join("remote_access.json"),
            r#"{"enabled":true,"users":{"ed_i1":{"key":"k_i1_ed","role":"editor","spaces":["alpha"],"enabled":true}}}"#
        ).unwrap();
        Fx { _g: lock, dir }
    }

    fn id_headers() -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", axum::http::HeaderValue::from_static("k_i1_ed"));
        h
    }

    async fn bundle(h: axum::http::HeaderMap, q: std::collections::HashMap<String,String>)
        -> serde_json::Value {
        context_bundle_api(h, axum::http::Uri::default(), axum::extract::Query(q)).await.0
    }

    async fn pack(h: axum::http::HeaderMap, body: serde_json::Value) -> serde_json::Value {
        context_pack_api(h, axum::http::Uri::default(), axum::Json(body)).await.0
    }

    fn q_of(pairs: &[(&str, &str)]) -> std::collections::HashMap<String,String> {
        pairs.iter().map(|(k,v)| (k.to_string(), v.to_string())).collect()
    }

    /// 红（现状泄漏形态）：身份 key（spaces=[alpha]）调 bundle——规则栈不得带出
    /// global/owner 层与 beta 空间层规则全文；简报预览不得带出 beta 记忆标题/
    /// beta 语料文件名/洞察文本，且按 alpha 空间现场渲染；响应须标注省略语义。
    #[tokio::test]
    async fn i1_bundle_identity_segments_scoped() {
        let _fx = fx("bundle");
        let v = bundle(id_headers(), q_of(&[("space", "alpha")])).await;
        assert!(v["error"].is_null(), "授权空间内应正常回包: {v}");
        let rules = v["rules"].as_array().cloned().unwrap_or_default();
        let ids: Vec<&str> = rules.iter().filter_map(|r| r["id"].as_str()).collect();
        assert!(!ids.contains(&"g_search"), "全局层规则全文不得外泄: {ids:?}");
        assert!(!ids.contains(&"g_own"), "owner 层规则全文不得外泄: {ids:?}");
        assert!(!ids.contains(&"r_beta"), "他空间（beta）space 层规则不得外泄: {ids:?}");
        assert!(ids.contains(&"r_alpha"), "授权空间 space 层规则须保留（过滤非清空）: {ids:?}");
        let note = v["rules_note"].as_str().unwrap_or_default();
        assert!(note.contains("全局规则对身份不可见"), "省略段须标注语义: {v}");
        let preview = v["briefing_preview"].as_str().unwrap_or_default();
        assert!(!preview.contains("BETA-SECRET-MEM-TITLE"), "跨空间高重要性记忆标题不得外泄: {preview}");
        assert!(!preview.contains("beta-secret-corpus.md"), "他空间语料文件名不得外泄: {preview}");
        assert!(!preview.contains("BETA-INSIGHT-SECRET"), "全库洞察不得外泄: {preview}");
        assert!(preview.contains("ALPHA-MEM-TITLE"), "授权空间记忆标题须按空间渲染: {preview}");
        assert!(preview.contains("alpha-corpus.md"), "授权空间语料清单须按空间渲染: {preview}");
        let notes = v["briefing_notes"].as_array().cloned().unwrap_or_default();
        assert!(!notes.is_empty(), "全局段省略须以 briefing_notes 标注: {v}");
    }

    /// 兼容锚：root/本机（无身份头）bundle 保持原有行为——global/owner/space 规则栈
    /// 照常、简报预览仍读全局文件（beta 内容照常可见）、响应不新增收口标注键。
    #[tokio::test]
    async fn i1_bundle_root_shape_unchanged_anchor() {
        let _fx = fx("anchor");
        let v = bundle(axum::http::HeaderMap::new(), q_of(&[("space", "alpha")])).await;
        let ids: Vec<&str> = v["rules"].as_array().into_iter().flatten()
            .filter_map(|r| r["id"].as_str()).collect();
        assert!(ids.contains(&"g_search") && ids.contains(&"g_own") && ids.contains(&"r_alpha"),
            "root 规则栈三层照常（g_search/g_own/r_alpha）: {ids:?}");
        let preview = v["briefing_preview"].as_str().unwrap_or_default();
        assert!(preview.contains("BETA-SECRET-MEM-TITLE"),
            "root 简报预览仍读全局文件（零变化锚）: {preview}");
        let obj = v.as_object().unwrap();
        assert!(!obj.contains_key("rules_note") && !obj.contains_key("briefing_notes"),
            "root 响应键集零变化（不新增收口标注）: {:?}", obj.keys().collect::<Vec<_>>());
    }

    /// 红（注入链）：/mcp 内部分发路径（机器令牌、身份强制已在 call_kernel 完成）——
    /// scope_spaces 参数须被 handler 消费，与身份直连同款逐段收口。
    #[tokio::test]
    async fn i1_bundle_machine_dispatch_scope_param_consumed() {
        let _fx = fx("mcpdisp");
        let v = bundle(axum::http::HeaderMap::new(),
            q_of(&[("space", "alpha"), ("scope_spaces", "alpha")])).await;
        let ids: Vec<&str> = v["rules"].as_array().into_iter().flatten()
            .filter_map(|r| r["id"].as_str()).collect();
        assert!(!ids.contains(&"g_search"), "内部分发授权集须生效（全局规则省略）: {ids:?}");
        assert!(v["rules_note"].as_str().unwrap_or_default().contains("全局规则对身份不可见"),
            "scope_spaces 路径同款标注: {v}");
        let preview = v["briefing_preview"].as_str().unwrap_or_default();
        assert!(!preview.contains("BETA-SECRET"), "scope_spaces 路径简报同款收口: {preview}");
    }

    /// 红（现状泄漏形态）：身份 key 调 pack——must_read 不得带出全局层规则与全局
    /// 技能全文；related 图谱邻域不得带出他空间实体；meta 须标注身份收口口径。
    #[tokio::test]
    async fn i1_pack_identity_scopes_rules_skills_graph() {
        let _fx = fx("pack");
        let v = pack(id_headers(), serde_json::json!({"query": "检索", "space": "alpha"})).await;
        assert!(v["error"].is_null(), "授权空间内应正常回包: {v}");
        let must = v["must_read"].as_array().cloned().unwrap_or_default();
        assert!(!must.iter().any(|m| m["kind"] == "rule" && m["id"] == "g_search"),
            "全局层规则不得进 must_read: {must:?}");
        assert!(must.iter().any(|m| m["kind"] == "rule" && m["id"] == "r_alpha"),
            "授权空间 space 层规则命中须保留: {must:?}");
        assert!(!must.iter().any(|m| m["kind"] == "skill"),
            "全局技能栈（无空间维度）身份下须省略: {must:?}");
        let related = v["related"].as_array().cloned().unwrap_or_default();
        assert!(!related.iter().any(|r| r["name"] == "检索"), "beta 空间实体不得外泄: {related:?}");
        assert!(related.iter().any(|r| r["name"] == "检索网关"),
            "alpha 空间实体须保留（过滤非清空）: {related:?}");
        assert!(!related.iter().any(|e| e["kind"] == "edge" && (e["a"] == "检索" || e["b"] == "检索")),
            "含 beta 端点的边不得外泄: {related:?}");
        assert!(v["meta"]["identity_scope"].is_object(), "meta 须标注身份收口口径: {v}");
    }

    /// 兼容锚：root/本机 pack 保持原有行为——全局规则照常进 must_read、他空间实体
    /// 照常可检索、meta 不新增 identity_scope 键。
    #[tokio::test]
    async fn i1_pack_root_shape_unchanged_anchor() {
        let _fx = fx("packroot");
        let v = pack(axum::http::HeaderMap::new(),
            serde_json::json!({"query": "检索", "space": "alpha"})).await;
        let must = v["must_read"].as_array().cloned().unwrap_or_default();
        assert!(must.iter().any(|m| m["kind"] == "rule" && m["id"] == "g_search"),
            "root 全局规则照常命中（零变化锚）: {must:?}");
        let related = v["related"].as_array().cloned().unwrap_or_default();
        assert!(related.iter().any(|r| r["name"] == "检索"),
            "root 图谱邻域全库照常（零变化锚）: {related:?}");
        assert!(v["meta"].as_object().map_or(true, |o| !o.contains_key("identity_scope")),
            "root meta 键集零变化: {v}");
    }

    /// 注入链（pack 机器令牌路径）：body 携 scope_spaces（call_kernel 权威注入）→
    /// handler 消费，规则/图谱同款收口。
    #[tokio::test]
    async fn i1_pack_machine_dispatch_scope_param_consumed() {
        let _fx = fx("packmcp");
        let v = pack(axum::http::HeaderMap::new(),
            serde_json::json!({"query": "检索", "space": "alpha", "scope_spaces": ["alpha"]})).await;
        let must = v["must_read"].as_array().cloned().unwrap_or_default();
        assert!(!must.iter().any(|m| m["kind"] == "rule" && m["id"] == "g_search"),
            "内部分发授权集须生效: {must:?}");
        let related = v["related"].as_array().cloned().unwrap_or_default();
        assert!(!related.iter().any(|r| r["name"] == "检索"), "图谱同款收口: {related:?}");
    }
}

// ═══ ：GET 通道多空间注入——context_bundle 身份缺省/显式多空间 ═══
// 红=现状：多空间身份（idb=alpha+beta）缺省只见首授权空间——space 层规则只注入
// alpha、简报预览只渲染 alpha；显式 ?space=alpha,beta 按 gate 字面校验必拒。
// 目标：缺省=全部授权空间（space 层规则/简报预览双空间并集）；显式逗号多空间
// 逐段校验放行；任一越权整体拒；显式单空间/单空间身份/root 零变化（i1 既有锚）。
#[cfg(test)]
pub(crate) mod g4_bundle_multi_space_tests {
    use super::*;
    use crate::api_rules::context_bundle_api;

    struct G4Fx { _g: std::sync::MutexGuard<'static, ()>, dir: std::path::PathBuf }
    impl Drop for G4Fx {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dir); }
    }
    fn fx(tag: &str) -> G4Fx {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_g4b_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        let now = now_utc();
        let k = Connection::open(dir.join("kernel.db")).unwrap();
        k.execute_batch(&format!(
            "CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, section TEXT, text TEXT,
               type TEXT DEFAULT '', date TEXT DEFAULT '', space_id TEXT NOT NULL DEFAULT 'default');
             INSERT INTO chunks(file,section,text,type,date,space_id) VALUES
               ('alpha-corpus.md','s1','alpha 语料正文','review','{today}','alpha'),
               ('beta-corpus.md','s1','beta 语料正文','design','{today}','beta');")).unwrap();
        drop(k);
        let m = Connection::open(dir.join("memory.db")).unwrap();
        m.execute_batch(&format!(
            "CREATE TABLE spaces(id TEXT PRIMARY KEY, name TEXT DEFAULT '',
               sharing TEXT DEFAULT 'strict', archived INTEGER DEFAULT 0);
             CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT,
               type TEXT DEFAULT 'fact', importance REAL DEFAULT 0.5, labels TEXT DEFAULT '',
               created_at TEXT DEFAULT '', status TEXT DEFAULT 'active',
               space_id TEXT DEFAULT 'default');
             CREATE TABLE insights(id INTEGER PRIMARY KEY, content TEXT, created_at TEXT);
             CREATE TABLE skills(id TEXT PRIMARY KEY, name TEXT, body TEXT, enabled INTEGER DEFAULT 1);
             CREATE TABLE guidance_rules(id TEXT PRIMARY KEY, scope TEXT NOT NULL,
               space_id TEXT NOT NULL DEFAULT '', kind TEXT NOT NULL DEFAULT 'manual',
               title TEXT NOT NULL DEFAULT '', content TEXT NOT NULL,
               status TEXT NOT NULL DEFAULT 'candidate', confidence REAL NOT NULL DEFAULT 0,
               evidence TEXT NOT NULL DEFAULT '[]', created_by TEXT NOT NULL DEFAULT '',
               created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
             INSERT INTO spaces(id,name) VALUES('alpha','甲空间'),('beta','乙空间');
             INSERT INTO memories(id,title,content,type,importance,created_at,space_id) VALUES
               ('m_a','ALPHA-G4-MEM','alpha 内容','fact',0.9,'{now}','alpha'),
               ('m_b','BETA-G4-MEM','beta 内容','fact',0.9,'{now}','beta');
             INSERT INTO skills(id,name,body,enabled) VALUES('sk1','技能','正文',1);
             INSERT INTO guidance_rules(id,scope,space_id,kind,title,content,status,created_at,updated_at) VALUES
               ('g_search','global','','manual','全局规则','GLOBAL-RULE','active','2026-10-01','2026-10-01'),
               ('r_alpha','space','alpha','manual','alpha 规则','alpha 空间规则正文','active','2026-10-03','2026-10-03'),
               ('r_beta','space','beta','manual','beta 规则','beta 空间规则正文','active','2026-10-04','2026-10-04');")).unwrap();
        drop(m);
        // 双身份：ida 单空间（alpha）、idb 双空间（alpha+beta）
        std::fs::write(dir.join("remote_access.json"),
            r#"{"enabled":true,"users":{
                 "ida":{"key":"k_g4ba","role":"editor","spaces":["alpha"],"enabled":true},
                 "idb":{"key":"k_g4bab","role":"editor","spaces":["alpha","beta"],"enabled":true}}}"#
        ).unwrap();
        G4Fx { _g: lock, dir }
    }
    fn ida() -> axum::http::HeaderMap { key_h("k_g4ba") }
    fn idb() -> axum::http::HeaderMap { key_h("k_g4bab") }
    fn key_h(k: &str) -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", axum::http::HeaderValue::from_str(k).unwrap());
        h
    }
    async fn bundle(h: axum::http::HeaderMap, q: &[(&str, &str)]) -> serde_json::Value {
        let map: std::collections::HashMap<String, String> = q.iter()
            .map(|(k, v)| (k.to_string(), v.to_string())).collect();
        context_bundle_api(h, axum::http::Uri::default(), axum::extract::Query(map)).await.0
    }
    fn rule_ids(v: &serde_json::Value) -> Vec<String> {
        v["rules"].as_array().into_iter().flatten()
            .filter_map(|r| r["id"].as_str()).map(String::from).collect()
    }

    /// 红（缺省注入）：双空间身份缺省 → space 层规则 alpha+beta 并集、简报预览
    /// 双空间记忆/语料可见（红=现状只注入 alpha，r_beta 与 BETA-G4-MEM 缺席）。
    #[tokio::test]
    async fn g4_bundle_dual_identity_default_all_spaces() {
        let _fx = fx("bdef");
        let v = bundle(idb(), &[]).await;
        let ids = rule_ids(&v);
        assert!(ids.contains(&"r_alpha".to_string()) && ids.contains(&"r_beta".to_string()),
            "缺省 space 层规则须双空间并集（红=现状仅 r_alpha）: {ids:?}");
        assert!(!ids.contains(&"g_search".to_string()), "全局层照常省略（现行语义保持）: {ids:?}");
        let preview = v["briefing_preview"].as_str().unwrap_or_default();
        assert!(preview.contains("ALPHA-G4-MEM") && preview.contains("BETA-G4-MEM"),
            "缺省简报预览双空间记忆均可见（红=现状 beta 缺席）: {preview}");
        assert!(preview.contains("alpha-corpus.md") && preview.contains("beta-corpus.md"),
            "缺省语料分组双空间均可见: {preview}");
        // 身份收口标注键保持（现行语义）
        assert!(v.get("rules_note").is_some() && v.get("briefing_notes").is_some(),
            "身份收口标注键不丢: {}", v.as_object().map(|o| o.keys().cloned().collect::<Vec<_>>()).unwrap_or_default().join(","));
    }

    /// 显式 ?space=alpha,beta：逐段校验放行，双空间并集；"space" 锚字段=首段。
    #[tokio::test]
    async fn g4_bundle_explicit_multi_space() {
        let _fx = fx("bexp");
        let v = bundle(idb(), &[("space", "beta,alpha")]).await;
        let ids = rule_ids(&v);
        assert!(ids.contains(&"r_alpha".to_string()) && ids.contains(&"r_beta".to_string()),
            "显式双空间（乱序）放行并集（红=gate 字面拒 error）: {ids:?}");
        assert_eq!(v["space"]["id"], serde_json::json!("beta"),
            "space 锚字段=显式首段（向后兼容单键消费方）: {v}");
    }

    /// 任一段越权 → 整体拒（逐段文案同现行风格）。
    #[tokio::test]
    async fn g4_bundle_explicit_multi_overreach_denied() {
        let _fx = fx("bover");
        let v = bundle(idb(), &[("space", "alpha,secret")]).await;
        assert_eq!(v["error"].as_str().unwrap_or_default(),
            "空间 secret 不在该身份可访问范围",
            "逐段校验文案（红=字面串拒文案不同）: {v}");
    }

    /// 单空间身份：显式单空间=现行单值路径同结果（零变化锚）；越权拒零变化。
    /// 缺省（无 space）：G4 升级=注入唯一授权空间（红=现状被 unwrap_or("default")
    /// 短路成显式 "default" 越权误拒——与 TOOLS schema「缺省注入首个授权空间」文档
    /// 相悖的潜伏 quirk，此处顺带修正并在设计报告说明）。
    #[tokio::test]
    async fn g4_bundle_single_identity_unchanged_anchor() {
        let _fx = fx("bone");
        // 缺省升级：单空间身份缺省=唯一授权空间（红=现状「空间 default 不在」误拒）
        let v = bundle(ida(), &[]).await;
        let ids = rule_ids(&v);
        assert!(ids.contains(&"r_alpha".to_string()) && !ids.contains(&"r_beta".to_string()),
            "单空间身份缺省=唯一授权空间（红=现状误拒 error）: {ids:?}");
        // 显式单空间零变化：与缺省同集
        let v2 = bundle(ida(), &[("space", "alpha")]).await;
        assert_eq!(rule_ids(&v2), ids, "显式单空间与缺省同集（单值路径零变化）");
        // 越权拒零变化
        let v3 = bundle(ida(), &[("space", "beta")]).await;
        assert!(v3["error"].as_str().unwrap_or_default().contains("不在该身份可访问范围"),
            "单空间越权拒零变化: {v3}");
        // 显式字面 "default"（非缺省）越权拒零变化：显式段照常逐字校验
        let v4 = bundle(ida(), &[("space", "default")]).await;
        assert!(v4["error"].as_str().unwrap_or_default().contains("不在该身份可访问范围"),
            "显式 default 越权拒零变化: {v4}");
    }

    /// /mcp dispatch 通道（无身份头 + scope_spaces 逗号串）：G4 起 dispatch 注入
    /// space=全授权集逗号串——bundle 空间层规则按注入集并集收口。
    #[tokio::test]
    async fn g4_bundle_dispatch_channel_multi_space() {
        let _fx = fx("bdsp");
        let v = bundle(axum::http::HeaderMap::new(),
            &[("space", "alpha,beta"), ("scope_spaces", "alpha,beta")]).await;
        let ids = rule_ids(&v);
        assert!(ids.contains(&"r_alpha".to_string()) && ids.contains(&"r_beta".to_string()),
            "dispatch 注入逗号集双空间并集（红=现状仅 space 首值）: {ids:?}");
        assert!(!ids.contains(&"g_pay".to_string()), "全局层照常省略: {ids:?}");
    }
}

// ═══ （利用率票包）：规则栈预算渲染 + 简报预览行边界截断 单测 ═══
#[cfg(test)]
pub(crate) mod u1_rules_budget_tests {
    use super::*;

    /// 夹具：5 条规则，顺序即旧 SQL 序（scope,updated_at 升序）——global：人工最旧
    /// (app)、nmem-import 批量两条同 ts；owner：learned 两条。与默认部署形态同构。
    fn fixture_rows() -> Vec<RuleRow> {
        vec![
            RuleRow { id: "r_app".into(), scope: "global".into(), kind: "manual".into(),
                title: "安全红线".into(), content: "禁止输出密钥原文".into(),
                confidence: 0.0, created_by: "app".into(), updated_at: "2026-09-12T00:00:00".into() },
            RuleRow { id: "r_imp1".into(), scope: "global".into(), kind: "manual".into(),
                title: "导入规则甲".into(), content: "甲内容".repeat(4),
                confidence: 0.0, created_by: "nmem-import".into(), updated_at: "2026-10-11T11:51:00".into() },
            RuleRow { id: "r_imp2".into(), scope: "global".into(), kind: "manual".into(),
                title: "导入规则乙".into(), content: "乙内容乙内容".into(),
                confidence: 0.0, created_by: "nmem-import".into(), updated_at: "2026-10-11T11:51:00".into() },
            RuleRow { id: "r_l09".into(), scope: "owner".into(), kind: "learned".into(),
                title: "学习规则高".into(), content: "高置信学习结论".into(),
                confidence: 0.9, created_by: "app".into(), updated_at: "2026-11-01T00:00:00".into() },
            RuleRow { id: "r_l06".into(), scope: "owner".into(), kind: "learned".into(),
                title: "学习规则低".into(), content: "低置信学习结论".into(),
                confidence: 0.6, created_by: "app".into(), updated_at: "2026-11-02T00:00:00".into() },
        ]
    }

    fn row(id: &str, scope: &str, kind: &str, created_by: &str, conf: f64, ts: &str,
           title: &str, content: &str) -> RuleRow {
        RuleRow { id: id.into(), scope: scope.into(), kind: kind.into(), title: title.into(),
            content: content.into(), confidence: conf, created_by: created_by.into(),
            updated_at: ts.into() }
    }

    // ── A1：预算解析三态 ──
    #[test]
    fn budget_parse_default_zero_and_invalid() {
        assert_eq!(rules_budget_from(None), 6000);
        assert_eq!(rules_budget_from(Some("0")), 0, "0=不限");
        assert_eq!(rules_budget_from(Some("3000")), 3000);
        assert_eq!(rules_budget_from(Some(" 2500 ")), 2500, "容首尾空白");
        assert_eq!(rules_budget_from(Some("abc")), 6000, "非法回落缺省");
        assert_eq!(rules_budget_from(Some("-5")), 6000, "负数非 usize，回落缺省");
    }

    // ── (a) 夹具 5 条、预算只容 2 条：整条保留 2、尾注 N=3、dropped id 齐全、≤ 预算 ──
    #[test]
    fn budget_select_keeps_two_with_footer_within_budget() {
        let rows = fixture_rows();
        // 预算值由渲染器实测导出（kept2+尾注3 的整块字符数；预算占位 999 与实值同为
        // 3 位数，尾注宽度一致）——免手工数字符的脆断言
        let budget = rules_block_markdown_budgeted(&rows[..2],
            &["d1".into(), "d2".into(), "d3".into()], 999).chars().count();
        let (kept, dropped) = rules_budget_select(&rows, budget);
        assert_eq!(kept.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["r_app", "r_imp1"], "整条保留优先级最高的 2 条");
        assert_eq!(dropped, vec!["r_imp2", "r_l09", "r_l06"], "dropped 3 个 id 按原序齐全");
        let block = rules_block_markdown_budgeted(&kept, &dropped, budget);
        assert!(block.chars().count() <= budget, "整块 {} ≤ 预算 {budget}", block.chars().count());
        assert!(block.contains(&format!("另有 3 条规则未注入（预算 {budget} 字符）")), "尾注 N=3: {block}");
        assert!(block.contains("- **安全红线**：禁止输出密钥原文\n"), "kept 行完整不截半条");
        assert!(block.contains(RULES_BLOCK_END), "END 标记保留且在尾注之后");
    }

    // ── (b) 预算 0 → 与旧路径逐字节相等 ──
    #[test]
    fn budget_zero_is_byte_identical_to_legacy_path() {
        let rows = fixture_rows();
        let old_stack: Vec<(String, String, String)> = rows.iter()
            .map(|r| (r.scope.clone(), r.title.clone(), r.content.clone())).collect();
        let old_md = rules_block_markdown(&old_stack);
        let (kept, dropped) = rules_budget_select(&rows, 0);
        assert_eq!(kept.len(), rows.len(), "全保");
        assert!(dropped.is_empty(), "预算 0 不裁");
        assert_eq!(rules_block_markdown_budgeted(&kept, &dropped, 0), old_md, "预算 0 逐字节等旧渲染");
    }

    // ── (c) 中英混排按字符计不按字节 ──
    #[test]
    fn budget_counts_chars_not_bytes() {
        let r = row("c1", "global", "manual", "app", 0.0, "2026-11-01", "混排",
            "中文abcEnglish词"); // 12 字符 / 21 字节
        let rows = vec![r.clone()];
        let exact = rules_block_markdown_budgeted(&rows, &[], 0).chars().count();
        assert!(exact < rules_block_markdown_budgeted(&rows, &[], 0).len(), "混排下字符数<字节数");
        let (kept, dropped) = rules_budget_select(&rows, exact);
        // 预算恰等于字符数时放得下——若度量按字节（21 字节 > 12 字符）必裁，
        // 本断言成立即证明取舍口径按字符
        assert_eq!(kept.len(), 1, "预算恰等于字符数时放得下");
        assert!(dropped.is_empty());
    }

    // ── (d) 保真优先序：人工最旧>批量导入；learned 按置信度；同 ts 按 id；global 先 owner ──
    #[test]
    fn priority_cmp_manual_import_learned_scope_order() {
        let mut rows = vec![
            row("g_l09", "global", "learned", "app", 0.9, "2026-11-01", "L09", "c"),
            row("g_imp_b", "global", "manual", "nmem-import", 0.0, "2026-10-11T11:51", "导B", "c"),
            row("o_l08", "owner", "learned", "app", 0.8, "2026-11-01", "OL", "c"),
            row("g_l06", "global", "learned", "app", 0.6, "2026-11-01", "L06", "c"),
            row("g_app", "global", "manual", "app", 0.0, "2026-09-12", "红线", "c"),
            row("g_imp_a", "global", "manual", "nmem-import", 0.0, "2026-10-11T11:51", "导A", "c"),
            row("o_app", "owner", "manual", "app", 0.0, "2026-10-01", "O", "c"),
        ];
        rows.sort_by(rules_priority_cmp);
        let ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, vec!["g_app", "g_imp_a", "g_imp_b", "g_l09", "g_l06", "o_app", "o_l08"],
            "global 层整体先于 owner；manual(app 最旧)在 nmem-import 前；同 ts 按 id 升序；learned 0.9>0.6");
    }

    // ── (e) 首条超大放不下时跳过继续，小规则仍放进，超大条进 dropped ──
    #[test]
    fn budget_select_skips_oversized_and_continues() {
        let big = row("big", "global", "manual", "app", 0.0, "2026-11-01", "超大",
            &"巨".repeat(400));
        let s1 = row("s1", "global", "manual", "nmem-import", 0.0, "2026-10-11", "小一", "小内容一");
        let s2 = row("s2", "global", "manual", "nmem-import", 0.0, "2026-10-11", "小二", "小内容二");
        let rows = vec![big, s1, s2];
        // 预算恰容「两条小规则 + 1 条尾注」的整块（试放期首条被裁后，后续试放按现渲染
        // 含尾注量字符——同生产口径）——大条单行就爆
        let budget = rules_block_markdown_budgeted(&rows[1..],
            &["x".to_string()], 999).chars().count();
        let (kept, dropped) = rules_budget_select(&rows, budget);
        assert_eq!(kept.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), vec!["s1", "s2"],
            "跳过超大条继续，小规则放进");
        assert_eq!(dropped, vec!["big"], "超大条进 dropped");
        let block = rules_block_markdown_budgeted(&kept, &dropped, budget);
        assert!(block.chars().count() <= budget);
        assert!(block.contains("- **小一**：小内容一\n") && block.contains("- **小二**：小内容二\n"));
        assert!(!block.contains("巨巨"), "超大条不得半条出现");
    }

    // ── (f) 尾注挤爆预算时从 kept 尾部自动回挪 ──
    #[test]
    fn budget_select_moves_tail_out_when_footer_overflows() {
        let rows = fixture_rows();
        // 预算=kept1+尾注4 的整块字符数+1：试放阶段会多留（试放不计尾注），终态须回挪
        let budget = rules_block_markdown_budgeted(&rows[..1],
            &["d1".into(), "d2".into(), "d3".into(), "d4".into()], 999).chars().count() + 1;
        let (kept, dropped) = rules_budget_select(&rows, budget);
        assert_eq!(kept.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), vec!["r_app"],
            "回挪后仅保优先级最高 1 条");
        assert_eq!(dropped, vec!["r_imp1", "r_imp2", "r_l09", "r_l06"], "回挪条按原序并入 dropped");
        let block = rules_block_markdown_budgeted(&kept, &dropped, budget);
        assert!(block.chars().count() <= budget, "回挪后整块 {} ≤ 预算 {budget}", block.chars().count());
        assert!(block.contains("另有 4 条规则未注入"));
    }

    // ── (g) 简报预览按行边界截 ──
    #[test]
    fn briefing_clip_within_max_passthrough() {
        let t = "短简报\n第二行";
        assert_eq!(briefing_preview_clip(t, 2000), t, "≤max 原样返回");
        assert_eq!(briefing_preview_clip(t, t.chars().count()), t, "恰等于 max 原样");
    }

    #[test]
    fn briefing_clip_cuts_at_line_boundary() {
        let text = format!("{}\n{}\n{}", "A".repeat(10), "B".repeat(10), "C".repeat(10));
        let out = briefing_preview_clip(&text, 25);
        assert_eq!(out, format!("{}\n{}\n…（简报预览已截断）", "A".repeat(10), "B".repeat(10)),
            "回退到最后一个换行，不留 C 的半行: {out:?}");
    }

    #[test]
    fn briefing_clip_hard_cut_without_newline_and_trims_blank_lines() {
        // 前 max 字符无换行 → 硬切后直接接说明行
        let out = briefing_preview_clip(&"字".repeat(100), 30);
        assert_eq!(out, format!("{}\n…（简报预览已截断）", "字".repeat(30)));
        // 截点落在连续空行上 → 尾部空行去掉
        let text = format!("{}\n\n\n{}", "A".repeat(5), "B".repeat(30));
        let out2 = briefing_preview_clip(&text, 20);
        assert_eq!(out2, format!("{}\n…（简报预览已截断）", "A".repeat(5)),
            "尾部空行清除: {out2:?}");
    }

    // ── (j) rules_stack_multi 输出含 created_by ──
    #[test]
    fn rules_stack_multi_carries_created_by() {
        let conn = Connection::open_in_memory().unwrap();
        guidance_ensure(&conn);
        conn.execute(
            "INSERT INTO guidance_rules(id,scope,space_id,kind,title,content,status,confidence,evidence,created_by,created_at,updated_at)
             VALUES('g1','global','','manual','红线','内容','active',0,'[]','app','2026-09-12','2026-09-12')", []).unwrap();
        conn.execute(
            "INSERT INTO guidance_rules(id,scope,space_id,kind,title,content,status,confidence,evidence,created_by,created_at,updated_at)
             VALUES('g2','global','','manual','导入','内容','active',0,'[]','nmem-import','2026-10-11','2026-10-11')", []).unwrap();
        let stack = rules_stack_multi(&conn, &["default".to_string()]);
        assert_eq!(stack.len(), 2);
        assert_eq!(stack[0]["created_by"], "app");
        assert_eq!(stack[1]["created_by"], "nmem-import");
        // 纯增键：既有字段原样在
        for k in ["id", "scope", "space_id", "kind", "title", "content", "confidence", "evidence", "updated_at"] {
            assert!(stack[0].get(k).is_some(), "既有键 {k} 不得丢");
        }
    }

    // ── rules_budget_info：bootstrap rules-list/rules-render 元信息 ──
    #[test]
    fn budget_info_shape_and_selection() {
        let stack: Vec<serde_json::Value> = fixture_rows().iter().map(|r| serde_json::json!({
            "id": r.id, "scope": r.scope, "space_id": "", "kind": r.kind, "title": r.title,
            "content": r.content, "confidence": r.confidence, "evidence": [],
            "updated_at": r.updated_at, "created_by": r.created_by})).collect();
        let budget = rules_budget_from(Some("600"));
        let info = rules_budget_info(&stack, budget);
        assert_eq!(info["limit"], 600);
        assert!(info["kept_chars"].is_number() && info["kept_chars"].as_u64().unwrap() <= 600);
        assert!(info["dropped_ids"].as_array().unwrap().iter()
            .all(|v| v.is_string()), "dropped_ids 为字符串数组");
        // 预算 0：不裁且 kept_chars 等全量整块字符数（budget=0 不排序，保栈原序）
        let info0 = rules_budget_info(&stack, 0);
        assert!(info0["dropped_ids"].as_array().unwrap().is_empty());
        let rows0: Vec<RuleRow> = stack.iter().map(rule_row_from_json).collect();
        assert_eq!(info0["kept_chars"].as_u64().unwrap() as usize,
            rules_block_markdown_budgeted(&rows0, &[], 0).chars().count(),
            "预算 0 的 kept_chars=全量整块字符数");
    }

    // ── (i) 同步落盘：外区块保持一致、SHUTONG 区块替换、二次同步不写 ──
    struct U1Env {
        _g: std::sync::MutexGuard<'static, ()>,
        home: std::path::PathBuf,
    }
    fn u1_pin(tag: &str) -> U1Env {
        // G6 纪律同 alias.rs rules_pin：全程持锁 + 钉 ST_HOME + 钉日志路径
        let g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = std::env::temp_dir().join(format!("st_u1_sync_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("ST_HOME", home.to_str().unwrap());
        crate::log::log_path_override_set(
            Some(home.join("logs/kernel.log").to_str().unwrap().to_string()));
        U1Env { _g: g, home }
    }
    impl Drop for U1Env {
        fn drop(&mut self) {
            // 粘性口径（RulesEnv 先例）：Drop 只清临时目录不摘 ST_HOME——摘 env 开
            // 「未钉窗口」，并行无锁测试经 log_event→data_root 撞 G6 守卫 panic
            let _ = std::fs::remove_dir_all(&self.home);
        }
    }

    fn host_with_old_block() -> String {
        format!(
            "<!-- external:begin -->\n外部前置区块内容 A\n<!-- external:end -->\n\n\
             旧的宿主正文行\n\
             <!-- SHUTONG:RULES:START -->\n## Shutong 规则栈（自动同步，勿手改本区块）\n\n\
             ### global 层\n- **旧规则**：旧内容\n\
             <!-- SHUTONG:RULES:END -->\n\n\
             <!-- external:begin -->\n外部后置区块内容 B\n<!-- external:end -->\n")
    }

    fn insert_fixture(conn: &Connection) {
        for r in fixture_rows() {
            conn.execute(
                "INSERT INTO guidance_rules(id,scope,space_id,kind,title,content,status,confidence,evidence,created_by,created_at,updated_at)
                 VALUES(?1,?2,'',?3,?4,?5,'active',0,'[]',?6,?7,?7)",
                rusqlite::params![r.id, r.scope, r.kind, r.title, r.content, r.created_by, r.updated_at]).unwrap();
        }
    }

    #[test]
    fn sync_replaces_block_keeps_outer_blocks_and_is_idempotent() {
        let _e = u1_pin("sync_main");
        let conn = mem_db(); guidance_ensure(&conn);
        insert_fixture(&conn);
        let host = _e.home.join("AGENTS.md");
        std::fs::write(&host, host_with_old_block()).unwrap();

        let reports = rules_sync_hosts_to(std::slice::from_ref(&host), 0);
        assert_eq!(reports.len(), 1);
        assert!(reports[0].changed, "首次同步应写入");
        let after = std::fs::read_to_string(&host).unwrap();
        // 外区块前后保持一致
        assert!(after.starts_with("<!-- external:begin -->\n外部前置区块内容 A\n<!-- external:end -->"),
            "前置外区块逐字节不变: {after:?}");
        assert!(after.ends_with("<!-- external:begin -->\n外部后置区块内容 B\n<!-- external:end -->\n"),
            "后置外区块逐字节不变: {after:?}");
        // SHUTONG 区块已替换（旧内容没了、新内容完整行内）
        assert!(!after.contains("旧规则"));
        assert!(after.contains("- **安全红线**：禁止输出密钥原文\n"));
        assert!(after.contains("- **学习规则高**：高置信学习结论\n"));
        assert_eq!(reports[0].before_chars, host_with_old_block().chars().count());
        assert_eq!(reports[0].after_chars, after.chars().count());
        // 二次同步：内容不变不写（changed=false）
        let reports2 = rules_sync_hosts_to(std::slice::from_ref(&host), 0);
        assert_eq!(std::fs::read_to_string(&host).unwrap(), after, "二次同步内容逐字节不变");
        assert!(!reports2[0].changed, "内容不变不写");
        assert!(reports2[0].dropped_ids.is_empty(), "预算 0 无裁剪");
    }

    #[test]
    fn sync_no_block_with_empty_stack_does_not_append() {
        let _e = u1_pin("sync_empty");
        let conn = mem_db(); guidance_ensure(&conn); // 不插规则 → 空栈
        let host = _e.home.join("AGENTS.md");
        let only_outer = "<!-- external:begin -->\n仅外区块宿主\n<!-- external:end -->\n".to_string();
        std::fs::write(&host, &only_outer).unwrap();
        let reports = rules_sync_hosts_to(std::slice::from_ref(&host), 0);
        assert_eq!(std::fs::read_to_string(&host).unwrap(), only_outer, "无区块+空栈不追加（现行为）");
        assert_eq!(reports.len(), 1);
        assert!(!reports[0].changed);
    }

    /// 预算 0 vs 3000 对照（报告取数用，--nocapture 可见打印）
    #[test]
    fn sync_budget_zero_vs_3000_fixture_chars() {
        let _e = u1_pin("sync_budget");
        let conn = mem_db(); guidance_ensure(&conn);
        // 5 条长内容规则（模拟生产批量导入形态），全量块 > 3000 字符
        let long: Vec<RuleRow> = (0..5).map(|i| row(&format!("L{i}"), "global", "manual",
            "nmem-import", 0.0, "2026-10-11T11:51:00", &format!("批量规则{i}"),
            &format!("内容{}", "甲乙丙丁戊己庚辛".repeat(80)))).collect();
        for r in &long {
            conn.execute(
                "INSERT INTO guidance_rules(id,scope,space_id,kind,title,content,status,confidence,evidence,created_by,created_at,updated_at)
                 VALUES(?1,?2,'',?3,?4,?5,'active',0,'[]',?6,?7,?7)",
                rusqlite::params![r.id, r.scope, r.kind, r.title, r.content, r.created_by, r.updated_at]).unwrap();
        }
        let h0 = _e.home.join("AGENTS_budget0.md");
        let h3 = _e.home.join("AGENTS_budget3000.md");
        std::fs::write(&h0, host_with_old_block()).unwrap();
        std::fs::write(&h3, host_with_old_block()).unwrap();
        let r0 = &rules_sync_hosts_to(std::slice::from_ref(&h0), 0)[0];
        let r3 = &rules_sync_hosts_to(std::slice::from_ref(&h3), 3000)[0];
        let b0 = std::fs::read_to_string(&h0).unwrap();
        let b3 = std::fs::read_to_string(&h3).unwrap();
        let block0 = b0.split_once(RULES_BLOCK_BEGIN).map(|(_, t)| t).unwrap_or("");
        let block3 = b3.split_once(RULES_BLOCK_BEGIN).map(|(_, t)| t).unwrap_or("");
        eprintln!("[U1 报告取数] 预算 0：宿主 {} 字符，区块 {} 字符，dropped={:?}",
            r0.after_chars, block0.chars().count(), r0.dropped_ids);
        eprintln!("[U1 报告取数] 预算 3000：宿主 {} 字符，区块 {} 字符，dropped={} ids={:?}",
            r3.after_chars, block3.chars().count(), r3.dropped_ids.len(), r3.dropped_ids);
        assert!(r3.dropped_ids.len() >= 1, "预算 3000 必须裁掉至少一条（夹具全量约 4000+ 字符）");
        assert!(r3.after_chars < r0.after_chars, "预算态宿主更短");
        assert!(b3.contains("另有"), "预算态带尾注");
        assert!(!b0.contains("另有"), "预算 0 无尾注");
    }

    // ── ：ST_RULES_HOSTS 追加落点 + rules-sync 点名落点 ──
    //
    // 红线：本组测试会走读环境变量的同步入口 rules_sync_hosts——内置第二落点是
    // $HOME/.openclaw/workspace/AGENTS.md，而 u1_pin 只钉 ST_HOME 不钉 HOME。故必须把
    // HOME 一并钉到临时假壳（auth.rs HomePin 同款守卫，Drop 还原），否则夹具规则会被
    // 写进真实机器人宿主文件。
    struct U1bEnv(String);
    impl U1bEnv {
        fn pin(home: &std::path::Path, extra: &std::path::Path) -> Self {
            let old_home = std::env::var("HOME").unwrap_or_default();
            std::env::set_var("HOME", home.to_str().unwrap_or("/nonexistent"));
            std::env::set_var("ST_RULES_HOSTS", extra.to_str().unwrap_or("/nonexistent"));
            U1bEnv(old_home)
        }
    }
    impl Drop for U1bEnv {
        fn drop(&mut self) {
            std::env::remove_var("ST_RULES_HOSTS");
            std::env::set_var("HOME", &self.0);
        }
    }

    /// 纯函数：ST_RULES_HOSTS 解析——不设/空串无额外落点；逗号分隔、逐段去空白、空段丢弃、保序
    #[test]
    fn extra_hosts_env_parsing() {
        assert!(rules_extra_hosts_from(None).is_empty(), "不设 = 无额外落点");
        assert!(rules_extra_hosts_from(Some("")).is_empty());
        assert!(rules_extra_hosts_from(Some("  , ,")).is_empty(), "只有空段 = 无额外落点");
        let v = rules_extra_hosts_from(Some(" /a/AGENTS.md , ,/b/AGENTS.md\t"));
        assert_eq!(v, vec![std::path::PathBuf::from("/a/AGENTS.md"),
            std::path::PathBuf::from("/b/AGENTS.md")], "去首尾空白、空段丢弃、保序");
    }

    /// 点名落点：只写点名的那个，未点名的落点保持一致（运维定点写一个宿主）
    #[test]
    fn selected_sync_touches_only_named_host() {
        let _e = u1_pin("u1b_only");
        let conn = mem_db(); guidance_ensure(&conn);
        insert_fixture(&conn);
        let named = _e.home.join("named.md");
        let other = _e.home.join("other.md");
        std::fs::write(&named, host_with_old_block()).unwrap();
        std::fs::write(&other, host_with_old_block()).unwrap();
        let reports = rules_sync_selected(std::slice::from_ref(&named));
        assert_eq!(reports.len(), 1, "定点同步只回报点名的落点");
        assert_eq!(reports[0].path, named);
        assert!(reports[0].changed, "点名落点首次同步应写入");
        assert!(std::fs::read_to_string(&named).unwrap().contains("- **安全红线**：禁止输出密钥原文\n"));
        assert_eq!(std::fs::read_to_string(&other).unwrap(), host_with_old_block(),
            "未点名的落点逐字节不变");
    }

    /// 全部落点 = 内置（存在的）+ ST_RULES_HOSTS 追加；不存在的内置落点跳过。
    /// ST_HOME 再钉深两级，使内置第一落点 {ST_HOME}/../../AGENTS.md 也落在临时目录内
    ///（可断言，且全程不触及任何真实文件）。
    #[test]
    fn all_hosts_sync_covers_builtin_and_extra() {
        let _e = u1_pin("u1b_all");
        let deep = _e.home.join("a").join("b");
        std::fs::create_dir_all(&deep).unwrap();
        std::env::set_var("ST_HOME", deep.to_str().unwrap());
        let extra = _e.home.join("project").join("AGENTS.md");
        std::fs::create_dir_all(extra.parent().unwrap()).unwrap();
        std::fs::write(&extra, host_with_old_block()).unwrap();
        // HOME 钉到空假壳：内置第二落点 $HOME/.openclaw/workspace/AGENTS.md 不存在 → 跳过
        let fake_home = _e.home.join("fakehome");
        std::fs::create_dir_all(&fake_home).unwrap();
        let _u1b = U1bEnv::pin(&fake_home, &extra);
        let conn = mem_db(); guidance_ensure(&conn);
        insert_fixture(&conn);
        let builtin = _e.home.join("AGENTS.md");
        std::fs::write(&builtin, host_with_old_block()).unwrap();

        let reports = rules_sync_selected(&[]);
        // 路径比规范化后的：内置第一落点经 repo_root 的 canonicalize 带 /private 前缀
        //（macOS 临时目录 /var → /private/var），与本测试拼的字面路径同文件不同串
        let canon = |p: &std::path::Path| std::fs::canonicalize(p).unwrap();
        assert_eq!(reports.iter().map(|r| canon(&r.path)).collect::<Vec<_>>(),
            vec![canon(&builtin), canon(&extra)],
            "落点序 = 内置在前、追加在后；不存在的内置第二落点不回报");
        for p in [&builtin, &extra] {
            let t = std::fs::read_to_string(p).unwrap();
            assert!(t.contains("- **安全红线**：禁止输出密钥原文\n"), "{p:?} 应被写入: {t:?}");
            assert!(t.starts_with("<!-- external:begin -->\n外部前置区块内容 A\n<!-- external:end -->"),
                "外区块逐字节不变: {t:?}");
        }
    }
}

// ═══ 规则按项目路由——路由表/解析/管理 单测 ═══
#[cfg(test)]
pub(crate) mod route_tests {
    use super::*;

    /// 内存双表夹具：spaces（两个空间）+ guidance_rules（路由 CRUD 只查 spaces 存在性）
    fn route_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE spaces(id TEXT PRIMARY KEY, name TEXT DEFAULT '',
               sharing TEXT DEFAULT 'strict', archived INTEGER DEFAULT 0);
             INSERT INTO spaces(id,name) VALUES('sp_ws','工作空间'),('sp_rb','机器人');").unwrap();
        conn
    }

    // ── ：route_match 纯函数（D2 解析规则）──
    #[test]
    fn route_match_exact_subdir_boundary_and_longest() {
        let routes = vec![
            ("/a".to_string(), "sp_a".to_string()),
            ("/a/b".to_string(), "sp_ab".to_string()),
            ("/c/d".to_string(), "sp_cd".to_string()),
        ];
        assert_eq!(route_match("/a", &routes).as_deref(), Some("sp_a"), "精确相等命中");
        assert_eq!(route_match("/a/sub", &routes).as_deref(), Some("sp_a"), "子目录命中");
        assert_eq!(route_match("/a/b/c", &routes).as_deref(), Some("sp_ab"),
            "多条命中取 prefix 最长者（/a 与 /a/b 都登记时 /a/b/c 取 /a/b）");
        // 分量边界：/a/b 不命中 /a/bc（bc 落回更短的 /a 前缀内）
        assert_eq!(route_match("/a/bc", &routes).as_deref(), Some("sp_a"),
            "前缀 /a/b 不得命中 /a/bc——必须落在路径分量边界");
        assert_eq!(route_match("/x/y", &routes), None, "无命中 → None");
        // 尾斜杠与首尾空白归一（去首尾空白、去尾 /）
        assert_eq!(route_match(" /a/b/ ", &routes).as_deref(), Some("sp_ab"), "空白+尾斜杠归一");
        assert_eq!(route_match("/c/d/", &routes).as_deref(), Some("sp_cd"));
        // 处理后为空 → None；空表 → None
        assert_eq!(route_match("   ", &routes), None, "空白 cwd 处理后为空 → None");
        assert_eq!(route_match("", &routes), None);
        assert_eq!(route_match("/", &routes), None, "仅斜杠处理后为空 → None");
        assert_eq!(route_match("/a", &[]), None, "空表 → None");
        // 大小写敏感（不做文件系统大小写折叠）
        let upper = vec![("/Work".to_string(), "sp_w".to_string())];
        assert_eq!(route_match("/work", &upper), None, "大小写不折叠");
        assert_eq!(route_match("/work/x", &upper), None, "子目录同样大小写敏感");
        assert_eq!(route_match("/Work/x", &upper).as_deref(), Some("sp_w"));
    }

    // ── ：routes_ensure 幂等建表 + route_space_for（空间已删的路由失效）──
    #[test]
    fn routes_ensure_idempotent_and_deleted_space_invalidates_route() {
        let conn = route_conn();
        routes_ensure(&conn);
        routes_ensure(&conn);
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='guidance_rule_routes'",
            [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "建表幂等（重复 ensure 不报错不重建）");
        conn.execute(
            "INSERT INTO guidance_rule_routes(prefix,space_id,created_at) VALUES('/ws','sp_ws','t')",
            []).unwrap();
        assert_eq!(route_space_for(&conn, "/ws/proj").as_deref(), Some("sp_ws"), "入口读表命中");
        assert_eq!(route_space_for(&conn, "/ws").as_deref(), Some("sp_ws"));
        // 空间被删后路由失效（JOIN spaces——路由视为不存在）
        conn.execute("DELETE FROM spaces WHERE id='sp_ws'", []).unwrap();
        assert_eq!(route_space_for(&conn, "/ws/proj"), None, "空间已删的路由视为不存在");
        assert_eq!(route_space_for(&conn, "/ws"), None);
    }

    // ── ：rules-route 管理（list/add/rm）──
    #[test]
    fn routes_list_add_overwrite_and_rm() {
        let conn = route_conn();
        assert!(routes_list_on(&conn).is_empty(), "空表 → []");
        // 相对路径拒绝、不存在的空间拒绝、空前缀拒绝——且表未变
        assert!(routes_add_on(&conn, "rel/path", "sp_ws").is_err(), "相对路径拒绝");
        assert!(routes_add_on(&conn, "/ws", "sp_ghost").is_err(), "空间不存在拒绝");
        assert!(routes_add_on(&conn, "", "sp_ws").is_err(), "空前缀拒绝");
        assert!(routes_list_on(&conn).is_empty(), "报错后表未变");
        // 正常 add（尾斜杠归一入库）
        let v = routes_add_on(&conn, "/ws/", "sp_ws").unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["prefix"], "/ws", "尾斜杠去后再落库");
        assert_eq!(v["space_id"], "sp_ws");
        let list = routes_list_on(&conn);
        assert_eq!(list.len(), 1, "add 后 list 出 1 条");
        assert_eq!(list[0]["prefix"], "/ws");
        assert_eq!(list[0]["space_id"], "sp_ws");
        assert_eq!(list[0]["space_name"], "工作空间", "space_name 取自 spaces.name");
        assert!(list[0]["created_at"].is_string(), "created_at 回显");
        // 同前缀重复 add = 覆盖
        routes_add_on(&conn, "/ws", "sp_rb").unwrap();
        let list = routes_list_on(&conn);
        assert_eq!(list.len(), 1, "同前缀覆盖不新增行");
        assert_eq!(list[0]["space_id"], "sp_rb");
        // rm 不存在的前缀 → removed:0；rm 存在 → removed:1 且清单空
        assert_eq!(routes_rm_on(&conn, "/nope").unwrap()["removed"], 0);
        assert_eq!(routes_rm_on(&conn, "/ws").unwrap()["removed"], 1);
        assert!(routes_list_on(&conn).is_empty());
    }

    /// 审计行（与 rules_act_on 同表同写法）——user='cli'、action=rules_route.add/rm、
    /// target_id=前缀、details 带 space_id
    #[test]
    fn routes_audit_lines_record_add_and_rm() {
        let conn = route_conn();
        routes_add_on(&conn, "/ws", "sp_ws").unwrap();
        routes_rm_on(&conn, "/ws").unwrap();
        let rows: Vec<(String, String, String, String)> = conn.prepare(
            "SELECT user, action, target_id, details FROM audit_log ORDER BY rowid")
            .unwrap().query_map([], |r|
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap().filter_map(row_ok).collect();
        assert!(rows.iter().any(|(u, a, t, d)| u == "cli" && a == "rules_route.add"
            && t == "/ws" && d.contains("sp_ws")),
            "add 审计行（user/action/target_id/details 带 space_id）: {rows:?}");
        assert!(rows.iter().any(|(u, a, t, _)| u == "cli" && a == "rules_route.rm" && t == "/ws"),
            "rm 审计行同写法: {rows:?}");
    }
}

// ═══ ：上下文包 cwd——context_bundle_api 追加路由空间（D3） ═══
// 安全红线：cwd 只作前缀匹配查询输入，不落库、不写日志、不进审计行；身份 key 不得
// 借 cwd 探测到未授权空间——命中未授权空间静默丢弃（不报错、不回显）。
#[cfg(test)]
pub(crate) mod route_bundle_tests {
    use super::*;
    use crate::api_rules::context_bundle_api;

    struct RFx { _g: std::sync::MutexGuard<'static, ()>, dir: std::path::PathBuf }
    impl Drop for RFx {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dir); } // 粘性口径：不摘 ST_HOME
    }
    fn fx(tag: &str) -> RFx {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_route_b_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        // kernel.db：身份分支简报预览要开（缺表降级为 0 不阻塞；建最小骨架防噪声）
        let k = Connection::open(dir.join("kernel.db")).unwrap();
        k.execute_batch(
            "CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, section TEXT, text TEXT,
               type TEXT DEFAULT '', date TEXT DEFAULT '', space_id TEXT NOT NULL DEFAULT 'default');
             CREATE TABLE entities(name TEXT PRIMARY KEY, count INTEGER DEFAULT 0,
               space_id TEXT NOT NULL DEFAULT 'default');
             CREATE TABLE cooccur(a TEXT, b TEXT, n INTEGER DEFAULT 2,
               space_id TEXT NOT NULL DEFAULT 'default');
             CREATE TABLE kg_relations(a TEXT, b TEXT, type TEXT, source TEXT DEFAULT '',
               weight REAL DEFAULT 0.5, invalid_at TEXT NOT NULL DEFAULT '');").unwrap();
        drop(k);
        let m = Connection::open(dir.join("memory.db")).unwrap();
        m.execute_batch(
            "CREATE TABLE spaces(id TEXT PRIMARY KEY, name TEXT DEFAULT '',
               sharing TEXT DEFAULT 'strict', archived INTEGER DEFAULT 0);
             CREATE TABLE guidance_rules(id TEXT PRIMARY KEY, scope TEXT NOT NULL,
               space_id TEXT NOT NULL DEFAULT '', kind TEXT NOT NULL DEFAULT 'manual',
               title TEXT NOT NULL DEFAULT '', content TEXT NOT NULL,
               status TEXT NOT NULL DEFAULT 'candidate', confidence REAL NOT NULL DEFAULT 0,
               evidence TEXT NOT NULL DEFAULT '[]', created_by TEXT NOT NULL DEFAULT '',
               created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
             CREATE TABLE insights(id INTEGER PRIMARY KEY, content TEXT, created_at TEXT);
             INSERT INTO spaces(id,name) VALUES('alpha','甲空间'),('beta','乙空间'),('ws','工作空间');
             INSERT INTO guidance_rules(id,scope,space_id,kind,title,content,status,created_by,created_at,updated_at) VALUES
               ('r_alpha','space','alpha','manual','alpha 规则','ALPHA-SPACE-RULE','active','app','2026-10-03','2026-10-03'),
               ('r_beta','space','beta','manual','beta 规则','BETA-SPACE-RULE','active','app','2026-10-04','2026-10-04'),
               ('r_ws','space','ws','manual','ws 规则','WS-SPACE-RULE','active','app','2026-10-05','2026-10-05');").unwrap();
        routes_ensure(&m);
        m.execute("INSERT INTO guidance_rule_routes(prefix,space_id,created_at) VALUES('/ws','ws','t')", []).unwrap();
        drop(m);
        // 双身份：ed 单空间（alpha）、edb 双空间（alpha+ws）
        std::fs::write(dir.join("remote_access.json"),
            r#"{"enabled":true,"users":{
                 "ed":{"key":"k_ed","role":"editor","spaces":["alpha"],"enabled":true},
                 "edb":{"key":"k_edb","role":"editor","spaces":["alpha","ws"],"enabled":true}}}"#
        ).unwrap();
        RFx { _g: lock, dir }
    }

    fn key_h(k: &str) -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", axum::http::HeaderValue::from_str(k).unwrap());
        h
    }
    async fn bundle(h: axum::http::HeaderMap, q: &[(&str, &str)]) -> serde_json::Value {
        let map: std::collections::HashMap<String, String> = q.iter()
            .map(|(k, v)| (k.to_string(), v.to_string())).collect();
        context_bundle_api(h, axum::http::Uri::default(), axum::extract::Query(map)).await.0
    }
    /// 比对面剔除 generated_at（时间戳两调用间可能跨秒——规范允许「剔除该键」口径）
    fn strip_gen(v: &mut serde_json::Value) {
        if let Some(o) = v.as_object_mut() { o.remove("generated_at"); }
    }
    fn space_ids(v: &serde_json::Value) -> Vec<String> {
        v["spaces"].as_array().into_iter().flatten()
            .filter_map(|s| s["id"].as_str()).map(String::from).collect()
    }
    fn rule_ids(v: &serde_json::Value) -> Vec<String> {
        v["rules"].as_array().into_iter().flatten()
            .filter_map(|r| r["id"].as_str()).map(String::from).collect()
    }

    /// 锚（root）：不带 cwd 的请求键集与内容与现状相同（单空间：无 spaces 键）
    #[tokio::test]
    async fn route_w2_root_no_cwd_keyset_unchanged_anchor() {
        let _fx = fx("w2root");
        let v = bundle(axum::http::HeaderMap::new(), &[("space", "alpha")]).await;
        let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(|s| s.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(keys, vec!["agent", "briefing_preview", "generated_at", "owner", "rules", "space"],
            "root 单空间键集现状锚（无 spaces/rules_note 等新增键）: {keys:?}");
        // ROUTE 评审低（可选加固）：值维度一并钉死——规则 id 序列与首空间字段（改动前即可
        // 从夹具推出的字面量：space=alpha 单空间 → 只有 alpha 的 space 层规则、无 spaces 键）
        assert_eq!(rule_ids(&v), vec!["r_alpha"], "root 单空间规则 id 序列现状锚");
        assert_eq!(space_ids(&v), Vec::<String>::new(), "单空间无 spaces 键");
        assert_eq!(v["space"]["id"], "alpha");
        assert_eq!(v["space"]["name"], "甲空间");
        // 身份路径锚
        let v2 = bundle(key_h("k_ed"), &[]).await;
        let mut keys2: Vec<&str> = v2.as_object().unwrap().keys().map(|s| s.as_str()).collect();
        keys2.sort_unstable();
        assert_eq!(keys2, vec!["agent", "briefing_notes", "briefing_preview",
            "generated_at", "owner", "rules", "rules_note", "space"],
            "身份单空间键集现状锚: {keys2:?}");
    }

    /// T2 root 命中：spaces 末尾多出路由空间、rules 含其 space 层规则、space（首空间）字段不变
    #[tokio::test]
    async fn route_root_cwd_hit_appends_route_space() {
        let _fx = fx("roothit");
        // 无 space 参数 → 缺省 [default]；cwd=/ws/x 命中 ws → 追加在末尾
        let v = bundle(axum::http::HeaderMap::new(), &[("cwd", "/ws/x")]).await;
        assert!(v["error"].is_null(), "root 命中正常回包: {v}");
        assert_eq!(v["space"]["id"], serde_json::json!("default"), "space 锚字段=首空间不变: {v}");
        assert_eq!(space_ids(&v), vec!["default".to_string(), "ws".to_string()],
            "路由空间追加在 spaces 末尾: {v}");
        assert!(rule_ids(&v).contains(&"r_ws".to_string()), "rules 含路由空间 space 层规则: {v:?}");
        assert!(!rule_ids(&v).contains(&"r_alpha".to_string()), "未路由空间规则不连带");
    }

    /// T2 已显式请求过该空间 → 不重复追加
    #[tokio::test]
    async fn route_explicit_space_no_duplicate_append() {
        let _fx = fx("nodup");
        let v = bundle(axum::http::HeaderMap::new(), &[("space", "default,ws"), ("cwd", "/ws/x")]).await;
        assert_eq!(space_ids(&v), vec!["default".to_string(), "ws".to_string()],
            "显式请求过 ws → cwd 不重复追加: {v}");
        // 显式只请求 ws：单空间形态（≤1 无 spaces 键），命中同空间不重复、键集零变化
        let v2 = bundle(axum::http::HeaderMap::new(), &[("space", "ws"), ("cwd", "/ws/x")]).await;
        assert!(v2.as_object().unwrap().keys().all(|k| k != "spaces"),
            "显式单空间命中同空间不重复（单空间无 spaces 键的现状形态）: {v2}");
        assert_eq!(v2["space"]["id"], serde_json::json!("ws"));
    }

    /// T2 身份：命中授权空间 → 追加（显式 space 收窄后 cwd 补齐另一授权空间）；
    /// 命中未授权空间 → 不追加、HTTP 200、无 error 键、回包与不带 cwd 完全一样
    #[tokio::test]
    async fn route_identity_authorized_appends_unauthorized_silent() {
        let _fx = fx("ident");
        // 双空间身份显式收窄到 alpha：cwd 命中 ws（授权集内）→ 追加
        let v = bundle(key_h("k_edb"), &[("space", "alpha"), ("cwd", "/ws/x")]).await;
        assert!(v["error"].is_null(), "授权命中正常回包: {v}");
        assert_eq!(space_ids(&v), vec!["alpha".to_string(), "ws".to_string()],
            "授权空间经 cwd 追加: {v}");
        assert!(rule_ids(&v).contains(&"r_ws".to_string()), "路由空间规则进栈: {v:?}");
        // 单空间身份（alpha）命中未授权 ws：静默丢弃——不追加、不报错、与不带 cwd 相同
        let base = bundle(key_h("k_ed"), &[]).await;
        let hit = bundle(key_h("k_ed"), &[("cwd", "/ws/x")]).await;
        assert!(!hit.as_object().unwrap().contains_key("error"),
            "命中未授权空间不报错: {hit}");
        let mut base2 = base.clone(); let mut hit2 = hit.clone();
        strip_gen(&mut base2); strip_gen(&mut hit2);
        assert_eq!(hit2, base2, "未授权命中回包与不带 cwd 逐字节相同（剔除 generated_at）");
        assert!(space_ids(&hit).is_empty(), "spaces 键不出现（单空间现状形态）: {hit}");
    }

    /// T2 scope_spaces 自限路径同判：授权集不含路由空间 → 丢弃；含 → 追加
    #[tokio::test]
    async fn route_scope_spaces_selflimit_same_rule() {
        let _fx = fx("selflimit");
        let no = bundle(axum::http::HeaderMap::new(),
            &[("scope_spaces", "alpha"), ("cwd", "/ws/x")]).await;
        assert!(no.as_object().unwrap().keys().all(|k| k != "spaces"),
            "自限授权集不含路由空间 → 静默丢弃（spaces 键不出现）: {no}");
        let yes = bundle(axum::http::HeaderMap::new(),
            &[("scope_spaces", "alpha,ws"), ("cwd", "/ws/x")]).await;
        assert_eq!(space_ids(&yes), vec!["default".to_string(), "ws".to_string()],
            "自限授权集含路由空间 → 追加: {yes}");
    }

    /// /：cwd 为空串 / 无命中 → 与不带完全一样（root 与身份双路径，剔除 generated_at）
    #[tokio::test]
    async fn route_cwd_empty_or_miss_equals_no_cwd() {
        let _fx = fx("miss");
        for who in [0usize, 1] {
            let (h, extra) = if who == 0 {
                (axum::http::HeaderMap::new(), Vec::new())
            } else {
                (key_h("k_ed"), vec![("scope_spaces", "alpha")])
            };
            let mut base_q: Vec<(&str, &str)> = extra.clone();
            let base = bundle(h.clone(), &base_q).await;
            base_q.push(("cwd", ""));
            let empty = bundle(h.clone(), &base_q).await;
            base_q.pop();
            base_q.push(("cwd", "/nomatch/x"));
            let miss = bundle(h.clone(), &base_q).await;
            let (mut b, mut e, mut m) = (base.clone(), empty.clone(), miss.clone());
            strip_gen(&mut b); strip_gen(&mut e); strip_gen(&mut m);
            assert_eq!(e, b, "空串 cwd 与不带相同（who={who}）");
            assert_eq!(m, b, "无命中 cwd 与不带相同（who={who}）");
        }
    }

    /// 锚本体：路由表为空时，带 cwd 的请求与不带的完全一样（剔除 generated_at）
    #[tokio::test]
    async fn route_w5_empty_table_cwd_equals_no_cwd() {
        let _fx = fx("w5empty");
        // 清空路由表（夹具持有 ST_HOME 锁，串行安全）
        let m = mem_db(); routes_ensure(&m);
        m.execute("DELETE FROM guidance_rule_routes", []).unwrap();
        for (h, extra) in [(axum::http::HeaderMap::new(), vec![]),
                           (key_h("k_ed"), vec![("scope_spaces", "alpha")])] {
            // ROUTE 带 cwd 的请求须带上与基准相同的其余参数——否则两请求的差异
            // 不止 cwd 一项，未来身份分支若开始消费 scope_spaces，本测试会假绿
            let base = bundle(h.clone(), &extra).await;
            let mut q = extra.clone();
            q.push(("cwd", "/ws/x"));
            let hit = bundle(h, &q).await;
            let (mut b, mut hi) = (base, hit);
            strip_gen(&mut b); strip_gen(&mut hi);
            assert_eq!(hi, b, "路由表为空：带 cwd 与不带完全一样");
        }
    }
}

// ═══ /：落点 =空间 绑定——解析/同路径覆盖/绑定渲染 单测 ═══
// 红线：本组测试触达 rules_sync_hosts 家族（内置第二落点在 $HOME/.openclaw/workspace/
// AGENTS.md）——照 u1_rules_budget_tests 的 U1bEnv 夹具同时钉 HOME 与 ST_HOME，否则夹具
// 规则会写进真实机器人宿主文件。
#[cfg(test)]
pub(crate) mod route_sync_tests {
    use super::*;

    /// u1_pin 同款：全程持 ST_HOME_TEST_LOCK + 钉 ST_HOME + 钉日志路径
    struct Pin {
        _g: std::sync::MutexGuard<'static, ()>,
        home: std::path::PathBuf,
    }
    fn pin(tag: &str) -> Pin {
        let g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = std::env::temp_dir().join(format!("st_route_s_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("ST_HOME", home.to_str().unwrap());
        crate::log::log_path_override_set(
            Some(home.join("logs/kernel.log").to_str().unwrap().to_string()));
        Pin { _g: g, home }
    }
    impl Drop for Pin {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.home); } // 粘性口径不摘 env
    }
    /// U1bEnv 同款：钉 HOME + ST_RULES_HOSTS（Drop 还原 HOME、摘 ST_RULES_HOSTS）
    struct HomeEnv(String);
    impl HomeEnv {
        fn pin(home: &std::path::Path, extra: Option<&str>) -> Self {
            let old_home = std::env::var("HOME").unwrap_or_default();
            std::env::set_var("HOME", home.to_str().unwrap_or("/nonexistent"));
            match extra {
                Some(s) => std::env::set_var("ST_RULES_HOSTS", s),
                None => std::env::remove_var("ST_RULES_HOSTS"),
            }
            HomeEnv(old_home)
        }
    }
    impl Drop for HomeEnv {
        fn drop(&mut self) {
            std::env::remove_var("ST_RULES_HOSTS");
            std::env::set_var("HOME", &self.0);
        }
    }

    fn host_with_old_block() -> String {
        format!(
            "<!-- external:begin -->\n外部前置区块内容 A\n<!-- external:end -->\n\n\
             旧的宿主正文行\n\
             <!-- SHUTONG:RULES:START -->\n## Shutong 规则栈（自动同步，勿手改本区块）\n\n\
             ### global 层\n- **旧规则**：旧内容\n\
             <!-- SHUTONG:RULES:END -->\n\n\
             <!-- external:begin -->\n外部后置区块内容 B\n<!-- external:end -->\n")
    }

    /// 基础区块候选（global/owner 两层，与 u1 fixture_rows 同构的最小集）
    fn base_rows() -> Vec<RuleRow> {
        vec![
            RuleRow { id: "b_app".into(), scope: "global".into(), kind: "manual".into(),
                title: "安全红线".into(), content: "禁止输出密钥原文".into(),
                confidence: 0.0, created_by: "app".into(), updated_at: "2026-09-12T00:00:00".into() },
            RuleRow { id: "b_own".into(), scope: "owner".into(), kind: "manual".into(),
                title: "owner 规则".into(), content: "OWNER-CONTENT".into(),
                confidence: 0.0, created_by: "app".into(), updated_at: "2026-10-02T00:00:00".into() },
        ]
    }
    /// 绑定空间三条空间层规则（manual app / manual nmem-import / learned——测取舍序）。
    /// learned 内容特意长于子块尾注（约 64 字符）——预算=「2 条+尾注」时第三条必爆，
    /// 取舍才有「裁第三条补尾注」的确定形态
    fn space_rows() -> Vec<RuleRow> {
        vec![
            RuleRow { id: "s_app".into(), scope: "space".into(), kind: "manual".into(),
                title: "项目红线".into(), content: "PROJECT-RULE-APP".into(),
                confidence: 0.0, created_by: "app".into(), updated_at: "2026-11-01T00:00:00".into() },
            RuleRow { id: "s_imp".into(), scope: "space".into(), kind: "manual".into(),
                title: "导入规则".into(), content: "PROJECT-RULE-IMPORT".into(),
                confidence: 0.0, created_by: "nmem-import".into(), updated_at: "2026-11-02T00:00:00".into() },
            RuleRow { id: "s_lrn".into(), scope: "space".into(), kind: "learned".into(),
                title: "学习规则".into(),
                content: format!("PROJECT-RULE-LEARNED-{}", "长".repeat(50)),
                confidence: 0.9, created_by: "app".into(), updated_at: "2026-11-03T00:00:00".into() },
        ]
    }
    fn db_conn() -> Connection {
        let conn = mem_db();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS spaces(id TEXT PRIMARY KEY, name TEXT DEFAULT '',
               sharing TEXT DEFAULT 'strict', archived INTEGER DEFAULT 0);
             INSERT OR IGNORE INTO spaces(id,name) VALUES('ws','工作空间');
             CREATE TABLE IF NOT EXISTS guidance_rules(id TEXT PRIMARY KEY, scope TEXT NOT NULL,
               space_id TEXT NOT NULL DEFAULT '', kind TEXT NOT NULL DEFAULT 'manual',
               title TEXT NOT NULL DEFAULT '', content TEXT NOT NULL,
               status TEXT NOT NULL DEFAULT 'candidate', confidence REAL NOT NULL DEFAULT 0,
               evidence TEXT NOT NULL DEFAULT '[]', created_by TEXT NOT NULL DEFAULT '',
               created_at TEXT NOT NULL, updated_at TEXT NOT NULL);").unwrap();
        for r in base_rows().into_iter().chain(space_rows()) {
            conn.execute(
                "INSERT OR IGNORE INTO guidance_rules(id,scope,space_id,kind,title,content,status,confidence,evidence,created_by,created_at,updated_at)
                 VALUES(?1,?2,?3,?4,?5,?6,'active',0,'[]',?7,?8,?8)",
                rusqlite::params![r.id, r.scope, if r.scope == "space" { "ws".to_string() } else { String::new() },
                    r.kind, r.title, r.content, r.created_by, r.updated_at]).unwrap();
        }
        conn
    }

    /// 夹具宿主文件原文切件（pre=BEGIN 前段、post=首个 END 后段）——先绑定再切（E0716）
    fn old_block_pair() -> (String, String) {
        let old = host_with_old_block();
        let (pre, rest) = old.split_once(RULES_BLOCK_BEGIN).unwrap();
        let post = rest.split_once(RULES_BLOCK_END).map(|(_, t)| t).unwrap().to_string();
        (pre.to_string(), post)
    }

    // ── ：rules_host_spec_parse 纯函数 ──
    #[test]
    fn host_spec_parse_cases() {
        // 不带绑定
        let a = rules_host_spec_parse("/x/AGENTS.md").unwrap();
        assert_eq!(a.path, std::path::PathBuf::from("/x/AGENTS.md"));
        assert_eq!(a.space, None, "不带 = 不绑定");
        // 绑定
        let b = rules_host_spec_parse("/x/AGENTS.md=sp_1").unwrap();
        assert_eq!(b.path, std::path::PathBuf::from("/x/AGENTS.md"));
        assert_eq!(b.space, Some("sp_1".to_string()));
        // 右侧为空 = 不绑定、路径不含 =（取最后一个 = 左侧）
        let c = rules_host_spec_parse("/x/AGENTS.md=").unwrap();
        assert_eq!(c.path, std::path::PathBuf::from("/x/AGENTS.md"));
        assert_eq!(c.space, None, "右侧空 = 不绑定");
        assert!(!c.path.to_str().unwrap().contains('='), "路径不含 =");
        // 按最后一个 = 切分：右侧空格包住的值去空白后仍算绑定
        let d = rules_host_spec_parse(" /x/AGENTS.md = sp_2 ").unwrap();
        assert_eq!(d.path, std::path::PathBuf::from("/x/AGENTS.md"), "带空白段去首尾空白");
        assert_eq!(d.space, Some("sp_2".to_string()));
        // 空段 / 仅右侧无路径 → Err
        assert!(rules_host_spec_parse("").is_err(), "空段报错（调用方丢弃）");
        assert!(rules_host_spec_parse("   ").is_err());
        assert!(rules_host_spec_parse("=sp_3").is_err(), "无路径的绑定段报错");
    }

    /// ST_RULES_HOSTS 段列表解析——逗号分隔、空段丢弃、保序
    #[test]
    fn host_specs_from_drops_empty_and_keeps_order() {
        assert!(rules_host_specs_from(None).is_empty());
        assert!(rules_host_specs_from(Some("")).is_empty());
        assert!(rules_host_specs_from(Some(" , ,")).is_empty(), "空段丢弃");
        let v = rules_host_specs_from(Some(" /a/AGENTS.md , ,/b/AGENTS.md=sp_b\t"));
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].path, std::path::PathBuf::from("/a/AGENTS.md"));
        assert_eq!(v[0].space, None);
        assert_eq!(v[1].path, std::path::PathBuf::from("/b/AGENTS.md"));
        assert_eq!(v[1].space, Some("sp_b".to_string()), "保序且绑定保留");
    }

    /// 同路径覆盖——ST_RULES_HOSTS 条目与内置第二落点同路径 → 内置那条丢弃、只剩
    /// 一条（带绑定生效）；不带绑定同样覆盖；不同路径 → 内置在前、追加在后（现状序）。
    #[test]
    fn host_specs_same_path_overrides_builtin_and_order_anchor() {
        let _p = pin("spec_ovr");
        let fake_home = _p.home.join("fakehome");
        std::fs::create_dir_all(&fake_home).unwrap();
        let builtin2_str = format!("{}/.openclaw/workspace/AGENTS.md", fake_home.to_str().unwrap());
        // 同路径带绑定 → 覆盖内置（绑定生效）
        {
            let _e = HomeEnv::pin(&fake_home, Some(&format!("{builtin2_str}=ws")));
            let specs = rules_sync_host_specs();
            assert_eq!(specs.iter().filter(|h| h.path == std::path::PathBuf::from(&builtin2_str)).count(), 1,
                "同路径只剩一条: {specs:?}");
            assert_eq!(specs.last().unwrap().space, Some("ws".to_string()),
                "ST_RULES_HOSTS 绑定那条生效: {specs:?}");
            assert_eq!(specs.first().unwrap().space, None, "内置第一落点不受影响");
            assert_eq!(specs.len(), 2, "内置两条中同路径一条被丢弃");
        }
        // 同路径不带绑定 → 内置条目同样被丢弃（落点集仍只剩一条，行为=纯追加现状序）
        {
            let _e = HomeEnv::pin(&fake_home, Some(&builtin2_str));
            let specs = rules_sync_host_specs();
            assert_eq!(specs.iter().filter(|h| h.path == std::path::PathBuf::from(&builtin2_str)).count(), 1,
                "不带绑定同路径覆盖同样只剩一条: {specs:?}");
            assert_eq!(specs.last().unwrap().space, None);
        }
        // / 锚：全部段不带绑定且路径不与内置重叠 → 路径序列与现状逐项相同
        //（= 内置两落点 + rules_extra_hosts_from 各段，保序）
        {
            let e1 = _p.home.join("p1").join("AGENTS.md");
            let e2 = _p.home.join("p2").join("AGENTS.md");
            let env = format!("{},{}", e1.display(), e2.display());
            let _e = HomeEnv::pin(&fake_home, Some(&env));
            let mut expect = vec![
                format!("{}/../AGENTS.md", repo_root()),
                format!("{}/.openclaw/workspace/AGENTS.md", fake_home.to_str().unwrap()),
            ];
            expect.extend(rules_extra_hosts_from(Some(&env)).iter().map(|p| p.to_string_lossy().to_string()));
            let got: Vec<String> = rules_sync_host_specs().iter()
                .map(|h| h.path.to_string_lossy().to_string()).collect();
            assert_eq!(got, expect, "全部段不带绑定 → 落点路径序列与现状逐项相同");
            assert!(rules_sync_host_specs().iter().all(|h| h.space.is_none()), "全部段不绑定");
        }
        // ST_RULES_HOSTS 段内部同路径重复 = 后段覆盖前段（与内置覆盖同规则——
        // 「ST_RULES_HOSTS 那条生效」对段内重复同样成立；与旧解析保重复是刻意差异）
        {
            let e1 = _p.home.join("p1").join("AGENTS.md");
            let env = format!("{0},{0}=ws", e1.display());
            let _e = HomeEnv::pin(&fake_home, Some(&env));
            let specs = rules_sync_host_specs();
            let p1_specs: Vec<_> = specs.iter()
                .filter(|h| h.path == std::path::PathBuf::from(e1.to_str().unwrap())).collect();
            assert_eq!(p1_specs.len(), 1, "段内同路径重复只剩一条: {specs:?}");
            assert_eq!(p1_specs[0].space, Some("ws".to_string()), "后段（带绑定）生效");
        }
    }

    // ── ：绑定落点同步渲染（ 锚先行）──

    /// 锚：未绑定时区块逐字节等于现状（含尾注形态）；SyncReport 新增字段 None/空；
    /// 未绑定落点日志行格式不变（不追加 space=/dropped_space=）
    #[test]
    fn unbound_sync_bytes_identical_and_report_fields_empty() {
        let _p = pin("w3_anchor");
        db_conn(); // 只灌基础夹具行；同步函数自开 mem_db
        let host = _p.home.join("AGENTS.md");
        std::fs::write(&host, host_with_old_block()).unwrap();
        let reports = rules_sync_hosts_to_specs(
            &[SyncHost { path: host.clone(), space: None }], 0, 3000);
        assert_eq!(reports.len(), 1);
        let r = &reports[0];
        assert!(r.changed, "首次同步应写入");
        assert_eq!(r.space, None, "W3：未绑定 SyncReport.space = None");
        assert!(r.dropped_space_ids.is_empty(), "W3：未绑定 dropped_space_ids 空");
        assert!(r.error.is_none(), "W3：未绑定 error None");
        // 区块逐字节 = 旧渲染（budget 0 → 与 rules_block_markdown 全量路径逐字节等）
        let after = std::fs::read_to_string(&host).unwrap();
        let stack: Vec<(String, String, String)> = base_rows().iter()
            .map(|x| (x.scope.clone(), x.title.clone(), x.content.clone())).collect();
        let section = rules_block_markdown(&stack);
        let (pre, post) = old_block_pair();
        let expect = format!("{}{}{}", pre.trim_end_matches('\n'), section,
            post.trim_start_matches('\n'));
        assert_eq!(after, expect, "W3 锚：未绑定区块逐字节等于现状渲染");
        assert!(after.starts_with("<!-- external:begin -->"), "外区块逐字节不变");
        assert!(after.ends_with("<!-- external:end -->\n"), "外区块逐字节不变");
        assert!(!after.contains("项目规则"), "未绑定不写空间子块");
    }

    /// T5 主case：绑定空间 3 条规则、子块预算只容 2 条 → 基础部分与未绑定版逐字节相同；
    /// 子块 2 条 + 尾注「另有 1 条项目规则未注入（预算 N 字符）」；子块字符数 ≤ 预算；
    /// dropped_space_ids=被裁 id；END 标记仍在最后；外部区块与区块外正文保持一致
    #[test]
    fn bound_host_space_subblock_within_budget() {
        let _p = pin("bound_main");
        db_conn(); // 只灌基础/空间夹具行；同步函数自开 mem_db
        // 子块预算：恰容优先级最高的 2 条（manual app、manual nmem-import）+ 1 条尾注
        //（预算占位 999 与实值同为 3 位数，尾注宽度一致——u1 同款技巧）
        let srows = space_rows();
        let budget = rules_space_block_markdown(&srows[..2],
            &["x".to_string()], "工作空间", 999).chars().count();
        let bound = _p.home.join("AGENTS_bound.md");
        let unbound = _p.home.join("AGENTS_plain.md");
        std::fs::write(&bound, host_with_old_block()).unwrap();
        std::fs::write(&unbound, host_with_old_block()).unwrap();
        let reports = rules_sync_hosts_to_specs(
            &[SyncHost { path: bound.clone(), space: Some("ws".to_string()) },
              SyncHost { path: unbound.clone(), space: None }],
            0, budget);
        assert_eq!(reports.len(), 2);
        let rb = &reports[0];
        assert_eq!(rb.space, Some("ws".to_string()));
        assert_eq!(rb.dropped_space_ids, vec!["s_lrn".to_string()], "dropped_space_ids=被裁 id");
        let after = std::fs::read_to_string(&bound).unwrap();
        let plain = std::fs::read_to_string(&unbound).unwrap();
        // 外部区块与区块外正文保持一致
        assert!(after.starts_with("<!-- external:begin -->\n外部前置区块内容 A\n<!-- external:end -->"),
            "前置外区块逐字节不变: {after:?}");
        assert!(after.ends_with("<!-- external:begin -->\n外部后置区块内容 B\n<!-- external:end -->\n"),
            "后置外区块逐字节不变");
        // 基础部分与未绑定版逐字节相同（子块头之前的部分）
        let sec_of = |t: &str| t.split_once(RULES_BLOCK_BEGIN).unwrap().1
            .split_once(RULES_BLOCK_END).unwrap().0.to_string();
        let bound_sec = sec_of(&after);
        let plain_sec = sec_of(&plain);
        let head = bound_sec.split("\n### 项目规则（空间：").next().unwrap().to_string();
        assert_eq!(head, plain_sec, "基础部分与未绑定版逐字节相同");
        // 子块内容：2 条 + 尾注
        assert!(after.contains("### 项目规则（空间：工作空间）"), "子块标题（空间名取 spaces.name）");
        assert!(after.contains("- **项目红线**：PROJECT-RULE-APP\n"));
        assert!(after.contains("- **导入规则**：PROJECT-RULE-IMPORT\n"), "manual nmem-import 次之");
        assert!(!after.contains("PROJECT-RULE-LEARNED"), "放不下的 learned 不出现半条");
        assert!(after.contains(&format!(
            "> 另有 1 条项目规则未注入（预算 {budget} 字符）；完整栈见 `GET /api/v2/rules` 或 context_bundle\n")),
            "子块尾注文案: {after}");
        // 子块自身字符数 ≤ 预算（度量只算子块）
        let start = after.find("\n### 项目规则（空间：").unwrap();
        let subblock = &after[start..after.find(RULES_BLOCK_END).unwrap()];
        assert!(subblock.chars().count() <= budget,
            "子块 {} 字符 ≤ 预算 {budget}", subblock.chars().count());
        // END 标记仍在最后
        let end_pos = after.find(RULES_BLOCK_END).unwrap();
        assert!(after[end_pos..].starts_with(&format!("{}\n", RULES_BLOCK_END)),
            "END 标记仍在最后（子块插在它之前）");
    }

    /// 绑定空间无生效规则 → 子块标题 + 「（该空间暂无生效规则）」
    #[test]
    fn bound_host_space_empty_rules_placeholder() {
        let _p = pin("bound_empty");
        let conn = db_conn();
        conn.execute("DELETE FROM guidance_rules WHERE scope='space'", []).unwrap();
        let host = _p.home.join("AGENTS.md");
        std::fs::write(&host, host_with_old_block()).unwrap();
        rules_sync_hosts_to_specs(
            &[SyncHost { path: host.clone(), space: Some("ws".to_string()) }], 0, 3000);
        let after = std::fs::read_to_string(&host).unwrap();
        assert!(after.contains("### 项目规则（空间：工作空间）\n（该空间暂无生效规则）\n"),
            "空空间子块=标题+占位行: {after}");
    }

    /// ROUTE 基础栈空的两个边界——宿主无托管区块时，
    /// ① 绑定空间有规则 → 追加区块（绑定的目的正是写出空间规则；开发席偏差 2）；
    /// ② 绑定空间也无规则 → 不追加（旧「不污染空栈宿主」口径保留）。
    /// 既有测试只覆盖「基础非空」，此处锁边界，防后续改 kept_base_empty 时无声漂移。
    #[test]
    fn bound_host_base_empty_appends_iff_space_has_rules() {
        let _p = pin("base_empty");
        let conn = db_conn();
        conn.execute("DELETE FROM guidance_rules WHERE scope IN ('global','owner')", []).unwrap();
        let host = _p.home.join("AGENTS.md");
        let bare = "宿主正文，没有任何托管区块\n";
        std::fs::write(&host, bare).unwrap();
        // ① 空间有规则 → 追加；区块外正文原样
        let reports = rules_sync_hosts_to_specs(
            &[SyncHost { path: host.clone(), space: Some("ws".to_string()) }], 0, 3000);
        let after = std::fs::read_to_string(&host).unwrap();
        assert!(reports[0].changed, "基础空+空间有规则 → 追加区块: {reports:?}");
        assert!(after.starts_with(bare), "区块外正文原样: {after}");
        assert!(after.contains(RULES_BLOCK_BEGIN) && after.contains(RULES_BLOCK_END), "BEGIN/END 成对");
        assert!(after.contains("### 项目规则（空间：工作空间）") && after.contains("PROJECT-RULE-APP"),
            "追加的区块须含空间规则: {after}");
        // ② 空间也无规则 → 不追加（内容保持一致）
        conn.execute("DELETE FROM guidance_rules WHERE scope='space'", []).unwrap();
        std::fs::write(&host, bare).unwrap();
        let reports = rules_sync_hosts_to_specs(
            &[SyncHost { path: host.clone(), space: Some("ws".to_string()) }], 0, 3000);
        assert_eq!(std::fs::read_to_string(&host).unwrap(), bare, "基础空+空间无规则 → 不追加");
        assert!(!reports[0].changed, "changed=false");
        assert_eq!(reports[0].space, Some("ws".to_string()));
        assert!(reports[0].error.is_none());
    }

    /// ROUTE `st-kernel rules-sync` 的空参 / 纯空白参保持 旧语义——
    /// 当空路径处理（读不到即静默跳过、不中止其余点名段）。不能滤掉：only 一旦为空会
    /// 触发「全部配置落点」同步（含机器人宿主文件）。只有新语法的畸形段（绑定缺路径）
    /// 才报错。HOME 同钉：万一实现退化成全部落点分支，碰的也是假 HOME 下的宿主位。
    #[test]
    fn sync_args_empty_keeps_placeholder_never_means_all_hosts() {
        let _p = pin("args_empty");
        let _h = HomeEnv::pin(&_p.home, None);
        db_conn();
        // 空参：保留占位（1 段、路径为空串、未绑定），不是 Ok([])
        let specs = rules_sync_args_specs(&["".to_string()]).unwrap();
        assert_eq!(specs.len(), 1, "空参须保留占位，不能被滤成空集");
        assert_eq!(specs[0].path, std::path::PathBuf::from(""));
        assert!(specs[0].space.is_none());
        // 纯空白参同理，路径原样保留
        let specs = rules_sync_args_specs(&["   ".to_string()]).unwrap();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].path, std::path::PathBuf::from("   "));
        // 混合：空参既不中止其余点名段，也不改变它们的解析
        let specs = rules_sync_args_specs(&[
            "/a/AGENTS.md".to_string(), "".to_string(), "/b/AGENTS.md=ws".to_string()]).unwrap();
        assert_eq!(specs.len(), 3);
        assert_eq!(specs[0].path, std::path::PathBuf::from("/a/AGENTS.md"));
        assert!(specs[0].space.is_none());
        assert_eq!(specs[2].path, std::path::PathBuf::from("/b/AGENTS.md"));
        assert_eq!(specs[2].space.as_deref(), Some("ws"));
        // 绑定语法缺路径 → 报错（新语法的畸形输入才报错）
        assert!(rules_sync_args_specs(&["=ws".to_string()]).is_err());
        // 行为：只有空参时不得走「全部落点」分支——在假 HOME 下放一个机器人宿主位文件，
        // 全部落点分支会改写它；正确实现下零报告、该文件保持一致
        let bot = _p.home.join(".openclaw/workspace/AGENTS.md");
        std::fs::create_dir_all(bot.parent().unwrap()).unwrap();
        std::fs::write(&bot, host_with_old_block()).unwrap();
        let reports = rules_sync_selected_specs(&rules_sync_args_specs(&["".to_string()]).unwrap());
        assert!(reports.is_empty(), "空参只应产生零报告: {reports:?}");
        assert_eq!(std::fs::read_to_string(&bot).unwrap(), host_with_old_block(),
            "空参不得触发全部落点同步（假 HOME 下的机器人宿主位须原样）");
    }

    /// 事故护栏：测试构建里，同步只许写临时目录下的落点——越界当场失败。
    /// 内置第二落点在 $HOME 下，测试若只钉 ST_HOME 不钉 HOME，全落点同步会把
    /// 空栈区块写进真实的机器人宿主文件（两次；后者是发版门
    /// 测试门每次跑都清空 16 条规则的区块）。此前只有「写进去了也不响」的静默改写，
    /// 本测试锁住「会响」。
    #[test]
    #[should_panic(expected = "测试禁止同步写临时目录之外的宿主文件")]
    fn guard_rejects_host_outside_temp_dir_in_tests() {
        let _p = pin("guard");
        db_conn();
        // 路径不存在——没有护栏时读不到即静默跳过、测试不会 panic（should_panic 红）
        rules_sync_hosts_to_specs(
            &[SyncHost { path: std::path::PathBuf::from("/definitely/not/temp/AGENTS.md"), space: None }],
            0, 3000);
    }

    /// 绑定空间不存在 → 该落点不写（内容保持一致）、报告带错误、changed=false
    #[test]
    fn bound_host_space_missing_skips_and_reports_error() {
        let _p = pin("bound_miss");
        db_conn();
        let host = _p.home.join("AGENTS.md");
        std::fs::write(&host, host_with_old_block()).unwrap();
        let reports = rules_sync_hosts_to_specs(
            &[SyncHost { path: host.clone(), space: Some("ghost".to_string()) }], 0, 3000);
        assert_eq!(std::fs::read_to_string(&host).unwrap(), host_with_old_block(),
            "空间不存在 → 落点不写");
        let r = &reports[0];
        assert!(!r.changed, "changed=false");
        assert_eq!(r.space, Some("ghost".to_string()));
        assert!(r.error.as_deref().map_or(false, |e| e.contains("ghost")), "报告带错误: {r:?}");
    }

    /// 子块预算 0 → 不限全保（无尾注）
    #[test]
    fn bound_host_space_budget_zero_unlimited() {
        let _p = pin("bound_zero");
        db_conn();
        let host = _p.home.join("AGENTS.md");
        std::fs::write(&host, host_with_old_block()).unwrap();
        rules_sync_hosts_to_specs(
            &[SyncHost { path: host.clone(), space: Some("ws".to_string()) }], 0, 0);
        let after = std::fs::read_to_string(&host).unwrap();
        for c in ["PROJECT-RULE-APP", "PROJECT-RULE-IMPORT", "PROJECT-RULE-LEARNED"] {
            assert!(after.contains(c), "预算 0 子块不限全保: {c}");
        }
        assert!(!after.contains("项目规则未注入"), "全保无尾注");
    }

    /// 取舍顺序——空间层内 manual(app) 先于 manual(nmem-import) 先于 learned
    #[test]
    fn space_rows_priority_order_manual_import_learned() {
        let mut rows = space_rows();
        rows.reverse(); // 故意逆序灌入
        rows.sort_by(rules_priority_cmp);
        let ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, vec!["s_app", "s_imp", "s_lrn"],
            "空间层内 manual 先于 nmem-import 先于 learned（低置信更后）");
        // rules_space_rows 预算态同序（读库路径）
        let _p = pin("space_rows_order");
        let conn = db_conn();
        let got: Vec<String> = rules_space_rows(&conn, "ws", 100).iter()
            .map(|r| r.id.clone()).collect();
        assert_eq!(got, vec!["s_app", "s_imp", "s_lrn"], "rules_space_rows 预算态按保真序");
        // budget=0 保 SQL 序（updated_at 升序）
        let got0: Vec<String> = rules_space_rows(&conn, "ws", 0).iter()
            .map(|r| r.id.clone()).collect();
        assert_eq!(got0, vec!["s_app", "s_imp", "s_lrn"], "budget 0 保取回序（夹具同序不冲突）");
    }

    /// 预算解析——缺省 3000、0=不限、非法回落
    #[test]
    fn space_budget_parse_default_zero_invalid() {
        assert_eq!(rules_space_budget_from(None), 3000);
        assert_eq!(rules_space_budget_from(Some("0")), 0);
        assert_eq!(rules_space_budget_from(Some("1500")), 1500);
        assert_eq!(rules_space_budget_from(Some(" abc ")), 3000, "非法回落缺省");
        assert_eq!(rules_space_budget_from(Some("-3")), 3000, "负数非 usize 回落");
    }
}

#[cfg(test)]
mod e2_memory_revision_tests {
    use super::*;

    fn setup_dbs() -> (Connection, Connection) {
        let m = Connection::open_in_memory().unwrap();
        m.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
             importance REAL, labels TEXT, source_ref TEXT, created_at TEXT, status TEXT, space_id TEXT);",
        )
        .unwrap();
        let k = Connection::open_in_memory().unwrap();
        k.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
             importance REAL, labels TEXT, status TEXT, vector BLOB, origin TEXT,
             space_id TEXT, rev INTEGER DEFAULT 1, source_ref TEXT);
             CREATE TABLE outbox(event_id TEXT PRIMARY KEY, space_id TEXT, object_type TEXT,
             object_id TEXT, op TEXT, base_revision INTEGER, revision INTEGER,
             payload TEXT, created_at TEXT);",
        )
        .unwrap();
        m.execute(
            "INSERT INTO memories(id,title,content,type,importance,labels,created_at,status,space_id)
             VALUES('mem_rev','初版偏好','喜欢短句','preference',0.8,'偏好','2026-12-01T10:00:00Z','active','default')",
            [],
        )
        .unwrap();
        k.execute(
            "INSERT INTO memories(id,title,content,type,importance,labels,status,origin,space_id,rev)
             VALUES('mem_rev','初版偏好','喜欢短句','preference',0.8,'偏好','active','desktop','default',1)",
            [],
        )
        .unwrap();
        (m, k)
    }

    #[test]
    fn first_edit_saves_baseline_and_new_revision_and_skips_noop() {
        let (m, k) = setup_dbs();
        // 读在写前只读返回空且不建表
        assert!(list_memory_revisions(&m, "mem_rev").is_empty());

        let r1 = fs_write_memory_in(
            &m,
            &k,
            "mem_rev",
            &serde_json::json!({"body": "喜欢短句，且少用专业词", "reason": "补充口吻要求"}),
            Some(vec![1, 2, 3, 4]),
        )
        .unwrap();
        assert_eq!(r1["ok"], true);
        assert_eq!(r1["rev_num"], 2);

        // 无变更编辑不产生空转版本
        let noop = fs_write_memory_in(
            &m,
            &k,
            "mem_rev",
            &serde_json::json!({"body": "喜欢短句，且少用专业词"}),
            Some(vec![1, 2, 3, 4]),
        )
        .unwrap();
        assert_eq!(noop["unchanged"], true);

        let r2 = fs_write_memory_in(
            &m,
            &k,
            "mem_rev",
            &serde_json::json!({"title": "三版偏好", "body": "第三版正文", "labels": "偏好,沟通"}),
            Some(vec![5, 6, 7, 8]),
        )
        .unwrap();
        assert_eq!(r2["rev_num"], 3);

        let revs = list_memory_revisions(&m, "mem_rev");
        assert_eq!(revs.len(), 3);
        assert_eq!(revs[0]["rev_num"], 1);
        assert_eq!(revs[0]["op"], "baseline");
        assert_eq!(revs[0]["content"], "喜欢短句");
        assert_eq!(revs[0]["created_at"], "2026-12-01T10:00:00Z");
        assert_eq!(revs[1]["rev_num"], 2);
        assert_eq!(revs[1]["op"], "edit");
        assert_eq!(revs[1]["reason"], "补充口吻要求");
        assert_eq!(revs[2]["rev_num"], 3);
        assert_eq!(revs[2]["title"], "三版偏好");
    }

    #[test]
    fn rollback_appends_new_revision_preserves_history_and_enqueues_outbox() {
        let (m, k) = setup_dbs();
        fs_write_memory_in(&m, &k, "mem_rev", &serde_json::json!({"body": "第二版"}), Some(vec![1, 2])).unwrap();
        fs_write_memory_in(&m, &k, "mem_rev", &serde_json::json!({"body": "第三版"}), Some(vec![3, 4])).unwrap();

        let rb = rollback_memory_revision_in(&m, &k, "mem_rev", 1, "root", "", Some(vec![9, 9])).unwrap();
        assert_eq!(rb["ok"], true);
        assert_eq!(rb["rev_num"], 4);
        assert_eq!(rb["rolled_back_to"], 1);

        let cur: (String, String) = m
            .query_row("SELECT title, content FROM memories WHERE id='mem_rev'", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(cur, ("初版偏好".to_string(), "喜欢短句".to_string()));

        let revs = list_memory_revisions(&m, "mem_rev");
        assert_eq!(revs.len(), 4, "回滚即新版本，历史 1..=4 全部保留");
        assert_eq!(revs[3]["op"], "rollback");
        assert_eq!(revs[3]["reason"], "回滚至 v1");

        let outbox_cnt: i64 = k
            .query_row("SELECT COUNT(*) FROM outbox WHERE object_id='mem_rev' AND op='upsert'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(outbox_cnt, 3);

        assert!(rollback_memory_revision_in(&m, &k, "mem_rev", 99, "root", "", None).is_err());
        assert!(rollback_memory_revision_in(&m, &k, "mem_rev", 0, "root", "", None).is_err());
    }

    #[test]
    fn failed_memory_update_rolls_back_baseline_snapshot_atomically() {
        let (m, k) = setup_dbs();
        m.execute_batch(
            "CREATE TRIGGER abort_mem_upd BEFORE UPDATE ON memories
             BEGIN SELECT RAISE(ABORT, 'simulated failure'); END;",
        )
        .unwrap();
        let err = fs_write_memory_in(&m, &k, "mem_rev", &serde_json::json!({"body": "不会落库"}), None)
            .unwrap_err();
        assert!(err.contains("simulated failure"), "{err}");
        assert!(list_memory_revisions(&m, "mem_rev").is_empty(),
            "UPDATE memories 失败时，v1 baseline 快照必须同事务回滚");
    }

    #[test]
    fn scope_only_edit_updates_scope_without_empty_revision_and_combo_edit_keeps_both() {
        let (m, k) = setup_dbs();
        m.execute_batch("ALTER TABLE memories ADD COLUMN scope TEXT NOT NULL DEFAULT '';").unwrap();

        let sc_only = fs_write_memory_in(&m, &k, "mem_rev", &serde_json::json!({"scope": "  CoDe "}), None).unwrap();
        assert_eq!(sc_only["ok"], true);
        assert_eq!(sc_only["scope"], "code");
        assert!(sc_only.get("rev_num").is_none(), "仅改 scope 不生成空文本快照");
        assert!(list_memory_revisions(&m, "mem_rev").is_empty());

        let combo = fs_write_memory_in(
            &m,
            &k,
            "mem_rev",
            &serde_json::json!({"body": "喜欢短句并给代码", "scope": "project:Shutong"}),
            Some(vec![1, 2]),
        ).unwrap();
        assert_eq!(combo["rev_num"], 2);
        assert_eq!(combo["scope"], "project:shutong");
        let saved_scope: String = m.query_row("SELECT scope FROM memories WHERE id='mem_rev'", [], |r| r.get(0)).unwrap();
        assert_eq!(saved_scope, "project:shutong");
    }

    #[test]
    fn t21_l0_index_and_prefix_find_respect_spaces() {
        let m = Connection::open_in_memory().unwrap();
        let k = Connection::open_in_memory().unwrap();
        m.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
             importance REAL, labels TEXT, created_at TEXT, status TEXT, is_latest INTEGER, space_id TEXT, valid_until TEXT);
             CREATE TABLE crystals(id TEXT PRIMARY KEY, title TEXT, content TEXT, updated_at TEXT, archived INTEGER DEFAULT 0);
             INSERT INTO memories VALUES ('m1', 'FlatIndex ADR', 'Use resident_flat.rs for SIMD scan', 'decision', 0.9, 'arch', '2026-12-27', 'active', 1, 'work', '');
             INSERT INTO memories VALUES ('m2', 'Personal note', 'Buy coffee', 'fact', 0.5, 'life', '2026-12-27', 'active', 1, 'personal', '');
             INSERT INTO memories VALUES ('m3', 'Expired ADR', 'Old decision', 'decision', 0.95, 'arch', '2020-01-01', 'active', 1, 'work', '2021-01-01T00:00:00Z');
             INSERT INTO crystals VALUES ('c1', 'Auth crystal', 'body', '2026-12-27', 0);
             INSERT INTO crystals VALUES ('c2', 'Other crystal', 'body', '2026-12-27', 0);",
        ).unwrap();
        k.execute_batch(
            "CREATE TABLE entities(name TEXT PRIMARY KEY, count INTEGER);
             INSERT INTO entities VALUES ('svc_auth', 5), ('svc_billing', 3);"
        ).unwrap();

        let l0 = build_l0_index(&m, &["work".to_string()], 10);
        assert_eq!(l0.len(), 1);
        assert_eq!(l0[0]["uri"], "mem://memory/m1");
        let anchors = l0[0]["anchors"].as_array().unwrap();
        assert!(anchors.iter().any(|a| a == "FlatIndex"));
        assert!(anchors.iter().any(|a| a == "resident_flat.rs"));

        let prefixed = fs_find_with_prefix(&m, &k, "memory", "", "", "", "", "work", 10);
        assert_eq!(prefixed.len(), 2);
        assert!(prefixed.iter().any(|r| r["uri"] == "mem://memory/m1"));
        assert!(!prefixed.iter().any(|r| r["uri"] == "mem://memory/m2"));

        // Wildcard `%` / `_` in prefix must be escaped literally
        let wildcard = fs_find_with_prefix(&m, &k, "memory", "", "", "", "", "work_%", 10);
        assert!(wildcard.is_empty());

        let crystals = fs_find_with_prefix(&m, &k, "crystal", "", "", "", "", "Auth", 10);
        assert_eq!(crystals.len(), 1);
        assert_eq!(crystals[0]["uri"], "mem://crystal/c1");

        let entities = fs_find_with_prefix(&m, &k, "entity", "", "", "", "svc", "svc_auth", 10);
        assert_eq!(entities.len(), 1);
        assert_eq!(entities[0]["label"], "svc_auth");
    }

    #[test]
    fn t53_build_top_entities_respects_space_isolation_and_filters() {
        let k = Connection::open_in_memory().unwrap();
        k.execute_batch(
            "CREATE TABLE kg_entities(name TEXT PRIMARY KEY, space_id TEXT, archived INTEGER DEFAULT 0, merged_into TEXT DEFAULT '', pagerank REAL DEFAULT 0);
             INSERT INTO kg_entities VALUES ('FlatIndex', 'work', 0, '', 0.9);
             INSERT INTO kg_entities VALUES ('session_handoffs', 'work', 0, '', 0.7);
             INSERT INTO kg_entities VALUES ('缓存', 'work', 0, '', 0.65);
             INSERT INTO kg_entities VALUES ('SecretEntity', 'personal', 0, '', 0.99);
             INSERT INTO kg_entities VALUES ('ArchivedEnt', 'work', 1, '', 0.95);
             INSERT INTO kg_entities VALUES ('MergedEnt', 'work', 0, 'FlatIndex', 0.92);
             INSERT INTO kg_entities VALUES ('ab', 'work', 0, '', 0.8);
             INSERT INTO kg_entities VALUES ('12345', 'work', 0, '', 0.8);"
        ).unwrap();

        let ents = build_top_entities_from_conn(&k, &["work".to_string()], 10);
        assert_eq!(ents, vec!["FlatIndex", "session_handoffs", "缓存"]);

        // Table without space_id must fail closed (return empty)
        let k_legacy = Connection::open_in_memory().unwrap();
        k_legacy.execute_batch("CREATE TABLE kg_entities(name TEXT PRIMARY KEY); INSERT INTO kg_entities VALUES ('FlatIndex');").unwrap();
        assert!(build_top_entities_from_conn(&k_legacy, &["work".to_string()], 10).is_empty());
    }
}
