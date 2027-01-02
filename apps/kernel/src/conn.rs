// ═══ 结构重构 自 kernel 单体按横幅分区搬移（保持原有行为）═══
// 模块：conn
// 去 `use crate:*;` 过渡 glob，显式导入真实引用项（依赖：根/agent/alias/
// kg/obs/util 六处；路由处理器用 axum:Json——预导入的 Html 为死代码一并清退）
// obs 存储引导族并入（KERNEL_DB/kernel_db/merge_side_dbs_into_kernel/chunks_ensure_*/
// init_empty_storage）；conn→agent 反向边断边（device_id/llm_chat_as/remember_core_src
// 三符号迁出落位 bootstrap/llm/ingest，对 agent 的依赖解除）
use crate::{Connection, Path, gguf_path, integrations_refresh};
use crate::alias::repo_root;
use crate::bootstrap::device_id;
use crate::ingest::remember_core_src;
use crate::llm::llm_chat_as;
use crate::util::now_utc;
use crate::kg::detect_communities;
use crate::log::log_event;
use crate::obs::{Embedder, blob_to_vec, cosine, embed_query_shared, shared_embedder, uuid_v4, vec_to_blob};
use crate::queue::{corpus_inbox_dir, init_run_schema, kg_ensure_union_schema, kg_merge_entities_into_kernel};
use crate::util::{mem_db, qr_noise, row_ok};
use axum::Json;


// ═══ D21 tranche 2：wiki topics 投影 / 自定义标签 / export zip ═══
/// 标签令牌解析（逗号分隔，去空白去空）
pub(crate) fn label_tokens(labels: &str) -> Vec<String> {
    labels.split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect()
}

/// 单条 labels 串内的标签改名（精确令牌匹配，非子串替换）
pub(crate) fn rename_label_tokens(labels: &str, from: &str, to: &str) -> String {
    label_tokens(labels).iter().map(|t| if t == from { to } else { t }).collect::<Vec<_>>().join(",")
}

/// 主题 label 可读性纯函数：实体名是否适合直接做主题展示名。
/// 图谱实体名部分来自会话/文件哈希（如 cafe2002、beef3003 等样式），
/// 直取社区中心名当 label 观感差——label 选取时优先让位可读名。
/// 不可读：空串；含路径分隔符（/ 或 \）；纯数字（工单号样式）；纯 hex 样式
/// （^[0-9a-f]{6,}$ 大小写不敏感——6 位起才按哈希前缀处理：5 位短串如
/// added/faced 可能恰为真实英文词，不误伤；常见哈希样式实体名均 ≥8 位）
/// 可读：其余含字母字符（char:is_alphabetic 统一覆盖 CJK 与拉丁字母词，
/// 如「索引」「index-worker-node」「Hub」——至此已排除纯 hex）
pub(crate) fn entity_label_readable(name: &str) -> bool {
    if name.is_empty() { return false; }
    if name.contains('/') || name.contains('\\') { return false; }
    if name.chars().all(|c| c.is_ascii_digit()) { return false; }
    if name.len() >= 6 && name.chars().all(|c| c.is_ascii_hexdigit()) { return false; }
    name.chars().any(char::is_alphabetic)
}

/// hubs 内 label 优选：首个可读实体名优先；hubs 无可读（29 个全机器名社区的
/// 观感病灶）时扩展到排序后成员列表取首个可读——
/// 成员序用与 topic id 相同的 key.sort 字典序，确定性可测；成员全不可读才
/// 回退 hubs 首位（现状不变），hubs 空回退 key[0]（旧逻辑兜底保留）。
/// （已确认）：机器名节点已不入社区（kg detect_
/// communities 构图排除），「hubs 全机器名」与「成员全不可读」两分支经
/// rebuild 面理论上不再触发——函数与分支防御性保留，纯函数矩阵测试仍覆盖。
pub(crate) fn pick_topic_label(hubs: &[String], members_sorted: &[String], fallback: &str) -> String {
    hubs.iter().find(|h| entity_label_readable(h.as_str())).cloned()
        .unwrap_or_else(|| {
            members_sorted.iter().find(|m| entity_label_readable(m.as_str())).cloned()
                .unwrap_or_else(|| hubs.first().cloned().unwrap_or_else(|| fallback.to_string()))
        })
}

/// wiki topics：确定性图谱投影——社区检测(规则版标签传播)派生主题；
/// topic id = sha256(排序后成员) 前 10 位（T13-L3：实为 Sha256，原注释误标 sha1），
/// 同成员集重建幂等（不产生重复主题）。
pub(crate) fn wiki_topics_rebuild() -> serde_json::Value {
    let conn = Connection::open(&kernel_db()).expect("kernel.db");
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS wiki_topics(
           id TEXT PRIMARY KEY, label TEXT NOT NULL, size INTEGER NOT NULL,
           rebuilt_at TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS wiki_topic_members(
           topic_id TEXT NOT NULL, entity_name TEXT NOT NULL, PRIMARY KEY(topic_id, entity_name));").ok();
    // AI 摘要列（解锁批）：已有摘要按 topic id 保留，重建不丢
    let has_sum: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('wiki_topics') WHERE name='summary'",
        [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    if has_sum == 0 { conn.execute_batch(
        "ALTER TABLE wiki_topics ADD COLUMN summary TEXT NOT NULL DEFAULT '';").ok(); }
    let mut old_sums = std::collections::HashMap::new();
    { if let Ok(mut st) = conn.prepare("SELECT id,summary FROM wiki_topics WHERE summary!=''") {
        if let Ok(rows) = st.query_map([], |r| Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?))) {
            for (id, sum) in rows.filter_map(row_ok) { old_sums.insert(id, sum); }
        } } }
    let communities = detect_communities();
    // 全量确定性投影：先清旧成员/主题，避免社区变化后残留幽灵主题。
    // 清双表+逐条 INSERT 包进单事务（unchecked_transaction 支持
    // &Connection）——中途任一语句失败/进程崩溃整体回滚，不再留「成员表已清、主题表
    // 未写完」的半投影态（幽灵主题/成员缺失）；早退路径 drop tx 即回滚。
    let tx = match conn.unchecked_transaction() {
        Ok(t) => t,
        Err(e) => {
            log_event("warn", "db-write", &format!("wiki_topics_rebuild 开事务失败: {e}"));
            return serde_json::json!({"ok": false, "error": e.to_string()});
        }
    };
    if let Err(e) = tx.execute("DELETE FROM wiki_topic_members", []) {
        log_event("warn", "db-write", &format!("wiki_topics_rebuild 清成员表失败: {e}"));
        return serde_json::json!({"ok": false, "error": e.to_string()});
    }
    if let Err(e) = tx.execute("DELETE FROM wiki_topics", []) {
        log_event("warn", "db-write", &format!("wiki_topics_rebuild 清主题表失败: {e}"));
        return serde_json::json!({"ok": false, "error": e.to_string()});
    }
    let mut created = 0usize;
    for c in &communities {
        let members: Vec<String> = c["members"].as_array().map(|a| a.iter()
            .filter_map(|v| v.as_str()).map(String::from).collect::<Vec<_>>()).unwrap_or_default();
        let hubs: Vec<String> = c["hubs"].as_array().map(|a| a.iter()
            .filter_map(|v| v.as_str()).map(String::from).collect::<Vec<_>>()).unwrap_or_default();
        if members.is_empty() { continue; }
        let mut key = members.clone();
        key.sort();
        use sha2::{Digest, Sha256};
        let mut d = Sha256::new();
        for m in &key { d.update(m.as_bytes()); d.update(b"|"); }
        let id = format!("topic_{:x}", d.finalize())[..16].to_string();
        // label = hubs 内首个可读实体名（观感优选：哈希样式中心名让位），确定性；
        // hubs 无可读时扩展到排序成员（与 topic id 同 key.sort 序）取首个可读
        // （迭代：29 个全机器名 hub 社区取可读成员名），全不可读回退 hubs
        // 之首（现状不变），hubs 空回退 key[0]。后机器名节点
        // 已不入社区（kg detect_communities 构图排除），上述让位/回退分支转防御保留。
        // 摘要联动（owner 已知情观感重于摘要）：topic id=成员哈希，机器名社区消失
        // 后其旧 id 摘要随全量投影清空自然退役；可读社区成员若因桥接形态变化，
        // id 变则旧摘要不接续（old_sums 按 id 保留，成员集不变者无损）
        let label = pick_topic_label(&hubs, &key, &key[0]);
        let summary = old_sums.get(&id).cloned().unwrap_or_default();
        if let Err(e) = tx.execute(
            "INSERT INTO wiki_topics(id,label,size,rebuilt_at,summary) VALUES(?,?,?,datetime('now'),?)
             ON CONFLICT(id) DO UPDATE SET label=excluded.label,size=excluded.size,
               rebuilt_at=excluded.rebuilt_at,summary=excluded.summary",
            rusqlite::params![id, label, c["size"].as_i64().unwrap_or(0), summary]) {
            log_event("warn", "db-write", &format!("wiki_topics_rebuild 写主题 {id} 失败: {e}"));
            return serde_json::json!({"ok": false, "error": e.to_string()});
        }
        for m in &members {
            if let Err(e) = tx.execute("INSERT OR IGNORE INTO wiki_topic_members(topic_id,entity_name) VALUES(?,?)",
                rusqlite::params![id, m]) {
                log_event("warn", "db-write", &format!("wiki_topics_rebuild 写成员 {id}/{m} 失败: {e}"));
                return serde_json::json!({"ok": false, "error": e.to_string()});
            }
        }
        created += 1;
    }
    if let Err(e) = tx.commit() {
        log_event("warn", "db-write", &format!("wiki_topics_rebuild 提交失败: {e}"));
        return serde_json::json!({"ok": false, "error": e.to_string()});
    }
    serde_json::json!({"ok": true, "communities": communities.len(), "topics": created,
        "topic_count": created})
}

// R：主题清单为跨空间全局层——wiki topics 是全库
// 图谱社区确定性投影（成员跨空间实体名直接入清单，受限身份实测取回
// BETA-TOPIC-ENTITY）。与 /api/ontology 摘白名单同款收口：identity_api_allowed
// GET 白名单同步摘除 "/api/v2/wiki/topics"（auth.rs），本 handler 级守卫为双保险
//（防未来误放行，ontology_api 先例）。root/本机（identity_principal_of=None）
// 保持原有行为（兼容锚）。
pub(crate) async fn wiki_topics_list_api(headers: axum::http::HeaderMap, uri: axum::http::Uri)
    -> axum::response::Response {
    use axum::response::IntoResponse;
    if crate::auth::identity_principal_of(&headers, &uri).is_some() {
        return (axum::http::StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error":
                "主题清单为跨空间全局层，身份 key 不可用，请用本机/root 形态"}))).into_response();
    }
    Json(wiki_topics_list()).into_response()
}
pub(crate) async fn wiki_topics_rebuild_api() -> Json<serde_json::Value> { Json(wiki_topics_rebuild()) }

// 解锁批：wiki topics AI 摘要——按批（默认 10）补缺，成员名单+图谱上下文喂 LLM；已有摘要不重算
pub(crate) async fn wiki_topics_summarize_api(Json(body): Json<serde_json::Value>) -> axum::response::Response {
    use axum::response::IntoResponse;
    let limit = body["limit"].as_u64().unwrap_or(10).clamp(1, 20) as i64;
    let conn = match Connection::open(&kernel_db()) { Ok(c) => c,
        Err(e) => return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": e.to_string()}))).into_response() };
    let has_sum: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('wiki_topics') WHERE name='summary'",
        [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    if has_sum == 0 { let _ = conn.execute_batch(
        "ALTER TABLE wiki_topics ADD COLUMN summary TEXT NOT NULL DEFAULT '';"); }
    let pending: Vec<(String, String)> = {
        let mut out = vec![];
        if let Ok(mut st) = conn.prepare(
            "SELECT t.id,t.label FROM wiki_topics t WHERE t.summary='' ORDER BY t.size DESC LIMIT ?") {
            if let Ok(rows) = st.query_map([limit], |r| Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?))) {
                out.extend(rows.filter_map(row_ok));
            } }
        out
    };
    let mut summarized = 0usize;
    for (tid, label) in &pending {
        // 成员名单（截 40 个防超长）+ 中心实体
        let members: Vec<String> = {
            let mut out = vec![];
            if let Ok(mut st) = conn.prepare(
                "SELECT entity_name FROM wiki_topic_members WHERE topic_id=? ORDER BY entity_name LIMIT 40") {
                if let Ok(rows) = st.query_map([tid], |r| r.get::<_,String>(0)) { out.extend(rows.filter_map(row_ok)); }
            }
            out
        };
        if members.is_empty() { continue; }
        let prompt = format!("主题中心：{label}\n成员实体（{}个）：{}\n\n用两三句中文概括这组实体的共同主题与业务含义。",
            members.len(), members.join("、"));
        let Some(sum) = llm_chat_as(
            "你是知识图谱主题摘要器。只输出摘要正文（≤120字），不要标题、不要列表、不要解释。", &prompt, 500, "wiki_topic_summary") else { break; };
        let sum: String = sum.trim().trim_matches('"').chars().take(300).collect();
        if conn.execute("UPDATE wiki_topics SET summary=? WHERE id=?",
            rusqlite::params![sum, tid]).unwrap_or(0) > 0 { summarized += 1; }
    }
    let remaining: i64 = conn.query_row("SELECT COUNT(*) FROM wiki_topics WHERE summary=''",
        [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    Json(serde_json::json!({"ok": true, "summarized": summarized, "remaining": remaining})).into_response()
}

// 解锁批：source ask——就单个语料源提问；块级向量检索锚定 + 云 LLM 有据回答（无据明说）
pub(crate) async fn source_ask_api(axum::extract::Path(file): axum::extract::Path<String>,
    Json(body): Json<serde_json::Value>) -> axum::response::Response {
    use axum::response::IntoResponse;
    let question = body["question"].as_str().unwrap_or_default().trim().to_string();
    if question.is_empty() || question.chars().count() > 500 {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "question 必填（≤500 字）"}))).into_response();
    }
    if !Path::new(&gguf_path()).exists() {
        return (axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"error": "检索模型不可用"}))).into_response();
    }
    let conn = match Connection::open(&kernel_db()) { Ok(c) => c,
        Err(e) => return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": e.to_string()}))).into_response() };
    let rows: Vec<(String, String, String, Option<Vec<u8>>)> = {
        let mut out = vec![];
        if let Ok(mut st) = conn.prepare("SELECT id,section,text,vector FROM chunks WHERE file=?") {
            // chunks.id 是 INTEGER PRIMARY KEY，按 String 取会逐行报错被 flatten 丢弃
            if let Ok(rs) = st.query_map([&file], |r| Ok((
                r.get::<_,i64>(0)?.to_string(), r.get::<_,String>(1)?,
                r.get::<_,String>(2)?, r.get::<_,Option<Vec<u8>>>(3)?))) {
                out.extend(rs.filter_map(row_ok));
            }
        }
        out
    };
    if rows.is_empty() {
        return (axum::http::StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "该源无入库块——先重解析"}))).into_response();
    }
    let qv = embed_query_shared(&question);
    let mut scored: Vec<(f32, String, String, String)> = vec![];
    for (id, section, text, blob) in &rows {
        let sem = blob.as_ref().map(|b| cosine(&qv, &blob_to_vec(b))).unwrap_or(0.0);
        let lex = if text.to_lowercase().contains(&question.to_lowercase()) { 0.2 } else { 0.0 };
        scored.push((sem + lex, id.clone(), section.clone(), text.clone()));
    }
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let top: Vec<&(f32, String, String, String)> = scored.iter().take(6).collect();
    let mut ctx = String::new();
    for (i, (sc, _id, section, text)) in top.iter().enumerate() {
        ctx.push_str(&format!("\n[块{}]（{} · 相关度 {:.2}）\n{}\n",
            i + 1, section, sc, text.chars().take(800).collect::<String>()));
    }
    let prompt = format!("问题：{question}\n\n资料片段：{ctx}\n\n只依据资料片段回答；引用形如[块N]；资料未覆盖时明确说明「该资料未覆盖此问题」。");
    let Some(answer) = llm_chat_as(
        "你是资料问答器。回答简洁（≤300字），只依据给定资料片段，逐点引用[块N]。", &prompt, 1500, "source_ask") else {
        return (axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"error": "LLM 不可用"}))).into_response();
    };
    let cited: Vec<serde_json::Value> = top.iter().enumerate().map(|(i, (sc, id, section, text))| {
        serde_json::json!({"n": i + 1, "id": id, "section": section,
            "excerpt": text.chars().take(120).collect::<String>(), "score": (sc*100.0).round()/100.0})
    }).collect();
    Json(serde_json::json!({"answer": answer.trim(), "cited": cited, "chunks_used": cited.len()})).into_response()
}
pub(crate) async fn labels_list_api() -> Json<serde_json::Value> {
    let m = mem_db();
    let mut counts: std::collections::BTreeMap<String, i64> = std::collections::BTreeMap::new();
    if let Ok(mut st) = m.prepare("SELECT labels FROM memories WHERE status='active' AND labels!=''") {
        for r in st.query_map([], |r| r.get::<_, String>(0)).unwrap().filter_map(row_ok) {
            for t in label_tokens(&r) { *counts.entry(t).or_insert(0) += 1; }
        }
    }
    let labels: Vec<serde_json::Value> = counts.into_iter()
        .map(|(label, count)| serde_json::json!({"label": label, "count": count})).collect();
    Json(serde_json::json!({"labels": labels, "count": labels.len()}))
}
pub(crate) async fn labels_rename_api(
    Json(body): Json<serde_json::Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let from = body["from"].as_str().unwrap_or_default().trim().to_string();
    let to = body["to"].as_str().unwrap_or_default().trim().to_string();
    if from.is_empty() || to.is_empty() {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "from/to 必填"}))).into_response();
    }
    let m = mem_db();
    let rows: Vec<(String, String)> = m.prepare(
        "SELECT id,labels FROM memories WHERE status='active' AND labels LIKE ?1")
        .and_then(|mut st| st.query_map([format!("%{from}%")],
            |r| Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?))).map(|x| x.filter_map(row_ok).collect()))
        .unwrap_or_default();
    let mut changed = 0usize;
    for (id, labels) in rows {
        if label_tokens(&labels).iter().any(|t| t == &from) {
            let next = rename_label_tokens(&labels, &from, &to);
            if m.execute("UPDATE memories SET labels=? WHERE id=?",
                rusqlite::params![next, id]).unwrap_or(0) > 0 { changed += 1; }
        }
    }
    (axum::http::StatusCode::OK, Json(serde_json::json!({"ok": true, "renamed": changed, "from": from, "to": to}))).into_response()
}
pub(crate) fn wiki_topics_list() -> serde_json::Value {
    let conn = Connection::open(&kernel_db()).expect("kernel.db");
    // 旧表补列（list 子查询依赖 summary；rebuild 前的库可能没有）
    let has_sum: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('wiki_topics') WHERE name='summary'",
        [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    if has_sum == 0 { conn.execute_batch(
        "ALTER TABLE wiki_topics ADD COLUMN summary TEXT NOT NULL DEFAULT '';").ok(); }
    let mut topics = vec![];
    if let Ok(mut st) = conn.prepare(
        "SELECT t.id,t.label,t.size,t.rebuilt_at,
            (SELECT group_concat(entity_name,',') FROM (SELECT entity_name FROM wiki_topic_members m WHERE m.topic_id=t.id ORDER BY entity_name LIMIT 12)),
            (SELECT summary FROM wiki_topics w WHERE w.id=t.id)
         FROM wiki_topics t ORDER BY t.size DESC LIMIT 50") {
        for r in st.query_map([], |r| Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?,
            r.get::<_,i64>(2)?, r.get::<_,String>(3)?, r.get::<_,String>(4)?,
            r.get::<_,String>(5).unwrap_or_default())))
            .unwrap().filter_map(row_ok) {
            topics.push(serde_json::json!({"topic_id":r.0.clone(),"id":r.0,"label":r.1,
                "size":r.2,"rebuilt_at":r.3,
                "members":r.4.split(',').filter(|s|!s.is_empty()).collect::<Vec<_>>(),
                "summary": r.5}));
        }
    }
    serde_json::json!({"topics": topics, "count": topics.len(),
        "note": "主题由图谱社区确定性投影（不依赖 AI 摘要）；label 为社区中心实体"})
}

