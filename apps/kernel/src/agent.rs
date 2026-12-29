// ═══ 结构重构 自 kernel 单体按横幅分区搬移（保持原有行为）═══
// 模块：agent
// 去 `use crate:*;` 过渡 glob，显式导入真实引用项（依赖：根/auth/conn/
// kg/llm/obs/queue/retrieval/util 九处）；本文件同步版 llm_chat 为自有定义，与 llm.rs 异步
// 版无关（crate:llm_budget_cap/llm_day_calls 为全限定调用，无需导入）；遗留
// axum 预导入本模块零使用，直接清退；G4e2 自 lib.rs 搬入 agent_* 路由处理器
// （/api/v2/agent-tasks* 与 /api/v2/agent/runs*，路由表留根），axum:Json 导入随之恢复
use crate::{AGENT_TOOL_CATALOG, Connection, Path, gguf_path, init_agent_schema};
use crate::util::now_utc;
use crate::auth::{key_matches, secret_resolve, token_budget_check, token_retry_after_secs, tokens_materialize};
use crate::bootstrap::device_id;
use crate::conn::{data_file, kernel_db};
use crate::kg::llm_provider_info;
use crate::log::log_event;
use crate::obs::{Embedder, blob_to_vec, cosine, embed_query_shared, shared_embedder, uuid_v4, vec_to_blob};
use crate::queue::{extract_wikilinks, kg_conn, schedule_next_at};
use crate::retrieval::{ChunkRow, hybrid_params, load_chunks, tokenize_field_bag, tokenize_zh};
use crate::llm::llm_chat_as;
use crate::llm::NATIVE_AUTOMATION_CONTEXT;
use crate::util::{mem_db_raw, qr_noise, row_ok};
use crate::api_mem::wiki_write_with_rev;
use axum::Json;


// ═══ Agent 执行器（v1 ReAct-lite）═══
/// 工具环：memory_search / kg_neighbors / threads_search / sources_search / remember /
/// read_file / write_file / list_files / finish（S5 起含文件工作区，能力位映射见
/// agent_tool_cap；未授权能力运行期拒执行）；步数与任务预算双闸；
/// token 逐步入账 automation_usage（run_id 归因）。
/// 决策解析（纯函数可测）：finish / tool(name,args) / invalid
#[derive(Debug, PartialEq)]
pub(crate) enum AgentAction { Finish(String), Tool(String, serde_json::Value), Invalid }

pub(crate) fn agent_parse_action(reply: &str) -> AgentAction {
    let trimmed = reply.trim();
    let Some(s) = trimmed.find('{') else { return AgentAction::Invalid };
    let Some(e) = trimmed.rfind('}') else { return AgentAction::Invalid };
    if e <= s { return AgentAction::Invalid; }
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&trimmed[s..=e]) else { return AgentAction::Invalid; };
    if let Some(f) = v["finish"].as_str() { if !f.is_empty() { return AgentAction::Finish(f.to_string()); } }
    if let Some(t) = v["tool"].as_str() {
        if !t.is_empty() { return AgentAction::Tool(t.to_string(), v["args"].clone()); }
    }
    AgentAction::Invalid
}

// ═══ 技能闭环 v2：改进提案 staged → bench A/B（基线/变体对拍）→ 达标生效 + 使用结果回填 ═══
pub(crate) fn skill_proposals_ensure(mc: &Connection) {
    mc.execute_batch(
        "CREATE TABLE IF NOT EXISTS skill_proposals(
           id TEXT PRIMARY KEY, skill_id TEXT NOT NULL, what TEXT NOT NULL,
           variant_body TEXT NOT NULL DEFAULT '', status TEXT NOT NULL DEFAULT 'staged',
           bench_json TEXT NOT NULL DEFAULT '', prev_body TEXT NOT NULL DEFAULT '',
           created_at TEXT NOT NULL, applied_at TEXT NOT NULL DEFAULT '');
         CREATE TABLE IF NOT EXISTS skill_bench(
           id INTEGER PRIMARY KEY AUTOINCREMENT, skill_id TEXT NOT NULL, ts TEXT NOT NULL,
           outcome TEXT NOT NULL, note TEXT NOT NULL DEFAULT '');").ok();
}

/// 信任徽标——已检验=最近一次已应用提案 bench 判定达标（improved/clean_equal/no_regression，
/// regressed 与 inconclusive 不算）；已证明=实战战绩 completed≥2 且无 failed/abandoned。纯查询可测。
pub(crate) fn skill_badges(mc: &Connection, skill_id: &str) -> serde_json::Value {
    let last_bench: Option<String> = mc.query_row(
        "SELECT bench_json FROM skill_proposals WHERE skill_id=? AND status='applied' \
         AND applied_at!='' ORDER BY applied_at DESC, rowid DESC LIMIT 1", [skill_id], |r| r.get(0)).ok();
    let verdict = last_bench.as_deref()
        .and_then(|b| serde_json::from_str::<serde_json::Value>(b).ok())
        .and_then(|v| v["verdict"].as_str().map(String::from))
        .unwrap_or_default();
    let verified = matches!(verdict.as_str(), "improved" | "clean_equal" | "no_regression");
    let (mut c_ok, mut c_dev, mut c_fail, mut c_ab) = (0i64, 0i64, 0i64, 0i64);
    if let Ok(mut st) = mc.prepare(
        "SELECT outcome, COUNT(*) FROM skill_bench WHERE skill_id=? GROUP BY outcome") {
        for r in st.query_map([skill_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
            .map(|it| it.filter_map(row_ok).collect::<Vec<_>>()).unwrap_or_default() {
            match r.0.as_str() {
                "completed" => c_ok = r.1,
                "completed_with_deviation" => c_dev = r.1,
                "failed" => c_fail = r.1,
                "abandoned" => c_ab = r.1,
                _ => {}
            }
        }
    }
    let proven = c_ok >= 2 && c_fail == 0 && c_ab == 0;
    serde_json::json!({"verified": verified, "proven": proven,
        "last_bench_verdict": verdict,
        "outcomes": {"completed": c_ok, "completed_with_deviation": c_dev,
            "failed": c_fail, "abandoned": c_ab}})
}

/// bench 判定（纯函数）：变体全面达标且严格优于基线=improved（可自动生效）；
/// 变体不劣于基线但未全过/平手=no_regression（须 force）；变体退化=regressed；无用例=inconclusive
pub(crate) fn bench_verdict(base_pass: usize, var_pass: usize, total: usize) -> &'static str {
    if total == 0 { "inconclusive" }
    else if var_pass < base_pass { "regressed" }
    else if var_pass == total && base_pass < total { "improved" }
    else if var_pass == total && base_pass == total { "clean_equal" }
    else { "no_regression" }
}

pub(crate) fn skill_proposal_stage(mc: &Connection, skill_id: &str, what: &str, variant_body: &str) -> Result<String, String> {
    let exists: i64 = mc.query_row("SELECT COUNT(*) FROM skills WHERE id=?", [skill_id], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    if exists == 0 { return Err("技能不存在".into()); }
    if what.trim().is_empty() { return Err("what 必填（改什么、为什么）".into()); }
    let pid = format!("sprop_{}", &uuid_v4()[..10]);
    mc.execute("INSERT INTO skill_proposals(id,skill_id,what,variant_body,created_at) VALUES(?,?,?,?,?)",
        rusqlite::params![pid, skill_id, what.trim(), variant_body.trim(), now_utc()])
        .map_err(|e| e.to_string())?;
    Ok(pid)
}

pub(crate) fn skill_proposal_apply(mc: &Connection, proposal_id: &str, force: bool) -> Result<serde_json::Value, String> {
    let row: Option<(String, String, String, String, String)> = mc.query_row(
        "SELECT skill_id,variant_body,status,bench_json,prev_body FROM skill_proposals WHERE id=?",
        [proposal_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).inspect_err(qr_noise).ok();
    let Some((skill_id, variant, status, bench, _prev)) = row else { return Err("提案不存在".into()); };
    if status != "staged" { return Err(format!("提案状态 {status}，仅 staged 可生效")); }
    if variant.is_empty() { return Err("无变体正文的提案不可生效（纯检查提案）".into()); }
    let bench_v: serde_json::Value = serde_json::from_str(&bench).unwrap_or(serde_json::json!({}));
    let verdict = bench_v["verdict"].as_str().unwrap_or("");
    match verdict {
        "improved" => {}
        "clean_equal" | "no_regression" if force => {}
        v => return Err(format!("bench 判定 {v:?} 未达标（improved 可直接生效；平手/不劣须 force）")),
    }
    let old: String = mc.query_row("SELECT body FROM skills WHERE id=?", [&skill_id], |r| r.get::<_, String>(0))
        .map_err(|_| "技能不存在".to_string())?;
    let n = mc.execute("UPDATE skills SET body=? WHERE id=?", rusqlite::params![variant, skill_id])
        .map_err(|e| e.to_string())?;
    if n == 0 { return Err("技能正文未更新".into()); }
    mc.execute("UPDATE skill_proposals SET status='applied', prev_body=?, applied_at=? WHERE id=?",
        rusqlite::params![old, now_utc(), proposal_id]).map_err(|e| e.to_string())?;
    Ok(serde_json::json!({"ok": true, "skill_id": skill_id, "prev_body_chars": old.chars().count(), "verdict": verdict, "new_body": variant}))
}

pub(crate) fn skill_outcome_record(mc: &Connection, skill_id: &str, outcome: &str, note: &str) -> Result<i64, String> {
    if !["completed", "completed_with_deviation", "failed", "abandoned"].contains(&outcome) {
        return Err("outcome ∈ completed/completed_with_deviation/failed/abandoned".into());
    }
    skill_proposals_ensure(mc);  // skill_bench 生产建表缺口在此真正闭环（不依赖先有列表请求）
    let n = mc.execute("INSERT INTO skill_bench(skill_id,ts,outcome,note) VALUES(?,?,?,?)",
        rusqlite::params![skill_id, now_utc(), outcome, note]).map_err(|e| e.to_string())?;
    Ok(n as i64)
}

pub(crate) fn agent_tool_memory_search(query: &str, top_n: usize, space: &str) -> serde_json::Value {
    if query.trim().is_empty() { return serde_json::json!({"error": "query 必填"}); }
    if !Path::new(&gguf_path()).exists() { return serde_json::json!({"error": "检索模型不可用"}); }
    let top = top_n.clamp(1, 10);
    let qv = embed_query_shared(query.trim());
    let Ok(conn) = Connection::open(kernel_db()) else { return serde_json::json!({"error": "kernel.db 不可达"}); };
    let mut scored: Vec<(f32, String, String)> = vec![];
    if let Ok(mut st) = conn.prepare(
        "SELECT id,title,content,vector FROM memories WHERE space_id=? AND status='active'") {
        if let Ok(rows) = st.query_map([space], |r| Ok((
            r.get::<_,String>(0)?, r.get::<_,String>(1)?, r.get::<_,String>(2)?,
            r.get::<_,Option<Vec<u8>>>(3)?))) {
            for (id, title, content, blob) in rows.filter_map(row_ok) {
                let sem = blob.as_ref().map(|b| cosine(&qv, &blob_to_vec(b))).unwrap_or(0.0);
                let lex = if title.to_lowercase().contains(&query.to_lowercase()) { 0.2 } else { 0.0 };
                scored.push((sem + lex, id, format!("{title}：{}", content.chars().take(200).collect::<String>())));
            }
        }
    }
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    serde_json::json!(scored.into_iter().take(top)
        .map(|(sc, id, text)| serde_json::json!({"id": id, "score": (sc*100.0).round()/100.0, "text": text}))
        .collect::<Vec<_>>())
}

pub(crate) fn agent_tool_kg_neighbors(entity: &str) -> serde_json::Value {
    if entity.trim().is_empty() { return serde_json::json!({"error": "entity 必填"}); }
    let Ok(conn) = Connection::open(kernel_db()) else { return serde_json::json!({"error": "kernel.db 不可达"}); };
    let mut out = vec![];
    if let Ok(mut st) = conn.prepare(
        "SELECT CASE WHEN a=?1 THEN b ELSE a END, type, COALESCE(desc,''), weight
         FROM kg_relations WHERE (a=?1 OR b=?1) AND invalid_at='' ORDER BY weight DESC LIMIT 20") {
        if let Ok(rows) = st.query_map([entity.trim()], |r| Ok(serde_json::json!({
            "neighbor": r.get::<_,String>(0)?, "type": r.get::<_,String>(1)?,
            "desc": r.get::<_,String>(2)?, "weight": r.get::<_,f64>(3)? }))) {
            out.extend(rows.filter_map(row_ok));
        }
    }
    serde_json::json!({"entity": entity.trim(), "neighbors": out, "count": out.len()})
}

/// v2：语料块检索（sources=非会话语料 / threads=会话记录），四元组 cosine+词面加成。
/// 与 memory_search 同防护：gguf 缺失/库不可达返回 error json 不 panic。
pub(crate) fn agent_tool_corpus_search(query: &str, top_n: usize, scope: &str) -> serde_json::Value {
    if query.trim().is_empty() { return serde_json::json!({"error": "query 必填"}); }
    if !Path::new(&gguf_path()).exists() { return serde_json::json!({"error": "检索模型不可用"}); }
    let top = top_n.clamp(1, 10);
    let qv = embed_query_shared(query.trim());
    let Ok(conn) = Connection::open(kernel_db()) else { return serde_json::json!({"error": "kernel.db 不可达"}); };
    // scope 过滤：threads 只查会话语料（*-session-*），sources 排除会话只查资料源
    let (sql, tag): (&str, &str) = if scope == "threads" {
        ("SELECT file,section,text,vector FROM chunks WHERE file LIKE '%-session-%'", "threads")
    } else {
        ("SELECT file,section,text,vector FROM chunks WHERE file NOT LIKE '%-session-%'", "sources")
    };
    let ql = query.to_lowercase();
    let mut scored: Vec<(f32, String, String, String)> = vec![];
    if let Ok(mut st) = conn.prepare(sql) {
        if let Ok(rows) = st.query_map([], |r| Ok((
            r.get::<_,String>(0)?, r.get::<_,String>(1)?, r.get::<_,String>(2)?,
            r.get::<_,Option<Vec<u8>>>(3)?))) {
            for (file, section, text, blob) in rows.filter_map(row_ok) {
                let sem = blob.as_ref().map(|b| cosine(&qv, &blob_to_vec(b))).unwrap_or(0.0);
                let lex = if text.to_lowercase().contains(&ql) { 0.2 } else { 0.0 };
                scored.push((sem + lex, file, section, text));
            }
        }
    }
    if scored.is_empty() { return serde_json::json!({"error": "该范围无入库语料块"}); }
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    serde_json::json!({"scope": tag, "hits": scored.into_iter().take(top)
        .map(|(sc, file, section, text)| serde_json::json!({"file": file, "section": section,
            "score": (sc*100.0).round()/100.0,
            "excerpt": text.chars().take(300).collect::<String>()}))
        .collect::<Vec<_>>()})
}

/// 工具→目录能力映射（运行期最小权限校验用；finish 不占能力位恒可用）
/// ═══ （ 三批）：Agent 文件工作区 ═══
/// 工作区路径解析（可测）：拒绝绝对路径/..//反斜杠逃逸；规范化后必须落在 base 内
pub(crate) fn agent_ws_path(base: &str, rel: &str) -> Result<std::path::PathBuf, String> {
    let rel = rel.trim().trim_start_matches('/');
    if rel.is_empty() { return Err("文件名必填".into()); }
    if rel.contains("..") || rel.contains('\\') || rel.starts_with('/') {
        return Err(format!("非法路径 {rel:?}（禁 .. 与绝对/反斜杠路径）"));
    }
    let basep = std::path::PathBuf::from(base);
    let full = basep.join(rel);
    let canon_base = basep.canonicalize().map_err(|e| format!("工作区不可用: {e}"))?;
    // 父目录可能尚不存在：逐级 canonicalize 已存在的最深前缀再拼接校验
    let mut canon = full.clone();
    while !canon.exists() {
        canon = canon.parent().ok_or_else(|| "路径解析失败".to_string())?.to_path_buf();
    }
    let canon = canon.canonicalize().map_err(|e| format!("路径解析失败: {e}"))?;
    if !canon.starts_with(&canon_base) { return Err(format!("路径逃逸工作区: {rel:?}")); }
    Ok(full)
}

pub(crate) fn agent_ws_write(base: &str, rel: &str, content: &str) -> Result<serde_json::Value, String> {
    let full = agent_ws_path(base, rel)?;
    if let Some(dir) = full.parent() { std::fs::create_dir_all(dir).map_err(|e| e.to_string())?; }
    std::fs::write(&full, content).map_err(|e| format!("写入失败: {e}"))?;
    Ok(serde_json::json!({"ok": true, "file": rel, "bytes": content.len()}))
}

pub(crate) fn agent_ws_read(base: &str, rel: &str) -> Result<serde_json::Value, String> {
    let full = agent_ws_path(base, rel)?;
    let text = std::fs::read_to_string(&full).map_err(|e| format!("读取失败: {e}"))?;
    Ok(serde_json::json!({"file": rel, "content": text}))
}

pub(crate) fn agent_ws_list(base: &str) -> serde_json::Value {
    let mut files: Vec<serde_json::Value> = vec![];
    let stack = vec![std::path::PathBuf::from(base)];
    let mut dirs = stack;
    while let Some(dir) = dirs.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() { dirs.push(p); continue; }
            let rel = p.strip_prefix(base).map(|x| x.to_string_lossy().to_string())
                .unwrap_or_else(|_| p.to_string_lossy().to_string());
            files.push(serde_json::json!({"file": rel, "bytes": e.metadata().map(|m| m.len()).unwrap_or(0)}));
        }
    }
    files.sort_by(|a, b| a["file"].as_str().unwrap_or_default().cmp(b["file"].as_str().unwrap_or_default()));
    serde_json::json!({"files": files, "count": files.len()})
}

/// 导出包条目收集（轨迹+产物文件；可测）
pub(crate) fn agent_export_entries(steps_json: &str, ws_dir: &str) -> Vec<(String, Vec<u8>)> {
    let mut out = vec![("trace.json".into(), steps_json.as_bytes().to_vec())];
    if let Ok(rd) = std::fs::read_dir(ws_dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_file() {
                if let Ok(b) = std::fs::read(&p) {
                    out.push((format!("files/{}", e.file_name().to_string_lossy()), b));
                }
            }
        }
    }
    out
}

pub(crate) fn agent_tool_cap(tool: &str) -> Option<&'static str> {
    match tool {
        "memory_search" => Some("search"),
        "kg_neighbors" => Some("graph"),
        "threads_search" => Some("threads"),
        "sources_search" => Some("sources"),
        "remember" => Some("remember"),
        "read_file" | "write_file" | "list_files" => Some("files"),
        _ => None,
    }
}

/// v2·remember 写回：Agent 结论落工作记忆（memory.db 真相源 + kernel.db 检索面，双库同 remote_drafts 口径）。
/// 同日同空间同标题去重——防定时任务一天反复落同名记忆；跨天放行（周报每天内容本就不同）。
/// 核心入参双连接（可测不碰运行库）；溯源 source_ref=agent-run:{run_id}。
pub(crate) fn agent_remember_insert(mc: &Connection, kc: &Connection, title: &str, content: &str,
    labels: &str, space: &str, run_id: &str, today: &str) -> Result<String, String> {
    let title = title.trim();
    let content = content.trim();
    if title.is_empty() || content.is_empty() { return Err("title/content 必填".into()); }
    if title.chars().count() > 120 || content.chars().count() > 4000 {
        return Err("title≤120 字、content≤4000 字".into());
    }
    let dup: Option<String> = mc.query_row(
        "SELECT id FROM memories WHERE space_id=? AND title=? AND status='active' AND created_at>=?",
        rusqlite::params![space, title, today], |r| r.get(0)).inspect_err(qr_noise).ok();
    if let Some(id) = dup { return Err(format!("同日已有同名记忆 {id}，请换标题或直接 finish")); }
    let mid = format!("mem_{}", &uuid_v4().replace('-', "")[..20]);
    let labels_out = if labels.trim().is_empty() { "agent".to_string() } else { format!("{},agent", labels.trim()) };
    mc.execute(
        "INSERT INTO memories(id,title,content,type,importance,labels,source_ref,created_at,
            status,owner,claim_status,space_id)
         VALUES(?,?,?,?,?,?,?,?, 'active', ?, 'unverified', ?)",
        rusqlite::params![mid, title, content, "note", 0.5, labels_out,
            format!("agent-run:{run_id}"), now_utc(), "agent", space])
        .map_err(|e| format!("memory.db 写入失败: {e}"))?;
    // kernel 检索面：gguf 在位即嵌入（refresh 对账不删非 python 行；不在位则先 NULL 向量，refresh 补）
    // 坏 gguf 装载失败 → 同款 NULL 向量降级 + warn（原 load panic；
    // 真相源行已写，检索面缺向量可由 refresh 补，不应整条 remember 报失败）
    let vec: Option<Vec<u8>> = if Path::new(&gguf_path()).exists() {
        let v = {
            let mut guard = shared_embedder().lock().unwrap_or_else(|e| e.into_inner());  // 0.6.133 F-中2：锁毒化容忍（obs.rs 全库范式）
            if guard.is_none() { *guard = Embedder::load().ok(); }
            guard.as_mut().map(|e| vec_to_blob(&e.embed(&[content.to_string()]).remove(0)))
        };
        if v.is_none() {
            log_event("warn", "agent",
                &format!("remember {mid} 检索面嵌入降级 NULL 向量（嵌入器装载失败）"));
        }
        v
    } else { None };
    kc.execute(
        "INSERT INTO memories(id,title,content,type,importance,labels,status,vector,origin,space_id,rev)
         VALUES(?,?,?,?,?,?,'active',?,'agent',?,1)",
        rusqlite::params![mid, title, content, "note", 0.5, labels_out, vec, space])
        .map_err(|e| format!("kernel.db 写入失败: {e}"))?;
    Ok(mid)
}

/// remember 工具壳：开生产双库调核心（核心可测，壳不可测）
pub(crate) fn agent_tool_remember(title: &str, content: &str, labels: &str, space: &str, run_id: &str) -> serde_json::Value {
    let today = now_utc()[..10].to_string();
    let mc = match mem_db_raw() { Ok(c) => c, Err(e) => return serde_json::json!({"error": format!("memory.db 不可达: {e}")}) };
    let kc = match Connection::open(&kernel_db()) { Ok(c) => c, Err(e) => return serde_json::json!({"error": format!("kernel.db 不可达: {e}")}) };
    match agent_remember_insert(&mc, &kc, title, content, labels, space, run_id, &today) {
        Ok(mid) => serde_json::json!({"ok": true, "id": mid, "note": "已存入工作记忆（type=note, labels 含 agent）"}),
        Err(e) => serde_json::json!({"error": e}),
    }
}

/// 系统提示按已授权工具动态生成：未授权工具不出现在协议说明里（LLM 无从调用）
pub(crate) fn agent_sys_prompt(tools: &[String]) -> String {
    // 授权 files 能力时补充文件工具协议说明
    let has = |cap: &str| tools.iter().any(|t| t == cap);
    let mut acts = vec![];
    if has("search") { acts.push(r#"{"tool":"memory_search","args":{"query":"...","top_n":5}} 检索工作记忆"#.to_string()); }
    if has("graph") { acts.push(r#"{"tool":"kg_neighbors","args":{"entity":"..."}} 查图谱邻居"#.to_string()); }
    if has("threads") { acts.push(r#"{"tool":"threads_search","args":{"query":"...","top_n":5}} 检索会话记录语料"#.to_string()); }
    if has("sources") { acts.push(r#"{"tool":"sources_search","args":{"query":"...","top_n":5}} 检索资料源文档"#.to_string()); }
    if has("remember") { acts.push(r#"{"tool":"remember","args":{"title":"...","content":"...","labels":"..."}} 把结论存入工作记忆（结论定型时用，同日同名会被拒）"#.to_string()); }
    // files 分支缺失——S5 冒烟观测表明授权任务落入「未授权任何工具」直接 finish
    if has("files") { acts.push(r#"{"tool":"write_file","args":{"path":"相对工作区的文件名","content":"..."}} 写文件到本任务工作区；{"tool":"list_files","args":{}} 列工作区文件"#.to_string()); }
    if acts.is_empty() { acts.push("（本任务未授权任何检索工具，请基于目标直接 finish）".to_string()); }
    format!("你是 Shutong Agent 执行器，负责完成给定目标。\
        每轮只输出一个 JSON 对象，不要输出任何其他文字或代码块标记。可选动作：\
        {}；{{\"finish\":\"最终结论\"}} 信息足够或无法推进时立即结束。", acts.join("；"))
}

/// C-：agent 执行线程 panic 防护——裸 spawn 的线程 panic 后 agent_runs 永远停在
/// running，调度去重（status IN queued/running）会永久跳过该任务。统一走此入口：
/// catch_unwind 殉职前兜底写 failed；三处 spawn 点共用。
pub(crate) fn agent_execute_run_guarded(run_id: String, task_id: String) {
    let rid = run_id.clone();
    if let Err(p) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
        || agent_execute_run(run_id, task_id))) {
        let detail = p.downcast_ref::<&str>().map(|s| s.to_string())
            .or_else(|| p.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "未知 panic".into());
        let brief: String = detail.chars().take(200).collect();
        eprintln!("[agent] run {rid} panic: {brief}");
        if let Ok(c) = Connection::open(kernel_db()) {
            let _ = c.execute(
                "UPDATE agent_runs SET status='failed', phase='panic', stop_reason=?, finished_at=? WHERE id=? AND status='running'",
                rusqlite::params![format!("panic: {brief}"), now_utc(), rid]);
        }
    }
}

/// C-C2 配套：agent_runs 僵尸收割——线程殉职/进程重启都留 running 行堵死调度；
/// 启动时把 running 超 1 小时（远超单轮 max_steps×预算的正常窗口）的行标 failed。
pub(crate) fn agent_runs_reap_stale() {
    let Ok(c) = Connection::open(kernel_db()) else { return };
    init_agent_schema(&c);
    let cutoff = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
    if let Ok(n) = c.execute(
        "UPDATE agent_runs SET status='failed', phase='reaped', stop_reason='启动收割：running 超时', finished_at=? WHERE status='running' AND started_at!='' AND started_at<?",
        rusqlite::params![now_utc(), cutoff]) {
        if n > 0 { eprintln!("[agent] 收割超时 running 的 agent_runs {n} 行"); }
    }
}

/// 执行一个 run（后台线程）：queued→running→done/failed。所有落库 best-effort 但状态必须终结。
pub(crate) fn agent_execute_run(run_id: String, task_id: String) {
    // token 归因读数：automation_usage 按 run_id 求和（finish 时回写 run 行，否则 tokens 恒 0）
    let run_tokens = |rid: &str| -> i64 {
        Connection::open(kernel_db()).ok().and_then(|c| c.query_row(
            "SELECT COALESCE(SUM(tokens),0) FROM automation_usage WHERE run_id=?", [rid],
            |r| r.get(0)).inspect_err(qr_noise).ok()).unwrap_or(0)
    };
    let finish = |status: &str, phase: &str, reason: &str, steps: i64, calls: &str| {
        if let Ok(c) = Connection::open(kernel_db()) {
            let _ = c.execute(
                "UPDATE agent_runs SET status=?, phase=?, stop_reason=?, steps=?, tool_calls_json=?, tokens=?, finished_at=? WHERE id=?",
                rusqlite::params![status, phase, reason, steps, calls, run_tokens(&run_id), now_utc(), run_id]);
        }
    };
    let Ok(kconn) = Connection::open(kernel_db()) else {
        finish("failed", "open_db", "kernel.db 不可达", 0, "[]"); return;
    };
    init_agent_schema(&kconn);
    let task: Option<(String, String, i64, i64, i64, String, String)> = kconn.query_row(
        "SELECT goal, COALESCE(space_id,'default'), max_steps, budget_1h_tokens, budget_24h_tokens, tools_json, workspace_dir FROM agent_tasks WHERE id=?",
        [&task_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?))).inspect_err(qr_noise).ok();
    let Some((goal_live, space, max_steps_raw, budget_1h_live, budget_24h_live, tools_json_live, ws_dir)) = task else {
        finish("failed", "load_task", "任务不存在", 0, "[]"); return;
    };
    // L-中6：run 所属计划的冻结授权与配方生效——快照齐全按快照跑（扩权需新
    // 版本计划）；旧快照（{} / 缺字段）逐字段回退活体任务，行为与 前一致。
    let (recipe_json, auth_json): (String, String) = kconn.query_row(
        "SELECT COALESCE(p.context_recipe_json,'[]'), COALESCE(p.authority_snapshot,'{}') \
         FROM agent_plans p JOIN agent_runs rn ON rn.plan_id=p.id WHERE rn.id=?",
        [&run_id], |r| Ok((r.get(0)?, r.get(1)?))).inspect_err(qr_noise)
        .unwrap_or_else(|_| ("[]".into(), "{}".into()));
    let auth: serde_json::Value = serde_json::from_str(&auth_json).unwrap_or(serde_json::json!({}));
    let goal = auth["goal"].as_str().filter(|s| !s.trim().is_empty())
        .map(String::from).unwrap_or(goal_live);
    let budget_1h = auth["budget_1h_tokens"].as_i64().unwrap_or(budget_1h_live);
    let budget_24h_effective = || auth["budget_24h_tokens"].as_i64().unwrap_or(budget_24h_live);
    let tools_live: Vec<String> = serde_json::from_str::<Vec<String>>(&tools_json_live).unwrap_or_default();
    let tools: Vec<String> = auth["tools"].as_array().map(|a| a.iter()
        .filter_map(|v| v.as_str().map(String::from)).collect())
        .filter(|v: &Vec<String>| !v.is_empty()).unwrap_or(tools_live);
    let max_steps_raw = auth["max_steps"].as_i64().unwrap_or(max_steps_raw);
    // 工作区=任务指定目录或 run 专属目录（data/agent_runs/<run_id>/），提前建好
    let ws_base = if ws_dir.trim().is_empty() { data_file(&format!("agent_runs/{run_id}")) } else { ws_dir.trim().to_string() };
    let _ = std::fs::create_dir_all(&ws_base);
    let sys = agent_sys_prompt(&tools);
    let max_steps = max_steps_raw.clamp(1, 16);
    // token 归因：本线程所有 llm 调用入账挂 run_id（automatic 通道），预算闸可查
    NATIVE_AUTOMATION_CONTEXT.with(|slot| *slot.borrow_mut() = Some((run_id.clone(), "automatic".into())));
    let _ = kconn.execute("UPDATE agent_runs SET status='running', phase='execute', started_at=? WHERE id=?",
        rusqlite::params![now_utc(), run_id]);
    // 上下文种子——配方逐条注入：
    // graph:实体 走图谱邻居，其余条目按检索词跑 memory_search；无配方回退目标直检。
    let recipe: Vec<String> = serde_json::from_str::<Vec<String>>(&recipe_json)
        .unwrap_or_default().into_iter()
        .map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    let mut history = if recipe.is_empty() {
        format!("初始上下文（memory_search(目标)）：\n{}",
            agent_tool_memory_search(&goal, 5, &space))
    } else {
        let parts: Vec<String> = recipe.iter().take(6).map(|entry| {
            if let Some(ent) = entry.strip_prefix("graph:") {
                format!("[graph:{ent}]\n{}", agent_tool_kg_neighbors(ent))
            } else {
                format!("[search:{entry}]\n{}", agent_tool_memory_search(entry, 5, &space))
            }
        }).collect();
        format!("初始上下文（按计划配方）：\n{}", parts.join("\n\n"))
    };
    let mut calls: Vec<serde_json::Value> = vec![];
    let mut steps = 0i64;
    // 单 run 有效上限——任务双预算取较小正值（单轮不应吃掉整段预算），全零时
    // 落缺省（ST_AGENT_RUN_TOKENS > config agent_run_tokens > 200k；0=不限），
    // 保证「智能体任务都受 token 总量控制」无裸奔态
    let run_cap = agent_run_cap(budget_1h, budget_24h_effective());
    loop {
        if steps >= max_steps { finish("done", "executed", "max_steps_reached", steps, &serde_json::to_string(&calls).unwrap_or_else(|_| "[]".into())); return; }
        if run_cap > 0 && run_tokens(&run_id) >= run_cap {
            finish("done", "executed", "budget_exhausted", steps, &serde_json::to_string(&calls).unwrap_or_else(|_| "[]".into())); return;
        }
        let prompt = format!("目标：{goal}\n\n已有信息：\n{history}\n\n下一步：只输出一个 JSON 动作（协议见系统说明）。");
        // 池触顶不弃窗口——run 中途撞全局日池时顺延计划 30min 由调度器补跑，
        // 本 run 以 deferred 收尾留痕（而非 llm_unavailable 假象+整周窗口丢失）。
        // 手动 run 也带 plan_id——原无条件覆写 next_run_at 会把
        // weekly 计划相位改成 +30min；顺延只对 scheduler 触发的 run 生效，手动 run
        // 只 finish 留痕不动计划。
        if let Some(reason) = crate::auth::automatic_daily_verdict(
            crate::auth::automatic_daily_cap(), crate::auth::automatic_day_used()) {
            let retry_at = (chrono::Utc::now() + chrono::Duration::minutes(30)).to_rfc3339();
            if let Ok((plid, origin)) = kconn.query_row::<(String, String), _, _>(
                "SELECT COALESCE(plan_id,''), COALESCE(origin,'') FROM agent_runs WHERE id=?",
                [&run_id], |r| Ok((r.get(0)?, r.get(1)?))) {
                if origin == "scheduler" && !plid.is_empty() {
                    let _ = kconn.execute("UPDATE agent_plans SET next_run_at=? WHERE id=?",
                        rusqlite::params![retry_at, plid]);
                }
            }
            finish("done", "executed", &format!("deferred: {reason}（30min 后补跑）"),
                steps, &serde_json::to_string(&calls).unwrap_or_else(|_| "[]".into()));
            return;
        }
        let Some(reply) = llm_chat_as(&sys, &prompt, 2000, "agent") else {
            finish("failed", "llm_unavailable", "LLM 全链不可用", steps, &serde_json::to_string(&calls).unwrap_or_else(|_| "[]".into())); return;
        };
        steps += 1;
        match agent_parse_action(&reply) {
            AgentAction::Finish(answer) => {
                calls.push(serde_json::json!({"step": steps, "finish": answer}));
                finish("done", "executed", "finished", steps, &serde_json::to_string(&calls).unwrap_or_else(|_| "[]".into()));
                return;
            }
            AgentAction::Tool(name, args) => {
                // 运行期最小权限：未授权能力拒执行（轨迹可见），finish 不占能力位
                let denied = agent_tool_cap(&name).map(|cap| !tools.iter().any(|t| t == cap));
                let result = if denied == Some(true) {
                    serde_json::json!({"error": format!("工具 {name} 未授权（任务工具集：{}）", tools.join("/"))})
                } else {
                    match name.as_str() {
                        "memory_search" => {
                            let q = args["query"].as_str().unwrap_or_default().to_string();
                            let n = args["top_n"].as_u64().unwrap_or(5) as usize;
                            agent_tool_memory_search(&q, n, &space)
                        }
                        "kg_neighbors" => agent_tool_kg_neighbors(args["entity"].as_str().unwrap_or_default()),
                        "threads_search" => {
                            let q = args["query"].as_str().unwrap_or_default().to_string();
                            let n = args["top_n"].as_u64().unwrap_or(5) as usize;
                            agent_tool_corpus_search(&q, n, "threads")
                        }
                        "sources_search" => {
                            let q = args["query"].as_str().unwrap_or_default().to_string();
                            let n = args["top_n"].as_u64().unwrap_or(5) as usize;
                            agent_tool_corpus_search(&q, n, "sources")
                        }
                        "remember" => agent_tool_remember(
                            args["title"].as_str().unwrap_or_default(),
                            args["content"].as_str().unwrap_or_default(),
                            args["labels"].as_str().unwrap_or_default(),
                            &space, &run_id),
                        // S5 文件工作区三工具（能力位 files）
                        "write_file" => agent_ws_write(&ws_base,
                            args["file"].as_str().unwrap_or_default(),
                            args["content"].as_str().unwrap_or_default()).unwrap_or_else(|e| serde_json::json!({"error": e})),
                        "read_file" => agent_ws_read(&ws_base,
                            args["file"].as_str().unwrap_or_default()).unwrap_or_else(|e| serde_json::json!({"error": e})),
                        "list_files" => agent_ws_list(&ws_base),
                        other => serde_json::json!({"error": format!("未知工具 {other}，可用：memory_search/kg_neighbors/threads_search/sources_search/remember/read_file/write_file/list_files/finish")}),
                    }
                };
                calls.push(serde_json::json!({"step": steps, "tool": name, "result_head":
                    result.to_string().chars().take(300).collect::<String>()}));
                history.push_str(&format!("\n[步骤{steps}] {name} → {}",
                    result.to_string().chars().take(1500).collect::<String>()));
            }
            AgentAction::Invalid => {
                history.push_str(&format!("\n[步骤{steps}] 上一轮输出无法解析为 JSON 动作，请严格只输出一个 JSON 对象。"));
                calls.push(serde_json::json!({"step": steps, "invalid": reply.chars().take(200).collect::<String>()}));
            }
        }
    }
}

// ═══ Agent 执行器 v2：计划调度触发（plan.schedule 到点自动开跑，与手动 run 同一校验链口径）═══
/// 任务级预算门（手动 run / 计划调度共用），返回 (原因, 已耗, 预算)。
/// 口径：llm_usage 按 run→task 归因，1h/24h 滚动窗口实耗 vs agent_tasks 列；limit<=0 不设限。
/// 旧调度路径曾把 task_id 传给 automatic_budget_block（查 automation_definitions）恒放行。
pub(crate) fn task_budget_block(conn: &Connection, task_id: &str) -> Option<(&'static str, i64, i64)> {
    let (b1, b24): (i64, i64) = conn.query_row(
        "SELECT budget_1h_tokens, budget_24h_tokens FROM agent_tasks WHERE id=?",
        [task_id], |r| Ok((r.get(0)?, r.get(1)?))).inspect_err(qr_noise).ok()?;
    // cutoff 原用 datetime('now','-1 hour')——产生空格分隔格式
    // 而 ts 是 now_utc 的 RFC3339 T 格式；字典序 'T'(0x54)>
    // ' '(0x20)，同日行恒命中 → 1h 窗口实际=UTC 当日全天，预算顺延补跑失效。
    // cutoff 改参数化 RFC3339（auth.rs token_window_used 同款），字符串比较即时间比较。
    let used = |hours: i64| -> i64 {
        let cutoff = (chrono::Utc::now() - chrono::Duration::hours(hours))
            .format("%Y-%m-%dT%H:%M:%S+00:00").to_string();
        conn.query_row(
            "SELECT COALESCE(SUM(u.tokens_in + u.tokens_out),0) FROM llm_usage u \
             JOIN agent_runs r ON u.run_id=r.id WHERE r.task_id=? AND u.ts >= ?",
            rusqlite::params![task_id, cutoff], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0)
    };
    if b1 > 0 { let u = used(1); if u >= b1 { return Some(("budget_1h_exceeded", u, b1)); } }
    if b24 > 0 { let u = used(24); if u >= b24 { return Some(("budget_24h_exceeded", u, b24)); } }
    None
}

/// agent 单 run 有效 token 上限（纯函数）——任务双预算取较小正值；
/// 全零回落缺省闸（ST_AGENT_RUN_TOKENS > config agent_run_tokens > 200k），显式 0 关缺省。
fn agent_run_cap(b1: i64, b24: i64) -> i64 {
    let positives = [b1, b24].iter().filter(|v| **v > 0).copied().collect::<Vec<_>>();
    if !positives.is_empty() { return *positives.iter().min().unwrap(); }
    if let Ok(v) = std::env::var("ST_AGENT_RUN_TOKENS") {
        if let Ok(n) = v.trim().parse::<i64>() { return n; }
    }
    crate::auth::read_config()["agent_run_tokens"].as_i64().unwrap_or(200_000)
}

/// 到点计划扫描核心（可测）：due 判定用解析后的 DateTime 比（next_run_at 是 +08:00 RFC3339、
/// now_utc 是 +00:00，字符串直比会错）；每 tick 限 5 条防风暴；漏掉的窗口只补跑一次
/// （next_run_at 以 now 为基准前进，不追历史）。返回已落库的 (run_id, task_id) 供调用方起线程。
pub(crate) fn agent_scheduler_tick_on(conn: &Connection, qconn: Option<&Connection>,
    now: chrono::DateTime<chrono::Utc>) -> Vec<(String, String)> {
    let now_s = now.to_rfc3339();
    let due: Vec<(String, String, i64, String)> = {
        let mut out = vec![];
        // 筛 schedule 非空 + active 任务 + ready 计划，解析失败/过期格式直接跳过（不 panic）
        if let Ok(mut st) = conn.prepare(
            "SELECT p.id,p.task_id,p.version,p.next_run_at FROM agent_plans p
             JOIN agent_tasks t ON t.id=p.task_id
             WHERE p.status='ready' AND p.schedule!='' AND p.next_run_at!='' AND t.status='active'") {
            // C-：query_map 处原为裸 unwrap——库锁竞争/连接失效会 panic 且直接杀死
            // 调度线程（agent_scheduler_loop 的 for 循环无人兜底），所有到点计划全停。
            // 改 match：失败 log 留痕后 out 保持空（本轮 tick 跳过），30s 后下一 tick 自愈。
            match st.query_map([], |r| Ok((
                r.get::<_,String>(0)?, r.get::<_,String>(1)?,
                r.get::<_,i64>(2)?, r.get::<_,String>(3)?))) {
                Ok(rows) => {
                    for r in rows.filter_map(row_ok) {
                        let Ok(at) = chrono::DateTime::parse_from_rfc3339(&r.3) else { continue };
                        if at.with_timezone(&chrono::Utc) <= now { out.push(r); }
                    }
                }
                Err(e) => log_event("warn", "agent",
                    &format!("agent 计划扫描 query_map 失败，本轮 tick 跳过（下轮自愈）: {e}")),
            }
        }
        out
    };
    let mut spawned = vec![];
    for (plan_id, task_id, plan_version, _old_at) in due.into_iter().take(5) {
        // next_run_at 无论是否真跑都先前进（预算/去重跳过时不追发，防到点风暴）
        let (sched,): (String,) = match conn.query_row(
            "SELECT schedule FROM agent_plans WHERE id=?", [&plan_id], |r| Ok((r.get(0)?,))) {
            Ok(v) => v, Err(_) => continue };
        // 加固：语法解析失败的计划跳过本 tick——否则 next_run_at 永不前进，
        // 到点后每个 tick 复燃（run 一结束就重触发，30s 一轮烧预算）
        match schedule_next_at(&sched, "Asia/Shanghai", now) {
            Ok(next) => {
                conn.execute("UPDATE agent_plans SET next_run_at=? WHERE id=?",
                    rusqlite::params![next, plan_id]).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
            }
            Err(e) => {
                log_event("warn", "agent", &format!("计划 {plan_id} schedule 无法解析（{sched}）：{e}，跳过"));
                continue;
            }
        }
        // 去重：同任务已有 queued/running 的 run 不再触发
        let inflight: i64 = conn.query_row(
            "SELECT COUNT(*) FROM agent_runs WHERE task_id=? AND status IN ('queued','running')",
            [&task_id], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
        if inflight > 0 { continue; }
        // 预算门
        // 预算拦 ≠ 丢窗口——上面已把 next_run_at 前进到下个周期（周报=下周），
        // 一次超支就把整周窗口丢掉违背「下一次要继续执行」。改为顺延 30min 重试：
        // 1h/24h 是滚动窗口、日池按日历日，最迟 24h 内释放，释放后自动补跑本轮。
        // 重试只是查一次账零 token 成本；inflight 跳过不适用（那是真有 run 在跑）。
        let deferred: Option<String> = qconn.and_then(|c| task_budget_block(c, &task_id))
            .map(|(reason, used, budget)| format!("任务预算 {reason}（已耗 {used}/{budget}）"))
            .or_else(|| crate::auth::automatic_daily_verdict(
                crate::auth::automatic_daily_cap(), crate::auth::automatic_day_used())
                .map(|r| format!("全局池：{r}")));
        if let Some(reason) = deferred {
            let retry_at = (now + chrono::Duration::minutes(30)).to_rfc3339();
            conn.execute("UPDATE agent_plans SET next_run_at=? WHERE id=?",
                rusqlite::params![retry_at, plan_id]).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
            log_event("warn", "agent", &format!(
                "[agent-sched] {task_id} 到点但预算未开（{reason}），顺延 30min 重试（窗口不丢，释放后补跑）"));
            continue;
        }
        let run_id = format!("arun_{}", &uuid_v4()[..12]);
        let n = conn.execute(
            "INSERT INTO agent_runs(id,task_id,plan_id,plan_version,status,phase,tokens,steps,
               tool_calls_json,stop_reason,started_at,finished_at,origin)
             VALUES(?,?,?,?,'queued','scheduled',0,0,'[]','',?,'','scheduler')",
            rusqlite::params![run_id, task_id, plan_id, plan_version, now_s]).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).unwrap_or(0);
        if n == 0 { continue; }
        eprintln!("[agent-sched] {task_id} 计划 v{plan_version} 到点触发 → {run_id}");
        spawned.push((run_id, task_id));
    }
    spawned
}

// ═══ 尾项：AI 解读回放——图谱实体解读接入 Agent 执行器（复用 tool_calls 轨迹与 run 归因）═══
/// 临时任务容器：status='archived'（调度器只挑 active，永不自动跑；纯 goal 载体）
pub(crate) fn graph_interpret_setup(conn: &Connection, entity: &str) -> Result<(String, String), String> {
    let entity = entity.trim();
    if entity.is_empty() || entity.chars().count() > 80 { return Err("entity 必填（≤80 字）".into()); }
    init_agent_schema(conn);
    let task_id = format!("task_gi_{}", &uuid_v4()[..10]);
    let goal = format!("解读图谱实体「{entity}」：先用 kg_neighbors 取它的邻居关系（类型/描述/权重），\
        归纳该实体在业务图谱中的角色、关键关系与值得注意的模式；信息足够即 finish，输出简洁解读（≤200 字，中文）。");
    conn.execute(
        "INSERT INTO agent_tasks(id,title,goal,space_id,model_slot,tools_json,workspace_dir,
           budget_1h_tokens,budget_24h_tokens,max_steps,status,created_at,updated_at)
         VALUES(?,?,?,'default','local','[\"graph\",\"search\"]','',0,0,6,'archived',?,?)",
        rusqlite::params![task_id, format!("图谱解读：{entity}"), goal, now_utc(), now_utc()])
        .map_err(|e| e.to_string())?;
    let plan_id = format!("plan_gi_{}", &uuid_v4()[..10]);
    conn.execute(
        "INSERT INTO agent_plans(id,task_id,version,schedule,context_recipe_json,authority_snapshot,status,next_run_at,created_at)
         VALUES(?,?,1,'','[\"graph\"]','{}','ready','',?)",
        rusqlite::params![plan_id, task_id, now_utc()]).map_err(|e| e.to_string())?;
    let run_id = format!("arun_{}", &uuid_v4()[..12]);
    conn.execute(
        "INSERT INTO agent_runs(id,task_id,plan_id,plan_version,status,phase,tokens,steps,
           tool_calls_json,stop_reason,started_at,finished_at,origin)
         VALUES(?,?,?,1,'queued','graph_interpret',0,0,'[]','',?,'','graph_interpret')",
        rusqlite::params![run_id, task_id, plan_id, now_utc()])
        .map_err(|e| e.to_string())?;
    Ok((run_id, task_id))
}

pub(crate) fn agent_scheduler_loop() {
    eprintln!("[agent-sched] 调度器启动（30s 轮询 ready 计划）");
    loop {
        std::thread::sleep(std::time::Duration::from_secs(30));
        let Ok(conn) = Connection::open(&kernel_db()) else { continue };
        init_agent_schema(&conn);
        let qconn = Connection::open(kernel_db()).ok();
        for (run_id, task_id) in agent_scheduler_tick_on(&conn, qconn.as_ref(), chrono::Utc::now()) {
            std::thread::spawn(move || agent_execute_run_guarded(run_id, task_id));
        }
    }
}

pub(crate) fn llm_chat(system: &str, user: &str, max_tokens: i64) -> Option<String> {
    llm_chat_as(system, user, max_tokens, "kernel_sync")
}

// ═══ 输入学习编排·源索引后的有界记忆提炼（价值门控+双库溯源）═══
/// 候选解析+价值门控（纯函数）：LLM 输出 [{title,content,value}] → 只留 high/medium（≤3 条）
pub(crate) fn distill_gate(cands: &serde_json::Value) -> (Vec<(String, String)>, usize) {
    let mut kept = vec![];
    let mut dropped = 0usize;
    for c in cands.as_array().unwrap_or(&vec![]) {
        let title = c["title"].as_str().unwrap_or_default().trim().to_string();
        let content = c["content"].as_str().unwrap_or_default().trim().to_string();
        let value = c["value"].as_str().unwrap_or_default().trim().to_lowercase();
        if title.is_empty() || content.is_empty() { dropped += 1; continue; }
        if value == "high" || value == "medium" {
            if kept.len() < 3 {
                kept.push((format!("{}. {}", value, title)
                    .replacen("high. ", "★ ", 1).replacen("medium. ", "· ", 1), content));
            } else { dropped += 1; }   // 有效但超上限：同样计入 dropped（候选-保留=放弃）
        } else { dropped += 1; }
    }
    (kept, dropped)
}

// ═══ 增强项：提炼出口去重——价值门控之后的判重计划（纯函数）═══
/// 同来源最近邻余弦 ≥ 此值且未命中系列守卫 → 判重丢弃（保守值，P0 定标后维护者）
pub(crate) const DISTILL_DUP_DROP: f32 = 0.97;
/// 同次调用内两条候选余弦 ≥ 此值 → 后者判重丢弃
pub(crate) const DISTILL_IN_CALL_DUP: f32 = 0.97;
/// 跨来源最近邻余弦 ≥ 此值 → 只进 similar 记录（不丢弃、不建链接）
pub(crate) const DISTILL_SIMILAR: f32 = 0.94;
/// 同来源判重的「更丰富」豁免：候选正文（归一化空白后字符数）比现有那条长出 15% 以上
/// → 不丢弃照常入库（P0 定标：同来源判重结果里 13% 是新候选多带细节，直接丢会丢细节）
pub(crate) const DISTILL_RICHER_RATIO: f32 = 1.15;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DistillDupKind {
    /// 正文（归一化空白后）全同
    Exact,
    /// 与同次调用内先保留的候选近重复
    InCall,
    /// 与同来源现有活跃记忆近重复
    SameSource,
}

impl DistillDupKind {
    fn as_str(self) -> &'static str {
        match self {
            DistillDupKind::Exact => "exact",
            DistillDupKind::InCall => "in_call",
            DistillDupKind::SameSource => "same_source",
        }
    }
}

/// 现有活跃记忆（检索面镜像取 id/标题/正文/向量，真相源 source_ref 定是否同来源）
pub(crate) struct DistillExisting {
    pub id: String,
    pub title: String,
    pub content: String,
    pub same_source: bool,
    pub vec: Option<Vec<f32>>,
}

pub(crate) struct DistillDropped {
    pub idx: usize,
    pub kind: DistillDupKind,
    pub sim: Option<f32>,
    /// 命中对象：同次调用内为 `cand:<先保留候选下标>`，既有记忆为其 id
    pub kept_id: Option<String>,
}

pub(crate) struct DistillSimilar {
    pub idx: usize,
    pub other_id: String,
    pub sim: f32,
}

pub(crate) struct DistillPlan {
    pub keep: Vec<usize>,
    pub dropped: Vec<DistillDropped>,
    pub similar: Vec<DistillSimilar>,
}

/// 归一化空白：所有连续空白折成单个空格
fn distill_norm_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 剥掉价值门控加在标题前的 `★ ` / `· ` 前缀：系列守卫的「日期开头」规则要求
/// 日期在第 0 位，带前缀时对提炼笔记永不命中。
pub(crate) fn distill_strip_gate_prefix(title: &str) -> &str {
    title.strip_prefix("★ ").or_else(|| title.strip_prefix("· ")).unwrap_or(title)
}

/// 「更丰富」判定（纯函数）：new 正文（已归一化）字符数 > old 正文（归一化后）× DISTILL_RICHER_RATIO
pub(crate) fn distill_richer(new_norm: &str, old_raw: &str) -> bool {
    let old_len = distill_norm_ws(old_raw).chars().count();
    old_len > 0 && (new_norm.chars().count() as f32) > (old_len as f32) * DISTILL_RICHER_RATIO
}

/// 增强项 判重计划（纯函数）。候选按序判定，命中即止：
/// ① 同次调用内：与前面某条**已保留**候选正文全同 → exact；余弦 ≥ DISTILL_IN_CALL_DUP → in_call；
/// ② 正文全同：与任一现有活跃记忆正文全同 → exact（kept_id=该记忆）；
/// ③ 同来源判重：同来源现有记忆余弦 ≥ DISTILL_DUP_DROP **且**未命中系列守卫 → same_source；
/// ④ 其余保留；保留者与跨来源最近邻余弦 ≥ DISTILL_SIMILAR → 进 similar（只记录）。
/// 任一方无向量 → 不参与余弦判定；恰等于阈值算命中。
pub(crate) fn distill_dedup_plan(
    cands: &[(String, String)],
    cand_vecs: &[Option<Vec<f32>>],
    existing: &[DistillExisting],
) -> DistillPlan {
    let mut plan = DistillPlan { keep: vec![], dropped: vec![], similar: vec![] };
    let norm: Vec<String> = cands.iter().map(|(_, c)| distill_norm_ws(c)).collect();
    let vec_of = |i: usize| cand_vecs.get(i).and_then(|v| v.as_ref());
    for i in 0..cands.len() {
        let vi = vec_of(i);
        let mut hit: Option<DistillDropped> = None;
        for &j in &plan.keep {
            if norm[i] == norm[j] {
                hit = Some(DistillDropped { idx: i, kind: DistillDupKind::Exact, sim: None,
                    kept_id: Some(format!("cand:{j}")) });
                break;
            }
            if let (Some(a), Some(b)) = (vi, vec_of(j)) {
                let sim = cosine(a, b);
                if sim >= DISTILL_IN_CALL_DUP {
                    hit = Some(DistillDropped { idx: i, kind: DistillDupKind::InCall, sim: Some(sim),
                        kept_id: Some(format!("cand:{j}")) });
                    break;
                }
            }
        }
        if hit.is_none() {
            if let Some(e) = existing.iter().find(|e| norm[i] == distill_norm_ws(&e.content)) {
                hit = Some(DistillDropped { idx: i, kind: DistillDupKind::Exact, sim: None,
                    kept_id: Some(e.id.clone()) });
            }
        }
        if hit.is_none() {
            for e in existing.iter().filter(|e| e.same_source) {
                let (Some(a), Some(b)) = (vi, e.vec.as_ref()) else { continue };
                let sim = cosine(a, b);
                // 系列守卫先过；再到丢弃阈值时比长度——候选明显更长（多带细节）则保留
                if sim >= DISTILL_DUP_DROP
                    && crate::memhealth::health_series_guard(
                        distill_strip_gate_prefix(&cands[i].0), distill_strip_gate_prefix(&e.title)).is_none()
                    && !distill_richer(&norm[i], &e.content)
                {
                    hit = Some(DistillDropped { idx: i, kind: DistillDupKind::SameSource, sim: Some(sim),
                        kept_id: Some(e.id.clone()) });
                    break;
                }
            }
        }
        match hit {
            Some(d) => plan.dropped.push(d),
            None => plan.keep.push(i),
        }
    }
    for &i in &plan.keep {
        let Some(a) = vec_of(i) else { continue };
        let mut best: Option<(&DistillExisting, f32)> = None;
        for e in existing.iter().filter(|e| !e.same_source) {
            let Some(b) = e.vec.as_ref() else { continue };
            let sim = cosine(a, b);
            if sim >= DISTILL_SIMILAR && best.map_or(true, |(_, bsim)| sim > bsim) {
                best = Some((e, sim));
            }
        }
        if let Some((e, sim)) = best {
            plan.similar.push(DistillSimilar { idx: i, other_id: e.id.clone(), sim });
        }
    }
    plan
}

/// 「同来源」判定（增强项，口径同 memhealth:effective_source_key）：lib-distill 的五类
///（session/commit/review/crystal/lib）按类别判同类；`other` 退回文件级（同一文件才算同来源）；
/// 非 lib-distill 来源按 source_independence_key 归一后比较；任一方键为空 → 不同来源。
pub(crate) fn distill_same_source(ref_a: &str, ref_b: &str) -> bool {
    let key = |r: &str| {
        crate::memhealth::lib_distill_source_key(r)
            .or_else(|| crate::memhealth::source_independence_key(r))
            .filter(|k| !k.is_empty())
    };
    matches!((key(ref_a), key(ref_b)), (Some(a), Some(b)) if a == b)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DistillLedgerDecision {
    /// 不动账本（写库失败 / 模型失败 / 带 error / 幂等跳过）
    None,
    /// 有效响应但一条没入库（无长期价值或候选全被判重）→ 落账，内容变化前不再重选
    RecordEmpty,
    /// 有入库 → 清账本行
    ClearLedger,
}

/// 增强项：批链落账判定（纯函数）。既有三种情形语义不变，新增 kept==0 且 dup_all==true
/// 与 gate_kept==0 同款落账（候选全被判重的文件否则每轮都会重选）。
pub(crate) fn distill_ledger_decision(result: &serde_json::Value) -> DistillLedgerDecision {
    use DistillLedgerDecision::*;
    let num = |k: &str| result.get(k).and_then(|v| v.as_i64()).unwrap_or(0);
    let flag = |k: &str| result.get(k).and_then(|v| v.as_bool()) == Some(true);
    if result.get("error").is_some() || flag("llm_failed") {
        return None;
    }
    if num("kept") > 0 {
        return ClearLedger;
    }
    let gate_kept = result.get("gate_kept").and_then(|v| v.as_i64());
    if gate_kept == Some(0) || flag("dup_all") {
        return RecordEmpty;
    }
    None
}

/// 同来源判定用的「现有活跃记忆」加载：检索面镜像取 id/标题/正文/向量（status='active'），
/// 真相源取 source_ref 定是否与本次文件同来源。查询失败（旧夹具缺表缺列）时降级并 warn：
/// 内核库查询失败 → 空清单（不判重）；真相源查询失败 → 仍返回内核库行，但取不到 source_ref
/// 的行一律按「不同来源」处理（只参与正文全同与 similar，不参与同来源判重）。
fn distill_existing_active(mc: &Connection, kc: &Connection, file: &str) -> Vec<DistillExisting> {
    let this_ref = format!("lib-distill:{file}");
    let mut refs: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    if let Err(e) = distill_load_source_refs(mc, &mut refs) {
        log_event("warn", "distill", &format!("提炼 {file} 取现有记忆来源失败（降级：不判同来源）: {e}"));
    }
    let mut out = Vec::new();
    let rows = match distill_load_active_rows(kc) {
        Ok(rows) => rows,
        Err(e) => {
            log_event("warn", "distill", &format!("提炼 {file} 取现有活跃记忆失败（降级：不判重）: {e}"));
            return out;
        }
    };
    for (id, title, content, vec) in rows {
        let sref = refs.get(&id).cloned().unwrap_or_default();
        out.push(DistillExisting {
            id, title, content,
            same_source: distill_same_source(&this_ref, &sref),
            vec: vec.map(|b| blob_to_vec(b.as_slice())),
        });
    }
    out
}

/// 真相源活跃记忆的 id → source_ref
fn distill_load_source_refs(mc: &Connection, refs: &mut std::collections::HashMap<String, String>)
    -> Result<(), rusqlite::Error> {
    let mut st = mc.prepare("SELECT COALESCE(id,''), COALESCE(source_ref,'') FROM memories WHERE status='active'")?;
    let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    for (id, sref) in rows.filter_map(row_ok) { refs.insert(id, sref); }
    Ok(())
}

/// 检索面活跃记忆的 (id, 标题, 正文, 向量 blob)
fn distill_load_active_rows(kc: &Connection)
    -> Result<Vec<(String, String, String, Option<Vec<u8>>)>, rusqlite::Error> {
    let mut st = kc.prepare(
        "SELECT COALESCE(id,''), COALESCE(title,''), COALESCE(content,''), vector FROM memories WHERE status='active'")?;
    let rows = st.query_map([], |r| Ok((
        r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<Vec<u8>>>(3)?)))?;
    Ok(rows.filter_map(row_ok).collect())
}

/// 被丢弃候选落账（原文必须留，否则丢弃后找不回）。表与批链 distill_ledger 同库懒建；
/// 写失败不阻断主流程，warn 留痕。
fn distill_note_dropped(kc: &Connection, file: &str, kept: &[(String, String)], plan: &DistillPlan,
    kept_mid: &[Option<String>]) {
    let init = kc.execute_batch(
        "CREATE TABLE IF NOT EXISTS distill_dropped(id INTEGER PRIMARY KEY, file TEXT, title TEXT,
           content TEXT, kind TEXT, sim REAL, kept_id TEXT, ts TEXT)");
    if let Err(e) = init {
        log_event("warn", "distill", &format!("提炼 {file} 判重账本建表失败: {e}"));
        return;
    }
    for d in &plan.dropped {
        let (title, content) = &kept[d.idx];
        let kind = d.kind.as_str();
        // 同次调用内的 `cand:<下标>` 换成那条候选入库后的真实 mid（稳定 id）；既有记忆的 id 原样
        let kept_id: String = match d.kept_id.as_deref().and_then(|k| k.strip_prefix("cand:")) {
            Some(j) => j.parse::<usize>().ok()
                .and_then(|j| kept_mid.get(j).cloned().flatten())
                .unwrap_or_else(|| d.kept_id.clone().unwrap_or_default()),
            None => d.kept_id.clone().unwrap_or_default(),
        };
        if kc.execute(
            "INSERT INTO distill_dropped(file,title,content,kind,sim,kept_id,ts) VALUES(?,?,?,?,?,?,?)",
            rusqlite::params![file, title, content, kind,
                d.sim.map(f64::from), kept_id, now_utc()]).is_err() {
            log_event("warn", "distill", &format!("提炼 {file} 判重账本写入失败（{kind}）"));
        }
    }
}

/// 单文件有界提炼核心（可测入参双库连接）：代表性块（首2+均抽8，各≤700字）→ LLM 候选 → 价值门控 → 双库落位。
/// 幂等：该文件已有 active 提炼记忆（source_ref=lib-distill:{file}）直接跳过。
/// （迭代）：返回增 gate_kept（distill_gate 放行数，入库前 kept.len）——
/// 批链零产出落账借此区分「无长期价值」（落账）与「写库失败」（不落账）；其余键与语义不变。
/// 增强项改序：价值门控 → 先嵌入 → 取现有活跃记忆 → distill_dedup_plan 判重
/// → 只给保留的写真相源与镜像（向量用已算好的，不再二次嵌入）→ 被丢弃候选写 distill_dropped
/// 账本。同次调用内去重合并在判重计划里一步完成（候选至多 3 条，全量嵌入的开销可忽略）。
/// 返回键只增：dropped_dup（判重丢弃条数，不计入 dropped_low）、dup_all（gate_kept>0 且
/// 最终一条没入库 且 dropped_dup==gate_kept）、similar（[{other_id,sim}]，只记录不建链接）。
pub(crate) fn source_distill_core(mc: &Connection, kc: &Connection, file: &str,
    cands: Option<serde_json::Value>) -> serde_json::Value {
    source_distill_core_in(mc, kc, file, cands, |texts| distill_embed_texts(file, texts))
}

// 增强项（收窄版）：提炼出口的定型分类器，调 T4 的 classify_notes（关思考，每 25 条一次调用，
// 用途记 classify）。单测要断言定型结果时经 DISTILL_CLASSIFY_TEST_HOOK 注入定值；没设钩子就走
// 真实链路，而真实链路在测试构建里止于 classify_llm_call 的边界（那里直接回错，绝不触模型），
// 于是整条生产路径在单测里是编译并执行过的，结果自然是全部留作笔记。
#[cfg(test)]
thread_local! {
    static DISTILL_CLASSIFY_TEST_HOOK: std::cell::RefCell<
        Option<Box<dyn FnMut(&[(String, String, String)]) -> Vec<crate::api_mem::ClassifyItem>>>> =
        std::cell::RefCell::new(None);
}

fn distill_classify_types(notes: &[(String, String, String)]) -> Vec<crate::api_mem::ClassifyItem> {
    #[cfg(test)]
    {
        let hit = DISTILL_CLASSIFY_TEST_HOOK.with(|h| h.borrow_mut().as_mut().map(|f| f(notes)));
        if let Some(items) = hit { return items; }
    }
    crate::api_mem::classify_notes(notes)
}

/// 门控后候选的批量嵌入：坏 gguf 装载失败或无模型 → 向量 None（降级口径见 source_distill_core_in）。
fn distill_embed_texts(file: &str, texts: &[String]) -> Vec<Option<Vec<f32>>> {
    if texts.is_empty() {
        return vec![];
    }
    if !Path::new(&gguf_path()).exists() {
        // 无模型降级（与旧口径一致）：向量 NULL 照写检索面，refresh_kernel 补嵌
        return vec![None; texts.len()];
    }
    let mut guard = shared_embedder().lock().unwrap_or_else(|e| e.into_inner());  // 0.6.133 F-中2：锁毒化容忍（obs.rs 全库范式）
    if guard.is_none() { *guard = Embedder::load().ok(); }
    match guard.as_mut() {
        Some(e) => e.embed(&texts.to_vec()).into_iter().map(Some).collect(),
        None => {
            log_event("warn", "distill",
                &format!("提炼 {file} 检索面降级 NULL 向量（嵌入器装载失败，refresh 补嵌）"));
            vec![None; texts.len()]
        }
    }
}

/// source_distill_core 的嵌入注入版（余弦判重此前无法在无模型环境断言）；
/// 生产经 source_distill_core 传真实嵌入器，测试注入定值向量。主体逻辑全在这里。
pub(crate) fn source_distill_core_in<F>(mc: &Connection, kc: &Connection, file: &str,
    cands: Option<serde_json::Value>, embed: F) -> serde_json::Value
where F: FnOnce(&[String]) -> Vec<Option<Vec<f32>>> {
    let sref = format!("lib-distill:{file}");
    let done: i64 = mc.query_row(
        "SELECT COUNT(*) FROM memories WHERE source_ref=? AND status='active'",
        [&sref], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    if done > 0 { return serde_json::json!({"skipped": true, "existing": done}); }
    let (kept, dropped) = distill_gate(&cands.unwrap_or(serde_json::json!([])));
    let gate_kept = kept.len();   // T2：门控放行数（入库前口径），随结果回传供批链落账判定
    let mut ids = vec![];
    // 增强项：嵌入提到判重之前——候选向量既用于余弦判重，也直接落检索面。
    let cand_vecs: Vec<Option<Vec<f32>>> = if kept.is_empty() {
        vec![]
    } else {
        let texts: Vec<String> = kept.iter().map(|(.., c)| c.clone()).collect();
        let vs = embed(&texts);
        if vs.len() == kept.len() { vs } else { vec![None; kept.len()] }
    };
    // 没有候选（无长期价值）就不必加载现有记忆——整表热读约 50ms，这类文件不少
    let existing = if kept.is_empty() { Vec::new() } else { distill_existing_active(mc, kc, file) };
    let plan = distill_dedup_plan(&kept, &cand_vecs, &existing);
    // 增强项（收窄版）：过了门控与判重的候选调一次分类器；置信度 ≥ 0.9 且在七类内才定型，
    // 其余保持 note。调用放在任何写库之前（不在事务或锁里等模型）；分类失败一律留 note。
    let cand_types: Vec<Option<(&'static str, f32)>> = if plan.keep.is_empty() {
        vec![]
    } else {
        let notes: Vec<(String, String, String)> = plan.keep.iter()
            .map(|&i| crate::api_mem::classify_note_input(&i.to_string(), &kept[i].0, &kept[i].1))
            .collect();
        let mut by_idx: Vec<Option<(&'static str, f32)>> = vec![None; kept.len()];
        for it in distill_classify_types(&notes) {
            if let Ok(i) = it.id.parse::<usize>() {
                if i < kept.len() { by_idx[i] = crate::api_mem::confident_type(&it); }
            }
        }
        by_idx
    };
    // 丢弃账本改到真相源入库成功之后写（原先先写后入库，写库失败重试会重复追加）；
    // kept_mid[i]=第 i 条候选入库后的真实 mid（未入库或被丢弃为 None）
    let mut kept_mid: Vec<Option<String>> = vec![None; kept.len()];
    let mut staged: Vec<(String, String, String, usize)> = vec![]; // (mid, title, content, 候选下标)
    for &i in &plan.keep {
        let (title, content) = (&kept[i].0, &kept[i].1);
        let mid = format!("mem_{}", &uuid_v4().replace('-', "")[..20]);
        let labels = "来源提炼";
        // 增强项：定了型的用模型给的类型，没定型的仍是 note
        let (mtype, typed_conf) = cand_types.get(i).and_then(|t| *t)
            .map(|(t, c)| (t, Some(c))).unwrap_or(("note", None));
        // 写库失败不再静默——warn 留痕（批链对 gate_kept>0 且 kept=0 不落账的另一半判据）
        match mc.execute(
            "INSERT INTO memories(id,title,content,type,importance,labels,source_ref,created_at,
                status,owner,claim_status,space_id)
             VALUES(?,?,?,?,?,?,?,?, 'active', ?, 'unverified', ?)",
            rusqlite::params![mid, title, content, mtype, 0.5, labels, sref, now_utc(), "agent", "default"]) {
            Ok(n) if n > 0 => {}
            Ok(_) => { log_event("warn", "distill", &format!("提炼 {file} 记忆写入失败: 0 行写入")); continue; }
            Err(e) => { log_event("warn", "distill", &format!("提炼 {file} 记忆写入失败: {e}")); continue; }
        }
        kept_mid[i] = Some(mid.clone());
        // 增强项：定了型的同步写出处——溯源缺口检测盯的是「事实型、来源非空、缺出处」的现行记忆。
        // 单独一条 UPDATE 而不并入上面的 INSERT：没定型时不碰这一列。
        if let Some(conf) = typed_conf {
            if let Err(e) = mc.execute("UPDATE memories SET source_grounding=? WHERE id=?",
                rusqlite::params![format!("提炼出口分类（置信度 {conf:.2}；{sref}）"), mid]) {
                log_event("warn", "distill", &format!("提炼 {file} 写出处失败（{mid}）: {e}"));
            }
        }
        staged.push((mid, title.clone(), content.clone(), i));
    }
    // 入库成功之后再落丢弃账本：有保留候选但一条都没写进真相源 = 写库失败，本轮不落账
    //（批链对这种结果也不落 distill_ledger，下轮整体重做，账本行不会重复追加）；
    // 全部候选被既有记忆判重（没有保留候选）时照常落账。
    if !plan.dropped.is_empty() && (plan.keep.is_empty() || !staged.is_empty()) {
        distill_note_dropped(kc, file, &kept, &plan, &kept_mid);
    }
    // 增强项：镜像写失败不再吞掉——计数随结果回传并留痕；真相源已落，镜像缺行由对账任务补写
    let mut mirror_failed = 0usize;
    for (mid, title, content, i) in staged {
        let vec: Option<Vec<u8>> = cand_vecs.get(i).and_then(|v| v.as_ref()).map(|v| vec_to_blob(v));
        let mtype = cand_types.get(i).and_then(|t| *t).map(|(t, _)| t).unwrap_or("note");
        let written = kc.execute(
            "INSERT INTO memories(id,title,content,type,importance,labels,status,vector,origin,space_id,rev)
             VALUES(?,?,?,?,?,?,'active',?,'agent','default',1)",
            rusqlite::params![mid, title, content, mtype, 0.5, "来源提炼", vec]);
        match written {
            Ok(n) if n > 0 => {}
            other => {
                mirror_failed += 1;
                log_event("warn", "db-write",
                    &format!("提炼 {file} 镜像写入失败（{mid}，对账任务补写）: {other:?}"));
            }
        }
        ids.push(mid);
    }
    let dropped_dup = plan.dropped.len();
    let dup_all = gate_kept > 0 && ids.is_empty() && dropped_dup == gate_kept;
    let typed = cand_types.iter().filter(|t| t.is_some()).count();
    let similar: Vec<serde_json::Value> = plan.similar.iter()
        .map(|s| serde_json::json!({"other_id": s.other_id, "sim": f64::from(s.sim)})).collect();
    serde_json::json!({"file": file, "kept": ids.len(), "dropped_low": dropped, "ids": ids,
        "gate_kept": gate_kept, "dropped_dup": dropped_dup, "dup_all": dup_all, "similar": similar,
        // 增强项（收窄版）：定了型的条数、镜像写失败的条数（真相源已落，对账任务补写）
        "typed": typed, "mirror_failed": mirror_failed})
}

/// 提炼候选归一（T2 补，迭代 端到端验证 发现）：distill_gate 只认数组，
/// 而 extract_llm_json 是「对象优先」——模型给单候选 `[{"title":…}]` 时切出的是内层那个
/// 对象；模型不按数组输出（裸对象 / `{"memories":[…]}` 包装）同理。这些形态此前一律按
/// 0 候选丢弃：单候选文件的提炼成果静默丢失，且文件因无记忆被每轮重选；T2 账本后会
/// 被记成「零产出」永久跳过，更糟。本函数把候选形状归一成数组；非候选形状原样返回
///（仍按 0 候选处理，不改既有语义）。
pub(crate) fn distill_candidates_array(v: serde_json::Value) -> serde_json::Value {
    if v.is_array() { return v; }
    if let Some(obj) = v.as_object() {
        for key in ["memories", "candidates", "items", "results", "data"] {
            if let Some(arr) = obj.get(key).and_then(|x| x.as_array()) {
                return serde_json::Value::Array(arr.clone());
            }
        }
        if obj.contains_key("title") && obj.contains_key("content") {
            return serde_json::json!([v]);
        }
    }
    v
}

/// 提炼系统说明：只提长期价值（事实/规则/决策线索），口水话/过程性内容价值=low。
/// 提炼速率实测备注：候选上限保持「最多 5 条」——试过对齐门控改成「最多 3 条」，
/// 真模型 A/B（同 6 个 git 文档）只省 3% tokens（输入占八成），放行记忆却从 14 条掉到 10 条，已撤。
/// LLM 注入版（T13 补测抽取，先例 reprocess_file_with）：llm_json 收 (system, user)
/// 返回候选 JSON——生产传 llm_chat_json_as 真件，测试注假候选（免真模型/网络）。
/// 注入闭包返回 Option（兼容既有测试；生产走 distill_run_file_reason_with，故仅测试构建）：
/// Some=有效响应，None=「有响应但无 JSON」。
#[cfg(test)]
pub(crate) fn distill_run_file_with<F>(file: &str, llm_json: F) -> serde_json::Value
where F: Fn(&str, &str) -> Option<serde_json::Value> {
    distill_run_file_reason_with(file, |sys, user| Ok(llm_json(sys, user)))
}

/// （迭代）+ 提炼单文件主体，模型调用带失败分类——
/// Ok(Some(v)) 有效响应 → 既有结果形状不变；
/// Ok(None) 有响应但抽不出 JSON / Err(AttemptFailed*) 已出网失败 → 结果追加
/// llm_failed + llm_sent（批链据此写冷却行：同文件冷却期内不再入选，防两个确定性失败的
/// 文件在队首每夜各占一次连败把提炼链永久卡死）；
/// Err(NotSent) 未出网即被拒（预算/无供应商）→ 只追加 llm_failed（不是文件的错，
/// 不冷却、下轮照常重试）。
/// 两处早退 {"error":…} 不涉及模型，形状不变。
pub(crate) fn distill_run_file_reason_with<F>(file: &str, llm_json: F) -> serde_json::Value
where F: Fn(&str, &str) -> Result<Option<serde_json::Value>, crate::llm::LlmSendError> {
    let kc = match Connection::open(&kernel_db()) { Ok(c) => c,
        Err(e) => return serde_json::json!({"error": format!("kernel.db 不可达: {e}")}) };
    let mut texts = vec![];
    if let Ok(mut st) = kc.prepare("SELECT text FROM chunks WHERE file=? ORDER BY rowid") {
        if let Ok(rows) = st.query_map([file], |r| r.get::<_, String>(0)) {
            texts = rows.filter_map(row_ok).collect();
        }
    }
    if texts.is_empty() { return serde_json::json!({"error": "该源无入库块"}); }
    // 代表性抽样：首 2 块（标题/导语）+ 均匀抽 8 块，各截 700 字
    let n = texts.len();
    let mut picked: Vec<String> = texts.iter().take(2).cloned().collect();
    for i in 0..8 {
        let idx = if n <= 2 { break } else { 2 + i * (n - 2) / 8 };
        if idx < n && picked.len() < 10 { picked.push(texts[idx].clone()); }
    }
    let body: String = picked.iter().enumerate()
        .map(|(i, t)| {
            let compacted = crate::session_index::offload_bulky_text_for_llm_budget(t, i + 1, 700);
            compacted.chars().take(700).collect::<String>()
        })
        .collect::<Vec<_>>().join("\n──\n");
    let mc = match mem_db_raw() { Ok(c) => c,
        Err(e) => return serde_json::json!({"error": format!("memory.db 不可达: {e}")}) };
    // T2 补：单候选 / 包装对象归一成数组（此前按 0 候选丢弃，见 distill_candidates_array）
    let (cands, not_sent) = match llm_json(
        "你是资料提炼器。从给定文档片段提炼有长期价值的工作记忆候选：跨会话仍值得记住的事实、规则、决策线索。\
         输出 JSON 数组 [{\"title\":\"…\",\"content\":\"…\",\"value\":\"high|medium|low\"}]，最多 5 条；\
         过程性描述、寒暄、纯上下文内容一律 value=low。",
        &format!("文档《{file}》片段：\n{body}")) {
        Ok(v) => (v.map(distill_candidates_array), false),
        Err(crate::llm::LlmSendError::NotSent(_)) => (None, true),
        Err(_) => (None, false),
    };
    // 模型无有效响应 → 结果追加 llm_failed:true（批链借此不计零产出并计连败中止；
    // Some(_) 有效响应时不加该键，既有结果形状不变）
    let llm_failed = cands.is_none();
    let mut out = source_distill_core(&mc, &kc, file, cands);
    if llm_failed {
        if let Some(o) = out.as_object_mut() {
            o.insert("llm_failed".into(), serde_json::json!(true));
            if !not_sent { o.insert("llm_sent".into(), serde_json::json!(true)); }
        }
    }
    out
}

/// 思考与 JSON 共享输出预算，需为完整结构留足空间。
pub(crate) const DISTILL_MAX_TOKENS: i64 = 4000;

pub(crate) fn distill_run_file(file: &str) -> serde_json::Value {
    distill_run_file_reason_with(file, |sys, user| llm_chat_json_as_reason(sys, user, DISTILL_MAX_TOKENS, "source_distill"))
}

/// 今日提炼用量（usage.db purpose=source_distill）。路径入参版可测，免 ST_HOME 并行竞态。
pub(crate) fn distill_used_today_in(db: &str) -> i64 {
    let today = format!("{}%", &now_utc()[..10]);
    Connection::open(db).ok()
        .and_then(|c| c.query_row(
            "SELECT COALESCE(SUM(tokens_in+tokens_out),0) FROM llm_usage WHERE purpose='source_distill' AND ts LIKE ?",
            [today], |r| r.get(0)).inspect_err(qr_noise).ok()).unwrap_or(0)
}
pub(crate) fn distill_used_today() -> i64 { distill_used_today_in(&kernel_db()) }

/// 预算闸（纯函数）：每日提炼 token 上限，默认 100k（ST_DISTILL_DAILY_TOKENS 可调；0=不限）
pub(crate) fn distill_budget_left(used: i64, cap: i64) -> bool {
    cap <= 0 || used < cap
}

/// 每日提炼 token 上限取值（纯函数，三层）：环境变量 ST_DISTILL_DAILY_TOKENS（可解析即生效，
/// 0=不限）> config.json distill_daily_tokens（正整数；0/缺失/非法回落默认）> 默认 100k。
/// 提炼速率：此前只有 env 一层、默认值写死——调预算要改 launchd 环境并重启内核；
/// config 层让设置页/改 config.json 即可调（与 distill_per_round、crystal_run_tokens 同模式）。
pub(crate) fn distill_daily_cap_layers(env: Option<&str>, cfg: Option<i64>) -> i64 {
    if let Some(v) = env.and_then(|v| v.parse::<i64>().ok()) { return v; }
    cfg.filter(|v| *v > 0).unwrap_or(100_000)
}

pub(crate) fn distill_daily_cap() -> i64 {
    distill_daily_cap_layers(std::env::var("ST_DISTILL_DAILY_TOKENS").ok().as_deref(),
        crate::auth::read_config()["distill_daily_tokens"].as_i64())
}

/// 任务批量三层配置——ST_<ENV> > config.json <key> > 默认值（automatic_daily_cap
/// 同模式，此处在 agent.rs 内自建 helper 不动 auth.rs）。env/config 值须为正整数：0 或非法
/// 一律视为未配置回落下层（防误配把批次关死——每天保底一轮的日链任务被 0 卡成空转）。
pub(crate) fn per_round_config(env: &str, key: &str, default: usize) -> usize {
    if let Ok(v) = std::env::var(env) {
        if let Ok(n) = v.trim().parse::<usize>() { if n > 0 { return n; } }
    }
    crate::auth::read_config()[key].as_u64().map(|v| v as usize).filter(|v| *v > 0).unwrap_or(default)
}

/// 批量拉取（队列 kind=source_distill）：有块但从未提炼的文件（含会话语料=对话价值门控），
/// 每轮限量三层可配（ST_DISTILL_PER_ROUND > config distill_per_round > 默认 5）+
/// 每日预算闸（防自动触发把大库一次性烧穿）。
/// run_one 注入版（T13 补测抽取，先例 reprocess_file_with）：生产传 distill_run_file
/// 真件，测试注假单文件执行器（免真模型/网络，断言批次推进/预算降级）。
/// （迭代）：本函数只做 per_round 三层取值，主体在 source_distill_batch_inner
/// 测试直注批量大小（测试内禁 set_var 环境变量），签名与对外行为不变。
pub(crate) fn source_distill_batch_with<F>(run_one: F) -> serde_json::Value
where F: Fn(&str) -> serde_json::Value {
    let per_round = per_round_config("ST_DISTILL_PER_ROUND", "distill_per_round", 5);
    source_distill_batch_inner(run_one, per_round)
}

/// T2 账本 sig：块数:最大rowid:文本总长 的内容口径指纹（与选源下推 SQL 同款表达式）。
/// 增删改块 → sig 变化 → 账本排除失效，文件自然重新入选。
pub(crate) fn distill_file_sig(kc: &Connection, file: &str) -> String {
    kc.query_row(
        "SELECT COUNT(*)||':'||COALESCE(MAX(rowid),0)||':'||COALESCE(SUM(length(text)),0) FROM chunks WHERE file=?",
        [file], |r| r.get::<_, String>(0)).unwrap_or_default()
}

/// （迭代 ）提炼零产出记账主体（per_round 显式入参版）：
/// ① kernel.db 懒建 distill_ledger(file,sig,fails,retry_after,tried_at)——「模型有效响应但判定
/// 无长期价值」（无 llm_failed 且 gate_kept=0 且 kept=0）的文件落账（fails=0），两条选源路径
/// 均排除 sig 一致者，防此类文件在队首按字母序累积到 per_round 个后饿死后续文件
///
/// ② 内容变化（sig 不一致）自然重新入选，入选后按本轮结果重写/删除账本行；
/// ③ 模型失败不记零产出。未出网即被拒（llm_failed 无 llm_sent：预算/无供应商）不动账本、
/// 下轮照常重试；已出网失败（llm_failed + llm_sent，含「有响应但无 JSON」）写冷却行
/// （fails+1，retry_after=now+冷却期）——两个确定性失败的文件若每夜在队首各占
/// 一次连败，提炼链会被永久卡死；冷却期内不入选、到期自动重试，重复失败冷却期翻倍
/// （distill_cooldown_days），模型故障几晚也不会把队首文件永久搁置（最多延迟一个冷却期）。
/// 连续 2 个 llm_failed 即中止本轮（llm_unavailable=true，不再空打满 per_round 烧预算），
/// 任一成功结果清零连续计数；
/// ④ gate_kept>0 而 kept=0 = 记忆写库失败（core 已 warn 留痕）不落账；带 error 键结果忽略；
/// ⑤ 返回 JSON 追加 "ledger":{"empty":N,"cooling":M}（本轮零产出落账数 / 冷却行写入数）
/// 与 llm_unavailable（仅中止时），既有键 done/distilled/results/budget_cap/budget_used/note
/// 语义不变。
fn source_distill_batch_inner<F>(run_one: F, per_round: usize) -> serde_json::Value
where F: Fn(&str) -> serde_json::Value {
    source_distill_batch_at(run_one, per_round, &now_utc())
}

/// 时钟注入版（测试模拟跨夜：冷却期内不入选、到期重新入选）：now 为 now_utc 同款定宽串，
/// 与账本 retry_after 做字典序比较即时间比较。
pub(crate) fn source_distill_batch_at<F>(run_one: F, per_round: usize, now: &str) -> serde_json::Value
where F: Fn(&str) -> serde_json::Value {
    let soft = crate::memhealth::kg_soft_deadline_secs(crate::queue::queue_job_timeout_secs("source_distill"));
    source_distill_batch_timed(run_one, per_round, now, soft)
}

/// 提炼速率主体：时钟注入版之上再加本轮软时限（秒）。soft_secs 仅供测试注入
///（0 即「处理完首个文件就到点」）；生产经 source_distill_batch_at 由队列硬超时推导
///（默认 1800s → 1200s，同图谱 kg_soft_deadline_secs）。
/// ① 软时限：本轮处理过文件且到点 → 不再开新文件。每日预算调大后单轮要跑几十上百个文件，
/// 模型一慢就撞队列硬超时（标 failed 且永不重试，泄漏线程死后继续写，账实分裂）；
/// ② 续排：本轮因软时限或每轮上限收尾、预算仍有余、本轮确实消耗了 token、无模型故障、
/// 本轮任务未被取消 → 直接排下一轮（串行队列按 id 先后穿插，别的任务不被独占）。速率自此
/// 只由每日预算决定，不再依赖「日链 1 次 + 入库事件若干次」的触发次数。「本轮有消耗」是
/// 防死循环判据：零 token 的空转轮（假执行器/记账失效）绝不续排。
/// ③ 选源排序：非会话文件优先（同图谱 T3 排序）——积压里会话占四成、单价最贵（片段满额
/// 10×700 字），按字母序会插在文档中间；文档/规则先清，会话殿后。
/// ④ 选源排除（默认策略）：导入的成品记忆（文件名含 -nmem- 且 type 非会话，
/// fact/rule/decision 等 12 类）不参与提炼——与「lib 成品不参与」同口径；两条选源
/// 路径同款条件。导入会话（type=session）不在排除之列。
/// 既有键语义不变，新增 soft_secs / elapsed_secs / continued。
pub(crate) fn source_distill_batch_timed<F>(run_one: F, per_round: usize, now: &str, soft_secs: u64)
    -> serde_json::Value
where F: Fn(&str) -> serde_json::Value {
    let cap = distill_daily_cap();
    let kc = match Connection::open(&kernel_db()) { Ok(c) => c,
        Err(e) => return serde_json::json!({"error": e.to_string()}) };
    let mc = match mem_db_raw() { Ok(c) => c,
        Err(e) => return serde_json::json!({"error": e.to_string()}) };
    // T2 零产出账本懒建（与 chunks 同库，免去跨库 ATTACH）。
    // fails/retry_after：已出网失败（或「有响应但无 JSON」）的文件冷却行——fails=0 为零产出行、
    // retry_after 空；fails>=1 冷却到 retry_after 为止，重复失败冷却期翻倍（见 distill_cooldown_days）
    let _ = kc.execute(
        "CREATE TABLE IF NOT EXISTS distill_ledger(
           file TEXT PRIMARY KEY, sig TEXT NOT NULL DEFAULT '',
           fails INTEGER NOT NULL DEFAULT 0, retry_after TEXT NOT NULL DEFAULT '',
           tried_at TEXT NOT NULL DEFAULT '')", []);
    // 下方选源查询的聚合子查询按 chunks(file) 关联，无索引时对每个外层块行全表扫
    // chunks，耗时随冷却/零产出行数无界增长而撞任务超时。
    // 正式建表（conn.rs init_empty_storage）已随内核启动建同名索引；此处幂等补建兜底 CLI
    // 自举等未经内核启动的库（已存在即零成本）
    let _ = kc.execute("CREATE INDEX IF NOT EXISTS idx_chunks_file ON chunks(file)", []);
    let mut todo: Vec<String> = vec![];
    // 判重下推 SQL——原「ORDER BY file LIMIT 400 后客户端逐文件查
    // memory.db 判重」使第 401+ 文件永久饿死（前 400 字母序文件全已提炼时 todo 恒空，
    // 永远报「无待提炼源」）。ATTACH memory.db 后 NOT EXISTS 反查 'lib-distill:'||file
    //（source_distill_core 写入口径：memory.db memories.source_ref，status='active'），
    // LIMIT 400 只作用于未提炼集合，每轮消化 5 个窗口自然前进；
    // T2 追加账本排除：sig 与当前一致的零产出文件不再入选；冷却行（fails>=1）在
    // retry_after 之前不入选（聚合子查询只对有账本行的文件求值，走 idx_chunks_file 索引）；
    // 提炼速率：ORDER BY 非会话优先（会话殿后，见 source_distill_batch_timed ③）；
    // 判重由「相关子查询 NOT EXISTS」改为「已提炼清单 NOT IN」——memory.db 的 memories(source_ref)
    // 无索引，相关子查询对每个块行全扫记忆表（大规模语料×记忆）；旧排序可借
    // idx_chunks_file 提前收尾尚需 7s，改排序后收不了尾涨到 22s。NOT IN 子查询只物化一次，
    // substr(…,1,12)='lib-distill:' 取代 LIKE（前缀定长、无通配符、大小写口径同旧 '='）；
    // 清单项非 NULL（source_ref 非 NULL 且前缀命中才入清单），NOT IN 无 NULL 陷阱。
    // 下推失败（ATTACH/prepare 失败）回落旧逐文件判重，行为等价旧版。
    let pushed: Option<Vec<String>> = (|| {
        kc.execute("ATTACH DATABASE ?1 AS memdetail",
            rusqlite::params![data_file("memory.db")]).ok()?;
        let files: Vec<String> = kc.prepare(
            // lib=手写知识库成品不参与提炼
            // 默认策略——导入的成品记忆同样不参与（文件名含 -nmem- 且 type 非会话）：
            // 本身已是记忆，再提炼只产出重复记忆；仍作为语料可检索。
            // 导入会话（-nmem- 且 type=session）不在此列，照旧按会话殿后
            // 结晶回炉语料（type='crystal'）排除，止住回炉
            "SELECT DISTINCT c.file FROM chunks c WHERE c.type!='lib' AND c.type!='crystal' \
             AND NOT (c.file LIKE '%-nmem-%' AND c.type!='session') \
             AND c.file NOT IN (SELECT substr(m.source_ref,13) FROM memdetail.memories m \
              WHERE m.status='active' AND substr(m.source_ref,1,12)='lib-distill:') \
             AND NOT EXISTS (SELECT 1 FROM distill_ledger d WHERE d.file=c.file \
              AND d.sig=(SELECT COUNT(*)||':'||COALESCE(MAX(rowid),0)||':'||COALESCE(SUM(length(text)),0) \
                         FROM chunks x WHERE x.file=c.file) \
              AND (d.fails=0 OR d.retry_after > ?1)) \
             ORDER BY (c.type='session'), c.file LIMIT 400").ok()?
            .query_map([now], |r| r.get::<_, String>(0)).ok()?
            .filter_map(row_ok).collect();
        Some(files)
    })();
    let _ = kc.execute("DETACH DATABASE memdetail", []); // 未 ATTACH 时失败即所需
    match pushed {
        Some(files) => { todo = files.into_iter().take(per_round).collect(); }
        None => {
            // 回退路径同款排除（——lib 成品不参与提炼；T2——账本 sig 一致排除 + 冷却期；
            // 提炼速率——nmem 成品记忆不参与，同下推 SQL）
            // 提炼速率：同款非会话优先排序（sess=1 的会话殿后）
            if let Ok(mut st) = kc.prepare(
                "SELECT file, MAX(type='session') FROM chunks WHERE type!='lib' AND type!='crystal' \
                 AND NOT (file LIKE '%-nmem-%' AND type!='session') GROUP BY file \
                 ORDER BY MAX(type='session'), file LIMIT 400") {
                if let Ok(rows) = st.query_map([], |r| r.get::<_, String>(0)) {
                    for f in rows.filter_map(row_ok) {
                        let done: i64 = mc.query_row(
                            "SELECT COUNT(*) FROM memories WHERE source_ref=? AND status='active'",
                            [format!("lib-distill:{f}")], |r| r.get(0)).unwrap_or(0);
                        let ledgered: i64 = kc.query_row(
                            "SELECT COUNT(*) FROM distill_ledger WHERE file=? AND sig=? AND (fails=0 OR retry_after>?)",
                            rusqlite::params![f, distill_file_sig(&kc, &f), now], |r| r.get(0)).unwrap_or(0);
                        if done == 0 && ledgered == 0 { todo.push(f); }
                        if todo.len() >= per_round { break; }
                    }
                }
            }
        }
    }
    if todo.is_empty() {
        return serde_json::json!({"done": true, "distilled": 0, "note": "无待提炼源",
            "ledger": {"empty": 0, "cooling": 0}});
    }
    let mut results = vec![];
    let mut budget_stop = false;
    let mut llm_unavailable = false;
    let mut time_stop = false;      // 提炼速率：本轮软时限到点提前收尾
    let mut fail_streak = 0usize;   // 连续 llm_failed 计数（任一成功结果清零）
    let mut ledger_empty = 0usize;  // 本轮零产出落账数
    let mut ledger_cooling = 0usize; // 本轮冷却行写入数
    let t0 = std::time::Instant::now();
    let used0 = distill_used_today(); // 续排判据的基线：本轮是否真的消耗了 token
    for f in &todo {
        if !distill_budget_left(distill_used_today(), cap) { budget_stop = true; break; }
        // 软时限：本轮已处理过文件且到点 → 不再开新文件（首个文件必跑，选源再慢也不空转）
        if !results.is_empty() && t0.elapsed().as_secs() >= soft_secs { time_stop = true; break; }
        let r = run_one(f);
        if r.get("error").is_none() {   // 带 error 键（库不可达/无入库块）→ 忽略不动账本
            if r.get("llm_failed").and_then(|v| v.as_bool()) == Some(true) {
                fail_streak += 1;       // 模型失败不是文件的错：不计零产出
                // 已出网失败 → 冷却行；未出网被拒不写（账本行原样保留，下轮照常重试）
                if r.get("llm_sent").and_then(|v| v.as_bool()) == Some(true)
                    && distill_note_failure(&kc, f, now) {
                    ledger_cooling += 1;
                }
            } else {
                fail_streak = 0;
                // 增强项：落账判定抽成纯函数 distill_ledger_decision（既有三种情形语义不变，
                // 新增「候选全被判重」dup_all 与 gate_kept==0 同款落账）
                match distill_ledger_decision(&r) {
                    DistillLedgerDecision::ClearLedger => {
                        let _ = kc.execute("DELETE FROM distill_ledger WHERE file=?", [f]);
                    }
                    DistillLedgerDecision::RecordEmpty => {
                        // 有效响应但一条没入库（无长期价值 / 候选全被判重）→ 落账
                        //（sig 一致期间排除，内容变化自动重选；该文件此前的冷却行一并归零）
                        if kc.execute("INSERT OR REPLACE INTO distill_ledger(file,sig,fails,retry_after,tried_at) \
                            VALUES(?,?,0,'',?)",
                            rusqlite::params![f, distill_file_sig(&kc, f), now]).is_ok() {
                            ledger_empty += 1;
                        }
                    }
                    // gate_kept>0 而 kept=0 且非 dup_all = 记忆写库失败（core 已 warn）不落账；
                    // 无 gate_kept 键（如 skipped 幂等结果）同样不落账
                    DistillLedgerDecision::None => {}
                }
            }
        }
        results.push(r);
        if fail_streak >= 2 { llm_unavailable = true; break; }
    }
    let used = distill_used_today();
    // 提炼速率：续排下一轮（判据见函数注释②）——jobs 表与 crystal_run_enqueue 同款懒建兜底；
    // 本轮任务已被取消则不续排（distill_round_cancelled）
    let mut continued = false;
    if (time_stop || results.len() >= per_round) && !llm_unavailable && !budget_stop
        && used > used0 && distill_budget_left(used, cap) && !distill_round_cancelled(&kc) {
        let _ = kc.execute("CREATE TABLE IF NOT EXISTS jobs(id INTEGER PRIMARY KEY AUTOINCREMENT,
            kind TEXT,label TEXT,argv TEXT,status TEXT DEFAULT 'queued',progress TEXT,
            pid INTEGER,exit_code INTEGER,created_at TEXT,started_at TEXT,
            finished_at TEXT,log TEXT DEFAULT '')", []);
        continued = kc.execute(
            "INSERT INTO jobs(kind,label,argv,created_at) VALUES('source_distill','源记忆提炼（续排）',
             '[\"source_distill\"]',?1)", [now]).is_ok();
        if !continued {
            log_event("warn", "distill", "提炼续排入队失败（预算未用完，等下次触发续拉）");
        }
    }
    let base = if llm_unavailable {
        if ledger_cooling > 0 { format!("LLM 不可用（连续 2 次无有效响应），本轮中止；{ledger_cooling} 个文件进入失败冷却期，到期自动重试") }
        else { "LLM 不可用（连续 2 次无有效响应），本轮中止，下轮重试".to_string() }
    }
        else if budget_stop { "每日提炼预算已到，明日续拉".to_string() }
        else if time_stop { format!("本轮时限到（{soft_secs} 秒），未完下轮续拉") }
        else { format!("每轮限 {per_round} 文件；未完下轮续拉") };
    let mut out = serde_json::json!({"done": true, "distilled": results.len(), "results": results,
        "budget_cap": cap, "budget_used": used,
        "ledger": {"empty": ledger_empty, "cooling": ledger_cooling},
        "soft_secs": soft_secs, "elapsed_secs": t0.elapsed().as_secs() as i64, "continued": continued,
        "note": if continued { format!("{base}；预算未用完，已自动续排下一轮") } else { base }});
    if llm_unavailable { out["llm_unavailable"] = serde_json::json!(true); }
    out
}

/// 冷却期（天）：2/4/8/16，封顶 30——首个冷却期须跨过次日夜链（间隔 24h），其后重复失败
/// 翻倍（确定性失败的文件从「每两晚空打一轮」收敛到每月一次）；纯函数供单测。
pub(crate) fn distill_cooldown_days(fails: u64) -> u64 {
    match fails { 1 => 2, 2 => 4, 3 => 8, 4 => 16, _ => 30 }
}

/// 冷却到期时刻（now_utc 同款定宽格式）。now 不可解析时原样返回——等于立即到期，
/// 宁可多重试一次也不把文件永久跳过。
pub(crate) fn distill_retry_after(now: &str, fails: u64) -> String {
    match chrono::DateTime::parse_from_rfc3339(now) {
        Ok(t) => (t + chrono::Duration::days(distill_cooldown_days(fails) as i64))
            .format("%Y-%m-%dT%H:%M:%S+00:00").to_string(),
        Err(_) => now.to_string(),
    }
}

/// 冷却行写入：fails 累加（内容未变承接上次计数；sig 已变则从 1 重新计），
/// retry_after = now + distill_cooldown_days(fails)。返回是否写入成功。
fn distill_note_failure(kc: &Connection, file: &str, now: &str) -> bool {
    let sig = distill_file_sig(kc, file);
    let prev: i64 = kc.query_row("SELECT fails FROM distill_ledger WHERE file=? AND sig=?",
        rusqlite::params![file, sig], |r| r.get(0)).unwrap_or(0);
    let fails = prev + 1;
    let retry_after = distill_retry_after(now, fails as u64);
    kc.execute("INSERT OR REPLACE INTO distill_ledger(file,sig,fails,retry_after,tried_at) VALUES(?,?,?,?,?)",
        rusqlite::params![file, sig, fails, retry_after, now]).is_ok()
}

/// 提炼速率：续排前的取消检查。取消接口对运行中的 native 任务只能改状态（running → killed），
/// 线程照跑到收尾——本轮任务已被取消就不续排，否则取消留不住、预算照烧。队列串行，同一时刻
/// 至多一个提炼任务在跑：取最近一个处于 running / killed / cancelled 的提炼任务判状态。
/// jobs 表不存在（测试夹具 / CLI 自举库）按未取消。
fn distill_round_cancelled(kc: &Connection) -> bool {
    kc.query_row(
        "SELECT COALESCE((SELECT status FROM jobs WHERE kind='source_distill' \
                          AND status IN ('running','killed','cancelled') ORDER BY id DESC LIMIT 1), 'running')",
        [], |r| r.get::<_, String>(0)).map(|s| s != "running").unwrap_or(false)
}

pub(crate) fn source_distill_batch() -> serde_json::Value {
    source_distill_batch_with(|f| distill_run_file(f))
}

// ═══ / 合并批：公共网页解析兜底 + 敏感 URL 拒绝外送（默认关闭）═══
/// 总开关：ST_URL_INGEST=1 才开（蓝图红线：外部解析默认关闭）
pub(crate) fn url_ingest_enabled() -> bool {
    std::env::var("ST_URL_INGEST").as_deref() == Ok("1")
}

/// 敏感 URL 门（纯函数可测）：非 http(s)/内嵌凭据/内网与本地主机/敏感查询参数/超长 一律拒收。
/// 「拒绝外送」= 这些 URL 根本不进抓取管线（也不会出现在任何日志/LLM 上下文里）。
pub(crate) fn url_guard(raw: &str) -> Result<reqwest::Url, String> {
    let u: reqwest::Url = raw.parse().map_err(|_| "URL 无法解析".to_string())?;
    if u.scheme() != "http" && u.scheme() != "https" { return Err("仅支持 http/https".into()); }
    if raw.chars().count() > 500 { return Err("URL 超长（≤500 字）".into()); }
    if !u.username().is_empty() || u.password().is_some() { return Err("URL 内嵌凭据，拒收".into()); }
    let host = u.host_str().unwrap_or_default().to_lowercase();
    let parts: Vec<&str> = host.split('.').collect();
    let is_ip = parts.len() == 4 && parts.iter().all(|p| p.parse::<u16>().is_ok());
    if is_ip {
        let o: Vec<u16> = parts.iter().map(|p| p.parse().unwrap()).collect();
        let priv_ip = o[0] == 10 || o[0] == 127 || (o[0] == 169 && o[1] == 254)
            || (o[0] == 192 && o[1] == 168) || (o[0] == 172 && (16..=31).contains(&o[1]));
        if priv_ip { return Err("内网/本地 IP 不采集".into()); }
    } else {
        if host == "localhost" || host.ends_with(".local") || host.ends_with(".internal") || host.ends_with(".lan") {
            return Err("本地/内网域名不采集".into());
        }
    }
    if let Some(q) = u.query() {
        let lower = q.to_lowercase();
        for kw in ["token=", "key=", "secret=", "sig=", "password=", "passwd=", "apikey=", "access_key=", "credential"] {
            if lower.contains(kw) { return Err(format!("查询串含敏感参数（{kw}…），拒外送")); }
        }
    }
    Ok(u)
}

/// HTML→纯文本（无新依赖）：去 script/style 块、标签转空白、常见实体还原、空白折叠；返回 (title, body)
pub(crate) fn html_to_text(html: &str) -> (String, String) {
    let title = regex::Regex::new(r"(?is)<title[^>]*>(.*?)</title>").ok()
        .and_then(|re| re.captures(html))
        .map(|c| c.get(1).map(|m| m.as_str().to_string()).unwrap_or_default())
        .unwrap_or_default();
    // Rust regex 无反向引用：script/style 各剥一遍（两遍正则，勿合并）
    let script_re = regex::Regex::new(r"(?is)<script[^>]*>.*?</script>").unwrap();
    let style_re = regex::Regex::new(r"(?is)<style[^>]*>.*?</style>").unwrap();
    let tag_re = regex::Regex::new(r"(?s)<[^>]+>").unwrap();
    let body = tag_re.replace_all(&style_re.replace_all(&script_re.replace_all(html, " "), " "), " ").to_string();
    let body = body.replace("&amp;", "&").replace("&lt;", "<").replace("&gt;", ">")
        .replace("&quot;", "\"").replace("&#39;", "'").replace("&nbsp;", " ");
    let body = regex::Regex::new(r"[ \t\r\f]+").unwrap().replace_all(&body, " ");
    let body = regex::Regex::new(r"\n\s*\n+").unwrap().replace_all(&body, "\n\n").trim().to_string();
    (title.trim().to_string(), body)
}

/// 文件名净化：只留字母数字/CJK/-_，其余折叠为 -
pub(crate) fn url_slug(t: &str) -> String {
    let s: String = t.chars().map(|c| if c.is_alphanumeric() && !c.is_whitespace() { c } else { '-' }).collect();
    let s = regex::Regex::new(r"-{2,}").unwrap().replace_all(&s, "-").trim_matches('-').to_string();
    s.chars().take(32).collect::<String>()
}

/// chat_json 直译：数组跨度优先，其次对象跨度（find { / rfind }），再字段正则抢救
pub(crate) fn llm_chat_json(system: &str, user: &str, max_tokens: i64) -> Option<serde_json::Value> {
    llm_chat_json_as(system, user, max_tokens, "kernel_sync")
}

/// 二批：JSON 交谈带 purpose 归因（source_distill 等可按用量门控）
/// LLM 文本 → JSON：对象优先（首 { 到最后 }），其次数组（[ 到最后 ]）。
/// 顺序不能反：对象内含数组（如 {"tools":[]}）时数组优先会把整个对象撕成 []——0.4.0 图谱问答 e2e 观测表明。
pub(crate) fn extract_llm_json(out: &str) -> Option<serde_json::Value> {
    if let (Some(s), Some(e)) = (out.find('{'), out.rfind('}')) {
        if e > s {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&out[s..=e]) { return Some(v); }
        }
    }
    if let (Some(s), Some(e)) = (out.find('['), out.rfind(']')) {
        if e > s {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&out[s..=e]) { return Some(v); }
        }
    }
    None
}

/// 原因穿透变体：Ok(None)=模型有响应但抽不出 JSON（文件级）；Err=未拿到可解析
/// 响应（NotSent=未出网被拒，AttemptFailed*=已出网失败）——提炼批链据此区分冷却与原样重试。
pub(crate) fn llm_chat_json_as_reason(system: &str, user: &str, max_tokens: i64, purpose: &str)
    -> Result<Option<serde_json::Value>, crate::llm::LlmSendError> {
    let sys = format!("{system}\n只输出 JSON，不要输出任何其他文字、注释或代码块标记。");
    let out = crate::llm::llm_chat_as_reason(&sys, user, max_tokens, purpose)?;
    Ok(distill_json_from_text(&out))
}

pub(crate) fn llm_chat_json_as(system: &str, user: &str, max_tokens: i64, purpose: &str) -> Option<serde_json::Value> {
    llm_chat_json_as_reason(system, user, max_tokens, purpose).ok().flatten()
}

/// 模型文本 → 候选 JSON（llm_chat_json_as 的解析段，零行为变化）
fn distill_json_from_text(out: &str) -> Option<serde_json::Value> {
    if let Some(v) = extract_llm_json(out) { return Some(v); }
    let re_t = regex::Regex::new(r#""title"\s*:\s*"([^"\n]{1,80})""#).unwrap();
    let re_c = regex::Regex::new(r#"(?s)"content"\s*:\s*"(.+)""#).unwrap();
    if let (Some(t), Some(c)) = (re_t.captures(out), re_c.captures(out)) {
        return Some(serde_json::json!({"title": &t[1], "content": &c[1]}));
    }
    None
}

// wiki（旧版实现 直译；素材收集走 kernel 自有召回/BM25）----------

pub(crate) fn wiki_read(entity: &str) -> Option<String> {
    if let Ok(s) = std::fs::read_to_string(data_file(&format!("wiki/{entity}.md"))) {
        return Some(s);
    }
    // 主题页：stem == entity 或以 -{entity} 结尾
    let rd = std::fs::read_dir(data_file("wiki/topics")).ok()?;
    for e in rd.flatten() {
        if let Some(stem) = e.path().file_stem() {
            let stem = stem.to_string_lossy();
            if stem == entity || stem.ends_with(&format!("-{entity}")) {
                return std::fs::read_to_string(e.path()).ok();
            }
        }
    }
    None
}

// ═══ 知识导出——Obsidian wikilink zip / OKF JSON（厂商中立，可携不锁死） ═══

/// 导出核心（路径注入可测）：obsidian=wiki 页加 shutong 前言后落目录；
/// okf=单 JSON 包（pages+entities+relations，链接抽取复用 extract_wikilinks）。
pub(crate) fn wiki_export_core(wiki_dir: &std::path::Path, econn: Option<&Connection>,
                    out_dir: &std::path::Path, format: &str) -> Result<serde_json::Value, String> {
    let date = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let pages: Vec<(String, String)> = std::fs::read_dir(wiki_dir)
        .map_err(|e| format!("wiki 目录不可读: {e}"))?
        .flatten()
        .filter(|e| e.path().extension().map(|x| x == "md").unwrap_or(false))
        .filter_map(|e| {
            let name = e.path().file_stem()?.to_string_lossy().to_string();
            let content = std::fs::read_to_string(e.path()).ok()?;
            Some((name, content))
        }).collect();
    if pages.is_empty() { return Err("wiki 目录为空——先跑 wiki_auto 生成实体页".into()); }
    std::fs::create_dir_all(out_dir).map_err(|e| format!("导出目录创建失败: {e}"))?;
    match format {
        "obsidian" => {
            let dest = out_dir.join(format!("obsidian-{date}"));
            std::fs::create_dir_all(&dest).map_err(|e| e.to_string())?;
            for (name, content) in &pages {
                let has_front = content.lines().next().map(|l| l.trim() == "---").unwrap_or(false);
                let body = if has_front { content.clone() } else {
                    format!("---\nsource: shutong\nexported: {}\n---\n\n{}",
                        chrono::Utc::now().format("%Y-%m-%d"), content)
                };
                std::fs::write(dest.join(format!("{name}.md")), body)
                    .map_err(|e| format!("写 {name}.md 失败: {e}"))?;
            }
            Ok(serde_json::json!({"ok": true, "format": "obsidian",
                "dir": dest.to_string_lossy(), "files": pages.len()}))
        }
        "okf" => {
            let mut ents: Vec<serde_json::Value> = vec![];
            let mut rels: Vec<serde_json::Value> = vec![];
            if let Some(conn) = econn {
                if let Ok(mut st) = conn.prepare(
                    "SELECT name, COALESCE(type,''), COALESCE(desc,'') FROM kg_entities") {
                    for row in st.query_map([], |r| Ok(serde_json::json!({
                        "name": r.get::<_, String>(0)?, "type": r.get::<_, String>(1)?,
                        "desc": r.get::<_, String>(2)?}))).map(|it| it.filter_map(row_ok).collect::<Vec<_>>()).unwrap_or_default() {
                        ents.push(row);
                    }
                }
                if let Ok(mut st) = conn.prepare(
                    "SELECT a, b, COALESCE(type,''), COALESCE(weight,0) FROM kg_relations \
                     WHERE COALESCE(invalid_at,'')=''") {
                    for row in st.query_map([], |r| Ok(serde_json::json!({
                        "a": r.get::<_, String>(0)?, "b": r.get::<_, String>(1)?,
                        "type": r.get::<_, String>(2)?, "weight": r.get::<_, f64>(3)?})))
                        .map(|it| it.filter_map(row_ok).collect::<Vec<_>>()).unwrap_or_default() {
                        rels.push(row);
                    }
                }
            }
            let page_objs: Vec<serde_json::Value> = pages.iter().map(|(name, content)| {
                serde_json::json!({"id": name, "title": name, "content": content,
                    "links": extract_wikilinks(content)})
            }).collect();
            let doc = serde_json::json!({
                "format": "okf", "version": "1.0-approx", "generator": "shutong",
                "exported_at": now_utc(),
                "pages": page_objs, "entities": ents, "relations": rels,
            });
            let path = out_dir.join(format!("okf-{date}.json"));
            std::fs::write(&path, serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
            Ok(serde_json::json!({"ok": true, "format": "okf", "file": path.to_string_lossy(),
                "pages": pages.len(), "entities": ents.len(), "relations": rels.len()}))
        }
        _ => Err(format!("未知格式 {format}（可用：obsidian/okf）")),
    }
}

pub(crate) fn wiki_export(format: &str) -> Result<serde_json::Value, String> {
    let out_dir = std::path::PathBuf::from(data_file("exports"));
    let econn = kg_conn().ok();
    wiki_export_core(&std::path::PathBuf::from(data_file("wiki")), econn.as_ref(),
                     &out_dir, format)
}

pub(crate) fn wiki_list() -> Vec<serde_json::Value> {
    let mut out = vec![];
    let mut push_dir = |dir: &str, prefix: &str| {
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let p = e.path();
                if p.extension().map(|x| x == "md").unwrap_or(false) {
                    if let Some(stem) = p.file_stem() {
                        // 审计修复【P1】：entity=裸 stem——可直接回填 wiki_read（原 topics
                        // 行 entity 带「📚 」前缀，喂 wiki_read 必 miss 即回填断链）；
                        // 展示前缀移 display 字段（根页 display 同名）
                        let stem = stem.to_string_lossy().to_string();
                        let display = format!("{prefix}{stem}");
                        out.push(serde_json::json!({
                            "entity": stem,
                            "display": display,
                            "size": e.metadata().map(|m| m.len()).unwrap_or(0),
                        }));
                    }
                }
            }
        }
    };
    push_dir(&data_file("wiki"), "");
    push_dir(&data_file("wiki/topics"), "📚 ");
    out
}

/// BM25 top-k（do_hybrid 词法 lane 同款算式抽出复用）
pub(crate) fn bm25_top<'a>(rows: &'a [ChunkRow], query: &str, k: usize) -> Vec<&'a ChunkRow> {
    // T3c：k1/b/会话降权与驻留 text_scan 同源（HybridParams，缺省=旧常量）
    let hp = hybrid_params();
    let docs: Vec<Vec<String>> = rows.iter().map(|r| tokenize_zh(&r.text)).collect();
    // 字段词袋（file+section，经 tokenize_field_bag 与驻留索引同口径）。
    // W=0 跳过整段（缺省路径零额外分词成本、行为逐位不变）；公式见 HybridParams 注释。
    let field_on = hp.bm25_field_weight != 0.0;
    let docs_field: Vec<Vec<String>> = if field_on {
        rows.iter().map(|r| tokenize_field_bag(&r.file, &r.section)).collect()
    } else { vec![] };
    let q = tokenize_zh(query);
    let n_docs = docs.len() as f64;
    if n_docs == 0.0 { return vec![]; }
    let avgdl = docs.iter().map(|d| d.len() as f64).sum::<f64>() / n_docs;
    let (df_field, avgdl_field) = if field_on {
        let mut df: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
        for d in &docs_field {
            let mut seen = std::collections::HashSet::new();
            for t in d { seen.insert(t.as_str()); }
            for t in seen { *df.entry(t).or_insert(0) += 1; }
        }
        let n_f = docs_field.len().max(1) as f64;
        (df, docs_field.iter().map(|d| d.len() as f64).sum::<f64>() / n_f)
    } else { (std::collections::HashMap::new(), 0.0) };
    let mut df: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for d in &docs {
        let mut seen = std::collections::HashSet::new();
        for t in d { seen.insert(t.as_str()); }
        for t in seen { *df.entry(t).or_insert(0) += 1; }
    }
    let mut scored: Vec<(usize, f64)> = docs.iter().enumerate().map(|(i, d)| {
        let mut s = 0.0;
        for qt in &q {
            let df_t = *df.get(qt.as_str()).unwrap_or(&0) as f64;
            if df_t == 0.0 { continue; }
            let idf = ((n_docs - df_t + 0.5) / (df_t + 0.5) + 1.0).ln();
            let tf = d.iter().filter(|t| *t == qt).count() as f64;
            s += idf * tf * (hp.bm25_k1 + 1.0)
                / (tf + hp.bm25_k1 * (1.0 - hp.bm25_b + hp.bm25_b * d.len() as f64 / avgdl));
        }
        if field_on {
            let dfield = &docs_field[i];
            let mut f = 0.0;
            for qt in &q {
                let df_f = *df_field.get(qt.as_str()).unwrap_or(&0) as f64;
                if df_f == 0.0 { continue; }
                let tf = dfield.iter().filter(|t| *t == qt).count() as f64;
                if tf == 0.0 { continue; }
                let idf = ((n_docs - df_f + 0.5) / (df_f + 0.5) + 1.0).ln();
                f += idf * tf * (hp.bm25_k1 + 1.0)
                    / (tf + hp.bm25_k1
                        * (1.0 - hp.bm25_b + hp.bm25_b * dfield.len() as f64 / avgdl_field));
            }
            s += hp.bm25_field_weight * f;
        }
        if hp.session_dump_penalty != 1.0 && rows[i].file.contains("-session-") {
            s *= hp.session_dump_penalty;
        }
        (i, s)
    }).collect();
    scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
    scored.iter().take(k).map(|(i, _)| &rows[*i]).collect()
}

/// wiki 正文自动生成（0.2.9：用户反馈「wiki 内容少且无自动学习」——图谱 top 实体逐个补正文）。
/// 磁盘缓存即幂等（wiki/{entity}.md 已存在秒回）；纯编号/工单号实体跳过；每轮限量三层可配
/// 防烧配额。
pub(crate) fn wiki_auto_native() -> Result<serde_json::Value, String> {
    let econn = kg_conn();
    let candidates: Vec<(String, f64)> = {
        let conn = econn.as_ref().map_err(|e| e.to_string())?;
        let mut st = conn.prepare(
            "SELECT name, COALESCE(pagerank,0) AS pr FROM kg_entities \
             WHERE length(name)>=2 ORDER BY pr DESC LIMIT 400")
            .map_err(|e| e.to_string())?;
        let it = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?)))
            .map_err(|e| e.to_string())?;
        it.filter_map(row_ok).collect()
    };
    let junk = |name: &str| -> bool {
        let t = name.trim();
        if t.chars().all(|c| c.is_ascii_digit()) { return true; }           // 纯数字/编号
        if t.len() >= 6 && t.chars().all(|c| c.is_ascii_hexdigit()) { return true; } // hash/SHA
        if t == t.to_lowercase() && t.chars().all(|c| c.is_ascii_alphanumeric()) && t.len() >= 8 && !t.contains(' ') { return true; } // 长无分隔串
        false
    };
    let mut generated = 0usize;
    let per_round = per_round_config("ST_WIKI_PER_ROUND", "wiki_per_round", 6); // 0.6.154 三层可配
    let mut skipped_cache = 0usize;
    let mut skipped_junk = 0usize;
    let mut examined = 0usize;
    let mut generated_names: Vec<String> = vec![];
    for (name, pr) in &candidates {
        if generated >= per_round { break; }
        examined += 1;
        if junk(name) { skipped_junk += 1; continue; }
        let r = wiki_generate(name, false);
        if r["cached"].as_bool().unwrap_or(false) { skipped_cache += 1; continue; }
        if r["fallback"].as_bool().unwrap_or(false) {
            // LLM 失败的本地兜底不落盘（wiki_generate 已保证）——停止本轮防止连环失败烧重试
            break;
        }
        if r["error"].as_str().is_some() { continue; }
        generated += 1;
        generated_names.push(name.clone());
        eprintln!("[wiki-auto] {name}（pagerank={pr}）正文已生成");
    }
    Ok(serde_json::json!({
        "ok": true, "generated": generated, "cached": skipped_cache,
        "skipped_junk": skipped_junk, "examined": examined, "pool": candidates.len(),
        "generated_names": generated_names,
    }))
}

// ═══ wiki_roll：Wiki 月度滚动维护═══
// 按陈旧度每月强制重建前 N 页。与 wiki_auto 分工不同：wiki_auto=pagerank 补新页（cached
// 跳过、无陈旧度概念）；本机制=存量页 force 重生（wiki_rev 版本链天然可回滚）。
// 调度：automation_schedules monthly@1@03:37（init_run_schema 首启种排程，缺省开；
// 定义+排程同事务原子对——种子行写失败回滚定义、下次重启自动重试，）；
// 手动触发：queue_add kind=wiki_roll（--dry-run 只出选型报告零重生）。
// 预算：ST_WIKI_ROLL_BUDGET > config wiki_roll_budget_tokens > 默认 250k/轮，llm_usage
// 快照差值逐页对账（crystal 单轮上限同款），0/非法值回落默认——硬顶不可绕（设计）。

/// 跳过缺乏独立语义的泛词，忽略 ASCII 大小写。
pub(crate) const WIKI_ROLL_GENERIC_VETO: &[&str] = &["Plan", "Response", "List", "Result"];

/// 冷却与连败纪律（ runner 实测有效口径的常量化）：单篇失败冷却等待后重试，
/// 重试最多 2 次（即单篇至多 3 跑）；连续失败横跨 ≥3 个不同实体即停本轮（12-02
/// 三轮观测表明修复①：连败计数跨实体去重——单实体毒瘤反复失败只计 1 个 distinct，
/// 不再阻断排名其后的候选；防烧预算语义保留）；篇间串行间隔 ≥5s。
const WIKI_ROLL_MAX_ATTEMPTS: u32 = 3;
const WIKI_ROLL_FAIL_STREAK_STOP: u32 = 3;
const WIKI_ROLL_PAGE_GAP_MS: u64 = 5_000;
const WIKI_ROLL_COOLDOWN_BASE_MS: u64 = 20_000;
/// 12-02 三轮观测表明修复②：llm_not_sent（供应商冷却/日顶等环境性拒绝，未出网零消耗）
/// 不烧 attempt——等待冷却窗恢复后原次别重试。单页等待上限 600s = llm.rs CD_SECS
/// 一个整冷却窗（半开放行到期即探测恢复）；等待切片 30s 轮询（重试即探测，查询
/// 向量经 embed_query_shared 600s 缓存，轮询开销可忽略）。等待整窗仍被拒 = 新冷却
/// 窗或日顶（环境系统性不可用）→ 环境停轮（not_sent_stop），不再逐页空等 600s。
const WIKI_ROLL_NOT_SENT_WAIT_CAP_MS: u64 = 600_000;
const WIKI_ROLL_NOT_SENT_POLL_MS: u64 = 30_000;

/// 一篇 wiki 存量页的陈旧度事实（ 盘点口径）。
#[derive(Debug, Clone)]
pub(crate) struct WikiRollCandidate {
    pub entity: String,
    pub doc_date: String,        // 文档 mtime 日期部分（YYYY-MM-DD 本地时区）
    pub latest_evidence: String, // 该实体语料命中块的 MAX(date)；空串=零语料命中
    pub lag_days: i64,           // 最新证据 − 文档日期（天；负=文档比语料新）
    pub new_blocks: i64,         // 文档日期之后的命中块数（date > doc_date）
}

/// 分级口径（纯函数）：高=滞后≥30 天且新块≥20；中=滞后≥21 且新块≥8；
/// 低=滞后≥8 且新块≥3；其余=新鲜。滚动选型只重做不低于「低」档的页（全新鲜月份
/// 零重生零消耗——不按「top-N 硬凑」把新鲜页也烧一遍）。
pub(crate) fn wiki_roll_grade(lag_days: i64, new_blocks: i64) -> &'static str {
    if lag_days >= 30 && new_blocks >= 20 { "high" }
    else if lag_days >= 21 && new_blocks >= 8 { "mid" }
    else if lag_days >= 8 && new_blocks >= 3 { "low" }
    else { "fresh" }
}

/// 泛词否决判定（纯函数）：名单不区分 ASCII 大小写全等命中即否决。
pub(crate) fn wiki_roll_is_vetoed(entity: &str) -> bool {
    WIKI_ROLL_GENERIC_VETO.iter().any(|v| v.eq_ignore_ascii_case(entity))
}

/// 选型（纯函数，规范「新陈旧者优先」）：① 泛词否决剔除；② 零语料证据剔除（重生
/// 无素材必空转）；③ 低于低档门槛（fresh）剔除；④ 按 (lag_days, new_blocks) 降序、
/// 实体名升序稳定排序取 top-n。返回 (入选, 剔除[ (实体, 原因) ])——剔除清单全量
/// 进报告（可观测红线：每篇为什么没做，报告可查）。
pub(crate) fn wiki_roll_pick(candidates: Vec<WikiRollCandidate>, n: usize)
    -> (Vec<WikiRollCandidate>, Vec<(String, String)>) {
    let mut selected = vec![];
    let mut skipped = vec![];
    for c in candidates {
        if wiki_roll_is_vetoed(&c.entity) {
            skipped.push((c.entity, format!("泛词否决（{}）", c.latest_evidence)));
            continue;
        }
        if c.latest_evidence.is_empty() {
            skipped.push((c.entity, "无语料证据（LIKE 零命中，重生无素材）".into()));
            continue;
        }
        let grade = wiki_roll_grade(c.lag_days, c.new_blocks);
        if grade == "fresh" {
            skipped.push((c.entity, format!(
                "新鲜（滞后 {} 天/新块 {}，低于低档门槛 滞后≥8 且新块≥3）", c.lag_days, c.new_blocks)));
            continue;
        }
        selected.push(c);
    }
    selected.sort_by(|a, b| {
        b.lag_days.cmp(&a.lag_days)
            .then(b.new_blocks.cmp(&a.new_blocks))
            .then(a.entity.cmp(&b.entity))
    });
    let overflow = selected.split_off(n.min(selected.len()));
    skipped.extend(overflow.into_iter()
        .map(|c| (c.entity, format!("未入 top-{n}（陈旧度排名靠后）"))));
    (selected, skipped)
}

/// 单实体证据盘点（入参连接版可测）：命中块数 / MAX(date) / 文档日期后块数，
/// 口径 `(text LIKE ? OR file LIKE ?)`；date 为 ISO 文本列，字典序即时间序。
pub(crate) fn wiki_roll_evidence_in(
    conn: &Connection, entity: &str, doc_date: &str,
) -> Result<(String, i64, i64), rusqlite::Error> {
    let pat = format!("%{entity}%");
    conn.query_row(
        "SELECT COALESCE(MAX(date),''),
                COALESCE(SUM(CASE WHEN date > ?1 THEN 1 ELSE 0 END),0),
                COUNT(*)
         FROM chunks WHERE (text LIKE ?2 OR file LIKE ?2)",
        rusqlite::params![doc_date, pat],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)),
    )
}

/// 全量盘点（生产入口）：枚举 wiki 目录顶层 *.md（topics/ 子目录不动——口径），
/// 文档日期取 mtime 日期部分；逐实体查 kernel.db chunks 证据。目录缺失视为空池
/// （fresh 安装无 wiki 时月度轮空转秒过，不报错不断链）。
/// 返回 (候选, 证据查询失败[(实体, 错误)])——查询失败不 unwrap_or_default 静默吞成
/// 「零证据」，改 warn
/// 留痕（含实体名+错误）并以 evidence_query_failed 独立原因剔除进报告 skipped。
pub(crate) fn wiki_roll_scan_in(wiki_dir: &str, kdb: &str)
    -> Result<(Vec<WikiRollCandidate>, Vec<(String, String)>), String> {
    let conn = Connection::open_with_flags(kdb,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .map_err(|e| format!("kernel.db 打不开: {e}"))?;
    let _ = conn.execute_batch("PRAGMA busy_timeout=8000;");
    let mut out = vec![];
    let mut evidence_failed: Vec<(String, String)> = vec![];
    let entries = match std::fs::read_dir(wiki_dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((out, evidence_failed)),
        Err(e) => return Err(format!("wiki 目录读取失败 {wiki_dir}: {e}")),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() { continue; }                    // topics/ 子目录不递归
        if path.extension().and_then(|e| e.to_str()) != Some("md") { continue; }
        let Some(entity) = path.file_stem().and_then(|s| s.to_str()) else { continue };
        if entity.is_empty() { continue; }
        let doc_date = std::fs::metadata(&path).ok()
            .and_then(|m| m.modified().ok())
            .map(chrono::DateTime::<chrono::Local>::from)
            .map(|t| t.format("%Y-%m-%d").to_string())
            .unwrap_or_else(|| chrono::Local::now().format("%Y-%m-%d").to_string());
        // 查询失败≠零证据——warn 留痕（实体名+错误原文）+ 独立原因剔除
        // （报告 skipped 可查，可观测红线「每篇为什么没做」覆盖到本路径）
        let (latest_evidence, new_blocks, _total) = match
            wiki_roll_evidence_in(&conn, entity, &doc_date) {
            Ok(v) => v,
            Err(e) => {
                log_event("warn", "wiki-roll", &format!(
                    "wiki_roll 证据查询失败，剔除 {entity}（evidence_query_failed）: {e}"));
                evidence_failed.push((entity.to_string(), e.to_string()));
                continue;
            }
        };
        let lag_days = if latest_evidence.is_empty() { 0 } else {
            chrono::NaiveDate::parse_from_str(&latest_evidence, "%Y-%m-%d")
                .ok()
                .zip(chrono::NaiveDate::parse_from_str(&doc_date, "%Y-%m-%d").ok())
                .map(|(e, d)| e.signed_duration_since(d).num_days())
                .unwrap_or(0)
        };
        out.push(WikiRollCandidate {
            entity: entity.to_string(), doc_date, latest_evidence, lag_days, new_blocks,
        });
    }
    Ok((out, evidence_failed))
}

/// 执行核心（依赖全注入可测）：串行逐篇 force 重生——预算快照差值逐页对账（触顶停），
/// 单篇失败冷却重试至多 2 次（首跑观测表明复③：重试不再同参盲重——regen
/// 收 attempt 次别，attempt≥2 素材窗减半），连续失败横跨 ≥3 个不同实体停本轮
/// （12-02 三轮观测表明修复①：连败计数跨实体去重——失败计进出败实体集，单实体反复
/// 失败只计 1 个 distinct 不再阻断全轮；成功清空集合——「连败」语义保持连续性；
/// 系统性故障下多实体接连失败仍 3 个即停，防烧预算语义保留），token_budget 结构化
/// 错误整轮即停（全局预算闸已拦，重试无意义—— 语义）。llm_not_sent（供应商
/// 冷却等环境性拒绝，未出网零消耗）不烧 attempt 不进连败——切片轮询等待冷却窗恢复
/// 后原次别重试（12-02 修复②，单页等待上限 600s），等待整窗仍被拒 = 环境系统性
/// 不可用 → not_sent_stop 停轮（与连败停轮互不污染）。dry_run=true 只出选型
/// 报告零重生。pre_skipped：scan 阶段证据查询失败剔除的 (实体, 错误)——以
/// evidence_query_failed 独立原因并入报告 skipped，与「无语料证据」区分（
/// 可观测红线）。regen 返回 wiki_generate 契约 JSON：成功 {cached:false..}；失败
/// {error}/{fallback:true}（可带 fail_reason 形态短码）；预算 {code:"token_budget"}。
/// 修复④：pages[] 增 fail_reason（成功页 null；失败页取契约短码，契约缺省归 llm_error）
/// 值守一眼归因，替代旧「只知败不知何败」。budget_cap 入参口径：生产恒 >0
/// （per_round_config 对 0/非法回落默认 25 万，硬顶不可绕）；<=0 仅供测试注入表达
/// 「本轮不设独立顶」。
#[allow(clippy::too_many_arguments)]
pub(crate) fn wiki_roll_execute(
    candidates: Vec<WikiRollCandidate>,
    pre_skipped: Vec<(String, String)>,
    dry_run: bool,
    per_round: usize,
    budget_cap: i64,
    mut used_fn: impl FnMut() -> i64,
    mut regen: impl FnMut(&str, usize) -> serde_json::Value,
    mut sleep_ms: impl FnMut(u64),
) -> serde_json::Value {
    let (selected, mut skipped) = wiki_roll_pick(candidates, per_round);
    // scan 阶段证据查询失败的实体以独立原因进报告 skipped，
    // 与「无语料证据」区分（可观测红线：每篇为什么没做，报告可查）
    skipped.extend(pre_skipped.into_iter()
        .map(|(e, err)| (e, format!("证据查询失败剔除（evidence_query_failed）: {err}"))));
    let selected_names: Vec<String> = selected.iter().map(|c| c.entity.clone()).collect();
    let mut regenerated: Vec<String> = vec![];
    let mut failed: Vec<serde_json::Value> = vec![];
    let mut pages: Vec<serde_json::Value> = vec![];
    let mut budget_stop = false;
    let mut fail_streak_stop = false;
    let mut budget_wait_stop = false;
    let mut not_sent_stop = false;
    if !dry_run {
        let total = selected.len();
        // 修复①：连败计数跨实体去重——集合存当前连败涉及的 distinct 实体
        let mut streak_entities: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        for (idx, cand) in selected.iter().enumerate() {
            // 预算硬顶逐页前置对账（llm_usage 快照差值；cap 由 per_round_config 保证 >0）
            if budget_cap > 0 && used_fn() >= budget_cap {
                budget_stop = true;
                for c in &selected[idx..] {
                    skipped.push((c.entity.clone(), "预算触顶未执行（本轮硬顶）".into()));
                }
                break;
            }
            let used0 = used_fn();
            let mut ok = false;
            let mut last_err = String::new();
            let mut last_fail_reason = String::new();
            let mut attempts_used = 0u32;
            let mut budget_wait = false;
            let mut env_not_sent_stop = false;
            let mut not_sent_waited_ms = 0u64;
            let mut attempt = 1u32;
            while attempt <= WIKI_ROLL_MAX_ATTEMPTS {
                attempts_used = attempt;
                let r = regen(&cand.entity, attempt as usize);
                if r["code"].as_str() == Some("token_budget") {
                    // 全局 token 预算闸被拦（窗口滚动恢复后可续）：整轮停，未写盘零损失
                    budget_wait = true;
                    last_err = r["error"].as_str().unwrap_or("token budget").to_string();
                    last_fail_reason = "token_budget".to_string();
                    break;
                }
                // 12-02 三轮观测表明修复②：llm_not_sent=供应商冷却/日顶等环境性拒绝
                //（未出网零 token 消耗）——不烧 attempt 不进连败：切片等待冷却窗恢复
                // 后原次别重试（重试即探测）；等待整窗仍被拒 = 新冷却窗或日顶（环境
                // 系统性不可用）→ not_sent_stop 停轮，不再逐页各空等 600s。
                if r["fail_reason"].as_str() == Some("llm_not_sent") {
                    if not_sent_waited_ms < WIKI_ROLL_NOT_SENT_WAIT_CAP_MS {
                        let slice = WIKI_ROLL_NOT_SENT_POLL_MS
                            .min(WIKI_ROLL_NOT_SENT_WAIT_CAP_MS - not_sent_waited_ms);
                        sleep_ms(slice);
                        not_sent_waited_ms += slice;
                        eprintln!("[wiki-roll] {} LLM 环境拒绝（冷却未恢复），已等 {}s 后原次别重试（不烧 attempt）",
                            cand.entity, not_sent_waited_ms / 1000);
                        continue;
                    }
                    env_not_sent_stop = true;
                    last_err = r["error"].as_str()
                        .map(String::from)
                        .unwrap_or_else(|| "LLM 冷却等待整窗后仍未恢复".into());
                    last_fail_reason = "llm_not_sent".to_string();
                    break;
                }
                if r["error"].as_str().is_some() || r["fallback"].as_bool().unwrap_or(false) {
                    last_err = r["error"].as_str()
                        .map(String::from)
                        .unwrap_or_else(|| "LLM 失败（fallback 预览未落盘）".into());
                    // 修复④：形态短码随契约穿透；旧式契约（无 fail_reason 字段）归 llm_error
                    last_fail_reason = r["fail_reason"].as_str().unwrap_or("llm_error").to_string();
                    if attempt < WIKI_ROLL_MAX_ATTEMPTS {
                        sleep_ms(WIKI_ROLL_COOLDOWN_BASE_MS * u64::from(attempt));
                    }
                    attempt += 1;
                    continue;
                }
                ok = true;
                break;
            }
            let tokens = used_fn() - used0;
            pages.push(serde_json::json!({
                "entity": cand.entity, "attempts": attempts_used, "ok": ok, "tokens": tokens,
                "doc_date": cand.doc_date, "latest_evidence": cand.latest_evidence,
                "lag_days": cand.lag_days, "new_blocks": cand.new_blocks,
                // 首跑观测表明复④：失败归因短码（truncated/timeout/llm_not_sent/
                // llm_error/no_material…），成功页 null——值守一眼归因
                "fail_reason": if ok { serde_json::Value::Null }
                    else { serde_json::json!(if last_fail_reason.is_empty() { "llm_error" } else { last_fail_reason.as_str() }) },
            }));
            if budget_wait {
                budget_wait_stop = true;
                failed.push(serde_json::json!({"entity": cand.entity, "error": last_err,
                    "reason": "token_budget"}));
                for c in &selected[idx + 1..] {
                    skipped.push((c.entity.clone(), "token 预算被拦未执行（窗口滚动恢复后下轮续）".into()));
                }
                break;
            }
            if ok {
                regenerated.push(cand.entity.clone());
                streak_entities.clear(); // 成功清空连败集合（「连败」连续性语义）
                eprintln!("[wiki-roll] {} 重生完成（尝试 {attempts_used} 次，{tokens} tokens）",
                    cand.entity);
            } else if env_not_sent_stop {
                // 修复②：环境性停轮——该页归因 llm_not_sent 记 failed（不算连败），
                // 余下页不再逐页空等 600s，标 skipped 留痕（可观测红线）
                not_sent_stop = true;
                failed.push(serde_json::json!({"entity": cand.entity, "error": last_err,
                    "fail_reason": "llm_not_sent"}));
                eprintln!("[wiki-roll] {} LLM 环境冷却等待整窗仍未恢复，停轮（不进连败计数）",
                    cand.entity);
                for c in &selected[idx + 1..] {
                    skipped.push((c.entity.clone(),
                        "LLM 冷却等待整窗仍未恢复（环境性不可用），本轮提前停".into()));
                }
                break;
            } else {
                failed.push(serde_json::json!({"entity": cand.entity, "error": last_err,
                    "fail_reason": if last_fail_reason.is_empty() { "llm_error" } else { last_fail_reason.as_str() }}));
                // 修复①：跨实体去重——同一实体反复失败只计 1 个 distinct
                streak_entities.insert(cand.entity.clone());
                eprintln!("[wiki-roll] {} 失败（尝试 {attempts_used} 次，连败 {}，跨 {} 个不同实体）",
                    cand.entity, streak_entities.len(), streak_entities.len());
                if streak_entities.len() >= WIKI_ROLL_FAIL_STREAK_STOP as usize {
                    fail_streak_stop = true;
                    for c in &selected[idx + 1..] {
                        skipped.push((c.entity.clone(),
                            "连续 3 篇（跨 3 个不同实体）失败提前停轮（冷却重试纪律）".into()));
                    }
                    break;
                }
            }
            if idx + 1 < total { sleep_ms(WIKI_ROLL_PAGE_GAP_MS); } // 篇间串行间隔
        }
    }
    let used = used_fn();
    serde_json::json!({
        "ok": true,
        "kind": "wiki_roll",
        "mode": if dry_run { "dry_run" } else { "regenerate" },
        "examined": selected_names.len() + skipped.len(),
        "selected": selected_names,
        "regenerated": regenerated,
        "failed": failed,
        "skipped": skipped.iter().map(|(e, r)| serde_json::json!({"entity": e, "reason": r})).collect::<Vec<_>>(),
        "pages": pages,
        "budget": {"cap": budget_cap, "used": used,
                   "stop": budget_stop, "wait_stop": budget_wait_stop},
        "fail_streak_stop": fail_streak_stop,
        "not_sent_stop": not_sent_stop,
        "per_round": per_round,
    })
}

/// 生产入口（queue kind=wiki_roll；argv --dry-run 只出选型报告零重生）。
/// 选型→执行全走本地库与 wiki_generate(force=true)（与 waves 经 /api/wiki_gen 同核心，
/// wiki_rev 版本链天然可回滚）；预算三层配置缺省 250k，0/非法回落默认（硬顶不可绕）。
pub(crate) fn wiki_roll_run(dry_run: bool) -> Result<serde_json::Value, String> {
    let wiki_dir = data_file("wiki");
    let (candidates, evidence_failed) = wiki_roll_scan_in(&wiki_dir, &kernel_db())?;
    let per_round = per_round_config("ST_WIKI_ROLL_PER_ROUND", "wiki_roll_per_round", 10);
    let budget_cap = per_round_config("ST_WIKI_ROLL_BUDGET", "wiki_roll_budget_tokens", 250_000) as i64;
    let snap0 = crate::queue::llm_usage_snapshot();
    let used_fn = move || crate::queue::llm_usage_snapshot().1 - snap0.1;
    // 首跑观测表明复③：冷却重试透传 attempt 次别——attempt≥2 素材窗减半
    //（wiki_generate_attempt），不再同参盲重
    let regen = |e: &str, attempt: usize| wiki_generate_attempt(e, true, attempt);
    let sleep_ms = |ms: u64| std::thread::sleep(std::time::Duration::from_millis(ms));
    let report = wiki_roll_execute(candidates, evidence_failed, dry_run, per_round, budget_cap,
        used_fn, regen, sleep_ms);
    log_event("info", "wiki-roll", &format!("月度滚动维护完成: {}", report.to_string()));
    Ok(report)
}

/// LLM 失败本地兜底预览（纯函数可测）。原实现用字面 `\n`
/// 拼串（历史对齐残留），预览里出现的是两个可见字符而非换行——Markdown 渲染
/// 挤成一行。 listing 路已定案改真实换行，兜底预览同步修直：标题后空行、
/// 条目各占一行（前 6 条记忆，正文截 120 字与原口径一致）。
pub(crate) fn wiki_fallback_preview(entity: &str, mems: &[(f32, String, String)]) -> String {
    let mut o = format!("# {entity}\n\n");
    for (_, title, content) in mems.iter().take(6) {
        let c: String = content.chars().take(120).collect();
        o += &format!("- {title}: {c}\n");
    }
    o
}

/// 素材新鲜度窗口（纯函数可测）：BM25 相关池内按 date 降序取前 k 条。修复沙盒实测盲区
/// in-process wiki_generate 的语料窗恒按 BM25 分排序，
/// 最旧块常占满 15 席——重生后引用仍指向旧证据（ 盲区在 wiki_gen_api 已由
/// ORDER BY date DESC 修复，本路径为评审遗漏同款）。date 为 ISO 文本列，字典序即
/// 时间序；空 date 行排尾不劣于旧行为；同日期保 BM25 序（稳定排序，相关性为池不变）。
pub(crate) fn wiki_material_window(mut pool: Vec<&ChunkRow>, k: usize) -> Vec<&ChunkRow> {
    pool.sort_by(|a, b| b.date.cmp(&a.date));
    pool.truncate(k);
    pool
}

// 限制生成长度，避免长上下文耗尽输出预算。
/// 修复②：max_tokens 16000→6000。口径 = 页面硬上限 2000 字 × ~2 tokens/字 × 1.5
/// 安全系数。超时校准：全库统一 sync_http_client 固定 240s——6000 tokens 生成按
/// 30–60 tok/s 估 100–200s，留有余量；旧 16000 按 30 tok/s 需 ~530s 必超时（或顶格
/// 吃满产出空 text 形态）。无需参数化超时。
pub(crate) const WIKI_GEN_MAX_TOKENS: i64 = 6000;
/// 修复①：素材字符总量上限（BM25 池裁尾闸，date 窗 15 席之上的第二道闸）。
/// 12,000 字符 ≈ 6k CJK tokens——单块行 ≤~430 字符（corpus_listing_line 400 字截断）
/// 下常规 15 席窗不受影响，仅大素材窗（53 块级）裁掉低相关尾部。
pub(crate) const WIKI_MATERIAL_CHAR_CAP: usize = 12_000;
/// 常规素材窗，
/// 修复③重试减半的推演基数。
const WIKI_MEM_WINDOW: usize = 30;
const WIKI_CHUNK_WINDOW: usize = 15;

/// 修复③：尝试次别 → 素材窗参数（纯函数可测）。attempt 1 常规窗；attempt≥2 素材
/// 全线减半（记忆 30→15、语料 15→7、字符上限 12000→6000）——截断/超时形态下以更小
/// 素材窗重试（输入更短、要点更聚焦，成功率高于同参盲重；首跑观测表明同参 ×3 全灭）。
pub(crate) fn wiki_window_params(attempt: usize) -> (usize, usize, usize) {
    if attempt <= 1 {
        (WIKI_MEM_WINDOW, WIKI_CHUNK_WINDOW, WIKI_MATERIAL_CHAR_CAP)
    } else {
        (WIKI_MEM_WINDOW / 2, WIKI_CHUNK_WINDOW / 2, WIKI_MATERIAL_CHAR_CAP / 2)
    }
}

/// 修复①：素材字符总量上限（纯函数可测）。入参 pool 恒为 bm25_top 出口（BM25 降序）；
/// 逐块按 corpus_listing_line 同口径（400 字截断+行头）累计字符，累计将超上限即截到
/// 当前前缀（top-K 块保 BM25 相关序）。闸必须落在 date 重排之前——wiki_material_window
/// 的 date 排序会打乱 BM25 序，重排后无从按分数裁尾。首块无条件保留（最相关块兜底，
/// 空素材窗比超窗更伤生成质量）。
pub(crate) fn wiki_material_budget(pool: Vec<&ChunkRow>, max_chars: usize) -> Vec<&ChunkRow> {
    let mut acc = 0usize;
    let mut out: Vec<&ChunkRow> = vec![];
    for r in pool {
        let line_chars = crate::corpus_listing_line(&r.file, &r.text).chars().count();
        if !out.is_empty() && acc + line_chars > max_chars { break; }
        acc += line_chars;
        out.push(r);
    }
    out
}

/// 修复①：生成提示词（纯函数可测）。删「篇幅不限——素材能支撑多详尽就写多详尽」
/// （直接诱导无界输出顶格的病灶原文），改明确结构预算：正文 800–1500 字、硬上限
/// 2000 字、宁可概括不可铺陈。素材极极端态仍由 30000 字符兜底截断收口（沿用）。
pub(crate) fn wiki_build_prompt(entity: &str, listing: &str) -> String {
    format!(
        "你是资深知识库 Wiki 编辑。围绕实体「{entity}」，把以下素材综合成一篇深度参考文章（Markdown）。\
         篇幅预算：正文 800–1500 字，硬上限 2000 字——宁可概括不可铺陈，超出预算的细节宁可舍弃，\
         素材多时优先提炼跨来源的高价值结论，禁止逐条罗列。\n\
         结构要求（按素材充分程度取舍，素材不足以支撑的小节可省略）：\n\
         ## 角色定位 —— 这个实体在本团队工作中是什么、解决什么问题\n\
         ## 架构与组成 —— 关键模块/子域/数据流\n\
         ## 关键决策与口径 —— 沉淀过的决策、业务规则、阈值口径\n\
         ## 事故与教训 —— 踩过的坑、修复史\n\
         ## 关联模块 —— 与哪些实体协作、上下游关系\n\
         ## 常见问题 —— 高频疑问与答案\n\n\
         每个论断尽量标注来源（[记忆]/[语料:文件名]）；不要逐条复述素材，要综合提炼；\
         素材没有支撑的内容不要编造。\n\n\
         素材：\n{listing}"
    )
}

/// 修复④：LLM 失败形态 → 报告 fail_reason 短码（纯函数可测）。truncated=空产出
/// （顶格截断形态，与 finish_reason=length 同归此码）；timeout=客户端超时；
/// llm_not_sent=预算闸/无供应商（未出网，非生成态）；其余（网络错/HTTP 非 2xx/
/// 解析失败）归 llm_error。
pub(crate) fn wiki_fail_reason(err: &crate::LlmSendError) -> &'static str {
    match err {
        crate::LlmSendError::NotSent(_) => "llm_not_sent",
        crate::LlmSendError::AttemptFailedWhy("empty_content") => "truncated",
        crate::LlmSendError::AttemptFailedWhy("timeout") => "timeout",
        crate::LlmSendError::AttemptFailedWhy(_) => "llm_error",
        crate::LlmSendError::AttemptFailed => "llm_error",
    }
}

/// 兼容壳（attempt=1 常规窗）。修复①②（prompt 篇幅预算/max_tokens 6000/12k 素材闸）
/// 经本壳同步作用于全部调用方：wiki_auto 补页（agent.rs）/ wiki_batch·wiki_regen 队列
/// （memhealth.rs）/ st-kernel wiki CLI（bootstrap.rs）——同受益（原同病：无界篇幅+顶格）。
/// 注意：waves 与 CLI `wiki gen` 走 lib.rs wiki_gen_api **独立实现**，不经本壳——
/// 该路径的无界篇幅病灶（lib.rs「篇幅不限」+16000）未同步修复，属跟进票范围。
pub(crate) fn wiki_generate(entity: &str, force: bool) -> serde_json::Value {
    wiki_generate_attempt(entity, force, 1)
}

/// 尝试次别参数化（首跑观测表明复③）：wiki_roll 冷却重试不再同参盲重，
/// attempt≥2 素材窗减半重试；失败形态经 wiki_fail_reason 判定后随契约 JSON 出口
///（fail_reason），wiki_roll_execute 记入报告 pages[].fail_reason。
/// 其余契约与既有 wiki_generate 逐项一致：成功 {cached:false..}；缓存 {cached:true..}；
/// 失败 {fallback:true, fail_reason, ..} 不落盘；预算 {code:"token_budget"}。
pub(crate) fn wiki_generate_attempt(entity: &str, force: bool, attempt: usize) -> serde_json::Value {
    let cache = data_file(&format!("wiki/{entity}.md"));
    if !force {
        if let Ok(s) = std::fs::read_to_string(&cache) {
            return serde_json::json!({"cached": true, "content": s});
        }
    }
    let conn = Connection::open(&kernel_db()).expect("kernel.db");
    let rows = load_chunks(&conn);
    // 素材：记忆向量召回 top30（attempt≥2 减半 15）+ 语料 BM25 相关池 top60 → 字符
    // 总量上限裁尾（修复①）→ date 降序取 15（attempt≥2 减半 7）（wiki_roll 票
    // 素材新鲜度对齐，见 wiki_material_window 注； 深度版口径）
    let (mem_k, chunk_k, char_cap) = wiki_window_params(attempt);
    let qv = embed_query_shared(entity);
    let mems: Vec<(f32, String, String)> = {
        let mut stmt = conn.prepare("SELECT title, content, vector FROM memories WHERE status='active'").unwrap();
        let v: Vec<(f32, String, String)> = stmt.query_map([], |r| {
            let title: String = r.get(0)?;
            let content: String = r.get(1)?;
            let vb: Vec<u8> = r.get(2)?;
            Ok((cosine(&qv, &blob_to_vec(&vb)), title, content))
        }).unwrap().flatten().collect();
        let mut v = v;
        v.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap());
        // 深度版：与 wiki_gen_api 同口径（30 条×400 字；减半轮 15 条）
        v.into_iter().take(mem_k).collect()
    };
    let chunks: Vec<&ChunkRow> = wiki_material_window(
        wiki_material_budget(bm25_top(&rows, entity, 60), char_cap), chunk_k);
    if mems.is_empty() && chunks.is_empty() {
        return serde_json::json!({"error": format!("无相关素材：{entity}"), "fail_reason": "no_material"});
    }
    // 字面 "\n" 对齐已无意义，改真实换行提升长文生成质量
    let mut listing = String::new();
    for (_, title, content) in &mems {
        let c: String = content.chars().take(400).collect();
        listing += &format!("\n[记忆] {title}: {c}");
    }
    for r in &chunks {
        // H 票 同型截断收口：复用 lib.rs corpus_listing_line（全名+400 字，与 wiki_gen 同口径）
        listing += &crate::corpus_listing_line(&r.file, &r.text);
    }
    // 旧实现切片按字符；Rust String 按字节，truncate 必须回退到字符边界（30000 兜底沿用）
    let listing = match listing.char_indices().nth(30000) {
        Some((i, _)) => listing[..i].to_string(),
        None => listing,
    };
    let prompt = wiki_build_prompt(entity, &listing);
    let out = match crate::llm::llm_chat_as_reason(
        "你是知识 Wiki 编辑，输出纯文章正文（可含多级标题）。", &prompt, WIKI_GEN_MAX_TOKENS,
        "kernel_sync")
    {
        Ok(t) => t,
        Err(e) => {
            // 预算被拦优先返回可等待错误（无 content——自动轮下次自然重试，不落盘保证可恢复）
            if let Some(reason) = token_budget_check().err() {
                return serde_json::json!({"ok": false, "code": "token_budget", "error": reason,
                    "retry_after_secs": token_retry_after_secs()});
            }
            // 本地兜底只做即时预览，不落盘不缓存——LLM 失败产物一旦缓存会挡住后续轮次的真实生成。
            // 修复④：失败形态短码随契约出口（truncated/timeout/llm_not_sent/llm_error）
            let fr = wiki_fail_reason(&e);
            let o = wiki_fallback_preview(entity, &mems);
            return serde_json::json!({"cached": false, "fallback": true, "fail_reason": fr,
                "title": entity, "content": o,
                "sources": {"memories": mems.len(), "chunks": chunks.len(), "crystals": 0}});
        }
    };
    // 落盘统一走 wiki_write_with_rev——覆写前旧文快照进 artifacts 版本链
    //（id=wiki:{entity}、kind=wiki_rev；与 lib wiki_gen_api 落盘段共调同一核心，
    // 快照钩子单点）。幂等缓存秒回路径（!force 且文件存在）在函数头已 return，
    // 不进落盘函数，天然不触发快照。失败容忍口径不变（.ok）。
    wiki_write_with_rev(entity, &out).ok();
    serde_json::json!({"cached": false, "title": entity, "content": out,
        "sources": {"memories": mems.len(), "chunks": chunks.len(), "crystals": 0}})
}

// extraction（旧版实现 直译：云 LLM 萃取 + 噪声过滤 + 高置信自动入/低置信 pending）----------

pub(crate) const NOISE_PATTERNS: &[&str] = &[
    r"(?i)^(好的|嗯|哦|行|ok|是的|对)$",
    r"^(谢谢|感谢|多谢)",
    r"(?i)^(测试|test|测试一下|试试)",
    r"(?i)^(你好|hello|hi|嗨)",
    r"^\d{1,2}:\d{2}", // Python re.match 锚定开头：只拦开头时间戳
    r"^(已|已读|收到)",
];
pub(crate) const MIN_MEANINGFUL_LEN: usize = 15;

pub(crate) fn is_noise(content: &str) -> bool {
    let c = content.trim();
    if c.chars().count() < MIN_MEANINGFUL_LEN { return true; }
    for p in NOISE_PATTERNS {
        if regex::Regex::new(p).unwrap().is_match(c) { return true; }
    }
    false
}

pub(crate) fn rule_fallback(text: &str) -> Vec<serde_json::Value> {
    // LLM 不可用：评审报告的问题行
    let re = regex::Regex::new(r"【[高中低]】[^\n]{8,}").unwrap();
    re.find_iter(text).take(5).map(|m| {
        let s = m.as_str();
        let title: String = s.chars().skip(3).take(20).collect();
        serde_json::json!({"title": title, "content": s.trim(),
            "type": "lesson",
            "importance": if s.contains("【高】") { 0.7 } else { 0.5 },
            "confidence": 0.6})
    }).collect()
}

pub(crate) fn classify_memory(content: &str) -> Option<String> {
    let r = llm_chat_json(
        "Classify one durable memory into exactly one unit_type.\n\
         Use the closed vocabulary only:\n\
         - fact: A stable objective statement, observation, or data point.\n\
         - preference: A user's preferred behavior, style, or constraint.\n\
         - decision: A committed choice, tradeoff, or rejected alternative.\n\
         - plan: An intended future action, roadmap item, or open next step.\n\
         - procedure: A reusable how-to, runbook, command sequence, or workflow.\n\
         - learning: A reusable lesson, gotcha, correction, or failure pattern.\n\
         - context: Background context, project state, or scoping information.\n\
         Output JSON: {\"unit_type\": \"<one of above>\"}",
        &format!("Memory to classify: {}", {
            let mut c = content.to_string();
            let n = c.char_indices().nth(500).map(|(i, _)| i).unwrap_or(c.len());
            c.truncate(n);
            c
        }), 100)?;
    let t = r["unit_type"].as_str()?.to_string();
    const OK: &[&str] = &["fact", "preference", "decision", "plan", "procedure", "learning", "context"];
    if OK.contains(&t.as_str()) { Some(t) } else { None }
}

pub(crate) fn extract_candidates(text: &str) -> Vec<serde_json::Value> {
    let body: String = {
        let mut t = text.to_string();
        let n = t.char_indices().nth(4000).map(|(i, _)| i).unwrap_or(t.len());
        t.truncate(n);
        t
    };
    let r = llm_chat_json(
        "你是工作知识萃取器。从评审报告/事故复盘文本中提取值得长期记住的知识条目。\
         要求：一条知识一个可独立理解的句子；含教训/决策/规则时选对应类型。\
         字段：title(短标题), content(一句话知识), \
         type(fact/decision/lesson/preference), importance(0到1), confidence(0到1)。最多4条。",
        &format!("文本：\n{body}"), 1400);
    if let Some(serde_json::Value::Array(arr)) = r {
        if !arr.is_empty() { return arr; }
    }
    rule_fallback(&body)
}

pub(crate) fn ensure_pending(conn: &Connection) {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS pending(
           id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
           importance REAL, confidence REAL, source_ref TEXT, created_at TEXT,
           space_id TEXT NOT NULL DEFAULT 'default');").unwrap();
    // 存量库补列（生产 kernel.db 已有——列由更早版本写入；此处幂等兜底
    // 新装/旧沙箱，ALTER 已存在时静默失败即所需）
    let _ = conn.execute("ALTER TABLE pending ADD COLUMN space_id TEXT NOT NULL DEFAULT 'default'", []);
}

/// （，评审 ）：按授权空间列 pending（身份作用域版）。
/// space 双通道语义同 claims_check_api（lib.rs T5 注释）：空格集=空结果（调用方
/// gate 已拒空身份）；未写 space_id 的行缺省 'default'（DDL 同口径）。
pub(crate) fn list_pending_scoped(limit: usize, spaces: &[String]) -> Vec<serde_json::Value> {
    if spaces.is_empty() { return vec![] }
    let conn = Connection::open(&kernel_db()).expect("kernel.db");
    ensure_pending(&conn);
    let ph = std::iter::repeat("?").take(spaces.len()).collect::<Vec<_>>().join(",");
    let sql = format!(
        "SELECT id,title,content,type,importance,confidence,source_ref,COALESCE(created_at,'') \
         FROM pending WHERE space_id IN ({ph}) ORDER BY created_at DESC LIMIT ?");
    let mut stmt = conn.prepare(&sql).unwrap();
    let lim = limit as i64;
    let mut params: Vec<&dyn rusqlite::ToSql> = spaces.iter()
        .map(|s| s as &dyn rusqlite::ToSql).collect();
    params.push(&lim);
    stmt.query_map(params.as_slice(), |r| {
        Ok(serde_json::json!({
            "id": r.get::<_, String>(0)?, "title": r.get::<_, String>(1)?,
            "content": r.get::<_, String>(2)?, "type": r.get::<_, String>(3)?,
            "importance": r.get::<_, f64>(4)?, "confidence": r.get::<_, f64>(5)?,
            "source_ref": r.get::<_, String>(6)?,
            // 审计修复【P3】：与 root 路径 list_pending 行形状统一——补 created_at
            // （原身份域行缺列，feed 卡片经本路径无日期）
            "created_at": r.get::<_, String>(7)?,
        }))
    }).unwrap().flatten().collect()
}

pub(crate) fn list_pending(limit: usize) -> Vec<serde_json::Value> {
    let conn = Connection::open(&kernel_db()).expect("kernel.db");
    ensure_pending(&conn);
    let mut stmt = conn.prepare(
        "SELECT id,title,content,type,importance,confidence,source_ref,COALESCE(created_at,'') \
         FROM pending ORDER BY created_at DESC LIMIT ?").unwrap();
    stmt.query_map([limit as i64], |r| {
        Ok(serde_json::json!({
            "id": r.get::<_, String>(0)?, "title": r.get::<_, String>(1)?,
            "content": r.get::<_, String>(2)?, "type": r.get::<_, String>(3)?,
            "importance": r.get::<_, f64>(4)?, "confidence": r.get::<_, f64>(5)?,
            "source_ref": r.get::<_, String>(6)?,
            // feed 透传 created_at（原 null，pending 卡片无日期）
            "created_at": r.get::<_, String>(7)?,
        }))
    }).unwrap().flatten().collect()
}

pub(crate) fn enqueue_outbox(conn: &Connection, space: &str, object_type: &str,
                  object_id: &str, op: &str, base_rev: i64, rev: i64, payload: &serde_json::Value) {
    let dev = device_id();
    // event_id 用 uuid_v4——原 {dev}:{MAX(id)+1} 读号与 INSERT 分离，两处并发
    // 入队拿到同一 seq 时后者被 OR IGNORE 静默吞掉（丢同步事件）；uuid 全局唯一后
    // OR IGNORE 保留无害（event_id UNIQUE 约束退化为纯兜底）
    let event_id = format!("{dev}:{}", uuid_v4());
    conn.execute(
        "INSERT OR IGNORE INTO outbox(event_id,space_id,object_type,object_id,op,base_revision,revision,payload,created_at)
         VALUES(?,?,?,?,?,?,?,?, datetime('now'))",
        rusqlite::params![event_id, space, object_type, object_id, op, base_rev, rev,
                          payload.to_string()]).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
}

/// push 响应解析——仅 status=accepted 的 event_id 算确认落账。
/// rejected/conflict/缺 status（如 {"error":...} 条目）一律不算：保留 outbox 待重推。
/// conflict 服务端已记 flags 但未镜像，重推时 dup→accepted 自然收敛确认。
pub(crate) fn push_accepted_ids(resp: &serde_json::Value) -> std::collections::HashSet<String> {
    resp["results"].as_array().map(|arr| arr.iter()
        .filter(|r| r["status"].as_str() == Some("accepted"))
        .filter_map(|r| r["event_id"].as_str().map(str::to_string))
        .collect()).unwrap_or_default()
}

/// ═══ 空间级令牌权限 + 通道定型 ═══
/// 同步面（push/pull/blob）统一 Bearer 鉴权：tokens.json 沿旧格式
/// {"<token>": {"user","role","created"[,"spaces":[...]]}}。逐请求读盘——撤销/改权即时生效。
pub(crate) fn sync_bearer_auth(headers: &axum::http::HeaderMap) -> Result<serde_json::Value, String> {
    let auth = headers.get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok()).unwrap_or_default();
    let Some(tok) = auth.strip_prefix("Bearer ").map(str::trim).filter(|t| !t.is_empty()) else {
        return Err("missing bearer token".into());
    };
    let toks = tokens_materialize();
    let ent = &toks[tok];
    if !ent.is_object() { return Err("invalid token".into()); }
    Ok(ent.clone())
}

/// /mcp 远程单头直连——Bearer 缺失时接受主 key（中间件已验 x-shutong-key，
/// 此处恒时复核一次防绕过）；tokens.json 通道保留给成员令牌。本地无 key 仍须 Bearer。
#[allow(dead_code)] // 仅供测试或独立二进制使用。
pub(crate) fn mcp_owner_key_ok(headers: &axum::http::HeaderMap, cfg: &serde_json::Value) -> bool {
    let Some(provided) = headers.get("x-shutong-key").and_then(|v| v.to_str().ok())
        .map(str::trim).filter(|t| !t.is_empty()) else { return false };
    let mk = secret_resolve(cfg["key"].as_str().unwrap_or_default());
    !mk.is_empty() && key_matches(provided, &mk)
}

/// 令牌对空间是否有权限：显式 spaces 列表优先；未声明时 admin=全空间（向后兼容旧令牌），其余角色仅 default。
/// 「默认空间不等于公开空间」——非 admin 未声明 spaces 一律只见到 default。
pub(crate) fn token_space_allowed(ent: &serde_json::Value, space: &str) -> bool {
    if let Some(list) = ent["spaces"].as_array() {
        return list.iter().any(|v| v.as_str() == Some(space));
    }
    ent["role"].as_str() == Some("admin") || space == "default"
}

/// pump 推送凭证：优先 ST_SYNC_TOKEN（成员桌面持服务端签发的同步专用令牌），
/// 否则回落本地 tokens.json 首个令牌（同机 A/B 双实例联测场景）。
pub(crate) fn sync_push_token() -> Option<String> {
    if let Ok(t) = std::env::var("ST_SYNC_TOKEN") { return Some(t); }
    let file = std::fs::read_to_string(data_file("tokens.json")).ok()?;
    let toks: serde_json::Value = serde_json::from_str(&file).ok()?;
    toks.as_object()?.keys().next().cloned()
}

pub(crate) fn remember_core(emb: &mut Embedder, content: &str, title: &str,
                 mtype: &str, imp: f64, cap: f64, owner: &str) -> serde_json::Value {
    crate::memory::write::remember_core(emb, content, title, mtype, imp, cap, owner)
}

/// 规范化事件日期：只收 YYYY-MM-DD（或其后紧跟 T/空格分隔符的完整时间戳），其余一律空串（回落 created_at）
pub(crate) fn normalize_event_date(raw: &str) -> String {
    let raw = raw.trim();
    if raw.len() < 10 { return String::new(); }
    let (date, tail_ok) = (raw.get(0..10).unwrap_or(""), raw.as_bytes().get(10));
    let tail_ok = match tail_ok {
        None => true,                     // 恰好 10 位
        Some(b'T') | Some(b' ') => true,  // 带时间部分的 RFC 形态
        _ => false,                       // 其余后缀视为垃圾串
    };
    if tail_ok && chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").is_ok() {
        date.to_string()
    } else { String::new() }
}

/// 事件窗开区间哨兵（ISO 日期串字典序比较用）
pub(crate) const EVENT_WIN_MIN: &str = "0000-01-01";
pub(crate) const EVENT_WIN_MAX: &str = "9999-12-31";

/// 解析事件时间窗参数（event_from/event_to；只给一端时另一端取开区间极值）
pub(crate) fn event_win_from(body: &serde_json::Value) -> Option<(String, String)> {
    let from = body["event_from"].as_str().map(normalize_event_date).unwrap_or_default();
    let to = body["event_to"].as_str().map(normalize_event_date).unwrap_or_default();
    if from.is_empty() && to.is_empty() { return None; }
    Some((
        if from.is_empty() { EVENT_WIN_MIN.into() } else { from },
        if to.is_empty() { EVENT_WIN_MAX.into() } else { to },
    ))
}

#[allow(dead_code)]
pub(crate) fn remember_core_event(emb: &mut Embedder, content: &str, title: &str,
                 mtype: &str, imp: f64, cap: f64, source_ref: &str, event_date: &str,
                 owner: &str) -> serde_json::Value {
    crate::memory::write::remember_core_event(
        emb, content, title, mtype, imp, cap, source_ref, event_date, owner,
    )
}

/// 带空间归属的写入链（thin wrapper；核心实现见 `crate:memory:write`）。
pub(crate) fn remember_core_event_spaced(emb: &mut Embedder, content: &str, title: &str,
                 mtype: &str, imp: f64, cap: f64, source_ref: &str, event_date: &str,
                 space: &str, owner: &str) -> serde_json::Value {
    crate::memory::write::remember_core_event_spaced(
        emb, content, title, mtype, imp, cap, source_ref, event_date, space, owner,
    )
}

/// 记忆持久化核心的兼容转发入口（核心实现见 `crate:memory:write:remember_event_persist`）。
#[allow(dead_code)]
pub(crate) fn remember_event_persist(vec: &[f32], content: &str, title: &str,
                 mtype: &str, imp: f64, cap: f64, source_ref: &str, event_date: &str,
                 space: &str, owner: &str) -> serde_json::Value {
    crate::memory::write::remember_event_persist(
        vec, content, title, mtype, imp, cap, source_ref, event_date, space, owner,
    )
}

// ═══ 萃取抑制指纹表（WeKnora P1 吸收）═══
// 语义：拒绝/转正后的内容指纹入 memory.db extraction_fingerprints，后续萃取遇同
// 指纹候选直接丢弃——「表存在即为止重」。防泄漏红线：只存 topic（标题摘要）+指纹，
// 绝不存原文。scope 维度：复合主键 (space_id, content_sha1)
// WeKnora 原设计唯一索引 (scope, fingerprint) 同构；A 空间拒绝不影响 B 空间
// 同文提取。TTL：config extraction.fp_ttl_days 缺省 90、0=永不过期（防表膨胀；
// forget/归档不清指纹——拒绝语义在 TTL 窗内持久）。

/// 指纹口径：候选内容全文（trim 归一，读写两侧同口径）sha1 十六进制小写——单条
/// 记忆文本，与 chunks 的 file_content_sig（sha256）分属两套口径，互不复用。
pub(crate) fn extraction_fp_sha1(content: &str) -> String {
    use sha1::{Digest, Sha1};
    let mut d = Sha1::new();
    d.update(content.trim().as_bytes());
    format!("{:x}", d.finalize())
}

/// TTL 配置（与 auto_accept 同读法：config.json extraction 节）：缺省 90 天；
/// 0=永不过期；负值并入 0（防误配意外清表——永不过期是最保守侧）。
pub(crate) fn extraction_fp_ttl_days() -> i64 {
    let mut v = 90i64;
    if let Ok(t) = std::fs::read_to_string(data_file("config.json")) {
        if let Ok(cfg) = serde_json::from_str::<serde_json::Value>(&t) {
            if let Some(x) = cfg["extraction"]["fp_ttl_days"].as_i64() { v = x; }
        }
    }
    v.max(0)
}

/// 指纹表 DDL（幂等，缺表自动补——「表存在即为止重」由建表动作自身保证）。
/// 返回连接供后续读写；开库/建表失败如实 Err（调用方降级）。
fn extraction_fp_conn() -> Result<Connection, String> {
    let conn = mem_db_raw().map_err(|e| e.to_string())?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS extraction_fingerprints(
           space_id TEXT NOT NULL DEFAULT 'default', content_sha1 TEXT NOT NULL,
           action TEXT NOT NULL, topic TEXT DEFAULT '', created_at TEXT DEFAULT '',
           PRIMARY KEY(space_id, content_sha1));")
        .map_err(|e| e.to_string())?;
    Ok(conn)
}

/// 写指纹（action=rejected/transferred；space=指纹归属空间，空串归 default）。
/// INSERT OR REPLACE：同空间同内容二次裁决刷新 action 与 created_at（TTL 窗重起）。
/// topic 判据（ 红线收尾）：候选 content ≤60 字符（topic 60 上限装得下全文——
/// 实测 36 字符正文可整体塞进 topic 列）或 topic 是 content 子串（rule_fallback
/// 标题即原文 3..23 切片的原文形态）时一律置空串，只留指纹。
/// memory.db 不可用/写失败降级 warn 跳过——指纹缺失的代价（重复提候选）远低于
/// 断裁决/萃取主链（B4 放行哲学），不入事务不回滚主链。
pub(crate) fn extraction_fp_write(content: &str, action: &str, topic: &str, space: &str) {
    let body = content.trim();
    if body.is_empty() { return; }
    let fp = extraction_fp_sha1(body);
    let mut topic: String = topic.trim().chars().take(60).collect();
    if body.chars().count() <= 60 || (!topic.is_empty() && body.contains(topic.as_str())) {
        topic.clear();
    }
    let space = if space.trim().is_empty() { "default" } else { space.trim() };
    let conn = match extraction_fp_conn() {
        Ok(c) => c,
        Err(e) => {
            log_event("warn", "extraction", &format!("指纹写入跳过（指纹表不可用）: {e}"));
            return;
        }
    };
    if let Err(e) = conn.execute(
        "INSERT OR REPLACE INTO extraction_fingerprints(space_id,content_sha1,action,topic,created_at) VALUES(?,?,?,?,?)",
        rusqlite::params![space, fp, action, topic, now_utc()]) {
        log_event("warn", "extraction", &format!("指纹写入失败（跳过）: {e}"));
    }
}

/// 萃取候选前置过滤（按空间）：内容 sha1 在该空间命中指纹表即丢弃，返回（保留
/// 候选, 抑制计数）。精确匹配语义——相似非同文（一字之差）不受影响；跨空间同文
/// 互不抑制（A 空间拒绝不影响 B 空间提取）。TTL 到期行在调用内顺带清扫（小表
/// DELETE，过期即恢复可萃取，清扫不分空间——过期语义全局一致）；ttl=0 永不清扫。
/// 指纹表开库/建表失败降级零抑制放行（异常态 warn 留痕；正常路径缺表即建，止重
/// 语义不因缺表静默失效）。
pub(crate) fn extraction_fp_filter<'a>(cands: Vec<&'a serde_json::Value>, space: &str)
    -> (Vec<&'a serde_json::Value>, usize) {
    let space = if space.trim().is_empty() { "default" } else { space.trim() };
    let conn = match extraction_fp_conn() {
        Ok(c) => c,
        Err(e) => {
            log_event("warn", "extraction", &format!("指纹过滤跳过（指纹表不可用）: {e}"));
            return (cands, 0);
        }
    };
    let ttl = extraction_fp_ttl_days();
    if ttl > 0 {
        let cutoff = (chrono::Utc::now() - chrono::Duration::days(ttl))
            .format("%Y-%m-%dT%H:%M:%S+00:00").to_string();
        if let Err(e) = conn.execute(
            "DELETE FROM extraction_fingerprints WHERE COALESCE(created_at,'')!='' AND created_at < ?",
            [&cutoff]) {
            log_event("warn", "extraction", &format!("指纹过期清扫失败（不影响本轮过滤）: {e}"));
        }
    }
    let mut kept: Vec<&serde_json::Value> = vec![];
    let mut suppressed = 0usize;
    for c in cands {
        let fp = extraction_fp_sha1(c["content"].as_str().unwrap_or(""));
        let hit = conn.query_row(
            "SELECT 1 FROM extraction_fingerprints WHERE space_id=? AND content_sha1=?",
            rusqlite::params![space, fp],
            |_| Ok(true)).unwrap_or(false);
        if hit { suppressed += 1; } else { kept.push(c); }
    }
    (kept, suppressed)
}

pub(crate) fn process_document(text: &str, source_ref: &str) -> serde_json::Value {
    // 兼容壳——bootstrap.rs CLI 子命令（root/本机路径）
    // 与既有调用方萃取落 default 空间（既有保持原有行为）
    process_document_spaced(text, source_ref, "default")
}

/// 萃取落库空间化——extract_memories_api 身份作用域
/// 萃取落授权空间（add_document/session_write_space 先例），root/本机经兼容壳恒
/// default。真实嵌入器版：X2坏 gguf 以 {"error":...} 形态返回的语义保留
/// （装载 Err 经接缝透传 core 统一成形）。
pub(crate) fn process_document_spaced(text: &str, source_ref: &str, space: &str) -> serde_json::Value {
    process_document_core(text, source_ref, space, |texts| {
        Embedder::load().map(|mut e| e.embed(texts)).map_err(|e| e.to_string())
    })
}

/// 萃取可测核心（add_document_core/write_document_core 接缝同款）——embed
/// 闭包注入（测试注假向量免模型）。space 消费点两处：auto 转正走
/// remember_event_persist 透传（原硬编码 "default"）、pending 行 INSERT 带 space_id
/// 列（原缺列落 DDL 缺省 default——身份萃取被拖回 default 的根因）。
pub(crate) fn process_document_core<F>(text: &str, source_ref: &str, space: &str,
    embed: F) -> serde_json::Value
where F: FnOnce(&[String]) -> Result<Vec<Vec<f32>>, String> {
    let raw = extract_candidates(text);
    // Q1 噪声过滤：宁可漏过不误杀
    let valid: Vec<&serde_json::Value> = raw.iter()
        .filter(|c| !is_noise(c["content"].as_str().unwrap_or(""))).collect();
    // WeKnora P1 指纹止重：拒绝/转正过的同文候选（sha1 全文命中，按 space 分域）
    // 直接丢弃——表存在即为止重；相似非同文不受影响（精确匹配语义）
    let (valid, fp_suppressed) = extraction_fp_filter(valid, space);
    if fp_suppressed > 0 {
        log_event("debug", "extraction", &format!("抑制 {fp_suppressed} 条（指纹命中）"));
    }
    let auto_accept = {
        let mut v = 0.75;
        if let Ok(t) = std::fs::read_to_string(data_file("config.json")) {
            if let Ok(cfg) = serde_json::from_str::<serde_json::Value>(&t) {
                if let Some(x) = cfg["extraction"]["auto_accept"].as_f64() { v = x; }
            }
        }
        v
    };
    let conn = Connection::open(&kernel_db()).expect("kernel.db");
    ensure_pending(&conn);
    let (mut auto_n, mut queued) = (0usize, 0usize);
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    // 批量嵌入 第一遍：归一化/分类/空文过滤（与旧逐条口径逐行同序），收集全部有效候选
    // plan 元组 = (title, content, mtype, imp, conf)
    let mut plan: Vec<(String, String, String, f64, f64)> = vec![];
    for cand in &valid {
        let conf = cand["confidence"].as_f64().unwrap_or(0.0);
        let mut imp = cand["importance"].as_f64().unwrap_or(0.5);
        if imp > 1.0 { imp = 1.0; }
        let title: String = cand["title"].as_str().unwrap_or("").chars().take(60).collect();
        let content = cand["content"].as_str().unwrap_or("").trim().to_string();
        const TYPES: &[&str] = &["fact", "decision", "lesson", "learning", "preference",
            "plan", "procedure", "context"];
        let mut mtype = cand["type"].as_str().unwrap_or("").to_string();
        if !TYPES.contains(&mtype.as_str()) { mtype = "fact".into(); }
        // 高重要性记忆独立分类校验
        if imp >= 0.7 {
            if let Some(t) = classify_memory(&content) { mtype = t; }
        }
        if content.is_empty() { continue; }
        plan.push((title, content, mtype, imp, conf));
    }
    // 批量嵌入 第二遍：仅 conf>=auto_accept 子集（=旧 remember_core 的嵌入集合与顺序）
    // 一次批量嵌入，再按原序逐条持久化/入 pending。Embedder:embed 每文本独立 context
    // （llama.cpp 终案），批量与逐条向量逐位一致；持久化次序不变 → 查重（cosine≥0.92）
    // 对先前落库向量的依赖语义不变。remember_core 内嵌=embed+remember_event_persist，
    // 此处拆开仅省逐条调用壳，source_ref/event_date 空串口径一致。
    let texts: Vec<String> = plan.iter()
        .filter(|(_, _, _, _, conf)| *conf >= auto_accept)
        .map(|(_, content, _, _, _)| content.clone()).collect();
    // 嵌入经接缝（真实路径=装载+批量嵌入一次；X2 坏 gguf 装载 Err 在此统一
    // 成 {"error"} 形态——原实现 load 失败在装载点返回，语义与响应形状不变）
    let vecs = match embed(&texts) {
        Ok(v) => v,
        Err(e) => return serde_json::json!({"error": format!("嵌入器装载失败: {e}")}),
    };
    let mut vi = 0usize;
    for (title, content, mtype, imp, conf) in plan {
        if conf >= auto_accept {
            let vec = &vecs[vi];
            vi += 1;
            // importance_cap=0.9（LLM 萃取不给满分）；：空间透传（原硬编码
            // "default"——检索镜像/outbox/真相源四处同空间）；：owner='agent'
            // （萃取 auto-accept 来源者不可知，与 agent-run 链同语义——）
            let r = crate::memory::write::remember_event_persist(vec, &content, &title, &mtype, imp, 0.9, "", "", space, "agent");
            if r["ok"].as_bool().unwrap_or(false) {
                auto_n += 1;
                // WeKnora ：auto 转正同入指纹表（transferred，落本候选空间）——
                // 同空间同内容重萃取在候选过滤段即丢弃。省钱口径如实：前置
                // 过滤位于 extract_candidates 主 LLM 调用之后，主调用不省；省的是
                // 被抑候选的 classify_memory 分类调用（imp≥0.7 时）+ 嵌入（本地
                // candle 非 API 钱）与落库链 + pending 人工审阅负担
                extraction_fp_write(&content, "transferred", &title, space);
            } else {
                // 与现有记忆重复 → 也进队列供人工判断（可能该 replaces）
                // pending 行带 space_id（原缺列落 DDL 缺省 default）
                conn.execute(
                    "INSERT OR REPLACE INTO pending(id,title,content,type,importance,confidence,source_ref,created_at,space_id) VALUES(?,?,?,?,?,?,?,?,?)",
                    rusqlite::params![format!("p_{}", &uuid_v4()[..10]), title, content,
                        mtype, imp, conf, source_ref, now, space]).unwrap();
                queued += 1;
            }
        } else {
            // 同上——低置信候选同样落显式空间
            conn.execute(
                "INSERT OR REPLACE INTO pending(id,title,content,type,importance,confidence,source_ref,created_at,space_id) VALUES(?,?,?,?,?,?,?,?,?)",
                rusqlite::params![format!("p_{}", &uuid_v4()[..10]), title, content,
                    mtype, imp, conf, source_ref, now, space]).unwrap();
            queued += 1;
        }
    }
    serde_json::json!({"candidates": valid.len(), "auto_accepted": auto_n,
        "pending": queued, "suppressed": fp_suppressed, "brain": llm_provider_info()})
}

// ═══ ：自 lib.rs serve 域迁出（路由表留根）═══
// 注：handler 共用的 init_agent_schema/AGENT_TOOL_CATALOG「共享则留」——留 lib.rs 根部
// （alias.rs/agent.rs 经 crate: 路径引用），agent.rs 经上方 use 引用；路由裸名由
// lib.rs 根部 use agent:* glob 供给
// ── BE-AGENT-01：有界任务工作台（tasks/plans/runs 三表 + 显式工具授权 + 预算门）──
pub(crate) async fn agent_tasks_api() -> Json<serde_json::Value> {
    let conn = Connection::open(&kernel_db()).expect("kernel.db");
    init_agent_schema(&conn);
    let mut tasks = vec![];
    if let Ok(mut st) = conn.prepare(
        "SELECT t.id,t.title,t.goal,t.space_id,t.model_slot,t.tools_json,t.workspace_dir,
                t.budget_1h_tokens,t.budget_24h_tokens,t.max_steps,t.status,t.created_at,t.updated_at,
                (SELECT COUNT(*) FROM agent_plans p WHERE p.task_id=t.id) plans,
                (SELECT COUNT(*) FROM agent_runs r WHERE r.task_id=t.id) runs
         FROM agent_tasks t ORDER BY t.updated_at DESC LIMIT 100") {
        for r in st.query_map([], |r| {
            let tools: String = r.get::<_, String>(5)?;
            Ok(serde_json::json!({
                "id": r.get::<_,String>(0)?, "title": r.get::<_,String>(1)?,
                "goal": r.get::<_,String>(2)?, "space_id": r.get::<_,String>(3)?,
                "model_slot": r.get::<_,String>(4)?,
                "tools": serde_json::from_str::<Vec<String>>(&tools).unwrap_or_default(),
                "workspace_dir": r.get::<_,String>(6)?,
                "budget_1h_tokens": r.get::<_,i64>(7)?, "budget_24h_tokens": r.get::<_,i64>(8)?,
                "max_steps": r.get::<_,i64>(9)?, "status": r.get::<_,String>(10)?,
                "created_at": r.get::<_,String>(11)?, "updated_at": r.get::<_,String>(12)?,
                "plans": r.get::<_,i64>(13)?, "runs": r.get::<_,i64>(14)?,
            }))
        }).unwrap().flatten() { tasks.push(r); }
    }
    Json(serde_json::json!({"tasks": tasks, "tool_catalog": AGENT_TOOL_CATALOG,
        "status_contract": ["draft", "active", "paused", "archived"]}))
}

pub(crate) async fn agent_task_create_api(
    Json(body): Json<serde_json::Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let title = body["title"].as_str().unwrap_or_default().trim().to_string();
    let goal = body["goal"].as_str().unwrap_or_default().trim().to_string();
    if title.is_empty() || goal.is_empty() {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "title 与 goal（有界目标）必填"}))).into_response();
    }
    let tools: Vec<String> = body["tools"].as_array().map(|a| a.iter()
        .filter_map(|v| v.as_str()).map(String::from).collect()).unwrap_or_default();
    let unknown: Vec<String> = tools.iter().filter(|t| !AGENT_TOOL_CATALOG.contains(&t.as_str())).cloned().collect();
    if !unknown.is_empty() {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": format!("未授权工具不在目录内: {}", unknown.join(",")),
                "catalog": AGENT_TOOL_CATALOG}))).into_response();
    }
    if tools.is_empty() {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "显式工具授权不能为空（最小权限）"}))).into_response();
    }
    let id = format!("task_{}", &uuid_v4()[..10]);
    // max_steps 口径矛盾收口——创建缺省 50/update 放行任意 ≥1/
    // 执行器 clamp(1,16) 静默砍三者不一致；创建与 update 侧统一钳到 1..=16 落库
    //（响应如实返回钳后值），执行器 clamp 保留为兜底。
    let max_steps = body["max_steps"].as_i64().unwrap_or(50).clamp(1, 16);
    let conn = Connection::open(&kernel_db()).expect("kernel.db");
    init_agent_schema(&conn);
    let now = now_utc();
    conn.execute(
        "INSERT INTO agent_tasks(id,title,goal,space_id,model_slot,tools_json,workspace_dir,
           budget_1h_tokens,budget_24h_tokens,max_steps,status,created_at,updated_at)
         VALUES(?,?,?,?,?,?,?,?,?,?, 'draft', ?, ?)",
        rusqlite::params![id, title, goal,
            body["space_id"].as_str().unwrap_or("default"),
            body["model_slot"].as_str().unwrap_or("local"),
            serde_json::to_string(&tools).unwrap_or_default(),
            body["workspace_dir"].as_str().unwrap_or_default(),
            body["budget_1h_tokens"].as_i64().unwrap_or(0),
            body["budget_24h_tokens"].as_i64().unwrap_or(0),
            max_steps, now, now]).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
    (axum::http::StatusCode::OK, Json(serde_json::json!({"ok": true, "id": id, "status": "draft",
        "max_steps": max_steps}))).into_response()
}

pub(crate) async fn agent_task_activate_api(
    axum::extract::Path(id): axum::extract::Path<String>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let conn = Connection::open(&kernel_db()).expect("kernel.db");
    init_agent_schema(&conn);
    // AC：draft 必须有 ready 计划（干净上下文配方 + 冻结授权）才能激活
    let has_plan: i64 = conn.query_row(
        "SELECT COUNT(*) FROM agent_plans WHERE task_id=? AND status='ready'", [&id], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    if has_plan == 0 {
        return (axum::http::StatusCode::CONFLICT,
            Json(serde_json::json!({"error": "任务需要至少一个 ready 计划（干净上下文配方 + 冻结授权）才能激活"}))).into_response();
    }
    let n = conn.execute("UPDATE agent_tasks SET status='active',updated_at=? WHERE id=? AND status='draft'",
        rusqlite::params![now_utc(), id]).unwrap_or(0);
    if n == 0 { return (axum::http::StatusCode::NOT_FOUND,
        Json(serde_json::json!({"error": "任务不存在或状态不允许"}))).into_response(); }
    (axum::http::StatusCode::OK, Json(serde_json::json!({"ok": true, "status": "active"}))).into_response()
}

/// 任务编辑 API——预算/步数/工具/目标/暂停恢复。页面配置缺口收口：
/// 原 UI 建任务硬编码 24h 20000，建后无处可改。安全口径：
/// 只改提供的字段（PATCH 语义）；值校验（预算/步数 ≥0，工具须在目录内）
/// archived 任务只读（409）；status 仅允许 active↔paused
/// 权威冻结语义提示：已带授权快照的计划不随任务改动生效，需存新版本计划
pub(crate) async fn agent_task_update_api(
    axum::extract::Path(id): axum::extract::Path<String>,
    Json(body): Json<serde_json::Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let conn = Connection::open(&kernel_db()).expect("kernel.db");
    init_agent_schema(&conn);
    let status: String = conn.query_row("SELECT COALESCE(status,'') FROM agent_tasks WHERE id=?",
        [&id], |r| r.get(0)).inspect_err(qr_noise).unwrap_or_default();
    if status.is_empty() {
        return (axum::http::StatusCode::NOT_FOUND, Json(serde_json::json!({"error": "任务不存在"}))).into_response();
    }
    if status == "archived" {
        return (axum::http::StatusCode::CONFLICT, Json(serde_json::json!({"error": "归档任务只读"}))).into_response();
    }
    let mut sets: Vec<String> = vec![];
    let mut params: Vec<Box<dyn rusqlite::ToSql>> = vec![];
    // max_steps 创建/update/执行器三端口径统一 1..=16——update
    // 侧钳制落库（响应如实返回钳后值），执行器 clamp 保留为兜底。
    let mut clamped_max_steps: Option<i64> = None;
    let nonneg = |v: &serde_json::Value| v.as_i64().map(|n| n >= 0).unwrap_or(false);
    if let Some(v) = body.get("budget_1h_tokens") {
        if !nonneg(v) { return (axum::http::StatusCode::BAD_REQUEST, Json(serde_json::json!({"error": "budget_1h_tokens 须为 ≥0 整数"}))).into_response(); }
        sets.push("budget_1h_tokens=?".into()); params.push(Box::new(v.as_i64().unwrap()));
    }
    if let Some(v) = body.get("budget_24h_tokens") {
        if !nonneg(v) { return (axum::http::StatusCode::BAD_REQUEST, Json(serde_json::json!({"error": "budget_24h_tokens 须为 ≥0 整数"}))).into_response(); }
        sets.push("budget_24h_tokens=?".into()); params.push(Box::new(v.as_i64().unwrap()));
    }
    if let Some(v) = body.get("max_steps") {
        let Some(n) = v.as_i64() else {
            return (axum::http::StatusCode::BAD_REQUEST, Json(serde_json::json!({"error": "max_steps 须为整数"}))).into_response();
        };
        let c = n.clamp(1, 16);
        clamped_max_steps = Some(c);
        sets.push("max_steps=?".into()); params.push(Box::new(c));
    }
    if let Some(v) = body.get("goal") {
        let s = v.as_str().map(str::trim).unwrap_or("");
        if s.is_empty() { return (axum::http::StatusCode::BAD_REQUEST, Json(serde_json::json!({"error": "goal 不能为空"}))).into_response(); }
        sets.push("goal=?".into()); params.push(Box::new(s.to_string()));
    }
    if let Some(v) = body.get("tools") {
        let arr = v.as_array().cloned().unwrap_or_default();
        let tools: Vec<String> = arr.iter().filter_map(|x| x.as_str().map(String::from)).collect();
        if tools.is_empty() { return (axum::http::StatusCode::BAD_REQUEST, Json(serde_json::json!({"error": "tools 不能为空"}))).into_response(); }
        sets.push("tools_json=?".into()); params.push(Box::new(serde_json::to_string(&tools).unwrap_or_default()));
    }
    if let Some(v) = body.get("status") {
        let next = v.as_str().unwrap_or("");
        let ok = (status == "active" && next == "paused") || (status == "paused" && next == "active");
        if !ok { return (axum::http::StatusCode::CONFLICT,
            Json(serde_json::json!({"error": format!("状态仅允许 active↔paused（当前 {status} → {next}）")}))).into_response(); }
        sets.push("status=?".into()); params.push(Box::new(next.to_string()));
    }
    if sets.is_empty() {
        return (axum::http::StatusCode::BAD_REQUEST, Json(serde_json::json!({"error": "无可更新字段"}))).into_response();
    }
    sets.push("updated_at=?".into()); params.push(Box::new(now_utc()));
    let sql = format!("UPDATE agent_tasks SET {} WHERE id=?", sets.join(","));
    let mut bind: Vec<&dyn rusqlite::ToSql> = params.iter().map(|b| b.as_ref()).collect();
    bind.push(&id);
    match conn.execute(&sql, bind.as_slice()) {
        Ok(1) => {
            let mut resp = serde_json::json!({
                "ok": true,
                "note": "已带授权快照的计划不随本改动生效——需在任务页保存为新版本计划"});
            if let Some(ms) = clamped_max_steps { resp["max_steps"] = serde_json::json!(ms); }
            (axum::http::StatusCode::OK, Json(resp)).into_response()
        }
        Ok(_) => (axum::http::StatusCode::NOT_FOUND, Json(serde_json::json!({"error": "任务不存在"}))).into_response(),
        Err(e) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"error": e.to_string()}))).into_response(),
    }
}

pub(crate) async fn agent_plans_api(
    axum::extract::Path(task_id): axum::extract::Path<String>,
) -> Json<serde_json::Value> {
    let conn = Connection::open(&kernel_db()).expect("kernel.db");
    init_agent_schema(&conn);
    let mut plans = vec![];
    if let Ok(mut st) = conn.prepare(
        "SELECT id,version,schedule,context_recipe_json,authority_snapshot,status,created_at
         FROM agent_plans WHERE task_id=? ORDER BY version DESC") {
        for r in st.query_map([&task_id], |r| Ok(serde_json::json!({
            "id": r.get::<_,String>(0)?, "version": r.get::<_,i64>(1)?,
            "schedule": r.get::<_,String>(2)?,
            "context_recipe": serde_json::from_str::<serde_json::Value>(
                &r.get::<_,String>(3)?).unwrap_or(serde_json::json!([])),
            "authority": serde_json::from_str::<serde_json::Value>(
                &r.get::<_,String>(4)?).unwrap_or(serde_json::json!({})),
            "status": r.get::<_,String>(5)?, "created_at": r.get::<_,String>(6)?,
        }))).unwrap().flatten() { plans.push(r); }
    }
    Json(serde_json::json!({"task_id": task_id, "plans": plans}))
}

pub(crate) async fn agent_plan_create_api(
    axum::extract::Path(task_id): axum::extract::Path<String>,
    Json(body): Json<serde_json::Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let recipe = body.get("context_recipe").cloned().unwrap_or_else(|| serde_json::json!([]));
    if !recipe.is_array() || recipe.as_array().map(|a| a.is_empty()).unwrap_or(true) {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "context_recipe 不能为空（每轮干净上下文的声明来源）"}))).into_response();
    }
    let conn = Connection::open(&kernel_db()).expect("kernel.db");
    init_agent_schema(&conn);
    // L-中6：authority_snapshot 从占位变实件——冻结时快照任务真实授权
    //（goal/工具集/预算/步数），执行器按快照跑；旧快照（仅 frozen_at）回退活体字段。
    // 同时补任务存在性校验：旧实现对不存在的 task_id 也建 plan（孤儿计划）。
    // G-4（，回归）：状态过滤放宽含 draft—— 注释意图是任务
    // 存在性校验（防孤儿计划），无「draft 禁建计划」表述（git 核证 /141/145）；
    // 而建任务硬编码落 draft、activate 又要求已有 ready 计划，排除 draft 即两端口
    // 互锁死锁（首个计划永不可建）。放宽后闭环 draft→建计划→activate 成立；
    // 幽灵任务仍 404，防孤儿语义不变。paused 不放行（暂停态不产新计划版本）。
    // 存在性校验挪到 schedule 格式
    // 校验之前——先证明资源在，再验参数形；幽灵任务+非法 schedule 应 404 而非 400。
    let task: Option<(String, String, i64, i64, i64)> = conn.query_row(
        "SELECT goal, tools_json, budget_1h_tokens, budget_24h_tokens, max_steps FROM agent_tasks WHERE id=? AND status IN ('draft','active','archived')",
        [&task_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).inspect_err(qr_noise).ok();
    let Some((t_goal, t_tools_json, t_b1, t_b24, t_ms)) = task else {
        return (axum::http::StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "任务不存在，无法建计划"}))).into_response();
    };
    let version: i64 = conn.query_row(
        "SELECT COALESCE(MAX(version),0)+1 FROM agent_plans WHERE task_id=?", [&task_id], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(1);
    let schedule = body["schedule"].as_str().unwrap_or_default().trim().to_string();
    let next_run_at = if schedule.is_empty() { String::new() } else {
        match schedule_next_at(&schedule, "Asia/Shanghai", chrono::Utc::now()) {
            Ok(v) => v,
            Err(e) => return (axum::http::StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": e}))).into_response(),
        }
    };
    let id = format!("plan_{}", &uuid_v4()[..10]);
    let t_tools: Vec<String> = serde_json::from_str(&t_tools_json).unwrap_or_default();
    let authority = serde_json::json!({"frozen_at": now_utc(),
        "goal": t_goal, "tools": t_tools,
        "budget_1h_tokens": t_b1, "budget_24h_tokens": t_b24, "max_steps": t_ms,
        "note": "计划冻结时任务授权快照；执行器按快照跑，扩权需新版本计划"});
    conn.execute(
        "INSERT INTO agent_plans(id,task_id,version,schedule,context_recipe_json,authority_snapshot,status,next_run_at,created_at)
         VALUES(?,?,?,?,?,?, 'ready', ?, ?)",
        rusqlite::params![id, task_id, version, schedule,
            recipe.to_string(), authority.to_string(), next_run_at, now_utc()]).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
    (axum::http::StatusCode::OK, Json(serde_json::json!({"ok": true, "id": id, "version": version,
        "next_run_at": next_run_at}))).into_response()
}

// run 工作区文件清单
pub(crate) async fn agent_run_files_api(axum::extract::Path(run_id): axum::extract::Path<String>)
    -> Json<serde_json::Value> {
    // run_id 格式白名单——Path 段 %2F 解码后 ..%2F.. 可列任意目录
    if !run_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') || !run_id.starts_with("arun_") {
        return Json(serde_json::json!({"error": "非法 run_id"}));
    }
    Json(agent_ws_list(&data_file(&format!("agent_runs/{run_id}"))))
}

// （ 三批）：run 导出审计包（zip：trace.json+产物文件+用量+授权快照）
pub(crate) async fn agent_run_export_api(axum::extract::Path(run_id): axum::extract::Path<String>)
    -> axum::response::Response {
    use axum::response::IntoResponse;
    use std::io::Write as _;
    let kconn = match Connection::open(kernel_db()) {
        Ok(c) => c, Err(e) => return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": e.to_string()}))).into_response(),
    };
    let run: Option<(String, String, String, String, i64, i64)> = kconn.query_row(
        "SELECT task_id,status,phase,stop_reason,tokens,steps FROM agent_runs WHERE id=?",
        [&run_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))
        .inspect_err(qr_noise).ok();
    let Some((task_id, status, phase, stop_reason, tokens, steps)) = run else {
        return (axum::http::StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "run 不存在"}))).into_response();
    };
    let tools_json: String = kconn.query_row(
        "SELECT tools_json FROM agent_tasks WHERE id=?", [&task_id],
        |r| r.get(0)).inspect_err(qr_noise).unwrap_or_default();
    let calls_json: String = kconn.query_row(
        "SELECT tool_calls_json FROM agent_runs WHERE id=?", [&run_id],
        |r| r.get(0)).inspect_err(qr_noise).unwrap_or_else(|_| "[]".into());
    let usage_tokens: i64 = Connection::open(kernel_db()).ok()
        .and_then(|c| c.query_row(
            "SELECT COALESCE(SUM(tokens),0) FROM automation_usage WHERE run_id=?", [&run_id],
            |r| r.get(0)).inspect_err(qr_noise).ok()).unwrap_or(0);
    let ws_dir = data_file(&format!("agent_runs/{run_id}"));
    let manifest = serde_json::json!({
        "run_id": run_id, "task_id": task_id, "status": status, "phase": phase,
        "stop_reason": stop_reason, "tokens_run_row": tokens, "tokens_usage_sum": usage_tokens,
        "steps": steps, "tools_authorized": tools_json,
        "exported_at": now_utc(),
    });
    let mut entries = vec![
        ("manifest.json".to_string(), serde_json::to_string_pretty(&manifest).unwrap_or_default().into_bytes()),
        ("trace.json".to_string(), calls_json.clone().into_bytes()),
    ];
    entries.extend(agent_export_entries(&calls_json, &ws_dir));
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut buf);
        let opts: zip::write::SimpleFileOptions = zip::write::SimpleFileOptions::default();
        if zip.start_file("manifest.json", opts).is_ok() {
            let _ = zip.write_all(&entries.remove(0).1);
        }
        for (name, bytes) in entries {
            let _ = zip.start_file(name, opts);
            let _ = zip.write_all(&bytes);
        }
        let _ = zip.finish();
    }
    let bytes = buf.into_inner();
    ([(axum::http::header::CONTENT_TYPE, "application/zip"),
      (axum::http::header::CONTENT_DISPOSITION,
       &format!("attachment; filename=shutong-run-{run_id}.zip"))],
     bytes).into_response()
}

pub(crate) async fn agent_runs_api(
    axum::extract::Path(task_id): axum::extract::Path<String>,
) -> Json<serde_json::Value> {
    let conn = Connection::open(&kernel_db()).expect("kernel.db");
    init_agent_schema(&conn);
    let mut runs = vec![];
    if let Ok(mut st) = conn.prepare(
        "SELECT id,plan_version,status,phase,tokens,steps,tool_calls_json,stop_reason,
                started_at,finished_at,COALESCE(origin,'') FROM agent_runs WHERE task_id=? ORDER BY rowid DESC LIMIT 50") {
        for r in st.query_map([&task_id], |r| Ok(serde_json::json!({
            "id": r.get::<_,String>(0)?, "plan_version": r.get::<_,i64>(1)?,
            "status": r.get::<_,String>(2)?, "phase": r.get::<_,String>(3)?,
            "tokens": r.get::<_,i64>(4)?, "steps": r.get::<_,i64>(5)?,
            "tool_calls": serde_json::from_str::<serde_json::Value>(
                &r.get::<_,String>(6)?).unwrap_or(serde_json::json!([])),
            "stop_reason": r.get::<_,String>(7)?,
            "started_at": r.get::<_,String>(8)?, "finished_at": r.get::<_,String>(9)?,
            "origin": r.get::<_,String>(10)?,
        }))).unwrap().flatten() { runs.push(r); }
    }
    Json(serde_json::json!({"task_id": task_id, "runs": runs}))
}

/// 启动校验链：active + 计划 ready + 预算门（与 automatic 同口径）→ 落 queued run 记录
/// 并后台线程真执行（agent_execute_run_guarded：queued→running→done/failed 状态机 +
/// 工具环/步数/预算双闸；执行器自 v1 起已接线，graph_interpret 与计划调度触发同走此链）。
pub(crate) async fn agent_task_run_api(
    axum::extract::Path(id): axum::extract::Path<String>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let conn = Connection::open(&kernel_db()).expect("kernel.db");
    init_agent_schema(&conn);
    let row: Option<(String, String, i64, i64, i64)> = conn.query_row(
        "SELECT status,space_id,budget_1h_tokens,budget_24h_tokens,max_steps FROM agent_tasks WHERE id=?",
        [&id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).inspect_err(qr_noise).ok();
    let Some((status, space_id, b1, b24, max_steps)) = row else {
        return (axum::http::StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "任务不存在"}))).into_response();
    };
    if status != "active" {
        return (axum::http::StatusCode::CONFLICT,
            Json(serde_json::json!({"error": "仅 active 任务可启动", "status": status}))).into_response();
    }
    // 手动入口补 inflight 去重（调度器同款）——连点双跑共享 workspace 互踩
    let inflight: i64 = conn.query_row(
        "SELECT COUNT(*) FROM agent_runs WHERE task_id=? AND status IN ('queued','running')",
        [&id], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    if inflight > 0 {
        return (axum::http::StatusCode::CONFLICT,
            Json(serde_json::json!({"error": "该任务已有运行中的 run（防重入），请等它结束"}))).into_response();
    }
    let plan: Option<(String, i64)> = conn.query_row(
        "SELECT id,version FROM agent_plans WHERE task_id=? AND status='ready' ORDER BY version DESC LIMIT 1",
        [&id], |r| Ok((r.get(0)?, r.get(1)?))).inspect_err(qr_noise).ok();
    let Some((plan_id, plan_version)) = plan else {
        return (axum::http::StatusCode::CONFLICT,
            Json(serde_json::json!({"error": "无 ready 计划"}))).into_response();
    };
    // + 收口：任务自身 1h/24h 窗口实耗校验（llm_usage 按 run→task
    // 归因）；与调度路径共用 task_budget_block，口径永久同源
    if let Some((reason, used, budget)) = task_budget_block(&conn, &id) {
        let label = if reason.contains("1h") { "任务 1h 预算已耗尽" } else { "任务 24h 预算已耗尽" };
        return (axum::http::StatusCode::CONFLICT,
            Json(serde_json::json!({"error": label, "reason": reason, "used": used, "budget": budget}))).into_response();
    }
    // 全局自动通道日池预检——池触顶时明确 409（调度路径会顺延补跑），
    // 不让 run 起跑即撞墙留下误导性的 llm_unavailable 终态
    if let Some(reason) = crate::auth::automatic_daily_verdict(
        crate::auth::automatic_daily_cap(), crate::auth::automatic_day_used()) {
        return (axum::http::StatusCode::CONFLICT,
            Json(serde_json::json!({"error": reason, "reason": "automatic_pool_exhausted"}))).into_response();
    }
    let run_id = format!("arun_{}", &uuid_v4()[..12]);
    conn.execute(
        "INSERT INTO agent_runs(id,task_id,plan_id,plan_version,status,phase,tokens,steps,
           tool_calls_json,stop_reason,started_at,finished_at,origin)
         VALUES(?,?,?,?,'queued','validated',0,0,'[]','',?,'','manual')",
        rusqlite::params![run_id, id, plan_id, plan_version, now_utc()]).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
    // Agent 执行器 v1：校验链通过后后台线程执行（工具环+步数/预算双闸）
    let run_id_resp = run_id.clone();
    std::thread::spawn(move || agent_execute_run_guarded(run_id, id));
    (axum::http::StatusCode::OK, Json(serde_json::json!({
        "run_id": run_id_resp, "status": "queued",
        "checks_passed": ["active", "plan_ready", "budget_open"],
        "plan_version": plan_version, "space_id": space_id,
        "budget": {"budget_1h_tokens": b1, "budget_24h_tokens": b24, "max_steps": max_steps},
        "note": "已入队执行；可用工具随任务授权（search/graph/threads/sources）"}))).into_response()
}

// ═══ ：agent 域测试从零补齐 ═══
// 分层：① 纯函数直测（动作解析/bench 判定/价值门控/兜底预览）；② DB 层 handler 直调
// （ST_HOME 钉临时目录，kernel_db/mem_db_raw 随钉定解析到测试库——conn.rs m4 直调
// 端点惯例）；③ distill 批链注入假件（*_with，先例 reprocess_file_with）。
// 整测持 ST_HOME_TEST_LOCK 串行化（ST_HOME 粘性，防并行重钉撕裂——ingest.rs h4 惯例）。
#[cfg(test)]
mod t13_agent_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 夹具：钉 ST_HOME → kernel.db/memory.db 全落临时目录；WAL+busy_timeout 防轮询读
    /// 与执行线程写互斥（回滚日志模式读锁会瞬时拒写）。建 agent 三表 + 双库 memories
    /// 写入面（列集与生产 INSERT 语句逐列对齐）+ chunks/llm_usage（distill 链）。
    fn fixture(tag: &str) -> (std::sync::MutexGuard<'static, ()>, Connection, std::path::PathBuf) {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_t13_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        let conn = Connection::open(dir.join("kernel.db")).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;").unwrap();
        init_agent_schema(&conn);
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS chunks(
               id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT,
               text TEXT, vector BLOB, vector_i8 BLOB, origin TEXT NOT NULL DEFAULT 'python');
             CREATE TABLE IF NOT EXISTS memories(
               id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL, labels TEXT, status TEXT, vector BLOB,
               origin TEXT NOT NULL DEFAULT 'python', space_id TEXT NOT NULL DEFAULT 'default',
               rev INTEGER DEFAULT 1, source_ref TEXT);
             CREATE TABLE IF NOT EXISTS llm_usage(
               ts TEXT, tokens_in INTEGER, tokens_out INTEGER, source TEXT, purpose TEXT,
               run_id TEXT DEFAULT '', channel TEXT DEFAULT 'interactive');").unwrap();
        // memory.db 真相源（source_distill_core/agent_remember_insert 写入列的最小超集）
        Connection::open(dir.join("memory.db")).unwrap().execute_batch(
            "CREATE TABLE IF NOT EXISTS memories(
               id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL DEFAULT 0.5, labels TEXT DEFAULT '', source_ref TEXT DEFAULT '',
               created_at TEXT DEFAULT '', status TEXT DEFAULT 'active', owner TEXT DEFAULT 'shared',
               claim_status TEXT DEFAULT 'asserted', space_id TEXT NOT NULL DEFAULT 'default');").unwrap();
        (lock, conn, dir)
    }

    /// 直插任务行（绕过 create handler，构造 activate/run/execute 分支前置态）
    fn mk_task(conn: &Connection, id: &str, status: &str, tools: &str) {
        conn.execute(
            "INSERT INTO agent_tasks(id,title,goal,space_id,model_slot,tools_json,workspace_dir,
               budget_1h_tokens,budget_24h_tokens,max_steps,status,created_at,updated_at)
             VALUES(?,?,?,'default','local',?,'',0,0,4,?,?,?)",
            rusqlite::params![id, format!("t-{id}"), format!("goal-{id}"), tools, status, now_utc(), now_utc()])
            .unwrap();
    }

    /// 带 1h 预算的任务夹具（预算门新语义测试用）
    fn mk_task_budget(conn: &Connection, id: &str, status: &str, tools: &str, b1: i64) {
        conn.execute(
            "INSERT INTO agent_tasks(id,title,goal,space_id,model_slot,tools_json,workspace_dir,
               budget_1h_tokens,budget_24h_tokens,max_steps,status,created_at,updated_at)
             VALUES(?,?,?,'default','local',?,'',?,0,4,?,?,?)",
            rusqlite::params![id, format!("t-{id}"), format!("goal-{id}"), tools, b1, status, now_utc(), now_utc()])
            .unwrap();
    }

    /// 直插 ready 计划（activate 前置；无外键约束——孤儿计划可测 404 分支）
    fn mk_ready_plan(conn: &Connection, task_id: &str) -> String {
        let pid = format!("plan_t13_{}", &uuid_v4()[..8]);
        conn.execute(
            "INSERT INTO agent_plans(id,task_id,version,schedule,context_recipe_json,authority_snapshot,status,next_run_at,created_at)
             VALUES(?,?,1,'every:60m','[\"search\"]','{}','ready','',?)",
            rusqlite::params![pid, task_id, now_utc()]).unwrap();
        pid
    }

    async fn body_json(r: axum::response::Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap();
        serde_json::from_slice(&bytes).unwrap_or(serde_json::json!(null))
    }

    // ── ① 纯函数面 ──────────────────────────────────────────────

    /// 决策解析契约：finish 优先于 tool；空 finish/空 tool 名视为无效；跨噪声文本取 JSON 跨度
    #[test]
    fn t13_parse_action_matrix() {
        assert_eq!(agent_parse_action(r#"{"finish":"结论完成"}"#),
            AgentAction::Finish("结论完成".into()));
        assert_eq!(agent_parse_action(
            " 前缀噪声 {\"tool\":\"memory_search\",\"args\":{\"query\":\"q\"}} 尾噪声 "),
            AgentAction::Tool("memory_search".into(), serde_json::json!({"query": "q"})));
        // finish 空串不算完成，落空到 tool 分支（同对象双键）
        assert_eq!(agent_parse_action(r#"{"finish":"","tool":"kg_neighbors"}"#),
            AgentAction::Tool("kg_neighbors".into(), serde_json::Value::Null));
        assert_eq!(agent_parse_action(r#"{"tool":"x"}"#),
            AgentAction::Tool("x".into(), serde_json::Value::Null), "缺 args 视为 null");
        assert_eq!(agent_parse_action("没有任何 JSON"), AgentAction::Invalid);
        assert_eq!(agent_parse_action(r#"{"finish":""}"#), AgentAction::Invalid, "空 finish 无效");
        assert_eq!(agent_parse_action(r#"{"tool":""}"#), AgentAction::Invalid, "空工具名无效");
        assert_eq!(agent_parse_action("只有 { 没有闭合"), AgentAction::Invalid);
    }

    /// bench 判定五态矩阵（improved 可自动生效；clean_equal/no_regression 须 force）
    #[test]
    fn t13_bench_verdict_matrix() {
        assert_eq!(bench_verdict(0, 0, 0), "inconclusive", "无用例");
        assert_eq!(bench_verdict(2, 1, 3), "regressed", "变体劣于基线");
        assert_eq!(bench_verdict(2, 3, 3), "improved", "变体全过且严格优于基线");
        assert_eq!(bench_verdict(3, 3, 3), "clean_equal", "双方全过平手");
        assert_eq!(bench_verdict(1, 2, 3), "no_regression", "不劣但未全过");
    }

    /// 价值门控：high/medium 保留（★/· 前缀、大小写不敏感）上限 3；low/空标题/超上限全计 dropped
    #[test]
    fn t13_distill_gate_keeps_high_medium_caps_three() {
        let cands = serde_json::json!([
            {"title": "t1", "content": "c1", "value": "high"},
            {"title": "t2", "content": "c2", "value": "medium"},
            {"title": "t3", "content": "c3", "value": "low"},
            {"title": "",   "content": "c4", "value": "high"},
            {"title": "t5", "content": "c5", "value": "HIGH"},
            {"title": "t6", "content": "c6", "value": "high"},
            {"title": "t7", "content": "c7", "value": "high"}
        ]);
        let (kept, dropped) = distill_gate(&cands);
        assert_eq!(kept.len(), 3, "high/medium 保留上限 3: {kept:?}");
        assert_eq!(dropped, 4, "low+空标题+两个超上限候选 = 4 弃: {dropped}");
        assert_eq!(kept[0].0, "★ t1", "high 前缀 ★");
        assert_eq!(kept[1].0, "· t2", "medium 前缀 ·");
        assert_eq!(kept[2].0, "★ t5", "HIGH 大小写不敏感");
        assert_eq!(kept[2].1, "c5");
        // 空输入与非数组形态：零保留零弃（不 panic）
        assert_eq!(distill_gate(&serde_json::json!([])), (vec![], 0));
        assert_eq!(distill_gate(&serde_json::json!(null)), (vec![], 0));
    }

    /// L15 修直锚：兜底预览真实换行（不得残留字面 \n 两字符）、前 6 条、正文截 120 字
    #[test]
    fn t13_wiki_fallback_preview_real_newlines() {
        let long: String = "字".repeat(300);
        let mems: Vec<(f32, String, String)> = (0..8).map(|i| (0.1 * i as f32,
            format!("t{i}"), if i == 5 { long.clone() } else { format!("c{i}") })).collect();
        let p = wiki_fallback_preview("某实体", &mems);
        assert!(p.starts_with("# 某实体\n\n"), "标题后真实换行+空行: {p:?}");
        assert!(!p.contains("\\n"), "不得残留字面反斜杠n（L15 锚）: {p:?}");
        assert_eq!(p.lines().filter(|l| l.starts_with("- ")).count(), 6, "兜底最多前 6 条");
        assert!(p.contains("- t0: c0") && p.contains("- t4: c4"), "取前 6 条: {p:?}");
        assert!(!p.contains("t6") && !p.contains("t7"), "第 7 条起不入预览: {p:?}");
        assert!(p.contains(&format!("- t5: {}", "字".repeat(120))), "正文截 120 字: {p:?}");
        assert!(!p.contains(&format!("- t5: {}", "字".repeat(121))), "不得超 120 字: {p:?}");
        assert!(wiki_fallback_preview("空", &[]).starts_with("# 空\n\n"), "零素材只有标题行");
    }

    // ── ② CRUD + activate/run 状态机（handler 直调） ──────────────

    /// 建任务契约：title/goal 必填、工具须全在目录内且非空（最小权限）；建后 draft 落库、列表可见
    #[tokio::test]
    async fn t13_task_create_contract_and_list() {
        let (_g, conn, _dir) = fixture("create");
        let r = agent_task_create_api(Json(serde_json::json!({"title": "", "goal": ""}))).await;
        assert_eq!(r.status(), axum::http::StatusCode::BAD_REQUEST, "title/goal 必填");
        let r = agent_task_create_api(Json(serde_json::json!(
            {"title": "t", "goal": "g", "tools": ["search", "nope"]}))).await;
        assert_eq!(r.status(), axum::http::StatusCode::BAD_REQUEST, "工具不在目录内拒绝");
        let r = agent_task_create_api(Json(serde_json::json!(
            {"title": "t", "goal": "g", "tools": []}))).await;
        assert_eq!(r.status(), axum::http::StatusCode::BAD_REQUEST, "空工具集拒绝（最小权限）");
        let r = agent_task_create_api(Json(serde_json::json!(
            {"title": "周报", "goal": "汇总本周工作", "tools": ["search", "files"]}))).await;
        assert_eq!(r.status(), axum::http::StatusCode::OK);
        let b = body_json(r).await;
        assert_eq!(b["ok"], serde_json::json!(true), "{b}");
        assert_eq!(b["status"], serde_json::json!("draft"), "新建即 draft: {b}");
        let tid = b["id"].as_str().unwrap().to_string();
        let Json(listed) = agent_tasks_api().await;
        let row = listed["tasks"].as_array().unwrap().iter()
            .find(|t| t["id"].as_str() == Some(tid.as_str())).expect("新任务须在列表");
        assert_eq!(row["status"], serde_json::json!("draft"));
        assert_eq!(row["tools"], serde_json::json!(["search", "files"]), "工具回读");
        assert_eq!(row["plans"], serde_json::json!(0));
        assert_eq!(row["runs"], serde_json::json!(0));
        assert_eq!(listed["status_contract"],
            serde_json::json!(["draft", "active", "paused", "archived"]), "状态契约随列表下发");
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM agent_tasks", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "拒绝路径不落行，只成功建 1 行");
    }

    /// max_steps 三端口径统一 1..=16——创建（缺省 50/显式 100/0）与
    /// update（99/0）侧钳制落库，响应如实返回钳后值（旧口径缺省 50 落库、执行器静默砍）。
    #[tokio::test]
    async fn t13_max_steps_clamped_to_1_16_on_create_and_update() {
        let (_g, conn, _dir) = fixture("mstep");
        let db_ms = |conn: &Connection, id: &str| -> i64 {
            conn.query_row("SELECT max_steps FROM agent_tasks WHERE id=?", [id], |r| r.get(0)).unwrap()
        };
        // 创建缺省（旧默认 50）→ 钳 16，响应如实返回
        let r = agent_task_create_api(Json(serde_json::json!(
            {"title": "t1", "goal": "g", "tools": ["search"]}))).await;
        let b = body_json(r).await;
        let t1 = b["id"].as_str().unwrap().to_string();
        assert_eq!(b["max_steps"], serde_json::json!(16), "缺省 50 钳 16 且响应如实: {b}");
        assert_eq!(db_ms(&conn, &t1), 16, "落库为钳后值");
        // 创建显式 100 → 16；显式 0 → 1
        let r = agent_task_create_api(Json(serde_json::json!(
            {"title": "t2", "goal": "g", "tools": ["search"], "max_steps": 100}))).await;
        let b = body_json(r).await;
        let t2 = b["id"].as_str().unwrap().to_string();
        assert_eq!(b["max_steps"], serde_json::json!(16), "{b}");
        assert_eq!(db_ms(&conn, &t2), 16, "上限钳 16");
        let r = agent_task_create_api(Json(serde_json::json!(
            {"title": "t3", "goal": "g", "tools": ["search"], "max_steps": 0}))).await;
        let b = body_json(r).await;
        let t3 = b["id"].as_str().unwrap().to_string();
        assert_eq!(db_ms(&conn, &t3), 1, "下限钳 1");
        // update：99 → 16 落库且响应带钳后值；0 → 1
        let r = agent_task_update_api(axum::extract::Path(t2.clone()),
            Json(serde_json::json!({"max_steps": 99}))).await;
        assert_eq!(r.status(), axum::http::StatusCode::OK);
        let b = body_json(r).await;
        assert_eq!(b["max_steps"], serde_json::json!(16), "update 响应如实返回钳后值: {b}");
        assert_eq!(db_ms(&conn, &t2), 16, "update 落库为钳后值");
        let r = agent_task_update_api(axum::extract::Path(t3.clone()),
            Json(serde_json::json!({"max_steps": 0}))).await;
        assert_eq!(r.status(), axum::http::StatusCode::OK);
        assert_eq!(db_ms(&conn, &t3), 1, "update 0 钳 1（不再 400 拒绝）");
        // 非整数仍拒绝
        let r = agent_task_update_api(axum::extract::Path(t3.clone()),
            Json(serde_json::json!({"max_steps": "eight"}))).await;
        assert_eq!(r.status(), axum::http::StatusCode::BAD_REQUEST, "非整数拒绝");
    }

    /// activate 状态机：draft 无 ready 计划拒（409）→ 有计划放行 → 仅 draft 可迁移（active 再激活 404）
    #[tokio::test]
    async fn t13_task_activate_requires_ready_plan_draft_only() {
        let (_g, conn, _dir) = fixture("activate");
        mk_task(&conn, "task_a", "draft", "[\"search\"]");
        let r = agent_task_activate_api(axum::extract::Path("task_a".into())).await;
        assert_eq!(r.status(), axum::http::StatusCode::CONFLICT, "无 ready 计划不可激活");
        mk_ready_plan(&conn, "task_a");
        let r = agent_task_activate_api(axum::extract::Path("task_a".into())).await;
        assert_eq!(r.status(), axum::http::StatusCode::OK);
        let st: String = conn.query_row("SELECT status FROM agent_tasks WHERE id='task_a'", [],
            |r| r.get(0)).unwrap();
        assert_eq!(st, "active", "draft→active 迁移落库");
        let r = agent_task_activate_api(axum::extract::Path("task_a".into())).await;
        assert_eq!(r.status(), axum::http::StatusCode::NOT_FOUND, "active 再激活=状态不允许");
        // 任务不存在但挂孤儿 ready 计划（无外键）：越过计划检查后 UPDATE 零行 → 404
        mk_ready_plan(&conn, "task_ghost");
        let r = agent_task_activate_api(axum::extract::Path("task_ghost".into())).await;
        assert_eq!(r.status(), axum::http::StatusCode::NOT_FOUND, "任务不存在");
    }

    /// run 启动校验链：仅 active 可启动；active 须有 ready 计划；预算门拦截（automation 同口径）；守卫先于 run 落库
    #[tokio::test]
    async fn t13_task_run_guards_reject_illegal_transitions() {
        let (_g, conn, _dir) = fixture("run");
        mk_task(&conn, "task_d", "draft", "[\"search\"]");
        mk_ready_plan(&conn, "task_d");
        let r = agent_task_run_api(axum::extract::Path("task_d".into())).await;
        assert_eq!(r.status(), axum::http::StatusCode::CONFLICT, "draft 不可 run");
        mk_task(&conn, "task_np", "active", "[\"search\"]"); // SQL 直改模拟旁路态
        let r = agent_task_run_api(axum::extract::Path("task_np".into())).await;
        assert_eq!(r.status(), axum::http::StatusCode::CONFLICT, "active 无 ready 计划不可 run");
        let r = agent_task_run_api(axum::extract::Path("task_none".into())).await;
        assert_eq!(r.status(), axum::http::StatusCode::NOT_FOUND, "任务不存在");
        // 预算门：任务自身 1h 窗口实耗（llm_usage×agent_runs 归因）
        // ≥ budget_1h_tokens 即拦——原 automatic_budget_block 只读 automation_definitions
        //（agent 任务从不写该表）恒放行。造最小两表 + 该任务 1h 内 100 tokens 用量
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS llm_usage(
               ts TEXT, tokens_in INTEGER, tokens_out INTEGER,
               source TEXT, purpose TEXT, run_id TEXT DEFAULT '', channel TEXT DEFAULT 'interactive');").unwrap();
        // 该任务 1h 窗口内已用 100 tokens（经 run 归因）
        conn.execute("INSERT INTO llm_usage(ts,tokens_in,tokens_out,source,purpose,run_id,channel) VALUES(?,60,40,'m','p','arun_b1','automatic')",
            rusqlite::params![now_utc()]).unwrap();
        conn.execute("INSERT INTO agent_runs(id,task_id,plan_id,plan_version,status,phase,tokens,steps,tool_calls_json,stop_reason,started_at,finished_at,origin)
            VALUES('arun_b1','task_b','plan_x',1,'done','execute',100,1,'[]','','','','manual')", []).unwrap();
        mk_task_budget(&conn, "task_b", "active", "[\"search\"]", 50);
        mk_ready_plan(&conn, "task_b");
        let r = agent_task_run_api(axum::extract::Path("task_b".into())).await;
        assert_eq!(r.status(), axum::http::StatusCode::CONFLICT, "预算门拦截");
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM agent_runs WHERE id != 'arun_b1'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "全部拒绝路径不得落新 run 行（arun_b1 为用量夹具）");
    }

    /// L12 锚：执行器已接线——run 返回 queued 并后台推进到终态（测试环境无 llm.json →
    /// llm_chat_as None → failed/llm_unavailable，毫秒级；queued→running→failed 全程落库留痕）
    #[tokio::test]
    async fn t13_run_executor_wired_queued_to_terminal() {
        let (_g, conn, _dir) = fixture("exec");
        mk_task(&conn, "task_e", "active", "[\"search\"]");
        mk_ready_plan(&conn, "task_e");
        let r = agent_task_run_api(axum::extract::Path("task_e".into())).await;
        assert_eq!(r.status(), axum::http::StatusCode::OK);
        let b = body_json(r).await;
        assert_eq!(b["status"], serde_json::json!("queued"), "响应即 queued: {b}");
        assert!(b["error"].is_null(), "不得残留 executor_not_wired 时代口径: {b}");
        let run_id = b["run_id"].as_str().unwrap().to_string();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let terminal = loop {
            if let Some(row) = conn.query_row(
                "SELECT status,phase,stop_reason,started_at,finished_at FROM agent_runs WHERE id=?",
                [&run_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?))).ok() {
                if row.0 == "done" || row.0 == "failed" { break row; }
            }
            assert!(std::time::Instant::now() < deadline, "run 10 秒未到终态（执行器未推进?）");
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let (status, phase, stop, started, finished) = terminal;
        assert_eq!(status, "failed");
        assert_eq!(phase, "llm_unavailable", "空 ST_HOME 无 LLM 配置 → 全链不可用");
        assert_eq!(stop, "LLM 全链不可用");
        assert!(!started.is_empty(), "须经过 running（started_at 留痕）");
        assert!(!finished.is_empty(), "终态必须落 finished_at（不留僵尸 running）");
    }

    /// 执行器非法输入：任务不存在 → run 行终结为 failed/load_task（不留 queued 僵尸）
    #[test]
    fn t13_execute_run_missing_task_fails_fast() {
        let (_g, conn, _dir) = fixture("miss");
        conn.execute(
            "INSERT INTO agent_runs(id,task_id,plan_id,plan_version,status,phase,tokens,steps,
               tool_calls_json,stop_reason,started_at,finished_at,origin)
             VALUES('arun_t13','task_gone','','0','queued','',0,0,'[]','','','','manual')", []).unwrap();
        agent_execute_run("arun_t13".into(), "task_gone".into()); // 同步直调，无竞态
        let (s, p, reason): (String, String, String) = conn.query_row(
            "SELECT status,phase,stop_reason FROM agent_runs WHERE id='arun_t13'", [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!((s.as_str(), p.as_str()), ("failed", "load_task"), "任务缺失须终结 run");
        assert_eq!(reason, "任务不存在");
    }

    /// 执行器 deferred 分支只对 scheduler 触发的 run 顺延计划——
    /// 手动 run 也带 plan_id，原无条件覆写 next_run_at 会把 weekly 计划相位改成 +30min；
    /// 手动 run 只 finish 留痕不动计划。
    #[test]
    fn t13_execute_deferred_manual_run_keeps_plan_next_run_at() {
        let (_g, conn, _dir) = fixture("defr");
        // 撞全局日池：cap=1 且今日 automatic 通道已有 1 token（verdict Some → deferred 分支）
        conn.execute("INSERT INTO llm_usage(ts,tokens_in,tokens_out,source,purpose,run_id,channel) VALUES(?,1,0,'m','p','','automatic')",
            rusqlite::params![now_utc()]).unwrap();
        mk_task(&conn, "task_df", "active", "[\"search\"]");
        let phase = "2099-01-01T09:00:00+08:00".to_string(); // weekly 计划相位（远未来固定值）
        conn.execute(
            "INSERT INTO agent_plans(id,task_id,version,schedule,context_recipe_json,authority_snapshot,status,next_run_at,created_at)
             VALUES('plan_df','task_df',1,'weekly@Fri@09:00','[\"search\"]','{}','ready',?,?)",
            rusqlite::params![phase, now_utc()]).unwrap();
        // 手动 run（origin=manual，带 plan_id）：deferred 留痕但不动计划
        conn.execute(
            "INSERT INTO agent_runs(id,task_id,plan_id,plan_version,status,phase,tokens,steps,tool_calls_json,stop_reason,started_at,finished_at,origin)
             VALUES('arun_dfm','task_df','plan_df',1,'queued','validated',0,0,'[]','','','','manual')", []).unwrap();
        std::env::set_var("ST_AUTOMATIC_DAILY_TOKENS", "1");
        agent_execute_run("arun_dfm".into(), "task_df".into());
        std::env::remove_var("ST_AUTOMATIC_DAILY_TOKENS");
        let (st, stop, next): (String, String, String) = conn.query_row(
            "SELECT r.status, r.stop_reason, p.next_run_at FROM agent_runs r \
             JOIN agent_plans p ON p.id=r.plan_id WHERE r.id='arun_dfm'",
            [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!(st, "done", "deferred 以 done 终结: {stop}");
        assert!(stop.starts_with("deferred:"), "deferred 须留痕: {stop}");
        assert_eq!(next, phase, "手动 run 不得改计划相位（weekly 保持原 next_run_at）");
        // scheduler 触发：顺延 30min（窗口比对容差 ±60s）
        conn.execute(
            "INSERT INTO agent_runs(id,task_id,plan_id,plan_version,status,phase,tokens,steps,tool_calls_json,stop_reason,started_at,finished_at,origin)
             VALUES('arun_dfs','task_df','plan_df',1,'queued','scheduled',0,0,'[]','','','','scheduler')", []).unwrap();
        let t0 = chrono::Utc::now();
        std::env::set_var("ST_AUTOMATIC_DAILY_TOKENS", "1");
        agent_execute_run("arun_dfs".into(), "task_df".into());
        std::env::remove_var("ST_AUTOMATIC_DAILY_TOKENS");
        let t1 = chrono::Utc::now();
        let (st2, next2): (String, String) = conn.query_row(
            "SELECT r.status, p.next_run_at FROM agent_runs r \
             JOIN agent_plans p ON p.id=r.plan_id WHERE r.id='arun_dfs'",
            [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(st2, "done", "scheduler deferred 同样 done 终结");
        let next_at = chrono::DateTime::parse_from_rfc3339(&next2).unwrap().with_timezone(&chrono::Utc);
        let lo = t0 + chrono::Duration::minutes(30) - chrono::Duration::seconds(60);
        let hi = t1 + chrono::Duration::minutes(30) + chrono::Duration::seconds(60);
        assert!(next_at >= lo && next_at <= hi, "scheduler run 顺延 30min: {next2} 不在 [{lo},{hi}]");
    }

    /// 计划调度触发：到点 ready 计划落 queued run（origin=scheduler）并前进 next_run_at
    /// 不重发；同任务 inflight（queued/running）去重不再触发。
    #[test]
    fn t13_scheduler_tick_due_plan_spawns_and_dedups() {
        let (_g, conn, _dir) = fixture("sched");
        let now = chrono::Utc::now();
        let past = (now - chrono::Duration::minutes(10)).to_rfc3339();
        mk_task(&conn, "task_s", "active", "[\"search\"]");
        conn.execute(
            "INSERT INTO agent_plans(id,task_id,version,schedule,context_recipe_json,authority_snapshot,status,next_run_at,created_at)
             VALUES('plan_s','task_s',1,'every:60m','[\"search\"]','{}','ready',?,?)",
            rusqlite::params![past, now_utc()]).unwrap();
        let spawned = agent_scheduler_tick_on(&conn, None, now);
        assert_eq!(spawned.len(), 1, "到点计划恰触发一次: {spawned:?}");
        assert_eq!(spawned[0].1, "task_s");
        let (st, origin): (String, String) = conn.query_row(
            "SELECT status,origin FROM agent_runs WHERE id=?", [&spawned[0].0],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((st.as_str(), origin.as_str()), ("queued", "scheduler"), "调度触发归因 scheduler");
        let again = agent_scheduler_tick_on(&conn, None, now);
        assert!(again.is_empty(), "next_run_at 已前进（+60m）不重发: {again:?}");
        // 去重：把 next_run_at 拨回过去，同任务已有 queued run 不再触发
        conn.execute("UPDATE agent_plans SET next_run_at=? WHERE id='plan_s'", [past]).unwrap();
        let dedup = agent_scheduler_tick_on(&conn, None, now);
        assert!(dedup.is_empty(), "inflight queued 去重: {dedup:?}");
    }

    // ── ③ distill 批链（注入假件） ───────────────────────────────

    /// 单文件提炼链（假 LLM 注入）：候选→价值门控→双库落位（无 gguf → 向量 NULL 降级）；
    /// 二次调用幂等跳过（source_ref 判重）。注意现行契约：跳过判定在 core 内、LLM 已先调
    /// （批链层的省调由 todo 扫描前置判重承担，本测试锚定现状而非想象）。
    #[test]
    fn t13_distill_run_file_with_fake_llm_dual_db_idempotent() {
        let (_g, conn, _dir) = fixture("distill1");
        for i in 0..4 {
            conn.execute("INSERT INTO chunks(file,section,type,date,text) VALUES('f1.md',?,'note','2026-10-11',?)",
                rusqlite::params![format!("s{i}"), format!("第{i}块：熔断策略与预算闸结论。")]).unwrap();
        }
        let calls = std::cell::RefCell::new(0usize);
        let out = distill_run_file_with("f1.md", |sys, user| {
            *calls.borrow_mut() += 1;
            assert!(sys.contains("资料提炼器"), "注入件收到提炼系统说明: {sys}");
            assert!(user.contains("f1.md") && user.contains("块"), "注入件收到代表性抽样: {user}");
            Some(serde_json::json!([
                {"title": "熔断规则", "content": "连续失败三次触发熔断", "value": "high"},
                {"title": "预算口径", "content": "日顶 100k tokens", "value": "medium"},
                {"title": "低价值", "content": "过程性描述不算长期价值", "value": "low"}
            ]))
        });
        assert_eq!(*calls.borrow(), 1, "LLM 恰调用一次");
        assert_eq!(out["kept"], serde_json::json!(2), "high+medium 保留: {out}");
        assert_eq!(out["dropped_low"], serde_json::json!(1), "low 丢弃: {out}");
        let mc = mem_db_raw().unwrap();
        let n: i64 = mc.query_row(
            "SELECT COUNT(*) FROM memories WHERE source_ref='lib-distill:f1.md' AND status='active'",
            [], |r| r.get(0)).unwrap();
        assert_eq!(n, 2, "memory.db 真相源双条: {n}");
        let (nk, null_vec): (i64, i64) = conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(CASE WHEN vector IS NULL THEN 1 ELSE 0 END),0)
             FROM memories WHERE origin='agent'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((nk, null_vec), (2, 2), "kernel.db 检索面双条且无 gguf 全 NULL 向量降级");
        // 幂等：已有 active 提炼 → 跳过（库不再增长）
        let out2 = distill_run_file_with("f1.md", |_, _| Some(serde_json::json!([
            {"title": "x", "content": "y", "value": "high"}])));
        assert_eq!(out2["skipped"], serde_json::json!(true), "同源重提幂等跳过: {out2}");
        let n2: i64 = mc.query_row(
            "SELECT COUNT(*) FROM memories WHERE source_ref='lib-distill:f1.md'", [], |r| r.get(0)).unwrap();
        assert_eq!(n2, 2, "跳过路径不写新行");
    }

    /// 批链推进：每轮限 5 → 次轮续拉余量 → 全部闭环后「无待提炼源」；已提炼源在 todo
    /// 扫描阶段即跳过（省 LLM 调用——与单文件幂等口径互补）。
    #[test]
    fn t13_distill_batch_progression_limit_skip_drain() {
        let (_g, conn, _dir) = fixture("batch");
        for i in 1..=7 {
            for j in 0..2 {
                conn.execute("INSERT INTO chunks(file,section,type,date,text) VALUES(?1,?2,'note','2026-10-11',?3)",
                    rusqlite::params![format!("f{i:02}.md"), format!("s{j}"),
                        format!("文件{i}第{j}块：评审结论若干。")]).unwrap();
            }
        }
        let run = |f: &str| distill_run_file_with(f, |_, _| Some(serde_json::json!([
            {"title": "规则", "content": format!("{f} 的长期价值结论"), "value": "high"}])));
        let b1 = source_distill_batch_with(run);
        assert_eq!(b1["distilled"], serde_json::json!(5), "首轮限 5: {b1}");
        assert_eq!(b1["note"], serde_json::json!("每轮限 5 文件；未完下轮续拉"));
        assert_eq!(b1["results"].as_array().map(Vec::len), Some(5), "结果逐文件回传: {b1}");
        let b2 = source_distill_batch_with(run);
        assert_eq!(b2["distilled"], serde_json::json!(2), "次轮续拉余量: {b2}");
        let b3 = source_distill_batch_with(run);
        assert_eq!(b3["distilled"], serde_json::json!(0), "全部闭环");
        assert_eq!(b3["note"], serde_json::json!("无待提炼源"));
        let mc = mem_db_raw().unwrap();
        let n: i64 = mc.query_row(
            "SELECT COUNT(DISTINCT source_ref) FROM memories WHERE source_ref LIKE 'lib-distill:%'",
            [], |r| r.get(0)).unwrap();
        assert_eq!(n, 7, "七个源全部提炼闭环: {n}");
    }

    /// 判重下推 SQL 后第 401+ 文件不再饿死——字母序前 400 文件
    /// 全部已提炼时，旧「LIMIT 400 再客户端判重」恒取空 todo 误报「无待提炼源」；
    /// NOT EXISTS 把 LIMIT 作用于未提炼集合，尾部文件照常进入本轮。
    #[test]
    fn t13_distill_batch_no_starvation_beyond_alphabetical_400() {
        let (_g, conn, _dir) = fixture("starve");
        let mut conn = conn;
        // 前 400 字母序文件（d000..d399）有块且已提炼；第 401 个（z_starved.md）从未提炼
        {
            let tx = conn.transaction().unwrap();
            for i in 0..400i64 {
                let f = format!("d{i:03}.md");
                tx.execute("INSERT INTO chunks(file,section,type,date,text) VALUES(?1,'s','note','2026-10-11','正文')",
                    rusqlite::params![f]).unwrap();
            }
            tx.execute("INSERT INTO chunks(file,section,type,date,text) VALUES('z_starved.md','s','note','2026-10-11','正文')", []).unwrap();
            tx.commit().unwrap();
        }
        {
            let mut mc = mem_db_raw().unwrap();
            let tx = mc.transaction().unwrap();
            for i in 0..400i64 {
                let f = format!("d{i:03}.md");
                tx.execute(
                    "INSERT INTO memories(id,title,content,source_ref,created_at,status,space_id)
                     VALUES(?1,?1,'已提炼','lib-distill:'||?2,'2026-10-01T00:00:00+00:00','active','default')",
                    rusqlite::params![format!("mem_d{i:03}"), f]).unwrap();
            }
            tx.commit().unwrap();
        }
        let called = std::cell::RefCell::new(vec![]);
        let out = source_distill_batch_with(|f| {
            called.borrow_mut().push(f.to_string());
            serde_json::json!({"kept": 0})
        });
        assert_eq!(out["distilled"], serde_json::json!(1), "尾部文件不再被前 400 已提炼文件挡死: {out}");
        assert_eq!(*called.borrow(), vec!["z_starved.md".to_string()], "恰执行尾部未提炼文件: {:?}", called.borrow());
    }

    /// 批链预算降级：今日 source_distill 用量超上限 → 首文件执行前即停，单文件执行器零调用
    #[test]
    fn t13_distill_batch_budget_stop_degrades() {
        let (_g, conn, _dir) = fixture("budget");
        conn.execute("INSERT INTO chunks(file,section,type,date,text) VALUES('fb.md','s','note','2026-10-11','正文')", []).unwrap();
        conn.execute(
            "INSERT INTO llm_usage(ts,tokens_in,tokens_out,source,purpose) VALUES(?1,150000,0,'rust:test','source_distill')",
            rusqlite::params![now_utc()]).unwrap();
        let called = std::cell::RefCell::new(0usize);
        let out = source_distill_batch_with(|_f| {
            *called.borrow_mut() += 1;
            serde_json::json!({"kept": 0})
        });
        assert_eq!(*called.borrow(), 0, "预算耗尽时单文件执行器不得被调");
        assert_eq!(out["distilled"], serde_json::json!(0), "零文件执行: {out}");
        assert_eq!(out["note"], serde_json::json!("每日提炼预算已到，明日续拉"));
        let (used, cap): (i64, i64) = (out["budget_used"].as_i64().unwrap_or(0),
            out["budget_cap"].as_i64().unwrap_or(0));
        assert!(used >= 150_000 && used >= cap, "用量读数入响应且已触顶: used={used} cap={cap}");
    }

    /// per_round_config 三层——env > config.json > 默认（automatic_daily_cap 同模式）。
    /// env 分支用本测试专属变量名（per_round_config 参数化直测，防并行串扰）+ 末尾 remove_var；
    /// config 分支经 fixture 钉 ST_HOME 后写钉定目录 config.json（read_config 走 data_file，
    /// 先例 memhealth compact 测试——全程持 ST_HOME_TEST_LOCK 串行，无并行改写窗口）。
    #[test]
    fn t154_per_round_config_env_config_default_layers() {
        let (_g, _conn, dir) = fixture("prc");
        // 默认层：env 未设 + config.json 不存在
        assert_eq!(per_round_config("ST_T154_TEST_PER_ROUND", "t154_per_round", 5), 5,
            "两层皆缺省回落默认值");
        // config 层：钉定目录写 config.json（read_config → data_file("config.json")）
        std::fs::write(dir.join("config.json"), r#"{"t154_per_round": 9}"#).unwrap();
        assert_eq!(per_round_config("ST_T154_TEST_PER_ROUND", "t154_per_round", 5), 9,
            "config 层生效");
        // env 层压过 config 层
        std::env::set_var("ST_T154_TEST_PER_ROUND", "7");
        assert_eq!(per_round_config("ST_T154_TEST_PER_ROUND", "t154_per_round", 5), 7,
            "env 层最高");
        // env=0 拒绝 → 回落 config 层（防误配把批次关死）
        std::env::set_var("ST_T154_TEST_PER_ROUND", "0");
        assert_eq!(per_round_config("ST_T154_TEST_PER_ROUND", "t154_per_round", 5), 9,
            "env=0 视为未配置回落 config");
        // env 非法（含首尾空白后仍非数字）→ 回落 config 层
        std::env::set_var("ST_T154_TEST_PER_ROUND", " 3x ");
        assert_eq!(per_round_config("ST_T154_TEST_PER_ROUND", "t154_per_round", 5), 9,
            "env 非法视为未配置回落 config");
        // env 合法且带空白 → trim 后生效
        std::env::set_var("ST_T154_TEST_PER_ROUND", " 4 ");
        assert_eq!(per_round_config("ST_T154_TEST_PER_ROUND", "t154_per_round", 5), 4,
            "env 带空白 trim 后生效");
        std::env::remove_var("ST_T154_TEST_PER_ROUND");
        // config=0 同样拒绝 → 回落默认
        std::fs::write(dir.join("config.json"), r#"{"t154_per_round": 0}"#).unwrap();
        assert_eq!(per_round_config("ST_T154_TEST_PER_ROUND", "t154_per_round", 5), 5,
            "config=0 视为未配置回落默认");
    }

    /// distill 每轮批量参数化——ST_DISTILL_PER_ROUND 覆盖默认 5（take 与 note 文案
    /// 随动）；撤 env 后回落默认 5。全程持 fixture 锁，env 设/撤不与并行测试互见。
    #[test]
    fn t154_distill_batch_per_round_env_override() {
        let (_g, conn, _dir) = fixture("prcbatch");
        for i in 1..=4 {
            for j in 0..2 {
                conn.execute("INSERT INTO chunks(file,section,type,date,text) VALUES(?1,?2,'note','2026-10-11',?3)",
                    rusqlite::params![format!("f{i:02}.md"), format!("s{j}"),
                        format!("文件{i}第{j}块：评审结论若干。")]).unwrap();
            }
        }
        let run = |f: &str| distill_run_file_with(f, |_, _| Some(serde_json::json!([
            {"title": "规则", "content": format!("{f} 的长期价值结论"), "value": "high"}])));
        std::env::set_var("ST_DISTILL_PER_ROUND", "2");
        let b1 = source_distill_batch_with(run);
        assert_eq!(b1["distilled"], serde_json::json!(2), "env=2 首轮只提炼 2: {b1}");
        assert_eq!(b1["note"], serde_json::json!("每轮限 2 文件；未完下轮续拉"),
            "note 文案随参数动态: {b1}");
        std::env::remove_var("ST_DISTILL_PER_ROUND");
        let b2 = source_distill_batch_with(run);
        assert_eq!(b2["distilled"], serde_json::json!(2), "撤 env 后默认 5 限内取余量 2: {b2}");
        assert_eq!(b2["note"], serde_json::json!("每轮限 5 文件；未完下轮续拉"),
            "默认态 note 保持旧口径: {b2}");
        let b3 = source_distill_batch_with(run);
        assert_eq!(b3["distilled"], serde_json::json!(0), "全部闭环");
        assert_eq!(b3["note"], serde_json::json!("无待提炼源"));
    }

    // ── （迭代 ）：提炼零产出账本 ──────────────────────
    // 零产出文件防饿死：模型有效响应但判定无长期价值（gate_kept=0 且 kept=0）的文件落
    // kernel.db distill_ledger（file+sig 内容指纹），选源时排除；内容变化（sig 不一致）
    // 自然重新入选，入选后旧账本行删除；模型故障（llm_failed）不落账、下轮照常重试；
    // 连续 2 次 llm_failed 中止本轮（llm_unavailable，不再空打满 per_round 烧预算）。

    /// 账本行数助手（distill_ledger 表不存在时 -1：旧实现缺账本在断言中可见）
    fn ledger_rows(conn: &Connection, file: &str) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM distill_ledger WHERE file=?", [file], |r| r.get(0))
            .unwrap_or(-1)
    }

    /// T2 验收锚：per_round=1、文件 A（模型有效响应但零产出）与 B——旧实现第 2 轮仍选 A
    /// （同类文件在队首累积即饿死 B）；新实现第 1 轮后 A 落账、第 2 轮被账本排除改选 B；
    /// A 有且仅有 1 行账本（INSERT OR REPLACE 不重复增行）。
    #[test]
    fn t2_ledger_zero_output_unblocks_queue_anchor() {
        let (_g, conn, _dir) = fixture("t2anchor");
        for f in ["a_zero.md", "b_next.md"] {
            for j in 0..2 {
                conn.execute("INSERT INTO chunks(file,section,type,date,text) VALUES(?1,?2,'note','2026-10-11',?3)",
                    rusqlite::params![f, format!("s{j}"), format!("{f} 第{j}块：寒暄与过程性描述。")]).unwrap();
            }
        }
        let called = std::cell::RefCell::new(vec![]);
        let run = |f: &str| {
            called.borrow_mut().push(f.to_string());
            // 模型有效响应但候选全 low → gate_kept=0 零产出（判定无长期价值）
            distill_run_file_with(f, |_, _| Some(serde_json::json!([
                {"title": "寒暄", "content": "过程性内容无长期价值", "value": "low"}])))
        };
        let r1 = source_distill_batch_inner(run, 1);
        assert_eq!(*called.borrow(), vec!["a_zero.md".to_string()], "第 1 轮字母序选 A: {r1}");
        assert_eq!(r1["results"][0]["gate_kept"], serde_json::json!(0), "core 回传门控放行数: {r1}");
        assert_eq!(r1["ledger"]["empty"], serde_json::json!(1), "本轮零产出落账 1: {r1}");
        assert_eq!(ledger_rows(&conn, "a_zero.md"), 1, "A 有且仅有 1 行账本");
        let r2 = source_distill_batch_inner(run, 1);
        assert_eq!(*called.borrow(), vec!["a_zero.md".to_string(), "b_next.md".to_string()],
            "第 2 轮选 B——A 不再霸占队首: {r2}");
        assert_eq!(ledger_rows(&conn, "a_zero.md"), 1, "A 账本行仍恰 1 行");
    }

    /// 内容变化重新入选：A 落账后追加一块（sig 变化）→ 下轮 A 重新入选；该轮产出记忆
    /// （kept>0）→ 账本行被删除；记忆入库后回到判重排除（「无待提炼源」）。
    #[test]
    fn t2_ledger_content_change_reselects_and_clears() {
        let (_g, conn, _dir) = fixture("t2sig");
        for j in 0..2 {
            conn.execute("INSERT INTO chunks(file,section,type,date,text) VALUES('a_ch.md',?1,'note','2026-10-11',?2)",
                rusqlite::params![format!("s{j}"), format!("第{j}块：寒暄。")]).unwrap();
        }
        let called = std::cell::RefCell::new(vec![]);
        let r1 = source_distill_batch_inner(|f| {
            called.borrow_mut().push(f.to_string());
            distill_run_file_with(f, |_, _| Some(serde_json::json!([
                {"title": "寒暄", "content": "过程性", "value": "low"}])))
        }, 1);
        assert_eq!(ledger_rows(&conn, "a_ch.md"), 1, "零产出落账: {r1}");
        // 追加一块 → sig 不一致 → 账本排除失效重新入选；本轮 high 价值产出记忆 → 账本行删除
        conn.execute("INSERT INTO chunks(file,section,type,date,text) VALUES('a_ch.md','s2','note','2026-10-11','新增块：熔断策略结论。')", []).unwrap();
        let r2 = source_distill_batch_inner(|f| {
            called.borrow_mut().push(f.to_string());
            distill_run_file_with(f, |_, _| Some(serde_json::json!([
                {"title": "熔断规则", "content": "连续失败三次触发熔断", "value": "high"}])))
        }, 1);
        assert_eq!(*called.borrow(), vec!["a_ch.md".to_string(), "a_ch.md".to_string()],
            "内容变化重新入选: {r2}");
        assert_eq!(r2["results"][0]["kept"], serde_json::json!(1), "本轮产出 1 条记忆: {r2}");
        assert_eq!(ledger_rows(&conn, "a_ch.md"), 0, "kept>0 后账本行被删除");
        let r3 = source_distill_batch_inner(|f| {
            called.borrow_mut().push(f.to_string());
            serde_json::json!({"kept": 0})
        }, 1);
        assert_eq!(r3["note"], serde_json::json!("无待提炼源"), "记忆入库后判重排除: {r3}");
        assert_eq!(r3["ledger"]["empty"], serde_json::json!(0), "空轮账本零产出计数为 0: {r3}");
    }

    /// 冷却行读取助手：(fails, retry_after)
    fn ledger_cooldown(conn: &Connection, file: &str) -> (i64, String) {
        conn.query_row("SELECT fails, retry_after FROM distill_ledger WHERE file=?", [file],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap_or((-1, String::new()))
    }

    /// 已出网失败（有响应但无 JSON / AttemptFailed*）写冷却行——冷却期内不入选
    /// （确定性失败的文件不再每夜霸占队首），到期自动重新入选；零产出计数不受影响。
    #[test]
    fn t2_sent_failure_cools_down_then_retries_after_expiry() {
        let (_g, conn, _dir) = fixture("t2fail");
        conn.execute("INSERT INTO chunks(file,section,type,date,text) VALUES('a_llm.md','s','note','2026-10-11','正文')", []).unwrap();
        let called = std::cell::RefCell::new(vec![]);
        let run = |f: &str| {
            called.borrow_mut().push(f.to_string());
            distill_run_file_with(f, |_, _| None)   // 有响应但无 JSON
        };
        let t0 = "2026-12-11T03:07:00+00:00";
        let r1 = source_distill_batch_at(run, 1, t0);
        assert_eq!(r1["results"][0]["llm_failed"], serde_json::json!(true),
            "无 JSON → 结果追加 llm_failed: {r1}");
        assert_eq!(r1["results"][0]["llm_sent"], serde_json::json!(true), "已出网 → llm_sent: {r1}");
        assert!(r1.get("llm_unavailable").is_none(), "单次失败不触发中止: {r1}");
        assert_eq!(r1["ledger"]["empty"], serde_json::json!(0), "失败不计零产出: {r1}");
        assert_eq!(r1["ledger"]["cooling"], serde_json::json!(1), "本轮写 1 条冷却行: {r1}");
        let (fails, retry_after) = ledger_cooldown(&conn, "a_llm.md");
        assert_eq!((fails, retry_after.as_str()), (1, "2026-12-13T03:07:00+00:00"),
            "首次失败冷却 2 天（跨过次日夜链）");
        // 次日同一时刻：冷却期内不入选，模型零调用
        let r2 = source_distill_batch_at(run, 1, "2026-12-12T03:07:00+00:00");
        assert_eq!(r2["distilled"], serde_json::json!(0), "冷却期内不入选: {r2}");
        assert_eq!(*called.borrow(), vec!["a_llm.md".to_string()], "模型只被调用 1 次: {:?}", called.borrow());
        // 到期后重新入选；再失败 → fails=2、冷却翻倍到 4 天
        let r3 = source_distill_batch_at(run, 1, "2026-12-13T03:07:01+00:00");
        assert_eq!(*called.borrow(), vec!["a_llm.md".to_string(), "a_llm.md".to_string()],
            "到期自动重新入选: {r3}");
        let (fails, retry_after) = ledger_cooldown(&conn, "a_llm.md");
        assert_eq!((fails, retry_after.as_str()), (2, "2026-12-17T03:07:01+00:00"),
            "重复失败冷却期翻倍为 4 天");
        // 冷却期间内容变化（sig 不一致）→ 冷却失效立即重新入选
        conn.execute("INSERT INTO chunks(file,section,type,date,text) VALUES('a_llm.md','s2','note','2026-10-11','新增块')", []).unwrap();
        let r4 = source_distill_batch_at(run, 1, "2026-12-13T06:00:00+00:00");
        assert_eq!(r4["distilled"], serde_json::json!(1), "内容变化不受冷却约束: {r4}");
        assert_eq!(ledger_cooldown(&conn, "a_llm.md").0, 1, "内容已变 → 失败计数从 1 重新计");
    }

    /// 锚：队首两个文件确定性失败——旧逻辑每夜在同样两处连败中止、提炼链永久卡死；
    /// 冷却后次日夜链越过它们推进，到期才重试。
    #[test]
    fn t2_deterministic_head_failures_cannot_stall_queue() {
        let (_g, conn, _dir) = fixture("t2head");
        for f in ["f1.md", "f2.md", "f3.md"] {
            conn.execute("INSERT INTO chunks(file,section,type,date,text) VALUES(?1,'s','note','2026-10-11','正文')",
                rusqlite::params![f]).unwrap();
        }
        let called = std::cell::RefCell::new(vec![]);
        let run = |f: &str| {
            called.borrow_mut().push(f.to_string());
            if f == "f3.md" {
                serde_json::json!({"file": f, "kept": 1, "dropped_low": 0, "ids": ["m1"], "gate_kept": 1})
            } else {
                serde_json::json!({"file": f, "kept": 0, "dropped_low": 0, "ids": [],
                    "gate_kept": 0, "llm_failed": true, "llm_sent": true})
            }
        };
        let night1 = source_distill_batch_at(run, 3, "2026-12-11T03:07:00+00:00");
        assert_eq!(night1["llm_unavailable"], serde_json::json!(true), "第 1 夜连败中止: {night1}");
        assert!(night1["note"].as_str().unwrap().contains("2 个文件进入失败冷却期"), "{}", night1["note"]);
        // 次日夜链：f1/f2 冷却中 → 选到 f3 并成功（旧逻辑在此再次于 f1、f2 中止）
        called.borrow_mut().clear();
        let night2 = source_distill_batch_at(run, 3, "2026-12-12T03:07:00+00:00");
        assert_eq!(*called.borrow(), vec!["f3.md".to_string()],
            "次夜越过冷却中的队首两个文件: {:?}", called.borrow());
        assert!(night2.get("llm_unavailable").is_none(), "次夜不再中止: {night2}");
    }

    /// 未出网即被拒（预算/无供应商，NotSent）：不计零产出、不写冷却行——不是文件的错，
    /// 下轮（模型或预算恢复后）立即照常重试，不因模型故障几晚而延迟。
    #[test]
    fn t2_not_sent_failure_writes_no_ledger_row() {
        let (_g, conn, _dir) = fixture("t2notsent");
        conn.execute("INSERT INTO chunks(file,section,type,date,text) VALUES('a_budget.md','s','note','2026-10-11','正文')", []).unwrap();
        let r1 = source_distill_batch_at(|f|
            distill_run_file_reason_with(f, |_, _| Err(crate::llm::LlmSendError::NotSent("预算触顶".into()))),
            1, "2026-12-11T03:07:00+00:00");
        assert_eq!(r1["results"][0]["llm_failed"], serde_json::json!(true), "{r1}");
        assert!(r1["results"][0].get("llm_sent").is_none(), "未出网被拒不得标 llm_sent: {r1}");
        assert_eq!(ledger_rows(&conn, "a_budget.md"), 0, "未出网被拒不落任何账本行");
        assert_eq!(r1["ledger"]["cooling"], serde_json::json!(0), "{r1}");
        let called = std::cell::RefCell::new(0usize);
        let r2 = source_distill_batch_at(|_f| { *called.borrow_mut() += 1; serde_json::json!({"kept": 0}) },
            1, "2026-12-11T03:08:00+00:00");
        assert_eq!(*called.borrow(), 1, "下轮立即照常重试（无冷却）: {r2}");
    }

    /// 冷却期阶梯纯函数：2/4/8/16/30 封顶；到期时刻按 now 加天数、格式与 now_utc 一致。
    #[test]
    fn t2_cooldown_days_ladder_and_retry_after_format() {
        assert_eq!((1..=6).map(distill_cooldown_days).collect::<Vec<_>>(), vec![2, 4, 8, 16, 30, 30]);
        assert_eq!(distill_retry_after("2026-12-11T03:07:00+00:00", 1), "2026-12-13T03:07:00+00:00");
        assert_eq!(distill_retry_after("2026-12-30T03:07:00+00:00", 4), "2027-01-15T03:07:00+00:00", "跨年进位");
        assert_eq!(distill_retry_after("bad", 1), "bad", "now 不可解析 → 原样返回（等于立即到期）");
    }

    /// 选源查询的聚合子查询按 chunks(file) 关联——夹具自建的 chunks 无该索引
    /// （CLI 自举库同款），批链首次运行须幂等补建，且选源执行计划走索引而非全表扫
    /// （无索引实测：50 条账本行 168s、200 行超 6 分钟，必撞 source_distill 任务超时）。
    #[test]
    fn t2_batch_ensures_chunks_file_index_and_plan_uses_it() {
        let (_g, conn, _dir) = fixture("t2idx");
        let idx = |c: &Connection| c.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='idx_chunks_file'", [],
            |r| r.get::<_, i64>(0)).unwrap_or(-1);
        assert_eq!(idx(&conn), 0, "前提：夹具 chunks 自建无 idx_chunks_file");
        conn.execute("INSERT INTO chunks(file,section,type,date,text) VALUES('a.md','s','note','2026-10-11','正文')", []).unwrap();
        let _ = source_distill_batch_at(|_| serde_json::json!({"kept": 0}), 1, "2026-12-11T03:07:00+00:00");
        assert_eq!(idx(&conn), 1, "批链运行后索引已建");
        let rows: Vec<String> = {
            let mut st = conn.prepare("EXPLAIN QUERY PLAN SELECT DISTINCT c.file FROM chunks c \
                WHERE c.type!='lib' AND NOT EXISTS (SELECT 1 FROM distill_ledger d WHERE d.file=c.file \
                  AND d.sig=(SELECT COUNT(*) FROM chunks x WHERE x.file=c.file)) \
                ORDER BY c.file LIMIT 400").unwrap();
            st.query_map([], |r| r.get::<_, String>(3)).unwrap().filter_map(row_ok).collect()
        };
        let plan = rows.join(" | ");
        assert!(rows.iter().any(|r| r.contains("USING INDEX idx_chunks_file")),
            "选源计划须走 idx_chunks_file: {plan}");
        assert!(!rows.iter().any(|r| r.trim_end() == "SCAN c" || r.trim_end() == "SCAN x"),
            "外层与聚合子查询均不得全表扫 chunks: {plan}");
    }

    /// 正式建表（内核启动 init_empty_storage）即带 idx_chunks_file——全新安装与
    /// 存量库（幂等 IF NOT EXISTS）都有，不等回填端点或提炼任务补建。
    #[test]
    fn t2_kernel_schema_init_creates_chunks_file_index() {
        let (_g, conn, dir) = fixture("t2schema");
        drop(conn);
        for suffix in ["", "-wal", "-shm"] { std::fs::remove_file(dir.join(format!("kernel.db{suffix}"))).ok(); }
        crate::conn::init_empty_storage();
        let c = Connection::open(dir.join("kernel.db")).unwrap();
        let n: i64 = c.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='idx_chunks_file' \
             AND tbl_name='chunks'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "init_empty_storage 后 idx_chunks_file 须存在");
        // 重复 init（模拟重启）幂等
        crate::conn::init_empty_storage();
    }

    /// 连续 2 个 llm_failed → 本轮中止：llm_unavailable=true、note 固定文案、
    /// run_one 恰被调用 2 次（第 3 个文件不再空打），全部不落账。
    #[test]
    fn t2_ledger_consecutive_llm_failure_aborts_round() {
        let (_g, conn, _dir) = fixture("t2abort");
        for f in ["f1.md", "f2.md", "f3.md"] {
            conn.execute("INSERT INTO chunks(file,section,type,date,text) VALUES(?1,'s','note','2026-10-11','正文')",
                rusqlite::params![f]).unwrap();
        }
        let called = std::cell::RefCell::new(vec![]);
        let out = source_distill_batch_inner(|f| {
            called.borrow_mut().push(f.to_string());
            serde_json::json!({"file": f, "kept": 0, "dropped_low": 0, "ids": [],
                "gate_kept": 0, "llm_failed": true})
        }, 3);
        assert_eq!(*called.borrow(), vec!["f1.md".to_string(), "f2.md".to_string()],
            "恰调用 2 次即中止，f3 不再空打: {:?}", called.borrow());
        assert_eq!(out["llm_unavailable"], serde_json::json!(true), "{out}");
        assert_eq!(out["note"], serde_json::json!("LLM 不可用（连续 2 次无有效响应），本轮中止，下轮重试"));
        assert_eq!(out["distilled"], serde_json::json!(2), "失败结果仍逐文件回传: {out}");
        for f in ["f1.md", "f2.md", "f3.md"] {
            assert_eq!(ledger_rows(&conn, f), 0, "失败不落账: {f}");
        }
    }

    /// 任一成功结果清零连续计数：失败-成功-失败-失败 → 第 4 个文件才触发中止（run_one
    /// 恰调 4 次）；成功序列中的零产出文件照常落账，失败文件不落账。
    #[test]
    fn t2_ledger_fail_streak_resets_on_success() {
        let (_g, conn, _dir) = fixture("t2streak");
        for f in ["g1.md", "g2.md", "g3.md", "g4.md", "g5.md"] {
            conn.execute("INSERT INTO chunks(file,section,type,date,text) VALUES(?1,'s','note','2026-10-11','正文')",
                rusqlite::params![f]).unwrap();
        }
        let called = std::cell::RefCell::new(vec![]);
        let out = source_distill_batch_inner(|f| {
            called.borrow_mut().push(f.to_string());
            if f == "g2.md" {
                serde_json::json!({"file": f, "kept": 0, "dropped_low": 1, "ids": [], "gate_kept": 0})
            } else {
                serde_json::json!({"file": f, "kept": 0, "dropped_low": 0, "ids": [],
                    "gate_kept": 0, "llm_failed": true})
            }
        }, 5);
        assert_eq!(*called.borrow(),
            vec!["g1.md".to_string(), "g2.md".to_string(), "g3.md".to_string(), "g4.md".to_string()],
            "g2 成功清零计数，g4 连败触发中止: {:?}", called.borrow());
        assert_eq!(out["llm_unavailable"], serde_json::json!(true), "{out}");
        assert_eq!(ledger_rows(&conn, "g2.md"), 1, "g2 有效响应零产出 → 照常落账");
        assert_eq!(ledger_rows(&conn, "g1.md"), 0, "g1 失败不落账");
        assert_eq!(out["ledger"]["empty"], serde_json::json!(1), "本轮零产出计数 1: {out}");
    }

    // ═══ 提炼速率：每日预算 config 层 / 软时限 / 续排 / 非会话优先 ═══

    /// 续排检查用：queued 状态的 source_distill 任务行数（jobs 表不存在=0，防「不续排」断言误伤）
    fn trate_queued_distill_jobs(conn: &Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM jobs WHERE kind='source_distill' AND status='queued'",
            [], |r| r.get(0)).unwrap_or(0)
    }

    /// 续排取消检查夹具：建 jobs 表并插入一行提炼任务（status 入参模拟本轮任务的状态）
    fn trate_insert_job(conn: &Connection, status: &str) {
        conn.execute_batch("CREATE TABLE IF NOT EXISTS jobs(id INTEGER PRIMARY KEY AUTOINCREMENT,
            kind TEXT,label TEXT,argv TEXT,status TEXT DEFAULT 'queued',progress TEXT,
            pid INTEGER,exit_code INTEGER,created_at TEXT,started_at TEXT,
            finished_at TEXT,log TEXT DEFAULT '');").unwrap();
        conn.execute("INSERT INTO jobs(kind,label,argv,status,created_at) VALUES('source_distill','t','[\"source_distill\"]',?1,'2026-12-11T03:07:00+00:00')",
            [status]).unwrap();
    }

    /// 每日预算三层取值：env（可解析即生效，0=不限）> config（正整数）> 默认 100k。
    #[test]
    fn trate_distill_daily_cap_layers() {
        assert_eq!(distill_daily_cap_layers(None, None), 100_000, "两层皆缺省回落默认");
        assert_eq!(distill_daily_cap_layers(None, Some(500_000)), 500_000, "config 层生效");
        assert_eq!(distill_daily_cap_layers(None, Some(0)), 100_000, "config=0 视为未配置回落默认");
        assert_eq!(distill_daily_cap_layers(None, Some(-5)), 100_000, "config 负数回落默认");
        assert_eq!(distill_daily_cap_layers(Some("300000"), Some(500_000)), 300_000, "env 压过 config");
        assert_eq!(distill_daily_cap_layers(Some("0"), Some(500_000)), 0, "env=0 即不限（既有语义不变）");
        assert_eq!(distill_daily_cap_layers(Some("x"), Some(500_000)), 500_000, "env 非法回落 config");
    }

    /// config.json distill_daily_tokens 真被批链读到（此前只有 env 一层、默认值写死）：
    /// budget_cap 随动，用量到顶即首文件前停。
    #[test]
    fn trate_distill_batch_reads_daily_cap_from_config() {
        let (_g, conn, dir) = fixture("tratecap");
        std::fs::write(dir.join("config.json"), r#"{"distill_daily_tokens": 300}"#).unwrap();
        conn.execute("INSERT INTO chunks(file,section,type,date,text) VALUES('c.md','s','note','2026-10-11','正文')", []).unwrap();
        let called = std::cell::RefCell::new(0usize);
        let run = |f: &str| { let _ = f; *called.borrow_mut() += 1; serde_json::json!({"kept": 0}) };
        let r1 = source_distill_batch_timed(run, 5, "2026-12-11T03:07:00+00:00", 1200);
        assert_eq!(r1["budget_cap"], serde_json::json!(300), "config 层预算入响应: {r1}");
        assert_eq!(*called.borrow(), 1, "预算内照常执行");
        // 手工把今日用量顶到 300 → 下轮首文件前即停
        conn.execute("INSERT INTO llm_usage(ts,tokens_in,tokens_out,source,purpose) VALUES(?1,200,100,'rust:test','source_distill')",
            rusqlite::params![now_utc()]).unwrap();
        *called.borrow_mut() = 0;
        let r2 = source_distill_batch_timed(run, 5, "2026-12-11T03:07:00+00:00", 1200);
        assert_eq!(*called.borrow(), 0, "用量到顶不得再调执行器: {r2}");
        assert_eq!(r2["note"], serde_json::json!("每日提炼预算已到，明日续拉"));
    }

    /// 软时限随队列硬超时按比例推导（同图谱公式）：1800s 硬 → 1200s 软（给末文件
    /// 240s 模型超时与落账留余量）。纯函数断言，不读环境变量（并行测试不串扰）。
    #[test]
    fn trate_distill_soft_deadline_is_two_thirds_of_hard() {
        assert_eq!(crate::memhealth::kg_soft_deadline_secs(1800), 1200);
        assert_eq!(crate::memhealth::kg_soft_deadline_secs(90), 60, "下限保底 60s");
    }

    /// 软时限：本轮处理过文件且到点 → 不再开新文件（soft=0 即首文件后到点）；首个文件必跑。
    #[test]
    fn trate_distill_soft_deadline_stops_round_after_first_file() {
        let (_g, conn, _dir) = fixture("tratesoft");
        for f in ["s1.md", "s2.md", "s3.md"] {
            conn.execute("INSERT INTO chunks(file,section,type,date,text) VALUES(?1,'s','note','2026-10-11','正文')",
                rusqlite::params![f]).unwrap();
        }
        let called = std::cell::RefCell::new(vec![]);
        let out = source_distill_batch_timed(|f| {
            called.borrow_mut().push(f.to_string()); serde_json::json!({"kept": 0}) },
            10, "2026-12-11T03:07:00+00:00", 0);
        assert_eq!(*called.borrow(), vec!["s1.md".to_string()], "到点后只跑首个文件: {:?}", called.borrow());
        assert_eq!(out["distilled"], serde_json::json!(1));
        assert_eq!(out["soft_secs"], serde_json::json!(0));
        assert_eq!(out["note"], serde_json::json!("本轮时限到（0 秒），未完下轮续拉"));
        assert_eq!(out["continued"], serde_json::json!(false), "假执行器零 token 消耗 → 不续排");
    }

    /// 续排：本轮因每轮上限收尾、预算有余、确有 token 消耗 → 自动排下一轮（恰一轮）。
    /// 速率自此只由每日预算决定，不依赖「日链 1 次 + 入库事件」的触发次数。
    #[test]
    fn trate_distill_continues_next_round_when_budget_left() {
        let (_g, conn, dir) = fixture("tratecont");
        std::fs::write(dir.join("config.json"), r#"{"distill_daily_tokens": 1000}"#).unwrap();
        for f in ["k1.md", "k2.md", "k3.md", "k4.md"] {
            conn.execute("INSERT INTO chunks(file,section,type,date,text) VALUES(?1,'s','note','2026-10-11','正文')",
                rusqlite::params![f]).unwrap();
        }
        let run = |f: &str| {
            conn.execute("INSERT INTO llm_usage(ts,tokens_in,tokens_out,source,purpose) VALUES(?1,60,40,'rust:test','source_distill')",
                rusqlite::params![now_utc()]).unwrap();
            serde_json::json!({"file": f, "kept": 0})
        };
        let out = source_distill_batch_timed(run, 2, "2026-12-11T03:07:00+00:00", 1200);
        assert_eq!(out["distilled"], serde_json::json!(2), "每轮上限 2: {out}");
        assert_eq!(out["budget_used"], serde_json::json!(200), "用量读数为本轮后: {out}");
        assert_eq!(out["continued"], serde_json::json!(true), "预算 1000 只用 200 → 续排: {out}");
        assert!(out["note"].as_str().unwrap().ends_with("已自动续排下一轮"), "{}", out["note"]);
        assert_eq!(trate_queued_distill_jobs(&conn), 1, "恰排一轮");
        let (label, argv): (String, String) = conn.query_row(
            "SELECT label, argv FROM jobs WHERE status='queued'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(label, "源记忆提炼（续排）");
        assert_eq!(argv, "[\"source_distill\"]", "argv 占位形态与日链入队一致");
    }

    /// 续排防死循环：本轮零 token 消耗（用量未变）→ 不续排，哪怕因上限收尾且预算有余。
    #[test]
    fn trate_distill_no_continuation_without_token_use() {
        let (_g, conn, dir) = fixture("tratenocont");
        std::fs::write(dir.join("config.json"), r#"{"distill_daily_tokens": 1000}"#).unwrap();
        for f in ["k1.md", "k2.md", "k3.md"] {
            conn.execute("INSERT INTO chunks(file,section,type,date,text) VALUES(?1,'s','note','2026-10-11','正文')",
                rusqlite::params![f]).unwrap();
        }
        let out = source_distill_batch_timed(|_f| serde_json::json!({"kept": 0}), 2,
            "2026-12-11T03:07:00+00:00", 1200);
        assert_eq!(out["continued"], serde_json::json!(false), "零消耗轮不得续排: {out}");
        assert_eq!(out["note"], serde_json::json!("每轮限 2 文件；未完下轮续拉"), "note 不变");
        assert_eq!(trate_queued_distill_jobs(&conn), 0);
    }

    /// 预算刚好用完收尾 → 不续排（再排只会空转一轮「每日提炼预算已到」）。
    #[test]
    fn trate_distill_no_continuation_when_budget_spent() {
        let (_g, conn, dir) = fixture("tratespent");
        std::fs::write(dir.join("config.json"), r#"{"distill_daily_tokens": 300}"#).unwrap();
        for f in ["k1.md", "k2.md", "k3.md"] {
            conn.execute("INSERT INTO chunks(file,section,type,date,text) VALUES(?1,'s','note','2026-10-11','正文')",
                rusqlite::params![f]).unwrap();
        }
        let run = |_f: &str| {
            conn.execute("INSERT INTO llm_usage(ts,tokens_in,tokens_out,source,purpose) VALUES(?1,60,40,'rust:test','source_distill')",
                rusqlite::params![now_utc()]).unwrap();
            serde_json::json!({"kept": 0})
        };
        let out = source_distill_batch_timed(run, 3, "2026-12-11T03:07:00+00:00", 1200);
        assert_eq!(out["budget_used"], serde_json::json!(300));
        assert_eq!(out["continued"], serde_json::json!(false), "预算用尽不续排: {out}");
        assert_eq!(trate_queued_distill_jobs(&conn), 0);
    }

    /// 模型故障中止（llm_unavailable）→ 不续排：有 token 消耗也不排，下轮由既有时机重试。
    #[test]
    fn trate_distill_no_continuation_when_llm_unavailable() {
        let (_g, conn, dir) = fixture("tratellm");
        std::fs::write(dir.join("config.json"), r#"{"distill_daily_tokens": 1000}"#).unwrap();
        for f in ["k1.md", "k2.md", "k3.md"] {
            conn.execute("INSERT INTO chunks(file,section,type,date,text) VALUES(?1,'s','note','2026-10-11','正文')",
                rusqlite::params![f]).unwrap();
        }
        let run = |_f: &str| {
            conn.execute("INSERT INTO llm_usage(ts,tokens_in,tokens_out,source,purpose) VALUES(?1,60,40,'rust:test','source_distill')",
                rusqlite::params![now_utc()]).unwrap();
            serde_json::json!({"kept": 0, "gate_kept": 0, "llm_failed": true, "llm_sent": true})
        };
        let out = source_distill_batch_timed(run, 5, "2026-12-11T03:07:00+00:00", 1200);
        assert_eq!(out["llm_unavailable"], serde_json::json!(true), "{out}");
        assert_eq!(out["continued"], serde_json::json!(false), "模型故障不续排: {out}");
        assert_eq!(trate_queued_distill_jobs(&conn), 0);
    }

    /// 续排尊重取消：本轮任务已被取消（取消接口把运行中任务标 killed，线程照跑到收尾）→
    /// 有 token 消耗、预算有余也不续排。更早的遗留 running 行不干扰（判的是 id 最大者）。
    #[test]
    fn trate_distill_no_continuation_when_round_cancelled() {
        let (_g, conn, dir) = fixture("tratecancel");
        std::fs::write(dir.join("config.json"), r#"{"distill_daily_tokens": 1000}"#).unwrap();
        trate_insert_job(&conn, "running");
        trate_insert_job(&conn, "killed");
        for f in ["k1.md", "k2.md", "k3.md"] {
            conn.execute("INSERT INTO chunks(file,section,type,date,text) VALUES(?1,'s','note','2026-10-11','正文')",
                rusqlite::params![f]).unwrap();
        }
        let run = |_f: &str| {
            conn.execute("INSERT INTO llm_usage(ts,tokens_in,tokens_out,source,purpose) VALUES(?1,60,40,'rust:test','source_distill')",
                rusqlite::params![now_utc()]).unwrap();
            serde_json::json!({"kept": 0})
        };
        let out = source_distill_batch_timed(run, 2, "2026-12-11T03:07:00+00:00", 1200);
        assert_eq!(out["distilled"], serde_json::json!(2), "{out}");
        assert_eq!(out["continued"], serde_json::json!(false), "被取消的轮不得续排: {out}");
        assert_eq!(trate_queued_distill_jobs(&conn), 0);
    }

    /// 对照：本轮任务仍是 running → 取消检查不误伤，照常续排。
    #[test]
    fn trate_distill_continues_when_round_still_running() {
        let (_g, conn, dir) = fixture("traterunning");
        std::fs::write(dir.join("config.json"), r#"{"distill_daily_tokens": 1000}"#).unwrap();
        trate_insert_job(&conn, "killed");     // 昨天被取消的旧任务
        trate_insert_job(&conn, "running");    // = 本轮任务
        for f in ["k1.md", "k2.md", "k3.md"] {
            conn.execute("INSERT INTO chunks(file,section,type,date,text) VALUES(?1,'s','note','2026-10-11','正文')",
                rusqlite::params![f]).unwrap();
        }
        let run = |_f: &str| {
            conn.execute("INSERT INTO llm_usage(ts,tokens_in,tokens_out,source,purpose) VALUES(?1,60,40,'rust:test','source_distill')",
                rusqlite::params![now_utc()]).unwrap();
            serde_json::json!({"kept": 0})
        };
        let out = source_distill_batch_timed(run, 2, "2026-12-11T03:07:00+00:00", 1200);
        assert_eq!(out["continued"], serde_json::json!(true), "本轮在跑 → 照常续排: {out}");
        assert_eq!(trate_queued_distill_jobs(&conn), 1);
    }

    /// 选源排序：非会话文件优先——会话文件字母序靠前也不插队（占四成积压、单价最贵），
    /// 文档先清；文档清完（已有提炼记忆）后才轮到会话。
    #[test]
    fn trate_distill_sessions_after_documents() {
        let (_g, conn, dir) = fixture("tratesess");
        conn.execute("INSERT INTO chunks(file,section,type,date,text) VALUES('a-session-x.md','s','session','2026-10-11','会话正文')", []).unwrap();
        conn.execute("INSERT INTO chunks(file,section,type,date,text) VALUES('z-doc.md','s','note','2026-10-11','文档正文')", []).unwrap();
        let called = std::cell::RefCell::new(vec![]);
        let run = |f: &str| { called.borrow_mut().push(f.to_string()); serde_json::json!({"kept": 0}) };
        let r1 = source_distill_batch_timed(run, 1, "2026-12-11T03:07:00+00:00", 1200);
        assert_eq!(*called.borrow(), vec!["z-doc.md".to_string()], "文档先于会话: {r1}");
        // 文档已有提炼记忆（生产=source_distill_core 写入 truth）→ 下轮轮到会话
        Connection::open(dir.join("memory.db")).unwrap().execute(
            "INSERT INTO memories(id,title,content,source_ref,status,space_id) VALUES('m1','t','c','lib-distill:z-doc.md','active','default')",
            []).unwrap();
        called.borrow_mut().clear();
        let r2 = source_distill_batch_timed(run, 1, "2026-12-11T03:07:00+00:00", 1200);
        assert_eq!(*called.borrow(), vec!["a-session-x.md".to_string()], "文档清完后轮到会话: {r2}");
    }

    /// 选源排除：导入的成品记忆（文件名含 -nmem- 且非会话）不参与
    /// 提炼——字母序排在最前也不入选、零模型调用；导入会话不在排除之列，照旧殿后参与。
    #[test]
    fn trate_distill_skips_nmem_finished_notes_but_keeps_nmem_sessions() {
        let (_g, conn, _dir) = fixture("tratenmem");
        let ins = |f: &str, t: &str| conn.execute(
            "INSERT INTO chunks(file,section,type,date,text) VALUES(?1,'s',?2,'2026-10-11','正文')",
            rusqlite::params![f, t]).unwrap();
        ins("a-nmem-rule-1.md", "rule");
        ins("b-nmem-fact-2.md", "fact");
        ins("m-nmem-session-x.md", "session");
        ins("z-doc.md", "note");
        let called = std::cell::RefCell::new(vec![]);
        let run = |f: &str| { called.borrow_mut().push(f.to_string()); serde_json::json!({"kept": 0}) };
        let r1 = source_distill_batch_timed(run, 2, "2026-12-11T03:07:00+00:00", 1200);
        assert_eq!(*called.borrow(), vec!["z-doc.md".to_string(), "m-nmem-session-x.md".to_string()],
            "成品记忆不入选；文档在前、nmem 会话殿后: {r1}");
        // 只剩 nmem 成品记忆 → 无待提炼源（零模型调用）
        conn.execute("DELETE FROM chunks WHERE file IN ('z-doc.md','m-nmem-session-x.md')", []).unwrap();
        called.borrow_mut().clear();
        let r2 = source_distill_batch_timed(run, 5, "2026-12-11T03:07:00+00:00", 1200);
        assert_eq!(r2["note"], serde_json::json!("无待提炼源"), "{r2}");
        assert!(called.borrow().is_empty(), "nmem 成品记忆不得触发模型调用");
    }

    /// gate_kept>0 而记忆写入失败（memory.db 表被撤）→ warn 留痕（scope=distill）、
    /// 不落账、不计零产出（写库失败不是文件的错，下轮重试）。
    #[test]
    fn t2_ledger_insert_failure_warns_and_not_recorded() {
        let (_g, conn, dir) = fixture("t2warn");
        conn.execute("INSERT INTO chunks(file,section,type,date,text) VALUES('a_db.md','s','note','2026-10-11','正文：熔断策略结论')", []).unwrap();
        // 撤掉 memory.db 的 memories 表 → INSERT 必失败（判重 SELECT 亦失败但 unwrap_or(0) 容忍）
        Connection::open(dir.join("memory.db")).unwrap()
            .execute_batch("DROP TABLE IF EXISTS memories;").unwrap();
        let called = std::cell::RefCell::new(vec![]);
        let out = source_distill_batch_inner(|f| {
            called.borrow_mut().push(f.to_string());
            distill_run_file_with(f, |_, _| Some(serde_json::json!([
                {"title": "熔断规则", "content": "连续失败三次触发熔断", "value": "high"}])))
        }, 1);
        assert_eq!(*called.borrow(), vec!["a_db.md".to_string()], "{out}");
        assert_eq!(out["results"][0]["gate_kept"], serde_json::json!(1), "门控放行 1 条: {out}");
        assert_eq!(out["results"][0]["kept"], serde_json::json!(0), "写库失败 kept=0: {out}");
        assert_eq!(ledger_rows(&conn, "a_db.md"), 0, "写库失败不得落账");
        assert_eq!(out["ledger"]["empty"], serde_json::json!(0), "写库失败不计零产出: {out}");
        // warn 留痕（log_event 异步落盘，flush 后读 $ST_HOME/logs/kernel.log）
        crate::log::log_flush_wait(2000);
        let log = std::fs::read_to_string(dir.join("logs").join("kernel.log")).unwrap_or_default();
        assert!(log.lines().any(|l| l.contains("\"level\":\"warn\"") && l.contains("\"scope\":\"distill\"")
                && l.contains("记忆写入失败") && l.contains("a_db.md")),
            "kernel.log 应有 distill warn 行: {log}");
    }

    /// T2 补（端到端验证 发现）：单候选 `[{"title":…}]` 须归一成数组——
    /// extract_llm_json 对象优先，会切出内层单个对象，而 distill_gate 只认数组 → 此前按
    /// 0 候选丢弃（成果丢失；账本后会落成「零产出」永久跳过）。裸对象与包装对象同归一；
    /// 非候选形状原样返回。
    #[test]
    fn t2_single_candidate_response_is_normalized_not_dropped() {
        let one = serde_json::json!([{"title": "单候选", "content": "只有一条也要留下", "value": "high"}]);
        assert_eq!(distill_candidates_array(one.clone()), one, "数组原样");
        // 前提：提取器对象优先，单元素数组文本被切成内层对象
        let extracted = extract_llm_json(&one.to_string()).expect("可解析");
        assert!(extracted.is_object(), "前提不成立则本测试失去意义: {extracted}");
        let (_g, conn, dir) = fixture("t2single");
        conn.execute("INSERT INTO chunks(file,section,type,date,text) VALUES('a_one.md','s','note','2026-10-11','正文：单候选提炼结论')", []).unwrap();
        let out = distill_run_file_with("a_one.md", |_, _| extract_llm_json(&one.to_string()));
        assert_eq!(out["gate_kept"], serde_json::json!(1), "单候选须过门控: {out}");
        assert_eq!(out["kept"], serde_json::json!(1), "单候选须落 1 条记忆（旧实现 kept=0）: {out}");
        let n: i64 = Connection::open(dir.join("memory.db")).unwrap().query_row(
            "SELECT COUNT(*) FROM memories WHERE source_ref='lib-distill:a_one.md' AND status='active'",
            [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
        // 批链视角：kept>0 → 有记忆即不再入选、不落账本（否则会被永久跳过）
        let out2 = source_distill_batch_inner(
            |f| distill_run_file_with(f, |_, _| extract_llm_json(&one.to_string())), 1);
        assert_eq!(out2["distilled"], serde_json::json!(0), "已有记忆的文件不再入选: {out2}");
        assert_eq!(ledger_rows(&conn, "a_one.md"), 0);
        // 裸对象 / 包装对象归一；非候选形状原样
        let bare = serde_json::json!({"title": "裸对象", "content": "模型没按数组输出", "value": "medium"});
        assert!(distill_candidates_array(bare.clone()).is_array());
        let wrapped = serde_json::json!({"memories": [{"title": "a", "content": "b", "value": "high"}]});
        assert_eq!(distill_candidates_array(wrapped)[0]["title"], serde_json::json!("a"));
        let other = serde_json::json!({"error": "boom"});
        assert_eq!(distill_candidates_array(other.clone()), other, "非候选形状原样返回");
    }

    #[test]
    fn t51_distill_offloads_bulky_tool_log_in_prompt_and_keeps_chunk_verbatim() {
        let (_g, conn, _dir) = fixture("t51distill");
        let mut lines = vec!["Compiling shutong-kernel v0.6.238".to_string()];
        for i in 1..=35 {
            if i == 25 {
                lines.push("error[E0308]: mismatched types in agent.rs".to_string());
            } else {
                lines.push(format!("   info line {i}: building crate_{i:02} with extra verbose padding to exceed 1500 chars"));
            }
        }
        lines.push("exit code: 101".to_string());
        let bulky = lines.join("\n");
        assert!(bulky.chars().count() > 1500);
        conn.execute(
            "INSERT INTO chunks(file,section,type,date,text) VALUES('t51_log.md','s','session','2026-12-28',?)",
            [&bulky],
        ).unwrap();

        let captured = std::sync::Mutex::new(String::new());
        let _ = distill_run_file_with("t51_log.md", |_, user| {
            *captured.lock().unwrap() = user.to_string();
            Some(serde_json::json!([]))
        });
        let prompt = captured.into_inner().unwrap();
        assert!(prompt.contains("[Tool output offloaded:"), "prompt should keep offload footer within 700 chars: {prompt}");
        assert!(prompt.contains("error[E0308]"), "late diagnostic line should surface in 700-char slice: {prompt}");
        assert!(prompt.contains("exit code: 101"), "exit code diagnostic should surface in 700-char slice: {prompt}");

        let stored: String = conn.query_row("SELECT text FROM chunks WHERE file='t51_log.md'", [], |r| r.get(0)).unwrap();
        assert_eq!(stored, bulky, "verbatim chunk in kernel.db must remain untouched");
    }

    /// 调度路径预算门真闸——旧调用 automatic_budget_block（查
    /// automation_definitions）对 agent 任务恒放行；现与手动 run 共用 task_budget_block，
    /// 1h 窗口实耗（llm_usage×agent_runs 归因）≥ budget_1h_tokens 即不触发。
    #[test]
    fn t13_scheduler_budget_gate_blocks_over_budget_task() {
        let (_g, conn, _dir) = fixture("schedb");
        let now = chrono::Utc::now();
        let past = (now - chrono::Duration::minutes(10)).to_rfc3339();
        // 用量归因：本任务 1h 内 100 tokens（arun_sb1 done）
        conn.execute("INSERT INTO llm_usage(ts,tokens_in,tokens_out,source,purpose,run_id,channel) VALUES(?,60,40,'m','p','arun_sb1','automatic')",
            rusqlite::params![now_utc()]).unwrap();
        conn.execute("INSERT INTO agent_runs(id,task_id,plan_id,plan_version,status,phase,tokens,steps,tool_calls_json,stop_reason,started_at,finished_at,origin)
            VALUES('arun_sb1','task_sb','plan_x',1,'done','execute',100,1,'[]','','','','manual')", []).unwrap();
        mk_task_budget(&conn, "task_sb", "active", "[\"search\"]", 50);
        conn.execute(
            "INSERT INTO agent_plans(id,task_id,version,schedule,context_recipe_json,authority_snapshot,status,next_run_at,created_at)
             VALUES('plan_sb','task_sb',1,'every:60m','[\"search\"]','{}','ready',?,?)",
            rusqlite::params![past, now_utc()]).unwrap();
        // 超预算：门拦截（qconn 传入触发 task_budget_block）
        let spawned = agent_scheduler_tick_on(&conn, Some(&conn), now);
        assert!(spawned.is_empty(), "超预算任务不得被调度触发: {spawned:?}");
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM agent_runs WHERE task_id='task_sb' AND id!='arun_sb1'", [],
            |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "不得落新 run 行");
        // 预算拦 ≠ 丢窗口——next_run_at 顺延 30min（不是下周的 every:60m 下一格），
        // 窗口释放后自动补跑；未到顺延点不重查，到点重查仍拦则再顺延
        let retr: String = conn.query_row("SELECT next_run_at FROM agent_plans WHERE id='plan_sb'", [], |r| r.get(0)).unwrap();
        assert_eq!(retr, (now + chrono::Duration::minutes(30)).to_rfc3339(), "顺延 30min: {retr}");
        let s29 = agent_scheduler_tick_on(&conn, Some(&conn), now + chrono::Duration::minutes(29));
        assert!(s29.is_empty(), "未到顺延点不重查");
        let s31 = agent_scheduler_tick_on(&conn, Some(&conn), now + chrono::Duration::minutes(31));
        assert!(s31.is_empty(), "到点重查仍超预算（用量仍在 1h 窗内）→ 再顺延不触发");
        let retr2: String = conn.query_row("SELECT next_run_at FROM agent_plans WHERE id='plan_sb'", [], |r| r.get(0)).unwrap();
        assert_eq!(retr2, (now + chrono::Duration::minutes(61)).to_rfc3339(), "再顺延 30min: {retr2}");
        // 门函数直测：返回原因+用量+预算三元组
        let gate = task_budget_block(&conn, "task_sb");
        let (reason, used, budget) = gate.expect("超预算须拦");
        assert_eq!(reason, "budget_1h_exceeded");
        assert_eq!((used, budget), (100, 50));
        // 对照：未超预算任务正常触发
        mk_task_budget(&conn, "task_sb2", "active", "[\"search\"]", 0);
        conn.execute(
            "INSERT INTO agent_plans(id,task_id,version,schedule,context_recipe_json,authority_snapshot,status,next_run_at,created_at)
             VALUES('plan_sb2','task_sb2',1,'every:60m','[\"search\"]','{}','ready',?,?)",
            rusqlite::params![past, now_utc()]).unwrap();
        let spawned2 = agent_scheduler_tick_on(&conn, Some(&conn), now);
        assert_eq!(spawned2.len(), 1, "无预算任务正常触发: {spawned2:?}");
    }

    /// 评审补测：1h 窗口按 RFC3339 字典序生效——2 小时前的用量行不得
    /// 计入（旧 cutoff 用 datetime('now','-1 hour') 空格格式，'T'>' ' 同日恒命中，
    /// 窗口退化为 UTC 当日全天，预算顺延补跑失效）；30 分钟前的行照常计入。
    #[test]
    fn t13_task_budget_window_excludes_two_hour_old_rows() {
        let (_g, conn, _dir) = fixture("win2h");
        let fmt = |t: chrono::DateTime<chrono::Utc>| t.format("%Y-%m-%dT%H:%M:%S+00:00").to_string();
        conn.execute("INSERT INTO llm_usage(ts,tokens_in,tokens_out,source,purpose,run_id,channel) VALUES(?,600,400,'m','p','arun_w1','automatic')",
            rusqlite::params![fmt(chrono::Utc::now() - chrono::Duration::hours(2))]).unwrap();
        conn.execute("INSERT INTO agent_runs(id,task_id,plan_id,plan_version,status,phase,tokens,steps,tool_calls_json,stop_reason,started_at,finished_at,origin)
            VALUES('arun_w1','task_w1','plan_x',1,'done','execute',1000,1,'[]','','','','manual')", []).unwrap();
        mk_task_budget(&conn, "task_w1", "active", "[\"search\"]", 50);
        assert!(task_budget_block(&conn, "task_w1").is_none(),
            "2h 前的行不计入 1h 窗口（b24=0 不查 24h；旧口径同日恒命中）");
        // 对照：30 分钟前的 100 tokens 计入 1h 窗口 → 拦截且读数准确
        conn.execute("INSERT INTO llm_usage(ts,tokens_in,tokens_out,source,purpose,run_id,channel) VALUES(?,60,40,'m','p','arun_w2','automatic')",
            rusqlite::params![fmt(chrono::Utc::now() - chrono::Duration::minutes(30))]).unwrap();
        conn.execute("INSERT INTO agent_runs(id,task_id,plan_id,plan_version,status,phase,tokens,steps,tool_calls_json,stop_reason,started_at,finished_at,origin)
            VALUES('arun_w2','task_w2','plan_x',1,'done','execute',100,1,'[]','','','','manual')", []).unwrap();
        mk_task_budget(&conn, "task_w2", "active", "[\"search\"]", 50);
        let gate = task_budget_block(&conn, "task_w2").expect("30 分钟前 100 tokens ≥ 50 须拦");
        assert_eq!(gate, ("budget_1h_exceeded", 100, 50), "窗口内行照常计入: {gate:?}");
    }

    /// 任务编辑 API——预算/步数 PATCH 生效、archived 只读、非法状态迁移拒绝
    #[tokio::test]
    async fn t139_task_update_patches_budgets_and_guards_transitions() {
        let (_g, conn, _dir) = fixture("patch");
        mk_task(&conn, "task_p", "active", "[\"search\"]");
        let r = agent_task_update_api(axum::extract::Path("task_p".into()),
            Json(serde_json::json!({"budget_1h_tokens": 5000, "budget_24h_tokens": 50000, "max_steps": 8}))).await;
        assert_eq!(r.status(), axum::http::StatusCode::OK);
        let (b1, b24, ms): (i64, i64, i64) = conn.query_row(
            "SELECT budget_1h_tokens, budget_24h_tokens, max_steps FROM agent_tasks WHERE id='task_p'",
            [], |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?))).unwrap();
        assert_eq!((b1, b24, ms), (5000, 50000, 8));
        // 非法值拒绝
        let r = agent_task_update_api(axum::extract::Path("task_p".into()),
            Json(serde_json::json!({"budget_1h_tokens": -1}))).await;
        assert_eq!(r.status(), axum::http::StatusCode::BAD_REQUEST);
        // active→paused→active 合法；draft→active 拒绝（激活必须走 activate 链）
        let r = agent_task_update_api(axum::extract::Path("task_p".into()),
            Json(serde_json::json!({"status": "paused"}))).await;
        assert_eq!(r.status(), axum::http::StatusCode::OK);
        let r = agent_task_update_api(axum::extract::Path("task_p".into()),
            Json(serde_json::json!({"status": "active"}))).await;
        assert_eq!(r.status(), axum::http::StatusCode::OK);
        mk_task(&conn, "task_d2", "draft", "[\"search\"]");
        let r = agent_task_update_api(axum::extract::Path("task_d2".into()),
            Json(serde_json::json!({"status": "active"}))).await;
        assert_eq!(r.status(), axum::http::StatusCode::CONFLICT, "draft 激活须走 activate（计划门）");
        // archived 只读 + 幽灵任务 404 + 空更新 400
        mk_task(&conn, "task_arc", "archived", "[\"search\"]");
        let r = agent_task_update_api(axum::extract::Path("task_arc".into()),
            Json(serde_json::json!({"budget_24h_tokens": 1}))).await;
        assert_eq!(r.status(), axum::http::StatusCode::CONFLICT);
        let r = agent_task_update_api(axum::extract::Path("task_ghost9".into()),
            Json(serde_json::json!({"budget_24h_tokens": 1}))).await;
        assert_eq!(r.status(), axum::http::StatusCode::NOT_FOUND);
        let r = agent_task_update_api(axum::extract::Path("task_p".into()), Json(serde_json::json!({}))).await;
        assert_eq!(r.status(), axum::http::StatusCode::BAD_REQUEST);
    }

    /// agent 单 run 有效上限纯函数——双预算取较小正值；全零回落 env 缺省闸
    #[test]
    fn t138_agent_run_cap_takes_min_positive_budget_or_default() {
        assert_eq!(agent_run_cap(100, 0), 100);
        assert_eq!(agent_run_cap(0, 80), 80);
        assert_eq!(agent_run_cap(300, 200), 200, "双预算取较小正值");
        std::env::set_var("ST_AGENT_RUN_TOKENS", "500");
        assert_eq!(agent_run_cap(0, 0), 500, "全零回落 env 缺省闸");
        std::env::remove_var("ST_AGENT_RUN_TOKENS");
    }

    /// L-中6：authority_snapshot 从占位变实件——建计划时快照任务真实授权
    ///（goal/tools/双预算/步数）；不存在的任务拒绝建计划（旧实现产孤儿计划）。
    #[tokio::test]
    async fn t13_plan_create_snapshots_authority_and_rejects_missing_task() {
        let (_g, conn, _dir) = fixture("plansnap");
        mk_task(&conn, "task_ps", "active", "[\"search\",\"remember\"]");
        conn.execute("UPDATE agent_tasks SET budget_1h_tokens=1000, budget_24h_tokens=20000, max_steps=8, goal='周报目标' WHERE id='task_ps'", []).unwrap();
        let r = agent_plan_create_api(axum::extract::Path("task_ps".into()),
            Json(serde_json::json!({"context_recipe": ["search:本周入库", "graph:周报"], "schedule": "weekly@Fri@09:00"}))).await;
        assert_eq!(r.status(), axum::http::StatusCode::OK, "建计划成功");
        let auth: serde_json::Value = conn.query_row(
            "SELECT authority_snapshot FROM agent_plans WHERE task_id='task_ps' ORDER BY version DESC LIMIT 1",
            [], |row| row.get::<_, String>(0)).map(|s| serde_json::from_str(&s).unwrap()).unwrap();
        assert_eq!(auth["goal"], serde_json::json!("周报目标"), "快照冻结建计划时的 goal: {auth}");
        assert_eq!(auth["tools"], serde_json::json!(["search", "remember"]));
        assert_eq!(auth["budget_1h_tokens"], serde_json::json!(1000));
        assert_eq!(auth["budget_24h_tokens"], serde_json::json!(20000));
        assert_eq!(auth["max_steps"], serde_json::json!(8));
        assert!(auth["frozen_at"].as_str().is_some(), "须带冻结时间戳");
        let next: String = conn.query_row(
            "SELECT next_run_at FROM agent_plans WHERE task_id='task_ps'", [], |row| row.get(0)).unwrap();
        // The coming Friday 09:00 at +08:00, whichever year it falls in. The year is not part
        // of the expectation: a pinned "2026-" prefix made this test fail on every run after
        // the last Friday of 2026.
        use chrono::Datelike;
        let next_dt = chrono::DateTime::<chrono::FixedOffset>::parse_from_rfc3339(&next)
            .unwrap_or_else(|e| panic!("next_run_at 须为 RFC3339: {next} ({e})"));
        assert_eq!(next_dt.weekday(), chrono::Weekday::Fri, "weekly 语法落库并推算下次: {next}");
        assert_eq!(next_dt.time(), chrono::NaiveTime::from_hms_opt(9, 0, 0).unwrap(),
            "weekly 语法落库并推算下次: {next}");
        assert_eq!(next_dt.offset().local_minus_utc(), 8 * 3600, "weekly 语法落库并推算下次: {next}");
        let now = chrono::Utc::now();
        assert!(next_dt > now && next_dt <= now + chrono::Duration::days(7) + chrono::Duration::seconds(5),
            "下次运行须落在将来一周内: {next}");
        // 不存在的任务 → 404，不产孤儿计划
        let r = agent_plan_create_api(axum::extract::Path("task_ghost".into()),
            Json(serde_json::json!({"context_recipe": ["x"], "schedule": ""}))).await;
        assert_eq!(r.status(), axum::http::StatusCode::NOT_FOUND, "幽灵任务拒建计划");
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM agent_plans WHERE task_id='task_ghost'", [], |row| row.get(0)).unwrap();
        assert_eq!(n, 0, "不得落孤儿计划行");
    }

    /// G-4（，回归）：agent 任务→计划生命周期死锁——建任务硬编码落
    /// draft、建计划校验却排除 draft、activate 又要求已有 ready 计划：draft 任务两端口
    /// 互锁，首个计划永不可建。 L-中6 加校验的注释意图是「任务存在性校验（防
    /// 孤儿计划）」+授权实件快照，无「draft 禁建计划」表述（git 核证 /141/145）。
    /// 修复：校验放宽含 draft，闭环 draft→建计划→activate(转 active) 成立；
    /// 幽灵任务防孤儿语义不放宽（仍 404）。
    #[tokio::test]
    async fn t13_plan_create_allows_draft_task_lifecycle_loop() {
        let (_g, conn, _dir) = fixture("plandraft");
        // ① 建任务：契约即落 draft（t13_task_create_contract 已锚），此处取真实 id 走全链
        let r = agent_task_create_api(Json(serde_json::json!(
            {"title": "G4死锁回归", "goal": "draft→建计划→activate 闭环", "tools": ["search", "files"]}))).await;
        assert_eq!(r.status(), axum::http::StatusCode::OK);
        let b = body_json(r).await;
        assert_eq!(b["status"], serde_json::json!("draft"), "{b}");
        let task_id = b["id"].as_str().unwrap().to_string();
        // ② draft 任务直接建首个计划（死锁点：修复前 404「任务不存在，无法建计划」）
        let r = agent_plan_create_api(axum::extract::Path(task_id.clone()),
            Json(serde_json::json!({"context_recipe": ["search:入口"], "schedule": ""}))).await;
        assert_eq!(r.status(), axum::http::StatusCode::OK, "draft 任务可建首个计划（死锁解开）");
        let (pst, auth_json): (String, String) = conn.query_row(
            "SELECT status, authority_snapshot FROM agent_plans WHERE task_id=?", [&task_id],
            |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
        assert_eq!(pst, "ready", "计划建即 ready");
        let auth: serde_json::Value = serde_json::from_str(&auth_json).unwrap();
        assert_eq!(auth["goal"], serde_json::json!("draft→建计划→activate 闭环"),
            "授权快照取自 draft 任务真实字段: {auth}");
        assert_eq!(auth["tools"], serde_json::json!(["search", "files"]));
        // ③ 有 ready 计划后 activate 放行，draft→active 迁移落库（闭环成立）
        let r = agent_task_activate_api(axum::extract::Path(task_id.clone())).await;
        assert_eq!(r.status(), axum::http::StatusCode::OK, "激活全链闭环");
        let st: String = conn.query_row("SELECT status FROM agent_tasks WHERE id=?", [&task_id],
            |row| row.get(0)).unwrap();
        assert_eq!(st, "active", "draft→active 迁移落库");
        // ④ 防孤儿语义不放宽：幽灵 task_id 仍 404 不落计划行
        let r = agent_plan_create_api(axum::extract::Path("task_never_g4".into()),
            Json(serde_json::json!({"context_recipe": ["x"], "schedule": ""}))).await;
        assert_eq!(r.status(), axum::http::StatusCode::NOT_FOUND, "幽灵任务拒建计划（防孤儿保留）");
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM agent_plans WHERE task_id='task_never_g4'", [], |row| row.get(0)).unwrap();
        assert_eq!(n, 0, "不得落孤儿计划行");
    }

    /// plans 建单校验次序——
    /// 任务存在性校验须先于 schedule 格式校验。红方：幽灵任务+非法 schedule
    /// 原返回 400（格式校验先行），按「先证明资源在，再验参数形」应 404。
    /// 对照锚：合法任务+非法 schedule 仍 400（格式校验不丢）；幽灵+合法 schedule
    /// 仍 404（防孤儿语义不放宽）；失败臂一律零计划行落库。
    #[tokio::test]
    async fn t13_plan_create_checks_task_existence_before_schedule_format() {
        let (_g, conn, _dir) = fixture("planorder");
        mk_task(&conn, "task_ord", "active", "[\"search\"]");
        // 红方：幽灵任务 + 非法 schedule（daily@25:00 小时越界）→ 应 404
        let r = agent_plan_create_api(axum::extract::Path("task_ghost_ord".into()),
            Json(serde_json::json!({"context_recipe": ["x"], "schedule": "daily@25:00"}))).await;
        assert_eq!(r.status(), axum::http::StatusCode::NOT_FOUND,
            "存在性校验须先于格式校验：幽灵任务+非法 schedule 应 404（修复前 400）");
        // 锚1：合法任务 + 非法 schedule → 仍 400，错误体为格式错误
        let r = agent_plan_create_api(axum::extract::Path("task_ord".into()),
            Json(serde_json::json!({"context_recipe": ["x"], "schedule": "daily@25:00"}))).await;
        assert_eq!(r.status(), axum::http::StatusCode::BAD_REQUEST, "合法任务+非法 schedule 仍 400");
        let b = body_json(r).await;
        assert_eq!(b["error"], serde_json::json!("daily time is out of range"),
            "格式校验错误体保留: {b}");
        // 锚2：幽灵任务 + 合法 schedule → 仍 404（防孤儿语义保留）
        let r = agent_plan_create_api(axum::extract::Path("task_ghost_ord".into()),
            Json(serde_json::json!({"context_recipe": ["x"], "schedule": "every:30m"}))).await;
        assert_eq!(r.status(), axum::http::StatusCode::NOT_FOUND, "幽灵任务+合法 schedule 仍 404");
        // 落库面：三臂均不得留计划行
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM agent_plans", [], |row| row.get(0)).unwrap();
        assert_eq!(n, 0, "任何失败臂不得落计划行");
    }
}

// ═══ T155：distill 排除 lib——Library 文档（chunks.type='lib'）是手写知识库
// 正文（成品），不是待提炼原料；未提炼挑选 SQL 排除 lib。夹具照 t13 模式（ST_HOME_TEST_LOCK
// + 临时 ST_HOME：source_distill_batch_with 内部经 kernel_db/mem_db_raw 走环境）。
#[cfg(test)]
mod t155_distill_lib_tests {
    use super::*;

    /// t13 fixture 同款：钉 ST_HOME → kernel.db（chunks/llm_usage）+ memory.db（memories）
    fn fx() -> (std::sync::MutexGuard<'static, ()>, Connection) {
        let lock = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_t155_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        let conn = Connection::open(dir.join("kernel.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS chunks(
               id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT,
               text TEXT, vector BLOB, vector_i8 BLOB, origin TEXT NOT NULL DEFAULT 'python');
             CREATE TABLE IF NOT EXISTS llm_usage(
               ts TEXT, tokens_in INTEGER, tokens_out INTEGER, source TEXT, purpose TEXT,
               run_id TEXT DEFAULT '', channel TEXT DEFAULT 'interactive');").unwrap();
        Connection::open(dir.join("memory.db")).unwrap().execute_batch(
            "CREATE TABLE IF NOT EXISTS memories(
               id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL DEFAULT 0.5, labels TEXT DEFAULT '', source_ref TEXT DEFAULT '',
               created_at TEXT DEFAULT '', status TEXT DEFAULT 'active', owner TEXT DEFAULT 'shared',
               claim_status TEXT DEFAULT 'asserted', space_id TEXT NOT NULL DEFAULT 'default');").unwrap();
        (lock, conn)
    }

    /// 夹具 chunks 两文件（type='lib' 与 type=''），跑 source_distill_batch_with 假 LLM
    /// 仅非 lib 入 todo；lib 即使从未提炼也不进挑选集（成品不参与提炼）。
    #[test]
    fn t155_distill_excludes_lib_typed_files() {
        let (_g, conn) = fx();
        conn.execute(
            "INSERT INTO chunks(file,section,type,date,text) VALUES('lib-vol.md','s','lib','2026-10-11','知识库成品正文')",
            []).unwrap();
        conn.execute(
            "INSERT INTO chunks(file,section,type,date,text) VALUES('note-raw.md','s','','2026-10-11','普通语料原料')",
            []).unwrap();
        let called = std::cell::RefCell::new(vec![]);
        let out = source_distill_batch_with(|f| {
            called.borrow_mut().push(f.to_string());
            serde_json::json!({"kept": 1})
        });
        assert_eq!(*called.borrow(), vec!["note-raw.md".to_string()],
            "仅非 lib 文件入提炼 todo: {:?}", called.borrow());
        assert_eq!(out["distilled"], serde_json::json!(1), "lib 被排除后仅 1 文件执行: {out}");
        let mc = mem_db_raw().unwrap();
        let n: i64 = mc.query_row(
            "SELECT COUNT(*) FROM memories WHERE source_ref='lib-distill:lib-vol.md'",
            [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "lib 文档不得被提炼落记忆");
    }

    /// 对照锚：全 lib 库 → todo 恒空报「无待提炼源」（不是误报错误）
    #[test]
    fn t155_distill_all_lib_yields_no_pending() {
        let (_g, conn) = fx();
        conn.execute(
            "INSERT INTO chunks(file,section,type,date,text) VALUES('only-lib.md','s','lib','2026-10-11','正文')",
            []).unwrap();
        let called = std::cell::RefCell::new(0usize);
        let out = source_distill_batch_with(|_f| { *called.borrow_mut() += 1; serde_json::json!({"kept": 0}) });
        assert_eq!(*called.borrow(), 0, "全 lib 无可提炼源");
        assert_eq!(out["distilled"], serde_json::json!(0));
        assert_eq!(out["note"], serde_json::json!("无待提炼源"));
    }
}

// ═══ 审计修复：wiki_list 前缀断裂 + list_pending 身份域行形状 ═══
// 夹具照 t13/t155 模式（ST_HOME_TEST_LOCK 串行 + 临时 ST_HOME；wiki_list/list_pending*
// 经 data_file/kernel_db 随钉定解析到测试目录）。
#[cfg(test)]
mod r2_agent_fix_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    fn fx(tag: &str) -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_r2ag_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        let conn = Connection::open(dir.join("kernel.db")).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;").unwrap();
        (lock, dir)
    }

    /// 【P1 条4】topics 行 entity=裸 stem（📚 前缀移 display），entity 可直接回填 wiki_read
    #[test]
    fn r2_wiki_list_entity_roundtrips_wiki_read() {
        let (_g, dir) = fx("wiki");
        std::fs::create_dir_all(dir.join("wiki/topics")).unwrap();
        std::fs::write(dir.join("wiki/实体A.md"), "# 实体A").unwrap();
        std::fs::write(dir.join("wiki/topics/2026-复盘.md"), "# 复盘").unwrap();
        let rows = wiki_list();
        assert_eq!(rows.len(), 2, "根页+主题页: {rows:?}");
        let root = rows.iter().find(|r| r["entity"].as_str() == Some("实体A"))
            .expect("根页 entity 须为裸 stem");
        assert_eq!(root["display"].as_str().unwrap_or_default(), "实体A",
            "根页 display 同名（无前缀）: {root}");
        let topic = rows.iter().find(|r| r["entity"].as_str() == Some("2026-复盘"))
            .expect("主题页 entity 须为裸 stem（不得带 📚 前缀）");
        assert_eq!(topic["display"].as_str().unwrap_or_default(), "📚 2026-复盘",
            "📚 前缀移入 display 字段: {topic}");
        // 回填契约：清单每行 entity 直接喂 wiki_read 必命中（原前缀即断链点）
        for r in &rows {
            let e = r["entity"].as_str().unwrap();
            assert!(wiki_read(e).is_some(), "wiki_read({e}) 须直读命中（回填断裂修复锚）");
        }
    }

    /// 【P3 条5】身份域 pending 行补 created_at 列，与 root 路径行形状统一
    #[test]
    fn r2_list_pending_scoped_rows_carry_created_at() {
        let (_g, _dir) = fx("pend");
        {
            let conn = Connection::open(kernel_db()).unwrap();
            ensure_pending(&conn);
            conn.execute(
                "INSERT INTO pending(id,title,content,type,importance,confidence,source_ref,created_at,space_id) \
                 VALUES('p1','t1','c1','fact',0.5,0.9,'','2026-10-19T08:00:00+00:00','default')",
                []).unwrap();
            conn.execute(
                "INSERT INTO pending(id,title,content,type,importance,confidence,source_ref,created_at,space_id) \
                 VALUES('p2','t2','c2','fact',0.5,0.9,'','2026-10-20T09:00:00+00:00','other')",
                []).unwrap();
        }
        let scoped = list_pending_scoped(20, &["default".to_string()]);
        assert_eq!(scoped.len(), 1, "空间过滤不回归（other 空间排除）: {scoped:?}");
        assert_eq!(scoped[0]["id"], serde_json::json!("p1"));
        assert_eq!(scoped[0]["created_at"], serde_json::json!("2026-10-19T08:00:00+00:00"),
            "身份域行须带 created_at: {scoped:?}");
        // 形状统一锚：scoped 行与 root 路径 list_pending 行同键集
        let root_rows = list_pending(20);
        assert!(!root_rows.is_empty(), "root 路径须见两行（无空间过滤）");
        let keys = |v: &serde_json::Value| -> Vec<String> {
            let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
            k.sort();
            k
        };
        assert_eq!(keys(&scoped[0]), keys(&root_rows[0]), "两路径行形状一致（键集）");
        assert!(keys(&scoped[0]).contains(&"created_at".to_string()), "created_at 在键集内");
    }
}


// ═══ ：Embedder:load Result 化——检索面写入降级回归 ═══
// env 纪律：ST_HOME_TEST_LOCK 全程锁 + ST_HOME 钉临时目录 + Drop 守卫清场
// （R4Env 口径：保 ST_HOME 粘性防并行未钉窗口，见 Drop 注），坏 gguf=垃圾字节占位。
#[cfg(test)]
mod x2_load_result_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    struct X2Env {
        _g: std::sync::MutexGuard<'static, ()>,
        dir: std::path::PathBuf,
    }
    impl Drop for X2Env {
        fn drop(&mut self) {
            // R4Env 先例口径：只清临时目录，ST_HOME 保持钉定（粘性）——Drop 内摘
            // ST_HOME 会开「未钉窗口」，并行无锁测试经 log_event→data_root 撞
            // 守卫 panic（queue:queue_timeout_tests 观测表明）；下一夹具自会重钉
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
    fn x2_bad_gguf_env(tag: &str) -> X2Env {
        let g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_x2agt_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(dir.join("models")).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        std::fs::write(dir.join("models/Qwen3-Embedding-0.6B-Q4_K_M-imat.gguf"),
            b"x2 corrupt gguf placeholder: not a real model file").unwrap();
        X2Env { _g: g, dir }
    }

    /// source_distill_core：坏 gguf → 不 panic；真相源照落，检索面降级 NULL 向量
    /// （与无模型路径同口径：refresh_kernel 补嵌），原 Embedder:load panic 整链炸断
    #[test]
    fn x2_distill_core_bad_gguf_degrades_null_vector_no_panic() {
        let _env = x2_bad_gguf_env("distill");
        let mc = Connection::open_in_memory().unwrap();
        mc.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT,
             type TEXT, importance REAL, labels TEXT, source_ref TEXT, created_at TEXT,
             status TEXT, owner TEXT, claim_status TEXT, space_id TEXT)").unwrap();
        let kc = Connection::open_in_memory().unwrap();
        kc.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT,
             type TEXT, importance REAL, labels TEXT, status TEXT, vector BLOB,
             origin TEXT, space_id TEXT, rev INTEGER)").unwrap();
        let cands = serde_json::json!([
            {"title": "结论一", "content": "高价值提炼正文一", "value": "high"},
        ]);
        let r = source_distill_core(&mc, &kc, "x2doc.md", Some(cands));
        assert_eq!(r["kept"], serde_json::json!(1), "降级不弃写（真相源照落）: {r}");
        let truth: i64 = mc.query_row("SELECT COUNT(*) FROM memories WHERE status='active'",
            [], |x| x.get(0)).unwrap();
        assert_eq!(truth, 1, "真相源行在");
        let null_vec: i64 = kc.query_row("SELECT COUNT(*) FROM memories WHERE vector IS NULL",
            [], |x| x.get(0)).unwrap();
        assert_eq!(null_vec, 1, "坏 gguf 检索面向量须降级 NULL（refresh 补嵌口径）");
    }
}

// 写入时记录来源身份，兼容历史记录的 shared 默认值。
#[cfg(test)]
mod o_owner_wiring_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// b4 夹具同款：双库最小 schema（真相源 21 列含 owner 列）
    fn fx(tag: &str) -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_oownp_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        Connection::open(dir.join("kernel.db")).unwrap().execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL, labels TEXT, source_ref TEXT, status TEXT, vector BLOB,
               origin TEXT, space_id TEXT, rev INTEGER);
             CREATE TABLE outbox(event_id TEXT PRIMARY KEY, space_id TEXT, object_type TEXT,
               object_id TEXT, op TEXT, base_revision INTEGER, revision INTEGER,
               payload TEXT, created_at TEXT);").unwrap();
        Connection::open(dir.join("memory.db")).unwrap().execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL DEFAULT 0.5, labels TEXT DEFAULT '', source_ref TEXT DEFAULT '',
               created_at TEXT DEFAULT '', status TEXT DEFAULT 'active', owner TEXT DEFAULT 'shared',
               last_confirmed TEXT DEFAULT '', claim_status TEXT DEFAULT 'asserted',
               importance_cap REAL DEFAULT 1.0, relation TEXT DEFAULT '', is_latest INTEGER DEFAULT 1,
               valid_from TEXT DEFAULT '', valid_to TEXT DEFAULT '', cognitive_type TEXT DEFAULT '',
               follow_up_at TEXT DEFAULT '', supersedes TEXT DEFAULT '', event_date TEXT DEFAULT '',
               space_id TEXT DEFAULT 'default');").unwrap();
        (lock, dir)
    }

    fn truth_owner(dir: &std::path::PathBuf) -> String {
        Connection::open(dir.join("memory.db")).unwrap()
            .query_row("SELECT owner FROM memories LIMIT 1", [], |x| x.get(0)).unwrap()
    }

    /// 回归测试（红=真相源 INSERT 恒落 'shared'）：owner 参数写真相源 owner 列 +
    /// 响应回显实际生效值（author 覆盖语义的回显锚）
    #[test]
    fn o_persist_truth_owner_written_and_echoed() {
        let (_g, dir) = fx("write");
        let vec = vec![0.1f32, 0.2, 0.3];
        let r = remember_event_persist(&vec, "O票身份归因正文", "O票标题", "fact", 0.5, 1.0,
            "o.md#1", "", "alpha", "bot_demo");
        assert_eq!(r["ok"], serde_json::json!(true), "{r}");
        assert_eq!(r["owner"], serde_json::json!("bot_demo"), "响应回显实际生效 owner: {r}");
        assert_eq!(truth_owner(&dir), "bot_demo", "真相源 owner 列=入参（红=现状恒 'shared'）");
    }

    /// root/本机通道锚：owner="root" 落库（调用点分类：root/本机 → 'root'）
    #[test]
    fn o_persist_owner_root_channel() {
        let (_g, dir) = fx("rootc");
        let vec = vec![0.4f32, 0.4, 0.4];
        let r = remember_event_persist(&vec, "O票 root 通道正文", "O票 root 标题", "fact", 0.5, 1.0,
            "", "", "default", "root");
        assert_eq!(r["ok"], serde_json::json!(true), "{r}");
        assert_eq!(truth_owner(&dir), "root", "root/本机通道 owner='root'");
    }

    /// 空串防御锚：owner 空串回落 'shared'（漏传调用方语义与存量 DDL 缺省一致，
    /// 不落半截归属；既有 b4 族测试传缺省值行为兼容）
    #[test]
    fn o_persist_empty_owner_falls_back_shared() {
        let (_g, dir) = fx("empty");
        let vec = vec![0.5f32, 0.5, 0.5];
        let r = remember_event_persist(&vec, "O票空 owner 正文", "O票空 owner 标题", "fact", 0.5, 1.0,
            "", "", "default", "");
        assert_eq!(r["ok"], serde_json::json!(true), "{r}");
        assert_eq!(truth_owner(&dir), "shared", "空 owner 回落 DDL 缺省语义 'shared'");
    }

    /// agent-run 链不变锚：agent_remember_insert 显式 owner='agent' 既有先例零变化
    /// （顺带修正该链——290 条存量归因口径保持）
    #[test]
    fn o_agent_run_chain_owner_agent_unchanged() {
        let (_g, dir) = fx("agrun");
        let mc = Connection::open(dir.join("memory.db")).unwrap();
        let kc = Connection::open(dir.join("kernel.db")).unwrap();
        let mid = agent_remember_insert(&mc, &kc, "agent 链标题", "agent 链正文",
            "", "default", "run_o1", "2026-10-25").unwrap();
        let owner: String = mc.query_row("SELECT owner FROM memories WHERE id=?", [&mid],
            |x| x.get(0)).unwrap();
        assert_eq!(owner, "agent", "agent-run 链显式 owner='agent' 不变（既有先例锚）");
    }
}

// ═══ wiki_roll 测试：选型排序/泛词否决/预算顶停/连败停/冷却重试/手动预演 ═══
#[cfg(test)]
mod wiki_roll_tests {
    use super::*;
    use std::cell::Cell;

    fn cand(entity: &str, lag: i64, blocks: i64, evidence: &str) -> WikiRollCandidate {
        WikiRollCandidate {
            entity: entity.into(), doc_date: "2026-09-26".into(),
            latest_evidence: evidence.into(), lag_days: lag, new_blocks: blocks,
        }
    }

    /// G6 纪律：证据查询失败路径会 log_event（经 data_root 落盘）——钉临时 ST_HOME +
    /// 日志覆盖（queue.rs wiki_roll_registration_tests:pin_home 同款），防触真实
    /// ~/.shutong。进程锁串行防并行 env 互踩。
    fn pin_home(tag: &str) -> std::sync::MutexGuard<'static, ()> {
        let g = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_wroll_scan_{tag}-{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        crate::log::log_path_override_set(
            Some(dir.join("logs/kernel.log").to_str().unwrap().to_string()));
        g
    }

    // ── 分级口径边界 ──

    #[test]
    fn grade_matches_default_thresholds() {
        assert_eq!(wiki_roll_grade(39, 14785), "high");
        assert_eq!(wiki_roll_grade(30, 20), "high", "高档边界=滞后≥30 且新块≥20");
        assert_eq!(wiki_roll_grade(29, 20), "mid", "差一天落中档");
        assert_eq!(wiki_roll_grade(21, 8), "mid");
        assert_eq!(wiki_roll_grade(20, 8), "low", "差一天落低档");
        assert_eq!(wiki_roll_grade(8, 3), "low");
        assert_eq!(wiki_roll_grade(7, 3), "fresh");
        assert_eq!(wiki_roll_grade(39, 2), "fresh", "滞后够但新块不足=新鲜");
        assert_eq!(wiki_roll_grade(-5, 100), "fresh", "文档比语料新（负滞后）=新鲜");
    }

    #[test]
    fn veto_list_locks_the_four_generic_entities() {
    // 安全约束测试： 判定的四篇一个不可少
        for name in ["Plan", "Response", "List", "Result"] {
            assert!(wiki_roll_is_vetoed(name), "{name} 须在硬编码泛词名单");
        }
        assert!(wiki_roll_is_vetoed("plan") && wiki_roll_is_vetoed("LIST"),
            "大小写不敏感全等");
        assert!(!wiki_roll_is_vetoed("PlanCity") && !wiki_roll_is_vetoed("计划"),
            "非全等命中不误伤");
    }

    // ── 选型：新陈旧者优先 / 否决与剔除有因 ──

    #[test]
    fn pick_orders_stale_first_and_skips_with_reasons() {
        let pool = vec![
            cand("新鲜页", 2, 1, "2026-11-01"),
            cand("Plan", 39, 558, "2026-11-04"),        // 泛词否决（尽管最陈旧）
            cand("B域", 33, 6221, "2026-11-04"),
            cand("A域", 39, 5734, "2026-11-04"),
            cand("C域", 33, 6221, "2026-11-04"),        // 与 B 同分——名字升序 B 在前
            cand("孤页", 100, 0, ""),                    // 零语料证据
        ];
        let (sel, skip) = wiki_roll_pick(pool, 2);
        let names: Vec<&str> = sel.iter().map(|c| c.entity.as_str()).collect();
        assert_eq!(names, vec!["A域", "B域"], "lag 降序 → 同分 new_blocks 降序 → 名字升序；只取 top-2");
        let reasons: Vec<(String, String)> = skip.iter()
            .map(|(e, r)| (e.clone(), r.clone())).collect();
        assert!(reasons.iter().any(|(e, r)| e == "Plan" && r.contains("泛词")), "泛词否决有因: {reasons:?}");
        assert!(reasons.iter().any(|(e, r)| e == "孤页" && r.contains("无语料证据")));
        assert!(reasons.iter().any(|(e, r)| e == "新鲜页" && r.contains("新鲜")));
        assert!(reasons.iter().any(|(e, r)| e == "C域" && r.contains("未入 top-2")), "截断有因: {reasons:?}");
    }

    #[test]
    fn pick_empty_pool_yields_empty_report_parts() {
        let (sel, skip) = wiki_roll_pick(vec![], 10);
        assert!(sel.is_empty() && skip.is_empty());
    }

    // ── 执行核心：注入全假件，零真实 LLM/睡眠 ──

    fn stale_pool(n: usize) -> Vec<WikiRollCandidate> {
        (0..n).map(|i| cand(&format!("页{i}"), 39 - i as i64, 500 - i as i64, "2026-11-04"))
            .collect()
    }

    #[test]
    fn dry_run_reports_selection_without_regeneration() {
        let regen = |_e: &str, _a: usize| -> serde_json::Value { panic!("dry_run 不得触发重生") };
        let r = wiki_roll_execute(stale_pool(3), vec![], true, 10, 250_000, || 0, regen, |_| {});
        assert_eq!(r["mode"], "dry_run");
        assert_eq!(r["selected"].as_array().unwrap().len(), 3);
        assert_eq!(r["regenerated"].as_array().unwrap().len(), 0, "预演零重生");
        assert_eq!(r["pages"].as_array().unwrap().len(), 0);
        assert_eq!(r["budget"]["cap"], 250_000);
    }

    #[test]
    fn execute_runs_serially_and_reports_pages_tokens() {
        let calls: Cell<Vec<String>> = Cell::new(vec![]);
        let used = Cell::new(0i64);
        let regen = |e: &str, _a: usize| -> serde_json::Value {
            let mut c = calls.take();
            c.push(e.to_string());
            calls.set(c);
            used.set(used.get() + 16_400);
            serde_json::json!({"cached": false, "title": e, "content": "x"})
        };
        let r = wiki_roll_execute(stale_pool(3), vec![], false, 10, 250_000,
            || used.get(), regen, |_| {});
        let order = calls.into_inner();
        assert_eq!(order, vec!["页0", "页1", "页2"], "串行且按选型序");
        assert_eq!(r["regenerated"].as_array().unwrap().len(), 3);
        assert_eq!(r["budget"]["used"], 49_200);
        assert_eq!(r["budget"]["stop"], false);
        let pages = r["pages"].as_array().unwrap();
        assert!(pages.iter().all(|p| p["attempts"] == 1 && p["ok"] == true && p["tokens"] == 16_400));
    }

    #[test]
    fn budget_cap_stops_round_and_marks_remaining_skipped() {
        let used = Cell::new(0i64);
        let regen = |_e: &str, _a: usize| -> serde_json::Value {
            used.set(used.get() + 600);
            serde_json::json!({"cached": false})
        };
        let r = wiki_roll_execute(stale_pool(4), vec![], false, 10, 1_000,
            || used.get(), regen, |_| {});
        assert_eq!(r["budget"]["stop"], true, "第 3 篇前置对账 used=1200≥1000 触顶停");
        assert_eq!(r["regenerated"].as_array().unwrap().len(), 2);
        let skipped = r["skipped"].as_array().unwrap();
        assert_eq!(skipped.len(), 2, "页2/页3 标预算未执行");
        assert!(skipped.iter().all(|s| s["reason"].as_str().unwrap().contains("预算触顶")));
    }

    #[test]
    fn three_distinct_entity_failures_stop_round_with_retry_capped() {
        // 12-02 修复①语义更新：连败停轮的构造必须是 3 个不同实体接连失败
        //（跨实体去重后 distinct=3）——防烧预算语义锚：系统性故障仍 3 实体即停
        let calls = Cell::new(0u32);
        let sleeps: Cell<Vec<u64>> = Cell::new(vec![]);
        let regen = |_e: &str, _a: usize| -> serde_json::Value {
            calls.set(calls.get() + 1);
            serde_json::json!({"fallback": true})
        };
        let sleep = |ms: u64| { let mut s = sleeps.take(); s.push(ms); sleeps.set(s); };
        let r = wiki_roll_execute(stale_pool(5), vec![], false, 10, 0,
            || 0, regen, sleep);
        assert_eq!(calls.get(), 9, "前 3 篇 × 每篇首跑+重试 2 次=9 跑；第 4 篇起不再跑");
        assert_eq!(r["fail_streak_stop"], true);
        assert_eq!(r["not_sent_stop"], false);
        assert_eq!(r["failed"].as_array().unwrap().len(), 3);
        assert_eq!(r["regenerated"].as_array().unwrap().len(), 0);
        let skips = r["skipped"].as_array().unwrap();
        assert_eq!(skips.len(), 2);
        assert!(skips.iter().all(|s| s["reason"].as_str().unwrap()
            .contains("跨 3 个不同实体）失败提前停轮")));
        let sl = sleeps.into_inner();
        assert_eq!(sl.iter().filter(|m| **m == 20_000).count(), 3, "每篇 attempt1 失败冷却 20s");
        assert_eq!(sl.iter().filter(|m| **m == 40_000).count(), 3, "每篇 attempt2 失败冷却 40s");
        assert_eq!(sl.iter().filter(|m| **m == 5_000).count(), 2,
            "仅前两篇失败后有篇间间隔（第 3 篇连败触发停轮，无后续间隔）");
    }

    #[test]
    fn success_resets_fail_streak_and_gap_sleep_between_pages() {
        let sleeps: Cell<Vec<u64>> = Cell::new(vec![]);
        // 页0/页2 恒败（3 跑全败），页1/页3 一次成——败-成-败-成交错
        let regen = |e: &str, _a: usize| -> serde_json::Value {
            if e == "页0" || e == "页2" { serde_json::json!({"error": "provider 间歇失败"}) }
            else { serde_json::json!({"cached": false}) }
        };
        let sleep = |ms: u64| { let mut s = sleeps.take(); s.push(ms); sleeps.set(s); };
        let r = wiki_roll_execute(stale_pool(4), vec![], false, 10, 0, || 0, regen, sleep);
        assert_eq!(r["fail_streak_stop"], false, "败-成-败-成：连败集合被成功清空，不打断");
        assert_eq!(r["regenerated"].as_array().unwrap().len(), 2);
        assert_eq!(r["failed"].as_array().unwrap().len(), 2);
        assert_eq!(sleeps.into_inner(),
            vec![20_000, 40_000, 5_000, 5_000, 20_000, 40_000, 5_000],
            "失败页冷却重试（20s/40s）+ 每篇后有篇间 5s 间隔（页1 成功后同样间隔）");
    }

    // ── 12-02 三轮观测表明修复①：连败计数跨实体去重（单实体毒瘤不阻断全轮）──

    #[test]
    fn single_poison_entity_does_not_block_rest_of_round() {
        // 12-02 三轮观测表明夹具：3 实体、rank-1 恒 truncated（3 attempts 全灭）、
        // 后两个正常——单实体毒瘤计 1 个 distinct，后两个照常重生、不停轮
        let regen = |e: &str, _a: usize| -> serde_json::Value {
            if e == "页0" { serde_json::json!({"fallback": true, "fail_reason": "truncated"}) }
            else { serde_json::json!({"cached": false}) }
        };
        let r = wiki_roll_execute(stale_pool(3), vec![], false, 10, 0, || 0, regen, |_| {});
        assert_eq!(r["fail_streak_stop"], false, "distinct=1（单实体反复失败只计 1）不停轮");
        let names: Vec<&str> = r["regenerated"].as_array().unwrap().iter()
            .map(|v| v.as_str().unwrap()).collect();
        assert_eq!(names, vec!["页1", "页2"],
            "排名其后的候选不再被毒瘤阻断——照常重生（12-02 三轮零机会病灶）");
        let failed = r["failed"].as_array().unwrap();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0]["fail_reason"], "truncated");
        assert_eq!(r["pages"][0]["attempts"], 3,
            "毒瘤自身仍走满 per-page 3 attempts（per-page 逻辑不动）");
        assert_eq!(r["pages"][1]["attempts"], 1);
    }

    #[test]
    fn two_distinct_poison_entities_still_no_stop() {
        // rank-1/rank-2 都恒败 → distinct=2 < 3 不停轮；rank-3 正常重生
        let regen = |e: &str, _a: usize| -> serde_json::Value {
            if e == "页0" || e == "页1" {
                serde_json::json!({"fallback": true, "fail_reason": "truncated"})
            } else { serde_json::json!({"cached": false}) }
        };
        let r = wiki_roll_execute(stale_pool(3), vec![], false, 10, 0, || 0, regen, |_| {});
        assert_eq!(r["fail_streak_stop"], false, "distinct=2（两个不同实体恒败）不停轮");
        let names: Vec<&str> = r["regenerated"].as_array().unwrap().iter()
            .map(|v| v.as_str().unwrap()).collect();
        assert_eq!(names, vec!["页2"]);
        assert_eq!(r["failed"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn three_entities_all_fail_stops_round_budget_burn_anchor() {
        // 防烧预算锚：3 个不同实体接连全败 → distinct=3 停轮（系统性故障防烧预算语义保留）
        let calls = Cell::new(0u32);
        let regen = |_e: &str, _a: usize| -> serde_json::Value {
            calls.set(calls.get() + 1);
            serde_json::json!({"fallback": true, "fail_reason": "timeout"})
        };
        let r = wiki_roll_execute(stale_pool(3), vec![], false, 10, 0, || 0, regen, |_| {});
        assert_eq!(calls.get(), 9, "3 实体 × 每篇 3 attempts=9 跑后停轮");
        assert_eq!(r["fail_streak_stop"], true);
        assert_eq!(r["failed"].as_array().unwrap().len(), 3);
        assert!(r["skipped"].as_array().unwrap().is_empty(), "3 页全耗尽无剩余页可标");
    }

    #[test]
    fn not_sent_then_real_failure_keeps_attempt_and_streak_semantics() {
        // 修复②边界：等待后重试转真实失败形态——attempt 照常推进（2、3）、
        // 真实失败照常吃冷却 20s/40s、页终败照常记 failed 进 distinct 连败
        let calls: Cell<Vec<(String, usize)>> = Cell::new(vec![]);
        let sleeps: Cell<Vec<u64>> = Cell::new(vec![]);
        let regen = |e: &str, a: usize| -> serde_json::Value {
            let mut c = calls.take();
            c.push((e.to_string(), a));
            let first = c.len() == 1;
            calls.set(c);
            if first { serde_json::json!({"fallback": true, "fail_reason": "llm_not_sent"}) }
            else { serde_json::json!({"fallback": true, "fail_reason": "truncated"}) }
        };
        let sleep = |ms: u64| { let mut s = sleeps.take(); s.push(ms); sleeps.set(s); };
        let r = wiki_roll_execute(stale_pool(1), vec![], false, 10, 0, || 0, regen, sleep);
        assert_eq!(calls.into_inner(),
            vec![("页0".into(), 1), ("页0".into(), 1), ("页0".into(), 2), ("页0".into(), 3)],
            "not_sent 等待后原次别重试；转 truncated 后 attempt 照常推进 2、3");
        assert_eq!(sleeps.into_inner(), vec![30_000, 20_000, 40_000],
            "等待切片 30s + 真实失败冷却 20s/40s（原 attempt 冷却语义不变）");
        assert_eq!(r["pages"][0]["attempts"], 3);
        assert_eq!(r["pages"][0]["fail_reason"], "truncated");
        assert_eq!(r["failed"].as_array().unwrap().len(), 1, "页终败照常记 failed（distinct=1）");
        assert_eq!(r["fail_streak_stop"], false);
        assert_eq!(r["not_sent_stop"], false);
    }

    // ── 12-02 三轮观测表明修复②：llm_not_sent 冷却不烧 attempt 不进连败 ──

    #[test]
    fn not_sent_waits_then_retries_same_attempt_without_burning_it() {
        // 修复②主路径（12-02 第二轮观测表明形态）：首跑撞供应商冷却 → 切片等待 30s 后
        // 原次别（attempt=1）重试成功——等待不进 attempt 计数、不算失败不进连败
        let calls: Cell<Vec<(String, usize)>> = Cell::new(vec![]);
        let sleeps: Cell<Vec<u64>> = Cell::new(vec![]);
        let regen = |e: &str, a: usize| -> serde_json::Value {
            let mut c = calls.take();
            c.push((e.to_string(), a));
            let first = c.len() == 1;
            calls.set(c);
            if first {
                serde_json::json!({"fallback": true, "fail_reason": "llm_not_sent",
                    "error": "无可用云 LLM 供应商（全部冷却中）：m（冷却中剩余 590s）"})
            } else { serde_json::json!({"cached": false}) }
        };
        let sleep = |ms: u64| { let mut s = sleeps.take(); s.push(ms); sleeps.set(s); };
        let r = wiki_roll_execute(stale_pool(1), vec![], false, 10, 0, || 0, regen, sleep);
        assert_eq!(calls.into_inner(),
            vec![("页0".into(), 1), ("页0".into(), 1)],
            "not_sent 重试保持原次别 attempt=1（不烧 attempt 计数）");
        assert_eq!(sleeps.into_inner(), vec![30_000],
            "等待切片 30s 后重试（非内容失败冷却 20s/40s）");
        let p = &r["pages"][0];
        assert_eq!(p["attempts"], 1, "attempts 记真实生成尝试数（等待不进计数）");
        assert_eq!(p["ok"], true);
        assert_eq!(p["fail_reason"], serde_json::Value::Null);
        assert_eq!(r["regenerated"].as_array().unwrap().len(), 1);
        assert_eq!(r["failed"].as_array().unwrap().len(), 0);
        assert_eq!(r["fail_streak_stop"], false);
        assert_eq!(r["not_sent_stop"], false);
    }

    #[test]
    fn not_sent_wait_exhaustion_stops_round_environmentally_without_streak() {
        // 修复②边界：等待整窗（600s=20×30s 切片）后仍 not_sent = 新冷却窗或日顶
        //（环境系统性不可用）→ not_sent_stop 停轮：不再逐页各空等 600s；不算连败
        let calls = Cell::new(0u32);
        let sleeps: Cell<Vec<u64>> = Cell::new(vec![]);
        let regen = |_e: &str, _a: usize| -> serde_json::Value {
            calls.set(calls.get() + 1);
            serde_json::json!({"fallback": true, "fail_reason": "llm_not_sent",
                "error": "无可用云 LLM 供应商（全部冷却中）"})
        };
        let sleep = |ms: u64| { let mut s = sleeps.take(); s.push(ms); sleeps.set(s); };
        let r = wiki_roll_execute(stale_pool(3), vec![], false, 10, 0, || 0, regen, sleep);
        assert_eq!(calls.get(), 21, "单页 20 切片等待 + 21 次探测（全窗后末次仍被拒）即环境停轮");
        let sl = sleeps.into_inner();
        assert_eq!(sl.iter().filter(|m| **m == 30_000).count(), 20, "20 × 30s 切片");
        assert_eq!(sl.iter().sum::<u64>(), 600_000, "单页等待上限恰为一个冷却整窗（600s）");
        assert_eq!(r["not_sent_stop"], true);
        assert_eq!(r["fail_streak_stop"], false, "环境停轮不污染内容连败语义");
        let pages = r["pages"].as_array().unwrap();
        assert_eq!(pages.len(), 1, "仅首页消耗（余下页不再逐页空等）");
        assert_eq!(pages[0]["attempts"], 1);
        assert_eq!(pages[0]["tokens"], 0, "not_sent 未出网零 token 消耗");
        assert_eq!(pages[0]["fail_reason"], "llm_not_sent");
        let failed = r["failed"].as_array().unwrap();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0]["fail_reason"], "llm_not_sent");
        let skips = r["skipped"].as_array().unwrap();
        assert_eq!(skips.len(), 2, "余下两页标环境停轮未执行（可观测红线）");
        assert!(skips.iter().all(|s| s["reason"].as_str().unwrap().contains("环境性不可用")));
    }

    #[test]
    fn content_streak_and_not_sent_env_stop_are_independent() {
        // 两语义互不污染：页0 内容性恒败（distinct=1）→ 页1 环境冷却整窗未恢复停轮
        // fail_streak_stop 保持 false（not_sent 不进连败），not_sent_stop=true
        let calls = Cell::new(0u32);
        let regen = |e: &str, _a: usize| -> serde_json::Value {
            calls.set(calls.get() + 1);
            if e == "页0" { serde_json::json!({"fallback": true, "fail_reason": "truncated"}) }
            else { serde_json::json!({"fallback": true, "fail_reason": "llm_not_sent",
                "error": "全部冷却中"}) }
        };
        let r = wiki_roll_execute(stale_pool(3), vec![], false, 10, 0, || 0, regen, |_| {});
        assert_eq!(r["fail_streak_stop"], false,
            "页0 单实体内容败 distinct=1；页1 not_sent 不进连败——连败停轮不触发");
        assert_eq!(r["not_sent_stop"], true);
        assert_eq!(calls.get(), 3 + 21,
            "页0 走满 per-page 3 attempts + 页1 等待整窗 21 次探测后环境停轮");
        let failed = r["failed"].as_array().unwrap();
        assert_eq!(failed.len(), 2);
        assert_eq!(failed[0]["fail_reason"], "truncated");
        assert_eq!(failed[1]["fail_reason"], "llm_not_sent");
        let skips = r["skipped"].as_array().unwrap();
        assert_eq!(skips.len(), 1);
        assert!(skips[0]["reason"].as_str().unwrap().contains("环境性不可用"));
    }

    #[test]
    fn token_budget_code_stops_round_immediately() {
        let calls = Cell::new(0u32);
        let regen = |_e: &str, _a: usize| -> serde_json::Value {
            calls.set(calls.get() + 1);
            serde_json::json!({"ok": false, "code": "token_budget",
                "error": "24h token 预算触顶", "retry_after_secs": 3600})
        };
        let r = wiki_roll_execute(stale_pool(4), vec![], false, 10, 0, || 0, regen, |_| {});
        assert_eq!(calls.get(), 1, "token_budget 首篇即停（全局闸被拦，重试无意义）");
        assert_eq!(r["budget"]["wait_stop"], true);
        assert_eq!(r["failed"].as_array().unwrap().len(), 1);
        assert_eq!(r["skipped"].as_array().unwrap().len(), 3, "余下三篇标预算未执行");
    }

    #[test]
    fn error_result_retries_then_marks_page_failed() {
        let calls = Cell::new(0u32);
        let regen = |_e: &str, _a: usize| -> serde_json::Value {
            let c = calls.get(); calls.set(c + 1);
            if c == 0 { serde_json::json!({"error": "无相关素材"}) }  // 首跑败
            else { serde_json::json!({"cached": false}) }            // 重试成
        };
        let r = wiki_roll_execute(stale_pool(1), vec![], false, 10, 0, || 0, regen, |_| {});
        assert_eq!(r["regenerated"].as_array().unwrap().len(), 1, "首跑败冷却后重试成功");
        assert_eq!(r["pages"][0]["attempts"], 2);
        assert_eq!(r["failed"].as_array().unwrap().len(), 0);
    }

    // ── 首跑观测表明复③④：attempt 次别透传（减半降级）+ fail_reason 归因 ──

    #[test]
    fn retry_passes_attempt_number_and_degraded_attempt_succeeds() {
        // 修复③：attempt 1 败（truncated 形态）→ attempt 2 收到次别 2（素材窗减半参）→ 成
        let calls: Cell<Vec<(String, usize)>> = Cell::new(vec![]);
        let regen = |e: &str, attempt: usize| -> serde_json::Value {
            let mut c = calls.take();
            c.push((e.to_string(), attempt));
            calls.set(c);
            if attempt <= 1 { serde_json::json!({"fallback": true, "fail_reason": "truncated"}) }
            else { serde_json::json!({"cached": false}) }
        };
        let r = wiki_roll_execute(stale_pool(1), vec![], false, 10, 0, || 0, regen, |_| {});
        assert_eq!(calls.into_inner(), vec![("页0".into(), 1), ("页0".into(), 2)],
            "冷却重试透传次别：attempt1 败 → attempt2 减半参成功");
        let p = &r["pages"][0];
        assert_eq!(p["attempts"], 2);
        assert_eq!(p["ok"], true);
        assert_eq!(p["fail_reason"], serde_json::Value::Null, "成功页 fail_reason=null");
        assert_eq!(r["regenerated"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn fail_reason_threads_into_pages_and_failed_entries() {
        // 修复④：三跑全败（truncated 形态）——pages/failed 双处带形态短码，值守一眼归因
        let regen = |_e: &str, _a: usize| -> serde_json::Value {
            serde_json::json!({"fallback": true, "fail_reason": "truncated"})
        };
        let r = wiki_roll_execute(stale_pool(1), vec![], false, 10, 0, || 0, regen, |_| {});
        let p = &r["pages"][0];
        assert_eq!(p["attempts"], 3);
        assert_eq!(p["ok"], false);
        assert_eq!(p["fail_reason"], "truncated");
        let f = &r["failed"][0];
        assert_eq!(f["fail_reason"], "truncated");
    }

    #[test]
    fn legacy_contract_without_fail_reason_defaults_llm_error() {
        // 旧式契约（fallback 但无 fail_reason 字段）不误报空值——归 llm_error
        let regen = |_e: &str, _a: usize| -> serde_json::Value {
            serde_json::json!({"fallback": true})
        };
        let r = wiki_roll_execute(stale_pool(1), vec![], false, 10, 0, || 0, regen, |_| {});
        assert_eq!(r["pages"][0]["fail_reason"], "llm_error");
        assert_eq!(r["failed"][0]["fail_reason"], "llm_error");
    }

    #[test]
    fn no_material_and_token_budget_reasons_pass_through() {
        // no_material 契约短码穿透 + token_budget 停轮页归因非 llm_error
        let regen = |_e: &str, _a: usize| -> serde_json::Value {
            serde_json::json!({"error": "无相关素材：页0", "fail_reason": "no_material"})
        };
        let r = wiki_roll_execute(stale_pool(1), vec![], false, 10, 0, || 0, regen, |_| {});
        assert_eq!(r["pages"][0]["fail_reason"], "no_material");

        let regen2 = |_e: &str, _a: usize| -> serde_json::Value {
            serde_json::json!({"ok": false, "code": "token_budget", "error": "预算触顶",
                "retry_after_secs": 3600})
        };
        let r2 = wiki_roll_execute(stale_pool(1), vec![], false, 10, 0, || 0, regen2, |_| {});
        assert_eq!(r2["pages"][0]["fail_reason"], "token_budget",
            "预算停轮页归因 token_budget（非生成失败形态）");
    }

    // ── 证据盘点 SQL 语义（内存库） ──

    #[test]
    fn evidence_query_counts_like_hits_and_date_compare() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, text TEXT, date TEXT);
             INSERT INTO chunks(file,text,date) VALUES
               ('A域-评审.md','提到A域的旧块','2026-09-01'),
               ('b-无关.md','正文里讲 A域 的新块','2026-11-04'),
               ('A域-新卷.md','无关正文','2026-11-05'),
               ('b-无关.md','完全无关','2026-11-06');
             INSERT INTO chunks(file,text,date) VALUES('n.md','空日期行','');").unwrap();
        let (latest, new_blocks, total) =
            wiki_roll_evidence_in(&conn, "A域", "2026-09-26").unwrap();
        assert_eq!(latest, "2026-11-05", "MAX(date) 覆盖 text/file 两路命中");
        assert_eq!(new_blocks, 2, "date > 文档日期的命中块数（09-01 旧块不计）");
        assert_eq!(total, 3);
        let (latest0, nb0, _): (String, i64, i64) =
            wiki_roll_evidence_in(&conn, "不存在实体", "2026-09-26").unwrap();
        assert_eq!((latest0.as_str(), nb0), ("", 0), "零命中=空证据日期（选型剔除）");
    }

    // ── 全量盘点：目录枚举（topics/ 不动、非 md 不收）──

    #[test]
    fn scan_enumerates_top_level_md_only_and_wires_evidence() {
        let dir = std::env::temp_dir().join(format!("st_wroll_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(dir.join("wiki/topics")).unwrap();
        std::fs::write(dir.join("wiki/甲域.md"), "# 甲域").unwrap();
        std::fs::write(dir.join("wiki/乙域.md"), "# 乙域").unwrap();
        std::fs::write(dir.join("wiki/notes.txt"), "非 md").unwrap();
        std::fs::write(dir.join("wiki/topics/主题.md"), "# 主题（不动）").unwrap();
        let kdb = dir.join("kernel.db");
        let conn = Connection::open(&kdb).unwrap();
        conn.execute_batch(
            "CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, text TEXT, date TEXT);
             INSERT INTO chunks(file,text,date) VALUES('甲域-卷.md','讲甲域','2020-01-01');").unwrap();
        let (out, ev_failed) = wiki_roll_scan_in(
            dir.join("wiki").to_str().unwrap(), kdb.to_str().unwrap()).unwrap();
        assert!(ev_failed.is_empty(), "健康库无查询失败: {ev_failed:?}");
        let mut names: Vec<&str> = out.iter().map(|c| c.entity.as_str()).collect();
        names.sort();
        assert_eq!(names, vec!["乙域", "甲域"], "只收顶层 *.md（topics/ 不动、txt 不收）");
        let jia = out.iter().find(|c| c.entity == "甲域").unwrap();
        assert_eq!(jia.latest_evidence, "2020-01-01");
        assert!(jia.lag_days < 0, "mtime=今天晚于 2020 证据 → 负滞后（新鲜向）");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn scan_missing_dir_is_empty_pool_not_error() {
        let dir = std::env::temp_dir().join(format!("st_wroll_none_{}", &uuid_v4()[..8]));
        let out = wiki_roll_scan_in(dir.join("wiki").to_str().unwrap(),
            dir.join("kernel.db").to_str().unwrap());
        // kernel.db 不存在 → 只读连接打不开报 Err（生产 kernel.db 恒在，此为可观测失败口径）；
        // 但 wiki 目录缺失（先建库后无目录）→ 空池 Ok
        std::fs::create_dir_all(&dir).unwrap();
        let conn = Connection::open(dir.join("kernel.db")).unwrap();
        conn.execute_batch("CREATE TABLE chunks(id INTEGER PRIMARY KEY);").unwrap();
        let (out2, f2) = wiki_roll_scan_in(dir.join("wiki").to_str().unwrap(),
            dir.join("kernel.db").to_str().unwrap()).unwrap();
        assert!(out2.is_empty() && f2.is_empty(), "目录缺失=空池秒过（fresh 安装月度轮空转）");
        assert!(out.is_err(), "库不存在=Err（可观测失败，不静默绿）");
        std::fs::remove_dir_all(&dir).ok();
    }

    // ── ：证据查询失败不吞成零证据 ──

    /// 旧实现 `wiki_roll_evidence_in(...).unwrap_or_default` 静默吞错——查询失败被
    /// 当成零证据混进「无语料证据」剔除，与真零命中不可区分、不可观测。注入面：
    /// kernel.db 无 chunks 表 → 证据查询必失败（no such table）。修复后：warn 留痕
    /// （实体名+错误原文，scan 内 log_event，落钉定的临时日志）+ 以 (实体, 错误)
    /// 返回给 execute 走 evidence_query_failed 独立原因剔除。
    #[test]
    fn scan_evidence_query_failure_excludes_entity_with_distinct_reason() {
        let _home = pin_home("evfail");
        let dir = std::env::temp_dir().join(format!("st_wroll_evf-{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(dir.join("wiki")).unwrap();
        std::fs::write(dir.join("wiki/甲域.md"), "# 甲域").unwrap();
        std::fs::write(dir.join("wiki/乙域.md"), "# 乙域").unwrap();
        drop(Connection::open(dir.join("kernel.db")).unwrap()); // 建空库（无 chunks 表）
        let (out, failed) = wiki_roll_scan_in(
            dir.join("wiki").to_str().unwrap(),
            dir.join("kernel.db").to_str().unwrap()).unwrap();
        assert_eq!(failed.len(), 2, "两实体证据查询全失败: {failed:?}");
        assert!(failed.iter().all(|(_e, err)| err.contains("no such table")),
            "错误原文须保留（warn 留痕可查）: {failed:?}");
        assert!(out.is_empty(),
            "查询失败实体不得当零证据混入候选——与「无语料证据」严格区分");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// pre_skipped 贯通锚：scan 返回的查询失败清单以 evidence_query_failed 独立原因
    /// 进报告 skipped（dry_run 路径零重生——被剔除实体绝不触发 regen），
    /// examined 口径含剔除实体（「每篇为什么没做，报告可查」红线覆盖本路径）。
    #[test]
    fn execute_reports_pre_skipped_with_evidence_query_failed_reason() {
        let regen = |_e: &str, _a: usize| -> serde_json::Value { panic!("pre_skipped 实体不得触发重生") };
        let r = wiki_roll_execute(vec![cand("健康页", 39, 500, "2026-11-04")],
            vec![("坏页".into(), "no such table: chunks".into())],
            true, 10, 250_000, || 0, regen, |_| {});
        let skipped = r["skipped"].as_array().unwrap();
        let bad = skipped.iter().find(|s| s["entity"] == "坏页")
            .expect("查询失败实体须进报告 skipped");
        assert!(bad["reason"].as_str().unwrap().contains("evidence_query_failed"),
            "独立原因与「无语料证据」区分: {bad:?}");
        assert_eq!(r["examined"], 2, "examined=入选+剔除（口径含查询失败实体）");
    }
}

// ── wiki_material_window：素材新鲜度窗口（沙盒盲区回扫修复，与 修复同意图）──
#[cfg(test)]
mod wiki_material_window_tests {
    use super::*;

    fn row(id: i64, file: &str, date: &str) -> ChunkRow {
        ChunkRow {
            id, file: file.into(), section: String::new(), ctype: "review".into(),
            date: date.into(), text: format!("素材{id}"), vector: vec![], vector_i8: None,
            alias: String::new(),
        }
    }

    #[test]
    fn window_prefers_newest_within_relevance_pool() {
        let r = [row(1, "旧卷.md", "2026-01-01"), row(2, "新卷.md", "2026-11-05"),
            row(3, "中卷.md", "2026-09-01"), row(4, "空日期.md", "")];
        let pool: Vec<&ChunkRow> = r.iter().collect();
        let w = wiki_material_window(pool, 2);
        assert_eq!(w.iter().map(|c| c.file.as_str()).collect::<Vec<_>>(),
            vec!["新卷.md", "中卷.md"], "BM25 相关池内新块优先、空日期排尾");
    }

    #[test]
    fn window_stable_for_equal_dates_and_keeps_all_when_k_exceeds_pool() {
        let r = [row(1, "a.md", "2026-05-01"), row(2, "b.md", "2026-05-01"),
            row(3, "c.md", "2026-01-01")];
        let pool: Vec<&ChunkRow> = r.iter().collect();
        let w = wiki_material_window(pool.clone(), 5);
        assert_eq!(w.iter().map(|c| c.file.as_str()).collect::<Vec<_>>(),
            vec!["a.md", "b.md", "c.md"], "同日期保 BM25 输入序（稳定排序）");
        let w2 = wiki_material_window(pool, 2);
        assert_eq!(w2.len(), 2);
    }
}

// ═══ wiki 生成预算闸测试（首跑观测表明大素材窗必死票）：prompt 篇幅预算/
// 素材字符上限/max_tokens 6000/attempt 减半降级/fail_reason 归因。e2e 用一次性
// TcpListener 假 OpenAI 汇（mcp_tools 同款）+ pin_home 钉临时 ST_HOME + kernel.db
// 55 块大素材窗夹具，零真实 LLM/零真实网络 ═══
#[cfg(test)]
mod wiki_gen_budget_tests {
    use super::*;
    use std::io::{Read, Write};

    /// 钉临时 ST_HOME + 日志覆盖（wiki_roll_tests:pin_home 同款），进程锁串行防 env 互踩
    fn pin_home(tag: &str) -> std::sync::MutexGuard<'static, ()> {
        let g = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_wgen_budget_{tag}-{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        crate::log::log_path_override_set(
            Some(dir.join("logs/kernel.log").to_str().unwrap().to_string()));
        g
    }

    fn fat_row(id: i64, file: &str, date: &str, text_len: usize) -> ChunkRow {
        ChunkRow {
            id, file: file.into(), section: String::new(), ctype: "review".into(),
            date: date.into(), text: "细节".repeat(text_len), vector: vec![], vector_i8: None,
            alias: String::new(),
        }
    }

    // ── 修复②③：max_tokens 常量 + 尝试次别减半参数 ──

    #[test]
    fn gen_max_tokens_converged_to_six_thousand() {
        // 安全约束测试：16000 顶格病灶不得回归（6000 = 2000 字 × ~2 tok/字 × 1.5 安全系数）
        assert_eq!(WIKI_GEN_MAX_TOKENS, 6000);
    }

    #[test]
    fn window_params_halve_from_attempt_two() {
        assert_eq!(wiki_window_params(1), (30, 15, 12_000), "attempt1 常规窗（0.6.25 口径）");
        assert_eq!(wiki_window_params(2), (15, 7, 6_000), "attempt2 素材全线减半");
        assert_eq!(wiki_window_params(3), (15, 7, 6_000), "attempt3 维持减半不再折半");
        assert_eq!(wiki_window_params(0), (30, 15, 12_000), "非法次别按常规窗（防御）");
    }

    // ── 修复①：素材字符总量上限 ──

    #[test]
    fn material_budget_caps_chars_keeping_bm25_order_and_first_block() {
        // 50 块大素材窗：每块 listing 行 ~320 字符
        let rows: Vec<ChunkRow> = (0..50)
            .map(|i| fat_row(i, &format!("域-卷{i}.md"), "2026-11-01", 150))
            .collect();
        let pool: Vec<&ChunkRow> = rows.iter().collect();
        let out = wiki_material_budget(pool, 6_400); // 恰 ~20 块的预算
        assert!(out.len() < 50, "超预算必裁尾（实得 {} 块）", out.len());
        assert!(out.len() >= 20, "预算内块全保（实得 {} 块）", out.len());
        assert_eq!(out[0].file, "域-卷0.md", "BM25 序保持（最相关首块在）");
        // 累计字符（含首块）≤ 预算 + 首块行宽（首块无条件保留的兜底语义）
        let acc: usize = out.iter()
            .map(|r| crate::corpus_listing_line(&r.file, &r.text).chars().count()).sum();
        let first = crate::corpus_listing_line(&out[0].file, &out[0].text).chars().count();
        assert!(acc <= 6_400 + first, "裁尾后累计 {acc} ≤ 预算+首块兜底");
    }

    #[test]
    fn material_budget_keeps_single_block_when_cap_below_one_line() {
        let rows: Vec<ChunkRow> = (0..5)
            .map(|i| fat_row(i, &format!("f{i}.md"), "2026-11-01", 200))
            .collect();
        let pool: Vec<&ChunkRow> = rows.iter().collect();
        let out = wiki_material_budget(pool, 10); // 上限 < 单行宽
        assert_eq!(out.len(), 1, "空素材窗比超窗更伤——首块无条件保留");
        assert_eq!(out[0].file, "f0.md");
        let out2 = wiki_material_budget(rows.iter().collect(), usize::MAX);
        assert_eq!(out2.len(), 5, "上限不咬合时全保");
    }

    // ── 修复①：prompt 篇幅预算 ──

    #[test]
    fn build_prompt_has_explicit_budget_and_drops_unbounded_clause() {
        let p = wiki_build_prompt("测试实体", "\n[语料:f.md] 素材正文");
        assert!(p.contains("800–1500 字"), "明示结构预算下限: {p}");
        assert!(p.contains("硬上限 2000 字"), "明示结构预算硬上限");
        assert!(p.contains("宁可概括不可铺陈"), "反铺陈指令在位");
        assert!(!p.contains("篇幅不限"), "病灶原文「篇幅不限」必须清除");
        assert!(p.contains("测试实体") && p.contains("[语料:f.md]"), "实体与素材装配在位");
    }

    // ── 修复④：失败形态归因 ──

    #[test]
    fn fail_reason_taxonomy_maps_all_llm_send_error_shapes() {
        use crate::LlmSendError;
        assert_eq!(wiki_fail_reason(&LlmSendError::NotSent("预算".into())), "llm_not_sent");
        assert_eq!(wiki_fail_reason(&LlmSendError::AttemptFailedWhy("empty_content")),
            "truncated", "空产出=顶格截断形态（实证 16k out 无 text 块）");
        assert_eq!(wiki_fail_reason(&LlmSendError::AttemptFailedWhy("timeout")), "timeout");
        assert_eq!(wiki_fail_reason(&LlmSendError::AttemptFailedWhy("http_status")), "llm_error");
        assert_eq!(wiki_fail_reason(&LlmSendError::AttemptFailedWhy("send")), "llm_error");
        assert_eq!(wiki_fail_reason(&LlmSendError::AttemptFailedWhy("parse")), "llm_error");
        assert_eq!(wiki_fail_reason(&LlmSendError::AttemptFailed), "llm_error",
            "旧变体（本地路由）归 llm_error 不误报");
    }

    // ── e2e 夹具：一次性假 OpenAI 汇 + kernel.db 大素材窗 ──

    /// 假 OpenAI 兼容 LLM 汇（mcp_tools 一次性 TcpListener 汇同款）：收一个连接、
    /// 记录完整请求体、回固定 OpenAI chat 响应。返回 (base_url, 请求体汇线程)。
    fn fake_llm(content: &str) -> (String, std::thread::JoinHandle<String>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let content = content.to_string();
        let sink = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().expect("假 LLM 汇应收 1 连接");
            s.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
            let mut buf = String::new();
            let mut tmp = [0u8; 65_536];
            loop { // 读到完整请求：头分隔符出现且 Content-Length 已满足
                if let Some(hp) = buf.find("\r\n\r\n") {
                    let clen = buf[..hp].lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
                        .and_then(|l| l.split(':').nth(1))
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if buf.len() >= hp + 4 + clen { break; }
                }
                match s.read(&mut tmp) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => buf.push_str(&String::from_utf8_lossy(&tmp[..n])),
                }
            }
            let body = serde_json::json!({"choices": [{"message": {"content": content}}],
                "usage": {"prompt_tokens": 100, "completion_tokens": 50}}).to_string();
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                Content-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
            let _ = s.write_all(resp.as_bytes());
            buf
        });
        (format!("http://{addr}"), sink)
    }

    /// llm.json 指向假汇（provider id 每测试唯一——全局冷却表按 id 记账不互踩）
    fn write_llm_json(base: &str, id: &str) {
        let v = serde_json::json!({
            "route_mode": "cloud", "failover_enabled": false,
            "providers": { id: {"enabled": true, "base_url": base, "api_key": "k",
                "model": "fake-model", "format": "openai"} },
            "cloud_order": [id],
        });
        std::fs::write(data_file("llm.json"), v.to_string()).unwrap();
    }

    /// kernel.db 大素材窗夹具：55 块语料（每块 ~300 字符含实体词，日期渐新）+ 20 条记忆
    fn seed_big_material(entity: &str) {
        let conn = Connection::open(kernel_db()).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS chunks(id INTEGER PRIMARY KEY, file TEXT,
                section TEXT DEFAULT '', type TEXT DEFAULT '', date TEXT DEFAULT '',
                text TEXT DEFAULT '', vector BLOB DEFAULT x'', alias_tokens TEXT DEFAULT '');
             CREATE TABLE IF NOT EXISTS memories(id INTEGER PRIMARY KEY, title TEXT,
                content TEXT DEFAULT '', vector BLOB DEFAULT x'', status TEXT DEFAULT 'active');")
            .unwrap();
        for i in 0..55 {
            conn.execute("INSERT INTO chunks(file, text, date) VALUES(?1, ?2, ?3)",
                rusqlite::params![format!("{entity}-卷{i}.md"),
                    format!("{entity} 素材块{i}：{}", "细节内容。".repeat(50)),
                    format!("2026-{:02}-{:02}", 1 + i / 30, 1 + i % 28)]).unwrap();
        }
        for i in 0..20 {
            conn.execute("INSERT INTO memories(title, content) VALUES(?1, ?2)",
                rusqlite::params![format!("记忆{i}"), format!("{entity} 记忆条目{i}")]).unwrap();
        }
    }

    fn req_body(captured: &str) -> serde_json::Value {
        serde_json::from_str(captured.split("\r\n\r\n").nth(1).unwrap_or("{}"))
            .expect("假汇收到的请求体应为合法 JSON")
    }

    fn count(s: &str, needle: &str) -> usize {
        s.matches(needle).count()
    }

    #[test]
    fn big_window_generate_success_within_budget_and_max_tokens() {
        let _home = pin_home("ok");
        let entity = "预算实体";
        seed_big_material(entity);
        let (base, sink) = fake_llm("# 预算实体\n\n预算内正文。");
        write_llm_json(&base, "fake-wiki-ok");
        let r = wiki_generate_attempt(entity, true, 1);
        assert_eq!(r["cached"], false);
        assert!(r["fallback"].is_null(), "成功不得走 fallback 预览: {r}");
        assert_eq!(r["content"], "# 预算实体\n\n预算内正文。");
        assert_eq!(r["sources"]["chunks"], 15, "常规窗 15 席");
        let wiki_file = std::path::Path::new(&data_file("wiki")).join(format!("{entity}.md"));
        assert!(wiki_file.exists(), "成功必须落盘（旧病灶 fallback 不落盘是可恢复的前提）");

        let body = req_body(&sink.join().unwrap());
        assert_eq!(body["max_tokens"], 6000, "修复②：max_tokens 收敛 6000（原 16000）");
        let prompt = body["messages"][1]["content"].as_str().unwrap_or_default();
        assert!(prompt.contains("硬上限 2000 字"), "修复①：prompt 明示硬上限");
        assert!(!prompt.contains("篇幅不限"), "修复①：无界指令清除");
        // 指令文本自带一处「[语料:文件名]/[记忆]」示例 → 实际行数 = sources 计数 + 1
        assert_eq!(count(prompt, "[语料:"), 16, "date 窗 15 席封顶（15 行+1 指令示例）");
        assert_eq!(count(prompt, "[记忆]"), 21, "记忆窗 20 条夹具全保（20 行+1 指令示例）");
        assert!(prompt.chars().count() < WIKI_MATERIAL_CHAR_CAP + 30_000,
            "prompt 总量有界（30000 兜底截断沿用）");
    }

    #[test]
    fn big_window_attempt2_halves_material_windows() {
        let _home = pin_home("half");
        let entity = "减半实体";
        seed_big_material(entity);
        let (base, sink) = fake_llm("减半轮正文。");
        write_llm_json(&base, "fake-wiki-half");
        let r = wiki_generate_attempt(entity, true, 2);
        assert!(r["fallback"].is_null(), "减半轮应成功: {r}");
        assert_eq!(r["sources"]["chunks"], 7, "修复③：语料窗 15→7");
        assert_eq!(r["sources"]["memories"], 15, "修复③：记忆窗 30→15");
        let prompt = req_body(&sink.join().unwrap())["messages"][1]["content"]
            .as_str().unwrap_or_default().to_string();
        assert_eq!(count(&prompt, "[语料:"), 8, "减半窗 7 行+1 指令示例");
        assert_eq!(count(&prompt, "[记忆]"), 16, "减半记忆窗 15 行+1 指令示例");
    }

    #[test]
    fn empty_content_reports_truncated_and_never_persists() {
        // 截断形态模拟：假 LLM 返回 200 + 空文本（顶格吃满无 text 块的观测表明形态同构）
        let _home = pin_home("trunc");
        let entity = "截断实体";
        seed_big_material(entity);
        let (base, sink) = fake_llm("");
        write_llm_json(&base, "fake-wiki-trunc");
        let r = wiki_generate_attempt(entity, true, 1);
        assert_eq!(r["fallback"], true, "空产出必须走 fallback 契约: {r}");
        assert_eq!(r["fail_reason"], "truncated", "修复④：截断形态如实归因");
        assert_eq!(r["sources"]["chunks"], 15, "fallback 预览仍报素材面");
        let wiki_file = std::path::Path::new(&data_file("wiki")).join(format!("{entity}.md"));
        assert!(!wiki_file.exists(), "失败产物不落盘（缓存会挡住后续轮次真实生成）");
        let body = req_body(&sink.join().unwrap());
        assert_eq!(body["max_tokens"], 6000, "失败形态同样收敛 max_tokens");
    }

    #[test]
    fn without_llm_reports_not_sent_and_never_persists() {
        let _home = pin_home("nollm");
        let entity = "无脑实体";
        seed_big_material(entity);
        let r = wiki_generate_attempt(entity, true, 1);
        assert_eq!(r["fallback"], true);
        assert_eq!(r["fail_reason"], "llm_not_sent", "未出网（无供应商）不误报生成失败");
        let wiki_file = std::path::Path::new(&data_file("wiki")).join(format!("{entity}.md"));
        assert!(!wiki_file.exists());
    }

    #[test]
    fn no_material_reports_no_material_reason() {
        let _home = pin_home("empty");
        // 零素材库：chunks/memories 表存在但为空
        let conn = Connection::open(kernel_db()).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS chunks(id INTEGER PRIMARY KEY, file TEXT,
                section TEXT DEFAULT '', type TEXT DEFAULT '', date TEXT DEFAULT '',
                text TEXT DEFAULT '', vector BLOB DEFAULT x'', alias_tokens TEXT DEFAULT '');
             CREATE TABLE IF NOT EXISTS memories(id INTEGER PRIMARY KEY, title TEXT,
                content TEXT DEFAULT '', vector BLOB DEFAULT x'', status TEXT DEFAULT 'active');")
            .unwrap();
        let r = wiki_generate_attempt("孤词", true, 1);
        assert!(r["error"].as_str().unwrap_or_default().contains("无相关素材"));
        assert_eq!(r["fail_reason"], "no_material", "修复④：素材缺失也有归因短码");
    }
}

// ═══ 增强项：提炼出口去重 ═══
#[cfg(test)]
mod exp_t1_distill_dedup_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 夹具：ST_HOME 钉到空临时目录（x2/t13 先例口径，粘性；Drop 只清目录）——gguf_path
    /// 落空，嵌入走「无模型 → 向量 None」降级；核心函数测试只用余弦无关的正文全同路径。
    struct Env {
        _g: std::sync::MutexGuard<'static, ()>,
        dir: std::path::PathBuf,
    }
    impl Env {
        fn new(tag: &str) -> Env {
            let g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let dir = std::env::temp_dir().join(format!("st_exp_t1_{tag}_{}", &uuid_v4()[..8]));
            std::fs::create_dir_all(&dir).unwrap();
            std::env::set_var("ST_HOME", dir.to_str().unwrap());
            Env { _g: g, dir }
        }
    }
    impl Drop for Env {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dir); }
    }

    /// 双库夹具（x2 同款列集）：真相源 memory.db 镜像 mc + 检索面 kernel.db 镜像 kc
    fn truth() -> Connection {
        let mc = Connection::open_in_memory().unwrap();
        mc.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT,
             type TEXT, importance REAL, labels TEXT, source_ref TEXT, created_at TEXT,
             status TEXT, owner TEXT, claim_status TEXT, space_id TEXT)").unwrap();
        mc
    }
    fn mirror() -> Connection {
        let kc = Connection::open_in_memory().unwrap();
        kc.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT,
             type TEXT, importance REAL, labels TEXT, status TEXT, vector BLOB,
             origin TEXT, space_id TEXT, rev INTEGER)").unwrap();
        kc
    }
    /// 既有活跃记忆（两库同落）：真相源带 source_ref，检索面带向量
    fn existing(mc: &Connection, kc: &Connection, id: &str, title: &str, content: &str, src: &str, v: Option<Vec<f32>>) {
        mc.execute(
            "INSERT INTO memories(id,title,content,type,importance,labels,source_ref,created_at,status,owner,claim_status,space_id)
             VALUES(?,?,?,'note',0.5,'',?,'2026-12-01T00:00:00+00:00','active','agent','unverified','default')",
            rusqlite::params![id, title, content, src]).unwrap();
        kc.execute(
            "INSERT INTO memories(id,title,content,type,importance,labels,status,vector,origin,space_id,rev)
             VALUES(?,?,?,'note',0.5,'','active',?,'agent','default',1)",
            rusqlite::params![id, title, content, v.as_ref().map(|x| vec_to_blob(x))]).unwrap();
    }
    fn cands(json: serde_json::Value) -> Option<serde_json::Value> { Some(json) }
    fn two_same() -> serde_json::Value {
        serde_json::json!([
            {"title": "结论甲", "content": "熔断规则：连续失败三次触发熔断", "value": "high"},
            {"title": "结论甲重述", "content": "熔断规则：连续失败三次触发熔断", "value": "high"},
        ])
    }
    fn count(c: &Connection, t: &str) -> i64 {
        c.query_row(&format!("SELECT COUNT(*) FROM {t}"), [], |r| r.get(0)).unwrap()
    }
    fn ex(id: &str, title: &str, content: &str, same_source: bool, v: Option<Vec<f32>>) -> DistillExisting {
        DistillExisting { id: id.into(), title: title.into(), content: content.into(), same_source, vec: v }
    }

    // ── 纯函数 distill_dedup_plan ──

    #[test]
    fn exp_t1_plan_in_call_exact_and_near_duplicate() {
        let c = vec![("甲".to_string(), "正文 一".to_string()), ("乙".to_string(), "正文\n一".to_string())];
        let p = distill_dedup_plan(&c, &[None, None], &[]);
        assert_eq!(p.keep, vec![0]);
        assert_eq!(p.dropped.len(), 1);
        assert_eq!((p.dropped[0].idx, p.dropped[0].kind), (1, DistillDupKind::Exact));
        assert_eq!(p.dropped[0].kept_id.as_deref(), Some("cand:0"), "同次调用内判重指向先保留的那条");

        let c2 = vec![("甲".to_string(), "正文一".to_string()), ("乙".to_string(), "正文二".to_string())];
        let p2 = distill_dedup_plan(&c2, &[Some(vec![1.0, 0.0]), Some(vec![1.0, 0.0])], &[]);
        assert_eq!(p2.keep, vec![0]);
        assert_eq!((p2.dropped[0].idx, p2.dropped[0].kind), (1, DistillDupKind::InCall));
        assert_eq!(p2.dropped[0].sim, Some(1.0));
        assert!(p2.similar.is_empty());
    }

    #[test]
    fn exp_t1_plan_exact_content_against_existing() {
        let c = vec![("新标题".to_string(), "已有 结论".to_string())];
        let e = vec![ex("m9", "旧标题", "已有\n  结论", false, None)];
        let p = distill_dedup_plan(&c, &[None], &e);
        assert!(p.keep.is_empty());
        assert_eq!(p.dropped[0].kind, DistillDupKind::Exact);
        assert_eq!(p.dropped[0].kept_id.as_deref(), Some("m9"));
    }

    #[test]
    fn exp_t1_plan_same_source_above_threshold_drops() {
        // 旧正文比候选长（不触发「更丰富」豁免）
        let c = vec![("网关双写".to_string(), "正文不同一".to_string())];
        let e = vec![ex("old1", "旧标题", "旧正文甲乙丙丁戊己庚辛壬癸", true, Some(vec![1.0, 0.0]))];
        let p = distill_dedup_plan(&c, &[Some(vec![1.0, 0.0])], &e);
        assert!(p.keep.is_empty(), "同来源 ≥ 阈值判重");
        assert_eq!(p.dropped[0].kind, DistillDupKind::SameSource);
        assert_eq!(p.dropped[0].kept_id.as_deref(), Some("old1"));
        assert!(p.similar.is_empty(), "判重的不再进 similar");
    }

    #[test]
    fn exp_t1_plan_same_source_but_richer_candidate_is_kept() {
        let old = "旧正文".repeat(10);
        let new = "旧正文".repeat(10) + "另附两条细节说明文字";
        let c = vec![("网关双写".to_string(), new.clone())];
        let e = vec![ex("old1", "旧标题", &old, true, Some(vec![1.0, 0.0]))];
        let p = distill_dedup_plan(&c, &[Some(vec![1.0, 0.0])], &e);
        assert_eq!(p.keep, vec![0], "候选明显更长（多带细节）→ 保留");
        assert!(p.dropped.is_empty());
        assert!(p.similar.is_empty(), "同来源的不进 similar");
    }

    #[test]
    fn exp_t1_plan_same_source_slightly_longer_still_drops() {
        let old = "旧正文".repeat(10);
        let new = format!("{old}补");
        assert!(new.chars().count() > old.chars().count(), "夹具：候选略长");
        let c = vec![("网关双写".to_string(), new)];
        let e = vec![ex("old1", "旧标题", &old, true, Some(vec![1.0, 0.0]))];
        let p = distill_dedup_plan(&c, &[Some(vec![1.0, 0.0])], &e);
        assert!(p.keep.is_empty(), "长得不到 15% → 仍判重丢弃");
        assert_eq!(p.dropped[0].kind, DistillDupKind::SameSource);
        assert!(distill_richer("a  b", " a"), "归一化后比长度（旧 1 字符，新 3 字符）");
        assert!(!distill_richer("aaaaaaaaaaa", "aaaaaaaaaa"), "10 字符 → 11 字符不足 15%");
        assert!(distill_richer("aaaaaaaaaaaa", "aaaaaaaaaa"), "10 字符 → 12 字符超过 15%");
        assert!(!distill_richer("abc", "   "), "旧正文为空不豁免");
    }

    #[test]
    fn exp_t1_plan_same_source_but_series_guard_keeps() {
        // 门控真实输出形态：标题带 ★ / · 前缀（两侧字形不同）
        let c = vec![("· 2026-08绘图笔记".to_string(), "八月的内容".to_string())];
        let e = vec![ex("p1", "★ 2026-07绘图笔记", "七月的内容", true, Some(vec![0.0, 1.0]))];
        let p = distill_dedup_plan(&c, &[Some(vec![0.0, 1.0])], &e);
        assert_eq!(p.keep, vec![0], "命中系列守卫不算重复");
        assert!(p.dropped.is_empty());
    }

    #[test]
    fn exp_t1_plan_series_guard_survives_gate_prefix() {
        // 只靠「日期开头」规则才命中的一对：去掉前缀后两边都以日期开头
        let (cand_title, old_title) = ("★ 2024-09绘图笔记", "★ 2025-09绘图与配色");
        let (na, nb) = (distill_strip_gate_prefix(cand_title), distill_strip_gate_prefix(old_title));
        assert_eq!((na, nb), ("2024-09绘图笔记", "2025-09绘图与配色"));
        assert_eq!(crate::memhealth::health_series_guard(na, nb), Some("周期性合集"), "夹具前提：去前缀后命中");
        let c = vec![(cand_title.to_string(), "九月的内容".to_string())];
        let e = vec![ex("p1", old_title, "次年九月的内容", true, Some(vec![0.0, 1.0]))];
        let p = distill_dedup_plan(&c, &[Some(vec![0.0, 1.0])], &e);
        assert_eq!(p.keep, vec![0], "同系列不同期不算重复（前缀不得废掉系列守卫）");
        assert!(p.dropped.is_empty());
        assert_eq!(distill_strip_gate_prefix("· 中价值标题"), "中价值标题");
        assert_eq!(distill_strip_gate_prefix("普通标题"), "普通标题");
    }

    #[test]
    fn exp_t1_plan_cross_source_goes_to_similar_only() {
        let c = vec![("网关双写".to_string(), "正文一".to_string())];
        let e = vec![ex("x1", "别家标题", "别家正文", false, Some(vec![0.96, 0.28]))];
        let p = distill_dedup_plan(&c, &[Some(vec![1.0, 0.0])], &e);
        assert_eq!(p.keep, vec![0], "跨来源只记录不丢弃");
        assert!(p.dropped.is_empty());
        assert_eq!(p.similar.len(), 1);
        assert_eq!(p.similar[0].idx, 0);
        assert_eq!(p.similar[0].other_id, "x1");
        assert!((p.similar[0].sim - 0.96).abs() < 1e-5);
    }

    #[test]
    fn exp_t1_plan_without_vector_never_drops_by_cosine() {
        let c = vec![("网关双写".to_string(), "正文一".to_string())];
        // 现有记忆无向量
        let e = vec![ex("old1", "旧标题", "旧正文", true, None)];
        let p = distill_dedup_plan(&c, &[Some(vec![1.0, 0.0])], &e);
        assert_eq!(p.keep, vec![0]);
        assert!(p.dropped.is_empty() && p.similar.is_empty());
        // 候选无向量
        let e2 = vec![ex("old2", "旧标题", "旧正文", true, Some(vec![1.0, 0.0]))];
        let p2 = distill_dedup_plan(&c, &[None], &e2);
        assert_eq!(p2.keep, vec![0]);
        assert!(p2.dropped.is_empty() && p2.similar.is_empty());
        // 同次调用内一方无向量：只做正文全同
        let c3 = vec![("甲".to_string(), "正文一".to_string()), ("乙".to_string(), "正文二".to_string())];
        let p3 = distill_dedup_plan(&c3, &[None, Some(vec![1.0, 0.0])], &[]);
        assert_eq!(p3.keep, vec![0, 1]);
    }

    #[test]
    fn exp_t1_plan_exactly_at_threshold_counts() {
        let a = vec![DISTILL_DUP_DROP, 0.0];
        let b = vec![1.0, 0.0];
        assert_eq!(cosine(&a, &b), DISTILL_DUP_DROP, "夹具向量点积恰等于阈值");
        let c = vec![("网关双写".to_string(), "正文一".to_string())];
        let p = distill_dedup_plan(&c, &[Some(a.clone())], &[ex("old1", "旧", "旧正文", true, Some(b))]);
        assert_eq!(p.dropped[0].kind, DistillDupKind::SameSource, "恰等于阈值算命中");
        // 阈值之下一点不算
        let p2 = distill_dedup_plan(&c, &[Some(vec![0.9699, 0.0])], &[ex("old1", "旧", "旧正文", true, Some(vec![1.0, 0.0]))]);
        assert_eq!(p2.keep, vec![0]);
        assert!(p2.similar.is_empty(), "similar 只记跨来源；同来源未到丢弃阈值的不记");
        // 同次调用内阈值同理
        let c3 = vec![("甲".to_string(), "正文一".to_string()), ("乙".to_string(), "正文二".to_string())];
        let p3 = distill_dedup_plan(&c3, &[Some(vec![DISTILL_IN_CALL_DUP, 0.0]), Some(vec![1.0, 0.0])], &[]);
        assert_eq!(p3.dropped[0].kind, DistillDupKind::InCall);
    }

    // ── 加载器 distill_existing_active（此前没有任何断言依赖）──

    #[test]
    fn exp_t1_loader_marks_same_source_and_decodes_vectors() {
        let mc = truth();
        let kc = mirror();
        existing(&mc, &kc, "s1", "同会话类", "正文甲", "lib-distill:2026-12-08-session-a.md",
            Some(vec![1.0, 0.5, -0.25]));
        existing(&mc, &kc, "c1", "提交类", "正文乙", "lib-distill:2026-03-04-gitlog-工单1.md", None);
        existing(&mc, &kc, "r1", "评审类", "正文丙", "lib-distill:2026-12-06-codereview-报告.md", None);
        existing(&mc, &kc, "g1", "非提炼来源", "正文丁", "git:commit-99", None);
        existing(&mc, &kc, "e1", "空来源", "正文戊", "", None);
        let load = |file: &str| distill_existing_active(&mc, &kc, file);
        let got = load("2026-12-09-session-b.md");
        assert_eq!(got.len(), 5);
        let flag = |g: &[DistillExisting], id: &str| g.iter().find(|e| e.id == id).map(|e| e.same_source);
        assert_eq!(flag(&got, "s1"), Some(true), "同类来源（session）");
        assert_eq!(flag(&got, "c1"), Some(false), "异类来源（commit）");
        assert_eq!(flag(&got, "r1"), Some(false), "异类来源（review）");
        assert_eq!(flag(&got, "g1"), Some(false), "非 lib-distill 来源");
        assert_eq!(flag(&got, "e1"), Some(false), "空 source_ref");
        let v = got.iter().find(|e| e.id == "s1").unwrap().vec.clone().unwrap();
        assert_eq!(v, vec![1.0, 0.5, -0.25], "向量 blob 解码后与写入一致");
        assert!(got.iter().find(|e| e.id == "c1").unwrap().vec.is_none(), "NULL 向量 → None");
        // other 类：同一文件才算同来源
        existing(&mc, &kc, "o1", "其它类同文件", "正文庚", "lib-distill:2026-10-01-notes-x.md", None);
        existing(&mc, &kc, "o2", "其它类异文件", "正文辛", "lib-distill:2026-10-02-notes-y.md", None);
        let got2 = load("2026-10-01-notes-x.md");
        assert_eq!((flag(&got2, "o1"), flag(&got2, "o2")), (Some(true), Some(false)));
    }

    #[test]
    fn exp_t1_loader_degrades_when_either_query_fails() {
        // 内核库查询失败 → 空清单
        let mc = truth();
        let kc = Connection::open_in_memory().unwrap();
        assert!(distill_existing_active(&mc, &kc, "f.md").is_empty());
        // 真相源查询失败 → 仍返回内核库行，来源一律按「不同来源」处理
        let mc2 = Connection::open_in_memory().unwrap();
        let kc2 = mirror();
        existing(&mc, &kc2, "z1", "t", "c", "lib-distill:2026-12-08-session-a.md", None);
        let got = distill_existing_active(&mc2, &kc2, "2026-12-08-session-a.md");
        assert_eq!(got.len(), 1, "真相源缺表不丢内核库行");
        assert_eq!(got[0].same_source, false, "取不到 source_ref → 不判同来源");
    }

    // ── 落账判定 distill_ledger_decision ──

    #[test]
    fn exp_t1_ledger_decision_matrix() {
        use DistillLedgerDecision::*;
        assert!(matches!(distill_ledger_decision(&serde_json::json!({"kept": 0, "gate_kept": 2, "dup_all": true})), RecordEmpty));
        assert!(matches!(distill_ledger_decision(&serde_json::json!({"kept": 0, "gate_kept": 0})), RecordEmpty));
        assert!(matches!(distill_ledger_decision(&serde_json::json!({"kept": 1, "gate_kept": 2})), ClearLedger));
        assert!(matches!(distill_ledger_decision(&serde_json::json!({"kept": 0, "gate_kept": 2})), None),
            "写库失败不落账");
        assert!(matches!(distill_ledger_decision(&serde_json::json!({"kept": 0, "gate_kept": 1, "dup_all": true, "llm_failed": true})), None),
            "模型失败不是零产出");
        assert!(matches!(distill_ledger_decision(&serde_json::json!({"kept": 1})), ClearLedger));
        assert!(matches!(distill_ledger_decision(&serde_json::json!({"kept": 0})), None),
            "无 gate_kept 键不落账（既有口径：键缺失不等于 0）");
        assert!(matches!(distill_ledger_decision(&serde_json::json!({"skipped": true})), None));
        assert!(matches!(distill_ledger_decision(&serde_json::json!({"error": "x"})), None));
    }

    // ── 核心函数 source_distill_core ──

    #[test]
    fn exp_t1_core_all_duplicates_zero_writes_and_ledger_keeps_original() {
        let _env = Env::new("all_dup");
        let mc = truth();
        let kc = mirror();
        existing(&mc, &kc, "m9", "旧标题", "熔断规则：连续失败三次触发熔断", "lib-distill:2026-12-08-session-a.md", None);
        let r = source_distill_core(&mc, &kc, "2026-12-09-session-b.md",
            cands(serde_json::json!([
                {"title": "熔断规则", "content": "熔断规则：连续失败三次触发熔断", "value": "high"},
                {"title": "熔断规则重述", "content": "熔断规则：连续失败三次触发熔断", "value": "medium"}])));
        assert_eq!(r["gate_kept"], serde_json::json!(2), "{r}");
        assert_eq!(r["kept"], serde_json::json!(0), "{r}");
        assert_eq!(r["ids"], serde_json::json!([]));
        assert_eq!(r["dropped_low"], serde_json::json!(0), "dropped_dup 不计入 dropped_low");
        assert_eq!(r["dropped_dup"], serde_json::json!(2), "{r}");
        assert_eq!(r["dup_all"], serde_json::json!(true), "{r}");
        assert_eq!(r["similar"], serde_json::json!([]));
        assert_eq!(count(&mc, "memories"), 1, "真相源零新增");
        assert_eq!(count(&kc, "memories"), 1, "检索面零新增");
        let rows: Vec<(String, String, String, String, Option<String>)> = kc
            .prepare("SELECT title, content, kind, COALESCE(kept_id,''), COALESCE(sim,'') FROM distill_dropped ORDER BY rowid")
            .unwrap().query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
            .unwrap().filter_map(row_ok).collect();
        assert_eq!(rows.len(), 2, "两条被丢弃候选都留账: {rows:?}");
        assert!(rows.iter().all(|(_, content, _, _, _)| content == "熔断规则：连续失败三次触发熔断"),
            "原文必须留: {rows:?}");
        assert_eq!(rows[0].2, "exact", "正文全同命中既有记忆");
        assert_eq!(rows[0].3, "m9");
    }

    #[test]
    fn exp_t1_core_in_call_duplicate_partial_keep() {
        let _env = Env::new("in_call");
        let mc = truth();
        let kc = mirror();
        let r = source_distill_core(&mc, &kc, "2026-12-09-session-b.md", cands(two_same()));
        assert_eq!(r["kept"], serde_json::json!(1), "{r}");
        assert_eq!(r["gate_kept"], serde_json::json!(2));
        assert_eq!(r["dropped_dup"], serde_json::json!(1));
        assert_eq!(r["dup_all"], serde_json::json!(false));
        let ids = r["ids"].as_array().unwrap();
        assert_eq!(ids.len(), 1, "kept 与 ids 口径不变");
        assert_eq!(count(&mc, "memories"), 1);
        assert_eq!(count(&kc, "memories"), 1);
        let kind: String = kc.query_row("SELECT kind FROM distill_dropped", [], |r| r.get(0)).unwrap();
        // 无模型时只做正文全同（正文全同优先于余弦），同次调用内全同也记 exact
        assert_eq!(kind, "exact");
        // 同次调用内的 kept_id 记保留那条候选的真实 mid（稳定 id，不是 cand:<下标>）
        let kept_id: String = kc.query_row("SELECT kept_id FROM distill_dropped", [], |r| r.get(0)).unwrap();
        assert_eq!(Some(kept_id.as_str()), ids[0].as_str(), "kept_id 须等于入库的 mid");
    }

    /// 候选与现有同来源记忆的余弦 ≥ 阈值 → 判重丢弃；异来源只进 similar。
    /// 嵌入注入版（source_distill_core_in）给候选定向值向量，现有记忆带向量 blob。
    #[test]
    fn exp_t1_core_drops_same_source_by_vector_cosine() {
        let _env = Env::new("cosine");
        let mc = truth();
        let kc = mirror();
        // 旧正文比候选长（不触发「更丰富」豁免）
        existing(&mc, &kc, "s1", "★ 网关双写原则", "旧正文一写得相当长相当长相当长相当长", "lib-distill:2026-12-08-session-a.md",
            Some(vec![1.0, 0.0]));
        // x1 与第二条候选同向（跨来源 → 只进 similar），与 s1 正交
        existing(&mc, &kc, "x1", "★ 别家主题", "别家正文", "lib-distill:2026-03-04-gitlog-工单1.md",
            Some(vec![0.0, 1.0]));
        let c = cands(serde_json::json!([
            {"title": "网关双写原则", "content": "同来源近重复正文", "value": "high"},
            {"title": "全新主题", "content": "跨来源近重复正文", "value": "medium"}]));
        let inject = |_: &[String]| vec![Some(vec![1.0, 0.0]), Some(vec![0.0, 1.0])];
        let r = source_distill_core_in(&mc, &kc, "2026-12-09-session-b.md", c, inject);
        assert_eq!(r["kept"], serde_json::json!(1), "{r}");
        assert_eq!(r["dropped_dup"], serde_json::json!(1));
        assert_eq!(r["dup_all"], serde_json::json!(false));
        let rows: Vec<(String, String, f64)> = kc.prepare(
            "SELECT content, kind, COALESCE(sim,-1) FROM distill_dropped").unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().filter_map(row_ok).collect();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].1, "same_source");
        assert!((rows[0].2 - 1.0).abs() < 1e-6);
        let sim = r["similar"].as_array().unwrap();
        assert_eq!(sim.len(), 1, "跨来源只记录: {r}");
        assert_eq!(sim[0]["other_id"], serde_json::json!("x1"));
        let new_content: String = mc.query_row(
            "SELECT content FROM memories WHERE source_ref='lib-distill:2026-12-09-session-b.md'", [], |r| r.get(0)).unwrap();
        assert_eq!(new_content, "跨来源近重复正文", "入库的是跨来源那条");
    }

    // ── 批链落账 ──

    fn batch_fx(tag: &str) -> (Env, Connection) {
        let env = Env::new(tag);
        let conn = Connection::open(env.dir.join("kernel.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS chunks(
               id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT,
               text TEXT, vector BLOB, vector_i8 BLOB, origin TEXT NOT NULL DEFAULT 'python');
             CREATE TABLE IF NOT EXISTS llm_usage(
               ts TEXT, tokens_in INTEGER, tokens_out INTEGER, source TEXT, purpose TEXT,
               run_id TEXT DEFAULT '', channel TEXT DEFAULT 'interactive');").unwrap();
        Connection::open(env.dir.join("memory.db")).unwrap().execute_batch(
            "CREATE TABLE IF NOT EXISTS memories(
               id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL DEFAULT 0.5, labels TEXT DEFAULT '', source_ref TEXT DEFAULT '',
               created_at TEXT DEFAULT '', status TEXT DEFAULT 'active', owner TEXT DEFAULT 'shared',
               claim_status TEXT DEFAULT 'asserted', space_id TEXT NOT NULL DEFAULT 'default');").unwrap();
        conn.execute("INSERT INTO chunks(file,section,type,date,text) VALUES('d1.md','s','','2026-12-11','正文')", []).unwrap();
        (env, conn)
    }

    #[test]
    fn exp_t1_batch_dup_all_records_empty_ledger() {
        let (_env, conn) = batch_fx("dup_all");
        let called = std::cell::RefCell::new(0usize);
        let out = source_distill_batch_at(|_f| {
            *called.borrow_mut() += 1;
            serde_json::json!({"kept": 0, "gate_kept": 2, "dropped_dup": 2, "dup_all": true})
        }, 1, "2026-12-14T03:07:00+00:00");
        assert_eq!(*called.borrow(), 1, "{out}");
        assert_eq!(out["ledger"]["empty"], serde_json::json!(1), "候选全被判重 → 落账: {out}");
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM distill_ledger WHERE file='d1.md'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
        // 下一轮不再重选
        let out2 = source_distill_batch_at(|_f| serde_json::json!({"kept": 0, "gate_kept": 1, "dup_all": true}),
            1, "2026-12-14T04:07:00+00:00");
        assert_eq!(out2["note"], serde_json::json!("无待提炼源"), "{out2}");
    }

    #[test]
    fn exp_t1_batch_write_failure_not_recorded_and_kept_clears_ledger() {
        let (_env, conn) = batch_fx("ledger_mix");
        let called = std::cell::RefCell::new(0usize);
        let out = source_distill_batch_at(|_f| {
            *called.borrow_mut() += 1;
            serde_json::json!({"kept": 0, "gate_kept": 1, "dropped_dup": 0})
        }, 1, "2026-12-14T03:07:00+00:00");
        assert_eq!(*called.borrow(), 1, "{out}");
        assert_eq!(out["ledger"]["empty"], serde_json::json!(0), "写库失败不落账: {out}");
        let n = || conn.query_row("SELECT COUNT(*) FROM distill_ledger", [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(n(), 0);
        // kept>0 → 清账本行（sig 不一致的陈旧行，入选后才清）
        conn.execute("INSERT INTO distill_ledger(file,sig,fails,retry_after,tried_at) VALUES('d1.md','stale',0,'','')", []).unwrap();
        let _ = source_distill_batch_at(|_f| serde_json::json!({"kept": 1, "gate_kept": 1}),
            1, "2026-12-14T03:08:00+00:00");
        assert_eq!(n(), 0, "kept>0 清账本");
    }

    #[test]
    fn exp_t1_batch_excludes_crystal_chunks() {
        let (_env, conn) = batch_fx("crystal");
        conn.execute("INSERT INTO chunks(file,section,type,date,text) VALUES('2026-12-06-shutong-crystal-x.md','s','crystal','2026-12-06','结晶回炉')", []).unwrap();
        let called = std::cell::RefCell::new(vec![]);
        let out = source_distill_batch_with(|f| {
            called.borrow_mut().push(f.to_string());
            serde_json::json!({"kept": 1})
        });
        assert_eq!(*called.borrow(), vec!["d1.md".to_string()], "结晶语料不入选: {:?}", called.borrow());
        assert_eq!(out["distilled"], serde_json::json!(1));
    }

    // ── 增强项（收窄版，）：提炼出口带类型 ──
    // 断言靠 DISTILL_CLASSIFY_TEST_HOOK 注入定值分类结果，不调模型。
    fn cls(id: &str, raw: &str, conf: f32, failed: bool) -> crate::api_mem::ClassifyItem {
        crate::api_mem::ClassifyItem { id: id.into(), raw_type: raw.into(), confidence: conf, failed, module: String::new() }
    }
    /// 注入分类结果：按 id（= 候选下标）回显
    fn hook(items: Vec<crate::api_mem::ClassifyItem>) {
        DISTILL_CLASSIFY_TEST_HOOK.with(|h| *h.borrow_mut() = Some(Box::new(
            move |notes: &[(String, String, String)]| notes.iter()
                .filter_map(|n| items.iter().find(|it| it.id == n.0).cloned()).collect())));
    }
    fn unhook() { DISTILL_CLASSIFY_TEST_HOOK.with(|h| *h.borrow_mut() = None); }
    /// 三个候选（价值门控每个文件最多放行 3 条）
    fn three() -> Option<serde_json::Value> {
        cands(serde_json::json!([
            {"title": "规则甲", "content": "甲的稳定口径正文", "value": "high"},
            {"title": "观察乙", "content": "乙的变更流水正文", "value": "high"},
            {"title": "教训丙", "content": "丙的教训正文", "value": "high"}]))
    }
    fn unit(i: usize) -> Vec<f32> { (0..4).map(|j| if i == j { 1.0 } else { 0.0 }).collect() }
    fn ortho(_: &[String]) -> Vec<Option<Vec<f32>>> { (0..3).map(|i| Some(unit(i))).collect() }
    fn truth_with_grounding() -> Connection {
        let mc = truth();
        mc.execute_batch("ALTER TABLE memories ADD COLUMN source_grounding TEXT;").unwrap();
        mc
    }
    /// (类型, 出处, 重要性, 标签)
    fn row(c: &Connection, title: &str) -> (String, Option<String>, f64, String) {
        // 入库标题带价值前缀（high → "★ "）
        c.query_row("SELECT COALESCE(type,''), source_grounding, COALESCE(importance,0.0), COALESCE(labels,'')
            FROM memories WHERE title=?", [format!("★ {title}")],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap()
    }

    /// 置信度 ≥ 0.9 且在七类内的定型并写出处；不到门槛的留 note 且不碰出处列。
    #[test]
    fn exp_t6_core_types_only_confident_closed_set() {
        let _env = Env::new("t6conf");
        let mc = truth_with_grounding();
        let kc = mirror();
        hook(vec![cls("0", "fact", 0.95, false), cls("1", "context", 0.80, false),
                  cls("2", "lesson", 0.97, false)]);
        let r = source_distill_core_in(&mc, &kc, "t6a.md", three(), ortho);
        unhook();
        assert_eq!((r["kept"].as_u64(), r["typed"].as_u64(), r["mirror_failed"].as_u64()),
            (Some(3), Some(2), Some(0)), "{r}");
        let (t, g, imp, labels) = row(&mc, "规则甲");
        assert_eq!(t, "fact");
        assert_eq!(g.as_deref(), Some("提炼出口分类（置信度 0.95；lib-distill:t6a.md）"), "定型要写出处");
        assert_eq!((imp, labels.as_str()), (0.5, "来源提炼"), "重要性与标签不动");
        let (t, g, _, _) = row(&mc, "教训丙");
        assert_eq!((t.as_str(), g.as_deref()),
            ("lesson", Some("提炼出口分类（置信度 0.97；lib-distill:t6a.md）")));
        let (t, g, _, _) = row(&mc, "观察乙");
        assert_eq!((t.as_str(), g.as_deref()), ("note", None), "置信度不到门槛：观察乙");
        for title in ["规则甲", "观察乙", "教训丙"] {
            let q = "SELECT COALESCE(type,'') FROM memories WHERE title=?";
            let mt: String = kc.query_row(q, [format!("★ {title}")], |x| x.get(0)).unwrap();
            let tt: String = mc.query_row(q, [format!("★ {title}")], |x| x.get(0)).unwrap();
            assert_eq!(mt, tt, "镜像与真相源类型一致：{title}");
        }
        let grounded: i64 = mc.query_row("SELECT COUNT(*) FROM memories WHERE source_grounding IS NOT NULL",
            [], |x| x.get(0)).unwrap();
        assert_eq!(grounded, 2, "只有定了型的两条写了出处");
    }

    /// 分类器没给结果（没配置模型 / 整批调用失败）→ 全部照旧是 note，入库不受影响。
    #[test]
    fn exp_t6_core_without_classifier_everything_stays_note() {
        let _env = Env::new("t6none");
        let mc = truth_with_grounding();
        let kc = mirror();
        let r = source_distill_core_in(&mc, &kc, "t6b.md", three(), ortho);
        assert_eq!((r["kept"].as_u64(), r["typed"].as_u64(), r["mirror_failed"].as_u64()),
            (Some(3), Some(0), Some(0)), "{r}");
        hook(vec![cls("0", "", 0.0, true), cls("1", "", 0.0, true), cls("2", "fact", 0.99, true)]);
        let (mc2, kc2) = (truth_with_grounding(), mirror());
        let r = source_distill_core_in(&mc2, &kc2, "t6c.md", three(), ortho);
        unhook();
        assert_eq!((r["kept"].as_u64(), r["typed"].as_u64()), (Some(3), Some(0)), "{r}");
        let notes: i64 = mc2.query_row("SELECT COUNT(*) FROM memories WHERE type='note'", [], |x| x.get(0)).unwrap();
        assert_eq!(notes, 3);
        let grounded: i64 = mc2.query_row("SELECT COUNT(*) FROM memories WHERE source_grounding IS NOT NULL",
            [], |x| x.get(0)).unwrap();
        assert_eq!(grounded, 0);
    }

    /// 镜像写失败不再吞掉：计数随结果回传，真相源照落。
    #[test]
    fn exp_t6_core_mirror_write_failure_is_reported() {
        let _env = Env::new("t6mirror");
        let mc = truth();
        let kc = Connection::open_in_memory().unwrap();
        // 缺 rev 列 → 镜像 INSERT 必失败
        kc.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
             importance REAL, labels TEXT, status TEXT, vector BLOB, origin TEXT, space_id TEXT)").unwrap();
        let r = source_distill_core_in(&mc, &kc, "t6d.md", three(), ortho);
        assert_eq!((r["kept"].as_u64(), r["mirror_failed"].as_u64()), (Some(3), Some(3)), "{r}");
        assert_eq!(count(&mc, "memories"), 3, "真相源照落");
    }

    /// 闭集外的类型、不到门槛的，即便模型很自信也留 note。
    #[test]
    fn exp_t6_core_closed_set_out_stays_note() {
        let _env = Env::new("t6closed");
        let mc = truth_with_grounding();
        let kc = mirror();
        hook(vec![cls("0", "note", 0.99, false), cls("1", "insight", 0.95, false), cls("2", "fact", 0.899, false)]);
        let r = source_distill_core_in(&mc, &kc, "t6f.md", three(), ortho);
        unhook();
        assert_eq!((r["kept"].as_u64(), r["typed"].as_u64()), (Some(3), Some(0)), "{r}");
        let notes: i64 = mc.query_row("SELECT COUNT(*) FROM memories WHERE type='note'", [], |x| x.get(0)).unwrap();
        assert_eq!(notes, 3);
    }

    /// 只给过了门控与判重的候选分类：被判重丢弃的不送分类器。
    #[test]
    fn exp_t6_core_only_kept_candidates_are_classified() {
        let _env = Env::new("t6kept");
        let mc = truth_with_grounding();
        let kc = mirror();
        // 与第 2 条候选同来源、同向（余弦 1）→ 判重丢弃；旧正文更长，不触发「更丰富」豁免
        existing(&mc, &kc, "s1", "既有", "既有同来源正文写得更长更长更长更长更长更长",
            "lib-distill:2026-12-08-session-a.md", Some(unit(1)));
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        let sink = seen.clone();
        DISTILL_CLASSIFY_TEST_HOOK.with(|h| *h.borrow_mut() = Some(Box::new(move |notes| {
            *sink.borrow_mut() = notes.iter().map(|n| n.0.clone()).collect();
            Vec::new()
        })));
        // 目标文件是会话快照：与既有那条同类别（kind:session）→ 判同来源；文件名不同，不触发「已提炼过」的跳过
        let r = source_distill_core_in(&mc, &kc, "2026-12-09-session-b.md", three(), ortho);
        unhook();
        assert_eq!((r["dropped_dup"].as_u64(), r["kept"].as_u64()), (Some(1), Some(2)), "{r}");
        assert_eq!(*seen.borrow(), vec!["0".to_string(), "2".to_string()],
            "被判重丢弃的候选不送分类器");
    }
}