/// export zip：记忆 JSON + wiki 目录 + 语料清单 打包（调用系统 zip，无新依赖）
pub(crate) fn export_zip(out: &str) -> serde_json::Value {
    let stage = std::env::temp_dir().join(format!("shutong_export_{}", &uuid_v4()[..8]));
    std::fs::create_dir_all(stage.join("wiki")).ok();
    let m = mem_db();
    let mut mem_json = String::from("[");
    if let Ok(mut st) = m.prepare(
        "SELECT id,title,content,type,importance,labels,status,created_at FROM memories ORDER BY rowid") {
        for (i, r) in st.query_map([], |r| Ok(serde_json::json!({
            "id": r.get::<_,String>(0)?, "title": r.get::<_,String>(1)?,
            "content": r.get::<_,String>(2)?, "type": r.get::<_,String>(3)?,
            "importance": r.get::<_,f64>(4)?, "labels": r.get::<_,String>(5)?,
            "status": r.get::<_,String>(6)?, "created_at": r.get::<_,String>(7)?,
        }))).unwrap().flatten().enumerate() {
            if i > 0 { mem_json.push(','); }
            mem_json.push_str(&r.to_string());
        }
    }
    mem_json.push(']');
    std::fs::write(stage.join("memories.json"), mem_json).ok();
    let wiki_dir = data_file("wiki");
    if let Ok(rd) = std::fs::read_dir(&wiki_dir) {
        for e in rd.flatten() {
            if e.path().extension().map(|x| x == "md").unwrap_or(false) {
                let _ = std::fs::copy(e.path(), stage.join("wiki").join(e.file_name()));
            }
        }
    }
    let k = Connection::open(&kernel_db()).expect("kernel.db");
    let mut manifest = String::from("[");
    if let Ok(mut st) = k.prepare("SELECT file, COUNT(*) FROM chunks GROUP BY file ORDER BY file") {
        for (i, r) in st.query_map([], |r| Ok(serde_json::json!({
            "file": r.get::<_,String>(0)?, "chunks": r.get::<_,i64>(1)?}))).unwrap().flatten().enumerate() {
            if i > 0 { manifest.push(','); }
            manifest.push_str(&r.to_string());
        }
    }
    manifest.push(']');
    std::fs::write(stage.join("corpus_manifest.json"), manifest).ok();
    let out_path = if out.is_empty() { format!("{}/shutong-export.zip", std::env::temp_dir().to_string_lossy()) } else { out.to_string() };
    // 修复（R 评审）：Windows bsdtar `-a` 按输出后缀选归档格式——
    // out 无 .zip 后缀时会打出 tar 而非 zip（export_zip 语义破损）。此处映射到
    // 补后缀后的实际归档路径（响应 path 字段回报真实产物位置）；Unix zip CLI
    // 分支不看后缀、原样不动（macOS 保持原有行为）。
    #[cfg(windows)]
    let out_path = win_zip_out_path(&out_path);
    let _ = std::fs::remove_file(&out_path);
    // 门控：Unix 保持 zip CLI 原样；Windows 无 zip CLI，用系统自带 bsdtar
    // （Win10 1803+ System32\tar.exe，-a 按输出后缀 .zip 自动选 zip 格式）打同构包；
    // tar.exe 缺失时 spawn 失败 → ok:false（响应 JSON 可读，不 panic）
    #[cfg(unix)]
    let done = std::process::Command::new("zip").args(["-rq", &out_path, "."]).current_dir(&stage).status();
    #[cfg(windows)]
    let done = std::process::Command::new("tar").args(["-a", "-c", "-f", &out_path, "."]).current_dir(&stage).status();
    let ok = done.map(|s| s.success()).unwrap_or(false);
    let size = std::fs::metadata(&out_path).map(|m| m.len() as i64).unwrap_or(0);
    let _ = std::fs::remove_dir_all(stage);
    serde_json::json!({"ok": ok, "path": out_path, "bytes": size,
        "includes": ["memories.json", "wiki/*.md", "corpus_manifest.json"]})
}

/// （R 评审）：Windows 分支 out→实际归档路径映射纯函数。
/// bsdtar `-a` 按输出后缀选格式，无 .zip 后缀会打出 tar——此处**强制补 .zip 后缀**
/// 而非报错：导出功能保持可用，且响应 JSON 的 path 字段回报实际产物路径，调用方
/// 可见真实位置（报错会把 Windows 上无后缀调用一刀切死）。后缀判定大小写敏感：
/// bsdtar 3.5.3 后缀表区分大小写（观测表明tar -a -c -f t1.ZIP 产出 POSIX tar，
/// Windows tar.exe 同源），仅小写 .zip 视为已带后缀，export.ZIP 补为 export.ZIP.zip。
/// 仅 Windows 分支消费：Unix zip CLI 不看后缀（该分支原样），Unix 侧
/// allow(dead_code) 压告警。
#[cfg_attr(not(windows), allow(dead_code))]
fn win_zip_out_path(out: &str) -> String {
    if out.ends_with(".zip") { out.to_string() } else { format!("{out}.zip") }
}

/// 纯函数单测（R 评审红绿）：Windows bsdtar `-a` 按输出后缀选归档
/// 格式——out→实际归档路径映射必须「无 .zip 后缀强制补、有则原样」。纯函数在
/// 任意平台确定性成立，双平台（macOS/Windows --all-targets）同套断言。
#[cfg(test)]
mod win2a_zip_out_tests {
    use super::*;

    #[test]
    fn win_zip_out_path_appends_suffix_when_missing() {
        // Windows 路径无后缀 → 强制补 .zip（否则 bsdtar -a 按 tar 格式打产物）
        assert_eq!(win_zip_out_path(r"C:\Users\bob\export"), r"C:\Users\bob\export.zip");
        // Unix 风格路径同规则（映射函数平台无关）
        assert_eq!(win_zip_out_path("/tmp/shutong-export"), "/tmp/shutong-export.zip");
        // 名字以 zip 结尾但无点分隔 ≠ .zip 后缀，仍须补
        assert_eq!(win_zip_out_path("exportzip"), "exportzip.zip");
    }

    #[test]
    fn win_zip_out_path_keeps_existing_zip_suffix() {
        assert_eq!(win_zip_out_path(r"C:\Users\bob\export.zip"), r"C:\Users\bob\export.zip");
        // 大小写敏感：bsdtar 后缀表区分大小写，仅小写 .zip 视为已带后缀，
        // .ZIP/.Zip 放行会被 bsdtar -a 按 tar 格式打产物，必须补 .zip
        assert_eq!(win_zip_out_path("export.ZIP"), "export.ZIP.zip");
        assert_eq!(win_zip_out_path("export.Zip"), "export.Zip.zip");
    }
}

/// memory_archive 建表 + space_id/origin 补列（幂等迁移）。
/// 归档行必须携带真实空间与来源——否则恢复时只能硬编码 'default'/'desktop' 三件套，
/// 非 default 空间的归档记忆恢复后会落 default 空间（跨空间越权可见）。
/// origin 取镜像口径（python=导入可对账 / desktop=原生受保护），恢复时需原样还原。
pub(crate) fn ensure_archive_space_cols(conn: &Connection) {
    conn.execute_batch("CREATE TABLE IF NOT EXISTS memory_archive(
        id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
        importance REAL, labels TEXT, source_ref TEXT, created_at TEXT,
        archived_at TEXT, archive_reason TEXT, space_id TEXT, origin TEXT);").ok();
    // 存量库建表在先：CREATE IF NOT EXISTS 不会补列，走 pragma 守卫式 ALTER
    for col in ["space_id", "origin"] {
        let has: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('memory_archive') WHERE name=?1",
            [col], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
        if has == 0 {
            let _ = conn.execute_batch(&format!("ALTER TABLE memory_archive ADD COLUMN {col} TEXT;"));
        }
    }
}

/// ═══ D21 登记缺口清账（CLI）═══
/// forget --list：遗忘归档清单（memory_archive）
pub(crate) fn forget_list() -> serde_json::Value {
    let conn = mem_db();
    ensure_archive_space_cols(&conn);
    let mut items = vec![];
    if let Ok(mut st) = conn.prepare(
        "SELECT id,title,type,archive_reason,archived_at FROM memory_archive ORDER BY archived_at DESC LIMIT 100") {
        for r in st.query_map([], |r| Ok(serde_json::json!({
            "id": r.get::<_,String>(0)?, "title": r.get::<_,String>(1)?,
            "type": r.get::<_,String>(2)?, "reason": r.get::<_,String>(3)?,
            "archived_at": r.get::<_,String>(4)?,
        }))).unwrap().flatten() { items.push(r); }
    }
    serde_json::json!({"archived": items.len(), "items": items})
}

/// forget --list：归档清单已由 forget_list 提供（ 补懒建表）
/// forget --restore <id>：从归档恢复记忆。双库落位（真相源 21 列无 vector／镜像带向量可检索）
/// +outbox 同步；全部成功后才清归档行。 修复存量 bug：原实现向真相源写 vector 列
/// （schema 无此列，INSERT 失败被 .ok 吞且照删归档——数据丢失风险）。
/// B2审计结论：不做 ATTACH 合并单事务——kernel.db/memory.db 均为 WAL journal
/// （init_empty_storage/memory 初始化各 PRAGMA journal_mode=WAL），SQLite 官方口径
/// 「跨 ATTACH 库的事务仅在主库非 :memory: 且 journal_mode≠WAL 时原子」，改了也拿不到
/// 崩溃原子性，只会重付签名重构+打破 forget_restore_in 双连接测试接缝的代价；而错误路径
/// （语句失败非进程崩溃）已有 补偿语义兜底（见 _in 内注释）。残余崩溃窗口半成品态：
/// 镜像缺失（refresh_kernel 可重建）+归档行残留（步骤 3 清理失败不再吞错，见下）。
pub(crate) fn forget_restore(id: &str) -> serde_json::Value {
    let conn = mem_db();
    ensure_archive_space_cols(&conn);
    let vec = if Path::new(&gguf_path()).exists() {
        // 嵌入需要先取 content——在 _in 里做不了，这里两步：先读内容嵌向量再入 _in
        match conn.query_row("SELECT content FROM memory_archive WHERE id=?", [id],
            |r| r.get::<_, String>(0)) {
            Ok(content) => {
                let mut guard = shared_embedder().lock().unwrap_or_else(|e| e.into_inner());
                if guard.is_none() {
                    // 坏 gguf → 可读错误（原 load panic；归档行不动可重试）
                    match Embedder::load() {
                        Ok(e) => *guard = Some(e),
                        Err(e) => return serde_json::json!({"ok": false,
                            "error": format!("恢复需重嵌入，但嵌入器装载失败: {e}")}),
                    }
                }
                guard.as_mut().map(|e| vec_to_blob(&e.embed(&[content]).remove(0)))
            }
            Err(_) => None,
        }
    } else { None };
    let kconn = Connection::open(&kernel_db()).expect("kernel.db");
    forget_restore_in(&conn, &kconn, id, vec)
}

/// W4 维度守卫（恢复路径）：kernel 镜像 memories 库内主流向量维——非空 f32 blob
/// 长度/4 的众数（并列取大维，确定性）。无有效向量行（空库/全 NULL/全空 blob）→ None
/// ＝无从对齐，守卫放行维持既有行为。
pub(crate) fn mirror_majority_vec_dim(kconn: &Connection) -> Option<usize> {
    let mut dist: std::collections::HashMap<usize, usize> = Default::default();
    if let Ok(mut st) = kconn.prepare(
        "SELECT length(vector) FROM memories WHERE vector IS NOT NULL AND length(vector)>0") {
        if let Ok(it) = st.query_map([], |r| r.get::<_, i64>(0)) {
            for n in it.filter_map(row_ok) {
                *dist.entry((n / 4).max(0) as usize).or_insert(0) += 1;
            }
        }
    }
    let mut entries: Vec<(usize, usize)> = dist.into_iter().collect();
    entries.sort_by_key(|&(d, c)| (std::cmp::Reverse(c), std::cmp::Reverse(d)));
    entries.first().map(|&(d, _)| d)
}

/// 可测版：向量由调用方注入（None=镜像跳过向量写入，仅真相源恢复）
pub(crate) fn forget_restore_in(conn: &Connection, kconn: &Connection, id: &str, vec_blob: Option<Vec<u8>>) -> serde_json::Value {
    // 空间与来源从归档行还原（归档时已随 space_id/origin 列落库）。
    // 存量归档行无此二列值时回落 'default'/'desktop'——与修复前硬编码行为一致，不放大旧数据语义。
    let Ok((title, content, mtype, importance, labels, source_ref, space_id, origin)) = conn.query_row(
        "SELECT title,content,type,importance,COALESCE(labels,''),COALESCE(source_ref,''),\
         COALESCE(space_id,'default'),COALESCE(origin,'desktop') FROM memory_archive WHERE id=?",
        [id], |r| Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?, r.get::<_,String>(2)?,
                r.get::<_,f64>(3)?, r.get::<_,String>(4)?, r.get::<_,String>(5)?,
                r.get::<_,String>(6)?, r.get::<_,String>(7)?))) else {
        return serde_json::json!({"ok": false, "error": "归档中无此 id"});
    };
    if conn.query_row("SELECT COUNT(*) FROM memories WHERE id=?", [id],
        |r| r.get::<_, i64>(0)).inspect_err(qr_noise).unwrap_or(0) > 0 {
        return serde_json::json!({"ok": false, "error": "同 id 记忆已存在，先删除再恢复"});
    }
    if vec_blob.is_none() {
        return serde_json::json!({"ok": false, "error": "恢复需重嵌入：请先下载本地检索模型"});
    }
    // 1) 真相源（21 列 schema，无 vector 列）；space_id 用归档时的真实归属
    let n = conn.execute(
        "INSERT INTO memories(id,title,content,type,importance,labels,source_ref,created_at,status,owner,claim_status,is_latest,space_id)
         VALUES(?,?,?,?,?,?,?,datetime('now'),'active','shared','asserted',1,?)",
        rusqlite::params![id, title, content, mtype, importance, labels, source_ref, space_id])
        .inspect_err(|e| log_event("warn", "db-write", &e.to_string())).unwrap_or(0);
    if n == 0 {
        return serde_json::json!({"ok": false, "error": "真相源写入失败（看内核日志 [db-write]）"});
    }
    // 2) 检索镜像（带向量）+outbox 同步
    // REPLACE 整行删重插——撞上 归档同步留下的 status='archived' 镜像行时，
    // 向量/rev/space_id/origin 会被硬编码三件套覆盖（非 default 空间被拖回 default，
    // python 导入行 origin 被改写）。改 ON CONFLICT 只更新业务列：
    // status 翻回 active（归档→恢复闭环），向量/rev/space_id/origin 保持原值不动。
    // 镜像无 created_at 列，业务列以镜像实际 schema 为准。
    let mut restore_warning: Option<String> = None;
    if let Some(v) = &vec_blob {
        // W4 维度守卫：嵌入模型升级（维度变化）后归档行携带旧维向量，直接入镜像会以
        // 旧维参与记忆向量路（cosine zip 截断静默部分余弦，留档见 cosine 处）。写入前对齐
        // kernel 镜像库内主流维（mirror_majority_vec_dim）；不符→向量置空落位。置空取空 blob
        // 而非 NULL——load_mem_rows 对 NULL vector 行整行丢弃会连坐 BM25 路；空 blob 行保留、
        // 向量路 0 分（与索引侧「无向量行」行为一致）。响应带 warning「旧维向量已弃用，refresh
        // 将重嵌」。重嵌衔接（只读确认，未新造通道）：refresh_kernel memories 步为 delta 语义
        // （镜像缺行/异文才重嵌），本行同文落镜像，向量回填走内容变更后的 refresh 或重新
        // 归档-恢复链；语料侧旧维行走重导入 sig 变更/i8_backfill 重写（见 warn_dim_minority 注）。
        let mut v_ref: &[u8] = v;
        if let Some(major) = mirror_majority_vec_dim(kconn) {
            if v.len() / 4 != major {
                log_event("warn", "index", &format!(
                    "0.6.86 W4 维度守卫：forget_restore {id} 旧维向量不入镜像（blob 维 {}≠主流维 {major}，待 refresh 重嵌）",
                    v.len() / 4));
                v_ref = &[];
                restore_warning = Some(format!(
                    "旧维向量已弃用（blob 维 {}≠库内主流维 {major}），镜像按无向量落位，refresh 将重嵌",
                    v.len() / 4));
            }
        }
        // kernel 侧镜像 INSERT + outbox 收进同一事务（unchecked_transaction 支持
        // &Connection），两写同生共死；任一步失败统一走「镜像未落位」降级口径
        // （真相源已恢复可检索，refresh_kernel 可补镜像）。outbox 直写上抛
        // （enqueue_outbox 吞错不适于事务内）。跨库剩余窗口：memory.db 真相源/归档
        // 两写与 kernel.db 属不同连接，无法跨库单事务，注释声明。
        // B2复核：此补偿语义即终态——ATTACH 方案因双库 WAL 拿不到跨库崩溃
        // 原子性（论证见 forget_restore 头注），错误路径由本 mirror_fail 收敛，不再改。
        let mirror_fail = |why: String| {
            let _ = conn.execute("DELETE FROM memory_archive WHERE id=?", [id]).inspect_err(|e| log_event("warn", "db-write", &e.to_string()));
            serde_json::json!({"ok": true, "id": id, "title": title, "restored": true,
                "warning": format!("检索镜像+outbox 事务已回滚（refresh_kernel 可补），真相源已恢复并清归档: {why}")})
        };
        let ktx = match kconn.unchecked_transaction() {
            Ok(t) => t,
            Err(e) => return mirror_fail(e.to_string()),
        };
        let wrote = ktx.execute(
            "INSERT INTO memories(id,title,content,type,importance,labels,status,vector,origin,space_id,rev)
             VALUES(?,?,?,?,?,?,'active',?,?,?,1)
             ON CONFLICT(id) DO UPDATE SET
               title=excluded.title, content=excluded.content, type=excluded.type,
               importance=excluded.importance, labels=excluded.labels, status='active'",
            rusqlite::params![id, title, content, mtype, importance, labels, v_ref, origin, space_id])
            .inspect_err(|e| log_event("warn", "db-write", &e.to_string())).unwrap_or(0);
        if wrote == 0 {
            // 镜像失败不回滚真相源（可重建），但如实报告（ktx 未提交即弃，天然回滚）
            return mirror_fail("镜像 0 行写入".into());
        }
        let event_id = format!("{}:{}", device_id(), uuid_v4());
        if let Err(e) = ktx.execute(
            "INSERT OR IGNORE INTO outbox(event_id,space_id,object_type,object_id,op,base_revision,revision,payload,created_at)
             VALUES(?,?,?,?,?,?,?,?, datetime('now'))",
            rusqlite::params![event_id, space_id, "memory", id, "upsert", 0, 1,
                              // EXP （附带）：带上重要性与标签——原先不带，对端会被冲成 0.5 与空串
                              serde_json::json!({"title": title, "content": content, "type": mtype,
                                                 "importance": importance, "labels": labels}).to_string()]) {
            return mirror_fail(e.to_string());
        }
        if let Err(e) = ktx.commit() { return mirror_fail(e.to_string()); }
    }
    // 3) 全部成功才清归档。：清理失败不再 .ok 吞错——归档行残留是本链路
    // 唯一持久半成品态（恢复已生效但清单未消账，重试恢复会报「同 id 已存在」），
    // 必须可见可处理而非静默。
    let del = conn.execute("DELETE FROM memory_archive WHERE id=?", [id])
        .inspect_err(|e| log_event("warn", "db-write", &e.to_string())).unwrap_or(0);
    if del == 0 {
        let mut w = "恢复已生效，但归档行清理失败——重试恢复会报「同 id 已存在」，请手动删除 memory_archive 残行".to_string();
        if let Some(dw) = &restore_warning { w.push_str(&format!("；{dw}")); }
        return serde_json::json!({"ok": true, "id": id, "title": title, "restored": true, "warning": w});
    }
    // 维度守卫触发时 warning 随响应上报（「旧维向量已弃用，refresh 将重嵌」）
    match restore_warning {
        Some(w) => serde_json::json!({"ok": true, "id": id, "title": title, "restored": true, "warning": w}),
        None => serde_json::json!({"ok": true, "id": id, "title": title, "restored": true}),
    }
}

/// entities --delete [name] [--apply]：无 --apply 时仅预览牵连（共现边/语义关系），不删数据。
pub(crate) fn entities_delete_in(conn: &Connection, name: &str, apply: bool) -> serde_json::Value {
    let cooccur: i64 = conn.query_row(
        "SELECT COUNT(*) FROM cooccur WHERE a=? OR b=?", [name, name], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    let kg: i64 = conn.query_row(
        "SELECT COUNT(*) FROM kg_relations WHERE a=? OR b=?", [name, name], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    let kge: i64 = conn.query_row(
        "SELECT COUNT(*) FROM kg_entities WHERE name=?", [name], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    if !apply {
        return serde_json::json!({"ok": true, "preview": true, "name": name,
            "cooccur_edges": cooccur, "kg_relations": kg, "kg_entities": kge,
            "note": "预览模式未删数据；加 --apply 执行删除（实体为派生数据，可 entities 重建）"});
    }
    conn.execute("DELETE FROM cooccur WHERE a=? OR b=?", [name, name]).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
    conn.execute("DELETE FROM kg_relations WHERE a=? OR b=?", [name, name]).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
    conn.execute("DELETE FROM kg_entities WHERE name=?", [name]).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
    let n = conn.execute("DELETE FROM entities WHERE name=?", [name]).unwrap_or(0);
    serde_json::json!({"ok": n > 0, "deleted": n, "cooccur_removed": cooccur, "kg_removed": kg})
}

/// crystal --run：将结晶任务入队（执行器串行消费），返回 job id。
pub(crate) fn crystal_run_enqueue() -> serde_json::Value {
    // T13-L4：jobs 表自 E4v10 起落 kernel.db，expect 文案如实标注
    let conn = Connection::open(kernel_db()).expect("kernel.db");
    conn.execute_batch("CREATE TABLE IF NOT EXISTS jobs(id INTEGER PRIMARY KEY AUTOINCREMENT,
        kind TEXT,label TEXT,argv TEXT,status TEXT DEFAULT 'queued',progress TEXT,
        pid INTEGER,exit_code INTEGER,created_at TEXT,started_at TEXT,
        finished_at TEXT,log TEXT DEFAULT '');").ok();
    let now = now_utc();
    conn.execute("INSERT INTO jobs(kind,label,argv,status,created_at) VALUES('crystal','知识结晶','[\"crystal\"]','queued',?)",
        rusqlite::params![now]).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
    serde_json::json!({"ok": true, "job_id": conn.last_insert_rowid(), "kind": "crystal",
        "note": "已入队；队列执行器串行消费（3s 轮询）"})
}

/// 连接 doctor：逐实例给出可执行修复建议（只读诊断）。
/// ═══ S7-1/2：设置备份/恢复 ═══
/// 设置类文件白名单（备份/恢复只碰这五件；模型/语料/队列属知识或运行态不在此列）
pub(crate) const SETTINGS_FILES: &[(&str, &str)] = &[
    ("config", "config.json"),
    ("model_slots", "model_slots.json"),
    ("llm", "llm.json"),
    ("tokens", "tokens.json"),
    ("remote_access", "remote_access.json"),
];

/// 原子写 tmp 唯一名——pid + 进程内 AtomicU32 递增计数。
/// 固定名（{target}.tmp）下两并发写同一目标（或 A/B 双实例同盘互写）会互踩：
/// 一方 rename 走后另一方把半截/旧态写进同名 tmp，失败时还留残骸。唯一名后
/// 同进程内绝不重名，各写各的 tmp、rename 到位即消失；残留也只是无主孤件不误导。
pub(crate) fn unique_tmp_name(target: &str) -> String {
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{target}.tmp.{}.{n}", std::process::id())
}

/// 设置类文件原子落盘——tmp 写入 + sync_all + rename。
/// 落盘中途断电/崩溃不再留半截 config：rename 原子，目标要么旧整件要么新整件。
/// tmp 改唯一名（pid+计数），防两并发写同一 tmp 路径互踩/残留。
pub(crate) fn atomic_write_sync(target: &str, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let tmp = unique_tmp_name(target);
    let mut f = std::fs::File::create(&tmp).map_err(|e| format!("临时文件创建失败: {e}"))?;
    f.write_all(bytes).map_err(|e| format!("写入失败: {e}"))?;
    f.sync_all().map_err(|e| format!("落盘失败: {e}"))?;
    drop(f);
    std::fs::rename(&tmp, target).map_err(|e| format!("落位失败: {e}"))?;
    Ok(())
}

/// 恢复前快照当前文件为 .bak-pre-restore-<时间戳>，保留最近 3 份循环删旧。
/// copy 失败必须上抛（调用方中止该 part）：无备份裸恢复=恢复失败时现状都回不去。
/// 文件名时间戳定宽，字典序=时间序；旧版无戳 .bak-pre-restore 排最前，最先被清。
pub(crate) fn snapshot_before_restore(target: &str) -> Result<(), String> {
    const KEEP: usize = 3;
    let ts = chrono::Local::now().format("%Y%m%d_%H%M%S%3f").to_string();
    std::fs::copy(target, format!("{target}.bak-pre-restore-{ts}"))
        .map_err(|e| format!("恢复前快照失败（已中止该 part）: {e}"))?;
    let prefix = format!("{target}.bak-pre-restore");
    if let Some(dir) = std::path::Path::new(target).parent() {
        let mut baks: Vec<std::path::PathBuf> = std::fs::read_dir(dir).map_err(|e| e.to_string())?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.to_string_lossy().starts_with(prefix.as_str()))
            .collect();
        if baks.len() > KEEP {
            baks.sort();
            for old in &baks[..baks.len() - KEEP] {
                let _ = std::fs::remove_file(old);
            }
        }
    }
    Ok(())
}

/// S7-2：恢复策略（纯函数核心）：merge=JSON 浅合并（备份键覆盖同名，现有独有键保留）；
/// replace=整文件覆盖；keep=仅当目标缺失才落。
/// 两处落盘改走 atomic_write_sync（tmp+sync_all+rename，不再裸 fs:write）。
pub(crate) fn settings_restore_file(part: &str, target: &str, source: &str, strategy: &str)
    -> Result<serde_json::Value, String> {
    if SETTINGS_FILES.iter().any(|(k, _)| *k == part) == false {
        return Err(format!("未知设置项 {part}"));
    }
    let src = std::fs::read_to_string(source).map_err(|e| format!("备份内读取失败: {e}"))?;
    let exists = std::path::Path::new(target).exists();
    match strategy {
        "keep" if exists => return Ok(serde_json::json!({"part": part, "action": "kept"})),
        "replace" => {
            atomic_write_sync(target, src.as_bytes())?;
            return Ok(serde_json::json!({"part": part, "action": "replaced"}));
        }
        "merge" => {}
        // T13-L5：已知策略（keep/merge）目标缺失→整写落位（既有行为）。
        // 原实现 `_ if !exists` 无策略白名单先命中，未知策略在目标缺失时被吞成
        // 整写——改保守口径：未知策略一律 Err，不再依赖 exists 巧合兜底。
        // （merge 目标缺失由上方 "merge" 支落到下方整写；keep 存在时首支已 return）
        "keep" if !exists => {}
        _ => return Err(format!("未知策略 {strategy}（replace/merge/keep）")),
    }
    // merge 或目标缺失：JSON 浅合并（非 JSON 文件退化为整写）
    let merged = if strategy == "merge" && exists {
        match (std::fs::read_to_string(target).ok().and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok()),
               serde_json::from_str::<serde_json::Value>(&src).ok()) {
            (Some(mut cur), Some(new)) => {
                if let (Some(cur_o), Some(new_o)) = (cur.as_object_mut(), new.as_object()) {
                    for (k, v) in new_o { cur_o.insert(k.clone(), v.clone()); }
                }
                serde_json::to_string_pretty(&cur).unwrap_or(src)
            }
            _ => src,
        }
    } else { src };
    atomic_write_sync(target, merged.as_bytes())?;
    Ok(serde_json::json!({"part": part, "action": if strategy == "merge" && exists { "merged" } else { "written" }}))
}

/// ═══ （ 二批）：升级检测 + 宿主钩子/MCP 探测 ═══
/// semver 比较（纯函数）：a 是否大于 b（a.b.c 逐段数值比，段数不齐补零）
pub(crate) fn semver_gt(a: &str, b: &str) -> bool {
    let parse = |v: &str| -> Vec<u64> {
        v.trim().trim_start_matches('v').split('.').take(3)
            .map(|x| x.trim().parse::<u64>().unwrap_or(0)).collect()
    };
    let (mut pa, mut pb) = (parse(a), parse(b));
    pa.resize(3, 0);
    pb.resize(3, 0);
    pa > pb
}

/// 宿主配置文本 → (mcp_registered, hooks_registered)（纯函数可测）。
/// MCP：JSON 形态找 "shutong" 在 mcp.servers 下；TOML 找 [mcp_servers.shutong]。
/// 钩子（T13-L6 如实化）：cfg_json 形态认「st-cli hook --event」（Shutong 三钩子
/// 接线特征）或 zcode 的 hooks.events 结构；hooks_json（宿主自有钩子文件）宽口径
/// 出现 hook --event / st-cli / shutong 任一即视为接线痕迹（原头注只写
/// st-cli hook --event，比实现窄；alias.rs detect_host_integration_all_shapes
/// 已锁定 bare st-cli 也算的宽口径，故对齐方向=头注如实而非收窄实现）。
pub(crate) fn detect_host_integration(cfg_json: Option<&str>, toml: Option<&str>, hooks_json: Option<&str>) -> (bool, bool) {
    const HOOK_MARK: &str = "hook --event";
    let mut mcp = false;
    let mut hooks = false;
    if let Some(text) = cfg_json {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(text) {
            mcp = v["mcp"]["servers"]["shutong"].is_object();
            // zcode 形态：hooks.events 为非空对象（args 是数组，文本不含连续 "hook --event"）
            hooks = v["hooks"]["events"].as_object().map(|o| !o.is_empty()).unwrap_or(false)
                && v["hooks"]["enabled"].as_bool().unwrap_or(false);
        }
        if !mcp && text.contains("[mcp_servers.shutong]") { mcp = true; }
        if !hooks && text.contains(HOOK_MARK) { hooks = true; }
    }
    if let Some(text) = toml {
        if text.contains("[mcp_servers.shutong]") { mcp = true; }
    }
    if let Some(text) = hooks_json {
        if text.contains(HOOK_MARK) || text.contains("st-cli") || text.contains("shutong") { hooks = true; }
    }
    (mcp, hooks)
}

/// 探测一个宿主的 (mcp, hooks) 注册态（读真实配置文件；缺文件=未注册）
pub(crate) fn host_integration_state(home: &str, tool: &str) -> (bool, bool) {
    let read = |p: String| -> Option<String> { std::fs::read_to_string(p).ok() };
    match tool {
        "zcode" => detect_host_integration(
            read(format!("{home}/.zcode/cli/config.json")).as_deref(), None, None),
        "codex" => detect_host_integration(
            None, read(format!("{home}/.codex/config.toml")).as_deref(), read(format!("{home}/.codex/hooks.json")).as_deref()),
        "claude" => detect_host_integration(
            None, None, read(format!("{home}/.claude/hooks.json")).as_deref()),
        _ => (false, false),
    }
}

/// 升级检测——本机 App 版本（tauri.conf.json，开发仓布局可得）vs updater latest 清单
pub(crate) fn update_available_check() -> (bool, String, String) {
    let current = std::fs::read_to_string(format!("{}/desktop/src-tauri/tauri.conf.json", repo_root()))
        .ok().and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v["version"].as_str().map(String::from)).unwrap_or_default();
    let latest = std::fs::read_to_string(data_file("updater/latest.json")).ok()
        .and_then(|b| serde_json::from_str::<serde_json::Value>(&b).ok())
        .and_then(|v| v["version"].as_str().map(String::from)).unwrap_or_default();
    if current.is_empty() || latest.is_empty() { return (false, current, latest); }
    (semver_gt(&latest, &current), current, latest)
}

pub(crate) fn integrations_doctor(conn: &Connection) -> Vec<serde_json::Value> {
    let instances = integrations_refresh(conn);
    let mut checks = vec![];
    for r in &instances {
        let (id, status) = (r["id"].as_str().unwrap_or_default(), r["status"].as_str().unwrap_or_default());
        let (ok, advice) = match (id, status) {
            ("kernel", "connected") => (true, String::new()),
            ("mcp", "connected") => (true, String::new()),
            ("mcp", _) => (false, "运行 `st-mcp` 初始化或在设置页签发访问令牌；远程 MCP 仅展示掩码，禁止粘贴长期私钥".into()),
            (_, "detected") => (false, format!("未检测到客户端（{}）；安装对应客户端后自动接入", r["detail"].as_str().unwrap_or_default())),
            (_, "installed") => (false, "已安装但尚无数据：在对应客户端完成一次会话后自动采集，或手动 `shutong sessions import`".into()),
            (_, "connected") if id.starts_with("collector:") && !r["detail"].as_str().unwrap_or_default().contains("已注册") => {
                let tool = id.trim_start_matches("collector:");
                (true, format!("连接正常但 MCP/钩子未全注册：`st-cli setup --tool {tool}` 一键装齐（自动导入更完整）"))
            }
            (_, "degraded") => (false, "执行 `launchctl kickstart -k gui/$UID/shutong.kernel` 重启执行器；历史日志见 queue_logs/".into()),
            ("queue-runner", "connected") => (true, String::new()),
            (_, "connected") => (true, String::new()),
            _ => (status == "connected", String::new()),
        };
        checks.push(serde_json::json!({"instance": id, "status": status, "ok": ok, "advice": advice}));
    }
    checks
}

// ═══ BE-THREAD-01：会话加工台 ═══
pub(crate) struct SessionMessage { pub(crate) role: String, pub(crate) text: String }

fn parse_nmem_turn_role(line: &str) -> Option<&'static str> {
    let inner = line.trim().strip_prefix("**[")?.strip_suffix("**")?;
    let (num, role) = if let Some(inner_no_bracket) = inner.strip_suffix(']') {
        let mut parts = inner_no_bracket.split_whitespace();
        let n = parts.next()?;
        let r = parts.next()?;
        if parts.next().is_some() {
            return None;
        }
        (n, r)
    } else if let Some((n, r)) = inner.split_once(']') {
        (n.trim(), r.trim())
    } else {
        return None;
    };
    if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    match role.to_ascii_lowercase().as_str() {
        "user" | "human" => Some("user"),
        "assistant" | "model" => Some("assistant"),
        "system" => Some("system"),
        _ => None,
    }
}

/// 解析会话 markdown：YAML frontmatter（取 summary）+ `## 👤 user`/`## 🤖 assistant`、`**[N] user**` 或 `**[N user]**` 分节。
pub(crate) fn parse_session_messages(raw: &str) -> (Vec<SessionMessage>, Option<String>) {
    let mut summary: Option<String> = None;
    let mut msgs: Vec<SessionMessage> = vec![];
    let mut cur: Option<SessionMessage> = None;
    let mut in_front = false;
    let mut front_done = false;
    for line in raw.lines() {
        if !front_done {
            if line.trim() == "---" {
                if !in_front { in_front = true; } else { front_done = true; }
                continue;
            }
            if in_front {
                if let Some(s) = line.strip_prefix("summary:") { summary = Some(s.trim().to_string()); }
                continue;
            }
        }
        let next_role = if line.starts_with("## 👤 ") {
            Some("user")
        } else if line.starts_with("## 🤖 ") {
            Some("assistant")
        } else {
            parse_nmem_turn_role(line)
        };
        if let Some(role) = next_role {
            if let Some(m) = cur.take() { msgs.push(m); }
            if role == "system" {
                cur = None;
            } else {
                cur = Some(SessionMessage { role: role.into(), text: String::new() });
            }
            continue;
        }
        if let Some(m) = cur.as_mut() {
            if !m.text.is_empty() { m.text.push('\n'); }
            m.text.push_str(line);
        }
    }
    if let Some(m) = cur.take() { msgs.push(m); }
    for m in msgs.iter_mut() { m.text = m.text.trim().to_string(); }
    (msgs, summary)
}

/// 单消息提炼令牌：sha256(file|index|text)——apply 时源消息变化即冲突。
pub(crate) fn message_distill_hash(file: &str, index: usize, text: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut d = Sha256::new();
    d.update(file.as_bytes()); d.update(b"|"); d.update(index.to_string().as_bytes());
    d.update(b"|"); d.update(text.as_bytes());
    format!("{:x}", d.finalize())
}

pub(crate) fn thread_inbox_path(file: &str) -> Option<std::path::PathBuf> {
    if file.is_empty() || file.contains("..") || file.contains('/') { return None; }
    // T13-L27：改调 crate:queue:corpus_inbox_dir 单一真相源（原为逐字内联副本，
    // 与 queue.rs:1782 漂移温床；lib.rs 三处副本归 T13 其他席）
    let p = corpus_inbox_dir().join(file);
    p.exists().then_some(p)
}

pub(crate) async fn thread_messages_api(
    axum::extract::Path(file): axum::extract::Path<String>,
) -> Json<serde_json::Value> {
    let Some(path) = thread_inbox_path(&file) else {
        return Json(serde_json::json!({"error": "会话文件不存在"}));
    };
    let raw = std::fs::read_to_string(path).unwrap_or_default();
    let (msgs, summary) = parse_session_messages(&raw);
    let items: Vec<serde_json::Value> = msgs.iter().enumerate().map(|(i, m)| serde_json::json!({
        "index": i, "role": m.role,
        "chars": m.text.chars().count(),
        "hash": message_distill_hash(&file, i, &m.text),
        "text": m.text.chars().take(4000).collect::<String>(),
    })).collect();
    Json(serde_json::json!({"file": file, "summary": summary, "count": items.len(), "messages": items}))
}

pub(crate) async fn thread_derivations_api(
    axum::extract::Path(file): axum::extract::Path<String>,
) -> Json<serde_json::Value> {
    let Some(path) = thread_inbox_path(&file) else {
        return Json(serde_json::json!({"error": "会话文件不存在"}));
    };
    let raw = std::fs::read_to_string(path).unwrap_or_default();
    let (msgs, summary) = parse_session_messages(&raw);
    let conn = Connection::open(&kernel_db()).expect("kernel.db");
    let like = format!("%corpus/inbox/{file}%");
    let mut memories = vec![];
    // 注意：kernel.db memories 无 created_at 列（那是 memory.db schema），取 rowid 序
    if let Ok(mut st) = conn.prepare(
        "SELECT id,title,type FROM memories WHERE status='active' AND source_ref LIKE ? ORDER BY rowid DESC") {
        for r in st.query_map([&like], |r| Ok(serde_json::json!({
            "id": r.get::<_,String>(0)?, "title": r.get::<_,String>(1)?,
            "type": r.get::<_,String>(2)?,
        }))).unwrap().flatten() { memories.push(r); }
    }
    let chunks: i64 = conn.query_row("SELECT COUNT(*) FROM chunks WHERE file=?",
        [&file], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    Json(serde_json::json!({"file": file, "summary": summary,
        "total_messages": msgs.len(), "chunks": chunks,
        "distilled": memories.len(),
        "memories": memories}))
}

pub(crate) async fn thread_distill_preview_api(
    Json(body): Json<serde_json::Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let file = body["file"].as_str().unwrap_or_default().to_string();
    let index = body["index"].as_u64().unwrap_or(usize::MAX as u64) as usize;
    let Some(path) = thread_inbox_path(&file) else {
        return (axum::http::StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "会话文件不存在"}))).into_response();
    };
    let raw = std::fs::read_to_string(path).unwrap_or_default();
    let (msgs, _) = parse_session_messages(&raw);
    let Some(m) = msgs.get(index) else {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "消息序号越界"}))).into_response();
    };
    if m.text.chars().count() < 4 {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "消息太短，不构成可提炼记忆"}))).into_response();
    }
    let title: String = m.text.lines().next().unwrap_or("").chars().take(40).collect();
    let hash = message_distill_hash(&file, index, &m.text);
    (axum::http::StatusCode::OK, Json(serde_json::json!({
        "file": file, "index": index, "role": m.role,
        "proposal": {"title": title, "content": m.text, "type": "fact", "importance": 0.5},
        "token": hash, "source_ref": format!("corpus/inbox/{file}#message-{index}"),
    }))).into_response()
}

pub(crate) async fn thread_distill_apply_api(
    Json(body): Json<serde_json::Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let file = body["file"].as_str().unwrap_or_default().to_string();
    let index = body["index"].as_u64().unwrap_or(usize::MAX as u64) as usize;
    let token = body["token"].as_str().unwrap_or_default().to_string();
    if token.is_empty() {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "缺 preview token"}))).into_response();
    }
    let Some(path) = thread_inbox_path(&file) else {
        return (axum::http::StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "会话文件不存在"}))).into_response();
    };
    let raw = std::fs::read_to_string(path).unwrap_or_default();
    let (msgs, _) = parse_session_messages(&raw);
    let Some(m) = msgs.get(index) else {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "消息序号越界"}))).into_response();
    };
    // AC：单条预览后源消息改变则 apply 返回冲突
    let now_hash = message_distill_hash(&file, index, &m.text);
    if now_hash != token {
        return (axum::http::StatusCode::CONFLICT,
            Json(serde_json::json!({"error": "源消息已变化，预览已过期，请重新预览", "current_hash": now_hash}))).into_response();
    }
    let title = body["title"].as_str().filter(|s| !s.trim().is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| m.text.lines().next().unwrap_or("").chars().take(40).collect());
    let mtype = body["type"].as_str().unwrap_or("fact").to_string();
    let source_ref = format!("corpus/inbox/{file}#message-{index}");
    // 存在性检查前置，对齐 :361-368/:147-150 先例——原实现先
    // lock+Embedder:load 再查 gguf 存在性：模型缺失时 Embedder:load 直接 assert
    // panic，409 降级分支不可达；且装载发生在全局嵌入器锁内（其余检索请求陪等
    // 秒级装载）。现缺模型→409 可达；装载移出锁外（两并发首调最多各载一份，
    // 后入者让位丢弃，其余请求不陪等）。
    if !Path::new(&gguf_path()).exists() {
        return (axum::http::StatusCode::CONFLICT,
            Json(serde_json::json!({"error": "请先下载本地检索模型"}))).into_response();
    }
    let mut guard = shared_embedder().lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        drop(guard); // 放锁再装载（锁内无重活），装载完回填一次
        // 坏 gguf → 409 可读错误（原 load panic 断连）
        match Embedder::load() {
            Ok(fresh) => {
                guard = shared_embedder().lock().unwrap_or_else(|e| e.into_inner());
                if guard.is_none() { *guard = Some(fresh); }
            }
            Err(e) => return (axum::http::StatusCode::CONFLICT,
                Json(serde_json::json!({"error": format!("嵌入器装载失败: {e}")}))).into_response(),
        }
    }
    let r = remember_core_src(guard.as_mut().unwrap(), &m.text, &title, &mtype, 0.5, 1.0, &source_ref, "agent");
    (axum::http::StatusCode::OK, Json(r)).into_response()
}

/// 运行时指纹（全源化）：apps/kernel/src 全部 .rs 内核源 + 共享 crates/*/src + 嵌入 UI 首页的
/// SHA-256（runtime_api 与索引状态共用）。原口径只哈希 lib.rs+2 个 governance
/// 文件——retrieval/kg/auth 等主要模块变更指纹不变，build_id 漏报漂移。
/// 纪律：新增/删除 src 下 .rs 文件须同步下方清单（include_bytes 编译期展开，
/// 无 glob 可用）；条目按路径排序保证确定性。总哈希面 ~2.4MB，OnceLock 记忆化
/// 后进程内只算一次。
pub(crate) const RUNTIME_FINGERPRINT_INPUTS: &[&[u8]] = &[
    include_bytes!("../build.rs"),
    include_bytes!("adjudicate.rs"),
    include_bytes!("agent.rs"),
    include_bytes!("alias.rs"),
    include_bytes!("api_err.rs"),
    include_bytes!("api_kg.rs"),
    include_bytes!("api_mem.rs"),
    include_bytes!("api_native.rs"),
    include_bytes!("api_remote.rs"),
    include_bytes!("api_rules.rs"),
    include_bytes!("api_sync.rs"),
    include_bytes!("auth.rs"),
    include_bytes!("bin/governance/backup.rs"),
    include_bytes!("bin/governance/mod.rs"),
    include_bytes!("bin/kernel.rs"),
    include_bytes!("bin/llmprobe.rs"),
    include_bytes!("bootstrap.rs"),
    include_bytes!("canon.rs"),
    include_bytes!("chunks_dedup.rs"),
    include_bytes!("conn.rs"),
    include_bytes!("docsupp.rs"),
    include_bytes!("engine_log.rs"),
    include_bytes!("http/mod.rs"),
    include_bytes!("http/model_test.rs"),
    include_bytes!("http/sessions.rs"),
    include_bytes!("http/upgrade.rs"),
    include_bytes!("http/wiki_gen.rs"),
    include_bytes!("ingest.rs"),
    include_bytes!("kg.rs"),
    include_bytes!("lib.rs"),
    include_bytes!("llm.rs"),
    include_bytes!("local_llm.rs"),
    include_bytes!("log.rs"),
    include_bytes!("main.rs"),
    include_bytes!("memhealth.rs"),
    include_bytes!("memory/mod.rs"),
    include_bytes!("memory/write.rs"),
    include_bytes!("model_catalog.rs"),
    include_bytes!("obs.rs"),
    include_bytes!("prompts.rs"),
    include_bytes!("queue.rs"),
    include_bytes!("related.rs"),
    include_bytes!("resident_flat.rs"),
    include_bytes!("retrieval.rs"),
    include_bytes!("rules_api.rs"),
    include_bytes!("session_index.rs"),
    include_bytes!("shadow_hnsw.rs"),
    include_bytes!("shutdown.rs"),
    include_bytes!("sync.rs"),
    include_bytes!("timewin.rs"),
    include_bytes!("util.rs"),
    include_bytes!("../../../crates/shutong-client/src/lib.rs"),
    include_bytes!("../../../crates/shutong-client/src/mcp_tools.rs"),
    include_bytes!("../../../crates/shutong-home/src/data_paths.rs"),
    include_bytes!("../../../crates/shutong-home/src/home_policy.rs"),
    include_bytes!("../../../crates/shutong-home/src/lib.rs"),
    include_bytes!("../../../crates/shutong-session/src/lib.rs"),
    include_bytes!("../../../crates/shutong-upgrade/src/lib.rs"),
    include_bytes!("../../../crates/shutong-upgrade/src/lock.rs"),
    include_bytes!("../../../crates/shutong-upgrade/src/manifest.rs"),
    include_bytes!("../../../crates/shutong-upgrade/src/snapshot.rs"),
    include_bytes!("../../../crates/shutong-upgrade/src/state_machine.rs"),
    include_bytes!("../../../desktop/ui/dist/index.html"),
];

/// 与 RUNTIME_FINGERPRINT_INPUTS 逐条一一对应的仓库相对路径（编译期 include_bytes
/// 无文件名信息，另立清单供护栏测试运行时递归对账——新增/删除/乱序/重复均触红）。
#[cfg(test)]
pub(crate) const RUNTIME_FINGERPRINT_INPUT_PATHS: &[&str] = &[
    "apps/kernel/build.rs",
    "apps/kernel/src/adjudicate.rs",
    "apps/kernel/src/agent.rs",
    "apps/kernel/src/alias.rs",
    "apps/kernel/src/api_err.rs",
    "apps/kernel/src/api_kg.rs",
    "apps/kernel/src/api_mem.rs",
    "apps/kernel/src/api_native.rs",
    "apps/kernel/src/api_remote.rs",
    "apps/kernel/src/api_rules.rs",
    "apps/kernel/src/api_sync.rs",
    "apps/kernel/src/auth.rs",
    "apps/kernel/src/bin/governance/backup.rs",
    "apps/kernel/src/bin/governance/mod.rs",
    "apps/kernel/src/bin/kernel.rs",
    "apps/kernel/src/bin/llmprobe.rs",
    "apps/kernel/src/bootstrap.rs",
    "apps/kernel/src/canon.rs",
    "apps/kernel/src/chunks_dedup.rs",
    "apps/kernel/src/conn.rs",
    "apps/kernel/src/docsupp.rs",
    "apps/kernel/src/engine_log.rs",
    "apps/kernel/src/http/mod.rs",
    "apps/kernel/src/http/model_test.rs",
    "apps/kernel/src/http/sessions.rs",
    "apps/kernel/src/http/upgrade.rs",
    "apps/kernel/src/http/wiki_gen.rs",
    "apps/kernel/src/ingest.rs",
    "apps/kernel/src/kg.rs",
    "apps/kernel/src/lib.rs",
    "apps/kernel/src/llm.rs",
    "apps/kernel/src/local_llm.rs",
    "apps/kernel/src/log.rs",
    "apps/kernel/src/main.rs",
    "apps/kernel/src/memhealth.rs",
    "apps/kernel/src/memory/mod.rs",
    "apps/kernel/src/memory/write.rs",
    "apps/kernel/src/model_catalog.rs",
    "apps/kernel/src/obs.rs",
    "apps/kernel/src/prompts.rs",
    "apps/kernel/src/queue.rs",
    "apps/kernel/src/related.rs",
    "apps/kernel/src/resident_flat.rs",
    "apps/kernel/src/retrieval.rs",
    "apps/kernel/src/rules_api.rs",
    "apps/kernel/src/session_index.rs",
    "apps/kernel/src/shadow_hnsw.rs",
    "apps/kernel/src/shutdown.rs",
    "apps/kernel/src/sync.rs",
    "apps/kernel/src/timewin.rs",
    "apps/kernel/src/util.rs",
    "crates/shutong-client/src/lib.rs",
    "crates/shutong-client/src/mcp_tools.rs",
    "crates/shutong-home/src/data_paths.rs",
    "crates/shutong-home/src/home_policy.rs",
    "crates/shutong-home/src/lib.rs",
    "crates/shutong-session/src/lib.rs",
    "crates/shutong-upgrade/src/lib.rs",
    "crates/shutong-upgrade/src/lock.rs",
    "crates/shutong-upgrade/src/manifest.rs",
    "crates/shutong-upgrade/src/snapshot.rs",
    "crates/shutong-upgrade/src/state_machine.rs",
    "desktop/ui/dist/index.html",
];

pub(crate) fn runtime_build_id() -> String {
    static CACHE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| sources_fingerprint(RUNTIME_FINGERPRINT_INPUTS)).clone()
}

/// M9 可测核心：按序对各源串做长度前缀（防拼接歧义）+ 内容的 SHA-256，输出 hex。
/// 同输入必同指纹（确定性）；任一源串改一个字节指纹即变（敏感性）。
pub(crate) fn sources_fingerprint(parts: &[&[u8]]) -> String {
    use sha2::{Digest, Sha256};
    let mut digest = Sha256::new();
    for p in parts {
        digest.update(&(p.len() as u64).to_le_bytes());
        digest.update(p);
    }
    format!("{:x}", digest.finalize())
}
pub(crate) const MODEL_URL: &str = "https://huggingface.co/PeterAM4/Qwen3-Embedding-0.6B-GGUF/resolve/main/Qwen3-Embedding-0.6B-Q4_K_M-imat.gguf";
pub(crate) const MODEL_SHA256: &str = "4d0f2e6e4132e96a0a0eac04cebfd11ff08cee89d3128aba6b276ae06f808c30";
/// GGUF 主文件最小就位尺寸——Qwen3-4B-Q4_K_M 约 2.4GB，
/// 1GB 下限滤掉截断/半截件，防「已就位」误判（local_llm:installed_at 与下载跳过判定共用）
pub(crate) const MODEL_MIN_GGUF_BYTES: u64 = 1024 * 1024 * 1024;
pub(crate) static MODEL_DOWNLOADING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub(crate) static MODEL_DOWNLOADED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub(crate) static MODEL_TOTAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub(crate) static MODEL_ERROR: std::sync::OnceLock<std::sync::Mutex<String>> = std::sync::OnceLock::new();

/// 统一数据根解析（shutong_home::data_paths）：
/// 1. 显式非空 ST_HOME 优先（保留 macOS ~/.shutong、Docker /app/data、临时隔离与符号链接语义）。
/// 2. 未设 ST_HOME 且位于仓库目录内 → <repo>/data（无论从仓库根、desktop/ 或 apps/kernel/ 启动）。
/// 3. 未设 ST_HOME 且位于仓库外 → 平台安全默认目录（绝不再回退 ../data）。
pub(crate) fn data_root() -> String {
    let resolved = shutong_home::resolve_data_paths_current();
    let root = resolved.data_root.to_string_lossy().into_owned();
    #[cfg(test)]
    {
        let st_home_set = std::env::var("ST_HOME")
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false);
        if let Some(msg) = g6_test_data_root_guard(&root, st_home_set) {
            panic!("{msg}");
        }
    }
    root
}
/// data 下相对路径 → 绝对路径（data_file("config.json")）
pub(crate) fn data_file(rel: &str) -> String {
    format!("{}/{}", data_root(), rel)
}

// ═══ ：自 obs.rs 搬入存储引导族（保持原有行为）═══
#[allow(dead_code)]
pub(crate) const KERNEL_DB: &str = "kernel.db"; // 兼容旧版开发布局：desktop/kernel.db（target 外，gitignore 内）

/// 测试隔离：ST_KERNEL_DB 环境变量可覆盖库路径（冒烟/对拍不污染运行库）。
/// 统一经 shutong_home::data_paths 解析：
/// - ST_KERNEL_DB 最高优先级；
/// - 显式 ST_HOME → $ST_HOME/kernel.db；
/// - 仓库内未设 ST_HOME → 兼容唯一存在的 desktop/kernel.db 或 data/kernel.db；
/// - 仓库外 → <data_root>/kernel.db。
pub(crate) fn kernel_db() -> String {
    shutong_home::resolve_data_paths_current()
        .kernel_db
        .to_string_lossy()
        .into_owned()
}

/// 启动前数据路径歧义诊断：发现多套有效候选 DB/数据目录且未显式指定 ST_HOME / ST_KERNEL_DB
/// 时明确报错退出，绝不静默选错、覆盖或误建空库。
pub(crate) fn check_data_path_ambiguity() -> Result<(), String> {
    let resolved = shutong_home::resolve_data_paths_current();
    if let Some(amb) = resolved.ambiguity {
        return Err(shutong_home::format_ambiguity_error(&amb));
    }
    Ok(())
}

/// 当前内核支持的最高 kernel.db schema 版本（PRAGMA user_version）。
pub(crate) const CURRENT_SCHEMA_VERSION: i32 = 12;

/// 数据库前向版本保护：拒绝旧版内核打开由更高版本写出的数据库，避免不可逆结构破坏。
pub(crate) fn check_schema_version_compatible(db_version: i32) -> Result<(), String> {
    if db_version > CURRENT_SCHEMA_VERSION {
        return Err(format!(
            "数据库 schema 版本（v{db_version}）高于当前内核支持上限（v{CURRENT_SCHEMA_VERSION}），拒绝降级打开以免损坏数据。请升级内核后重试。"
        ));
    }
    Ok(())
}

/// E4v10：queue.db/usage.db 并入 kernel.db（KG 归一 v8 先例）。
/// 源不存在 → Ok(false)（fresh 安装/已迁完）；迁移成功 rename .merged-v10 归档（观察期）。
/// 表与索引按源 schema 原样重建（CREATE TABLE AS SELECT 丢约束，不用）；单事务原子。
pub(crate) fn merge_side_dbs_into_kernel(kernel: &Connection) -> Result<bool, String> {
    let mut merged = false;
    for side in ["queue.db", "usage.db"] {
        let path = data_file(side);
        if !Path::new(&path).exists() { continue; }
        let att = format!("side_{}", side.trim_end_matches(".db"));
        let p = path.replace('\'', "''");
        kernel.execute(&format!("ATTACH DATABASE '{p}' AS {att}"), [])
            .map_err(|e| format!("{side} ATTACH: {e}"))?;
        let result = (|| -> Result<(), String> {
            let tx = kernel.unchecked_transaction().map_err(|e| e.to_string())?;
            let objs: Vec<(String, String)> = tx.prepare(&format!(
                "SELECT name, sql FROM {att}.sqlite_master WHERE type IN ('table','index') AND sql IS NOT NULL AND name NOT LIKE 'sqlite_%'"))
                .and_then(|mut s| s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                    .map(|it| it.filter_map(|x| x.ok()).collect()))
                .map_err(|e| format!("{side} 读 schema: {e}"))?;
            for (name, sql) in &objs {
                // main 已有同名对象（理论不冲突，防御性跳过）——归一以 main 现状为准
                let exists: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE name=?", [name], |r| r.get(0))
                    .unwrap_or(0);
                if exists > 0 { continue; }
                tx.execute_batch(&format!("{sql};")).map_err(|e| format!("{side} 建 {name}: {e}"))?;
            }
            let tables: Vec<String> = objs.iter().filter(|(_n, s)| s.starts_with("CREATE TABLE"))
                .map(|(n, _)| n.clone()).collect();
            for tb in &tables {
                // 引号统一 "..."（演练实测 .["..."] 混用形式被 SQLite 拒——count 静默回落 0
                // 跳过 INSERT=空表假成功， E4 演练抓回）；count 失败显式报错不吞。
                let q = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
                let n: i64 = tx.query_row(
                    &format!("SELECT COUNT(*) FROM {att}.{}", q(tb)), [],
                    |r| r.get(0)).map_err(|e| format!("{side} 数 {tb}: {e}"))?;
                if n > 0 {
                    // commit 与 rename 之间崩溃 → 重试撞 PK 永久卡死的
                    // 幂等修复——按 main 侧已迁行数对账：0=首迁原样 INSERT；≥源行数=上次已
                    // 迁完直接跳过；部分迁入时，有 PK 表 INSERT OR IGNORE 续传（撞车行=上次
                    // 已提交行），无 PK 表（如 llm_usage）DELETE 后全量重灌（行数精确收敛，
                    // OR IGNORE 对无 PK 表无法去重）。
                    let m: i64 = tx.query_row(
                        &format!("SELECT COUNT(*) FROM main.{}", q(tb)), [],
                        |r| r.get(0)).map_err(|e| format!("{side} 数 main.{tb}: {e}"))?;
                    if m >= n {
                        eprintln!("[migrate] v10 {side}.{tb}: main 已有 {m}/{n} 行，视为已迁跳过");
                        continue;
                    }
                    let has_pk: i64 = tx.query_row(
                        &format!("SELECT COUNT(*) FROM {att}.pragma_table_info('{}') WHERE pk>0", tb),
                        [], |r| r.get(0)).map_err(|e| format!("{side} 探 {tb} PK: {e}"))?;
                    let affected = if m == 0 {
                        tx.execute(
                            &format!("INSERT INTO main.{} SELECT * FROM {att}.{}", q(tb), q(tb)), [])
                            .map_err(|e| format!("{side} 迁 {tb}: {e}"))?
                    } else if has_pk > 0 {
                        tx.execute(
                            &format!("INSERT OR IGNORE INTO main.{} SELECT * FROM {att}.{}", q(tb), q(tb)), [])
                            .map_err(|e| format!("{side} 续迁 {tb}: {e}"))?
                    } else {
                        tx.execute(&format!("DELETE FROM main.{}", q(tb)), [])
                            .map_err(|e| format!("{side} 清续迁 {tb}: {e}"))?;
                        tx.execute(
                            &format!("INSERT INTO main.{} SELECT * FROM {att}.{}", q(tb), q(tb)), [])
                            .map_err(|e| format!("{side} 重灌 {tb}: {e}"))?
                    };
                    eprintln!("[migrate] v10 {side}.{tb}: {affected}/{n} 行");
                }
            }
            tx.commit().map_err(|e| e.to_string())
        })();
        kernel.execute(&format!("DETACH DATABASE {att}"), []).ok();
        result?;
        let arch = format!("{path}.merged-v10");
        std::fs::rename(&path, &arch).map_err(|e| format!("{side} 归档改名: {e}"))?;
        eprintln!("[migrate] v10 {side} → kernel.db 完成（归档 {arch}）");
        merged = true;
    }
    Ok(merged)
}

/// R4av9 迁移体抽出：chunks.alias_tokens 列幂等补齐（init 与单测共用同一实现）
pub(crate) fn chunks_ensure_alias_column(kernel: &Connection) {
    let has_alias: i64 = kernel.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('chunks') WHERE name='alias_tokens'",
        [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    if has_alias == 0 {
        kernel.execute_batch(
            "ALTER TABLE chunks ADD COLUMN alias_tokens TEXT NOT NULL DEFAULT '';")
            .expect("迁移:chunks.alias_tokens 列");
    }
}

/// H6 v11 迁移体抽出：chunks.occurred_start/occurred_end 幂等补齐 + 部分索引
/// （init 与单测共用同一实现，v9 同型）。occurred=事件有效时间（ISO8601 可空，
/// NULL=未提取到不猜）；部分索引只覆盖 occurred 非空子集——存量回填前零命中零开销。
pub(crate) fn chunks_ensure_occurred_columns(kernel: &Connection) {
    for col in ["occurred_start", "occurred_end"] {
        let has: i64 = kernel.query_row(
            &format!("SELECT COUNT(*) FROM pragma_table_info('chunks') WHERE name='{col}'"),
            [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
        if has == 0 {
            kernel.execute_batch(&format!("ALTER TABLE chunks ADD COLUMN {col} TEXT;"))
                .expect("迁移:chunks occurred 双列");
        }
    }
    let _ = kernel.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_chunks_occurred ON chunks(occurred_start) WHERE occurred_start IS NOT NULL;");
}

/// ═══ ：chunk_overrides 检索块覆写编辑层 ═══
/// 铁律：chunks.text 禁改（retrieval.rs chunks_stamp 段明令注释）——人工修正文本只进
/// chunk_overrides 新表，检索/详情读取时叠加展示，原块原封不动。
/// 键 = (file, text_hash)，hash = sha256(原块全文) 十六进制小写。重灌哈希重挂自动成立：
/// write_document 重灌后 rowid 变，但文本未变的块 hash 相同 → 覆写自然挂回新块；
/// 文本变了 → hash 不匹配 → 自然失活（行保留作历史，不应用），无需 ingest 侧改动。
/// 同 (file,section) 多块的内容歧义也因 hash 唯一性消除。空间语义：chunks 虽带
/// space_id，但 (file,hash) 已全局唯一（同文件同文本必同 hash），覆写键不需 space 列。
/// 建表走 init 无条件幂等 CREATE IF NOT EXISTS（ingest_anomalies 先例：纯加表无数据
/// 回填，不入 user_version 迁移链），存量库随下次启动获得。
pub(crate) const CHUNK_OVERRIDES_DDL: &str =
    "CREATE TABLE IF NOT EXISTS chunk_overrides(
       id INTEGER PRIMARY KEY, file TEXT NOT NULL, section TEXT,
       text_hash TEXT NOT NULL, override_text TEXT NOT NULL,
       revision INTEGER NOT NULL DEFAULT 1, source TEXT,
       created_at TEXT, updated_at TEXT, UNIQUE(file, text_hash));";

/// chunk 文本指纹——sha256 全文十六进制（小写）。覆写键半边；入库/检索两侧共用
/// 同一实现（本函数），杜绝双侧算法漂移致覆写永远挂不上。
pub(crate) fn chunk_text_hash(text: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut d = Sha256::new();
    d.update(text.as_bytes());
    format!("{:x}", d.finalize())
}

/// 批量查块覆写（do_hybrid 装配点 / source_detail 块列表共用）。
/// SQL 侧只按 hash IN 一次查询（≤top_n 条命中块的 hash）；hash=sha256(text)，跨文件
/// 同文同 hash，故取回后客户端按 (file, hash) 精确配对——A 文件的覆写绝不串挂 B 文件
/// 的同文块。只读覆写表，chunks.text 禁改红线不受影响；表缺（旧测试夹具/未初始化库）
/// 降级空映射，检索/详情不因覆写层缺席而失败。
pub(crate) fn chunk_overrides_lookup(
    conn: &Connection, pairs: &[(String, String)],
) -> std::collections::HashMap<(String, String), (String, i64)> {
    let mut out = std::collections::HashMap::new();
    if pairs.is_empty() { return out; }
    let hashes: std::collections::BTreeSet<&str> =
        pairs.iter().map(|(_, h)| h.as_str()).collect();
    let placeholders = hashes.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let sql = format!(
        "SELECT file, text_hash, override_text, revision FROM chunk_overrides \
         WHERE text_hash IN ({placeholders})");
    let Ok(mut st) = conn.prepare(&sql) else { return out; };
    let want: std::collections::HashSet<(&str, &str)> =
        pairs.iter().map(|(f, h)| (f.as_str(), h.as_str())).collect();
    if let Ok(rows) = st.query_map(
        rusqlite::params_from_iter(hashes.iter()),
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?,
                r.get::<_, String>(2)?, r.get::<_, i64>(3)?))) {
        for (f, h, otext, rev) in rows.filter_map(row_ok) {
            if want.contains(&(f.as_str(), h.as_str())) {
                out.insert((f, h), (otext, rev));
            }
        }
    }
    out
}

/// 全新安装初始化：零数据也必须能启动并展示空工作区。
pub(crate) fn init_empty_storage() {
    std::fs::create_dir_all(data_root()).expect("创建数据目录");
    std::fs::create_dir_all(data_file("wiki")).ok();
    std::fs::create_dir_all(data_file("logs")).ok();

    let kernel = Connection::open(kernel_db()).expect("初始化 kernel.db");
    // 前向版本保护：在执行任何建表、PRAGMA 或迁移前检查 user_version，拒绝降级打开。
    let initial_sver: i32 = kernel
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .inspect_err(qr_noise)
        .unwrap_or(0);
    if let Err(msg) = check_schema_version_compatible(initial_sver) {
        panic!("{msg}");
    }
    kernel.execute_batch(
        "PRAGMA journal_mode=WAL;
         CREATE TABLE IF NOT EXISTS memories(
           id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
           importance REAL, labels TEXT, status TEXT, vector BLOB,
           origin TEXT NOT NULL DEFAULT 'python');
         CREATE TABLE IF NOT EXISTS kg_entities(
           name TEXT PRIMARY KEY, type TEXT, desc TEXT, vector BLOB);
         CREATE TABLE IF NOT EXISTS kg_relations(
           a TEXT, b TEXT, type TEXT, source TEXT, weight REAL,
           PRIMARY KEY(a,b,type,source));
         CREATE TABLE IF NOT EXISTS chunks(
           id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT,
           text TEXT, vector BLOB, vector_i8 BLOB, origin TEXT NOT NULL DEFAULT 'python',
           alias_tokens TEXT NOT NULL DEFAULT '',
           occurred_start TEXT, occurred_end TEXT);
         CREATE INDEX IF NOT EXISTS idx_chunks_file ON chunks(file);
         CREATE TABLE IF NOT EXISTS ingest_ledger(
           file TEXT PRIMARY KEY, sig TEXT, ingested_at TEXT);
         CREATE TABLE IF NOT EXISTS entities(name TEXT PRIMARY KEY, count INTEGER);
         CREATE TABLE IF NOT EXISTS cooccur(a TEXT, b TEXT, n INTEGER, PRIMARY KEY(a,b));
         CREATE TABLE IF NOT EXISTS pending(
           id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
           importance REAL, confidence REAL, source_ref TEXT, created_at TEXT);
         CREATE TABLE IF NOT EXISTS queue(
           id INTEGER PRIMARY KEY AUTOINCREMENT, kind TEXT, payload TEXT,
           status TEXT DEFAULT 'queued', created_at TEXT, finished_at TEXT DEFAULT '');",
    ).expect("初始化 kernel schema");
    // 零产出审计表——「存进去了但查不到」的静默失败留痕（日志告警/简报汇总/reprocess
    // 修复闭环共用；resolved_at=修复闭环标记，审计行不物理删除，简报只数未解决）
    kernel.execute_batch(
        "CREATE TABLE IF NOT EXISTS ingest_anomalies(
           id INTEGER PRIMARY KEY AUTOINCREMENT, time TEXT, source TEXT, path TEXT,
           reason TEXT, stage TEXT, resolved_at TEXT NOT NULL DEFAULT '');"
    ).expect("初始化 ingest_anomalies 表");
    // 块覆写表随 init 建（无条件幂等，常量 DDL 单一真相源——写侧 handler 懒建兜底
    // 同引此常量，杜绝两处 DDL 漂移）
    kernel.execute_batch(CHUNK_OVERRIDES_DDL).expect("初始化 chunk_overrides 表");

    // 版本化迁移 v0→v1：旧库补 origin 列（全新库建表已含，ALTER 幂等跳过）
    let mut sver: i32 = kernel.query_row("PRAGMA user_version", [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    if sver < 1 {
        for t in ["memories", "chunks"] {
            let has_col: i64 = kernel.query_row(
                &format!("SELECT COUNT(*) FROM pragma_table_info('{t}') WHERE name='origin'"),
                [], |r| r.get(0)).unwrap_or(0);
            if has_col == 0 {
                kernel.execute_batch(
                    &format!("ALTER TABLE {t} ADD COLUMN origin TEXT NOT NULL DEFAULT 'python';")
                ).expect("迁移:补 origin 列");
            }
        }
        kernel.execute_batch("PRAGMA user_version = 1;").expect("迁移:置版本号");
        sver = 1;
    }
    // v1→v2：kg_relations 关系来源与修改者留痕
    if sver < 2 {
        for col in ["created_by", "updated_by"] {
            let has_col: i64 = kernel.query_row(
                &format!("SELECT COUNT(*) FROM pragma_table_info('kg_relations') WHERE name='{col}'"),
                [], |r| r.get(0)).unwrap_or(0);
            if has_col == 0 {
                kernel.execute_batch(
                    &format!("ALTER TABLE kg_relations ADD COLUMN {col} TEXT NOT NULL DEFAULT '';")
                ).expect("迁移:kg_relations 留痕列");
            }
        }
        kernel.execute_batch("PRAGMA user_version = 2;").expect("迁移:置版本号 v2");
    }
    // v2→v3：审裁计划持久化（状态/对象版本/过期/执行结果）+ 审计事件表
    if sver < 2 { sver = 2; }
    if sver < 3 {
        kernel.execute_batch(
            "CREATE TABLE IF NOT EXISTS adjudication_plans(
               plan_id TEXT PRIMARY KEY, mem_a TEXT, mem_b TEXT, action TEXT,
               note TEXT, created_at TEXT);
             ALTER TABLE adjudication_plans ADD COLUMN status TEXT NOT NULL DEFAULT 'pending';
             ALTER TABLE adjudication_plans ADD COLUMN ver_a TEXT NOT NULL DEFAULT '';
             ALTER TABLE adjudication_plans ADD COLUMN ver_b TEXT NOT NULL DEFAULT '';
             ALTER TABLE adjudication_plans ADD COLUMN expires_at TEXT NOT NULL DEFAULT '';
             ALTER TABLE adjudication_plans ADD COLUMN applied_result TEXT NOT NULL DEFAULT '';
             CREATE TABLE IF NOT EXISTS adjudication_audit(
               id INTEGER PRIMARY KEY AUTOINCREMENT, plan_id TEXT, event TEXT,
               detail TEXT, ts TEXT);"
        ).expect("迁移:审裁 v3");
        kernel.execute_batch("PRAGMA user_version = 3;").expect("迁移:置版本号 v3");
    }
    // v3→v4：实体归档列（不物理删除）+ 合并计划表
    if sver < 4 {
        kernel.execute_batch(
            "ALTER TABLE kg_entities ADD COLUMN archived INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE kg_entities ADD COLUMN merged_into TEXT NOT NULL DEFAULT '';
             CREATE TABLE IF NOT EXISTS entity_merge_plans(
               plan_id TEXT PRIMARY KEY, from_name TEXT, to_name TEXT, status TEXT NOT NULL DEFAULT 'pending',
               journal TEXT NOT NULL DEFAULT '', created_at TEXT NOT NULL DEFAULT '',
               expires_at TEXT NOT NULL DEFAULT '', applied_result TEXT NOT NULL DEFAULT '');"
        ).expect("迁移:实体合并 v4");
        kernel.execute_batch("PRAGMA user_version = 4;").expect("迁移:置版本号 v4");
    }
    // v4→v5：Spaces——空间表 + 关键表 space_id 注入（默认空间回填）
    if sver < 5 {
        kernel.execute_batch(
            "CREATE TABLE IF NOT EXISTS spaces(
               id TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE, created_at TEXT NOT NULL);
             INSERT OR IGNORE INTO spaces(id,name,created_at)
               VALUES('default','默认空间', datetime('now'));").expect("迁移:spaces 表");
        for t in ["memories", "chunks", "kg_entities", "pending", "artifacts"] {
            let has: i64 = kernel.query_row(
                &format!("SELECT COUNT(*) FROM pragma_table_info('{t}') WHERE name='space_id'"),
                [], |r| r.get(0)).unwrap_or(0);
            if has == 0 && kernel.query_row(
                &format!("SELECT COUNT(*) FROM pragma_table_info('{t}')"),
                [], |r| r.get::<_,i64>(0)).unwrap_or(0) > 0 {
                kernel.execute_batch(&format!(
                    "ALTER TABLE {t} ADD COLUMN space_id TEXT NOT NULL DEFAULT 'default';"))
                    .expect("迁移:space_id");
            }
        }
        kernel.execute_batch("PRAGMA user_version = 5;").expect("迁移:置版本号 v5");
    }
    // Idempotently ensure spaces.language exists on kernel.db without modifying user_version.
    {
        let has_tbl: i64 = kernel.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('spaces')",
            [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
        if has_tbl > 0 {
            let has_lang: i64 = kernel.query_row(
                "SELECT COUNT(*) FROM pragma_table_info('spaces') WHERE name='language'",
                [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
            if has_lang == 0 {
                kernel.execute_batch(
                    "ALTER TABLE spaces ADD COLUMN language TEXT NOT NULL DEFAULT '';")
                    .expect("kernel.db:spaces.language");
            }
        }
    }
    // v6：同步 MVP——memories.rev + 客户端 outbox + 服务端幂等 inbox + 设备元数据
    // 无条件幂等执行（全守卫，防 sver 状态不一致导致漏建）；版本号写入加 sver 门
    // （F 修2）：无条件回写 6 会把高版本库打回 6（版本只升不降）
    {
        let has_rev: i64 = kernel.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('memories') WHERE name='rev'",
            [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
        if has_rev == 0 {
            kernel.execute_batch("ALTER TABLE memories ADD COLUMN rev INTEGER NOT NULL DEFAULT 0;")
                .expect("迁移:memories.rev");
        }
        kernel.execute_batch(
            "CREATE TABLE IF NOT EXISTS outbox(
               id INTEGER PRIMARY KEY AUTOINCREMENT, event_id TEXT UNIQUE,
               space_id TEXT NOT NULL DEFAULT 'default', object_type TEXT NOT NULL,
               object_id TEXT NOT NULL, op TEXT NOT NULL, base_revision INTEGER NOT NULL,
               revision INTEGER NOT NULL, payload TEXT NOT NULL, created_at TEXT,
               pushed_at TEXT, reject_count INTEGER NOT NULL DEFAULT 0, dead_lettered INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE IF NOT EXISTS sync_inbox(
               event_id TEXT PRIMARY KEY, space_id TEXT, object_type TEXT, object_id TEXT,
               op TEXT, revision INTEGER, payload TEXT, server_seq INTEGER, received_at TEXT);
             CREATE TABLE IF NOT EXISTS sync_meta(key TEXT PRIMARY KEY, value TEXT);")
            .expect("迁移:同步表");
        // #3：存量库补 outbox 新列（守卫式，已存在列=常态噪音）
        for col_ddl in [
            "ALTER TABLE outbox ADD COLUMN reject_count INTEGER NOT NULL DEFAULT 0;",
            "ALTER TABLE outbox ADD COLUMN dead_lettered INTEGER NOT NULL DEFAULT 0;",
        ] { let _ = kernel.execute_batch(col_ddl); }
        // server_seq 唯一索引——单语句原子取号后残余冲突显式报错而非静默同号。
        // 存量库若有旧竞态产生的重号，索引建不起来：不能挡启动（不 panic），留痕待清理
        if let Err(e) = kernel.execute_batch(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_sync_inbox_seq ON sync_inbox(server_seq);") {
            log_event("warn", "sync", &format!("sync_inbox server_seq 唯一索引未建（存量重号待清理）: {e}"));
        }
        if sver < 6 {
            kernel.execute_batch("PRAGMA user_version = 6;").expect("迁移:置版本号 v6");
        }
    }
    // 尾项：派生表（entities/cooccur）space_id——随 chunks 重建保持空间归属
    {
        for t in ["entities", "cooccur"] {
            let has: i64 = kernel.query_row(
                &format!("SELECT COUNT(*) FROM pragma_table_info('{t}') WHERE name='space_id'"),
                [], |r| r.get(0)).unwrap_or(0);
            if has == 0 {
                kernel.execute_batch(&format!(
                    "ALTER TABLE {t} ADD COLUMN space_id TEXT NOT NULL DEFAULT 'default';"))
                    .expect("迁移:派生表 space_id");
            }
        }
    }
    // v7：memories.source_ref——会话/消息来源回指（THREAD-01 derivations 证据链）
    // 迁移体无条件幂等（列守卫）；版本号写入加 sver 门（F 修2，v6 同族：只升不降）
    {
        let has_src: i64 = kernel.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('memories') WHERE name='source_ref'",
            [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
        if has_src == 0 {
            kernel.execute_batch("ALTER TABLE memories ADD COLUMN source_ref TEXT NOT NULL DEFAULT '';")
                .expect("迁移:memories.source_ref");
        }
        if sver < 7 {
            kernel.execute_batch("PRAGMA user_version = 7;").expect("迁移:置版本号 v7");
        }
    }
    // v8：图谱库归一——entities.db（真相源）并入 kernel.db 单库。
    // 无条件尝试：源不存在=fresh install 无可迁（Ok(false) 置 8）；Err 不置 8（下次启动重试）；
    // sver>=8 但源仍在（历史半迁/rename 失败）也重跑——迁移全守卫幂等，rename 归档即收敛守卫。
    // 启动早期无后台线程并发，锁窗口安全。
    // F 修2（R 评审#2）：版本号写入加 sver 门——原无条件回写 8 会把已过 v12 的库
    // 打回 8（版本隔次启动摆动的第一环）；迁移体重跑语义保留，只停版本号回退
    {
        kg_ensure_union_schema(&kernel).expect("迁移:kg 并集 schema");
        match kg_merge_entities_into_kernel(&kernel, &data_file("entities.db")) {
            Ok(_) => {
                if sver < 8 {
                    kernel.execute_batch("PRAGMA user_version = 8;").expect("迁移:置版本号 v8");
                }
            }
            Err(e) => { eprintln!("[migrate] v8 图谱库归一失败（下次启动重试）: {e}"); }
        }
    }
    // R4av9：chunks.alias_tokens——入库 alias 互灌列。
    // 存笔记标题词面原文（'\n' 连接，''=无 alias），bm25 词袋消费（build_tokens，tf=1 set 语义）；
    // 向量路零改动、零重嵌。列外于 chunks_stamp（COUNT/MAX(id) 口径不动）——写路径纪律：
    // 任何 UPDATE alias_tokens 的路径必须可达 resident_mark_reload/notify
    //（纪律断言单测 r4a_alias_write_path_discipline 锚定）。幂等：与 v1 origin 同型守卫。
    if sver < 9 {
        chunks_ensure_alias_column(&kernel);
        kernel.execute_batch("PRAGMA user_version = 9;").expect("迁移:置版本号 v9");
    }
    // E4v10：queue/usage 边库归一——并入 kernel.db（KG 归一 v8 先例二期）。
    // 表名零冲突已核实（jobs/automation_*/job_runs/access_log/llm_usage/query_log 不在 kernel.db）。
    // memory.db 不归并：五表与 kernel 镜像表同名（memories/pending/spaces/adjudication_*），
    // 「归并」实为真相源/镜像架构统一。
    // 无条件尝试（v8 同型）：源不存在=Ok 置 10；Err 不置（重试）；幂等守卫。
    // F 修2：版本号写入加 sver 门（v8 同族）——无条件回写 10 是版本摆动的最后一环
    {
        match merge_side_dbs_into_kernel(&kernel) {
            Ok(_) => {
                if sver < 10 {
                    kernel.execute_batch("PRAGMA user_version = 10;").expect("迁移:置版本号 v10");
                }
            }
            Err(e) => { eprintln!("[migrate] v10 边库归一失败（下次启动重试）: {e}"); }
        }
    }
    // H6 v11：chunks.occurred_start/occurred_end——双时间轴有效时间列（回顾：补录常晚于
    // 事故，摄入时间≠事件时间；hindsight 调研）。无条件幂等执行（v6 同型全守卫，
    // 避免并行迁移版本号冲突漏建列）：occurred 全空时新鲜度回落现时间列=行为零漂移；
    // 存量回填走 POST /api/admin/backfill_occurred（纯增量元数据，不重嵌不动文本）。
    {
        chunks_ensure_occurred_columns(&kernel);
        if sver < 11 {
            kernel.execute_batch("PRAGMA user_version = 11;").expect("迁移:置版本号 v11");
        }
    }
    // N1v12：实体主题归一期 1——entity_canon 映射表 + 确定性
    // 规则灌入（见 canon.rs）。
    // 建表无条件幂等（H6 同型防迁移冲突漏建表）；规则灌入一次性（sver 门）——
    // 回滚语义依赖：DELETE FROM entity_canon + entities_rebuild 后图谱回现状。
    // F 修2（R 评审#2）后该声明跨重启成立：v6/v7/v8/v10 版本号写入已加 sver 门
    //（此前四块无条件回写致版本 12↔10 隔次启动摆动、本门随摆动每两次启动重放一次
    // populate——回滚后重启规则行被静默回灌；迁移体重跑语义保留，只停版本号回退）。
    // 灌入 Err 不置 12（v8 同型下次启动重试）；entities/kg_entities 表缺时 populate
    // 按空宇宙降级（fresh 安装零行，无害）。
    {
        crate::canon::entity_canon_ensure(&kernel).expect("迁移:entity_canon 表");
        if sver < 12 {
            match crate::canon::entity_canon_populate_in(&kernel) {
                Ok(audit) => {
                    eprintln!("[migrate] v12 entity_canon 确定性归一灌入: {audit}");
                    kernel.execute_batch("PRAGMA user_version = 12;")
                        .expect("迁移:置版本号 v12");
                }
                Err(e) => eprintln!("[migrate] v12 entity_canon 灌入失败（下次启动重试）: {e}"),
            }
        }
    }

    let memory = Connection::open(data_file("memory.db")).expect("初始化 memory.db");
    // 审裁计划/审计在 memory.db（同表扩展；逐列守卫兼容老库）
    {
        memory.execute_batch(
            "CREATE TABLE IF NOT EXISTS adjudication_plans(
               plan_id TEXT PRIMARY KEY, mem_a TEXT, mem_b TEXT, action TEXT,
               note TEXT, created_at TEXT);
             CREATE TABLE IF NOT EXISTS adjudication_audit(
               id INTEGER PRIMARY KEY AUTOINCREMENT, plan_id TEXT, event TEXT,
               detail TEXT, ts TEXT);").expect("memory.db:审裁表");
        for col in ["status", "ver_a", "ver_b", "expires_at", "applied_result"] {
            let has: i64 = memory.query_row(
                &format!("SELECT COUNT(*) FROM pragma_table_info('adjudication_plans') WHERE name='{col}'"),
                [], |r| r.get(0)).unwrap_or(0);
            if has == 0 {
                let def = if col == "status" { "'pending'" } else { "''" };
                memory.execute_batch(&format!(
                    "ALTER TABLE adjudication_plans ADD COLUMN {col} TEXT NOT NULL DEFAULT {def};")
                ).expect("memory.db:plans 列");
            }
        }
    memory.execute_batch(
        "PRAGMA journal_mode=WAL;
         CREATE TABLE IF NOT EXISTS memories(
           id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
           importance REAL DEFAULT 0.5, labels TEXT DEFAULT '', source_ref TEXT DEFAULT '',
           created_at TEXT DEFAULT '', status TEXT DEFAULT 'active', supersedes TEXT DEFAULT '',
           owner TEXT DEFAULT 'shared', last_confirmed TEXT DEFAULT '',
           claim_status TEXT DEFAULT 'asserted', importance_cap REAL DEFAULT 1.0,
           relation TEXT DEFAULT '', is_latest INTEGER DEFAULT 1,
           valid_from TEXT DEFAULT '', valid_to TEXT DEFAULT '', cognitive_type TEXT DEFAULT '',
           follow_up_at TEXT DEFAULT '', source_grounding TEXT DEFAULT '',
           hit_count INTEGER NOT NULL DEFAULT 0, last_accessed_at TEXT NOT NULL DEFAULT '');
         CREATE TABLE IF NOT EXISTS flags(
           id TEXT PRIMARY KEY, kind TEXT, mem_ids TEXT, reason TEXT,
           status TEXT DEFAULT 'open', created_at TEXT, expires_at TEXT DEFAULT '',
           deferred_until TEXT DEFAULT '');
         CREATE TABLE IF NOT EXISTS links(
           src TEXT, dst TEXT, relation TEXT, title TEXT DEFAULT '', created_at TEXT,
           confidence REAL DEFAULT 1.0, status TEXT DEFAULT 'active',
           PRIMARY KEY(src,dst,relation));
         CREATE TABLE IF NOT EXISTS crystals(
           id TEXT PRIMARY KEY, title TEXT, content TEXT, mem_ids TEXT,
           score REAL DEFAULT 0, updated_at TEXT DEFAULT '');
         CREATE TABLE IF NOT EXISTS artifacts(
           id TEXT, version INTEGER, title TEXT, kind TEXT, content_md TEXT,
           source_refs TEXT, created_at TEXT, updated_at TEXT, PRIMARY KEY(id,version));
         CREATE TABLE IF NOT EXISTS skills(
           id TEXT PRIMARY KEY, name TEXT, body TEXT, enabled INTEGER DEFAULT 1,
           created_at TEXT DEFAULT '');
         CREATE TABLE IF NOT EXISTS insights(
           id INTEGER PRIMARY KEY AUTOINCREMENT, content TEXT, created_at TEXT DEFAULT '');
         CREATE TABLE IF NOT EXISTS adjudication_plans(
           plan_id TEXT PRIMARY KEY, mem_a TEXT, mem_b TEXT, action TEXT,
           note TEXT, created_at TEXT);
         CREATE TABLE IF NOT EXISTS session_handoffs(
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
    ).expect("初始化 memory schema");

    // v5（memory.db 侧）：spaces 表 + memories.space_id
    memory.execute_batch(
        "CREATE TABLE IF NOT EXISTS spaces(
           id TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE, created_at TEXT NOT NULL);
         INSERT OR IGNORE INTO spaces(id,name,created_at)
           VALUES('default','默认空间', datetime('now'));").ok();
    let has_space_lang: i64 = memory.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('spaces') WHERE name='language'",
        [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    if has_space_lang == 0 {
        memory.execute_batch(
            "ALTER TABLE spaces ADD COLUMN language TEXT NOT NULL DEFAULT '';")
            .expect("memory.db:spaces.language");
    }
    let has_space: i64 = memory.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('memories') WHERE name='space_id'",
        [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    if has_space == 0 {
        memory.execute_batch(
            "ALTER TABLE memories ADD COLUMN space_id TEXT NOT NULL DEFAULT 'default';")
            .expect("memory.db:memories.space_id");
    }
    // 接地留痕——asserted 确认必须落一句话依据
    let has_ground: i64 = memory.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('memories') WHERE name='source_grounding'",
        [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    if has_ground == 0 {
        memory.execute_batch(
            "ALTER TABLE memories ADD COLUMN source_grounding TEXT NOT NULL DEFAULT '';")
            .expect("memory.db:memories.source_grounding");
    }
    // M1-：双时间戳——event_date 记事情发生日（空=回落 created_at 记录日）
    let has_event: i64 = memory.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('memories') WHERE name='event_date'",
        [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    if has_event == 0 {
        memory.execute_batch(
            "ALTER TABLE memories ADD COLUMN event_date TEXT NOT NULL DEFAULT '';")
            .expect("memory.db:memories.event_date");
    }
    // 使用信号回流——命中计数与最近访问时间（importance 衰减续期基准，
    // review_queue 闲置基准改为 COALESCE(last_accessed_at, created_at)）
    for (col, ddl) in [
        ("hit_count", "ALTER TABLE memories ADD COLUMN hit_count INTEGER NOT NULL DEFAULT 0;"),
        ("last_accessed_at", "ALTER TABLE memories ADD COLUMN last_accessed_at TEXT NOT NULL DEFAULT '';"),
        ("scope", "ALTER TABLE memories ADD COLUMN scope TEXT NOT NULL DEFAULT '';"),
        ("source_kind", "ALTER TABLE memories ADD COLUMN source_kind TEXT NOT NULL DEFAULT '';"),
        ("corroborated_count", "ALTER TABLE memories ADD COLUMN corroborated_count INTEGER NOT NULL DEFAULT 0;"),
    ] {
        let has: i64 = memory.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('memories') WHERE name=?1",
            [col], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
        if has == 0 {
            memory.execute_batch(ddl).expect("memory.db:memories 使用信号/scope 列");
        }
    }
    // M2-：结晶归档标记——stale 裁决落此（0=现行，1=已归档不再进列表/检索）
    let has_arch: i64 = memory.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('crystals') WHERE name='archived'",
        [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    if has_arch == 0 {
        memory.execute_batch(
            "ALTER TABLE crystals ADD COLUMN archived INTEGER NOT NULL DEFAULT 0;")
            .expect("memory.db:crystals.archived");
    }
    // defer 真隐藏语义——deferred_until 非空且未到期时 feed/flags 均不列出，
    // 到期由查询层自然回归（无需后台任务回置）；区别于 expires_at 的观察期钟（到期自动无变化）
    let has_def: i64 = memory.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('flags') WHERE name='deferred_until'",
        [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    if has_def == 0 {
        memory.execute_batch(
            "ALTER TABLE flags ADD COLUMN deferred_until TEXT NOT NULL DEFAULT '';")
            .expect("memory.db:flags.deferred_until");
    }
    // audit_log 建表收进 schema 初始化（此前仅 memory_health_on 侧建，
    // 首次 health 跑之前的裁决/降权审计静默丢失）
    memory.execute_batch(
        "CREATE TABLE IF NOT EXISTS audit_log(
           ts TEXT, user TEXT, action TEXT, target_id TEXT, details TEXT);").ok();
}

    let queue = Connection::open(kernel_db()).expect("初始化 queue schema（kernel.db）");
    queue.execute_batch(
        // 与旧执行器 jobs 同构（ 执行器共用此表；缺列补 ALTER）
        "CREATE TABLE IF NOT EXISTS jobs(
           id INTEGER PRIMARY KEY AUTOINCREMENT, kind TEXT, label TEXT, argv TEXT,
           status TEXT DEFAULT 'queued', progress TEXT, pid INTEGER, exit_code INTEGER,
           created_at TEXT, started_at TEXT, finished_at TEXT, log TEXT DEFAULT '');",
    ).expect("初始化 queue schema");
    for (col, ddl) in [("label", "ALTER TABLE jobs ADD COLUMN label TEXT"),
                       ("argv", "ALTER TABLE jobs ADD COLUMN argv TEXT"),
                       ("progress", "ALTER TABLE jobs ADD COLUMN progress TEXT"),
                       ("pid", "ALTER TABLE jobs ADD COLUMN pid INTEGER"),
                       ("exit_code", "ALTER TABLE jobs ADD COLUMN exit_code INTEGER"),
                       ("started_at", "ALTER TABLE jobs ADD COLUMN started_at TEXT"),
                       ("log", "ALTER TABLE jobs ADD COLUMN log TEXT DEFAULT ''")] {
        if queue.prepare("SELECT 1 FROM jobs LIMIT 0").map(|s| !s.column_names().contains(&col)).unwrap_or(false) {
            queue.execute_batch(ddl).ok();
        }
    }
    // M1-：任务台账——每个原生任务的 LLM 花费归因（llm_usage 前后快照差值）与质量门控结果
    queue.execute_batch(
        "CREATE TABLE IF NOT EXISTS job_runs(
           id INTEGER PRIMARY KEY AUTOINCREMENT,
           job_id INTEGER NOT NULL, kind TEXT NOT NULL, day TEXT NOT NULL,
           llm_calls INTEGER NOT NULL DEFAULT 0, tokens INTEGER NOT NULL DEFAULT 0,
           gate TEXT NOT NULL DEFAULT '', gate_ok INTEGER NOT NULL DEFAULT 1,
           started_at TEXT NOT NULL DEFAULT '', finished_at TEXT NOT NULL DEFAULT '',
           models TEXT NOT NULL DEFAULT '');",
    ).ok();
    // 历史版 0.10.83：任务级模型归因——已存在的旧库补 models 列（pragma 探测，照抄 llm_usage 迁移模式）
    let has_models: i64 = queue.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('job_runs') WHERE name='models'",
        [], |r| r.get(0)).unwrap_or(0);
    if has_models == 0 {
        queue.execute_batch("ALTER TABLE job_runs ADD COLUMN models TEXT NOT NULL DEFAULT '';").ok();
    }
    init_run_schema(&queue).expect("初始化 automation run schema");
    let usage = Connection::open(kernel_db()).expect("初始化 usage 台账（kernel.db，E4 v10 归一）");
    usage.execute_batch(
        "CREATE TABLE IF NOT EXISTS query_log(
           id INTEGER PRIMARY KEY AUTOINCREMENT, ts TEXT, query TEXT DEFAULT '');
         CREATE TABLE IF NOT EXISTS llm_usage(
           ts TEXT,tokens_in INTEGER,tokens_out INTEGER,source TEXT,purpose TEXT,
           run_id TEXT DEFAULT '',channel TEXT DEFAULT 'interactive');",
    ).expect("初始化 usage schema");
    for (column, ddl) in [
        ("run_id", "ALTER TABLE llm_usage ADD COLUMN run_id TEXT DEFAULT ''"),
        ("channel", "ALTER TABLE llm_usage ADD COLUMN channel TEXT DEFAULT 'interactive'"),
    ] {
        let exists: i64 = usage.query_row(
            &format!("SELECT COUNT(*) FROM pragma_table_info('llm_usage') WHERE name='{column}'"),
            [], |r| r.get(0),
        ).unwrap_or(0);
        if exists == 0 { usage.execute_batch(ddl).expect("迁移 usage attribution"); }
    }
}

/// 测试二进制全局守卫：ST_HOME 未钉且解析结果
/// 指向仓根真实 data/（生产目录）时拒绝——隔离域进程经 auth_file/data_file 落到
/// 生产路径曾把生产 cli_token 轮换进钥匙串（探针直测 handler 走 reset 真路径）。
/// 纪律：测试必须 pin_home（ST_HOME 钉临时目录，auth.rs 测试区惯例）或改走
/// _at(path) 纯函数口径。判定纯函数化供单测；生产二进制（非 cfg(test)）零开销零行为变化。
#[cfg(test)]
pub(crate) fn g6_test_data_root_guard(root: &str, st_home_set: bool) -> Option<String> {
    if st_home_set { return None } // 已钉：指向何处由钉定者负责（临时目录/弃子目录）
    // N2 真跑豁免：n2_real_run/n2_real_rollback 是
    // 双闸门（ST_CANON_RUN_DB 显式库路径 + ST_CANON_RUN_CONFIRM=YES-OWNER-APPROVED）
    // 的**显式授权生产操作**，flags 落点本就要求 data_root=生产 memory.db——与本守卫
    // 防的「未授权意外触碰」语义不同。双令牌齐备即放行；缺任一仍拦（g6 既有测试不变）。
    if std::env::var("ST_CANON_RUN_CONFIRM").unwrap_or_default() == "YES-OWNER-APPROVED"
        && std::env::var("ST_CANON_RUN_DB").map(|v| !v.trim().is_empty()).unwrap_or(false) {
        return None
    }
    let resolved = std::env::current_dir().ok()?.join(root);
    let prod = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data");
    let (Ok(a), Ok(b)) = (resolved.canonicalize(), prod.canonicalize()) else { return None };
    if a == b {
        Some(format!(
            "G6 隔离守卫：测试二进制在 ST_HOME 未钉状态下把 data_root 解析到生产目录 {}——\
             禁止测试触碰生产凭据/数据；请 pin_home（ST_HOME 钉临时目录）或改用 _at(path) 纯函数口径",
            a.display()))
    } else { None }
}

/// 测试钉 ST_HOME 标准夹具（e1b 纪律产品化）——ST_HOME_TEST_LOCK 短持锁（只罩
/// set_var/override 写入窗口防并行撕裂）+ 每测试专属临时目录 + G3 线程级日志 override。
/// 返回临时目录。**短持锁纪律（G6 死锁修复）**：锁守卫在 set_var 后立即 drop——长持锁
/// （guard 活到测试结束）曾与旧 pin_home 短持锁+attempt 重试纪律互为反序成环：长持者
/// 持本锁等 KC_CACHE/tunnel_state 等业务锁，attempt 重试线程回头等本锁 → 跨线程锁环
/// （sample 观测表明10 线程陪葬）。env 是粘性的：测试起点一钉全程有效；并行邻居重钉的
/// 竞态由各测试既有 attempt 重试/路径入参纪律容忍（与 G6 守卫正交：env 已设即永不
/// 解析到生产目录）。所有会经 data_file/kernel_db/mem_db/audit/log_event 间接解析
/// 数据根的测试都须走本夹具（或自带同款纪律），否则触发上方守卫。
#[cfg(test)]
pub(crate) fn g6_pin_home(tag: &str) -> String {
    let g = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = std::env::temp_dir().join(format!("st-g6pin-{tag}-{}", &crate::uuid_v4()[..8]));
    let _ = std::fs::create_dir_all(&dir);
    std::env::set_var("ST_HOME", dir.to_str().unwrap());
    crate::log::log_path_override_set(
        Some(dir.join("logs/kernel.log").to_str().unwrap().to_string()));
    drop(g);
    dir.to_str().unwrap().to_string()
}

/// G6 守卫纯逻辑单测：只验证「ST_HOME 未钉 + 解析恰好等于仓根真实 data/」才触发。
/// 不动进程 env（并行安全）；live 触发面由全量测试零误伤验证。
#[cfg(test)]
mod g6_guard_tests {
    use super::*;

    #[test]
    fn guard_fires_on_real_repo_data_dir_unpinned() {
        let prod_rel = format!("{}/../../data", env!("CARGO_MANIFEST_DIR"));
        // #3：CARGO_MANIFEST_DIR 是编译期烘焙的构建机绝对路径——交叉编译的测试
        // .exe 在实际环境/部署包环境运行时无仓库源码树与 data/（canonicalize 失败守卫安静），
        // 「未钉+解析到真实 data/」触发分支无对境可测。布局探测不存在时显式 skip（D4，
        // 非静默空跑）；仓内运行（macOS/CI/Windows 源码树）行为不变，触发断言原样执行。
        if !std::path::Path::new(&prod_rel).exists() {
            eprintln!("[skip] 本机无仓库布局 {}——G6 触发分支无对境（部署包运行正常形态）",
                prod_rel);
            return;
        }
        let msg = g6_test_data_root_guard(&prod_rel, false)
            .expect("未钉+仓根真实 data/ 必须触发");
        assert!(msg.contains("G6"), "守卫消息须指引修复方向: {msg}");
    }

    #[test]
    fn guard_quiet_when_pinned_or_resolving_elsewhere() {
        let prod_rel = format!("{}/../../data", env!("CARGO_MANIFEST_DIR"));
        assert!(g6_test_data_root_guard(&prod_rel, true).is_none(),
            "ST_HOME 已钉（即使值解析到生产）不由本守卫拦截——钉定者负责");
        // 非生产目录样例经 temp_dir 构造（去 /tmp 硬编码；不存在路径
        // canonicalize 失败 → 守卫安静，两平台同语义）
        assert!(g6_test_data_root_guard(
            &std::env::temp_dir().join("st_g6_nowhere").to_string_lossy().into_owned(), false).is_none(),
            "解析到非生产目录不误伤");
        // 相对默认口径在 cwd 非仓根时（如 HOME）不指向生产 → 安静
        let home = std::env::var("HOME").unwrap_or_default();
        assert!(g6_test_data_root_guard(&home, false).is_none());
    }
}

// ═══ T13 评审修复批测试（//L5）═══
#[cfg(test)]
mod t13_review_tests {
    use super::*;

    /// M9 指纹敏感性：任一源串改一个字节，指纹必变；切分点不同的同拼接内容
    /// 不得同指纹（长度前缀防歧义）；同输入必同指纹（确定性）。
    #[test]
    fn m9_fingerprint_sensitive_to_single_byte() {
        let base = sources_fingerprint(&[b"fn a() {}", b"fn b() {}"]);
        assert_eq!(base, sources_fingerprint(&[b"fn a() {}", b"fn b() {}"]),
            "同输入同指纹（确定性）");
        let mut mutated = b"fn b() {}".to_vec();
        mutated[3] = b'x'; // 单字节变
        assert_ne!(base, sources_fingerprint(&[b"fn a() {}", mutated.as_slice()]),
            "源串改一个字节指纹必须变");
        assert_ne!(sources_fingerprint(&[b"ab", b"c"]), sources_fingerprint(&[b"a", b"bc"]),
            "长度前缀防拼接歧义：切分点不同不得同指纹");
    }

    /// 当前无排除规则：apps/kernel/src 与共享 crates/*/src 下全部 .rs（含嵌套子目录）均纳入指纹覆盖。
    /// 若未来引入纯工具排除项，须在此显式登记并补充理由与单测。
    fn is_excluded_fingerprint_rs(_rel_posix_path: &str) -> bool {
        false
    }

    fn collect_rs_paths(base: &std::path::Path, dir: &std::path::Path,
        out: &mut std::collections::BTreeSet<String>) -> Result<(), String> {
        let entries = std::fs::read_dir(dir)
            .map_err(|e| format!("读取目录失败 {}: {e}", dir.display()))?;
        for e in entries {
            let e = e.map_err(|er| format!("读取目录项失败 {}: {er}", dir.display()))?;
            let path = e.path();
            let ft = e.file_type()
                .map_err(|er| format!("读取文件类型失败 {}: {er}", path.display()))?;
            if ft.is_dir() {
                collect_rs_paths(base, &path, out)?;
            } else if path.extension().map_or(false, |x| x == "rs") {
                let rel = path.strip_prefix(base)
                    .map_err(|er| format!("计算相对路径失败 {}: {er}", path.display()))?
                    .to_string_lossy()
                    .replace('\\', "/");
                if !is_excluded_fingerprint_rs(&rel) {
                    out.insert(rel);
                }
            }
        }
        Ok(())
    }

    /// 递归校验指纹覆盖清单（按多个源码根目录，路径相对 root）：
    /// ①路径均存在 ②无重复 ③.rs 条目严格字典序（/ 分隔）
    /// ④与磁盘递归集合完全相等（明确报出缺失或多余的嵌套路径）。
    fn validate_fingerprint_coverage_roots(
        root: &std::path::Path,
        scan_dirs: &[&str],
        listed_paths: &[&str],
    ) -> Result<usize, String> {
        let mut disk_rs = std::collections::BTreeSet::new();
        for d in scan_dirs {
            let abs = root.join(d);
            if abs.is_file() {
                let rel = abs.strip_prefix(root)
                    .map_err(|er| format!("计算相对路径失败 {}: {er}", abs.display()))?
                    .to_string_lossy()
                    .replace('\\', "/");
                if !is_excluded_fingerprint_rs(&rel) {
                    disk_rs.insert(rel);
                }
            } else {
                collect_rs_paths(root, &abs, &mut disk_rs)?;
            }
        }

        let mut listed_rs = std::collections::BTreeSet::new();
        let mut prev_rs: Option<&str> = None;
        for &p in listed_paths {
            if !root.join(p).exists() {
                return Err(format!("指纹清单路径失效：{p}"));
            }
            if p.ends_with(".rs") {
                if p.contains('\\') {
                    return Err(format!("指纹清单路径须使用 / 分隔：{p}"));
                }
                if let Some(prev) = prev_rs {
                    if p == prev {
                        return Err(format!("指纹清单存在重复路径：{p}"));
                    }
                    if p < prev {
                        return Err(format!("指纹清单未按字典序排列：{prev} 之后出现 {p}"));
                    }
                }
                if !listed_rs.insert(p.to_string()) {
                    return Err(format!("指纹清单存在重复路径：{p}"));
                }
                prev_rs = Some(p);
            }
        }

        let missing: Vec<&String> = disk_rs.difference(&listed_rs).collect();
        let extra: Vec<&String> = listed_rs.difference(&disk_rs).collect();
        if !missing.is_empty() || !extra.is_empty() {
            return Err(format!(
                "指纹覆盖不一致（磁盘 {} 项 vs 清单 {} 项）missing={missing:?} extra={extra:?}",
                disk_rs.len(), listed_rs.len()
            ));
        }
        Ok(disk_rs.len())
    }

    fn validate_fingerprint_coverage(src_dir: &std::path::Path,
        listed_paths: &[&str]) -> Result<usize, String> {
        validate_fingerprint_coverage_roots(src_dir, &[""], listed_paths)
    }

    /// M9 哈希面覆盖：apps/kernel/src 与共享 crates/*/src 全部 .rs（含嵌套子目录）+ UI 首页——
    /// 主要模块（retrieval/kg/auth 等）及嵌套模块变更即指纹变；输出 sha256 hex 64 位。
    #[test]
    fn m9_fingerprint_covers_all_src_modules() {
        assert_eq!(RUNTIME_FINGERPRINT_INPUTS.len(), RUNTIME_FINGERPRINT_INPUT_PATHS.len(),
            "字节清单与路径清单须一一对应（当前 {} vs {}）",
            RUNTIME_FINGERPRINT_INPUTS.len(), RUNTIME_FINGERPRINT_INPUT_PATHS.len());
        let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let scan_dirs = [
            "apps/kernel/build.rs",
            "apps/kernel/src",
            "crates/shutong-client/src",
            "crates/shutong-home/src",
            "crates/shutong-session/src",
            "crates/shutong-upgrade/src",
        ];
        // #4：交叉编译测试产物在无源码树环境显式跳过对账。
        if !repo_root.join("apps/kernel/src").exists() {
            eprintln!("[skip] 本机无源码树 {}——指纹清单对账无对境（部署包运行正常形态）",
                repo_root.display());
            return;
        }
        let rs_count = validate_fingerprint_coverage_roots(
            &repo_root, &scan_dirs, RUNTIME_FINGERPRINT_INPUT_PATHS
        ).unwrap_or_else(|e| panic!("{e}"));
        assert!(repo_root.join("apps/kernel/build.rs").exists());
        assert!(rs_count >= 50, "递归扫描应覆盖全部 .rs 模块（当前 {rs_count}）");
        let lib_len = include_bytes!("lib.rs").len();
        let total: usize = RUNTIME_FINGERPRINT_INPUTS.iter().map(|s| s.len()).sum();
        assert!(total > lib_len, "lib.rs 之外的模块（retrieval/kg/auth 等）须入哈希面");
        let id1 = runtime_build_id();
        let id2 = runtime_build_id();
        assert_eq!(id1.len(), 64, "sha256 hex 64 位");
        assert_eq!(id1, id2, "重复计算 build_id 须稳定一致");
        assert_eq!(id1, sources_fingerprint(RUNTIME_FINGERPRINT_INPUTS),
            "build_id 须与直接计算 RUNTIME_FINGERPRINT_INPUTS 一致");
    }

    #[test]
    fn schema_forward_version_guard_rejects_newer_db() {
        assert!(check_schema_version_compatible(0).is_ok());
        assert!(check_schema_version_compatible(12).is_ok());
        let err = check_schema_version_compatible(99).expect_err("must reject future schema");
        assert!(err.contains("99") && err.contains("12"), "err={err}");

        let tmp = std::env::temp_dir().join(format!(
            "st-schema-guard-{}.db",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&tmp);
        {
            let c = Connection::open(&tmp).unwrap();
            c.execute_batch("PRAGMA user_version = 99; CREATE TABLE sentinel(id INTEGER PRIMARY KEY);").unwrap();
            let v: i32 = c.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
            assert!(check_schema_version_compatible(v).is_err());
            let still_has: i64 = c
                .query_row("SELECT COUNT(*) FROM sqlite_master WHERE name='sentinel'", [], |r| r.get(0))
                .unwrap();
            assert_eq!(still_has, 1);
            let v_after: i32 = c.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
            assert_eq!(v_after, 99, "guard must never mutate newer database");
        }
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn m9_fingerprint_validator_catches_missing_nested_module() {
        let base = std::env::temp_dir().join(format!("st_m9_nested_{}", uuid_v4()));
        std::fs::create_dir_all(base.join("http")).unwrap();
        std::fs::create_dir_all(base.join("memory")).unwrap();
        std::fs::create_dir_all(base.join("shared")).unwrap();
        std::fs::write(base.join("lib.rs"), b"mod http;\n").unwrap();
        std::fs::write(base.join("http/sessions.rs"), b"pub fn s() {}\n").unwrap();
        std::fs::write(base.join("memory/write.rs"), b"pub fn w() {}\n").unwrap();
        std::fs::write(base.join("shared/home_policy.rs"), b"pub fn p() {}\n").unwrap();

        // 遗漏二级文件 http/sessions.rs 必须失败
        let err_missing = validate_fingerprint_coverage(
            &base, &["lib.rs", "memory/write.rs", "shared/home_policy.rs"]
        ).unwrap_err();
        assert!(err_missing.contains("http/sessions.rs"), "应指出缺失嵌套文件: {err_missing}");

        // 重复项必须失败
        let err_dup = validate_fingerprint_coverage(
            &base, &["http/sessions.rs", "http/sessions.rs", "lib.rs", "memory/write.rs", "shared/home_policy.rs"]
        ).unwrap_err();
        assert!(err_dup.contains("重复"), "应拒绝重复路径: {err_dup}");

        // 乱序必须失败
        let err_order = validate_fingerprint_coverage(
            &base, &["lib.rs", "http/sessions.rs", "memory/write.rs", "shared/home_policy.rs"]
        ).unwrap_err();
        assert!(err_order.contains("字典序"), "应拒绝乱序清单: {err_order}");

        // 补齐并按字典序排列必须通过
        let count = validate_fingerprint_coverage(
            &base, &["http/sessions.rs", "lib.rs", "memory/write.rs", "shared/home_policy.rs"]
        ).unwrap();
        assert_eq!(count, 4);
    }

    #[test]
    fn m9_fingerprint_deterministic_and_sensitive_to_nested_change() {
        let base = sources_fingerprint(&[b"pub fn s() {}", b"pub fn w() {}"]);
        assert_eq!(base, sources_fingerprint(&[b"pub fn s() {}", b"pub fn w() {}"]),
            "相同嵌套输入重复计算须一致");
        assert_ne!(base, sources_fingerprint(&[b"pub fn s() { }", b"pub fn w() {}"]),
            "任一被覆盖嵌套文件改动 1 字节须改变指纹");
    }

    /// M4 沙箱复验（=「无 gguf 的空 ST_HOME 调端点→409 不 panic」，直接
    /// 调端点函数、不经 8431）：空 ST_HOME 无模型 + corpus/inbox 放最小会话，
    /// apply 必须落存在性检查的 409——原实现先 lock+Embedder:load，模型缺失
    /// 直接 assert panic，409 降级分支不可达。
    #[tokio::test]
    async fn m4_distill_apply_409_when_gguf_missing() {
        // 合流修：与 m5 同病——g6_pin_home 钉完即释，写文件/调端点阶段
        // 无锁裸奔，并行邻居重钉 ST_HOME 撕裂视图（4 轮实测 1 次闪败）。内联钉定
        // 全程持锁（std:Mutex 不可重入故不能包 g6_pin_home；log 钉定一并内联）。
        let _g = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = std::env::temp_dir().join(format!("st_m4_apply_{}", &crate::uuid_v4()[..8]));
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("ST_HOME", home.to_str().unwrap());
        crate::log::log_path_override_set(
            Some(home.join("logs/kernel.log").to_str().unwrap().to_string()));
        assert!(!Path::new(&gguf_path()).exists(), "沙箱前置：空 ST_HOME 必无 gguf");
        let inbox = corpus_inbox_dir();
        std::fs::create_dir_all(&inbox).unwrap();
        let file = "2026-10-11-session-t13-m4.md";
        let raw = "## 👤 user\n这是一条足够长的测试消息，用于通过 preview token 校验。\n";
        std::fs::write(inbox.join(file), raw).unwrap();
        let (msgs, _) = parse_session_messages(raw);
        assert!(!msgs.is_empty(), "沙箱夹具：须解析出至少一条消息");
        let token = message_distill_hash(file, 0, &msgs[0].text);
        let resp = thread_distill_apply_api(Json(serde_json::json!({
            "file": file, "index": 0, "token": token, "title": "t", "type": "fact"
        }))).await;
        assert_eq!(resp.status(), axum::http::StatusCode::CONFLICT,
            "无 gguf 必须走 409 降级（不 panic、不装载）");
        // 收口：corpus_inbox_dir=ST_HOME 父目录/corpus——本测试的写入会落到
        // 共享 $TMPDIR/corpus/inbox 污染并行邻居（kg 死信桥/distill 计数类测试实测受害），
        // 结束即清理自己写的文件
        let _ = std::fs::remove_file(inbox.join(file));
    }

    /// L5：未知策略目标缺失也必须 Err——原 `_ if !exists` 先命中把未知策略吞成
    /// 静默整写；已知策略（keep）目标缺失→落位（既有行为保持）。
    #[test]
    fn l5_unknown_strategy_err_even_when_target_missing() {
        let tmp = std::env::temp_dir().join(format!("st-t13l5-{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&tmp).unwrap();
        let src = tmp.join("src.json");
        std::fs::write(&src, r#"{"a":1}"#).unwrap();
        let tgt = tmp.join("config.json"); // 目标缺失
        let (s, t) = (src.to_str().unwrap(), tgt.to_str().unwrap());
        assert!(settings_restore_file("config", t, s, "bogus").is_err(),
            "未知策略必须 Err，不得依赖目标存在性吞错");
        let r = settings_restore_file("config", t, s, "keep").unwrap();
        assert_eq!(r["action"], "written", "已知策略 keep 目标缺失→整写落位（行为保持）");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}

// ═══ F 前置修复：user_version 无条件回写门 ═══
// R 评审#2：迁移 v8/v10 块无条件 PRAGMA user_version=8/10 回写（sver 在函数首
// 读取）——源库已归档高版本时版本隔次启动摆动（12→10→12…），v12 门 if sver<12 随之
// 每两次启动重放 populate；回滚 entity_canon 后第二次重启规则行被静默回灌，
// 「回滚=图谱回现状」跨重启不成立。修法：版本号写入加 if sver<N 门（迁移体本身的
// 重跑语义保留——全守卫幂等照跑，只停版本号回退）。同族病灶勘定：v6/v7 两块同样
// 无条件回写 6/7——仅门 v8/v10 时 sver=12 库重启会被打回 7（比现状 10 更糟）且
// v12 仍隔次重放 populate，故四块版本写一同加门（迁移体四块均保持无条件执行）。
#[cfg(test)]
mod lr_fix2_version_gate_tests {
    use super::*;

    /// F 修2 夹具（规范纪律：全程持 ST_HOME_TEST_LOCK + 临时目录 + Drop 守卫；
    /// Drop 摘 ST_KERNEL_DB 不摘 ST_HOME——R4Env 粘性口径，N1Env/N2Env 同款）
    struct LREnv {
        _g: std::sync::MutexGuard<'static, ()>,
        dir: std::path::PathBuf,
    }
    impl LREnv {
        fn pin(tag: &str) -> LREnv {
            let g = crate::rules_api::ST_HOME_TEST_LOCK
                .lock().unwrap_or_else(|e| e.into_inner());
            let dir = std::env::temp_dir()
                .join(format!("st_lr2_{}_{}", tag, &crate::uuid_v4()[..8]));
            std::fs::create_dir_all(&dir).unwrap();
            std::env::set_var("ST_HOME", dir.to_str().unwrap());
            crate::log::log_path_override_set(
                Some(dir.join("logs/kernel.log").to_str().unwrap().to_string()));
            std::env::set_var("ST_KERNEL_DB", dir.join("kernel.db").to_str().unwrap());
            LREnv { _g: g, dir }
        }
        fn db(&self) -> Connection { Connection::open(self.dir.join("kernel.db")).unwrap() }
    }
    impl Drop for LREnv {
        fn drop(&mut self) {
            std::env::remove_var("ST_KERNEL_DB");
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// 红=现状：sver=12 库（已过 v12 迁移）重启后 user_version 被打回 10（v6/v7/v8/
    /// v10 无条件回写）；绿=保持 12（版本号只升不降，隔次启动不摆动）
    #[test]
    fn lr2_high_version_db_holds_user_version_across_restarts() {
        let env = LREnv::pin("hold");
        // 首启（空库）：全迁移链跑完，user_version=12
        init_empty_storage();
        assert_eq!(env.db().query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .unwrap(), 12, "首启迁移链应置 12");
        // 重启模拟 ×2：版本号不得回退（红=现状第一次重启后被 6/7/8/10 连环打回 10）
        init_empty_storage();
        assert_eq!(env.db().query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .unwrap(), 12, "重启后 user_version 不得被打回（红=现状 10）");
        init_empty_storage();
        assert_eq!(env.db().query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .unwrap(), 12, "二次重启 user_version 稳定 12（不摆动）");
    }

    /// 红=现状：回滚 entity_canon（DELETE 全表，N1 回滚口径）后第二次重启规则行被
    /// 静默回灌（版本摆动致 v12 门隔次重放 populate）；绿=跨重启零回灌——N1「回滚=
    /// 图谱回现状」跨重启成立，v12 populate 不再隔次重放
    #[test]
    fn lr2_v12_populate_not_replayed_after_rollback_restart() {
        let env = LREnv::pin("replay");
        // 首启 + 造规则行语料（大小写双胞 → populate 落 1 行 casefold 映射）
        init_empty_storage();
        {
            let c = env.db();
            c.execute("INSERT INTO entities(name,count) VALUES('SYSTEM',39)", []).unwrap();
            c.execute("INSERT INTO entities(name,count) VALUES('System',287)", []).unwrap();
            let audit = crate::canon::entity_canon_populate_in(&c).unwrap();
            assert_eq!(audit["rule_rows"], serde_json::json!(1), "前置：规则行已落: {audit}");
        }
        let canon_n = |env: &LREnv| -> i64 {
            env.db().query_row("SELECT COUNT(*) FROM entity_canon", [], |r| r.get(0)).unwrap()
        };
        assert_eq!(canon_n(&env), 1, "前置：词典 1 行");
        // 回滚：清词典（N1 口径）——图谱回现状
        env.db().execute("DELETE FROM entity_canon", []).unwrap();
        assert_eq!(canon_n(&env), 0, "回滚后词典已清空");
        // 重启 ×2：词典必须保持空（红=现状第二次重启 v12 门随版本摆动重放 populate
        // 静默回灌规则行）；v12 populate 不再隔次重放
        init_empty_storage();
        init_empty_storage();
        assert_eq!(canon_n(&env), 0, "回滚后跨重启零回灌（红=现状隔次重放回灌规则行）");
        assert_eq!(env.db().query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .unwrap(), 12, "版本稳定 12");
    }
}

// ═══ R：/api/v2/wiki/topics 身份泄漏全库主题 ═══
// 黑盒实锤：该端点原在 identity_api_allowed GET 白名单内且 handler 无守卫，身份 key
// 实测取回全库主题清单（含 BETA-TOPIC-ENTITY 跨空间实体名）。修复（R 裁断）＝白名单
// 摘除（auth.rs，middleware 403）+ handler 级 identity_principal_of 403 守卫（双保险，
// ontology_api 同款文案与注释口径：「主题清单为跨空间全局层」）。夹具照 LREnv 模式
//（ST_HOME_TEST_LOCK 串行 + 临时 ST_HOME；kernel.db 走钉定解析不设 ST_KERNEL_DB）。
#[cfg(test)]
mod r_wiki_topics_guard_tests {
    use super::*;

    struct REnv {
        _g: std::sync::MutexGuard<'static, ()>,
        dir: std::path::PathBuf,
    }
    impl REnv {
        fn pin(tag: &str) -> REnv {
            let g = crate::rules_api::ST_HOME_TEST_LOCK
                .lock().unwrap_or_else(|e| e.into_inner());
            let dir = std::env::temp_dir()
                .join(format!("st_rfix2_{}_{}", tag, &crate::uuid_v4()[..8]));
            std::fs::create_dir_all(&dir).unwrap();
            std::env::set_var("ST_HOME", dir.to_str().unwrap());
            Connection::open(dir.join("kernel.db")).unwrap().execute_batch(
                "CREATE TABLE wiki_topics(
                   id TEXT PRIMARY KEY, label TEXT NOT NULL, size INTEGER NOT NULL,
                   rebuilt_at TEXT NOT NULL, summary TEXT NOT NULL DEFAULT '');
                 CREATE TABLE wiki_topic_members(
                   topic_id TEXT NOT NULL, entity_name TEXT NOT NULL,
                   PRIMARY KEY(topic_id, entity_name));
                 INSERT INTO wiki_topics(id,label,size,rebuilt_at,summary)
                   VALUES('topic_b1','BETA-TOPIC-ENTITY',5,'2026-10-23','');
                 INSERT INTO wiki_topic_members(topic_id,entity_name)
                   VALUES('topic_b1','BETA-TOPIC-ENTITY');").unwrap();
            std::fs::write(dir.join("remote_access.json"),
                r#"{"enabled":true,"users":{"ed1":{"key":"k_rfix2_ed","role":"editor","spaces":["alpha"],"enabled":true}}}"#
            ).unwrap();
            REnv { _g: g, dir }
        }
    }
    impl Drop for REnv {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dir); }
    }

    fn id_headers() -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", axum::http::HeaderValue::from_static("k_rfix2_ed"));
        h
    }

    async fn body_of(r: axum::response::Response) -> (axum::http::StatusCode, serde_json::Value) {
        let st = r.status();
        let v = serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
        (st, v)
    }

    /// 回归测试（红=修复前 200 全库主题含 beta 实体）：身份 key → 403 + 可读文案，
    /// 正文绝不携带主题清单
    #[tokio::test]
    async fn r2fix_wiki_topics_denied_for_identity() {
        let _e = REnv::pin("deny");
        let (st, v) = body_of(wiki_topics_list_api(id_headers(),
            axum::http::Uri::default()).await).await;
        assert_eq!(st, axum::http::StatusCode::FORBIDDEN, "身份 key 须 403: {v}");
        assert!(v["error"].as_str().unwrap_or("").contains("主题清单为跨空间全局层"),
            "可读拒绝文案（与 ontology 摘除同款口径）: {v}");
        assert!(!v.to_string().contains("BETA-TOPIC-ENTITY"),
            "拒绝体不得携带主题清单: {v}");
    }

    /// 兼容锚：root/本机（无身份头）主题清单零变化（200 + 形状 + beta 行照常在列）
    #[tokio::test]
    async fn r2fix_wiki_topics_root_unchanged() {
        let _e = REnv::pin("root");
        let (st, v) = body_of(wiki_topics_list_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default()).await).await;
        assert_eq!(st, axum::http::StatusCode::OK, "{v}");
        assert_eq!(v["count"], serde_json::json!(1), "root 清单全量: {v}");
        assert!(v.to_string().contains("BETA-TOPIC-ENTITY"),
            "root 照常可见跨空间实体（零变化锚）: {v}");
    }
}

// ═══ 主题 label 可读性优选：entity_label_readable 纯函数矩阵 + pick_topic_label
// 选取语义 + wiki_topics_rebuild 端到端（哈希样式中心名让位可读实体名）═══
// 夹具照 r_wiki_topics_guard_tests REnv 惯例（temp_dir + ST_HOME 全程持锁钉定 + Drop 清场）
#[cfg(test)]
mod topic_label_readable_tests {
    use super::*;

    // ── 纯函数矩阵：不可读形态 ──
    #[test]
    fn unreadable_forms() {
        // 空串
        assert!(!entity_label_readable(""), "空串不可读");
        // 纯数字（工单号样式）
        for s in ["0", "12345", "1000001"] {
            assert!(!entity_label_readable(s), "纯数字不可读: {s}");
        }
        // 纯 hex 样式（≥6 位，大小写不敏感）——cafe2002/beef3003 为常见样式名
        for s in ["a1b2c3", "cafe2002", "beef3003", "DEADBEEF", "AbCdEf"] {
            assert!(!entity_label_readable(s), "纯 hex（≥6 位）不可读: {s}");
        }
        // 含路径分隔符
        for s in ["/usr/local/bin", "a\\b", "dir/name"] {
            assert!(!entity_label_readable(s), "含路径分隔符不可读: {s}");
        }
    }

    // ── 纯函数矩阵：可读形态 ──
    #[test]
    fn readable_forms() {
        // CJK
        assert!(entity_label_readable("索引"), "CJK 可读");
        assert!(entity_label_readable("路由匹配规则"), "多字 CJK 可读");
        // 含字母词且非纯 hex
        for s in ["Hub", "index-worker-node", "R13-6", "v2插件"] {
            assert!(entity_label_readable(s), "含字母词可读: {s}");
        }
    }

    // ── 边界锚（语义裁定注明）──
    #[test]
    fn boundary_semantics() {
        // 短 hex 5 位判【可读】：设计为 ^[0-9a-f]{6,}$——6 位起才按哈希前缀处理；
        // 5 位全 hex 字符串可能是真实英文短词（added/faced/decad…），不误伤，
        // 且常见哈希样式实体名均 ≥8 位（cafe2002/beef3003）
        assert!(entity_label_readable("abcde"), "5 位纯 hex 按 {{6,}} 口径判可读（英文短词不误伤）");
        assert!(entity_label_readable("added"), "5 位纯 hex 真实英文词可读");
        // 6 位整即触发不可读（下界锚）
        assert!(!entity_label_readable("abcdef"), "恰好 6 位纯 hex 即哈希样式");
        // 混合 hex+字母：非纯 hex → 含字母词即可读
        assert!(entity_label_readable("abc123xyz"), "混合 hex+字母可读");
        assert!(entity_label_readable("deadbeef0x"), "hex 长串混入非 hex 字符（x）即非哈希样式");
        // 纯数字不可读（数字+分隔符形态无字母，亦不入可读集：日期/版本号样式
        // 「」「1.2.3」按可读定义（含 CJK 或含字母词）不达标 → 不可读）
        assert!(!entity_label_readable("2026-10-18"), "无字母的日期样式不可读（按可读定义不达标）");
        assert!(!entity_label_readable("___"), "纯符号不可读");
        assert!(!entity_label_readable("   "), "纯空白不可读");
    }

    // ── pick_topic_label 选取语义 ──
    #[test]
    fn pick_label_prefers_first_readable() {
        let hub = |s: &str| s.to_string();
        // 全可读 → 首位
        assert_eq!(pick_topic_label(&[hub("防重"), hub("限流")], &[], "x"), "防重");
        // 哈希样式在前 → 让位首个可读（观感优选核心语义）
        assert_eq!(pick_topic_label(
            &[hub("cafe2002"), hub("beef3003"), hub("检索网关"), hub("校验")], &[], "x"), "检索网关");
        // 全不可读（hubs+成员皆不可读）→ 回退 hubs 首位（现状不变）
        assert_eq!(pick_topic_label(
            &[hub("beef3003"), hub("cafe2002")],
            &[hub("887766aa"), hub("20261013")], "x"), "beef3003");
        // hubs 空 → fallback（旧 key[0] 兜底保留）
        assert_eq!(pick_topic_label(&[], &[], "key0"), "key0");
        // 确定性：同输入同输出
        let hubs = [hub("887766aa"), hub("mem_entity")];
        assert_eq!(pick_topic_label(&hubs, &[], "x"), pick_topic_label(&hubs, &[], "x"));
    }

    // ── 迭代新增：hubs 全不可读时扩展到排序成员取首个可读 ──
    #[test]
    fn pick_label_falls_to_sorted_members_when_hubs_all_machine() {
        let hub = |s: &str| s.to_string();
        // 全机器名 hubs + 成员含可读 → 取排序成员内首个可读（按 key.sort 字典序，
        // 非成员原序——传入乱序成员，断言按序命中而非按位命中）
        let members = [hub("a1b2c3d4"), hub("索引中心"), hub("IndexCore"),
                       hub("887766aa"), hub("网关")];
        let mut sorted = members.to_vec();
        sorted.sort();
        // sort 后首个【可读】是 "IndexCore"（数字 8=0x38 领先但纯 hex 不可读；
        // 大写 I=0x49 先于小写 hex 与 CJK）
        assert_eq!(sorted.first().unwrap(), "887766aa", "前置锚：sort 序首是纯 hex（不可读）");
        assert_eq!(sorted.iter().find(|m| entity_label_readable(m)).unwrap(), "IndexCore",
            "前置锚：sort 序首个可读成员");
        assert_eq!(pick_topic_label(
            &[hub("a1b2c3d4"), hub("887766aa")], &sorted, "x"), "IndexCore");
        // 成员原序（未排序）下首个可读是「索引中心」——与上面断言对比锁死「按 sort 序
        // 取」而非「按传入序取」
        assert_ne!(members.iter().find(|m| entity_label_readable(m)).unwrap(),
            sorted.iter().find(|m| entity_label_readable(m)).unwrap(),
            "前置锚：原序与 sort 序的可读首名不同（否则测不出序语义）");
        // 日期形态成员名也不可读（entity_name_is_date 同族口径，可读函数已判纯数字/
        // 纯 hex 不可读）——纯数字成员不拦可读选取
        assert_eq!(pick_topic_label(
            &[hub("20261013")], &[hub("1000001"), hub("工单追踪")], "x"), "工单追踪");
        // 成员全不可读 → 回退 hubs 首（现状兜底链）
        assert_eq!(pick_topic_label(
            &[hub("beef3003")], &[hub("a1b2c3d4"), hub("20261013")], "x"), "beef3003");
    }

    // ── wiki_topics_rebuild 端到端：REnv 全程持锁钉定（log_event/data_root 经
    // ST_HOME 解析，g6_pin_home 短持锁会与并行邻居撕裂，m4 同款纪律）──
    struct REnv {
        _g: std::sync::MutexGuard<'static, ()>,
        dir: std::path::PathBuf,
    }
    impl REnv {
        // 原 pin 定版夹具（哈希中心三角+全哈希三角）随
        // rebuild_excludes_machine_nodes_readable_community_survives 改锚一并退役——
        // 该夹具的两社区在构图排除后一失 hex 挂靠、一整体消失，仅 pin_edges 通用形态留用
        /// 通用夹具：自定共现边集（迭代新增社区形态用）
        fn pin_edges(tag: &str, edges: &[(&str, &str, i64)]) -> REnv {
            let g = crate::rules_api::ST_HOME_TEST_LOCK
                .lock().unwrap_or_else(|e| e.into_inner());
            let dir = std::env::temp_dir()
                .join(format!("st_topiclb_{}_{}", tag, &crate::uuid_v4()[..8]));
            std::fs::create_dir_all(&dir).unwrap();
            std::env::set_var("ST_HOME", dir.to_str().unwrap());
            crate::log::log_path_override_set(
                Some(dir.join("logs/kernel.log").to_str().unwrap().to_string()));
            let conn = Connection::open(dir.join("kernel.db")).unwrap();
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS entities(name TEXT PRIMARY KEY, count INTEGER);
                 CREATE TABLE IF NOT EXISTS cooccur(a TEXT, b TEXT, n INTEGER, PRIMARY KEY(a,b));").unwrap();
            let ins = "INSERT INTO cooccur(a,b,n) VALUES(?,?,?)";
            for (a, b, n) in edges {
                conn.execute(ins, rusqlite::params![a, b, n]).unwrap();
            }
            drop(conn);
            REnv { _g: g, dir }
        }
        fn labels(&self) -> Vec<(String, String, i64)> {
            let conn = Connection::open(self.dir.join("kernel.db")).unwrap();
            let mut st = conn.prepare("SELECT id, label, size FROM wiki_topics ORDER BY label").unwrap();
            let rows = st.query_map([], |r| Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?,
                r.get::<_,i64>(2)?))).unwrap().flatten().collect();
            drop(st); drop(conn);
            rows
        }
        fn members(&self, id: &str) -> Vec<String> {
            let conn = Connection::open(self.dir.join("kernel.db")).unwrap();
            let mut st = conn.prepare(
                "SELECT entity_name FROM wiki_topic_members WHERE topic_id=? ORDER BY entity_name").unwrap();
            let rows = st.query_map(rusqlite::params![id], |r| r.get::<_,String>(0))
                .unwrap().flatten().collect();
            drop(st); drop(conn);
            rows
        }
    }
    impl Drop for REnv {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dir); }
    }

    /// 端到端：机器名节点已不入社区
    /// （kg detect_communities 构图排除）——原「哈希 hub 让位可读」「全哈希社区
    /// 回退 hubs 首」两形态在 rebuild 面不再触发（pick_topic_label 四级优选链
    /// 防御性保留，纯函数矩阵仍覆盖）。本测改锚新形态：可读三角照常成社区
    /// （label=hubs 首可读=检索网关，确定性度序+名字典序）、挂靠 hex 边弃用、
    /// 全哈希三角整体消失、重建幂等
    #[test]
    fn rebuild_excludes_machine_nodes_readable_community_survives() {
        let e = REnv::pin_edges("rebuild2", &[
            // 可读三角（度全并列 2 → hubs 按名字典序：检 U+68C0 < 索 U+7D22 < 缓 U+7F13）
            ("检索网关", "索引中心", 5), ("检索网关", "缓存同步", 5), ("索引中心", "缓存同步", 5),
            // 改前形态：哈希 cafe2002 为社区中心（旧版本 label 让位「检索网关」）——
            // 现构图排除：该边弃用，cafe2002 不入任何社区
            ("cafe2002", "检索网关", 5),
            // 全哈希三角（旧版本=独立社区 label 回退 0f1e2d3c）——现整体消失
            ("a1b2c3d4", "887766aa", 3), ("a1b2c3d4", "0f1e2d3c", 3), ("887766aa", "0f1e2d3c", 3),
        ]);
        let first = wiki_topics_rebuild();
        assert_eq!(first["ok"], serde_json::json!(true), "重建成功: {first}");
        assert_eq!(first["communities"], serde_json::json!(1), "机器名边全弃：恰剩可读三角一社区: {first}");
        assert_eq!(first["topics"], serde_json::json!(1), "单社区单主题: {first}");
        let labels = e.labels();
        assert_eq!(labels.len(), 1, "全量投影恰一行: {labels:?}");
        let (id, label, size) = &labels[0];
        assert_eq!(label, "检索网关", "label=hubs 首（全可读，度并列名字典序）: {labels:?}");
        assert_eq!(size, &3, "三角社区 size=3");
        // 成员完备且无机器名（hex 挂靠节点不入投影）
        let ms = e.members(id);
        assert_eq!(ms.len(), 3, "成员三实体: {ms:?}");
        assert!(!ms.iter().any(|m| m == "cafe2002"), "hex 挂靠节点不入成员: {ms:?}");
        // 幂等/确定性：重建同成员集 → 同 id 同 label，不产生重复主题
        let second = wiki_topics_rebuild();
        assert_eq!(second["topics"], serde_json::json!(1), "重建幂等: {second}");
        assert_eq!(e.labels(), labels, "重建后 label 逐行一致（确定性投影）");
    }

    /// 端到端：旧版夹具产出单主题（label=IndexCore，含 5 纯 hex hubs）——
    /// 机器名节点入图排除后，hex 边全弃，IndexCore/ParseRule 度 1 挂靠孤立且
    /// 可读-可读零边 → 无社区无主题。pick_topic_label 排序成员回退分支转为防御保留
    /// （纯函数矩阵 pick_label_falls_to_sorted_members_when_hubs_all_machine 仍覆盖其选取语义）。
    #[test]
    fn rebuild_machine_hub_fixture_now_yields_no_topics() {
        let e = REnv::pin_edges("machubs", &[
            ("a1b2c3d4", "b2c3d4e5", 5), ("a1b2c3d4", "c3d4e5f6", 5), ("b2c3d4e5", "c3d4e5f6", 5),
            ("a1b2c3d4", "d4e5f6a7", 4), ("a1b2c3d4", "e5f6a7b8", 4), ("d4e5f6a7", "e5f6a7b8", 4),
            ("a1b2c3d4", "IndexCore", 2), ("a1b2c3d4", "ParseRule", 2),
        ]);
        let first = wiki_topics_rebuild();
        assert_eq!(first["ok"], serde_json::json!(true), "重建成功: {first}");
        assert_eq!(first["communities"], serde_json::json!(0),
            "机器名边全弃：无社区（改前=单社区 7 成员）: {first}");
        assert_eq!(first["topics"], serde_json::json!(0), "零主题: {first}");
        assert!(e.labels().is_empty(), "主题表零行: {:?}", e.labels());
        let n: i64 = Connection::open(e.dir.join("kernel.db")).unwrap()
            .query_row("SELECT COUNT(*) FROM wiki_topic_members", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "成员表零行（机器名不入投影）");
        // 空重建幂等：重跑仍零主题零成员
        let second = wiki_topics_rebuild();
        assert_eq!(second["topics"], serde_json::json!(0), "空重建幂等: {second}");
        assert!(e.labels().is_empty());
    }
}

// ═══ ：chunk_overrides 覆写层——DDL 接入 + 键函数 + 批查配对 ═══
#[cfg(test)]
mod b16_chunk_override_tests {
    use super::*;

    /// 夹具照 LREnv 模式（ST_HOME_TEST_LOCK 串行 + 临时目录 + Drop 摘 ST_KERNEL_DB）
    struct B16DdlEnv {
        _g: std::sync::MutexGuard<'static, ()>,
        dir: std::path::PathBuf,
    }
    impl B16DdlEnv {
        fn pin(tag: &str) -> B16DdlEnv {
            let g = crate::rules_api::ST_HOME_TEST_LOCK
                .lock().unwrap_or_else(|e| e.into_inner());
            let dir = std::env::temp_dir()
                .join(format!("st_b16ddl_{}_{}", tag, &crate::uuid_v4()[..8]));
            std::fs::create_dir_all(&dir).unwrap();
            std::env::set_var("ST_HOME", dir.to_str().unwrap());
            crate::log::log_path_override_set(
                Some(dir.join("logs/kernel.log").to_str().unwrap().to_string()));
            std::env::set_var("ST_KERNEL_DB", dir.join("kernel.db").to_str().unwrap());
            B16DdlEnv { _g: g, dir }
        }
        fn db(&self) -> Connection { Connection::open(self.dir.join("kernel.db")).unwrap() }
    }
    impl Drop for B16DdlEnv {
        fn drop(&mut self) {
            std::env::remove_var("ST_KERNEL_DB");
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// DDL 接入锚：init 后 chunk_overrides 存在且重复 init 幂等（无条件 CREATE IF NOT
    /// EXISTS 走 init，不入 user_version 链——版本号保持 12 不被顶动）
    #[test]
    fn b16_init_creates_chunk_overrides_idempotent() {
        let env = B16DdlEnv::pin("ddl");
        init_empty_storage();
        let n: i64 = env.db().query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='chunk_overrides'",
            [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "init 后 chunk_overrides 表必须存在");
        init_empty_storage(); // 重复 init（模拟重启）幂等不炸
        let ver: i64 = env.db().query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(ver, 12, "纯加表不入 user_version 迁移链（ingest_anomalies 先例），版本保持 12");
    }

    /// 键函数锚：确定性 + 敏感性 + 已知向量（sha256("abc") 标准答案）
    #[test]
    fn b16_chunk_text_hash_known_vector() {
        assert_eq!(chunk_text_hash("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            "sha256 hex 小写标准向量");
        assert_eq!(chunk_text_hash("同文同哈希"), chunk_text_hash("同文同哈希"), "确定性");
        assert_ne!(chunk_text_hash("原文"), chunk_text_hash("改文"), "文本一变 hash 即变（失活依据）");
    }

    /// 批查配对锚：SQL 按 hash IN 命中后须按 (file,hash) 精确配对——跨文件同文同 hash
    /// 时 A 文件的覆写不得串挂 B 文件；表缺降级空映射；空入参短路
    #[test]
    fn b16_overrides_lookup_exact_pair_match() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE chunk_overrides(id INTEGER PRIMARY KEY, file TEXT NOT NULL, section TEXT,
               text_hash TEXT NOT NULL, override_text TEXT NOT NULL,
               revision INTEGER NOT NULL DEFAULT 1, source TEXT,
               created_at TEXT, updated_at TEXT, UNIQUE(file, text_hash));").unwrap();
        let h = chunk_text_hash("同一段原文");
        conn.execute(
            "INSERT INTO chunk_overrides(file,section,text_hash,override_text,revision) \
             VALUES('a.md','s',?,'A 的覆写',3)", [&h]).unwrap();
        // 同 hash 的 B 文件行故意不插——若 SQL 只按 hash 返回会凭空多出 A 的行挂给 B
        let pairs = vec![("a.md".to_string(), h.clone()), ("b.md".to_string(), h.clone())];
        let m = chunk_overrides_lookup(&conn, &pairs);
        assert_eq!(m.len(), 1, "只回 (a.md,h) 一行: {m:?}");
        assert_eq!(m.get(&("a.md".to_string(), h.clone())), Some(&("A 的覆写".to_string(), 3)));
        assert!(m.get(&("b.md".to_string(), h.clone())).is_none(),
            "B 文件无覆写行，同 hash 不得串挂: {m:?}");
        assert!(chunk_overrides_lookup(&conn, &[]).is_empty(), "空入参短路空映射");
        // 表缺（旧夹具）降级空映射不 panic
        let bare = Connection::open_in_memory().unwrap();
        assert!(chunk_overrides_lookup(&bare, &pairs).is_empty(), "表缺降级空映射");
    }

    #[test]
    fn nmem_turn_header_variants_and_system_skip() {
        let raw = "---\nsource: session_nmem\n---\n\n**[1 user]**\n请查一下索引状态\n\n**[2 assistant]**\n好的，正在排查。\n\n**[3 system]**\n内部系统提示词，不能渗入第 2 轮\n\n**[4] user**\n追问第二句\n";
        let (msgs, _) = parse_session_messages(raw);
        assert_eq!(msgs.len(), 3, "system 轮次不计入对话，且第 4 轮正常解析");
        assert_eq!(msgs[0].role, "user");
        assert_eq!(msgs[0].text, "请查一下索引状态");
        assert_eq!(msgs[1].role, "assistant");
        assert_eq!(msgs[1].text, "好的，正在排查。");
        assert_eq!(msgs[2].role, "user");
        assert_eq!(msgs[2].text, "追问第二句");
    }
}
