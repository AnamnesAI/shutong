// ═══ 结构重构 自 kernel 单体按横幅分区搬移（保持原有行为）═══
// 模块：sync
// 去 `use crate:*;` 过渡 glob，显式导入真实引用项（依赖：根/conn/kg/obs/queue/
// rules_api/agent/util 八处；本模块仅 storage_stats_api 用 axum:Json）
// row_ok/qr_noise/mem_db/mem_db_raw 迁出 util.rs，NATIVE_AUTOMATION_CONTEXT +
// record_rust_llm_usage 迁 llm.rs（LLM 域归位）——对 alias 的依赖与 queue_conn/log_event
// 导入随之解除，kg→sync 互依中 kg→sync 侧经 util/llm 改道解除
use crate::{Connection, MemObjectKind, MemUri, MemFragment, RemotePrincipal};
use crate::agent::wiki_read;
use crate::conn::{data_file, kernel_db};
use crate::kg::entity_detail;
use crate::queue::corpus_inbox_dir;
use crate::rules_api::mem_uri_encode;
use crate::util::{mem_db, qr_noise, row_ok};
use axum::Json;


// ═══ ：Spaces 共享语义 ═══
/// strict=硬隔离（默认，现状）；shared=团队共享（全员检索并入；写须授权+非 viewer）；
/// observed=只读共享（授权者检索并入；写仅 owner）。真相源=memory.db spaces.sharing。
pub(crate) fn spaces_ensure_sharing(conn: &Connection) {
    let has: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('spaces') WHERE name='sharing'",
        [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    if has == 0 { let _ = conn.execute_batch(
        "ALTER TABLE spaces ADD COLUMN sharing TEXT NOT NULL DEFAULT 'strict';"); }
    // 归档位（归档空间不进检索并入与切换器，数据保留可恢复）
    let arch: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('spaces') WHERE name='archived'",
        [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    if arch == 0 { let _ = conn.execute_batch(
        "ALTER TABLE spaces ADD COLUMN archived INTEGER NOT NULL DEFAULT 0;"); }
}

pub(crate) fn spaces_ensure_language(conn: &Connection) {
    let has_tbl: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('spaces')",
        [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    if has_tbl == 0 { return; }
    let has: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('spaces') WHERE name='language'",
        [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    if has == 0 {
        let _ = conn.execute_batch(
            "ALTER TABLE spaces ADD COLUMN language TEXT NOT NULL DEFAULT '';");
    }
}

pub(crate) fn space_sharing(conn: &Connection, space: &str) -> String {
    conn.query_row("SELECT sharing FROM spaces WHERE id=?", [space], |r| r.get(0))
        .unwrap_or_else(|_| "strict".into())
}

/// 读可见集（检索/浏览）：primary 须授权或为 shared；merged 并入 shared 全部+observed 已授权。
/// 存储占用统计——分库分目录各自大小 + 关键计数（记忆/血缘/实体/关系/chunks/Wiki 页/语料/会话）
pub(crate) fn dir_size_of(path: &std::path::Path) -> u64 {
    let md = match std::fs::symlink_metadata(path) { Ok(m) => m, Err(_) => return 0 };
    if md.is_file() { return md.len(); }
    if !md.is_dir() { return 0; }
    let mut total = 0u64;
    if let Ok(rd) = std::fs::read_dir(path) {
        for e in rd.flatten() { total += dir_size_of(&e.path()); }
    }
    total
}
pub(crate) fn file_size_of(p: &str) -> u64 { std::fs::metadata(p).map(|m| m.len()).unwrap_or(0) }
pub(crate) fn count_rows_of(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0)
}
pub(crate) fn json_counts(pairs: Vec<(&str, i64)>) -> Vec<serde_json::Value> {
    pairs.into_iter().filter(|(_, n)| *n > 0)
        .map(|(k, n)| serde_json::json!({"k": k, "n": n})).collect()
}

pub(crate) async fn storage_stats_api() -> Json<serde_json::Value> {
    let mem = mem_db();
    let kernel = Connection::open(&kernel_db()).unwrap_or_else(|_| mem_db());
    let corpus_dir = corpus_inbox_dir();
    let (mut corpus_bytes, mut session_bytes, mut corpus_files, mut session_files) = (0u64, 0u64, 0i64, 0i64);
    if let Ok(rd) = std::fs::read_dir(&corpus_dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let sz = e.metadata().map(|m| m.len()).unwrap_or(0);
            if name.contains("-session-") { session_bytes += sz; session_files += 1; }
            else { corpus_bytes += sz; corpus_files += 1; }
        }
    }
    let wiki_dir = data_file("wiki");
    let wiki_pages = std::fs::read_dir(&wiki_dir).map(|rd|
        rd.flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".md")).count()).unwrap_or(0) as i64;
    // queue.db/usage.db 自 E4v10 起并入 kernel.db——
    // 原三行各取一次 file_size_of(&kernel_db)，同一物理文件计 3 次、total 虚高 2×。
    // 如实合并为一行（kernel.db 一次计数），jobs/llm_usage 计数复用同一连接。
    let rows: Vec<(&str, &str, u64, Vec<serde_json::Value>)> = vec![
        ("记忆库（记忆·血缘·结晶·审计）", "memory.db", file_size_of(&data_file("memory.db")),
            json_counts(vec![("记忆", count_rows_of(&mem, "SELECT COUNT(*) FROM memories")),
                ("结晶", count_rows_of(&mem, "SELECT COUNT(*) FROM crystals")),
                ("血缘边", count_rows_of(&mem, "SELECT COUNT(*) FROM links"))])),
        ("图谱/检索/队列/用量（实体·关系·向量块·任务·LLM 调用）", "kernel.db", file_size_of(&kernel_db()),
            json_counts(vec![("实体", count_rows_of(&kernel, "SELECT COUNT(*) FROM kg_entities")),
                ("关系", count_rows_of(&kernel, "SELECT COUNT(*) FROM kg_relations")),
                ("向量块", count_rows_of(&kernel, "SELECT COUNT(*) FROM chunks")),
                ("任务", count_rows_of(&kernel, "SELECT COUNT(*) FROM jobs")),
                ("LLM 调用", count_rows_of(&kernel, "SELECT COUNT(*) FROM llm_usage"))])),
        ("Wiki 知识库", "data/wiki", dir_size_of(std::path::Path::new(&wiki_dir)),
            json_counts(vec![("页面", wiki_pages)])),
        ("语料原文", "corpus/inbox", corpus_bytes,
            json_counts(vec![("文件", corpus_files)])),
        ("会话归档", "corpus/inbox", session_bytes,
            json_counts(vec![("会话", session_files)])),
        ("嵌入/重排模型", "data/models", dir_size_of(std::path::Path::new(&data_file("models"))), vec![]),
        ("运行日志", "data/logs", dir_size_of(std::path::Path::new(&data_file("logs"))), vec![]),
    ];
    let items: Vec<serde_json::Value> = rows.into_iter()
        .map(|(name, store, bytes, counts)| serde_json::json!({
            "name": name, "store": store, "bytes": bytes, "counts": counts })).collect();
    let total: u64 = items.iter().filter_map(|v| v["bytes"].as_u64()).sum();
    Json(serde_json::json!({"items": items, "total": total}))
}

/// 空间统计核心（可测）——memory.db 供记忆/空间真相，kernel.db 供语料/实体计数。
/// crystals 无空间归属（全局结晶）不计数；files/chunks 按 chunks.space_id。
pub(crate) fn spaces_stats_core(mem: &Connection, kernel: &Connection) -> Vec<serde_json::Value> {
    spaces_ensure_sharing(mem);
    spaces_ensure_language(mem);
    let mut out = vec![];
    let Ok(rows) = mem.prepare(
        "SELECT id,name,COALESCE(sharing,'strict'),COALESCE(archived,0),created_at FROM spaces ORDER BY created_at")
        .map(|mut st| st.query_map([], |r| Ok((
            r.get::<_,String>(0)?, r.get::<_,String>(1)?, r.get::<_,String>(2)?,
            r.get::<_,i64>(3)?, r.get::<_,String>(4)?))).map(|it| it.filter_map(row_ok).collect::<Vec<(String, String, String, i64, String)>>()).unwrap_or_default()) else {
        return out;
    };
    for (id, name, sharing, archived, created_at) in rows {
        let (m_total, m_active, last): (i64, i64, String) = mem.query_row(
            "SELECT COUNT(*), COALESCE(SUM(status='active'),0), COALESCE(MAX(created_at),'') \
             FROM memories WHERE space_id=?", [&id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap_or((0, 0, String::new()));
        let (chunks, files): (i64, i64) = kernel.query_row(
            "SELECT COUNT(*), COUNT(DISTINCT file) FROM chunks WHERE space_id=?", [&id],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap_or((0, 0));
        let entities: i64 = kernel.query_row(
            "SELECT COUNT(*) FROM kg_entities WHERE space_id=?", [&id],
            |r| r.get(0)).unwrap_or(0);
        out.push(serde_json::json!({"id": id, "name": name, "sharing": sharing,
            "archived": archived, "created_at": created_at,
            "memories": m_total, "memories_active": m_active,
            "chunks": chunks, "files": files, "entities": entities,
            "last_activity": last}));
    }
    out
}

/// 返回 (space_id, sharing)，primary 首位；不可见 primary → Err。
pub(crate) fn effective_read_spaces(conn: &Connection, p: &RemotePrincipal, primary: &str)
    -> Result<Vec<(String, String)>, String> {
    spaces_ensure_sharing(conn);
    let p_sh = space_sharing(conn, primary);
    if !remote_allow_space(p, primary) && p_sh != "shared" {
        return Err("space access denied".into());
    }
    let mut out = vec![(primary.to_string(), p_sh)];
    if p.retrieval_mode == "merged" {
        if let Ok(mut st) = conn.prepare(
            "SELECT id,name,sharing FROM spaces WHERE sharing IN ('shared','observed') \
             AND COALESCE(archived,0)=0 ORDER BY created_at") {
            if let Ok(rows) = st.query_map([], |r| Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?,
                r.get::<_,String>(2)?))) {
                for (sid, name, sh) in rows.filter_map(row_ok) {
                    if sid == primary { continue; }
                    // 与 api_remote.rs remote_spaces（ G-12）
                    // 同型 id/name 归一——身份授权列表（remote_access users.*.spaces）存空间**名**
                    // （运营配置口径），旧实现拿 spaces 表 **id** 判 remote_allow_space：UI 建空间
                    // id=sp_xxx 与名不同 → 授权空间「列表可见/同步不并入」口径分叉。归一为 id 或
                    // name 任一命中即并入；shared 全员并入、strict/未授权照旧不并入（只放宽到
                    // 授权面，不越界）。既有测试锚：alias.rs r13_3_tests 不动。
                    if sh == "shared" || remote_allow_space(p, &sid) || remote_allow_space(p, &name) {
                        out.push((sid, sh));
                    }
                }
            }
        }
    }
    Ok(out)
}

pub(crate) fn remote_allow_space(p: &RemotePrincipal, space: &str) -> bool {
    !space.is_empty() && (p.spaces.iter().any(|s| s == space) || p.spaces.iter().any(|s| s == "*"))
}

// ════ 端点分工（ 8439 代理已全删，零调用）════
// 全部路由直读本机库（memory.db 真相源 / kernel.db 检索镜像）；云 LLM 走 llm_chat HTTP。

pub(crate) fn text_excerpt(value: &str, limit: usize) -> String {
    let mut out: String = value.chars().take(limit).collect();
    if value.chars().count() > limit {
        out.push('…');
    }
    out
}

/// 状态推导：indexed(账实一致) / stale(有块但源变或无账) / detected(源在无块) / orphan(块在源失)
/// / error(上次入库失败——S1-A，优先于其余态：最后一次尝试的结果最值得关注)
/// 第三参改为账本一致性判定（ledger_sig_state 产出）——None=源文件不在，
/// Some(true)=账实一致（含存量旧账回退命中），Some(false)=指纹不符。
pub(crate) fn source_status(chunks: i64, ledger_sig: &str, fresh: Option<bool>) -> (&'static str, String) {
    match fresh {
        // fresh=None 且零块=文件不存在且从未入库（list 不可达，detail 任意
        // 文件名可达）——原 reason「源文件在但尚未入库」与事实相反，改诚实文案；
        // status 保持 detected（契约五枚举不动），detail 响应另有 exists:false 可判
        None => if chunks > 0 { ("orphan", "源文件已不在 corpus/inbox，索引块保留".into()) } else { ("detected", "源文件不在 corpus/inbox 且无索引块（从未摄取或已移除）——请核对文件名，全量清单见 sources 列表".into()) },
        Some(ok) => {
            if chunks == 0 { return ("detected", "源文件在但尚未入库".into()); }
            if ok { ("indexed", "账实一致".into()) }
            else if ledger_sig.is_empty() { ("stale", "内核指纹账缺失（Python 注册表链导入的旧文件属正常）；如内容未变可忽略，重解析可建立追踪".into()) }
            else { ("stale", "源文件在入库后发生过修改，建议重解析".into()) }
        }
    }
}

/// S1-A：带错误态的状态推导（error 覆盖——旧索引块仍在服务检索，重解析成功后自动回归）
pub(crate) fn source_status_with_error(chunks: i64, ledger_sig: &str, fresh: Option<bool>,
                            last_error: Option<&str>) -> (&'static str, String) {
    match last_error {
        Some(e) => ("error", format!("上次入库失败：{e}（旧索引块仍可检索；修复后重解析自动清除）")),
        None => source_status(chunks, ledger_sig, fresh),
    }
}

/// eval-trend.jsonl 解析 → (date, hybrid) 序列
pub(crate) fn eval_trend_scores(text: &str) -> Vec<(String, f64)> {
    text.lines().filter_map(|line| {
        let v = serde_json::from_str::<serde_json::Value>(line.trim()).ok()?;
        Some((v["date"].as_str()?.to_string(), v["evalset50_hybrid"].as_f64()?))
    }).collect()
}

/// 回归判定——最新分低于前次基线 5% 以上
pub(crate) fn eval_is_regression(prev: f64, latest: f64) -> bool {
    prev > 0.0 && latest < prev * 0.95
}

/// ingest_ledger 时间列名兼容：新库 updated_at / 旧库 ingested_at
/// （同名表异构——位置式写入两边通吃，点名读取必须二选一探测）
pub(crate) fn ledger_ts_col(conn: &Connection) -> &'static str {
    if conn.prepare("SELECT updated_at FROM ingest_ledger LIMIT 0").is_ok() { "updated_at" } else { "ingested_at" }
}

/// S1-A：file → 最近一次入库失败原因（ingest_errors 缺表视作无错）
pub(crate) fn ingest_error_map(conn: &Connection) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    if let Ok(mut st) = conn.prepare("SELECT file,error FROM ingest_errors") {
        for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .unwrap().flatten() {
            map.insert(r.0, r.1);
        }
    }
    map
}

pub(crate) fn object_actions(kind: MemObjectKind) -> serde_json::Value {
    let actions: &[&str] = match kind {
        MemObjectKind::Memory => &["open", "view_graph"],
        MemObjectKind::Thread => &["open"],
        MemObjectKind::Source => &["open"],
        MemObjectKind::Entity | MemObjectKind::Wiki => &["open", "view_graph"],
        MemObjectKind::Crystal => &["open", "view_sources"],
        MemObjectKind::Skill | MemObjectKind::Artifact => &["open"],
        // P 演化计划为只读解析面（审阅流动作 apply/dismiss 走 review_act，不经详情页）
        MemObjectKind::Plan => &[],
        // 待确认记忆同为只读解析面（采纳/拒绝走 pending_resolve，不经详情页）
        MemObjectKind::Pending => &[],
    };
    serde_json::json!(actions)
}

/// S1-B：source_ref → 关联跳转目标（uri, rel, label）。
/// 识别四种生产格式；会话文件走 thread URI，其余走 source URI（裸文件名——
/// 带路径形态过不了 segment 校验，09-14 曾有三处生产者发死链）。
pub(crate) fn source_ref_link(source_ref: &str) -> Option<(String, String, String)> {
    let s = source_ref.trim();
    if let Some(rest) = s.strip_prefix("corpus/inbox/") {
        let file = rest.split('#').next().unwrap_or("");
        if file.is_empty() { return None; }
        if file.contains("-session-") && file.ends_with(".md") {
            Some((format!("mem://thread/{}", mem_uri_encode(file)), "derived_from_thread".to_string(), file.to_string()))
        } else {
            Some((format!("mem://source/{}", mem_uri_encode(file)), "derived_from_source".to_string(), file.to_string()))
        }
    } else if let Some(file) = s.strip_prefix("lib-distill:") {
        let file = file.trim();
        if file.is_empty() { return None; }
        Some((format!("mem://source/{}", mem_uri_encode(file)), "derived_from_source".to_string(), file.to_string()))
    } else {
        None
    }
}

/// S1-B：对象关联跳转（只读反查，全部容错——链接失败不影响详情主文）。
/// 记忆↔源/会话（source_ref）、记忆↔结晶（mem_ids）、实体↔记忆（提及）、
/// 实体↔实体（kg_relations）、结晶↔源记忆、主题↔成员。
pub(crate) fn object_links(uri: &MemUri) -> Vec<serde_json::Value> {
    let mut out: Vec<serde_json::Value> = vec![];
    let mut push = |rel: &str, target: String, label: &str| {
        if out.len() < 12 {
            out.push(serde_json::json!({"rel": rel, "uri": target, "label": label}));
        }
    };
    match uri.kind {
        MemObjectKind::Memory => {
            let conn = mem_db();
            if let Ok(row) = conn.query_row(
                "SELECT source_ref FROM memories WHERE id=?", [&uri.id],
                |r| r.get::<_, String>(0)).inspect_err(qr_noise) {
                if let Some((target, rel, label)) = source_ref_link(&row) {
                    push(&rel, target, &label);
                }
            }
            let like = format!("%{}%", uri.id);
            if let Ok(mut st) = conn.prepare(
                "SELECT id,title FROM crystals WHERE mem_ids LIKE ? AND COALESCE(archived,0)=0 LIMIT 5") {
                for r in st.query_map([&like], |r|
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).unwrap().flatten() {
                    push("crystallized_in", format!("mem://crystal/{}", mem_uri_encode(&r.0)), &r.1);
                }
            };
        }
        MemObjectKind::Thread => {
            let conn = mem_db();
            let like = format!("corpus/inbox/{}%", uri.id);
            if let Ok(mut st) = conn.prepare(
                "SELECT id,title FROM memories WHERE status='active' AND source_ref LIKE ? \
                 ORDER BY rowid DESC LIMIT 10") {
                for r in st.query_map([&like], |r|
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).unwrap().flatten() {
                    push("derived_memory", format!("mem://memory/{}", r.0), &r.1);
                }
            };
        }
        MemObjectKind::Source => {
            let file = uri.id.rsplit('/').next().unwrap_or(&uri.id).to_string();
            let conn = mem_db();
            let like = format!("%corpus/inbox/{file}%");
            if let Ok(mut st) = conn.prepare(
                "SELECT id,title FROM memories WHERE status='active' AND (source_ref LIKE ? \
                 OR source_ref=?) ORDER BY rowid DESC LIMIT 10") {
                for r in st.query_map(rusqlite::params![like, format!("lib-distill:{file}")], |r|
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).unwrap().flatten() {
                    push("derived_memory", format!("mem://memory/{}", r.0), &r.1);
                }
            };
        }
        MemObjectKind::Entity => {
            if let Ok(conn) = Connection::open(kernel_db()) {
                if let Ok(mut st) = conn.prepare(
                    "SELECT b,type FROM kg_relations WHERE a=? AND b!=? UNION ALL \
                     SELECT a,type FROM kg_relations WHERE b=? AND a!=? LIMIT 10") {
                    for r in st.query_map(rusqlite::params![
                        uri.id, uri.id, uri.id, uri.id],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).unwrap().flatten() {
                        push("kg_relation", format!("mem://entity/{}", mem_uri_encode(&r.0)),
                            &format!("{} → {}", r.1, r.0));
                    }
                }
            }
            let conn = mem_db();
            let like = format!("%{}%", uri.id);
            if let Ok(mut st) = conn.prepare(
                "SELECT id,title FROM memories WHERE status='active' AND content LIKE ? \
                 ORDER BY rowid DESC LIMIT 10") {
                for r in st.query_map([&like], |r|
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).unwrap().flatten() {
                    push("mentioned_in", format!("mem://memory/{}", r.0), &r.1);
                }
            };
        }
        MemObjectKind::Crystal => {
            let conn = mem_db();
            if let Ok(raw) = conn.query_row(
                "SELECT mem_ids FROM crystals WHERE id=?", [&uri.id],
                |r| r.get::<_, String>(0)).inspect_err(qr_noise) {
                if let Ok(ids) = serde_json::from_str::<Vec<String>>(&raw) {
                    for id in ids.iter().take(10) {
                        push("source_memory", format!("mem://memory/{id}"), id);
                    }
                }
            }
        }
        MemObjectKind::Wiki => {
            if let Ok(conn) = Connection::open(kernel_db()) {
                if let Ok(mut st) = conn.prepare(
                    "SELECT entity_name FROM wiki_topic_members WHERE topic_id=? LIMIT 10") {
                for r in st.query_map([&uri.id], |r| r.get::<_, String>(0)).unwrap().flatten() {
                    push("topic_member", format!("mem://entity/{}", mem_uri_encode(&r)), &r);
                }
                }
            }
        }
        MemObjectKind::Skill | MemObjectKind::Artifact => {}
        // P 演化计划 links 空（——关联任务经 detail.task_id 可读，不做反查链）
        MemObjectKind::Plan => {}
        // 待确认记忆 links 空（萃取来源 source_ref 在 detail 可读，无反向链语义）
        MemObjectKind::Pending => {}
    }
    out
}

pub(crate) fn object_envelope(
    uri: &MemUri,
    title: &str,
    summary: &str,
    status: &str,
    space_id: &str,
    recorded_at: &str,
    detail: serde_json::Value,
) -> serde_json::Value {
    let canonical = if let Some(message_id) = &uri.message_id {
        format!("mem://thread/{}/message/{message_id}", uri.id)
    } else {
        format!("mem://{}/{}", uri.kind.as_str(), uri.id)
    };
    serde_json::json!({
        "object": {
            "uri": canonical,
            "kind": uri.kind.as_str(),
            "id": uri.id,
            "title": title,
            "summary": text_excerpt(summary, 240),
            "status": status,
            "space_id": space_id,
            "recorded_at": recorded_at,
            "actions": object_actions(uri.kind),
            "links": object_links(uri),
        },
        "detail": detail,
    })
}

/// BUG 修复防线②：resolve 行级三态分类（根治原 `.ok` 吞错）。
/// Ok(row) → Some；QueryReturnedNoRows / 表不存在 → None（未命中 404 契约不动；
/// 空库未建 schema 形态对象必不在——c1_resolve_404 先例，全新 ST_HOME 无
/// memory.db 时 handler 须仍 404 不 500）；其余 Err（行在库但解码失败等）→
/// Err 传播（handler 走 500 分支返回可读错误，不再伪装「不存在」）。
fn resolve_row<T>(r: Result<T, rusqlite::Error>) -> Result<Option<T>, String> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        // 表不存在=SqliteFailure+「no such table: …」消息（空库/未迁移形态）
        Err(rusqlite::Error::SqliteFailure(_, Some(m))) if m.starts_with("no such table") => Ok(None),
        Err(e) => Err(format!("对象行读取失败: {e}")),
    }
}

/// 审裁 action → 中文（memhealth.rs review_plan_items ACTION_ZH 同值表——
/// memhealth 不在此处文件边界内取同值副本；action 可为复合值（如 keep_memory:mem_x）
/// 前缀匹配，未知值回退「演化建议」同款兜底。两处改动须人工同步）。
pub(crate) fn adjudication_action_zh(action: &str) -> &'static str {
    const ACTION_ZH: [(&str, &str); 5] = [
        ("keep_memory", "保留一条（吸收合并）"),
        ("keep_both_linked", "双留并互链"),
        ("supersede", "甲替代乙（版本链）"),
        ("merge", "合并为一条"),
        ("mark_unrelated", "标记无关"),
    ];
    ACTION_ZH.iter().find(|(k, _)| action.starts_with(k))
        .map(|(_, v)| *v).unwrap_or("演化建议")
}

/// B2 块级寻址：按锚查 chunks 挂块级 detail。file 条件限定防 rowid 串文件；
/// 未命中（重灌 rowid 漂移/section 改名）不报错——降级文件级 + matched:false，
/// 引用不死链。两形态 SQL 各自独立（列固定，值全程参数化）。
fn source_fragment_detail(conn: &Connection, file: &str, frag: &MemFragment) -> serde_json::Value {
    let (anchor, hit): (String, rusqlite::Result<serde_json::Value>) = match frag {
        MemFragment::Chunk(id) => (format!("c{id}"), conn.query_row(
            "SELECT id, section, text FROM chunks WHERE id=? AND file=? LIMIT 1",
            rusqlite::params![id, file],
            |r| Ok(serde_json::json!({
                "chunk_id": r.get::<_, i64>(0)?,
                "section": r.get::<_, String>(1)?,
                "text": r.get::<_, String>(2)?,
            })),
        )),
        MemFragment::Section(sec) => (format!("sec-{sec}"), conn.query_row(
            "SELECT id, section, text FROM chunks WHERE section=? AND file=? LIMIT 1",
            rusqlite::params![sec, file],
            |r| Ok(serde_json::json!({
                "chunk_id": r.get::<_, i64>(0)?,
                "section": r.get::<_, String>(1)?,
                "text": r.get::<_, String>(2)?,
            })),
        )),
    };
    let mut out = serde_json::json!({"anchor": anchor, "matched": false});
    if let Ok(h) = hit {
        out["matched"] = serde_json::json!(true);
        out["chunk_id"] = h["chunk_id"].clone();
        out["section"] = h["section"].clone();
        out["text"] = h["text"].clone();
    }
    out
}

/// BE-OBJ-01：统一对象只读解析器。只查询既有存储，不迁移、不回写。
pub(crate) fn resolve_mem_object(uri: &MemUri) -> Result<Option<serde_json::Value>, String> {
    match uri.kind {
        MemObjectKind::Memory => {
            let conn = mem_db();
            // 兼容历史导入记录中为空的来源列。
            let row = resolve_row(conn.query_row(
                "SELECT id,title,content,type,COALESCE(importance,0.5),labels,status,created_at,\
                        follow_up_at,COALESCE(source_ref,''),COALESCE(owner,''),\
                        COALESCE(claim_status,'asserted'),space_id FROM memories WHERE id=?",
                [&uri.id],
                |r| Ok(serde_json::json!({
                    "id": r.get::<_,String>(0)?, "title": r.get::<_,String>(1)?,
                    "content": r.get::<_,String>(2)?, "type": r.get::<_,String>(3)?,
                    "importance": r.get::<_,f64>(4)?, "labels": r.get::<_,String>(5)?,
                    "status": r.get::<_,String>(6)?, "created_at": r.get::<_,String>(7)?,
                    "follow_up_at": r.get::<_,String>(8)?, "source_ref": r.get::<_,String>(9)?,
                    "owner": r.get::<_,String>(10)?, "claim_status": r.get::<_,String>(11)?,
                    "space_id": r.get::<_,String>(12)?,
                })),
            ))?;
            Ok(row.map(|detail| {
                let title = detail["title"].as_str().unwrap_or("").to_string();
                let summary = detail["content"].as_str().unwrap_or("").to_string();
                let status = detail["status"].as_str().unwrap_or("active").to_string();
                let space = detail["space_id"].as_str().unwrap_or("default").to_string();
                let recorded = detail["created_at"].as_str().unwrap_or("").to_string();
                object_envelope(uri, &title, &summary, &status, &space, &recorded, detail)
            }))
        }
        MemObjectKind::Crystal => {
            let conn = mem_db();
            // mem_ids 可空列 COALESCE——原 typed get 对 NULL 行解码失败经
            // .ok 吞成 404「不存在」（行在库却报已删，直插/外部同步形态可产生 NULL）。
            // BUG 修复防线②：.ok 改 resolve_row 三态（同款吞错一并修）
            let row = resolve_row(conn.query_row(
                "SELECT id,title,content,COALESCE(mem_ids,''),score,COALESCE(updated_at,'') FROM crystals WHERE id=?",
                [&uri.id],
                |r| Ok(serde_json::json!({
                    "id": r.get::<_,String>(0)?, "title": r.get::<_,String>(1)?,
                    "content": r.get::<_,String>(2)?, "mem_ids": r.get::<_,String>(3)?,
                    "score": r.get::<_,f64>(4)?, "updated_at": r.get::<_,String>(5)?,
                })),
            ))?;
            Ok(row.map(|detail| {
                let title = detail["title"].as_str().unwrap_or("").to_string();
                let summary = detail["content"].as_str().unwrap_or("").to_string();
                let recorded = detail["updated_at"].as_str().unwrap_or("").to_string();
                object_envelope(uri, &title, &summary, "active", "default", &recorded, detail)
            }))
        }
        MemObjectKind::Artifact => {
            let conn = mem_db();
            // BUG 修复防线②：.ok 改 resolve_row 三态（同款吞错——
            // 行在库但列解码失败原被吞成 404「不存在」；未命中/无表仍 None）
            let row = resolve_row(conn.query_row(
                "SELECT id,version,title,kind,content_md,source_refs,created_at,updated_at \
                 FROM artifacts WHERE id=? ORDER BY version DESC LIMIT 1",
                [&uri.id],
                |r| Ok(serde_json::json!({
                    "id": r.get::<_,String>(0)?, "version": r.get::<_,i64>(1)?,
                    "title": r.get::<_,String>(2)?, "kind": r.get::<_,String>(3)?,
                    "content_md": r.get::<_,String>(4)?, "source_refs": r.get::<_,String>(5)?,
                    "created_at": r.get::<_,String>(6)?, "updated_at": r.get::<_,String>(7)?,
                })),
            ))?;
            Ok(row.map(|detail| {
                let title = detail["title"].as_str().unwrap_or("").to_string();
                let summary = detail["content_md"].as_str().unwrap_or("").to_string();
                let recorded = detail["updated_at"].as_str().unwrap_or("").to_string();
                object_envelope(uri, &title, &summary, "active", "default", &recorded, detail)
            }))
        }
        MemObjectKind::Skill => {
            let conn = mem_db();
            // BUG 修复防线②：.ok 改 resolve_row 三态（同款吞错一并修）
            let row = resolve_row(conn.query_row(
                "SELECT id,name,body,enabled,created_at FROM skills WHERE id=?",
                [&uri.id],
                |r| Ok(serde_json::json!({
                    "id": r.get::<_,String>(0)?, "name": r.get::<_,String>(1)?,
                    "body": r.get::<_,String>(2)?, "enabled": r.get::<_,i64>(3)? != 0,
                    "created_at": r.get::<_,String>(4)?,
                })),
            ))?;
            Ok(row.map(|detail| {
                let title = detail["name"].as_str().unwrap_or("").to_string();
                let summary = detail["body"].as_str().unwrap_or("").to_string();
                let status = if detail["enabled"].as_bool().unwrap_or(false) { "active" } else { "disabled" };
                let recorded = detail["created_at"].as_str().unwrap_or("").to_string();
                object_envelope(uri, &title, &summary, status, "default", &recorded, detail)
            }))
        }
        MemObjectKind::Entity => {
            let detail = entity_detail(&uri.id);
            if detail.as_object().map(|v| v.is_empty()).unwrap_or(true) {
                return Ok(None);
            }
            Ok(Some(object_envelope(uri, &uri.id, "知识图谱实体", "active", "default", "", detail)))
        }
        MemObjectKind::Wiki => {
            let Some(content) = wiki_read(&uri.id) else { return Ok(None) };
            let detail = serde_json::json!({"topic_id": uri.id, "content": content});
            Ok(Some(object_envelope(uri, &uri.id, &content, "active", "default", "", detail)))
        }
        MemObjectKind::Thread => {
            // T13-L27：改调 crate:queue:corpus_inbox_dir（原为 data_root 逐字内联副本）
            let path = corpus_inbox_dir().join(&uri.id);
            if !uri.id.contains("-session-") || !uri.id.ends_with(".md") || !path.is_file() {
                return Ok(None);
            }
            let content = std::fs::read_to_string(&path).map_err(|e| format!("读取会话失败: {e}"))?;
            let detail = serde_json::json!({
                "file": uri.id, "content": content, "message_id": uri.message_id,
            });
            Ok(Some(object_envelope(uri, &uri.id, &content, "active", "default", "", detail)))
        }
        MemObjectKind::Source => {
            let conn = Connection::open(kernel_db()).map_err(|e| e.to_string())?;
            // 兼容两种 URI 形态：裸文件名（canonical）与历史带路径形态（corpus/inbox/<file>）
            let file = uri.id.strip_prefix("corpus/inbox/").unwrap_or(&uri.id).to_string();
            let mut stmt = conn.prepare(
                "SELECT file,COUNT(*),COALESCE(MAX(date),''),COALESCE(MAX(text),'') \
                 FROM chunks WHERE file=? OR CAST(id AS TEXT)=? GROUP BY file LIMIT 1",
            ).map_err(|e| e.to_string())?;
            // BUG 修复防线②：.ok 改 resolve_row 三态（同款吞错一并修）
            let row = resolve_row(stmt.query_row(rusqlite::params![file, file], |r| Ok(serde_json::json!({
                "file": r.get::<_,String>(0)?, "chunks": r.get::<_,i64>(1)?,
                "date": r.get::<_,String>(2)?, "sample": r.get::<_,String>(3)?,
            }))))?;
            Ok(row.map(|mut detail| {
                // 带块级锚时挂 fragment detail（命中=块级，未命中=降级文件级
                // matched:false）；不带锚（B1 裸形态）响应零变化
                if let Some(frag) = &uri.fragment {
                    detail["fragment"] = source_fragment_detail(&conn, &file, frag);
                }
                let title = detail["file"].as_str().unwrap_or(&uri.id).to_string();
                let summary = detail["sample"].as_str().unwrap_or("").to_string();
                let recorded = detail["date"].as_str().unwrap_or("").to_string();
                object_envelope(uri, &title, &summary, "indexed", "default", &recorded, detail)
            }))
        }
        MemObjectKind::Plan => {
            // P 演化计划解析——kernel.db agent_plans 行，
            // LEFT JOIN agent_tasks 取任务标题做 title（孤儿计划/任务已删回退
            // 「演化计划 {id 前 12}」）。行级三态沿 resolve_row：未命中/无表（全新
            // ST_HOME 未建 agent schema）→ None（404 契约），解码失败 → Err（500 可读）。
            // context_recipe_json/authority_snapshot 为潜在长 JSON，不入 detail（省略
            // +标注，防详情页/日志巨体与内容外泄）；关联任务空间承接 envelope.space_id。
            // 票双源：报障 URI（plan_+10hex，演化建议 feed 卡片
            // memhealth.rs review_plan_items 下发）落 memory.db adjudication_plans——
            // 源一 agent_plans 未命中时回退查源二（detail.source 标记来源，供 handler
            // 身份判别：agent 源=运维面身份拒；adjudication 源=按 mem_a/mem_b 行空间
            // 校验放行，I3 列表同口径）。
            // ── 源一：agent_plans（P 票保持，优先）──
            let kernel = Connection::open(kernel_db()).map_err(|e| e.to_string())?;
            let row = resolve_row(kernel.query_row(
                "SELECT p.id, p.task_id, p.version, p.schedule, p.status, p.next_run_at, \
                        p.created_at, COALESCE(t.title,''), COALESCE(t.space_id,'default') \
                 FROM agent_plans p LEFT JOIN agent_tasks t ON t.id=p.task_id WHERE p.id=?",
                [&uri.id],
                |r| Ok(serde_json::json!({
                    "id": r.get::<_,String>(0)?, "task_id": r.get::<_,String>(1)?,
                    "version": r.get::<_,i64>(2)?, "schedule": r.get::<_,String>(3)?,
                    "status": r.get::<_,String>(4)?, "next_run_at": r.get::<_,String>(5)?,
                    "created_at": r.get::<_,String>(6)?, "task_title": r.get::<_,String>(7)?,
                    "space_id": r.get::<_,String>(8)?,
                })),
            ))?;
            if let Some(mut detail) = row {
                detail["source"] = serde_json::json!("agent");
                let id = detail["id"].as_str().unwrap_or("").to_string();
                let task_title = detail["task_title"].as_str().unwrap_or("").to_string();
                let title = if task_title.is_empty() {
                    format!("演化计划 {}", id.chars().take(12).collect::<String>())
                } else { task_title };
                let schedule = detail["schedule"].as_str().unwrap_or("").to_string();
                // summary= schedule 摘要（空 schedule=无定时，注明手动/事件触发）
                let summary = if schedule.is_empty() {
                    "无定时调度（手动/事件触发）".to_string()
                } else {
                    format!("调度：{schedule}")
                };
                let status = detail["status"].as_str().unwrap_or("ready").to_string();
                let space = detail["space_id"].as_str().unwrap_or("default").to_string();
                let recorded = detail["created_at"].as_str().unwrap_or("").to_string();
                // 长 JSON 省略标注（截断或省略+标注——取省略，原文留库可查）
                detail["context_recipe_json"] = serde_json::json!(
                    "（过长省略——完整内容见 agent_plans.context_recipe_json）");
                detail["authority_snapshot"] = serde_json::json!(
                    "（过长省略——完整内容见 agent_plans.authority_snapshot）");
                return Ok(Some(object_envelope(uri, &title, &summary, &status, &space,
                    &recorded, detail)));
            }
            // ── 源二回退：adjudication_plans（P2；两源 id 同为 plan_ 前缀，碰撞时源一优先）──
            // envelope：title=「审裁计划：{action 中文}」/summary=note（空回退 mem_a ⇄ mem_b
            // feed 卡片 detail 同款）；detail 十列 + mem_a/mem_b 空间（身份判别用，
            // 查无行=None 与 I3 列表「隐藏整行」对齐）；applied_result 有则解析（建单空串）。
            let conn = mem_db();
            let row = resolve_row(conn.query_row(
                "SELECT plan_id, mem_a, mem_b, action, COALESCE(note,''), created_at, \
                        COALESCE(status,'pending'), COALESCE(ver_a,''), COALESCE(ver_b,''), \
                        COALESCE(expires_at,''), COALESCE(applied_result,'') \
                 FROM adjudication_plans WHERE plan_id=?",
                [&uri.id],
                |r| Ok(serde_json::json!({
                    "id": r.get::<_,String>(0)?, "mem_a": r.get::<_,String>(1)?,
                    "mem_b": r.get::<_,String>(2)?, "action": r.get::<_,String>(3)?,
                    "note": r.get::<_,String>(4)?, "created_at": r.get::<_,String>(5)?,
                    "status": r.get::<_,String>(6)?, "ver_a": r.get::<_,String>(7)?,
                    "ver_b": r.get::<_,String>(8)?, "expires_at": r.get::<_,String>(9)?,
                    "applied_result_raw": r.get::<_,String>(10)?,
                })),
            ))?;
            Ok(row.map(|mut detail| {
                // 双侧记忆空间点查（不做 JOIN——memories 表缺列/缺表时点查 .ok=None
                // 语义即「查无行不可见」，不会把行在库误判成 404）
                let space_of = |id: &str| -> Option<String> {
                    conn.query_row("SELECT space_id FROM memories WHERE id=?", [id],
                        |r| r.get::<_, String>(0)).ok()
                };
                let mem_a = detail["mem_a"].as_str().unwrap_or("").to_string();
                let mem_b = detail["mem_b"].as_str().unwrap_or("").to_string();
                let (sa, sb) = (space_of(&mem_a), space_of(&mem_b));
                detail["source"] = serde_json::json!("adjudication");
                detail["mem_a_space"] = sa.clone().map(serde_json::Value::from)
                    .unwrap_or(serde_json::Value::Null);
                detail["mem_b_space"] = sb.clone().map(serde_json::Value::from)
                    .unwrap_or(serde_json::Value::Null);
                // note detail 侧 200 截断（防长备注撑爆详情页/日志；summary 走 envelope 240）
                let note = detail["note"].as_str().unwrap_or("").to_string();
                detail["note"] = serde_json::json!(text_excerpt(&note, 200));
                // applied_result 有则解析为对象（非空但非 JSON 时按 adjudicate_plans_api
                // 同款 unwrap_or({}) 兜底，不因脏值 500）；_raw 中转键取出即移除不外泄
                let applied = detail.as_object_mut()
                    .and_then(|o| o.remove("applied_result_raw"))
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default();
                if !applied.is_empty() {
                    detail["applied_result"] = serde_json::from_str::<serde_json::Value>(&applied)
                        .unwrap_or(serde_json::json!({}));
                }
                let action = detail["action"].as_str().unwrap_or("").to_string();
                let title = format!("审裁计划：{}", adjudication_action_zh(&action));
                // summary=note；空备注回退「mem_a ⇄ mem_b」（review_plan_items detail 同款）
                let summary = if note.is_empty() { format!("{mem_a} ⇄ {mem_b}") } else { note };
                let status = detail["status"].as_str().unwrap_or("pending").to_string();
                let space = sa.or(sb).unwrap_or_else(|| "default".to_string());
                let recorded = detail["created_at"].as_str().unwrap_or("").to_string();
                object_envelope(uri, &title, &summary, &status, &space, &recorded, detail)
            }))
        }
        MemObjectKind::Pending => {
            // 票缺口②：待确认记忆解析——kernel.db pending 表
            // （与 list_pending/pending_resolve 同源：待确认唯一真相源是 kernel.db，
            // 旧 memory.db pending 为历史遗留不再读——规范写 memory.db 系笔误，按实表落位）。
            // envelope：title=行 title（空回退「待确认条目 {id}」，防空标题卡片）、
            // summary=content 摘要（envelope 240 截断）、status 恒 pending（表无状态列）、
            // space_id=行空间（身份第三形态行级校验依据）。行级三态沿 resolve_row。
            let conn = Connection::open(kernel_db()).map_err(|e| e.to_string())?;
            let row = resolve_row(conn.query_row(
                "SELECT id,title,content,type,COALESCE(importance,0.5),COALESCE(confidence,1.0),\
                        COALESCE(source_ref,''),COALESCE(created_at,''),COALESCE(space_id,'default') \
                 FROM pending WHERE id=?",
                [&uri.id],
                |r| Ok(serde_json::json!({
                    "id": r.get::<_,String>(0)?, "title": r.get::<_,String>(1)?,
                    "content": r.get::<_,String>(2)?, "type": r.get::<_,String>(3)?,
                    "importance": r.get::<_,f64>(4)?, "confidence": r.get::<_,f64>(5)?,
                    "source_ref": r.get::<_,String>(6)?, "created_at": r.get::<_,String>(7)?,
                    "space_id": r.get::<_,String>(8)?,
                })),
            ))?;
            Ok(row.map(|detail| {
                let id = detail["id"].as_str().unwrap_or("").to_string();
                let title = detail["title"].as_str().unwrap_or("").to_string();
                let title = if title.is_empty() { format!("待确认条目 {id}") } else { title };
                let summary = detail["content"].as_str().unwrap_or("").to_string();
                let space = detail["space_id"].as_str().unwrap_or("default").to_string();
                let recorded = detail["created_at"].as_str().unwrap_or("").to_string();
                object_envelope(uri, &title, &summary, "pending", &space, &recorded, detail)
            }))
        }
    }
}

/// ═══ T13 评审修复批测试═══
#[cfg(test)]
mod t13_review_tests {
    use super::*;

    /// 源文件不存在且零块（fresh=None + chunks=0）——
    /// 原 reason「源文件在但尚未入库」与事实相反（文件根本不在）。走查示例：
    /// GET /api/v2/sources/never-exist.md 返回 200 + detected + 「源文件在但尚未入库」，
    /// agent 会被误导去等重解析。status 保持 detected（契约枚举不动），reason 改为诚实文案；
    /// 本分支仅在 detail API 可达（list 的行要么有块要么文件在 inbox），保持查询接口的兼容行为。
    #[test]
    fn c1_source_status_missing_file_zero_chunks_reason_honest() {
        let (st, reason) = source_status(0, "", None);
        assert_eq!(st, "detected", "契约枚举不动（status_contract 五值）");
        assert!(reason.contains("不在"), "reason 须如实说源文件不在: {reason}");
        assert!(!reason.contains("源文件在但尚未入库"), "不得沿用与事实相反的旧文案: {reason}");
        // 相邻分支不受影响（防顺手修改宽）
        assert_eq!(source_status(3, "", None).0, "orphan", "块在源失仍是 orphan");
        let (st2, reason2) = source_status(0, "", Some(true));
        assert_eq!(st2, "detected", "源在无块仍是 detected");
        assert!(reason2.contains("尚未入库"), "源在无块的 detected 文案不变: {reason2}");
    }


    /// M5 统计对账：kernel.db 物理文件只计一次（E4 v10 队列/用量并入后）——
    /// 行级恰一行 store=kernel.db；total=各行 bytes 之和；该行 bytes 与磁盘实值一致
    /// （原图谱/队列/用量三行各取 file_size_of(kernel_db)，total 虚高 2×）。
    #[tokio::test]
    async fn m5_storage_stats_counts_kernel_db_once() {
        // 合流修：g6_pin_home 短持锁（钉完即释）——断言阶段无锁裸奔，期间任何
        // 重钉 ST_HOME 的测试会撕裂视图（三席并行实测闪败）。改内联钉定全程持锁
        // （seat5 建议版；std:Mutex 不可重入故不能包 g6_pin_home）。
        let _g = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = std::env::temp_dir().join(format!("st_m5_stats_{}", &crate::uuid_v4()[..8]));
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("ST_HOME", home.to_str().unwrap());
        let size_before = file_size_of(&kernel_db());
        let axum::Json(v) = storage_stats_api().await;
        let size_after = file_size_of(&kernel_db());
        let items = v["items"].as_array().expect("items 数组");
        let k_rows: Vec<&serde_json::Value> = items.iter()
            .filter(|it| it["store"].as_str() == Some("kernel.db")).collect();
        assert_eq!(k_rows.len(), 1,
            "kernel.db 必须只计一行（空沙箱 items={items:?}）");
        let total: u64 = v["total"].as_u64().unwrap();
        let sum: u64 = items.iter().filter_map(|it| it["bytes"].as_u64()).sum();
        assert_eq!(total, sum, "total=各行 bytes 之和（对账）");
        // 发版门二咬精修：磁盘等值断言对后台写者不封闭——早前测试遗留的常驻线程
        // （队列轮询/执行器）晚绑定解析 ST_HOME，可在本窗口内写 kernel.db（实测
        // 16K→45K）；锁拦「重钉」拦不住「晚绑定写」。改三明治单调断言：行 bytes
        // 必须落在本窗口首尾磁盘快照之间（跨目录误读/陈旧值都破界）。
        let k_bytes = k_rows[0]["bytes"].as_u64().unwrap();
        assert!(size_before <= k_bytes && k_bytes <= size_after,
            "行 bytes 须在窗口快照区间 [{size_before},{size_after}]，实值 {k_bytes}");
        // 队列/用量计数并入同一行：空沙箱下 jobs/llm_usage 计 0（json_counts 过滤零项），
        // 有数据时同连接 SELECT——不重复开连接、不重复计文件。
    }
}

// 回归测试覆盖来源引用为 NULL 的历史数据。
#[cfg(test)]
mod bug_resolve_null_trap_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    struct RntEnv {
        _g: std::sync::MutexGuard<'static, ()>,
        dir: std::path::PathBuf,
    }
    fn fx(tag: &str) -> RntEnv {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_rnt_{tag}_{}", &crate::uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        RntEnv { _g: lock, dir }
    }
    impl Drop for RntEnv {
        fn drop(&mut self) {
            // 粘性口径（票 H//C1Env 先例）：Drop 只清临时目录不摘 ST_HOME——
            // 摘 env 开「未钉窗口」，并行无锁测试经 log_event→data_root 撞
            // 守卫 panic；下一夹具自会重钉
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// 生产同型 memories 表（conn.rs 建表 DDL 摘录——DEFAULT 不含 NOT NULL，
    /// 直插/外部同步可产生 NULL，nmem 导入时代正是此形态）
    fn create_memories(e: &RntEnv) -> Connection {
        let conn = Connection::open(e.dir.join("memory.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE memories(
               id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL DEFAULT 0.5, labels TEXT DEFAULT '', source_ref TEXT DEFAULT '',
               created_at TEXT DEFAULT '', status TEXT DEFAULT 'active', supersedes TEXT DEFAULT '',
               owner TEXT DEFAULT 'shared', last_confirmed TEXT DEFAULT '',
               claim_status TEXT DEFAULT 'asserted', importance_cap REAL DEFAULT 1.0,
               relation TEXT DEFAULT '', is_latest INTEGER DEFAULT 1,
               valid_from TEXT DEFAULT '', valid_to TEXT DEFAULT '', cognitive_type TEXT DEFAULT '',
               follow_up_at TEXT DEFAULT '', source_grounding TEXT DEFAULT '',
               space_id TEXT NOT NULL DEFAULT 'default');").unwrap();
        conn
    }
    fn mem_uri(id: &str) -> MemUri {
        MemUri { kind: MemObjectKind::Memory, id: id.to_string(), message_id: None, fragment: None }
    }

    /// 红证①（真实复现路径直测，运行库不可写的等价自证）：source_ref=NULL 的
    /// 记忆行 resolve 必须 Some——nmem 导入时代 1565 条正是此形态（现状被 .ok
    /// 吞成 None → 404 假报「引用悬挂」）
    #[test]
    fn bug_null_source_ref_memory_resolves_some() {
        let e = fx("sr");
        let c = create_memories(&e);
        c.execute(
            "INSERT INTO memories(id,title,content,type,importance,status,source_ref,owner,created_at) \
             VALUES('nmem-10000001','历史结论标题','历史结论正文','fact',0.5,'active',NULL,'shared','2026-10-01')",
            []).unwrap();
        let out = resolve_mem_object(&crate::parse_mem_uri("mem://memory/nmem-10000001").unwrap());
        let obj = out.unwrap().expect("source_ref=NULL 的记忆行在库，不得 404 假报不存在");
        assert_eq!(obj["object"]["title"].as_str().unwrap_or(""), "历史结论标题");
        assert_eq!(obj["detail"]["source_ref"].as_str().unwrap_or(""), "", "NULL 归一为空串");
    }

    /// 红证②：owner=NULL同款必须 Some
    #[test]
    fn bug_null_owner_memory_resolves_some() {
        let e = fx("ow");
        let c = create_memories(&e);
        c.execute(
            "INSERT INTO memories(id,title,content,type,importance,status,source_ref,owner,created_at) \
             VALUES('mem-owner-null','标题','正文','fact',0.5,'active','file.md',NULL,'2026-10-01')",
            []).unwrap();
        let out = resolve_mem_object(&mem_uri("mem-owner-null"));
        let obj = out.unwrap().expect("owner=NULL 的记忆行在库，不得 404 假报不存在");
        assert_eq!(obj["detail"]["owner"].as_str().unwrap_or(""), "", "NULL 归一为空串");
    }

    /// 红证③（根治吞错）：行在库但解码失败（importance 存非数值 TEXT——SQLite
    /// 动态类型列存得住，typed get f64 必炸）→ 必须传播 Err（handler 返回可读
    /// 500），不得伪装 Ok(None)「不存在」
    #[test]
    fn bug_decode_error_propagates_err_not_none() {
        let e = fx("dec");
        let c = create_memories(&e);
        c.execute(
            "INSERT INTO memories(id,title,content,type,importance,status,created_at) \
             VALUES('bad-importance','标题','正文','fact','not-a-number','active','2026-10-01')",
            []).unwrap();
        let out = resolve_mem_object(&mem_uri("bad-importance"));
        assert!(out.is_err(),
            "行在库解码失败须 Err（handler 可读 500），不得吞成 Ok(None) 404: {out:?}");
    }

    /// 兼容锚①：行不在库 → Ok(None)（未命中仍 404 的契约不动）
    #[test]
    fn bug_missing_row_still_none() {
        let e = fx("miss");
        let _c = create_memories(&e);
        assert!(resolve_mem_object(&mem_uri("mem_not_exists")).unwrap().is_none(),
            "未命中仍须 Ok(None)（handler 404）");
    }

    /// 兼容锚②：空库无 memories 表 → Ok(None)（c1_resolve_404 先例——全新
    /// ST_HOME 未建 schema 形态对象必不在，resolve 须 404 不 500）
    #[test]
    fn bug_no_table_still_none() {
        let _e = fx("notbl");
        // 不建 memory.db 任何表——mem_db 会开出空库，查询报「no such table」
        assert!(resolve_mem_object(&mem_uri("any-id")).unwrap().is_none(),
            "空库无表形态须 Ok(None)（404），不得升级为 Err/500");
    }
}

// ═══ P mem://plan/<id> 演化计划对象解析 ═══
// 报障链路：审阅中心演化建议 → ObjectLink 下发 mem://plan/<id> → 旧 MemObjectKind
// 无 Plan 变体 → parse 400「未知 mem:// 对象类型」。resolve Plan 分支查 kernel.db
// agent_plans（LEFT JOIN agent_tasks 取任务标题做 title）。env 纪律：ST_HOME_TEST_LOCK
// 全程锁 + 临时 ST_HOME + Drop 守卫粘性口径（RntEnv 同款，禁裸 remove_var）。
#[cfg(test)]
mod plan_object_resolve_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    struct PlanEnv {
        _g: std::sync::MutexGuard<'static, ()>,
        dir: std::path::PathBuf,
    }
    fn fx(tag: &str) -> PlanEnv {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_plan_{tag}_{}", &crate::uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        PlanEnv { _g: lock, dir }
    }
    impl Drop for PlanEnv {
        fn drop(&mut self) {
            // 粘性口径：Drop 只清临时目录不摘 ST_HOME（RntEnv 同款——摘 env 开
            // 「未钉窗口」毒化并行测试；下一夹具自会重钉）
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
    /// kernel.db 造 agent_tasks+agent_plans 各一行（init_agent_schema 生产同型 DDL）
    fn seed_plan(e: &PlanEnv, plan_id: &str, task_id: &str, task_title: &str) {
        let conn = Connection::open(e.dir.join("kernel.db")).unwrap();
        crate::init_agent_schema(&conn);
        conn.execute(
            "INSERT INTO agent_tasks(id,title,goal,space_id,created_at,updated_at) \
             VALUES(?,?,?,'alpha','2026-10-20T00:00:00+00:00','2026-10-20T00:00:00+00:00')",
            [task_id, task_title, "巡检任务目标"]).unwrap();
        conn.execute(
            "INSERT INTO agent_plans(id,task_id,version,schedule,context_recipe_json,\
             authority_snapshot,status,next_run_at,created_at) \
             VALUES(?,?,1,'0 9 * * *',?,?, 'ready','2026-10-21T01:00:00+00:00','2026-10-20T09:00:00+00:00')",
            rusqlite::params![plan_id, task_id,
                r#"{"SECRET-RECIPE":["memories#active"]}"#, r#"{"goal":"SECRET-AUTHORITY"}"#]).unwrap();
    }
    fn plan_uri(id: &str) -> MemUri {
        // P 走生产解析面 parse_mem_uri 构造（红=parse("plan") None——正是报障
        // 400「未知 mem:// 对象类型」根因；不直接构造 MemUri 以保留运行时红证）
        crate::parse_mem_uri(&format!("mem://plan/{id}")).expect("plan 应为受支持对象类型")
    }

    /// 红=旧 parse("plan") None 连 URI 都构造不出；绿=resolve 命中 agent_plans 行，
    /// 信封九字段齐：title 承接任务标题、detail 含六列、长 JSON 省略且不外泄原文
    #[test]
    fn plan_resolve_envelope_with_task_title() {
        let e = fx("env1");
        seed_plan(&e, "plan_fixture01", "task_fx", "每日巡检任务");
        let out = resolve_mem_object(&plan_uri("plan_fixture01")).unwrap()
            .expect("agent_plans 行在库，不得 404");
        let obj = &out["object"];
        assert_eq!(obj["kind"].as_str().unwrap_or(""), "plan");
        assert_eq!(obj["uri"].as_str().unwrap_or(""), "mem://plan/plan_fixture01");
        assert_eq!(obj["title"].as_str().unwrap_or(""), "每日巡检任务", "title 优先任务标题");
        assert_eq!(obj["status"].as_str().unwrap_or(""), "ready");
        assert_eq!(obj["space_id"].as_str().unwrap_or(""), "alpha", "空间承接任务 space_id");
        assert_eq!(obj["recorded_at"].as_str().unwrap_or(""), "2026-10-20T09:00:00+00:00");
        // summary= schedule 摘要
        assert!(obj["summary"].as_str().unwrap_or("").contains("0 9 * * *"),
            "summary 须含 schedule 摘要: {}", obj["summary"]);
        // detail 六列 + 长 JSON 省略标注（不携带原文）
        let d = &out["detail"];
        assert_eq!(d["task_id"].as_str().unwrap_or(""), "task_fx");
        assert_eq!(d["version"].as_i64().unwrap_or(0), 1);
        assert_eq!(d["schedule"].as_str().unwrap_or(""), "0 9 * * *");
        assert_eq!(d["status"].as_str().unwrap_or(""), "ready");
        assert_eq!(d["next_run_at"].as_str().unwrap_or(""), "2026-10-21T01:00:00+00:00");
        assert_eq!(d["created_at"].as_str().unwrap_or(""), "2026-10-20T09:00:00+00:00");
        let raw = out.to_string();
        assert!(raw.contains("省略"), "长 JSON 须带省略标注: {raw}");
        assert!(!raw.contains("SECRET-RECIPE"), "context_recipe 原文不得外泄: {raw}");
        assert!(!raw.contains("SECRET-AUTHORITY"), "authority_snapshot 原文不得外泄: {raw}");
        // ticket 裁定：actions 空、links 空
        assert_eq!(obj["actions"].as_array().map(|a| a.len()).unwrap_or(99), 0, "actions 空");
        assert_eq!(obj["links"].as_array().map(|a| a.len()).unwrap_or(99), 0, "links 空");
    }

    /// 孤儿计划（task_id 无对应 agent_tasks 行/任务已删）→ title 回退「演化计划 {id 前 12}」
    #[test]
    fn plan_orphan_falls_back_to_generic_title() {
        let e = fx("env2");
        seed_plan(&e, "plan_orphan99xyz", "task_gone", "每日巡检任务");
        // 把 plan 指向不存在的任务（模拟任务先行删除）
        Connection::open(e.dir.join("kernel.db")).unwrap()
            .execute("DELETE FROM agent_tasks WHERE id='task_gone'", []).unwrap();
        let out = resolve_mem_object(&plan_uri("plan_orphan99xyz")).unwrap()
            .expect("孤儿计划行在库，不得 404");
        assert_eq!(out["object"]["title"].as_str().unwrap_or(""), "演化计划 plan_orphan9",
            "无任务名回退「演化计划 + id 前 12 字符」: {}", out["object"]["title"]);
    }

    /// 404 契约锚：id 不在库 → Ok(None)（未命中 404 不 500，与八类同口径）
    #[test]
    fn plan_missing_row_still_none() {
        let e = fx("env3");
        seed_plan(&e, "plan_fixture01", "task_fx", "每日巡检任务");
        assert!(resolve_mem_object(&plan_uri("plan_not_exists")).unwrap().is_none(),
            "未命中须 Ok(None)（handler 404）");
    }

    /// 空库无 agent_plans 表 → Ok(None)（c1_resolve_404 先例：全新 ST_HOME 不 500）
    #[test]
    fn plan_no_table_still_none() {
        let _e = fx("env4");
        assert!(resolve_mem_object(&plan_uri("plan_x")).unwrap().is_none(),
            "无表形态须 Ok(None)（404），不得升级为 Err/500");
    }
}

// ═══ Plan 双源回退（adjudication_plans）+ Pending 对象解析 ═══
// 报障链路观测表明memhealth.rs review_plan_items（演化建议 feed 卡片）下发
// mem://plan/{plan_id}，plan_id=「plan_」+10hex（api_mem.rs adjudicate 建单形态），
// 落 memory.db adjudication_plans——P 票 resolver 只查 kernel.db agent_plans → 404。
// 缺口②：api_mem.rs review_feed pending 卡片下发 mem://pending/{id}，MemObjectKind
// 无 Pending → parse 400。本模块红绿：红=现状（双源仅 agent_plans / parse 无 pending）。
#[cfg(test)]
mod p2_dual_source_resolve_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    struct P2Env {
        _g: std::sync::MutexGuard<'static, ()>,
        dir: std::path::PathBuf,
    }
    fn fx(tag: &str) -> P2Env {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_p2_{tag}_{}", &crate::uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        P2Env { _g: lock, dir }
    }
    impl Drop for P2Env {
        fn drop(&mut self) {
            // 粘性口径：Drop 只清临时目录不摘 ST_HOME（PlanEnv 同款，禁裸 remove_var）
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
    /// memory.db 造 memories（两空间）+ adjudication_plans 行（生产同型 DDL，
    /// api_mem.rs adjudicate 建单形态：plan_+10hex、action 可复合值、applied_result JSON 串）
    fn seed_gov(e: &P2Env) {
        let conn = Connection::open(e.dir.join("memory.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS memories(id TEXT PRIMARY KEY, title TEXT, content TEXT,
               type TEXT, status TEXT DEFAULT 'active', created_at TEXT DEFAULT '',
               space_id TEXT DEFAULT 'default');
             CREATE TABLE IF NOT EXISTS adjudication_plans(plan_id TEXT PRIMARY KEY,
               mem_a TEXT, mem_b TEXT, action TEXT, note TEXT, created_at TEXT, status TEXT,
               ver_a TEXT DEFAULT '', ver_b TEXT DEFAULT '',
               expires_at TEXT NOT NULL DEFAULT '', applied_result TEXT DEFAULT '');").unwrap();
        conn.execute(
            "INSERT INTO memories(id,title,content,type,created_at,space_id) VALUES\
             ('mem_alpha1','α记忆一','ALPHA-CONTENT-1','fact','2026-10-20T00:00:00+00:00','alpha')",
            []).unwrap();
        conn.execute(
            "INSERT INTO memories(id,title,content,type,created_at,space_id) VALUES\
             ('mem_alpha2','α记忆二','ALPHA-CONTENT-2','fact','2026-10-20T00:00:00+00:00','alpha')",
            []).unwrap();
        conn.execute(
            "INSERT INTO memories(id,title,content,type,created_at,space_id) VALUES\
             ('mem_beta1','β记忆一','BETA-CONTENT-1','fact','2026-10-20T00:00:00+00:00','beta')",
            []).unwrap();
        conn.execute(
            "INSERT INTO memories(id,title,content,type,created_at,space_id) VALUES\
             ('mem_beta2','β记忆二','BETA-CONTENT-2','fact','2026-10-20T00:00:00+00:00','beta')",
            []).unwrap();
    }
    fn ins_plan(e: &P2Env, id: &str, a: &str, b: &str, action: &str, note: &str,
                status: &str, applied: &str) {
        Connection::open(e.dir.join("memory.db")).unwrap().execute(
            "INSERT INTO adjudication_plans(plan_id,mem_a,mem_b,action,note,created_at,status,\
             ver_a,ver_b,expires_at,applied_result) VALUES(?,?,?,?,?,?,?,\
             'ver_a_hash','ver_b_hash','2099-01-01T00:00:00+00:00',?)",
            rusqlite::params![id, a, b, action, note, "2026-10-21T09:00:00+00:00", status, applied],
        ).unwrap();
    }
    fn plan_uri(id: &str) -> MemUri {
        // 走生产解析面 parse_mem_uri 构造（不直接构造 MemUri，保留 parse 契约）
        crate::parse_mem_uri(&format!("mem://plan/{id}")).expect("plan 应为受支持对象类型")
    }
    fn pending_uri(id: &str) -> MemUri {
        crate::parse_mem_uri(&format!("mem://pending/{id}")).expect("pending 应为受支持对象类型")
    }

    // ── 源二回退：adjudication_plans 命中信封（红=现状仅查 agent_plans → None/404）──

    /// 复合 action（keep_memory:mem_xxx 建单形态）前缀取中文 → title「审裁计划：保留一条（吸收合并）」；
    /// detail 十列齐 + applied_result 有则解析为对象 + note 超 200 截断（SECRET 尾不外泄）
    #[test]
    fn adjudication_plan_resolve_envelope() {
        let e = fx("adja1");
        seed_gov(&e);
        let long_note = format!("{}SECRET-TAIL-XYZ", "备注".repeat(150));
        ins_plan(&e, "plan_adja12ab3", "mem_alpha1", "mem_alpha2",
            "keep_memory:mem_alpha1", &long_note, "pending", r#"{"ok":true,"links":2}"#);
        let out = resolve_mem_object(&plan_uri("plan_adja12ab3")).unwrap()
            .expect("adjudication_plans 行在库，回退源须命中（红=现状 404）");
        let obj = &out["object"];
        assert_eq!(obj["kind"].as_str().unwrap_or(""), "plan");
        assert_eq!(obj["uri"].as_str().unwrap_or(""), "mem://plan/plan_adja12ab3");
        assert_eq!(obj["title"].as_str().unwrap_or(""), "审裁计划：保留一条（吸收合并）",
            "复合 action 前缀取中文: {}", obj["title"]);
        assert!(obj["summary"].as_str().unwrap_or("").starts_with("备注"),
            "summary=note: {}", obj["summary"]);
        assert_eq!(obj["status"].as_str().unwrap_or(""), "pending");
        assert_eq!(obj["space_id"].as_str().unwrap_or(""), "alpha",
            "envelope 空间承接 mem_a 空间");
        assert_eq!(obj["recorded_at"].as_str().unwrap_or(""), "2026-10-21T09:00:00+00:00");
        assert_eq!(obj["actions"].as_array().map(|a| a.len()).unwrap_or(99), 0, "actions 空");
        assert_eq!(obj["links"].as_array().map(|a| a.len()).unwrap_or(99), 0, "links 空");
        let d = &out["detail"];
        assert_eq!(d["source"].as_str().unwrap_or(""), "adjudication", "源标记供 handler 身份判别");
        assert_eq!(d["mem_a"].as_str().unwrap_or(""), "mem_alpha1");
        assert_eq!(d["mem_b"].as_str().unwrap_or(""), "mem_alpha2");
        assert_eq!(d["action"].as_str().unwrap_or(""), "keep_memory:mem_alpha1");
        assert_eq!(d["status"].as_str().unwrap_or(""), "pending");
        assert_eq!(d["ver_a"].as_str().unwrap_or(""), "ver_a_hash");
        assert_eq!(d["ver_b"].as_str().unwrap_or(""), "ver_b_hash");
        assert_eq!(d["expires_at"].as_str().unwrap_or(""), "2099-01-01T00:00:00+00:00");
        assert_eq!(d["applied_result"]["ok"], serde_json::json!(true),
            "applied_result 有则解析为对象: {}", d["applied_result"]);
        assert_eq!(d["applied_result"]["links"], serde_json::json!(2));
        assert_eq!(d["mem_a_space"].as_str().unwrap_or(""), "alpha", "身份判别用双侧空间");
        assert_eq!(d["mem_b_space"].as_str().unwrap_or(""), "alpha");
        let raw = out.to_string();
        assert!(!raw.contains("SECRET-TAIL-XYZ"),
            "note 截断后 SECRET 尾不得入信封（summary 240 / detail 200）: {raw}");
    }

    /// 未知 action（未来新增值）→ title 回退「审裁计划：演化建议」（memhealth 同款兜底词）
    #[test]
    fn adjudication_plan_unknown_action_fallback_zh() {
        let e = fx("adja2");
        seed_gov(&e);
        ins_plan(&e, "plan_adja99zz9", "mem_alpha1", "mem_alpha2", "future_action", "备注", "pending", "");
        let out = resolve_mem_object(&plan_uri("plan_adja99zz9")).unwrap()
            .expect("行在库须命中");
        assert_eq!(out["object"]["title"].as_str().unwrap_or(""), "审裁计划：演化建议",
            "未知 action 回退演化建议: {}", out["object"]["title"]);
        assert!(out["detail"].get("applied_result").is_none(),
            "applied_result 空（未执行）不进 detail");
    }

    /// 双源优先级锚：同 id 两表都在 → agent_plans 优先（规范「先查 agent_plans 保持，
    /// 未命中回退」；agent/adjudication id 同为 plan_ 前缀，碰撞须有确定序）
    #[test]
    fn plan_dual_source_agent_plans_win_on_collision() {
        let e = fx("adja3");
        seed_gov(&e);
        // 源二：adjudication_plans 同 id 行
        ins_plan(&e, "plan_collision1", "mem_alpha1", "mem_alpha2", "merge", "审裁注", "pending", "");
        // 源一：agent_plans 同 id 行（生产同型 DDL）
        let k = Connection::open(e.dir.join("kernel.db")).unwrap();
        crate::init_agent_schema(&k);
        k.execute(
            "INSERT INTO agent_tasks(id,title,goal,created_at,updated_at) \
             VALUES('task_coll','碰撞任务','目标','2026-10-20','2026-10-20')", []).unwrap();
        k.execute(
            "INSERT INTO agent_plans(id,task_id,version,schedule,status,created_at) \
             VALUES('plan_collision1','task_coll',1,'0 9 * * *','ready','2026-10-20T09:00:00+00:00')",
            []).unwrap();
        let out = resolve_mem_object(&plan_uri("plan_collision1")).unwrap()
            .expect("双源碰撞须命中源一");
        assert_eq!(out["detail"]["source"].as_str().unwrap_or(""), "agent",
            "agent_plans 优先");
        assert_eq!(out["detail"]["task_id"].as_str().unwrap_or(""), "task_coll");
        assert!(out["detail"].get("mem_a").is_none(), "不混源");
    }

    /// 双源都未命中 → Ok(None)（handler 404 契约，规范「未命中双源都空→404」）
    #[test]
    fn plan_both_sources_missing_none() {
        let e = fx("adja4");
        seed_gov(&e);
        ins_plan(&e, "plan_adja12ab3", "mem_alpha1", "mem_alpha2", "merge", "注", "pending", "");
        assert!(resolve_mem_object(&plan_uri("plan_other9999")).unwrap().is_none(),
            "双源都空须 Ok(None)（404）");
    }

    // ── Pending（待确认记忆）：kernel.db pending 表解析（红=parse("pending") None）──

    /// 信封：title=行 title、summary=content（envelope 240 截断）、status=pending、
    /// space_id=行空间、recorded_at=created_at；detail 全列 + actions/links 空
    #[test]
    fn pending_resolve_envelope() {
        let e = fx("pend1");
        let k = Connection::open(e.dir.join("kernel.db")).unwrap();
        crate::ensure_pending(&k);
        k.execute(
            "INSERT INTO pending(id,title,content,type,importance,confidence,source_ref,created_at,space_id) \
             VALUES('pendfx01abc','待确认标题','PENDING-CONTENT-BODY','fact',0.6,0.9,'src.md',\
             '2026-10-21T08:00:00+00:00','alpha')", []).unwrap();
        let out = resolve_mem_object(&pending_uri("pendfx01abc")).unwrap()
            .expect("pending 行在库须命中（红=parse 400）");
        let obj = &out["object"];
        assert_eq!(obj["kind"].as_str().unwrap_or(""), "pending");
        assert_eq!(obj["uri"].as_str().unwrap_or(""), "mem://pending/pendfx01abc");
        assert_eq!(obj["title"].as_str().unwrap_or(""), "待确认标题");
        assert!(obj["summary"].as_str().unwrap_or("").contains("PENDING-CONTENT-BODY"),
            "summary=content 摘要: {}", obj["summary"]);
        assert_eq!(obj["status"].as_str().unwrap_or(""), "pending");
        assert_eq!(obj["space_id"].as_str().unwrap_or(""), "alpha", "行空间供身份校验/展示");
        assert_eq!(obj["recorded_at"].as_str().unwrap_or(""), "2026-10-21T08:00:00+00:00");
        assert_eq!(obj["actions"].as_array().map(|a| a.len()).unwrap_or(99), 0,
            "actions 空（采纳/拒绝走 pending_resolve 工具，不经详情页）");
        assert_eq!(obj["links"].as_array().map(|a| a.len()).unwrap_or(99), 0, "links 空");
        let d = &out["detail"];
        assert_eq!(d["id"].as_str().unwrap_or(""), "pendfx01abc");
        assert_eq!(d["content"].as_str().unwrap_or(""), "PENDING-CONTENT-BODY");
        assert_eq!(d["type"].as_str().unwrap_or(""), "fact");
        assert_eq!(d["importance"].as_f64().unwrap_or(0.0), 0.6);
        assert_eq!(d["confidence"].as_f64().unwrap_or(0.0), 0.9);
        assert_eq!(d["source_ref"].as_str().unwrap_or(""), "src.md");
        assert_eq!(d["space_id"].as_str().unwrap_or(""), "alpha");
    }

    /// 空 title 行 → 回退「待确认条目 {id}」（直插/外部同步可产生空 title，防空标题卡片）
    #[test]
    fn pending_empty_title_falls_back_to_generic() {
        let e = fx("pend2");
        let k = Connection::open(e.dir.join("kernel.db")).unwrap();
        crate::ensure_pending(&k);
        k.execute(
            "INSERT INTO pending(id,title,content,type,created_at,space_id) VALUES\
             ('pendempty01','','无标题正文','fact','2026-10-21T08:00:00+00:00','default')",
            []).unwrap();
        let out = resolve_mem_object(&pending_uri("pendempty01")).unwrap().expect("行在库须命中");
        assert_eq!(out["object"]["title"].as_str().unwrap_or(""), "待确认条目 pendempty01",
            "空 title 回退通用标题: {}", out["object"]["title"]);
    }

    /// 未命中/无表 → Ok(None)（404 契约；全新 ST_HOME 不 500——c1_resolve_404 先例）
    /// 注：单夹具内先查未命中再 DROP 表模拟无表形态（fx 持锁不可重入，禁二次 fx）。
    #[test]
    fn pending_missing_row_and_no_table_still_none() {
        let e = fx("pend3");
        let k = Connection::open(e.dir.join("kernel.db")).unwrap();
        crate::ensure_pending(&k);
        k.execute(
            "INSERT INTO pending(id,title,content,type,created_at,space_id) VALUES\
             ('pendfx01abc','t','c','fact','2026-10-21T08:00:00+00:00','default')",
            []).unwrap();
        assert!(resolve_mem_object(&pending_uri("pend_other999")).unwrap().is_none(),
            "未命中须 Ok(None)（404）");
        // 无表形态：DROP 后再解析（resolve 开新连接，见 DROP 后状态）
        k.execute_batch("DROP TABLE pending;").unwrap();
        drop(k);
        assert!(resolve_mem_object(&pending_uri("pend_another1")).unwrap().is_none(),
            "无 pending 表形态须 Ok(None)（404），不得升级 Err/500");
    }
}

/// ═══ merged 读路径 id/name 口径归一 ═══
/// 背景：（G-12）已把 api_remote.rs /remote-api/v1/spaces 判定归一为 id||name
/// （身份授权列表 remote_access users.*.spaces 存空间**名**、UI 建空间 id=sp_xxx），
/// 但 effective_read_spaces merged 分支仍拿 spaces 表 **id** 判 remote_allow_space——
/// 身份授权空间「列表可见/同步不并入」口径分叉。
#[cfg(test)]
mod fix9_merged_name_auth_tests {
    use super::*;
    use crate::RemotePrincipal;

    fn p9(mode: &str, spaces: &[&str], role: &str) -> RemotePrincipal {
        RemotePrincipal { user: "u".into(), role: role.into(),
            spaces: spaces.iter().map(|s| s.to_string()).collect(),
            retrieval_mode: mode.into() }
    }

    fn conn9() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE spaces(id TEXT PRIMARY KEY, name TEXT, created_at TEXT DEFAULT '',
                sharing TEXT NOT NULL DEFAULT 'strict', archived INTEGER NOT NULL DEFAULT 0);
             INSERT INTO spaces(id,name) VALUES ('default','默认空间'),
                ('sp_ab12cd34','甲空间'),('sp_ffff0000','他空间'),('sp_shared','共享空间');")
            .unwrap();
        c
    }

    /// 红测=身份按名授权的 observed 空间在 merged 读路径被排除（旧 id-only 判定）；
    /// 绿=归一后并入。未授权 observed 照旧不并入（只放宽到授权面，不越界）；
    /// shared 全员并入、personal 仅 primary 为既有语义锚。
    #[test]
    fn merged_read_set_matches_authorized_by_name() {
        let c = conn9();
        c.execute("UPDATE spaces SET sharing='observed' WHERE id='sp_ab12cd34'", []).unwrap();
        c.execute("UPDATE spaces SET sharing='observed' WHERE id='sp_ffff0000'", []).unwrap();
        c.execute("UPDATE spaces SET sharing='shared' WHERE id='sp_shared'", []).unwrap();
        // 身份授权列表存空间**名**（remote_access users.*.spaces 运营配置口径）
        let p = p9("merged", &["default", "甲空间"], "editor");
        let set = effective_read_spaces(&c, &p, "default").unwrap();
        let ids: Vec<&str> = set.iter().map(|(s, _)| s.as_str()).collect();
        assert_eq!(ids[0], "default", "primary 首位（既有语义锚）");
        assert!(ids.contains(&"sp_shared"), "shared 空间全员并入（既有语义锚）");
        assert!(ids.contains(&"sp_ab12cd34"),
            "按名授权的 observed 空间须并入（红=旧 id-only 判定排除——G-12 后列表可见/同步不并入口径分叉）");
        assert!(!ids.contains(&"sp_ffff0000"), "未授权 observed 空间照旧不并入（不越界）");
    }

    /// 归一不收窄既有面：id 命中路径保留（授权列表直接存 id 形态照旧并入）；
    /// 归档空间不并入；personal 模式不受归一影响（仅 primary）。
    #[test]
    fn merged_normalization_keeps_id_path_and_guards() {
        let c = conn9();
        c.execute("UPDATE spaces SET sharing='observed' WHERE id IN ('sp_ab12cd34','sp_ffff0000')", []).unwrap();
        c.execute("UPDATE spaces SET archived=1 WHERE id='sp_ffff0000'", []).unwrap();
        // id 命中路径（授权列表存 id 的形态）归一后照旧并入
        let p_id = p9("merged", &["default", "sp_ab12cd34"], "editor");
        let set_id = effective_read_spaces(&c, &p_id, "default").unwrap();
        let ids: Vec<&str> = set_id.iter().map(|(s, _)| s.as_str()).collect();
        assert!(ids.contains(&"sp_ab12cd34"), "id 命中路径保留（归一为 id||name 并集不收窄）");
        assert!(!ids.contains(&"sp_ffff0000"), "归档空间不并入（0.6.43 语义锚）");
        // personal 模式仅 primary（归一只作用于 merged 分支）
        let p_personal = p9("personal", &["default", "甲空间"], "editor");
        assert_eq!(effective_read_spaces(&c, &p_personal, "default").unwrap().len(), 1,
            "personal 模式仅 primary，不受归一影响");
    }
}

// ═══ B2 块级寻址：resolve Source 分支受控 fragment 契约 + 会话引用死链修复 ═══
// env 纪律沿 bug_resolve_null_trap_tests：ST_HOME_TEST_LOCK 全程锁 + 临时 ST_HOME
// （root/home 钉法，inbox=root/corpus/inbox 私有化）+ Drop 粘性口径（只清目录不摘 env）。
#[cfg(test)]
mod b2_source_fragment_resolve_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;
    use crate::parse_mem_uri;

    struct FxEnv {
        _g: std::sync::MutexGuard<'static, ()>,
        root: std::path::PathBuf,
    }
    /// ST_HOME 钉 <root>/home：kernel.db=<root>/home/kernel.db，
    /// inbox=<root>/corpus/inbox（data_root 取 parent 的口径私有化，不落生产 data/）
    fn fx(tag: &str) -> FxEnv {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("st_b2_{tag}_{}", &crate::uuid_v4()[..8]));
        std::fs::create_dir_all(root.join("home")).unwrap();
        std::env::set_var("ST_HOME", root.join("home").to_str().unwrap());
        FxEnv { _g: lock, root }
    }
    impl Drop for FxEnv {
        fn drop(&mut self) {
            // 粘性口径（RntEnv 先例）：只清临时目录不摘 ST_HOME，防未钉窗口裸奔
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// kernel.db chunks 最小 schema（t13 kernel_schema 同款 DDL 摘录）
    fn seed_chunks(e: &FxEnv) -> Connection {
        let conn = Connection::open(e.root.join("home/kernel.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE chunks(
               id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT,
               occurred_start TEXT, occurred_end TEXT, text TEXT, vector BLOB, vector_i8 BLOB,
               origin TEXT NOT NULL DEFAULT 'python', alias_tokens TEXT,
               space_id TEXT NOT NULL DEFAULT 'default');
             INSERT INTO chunks(file, section, type, date, text) VALUES
               ('doc.md','H1 > H2','text','2026-10-28','第一条正文'),
               ('doc.md','H3','text','2026-10-28','第二条正文'),
               ('other.md','H1 > H2','text','2026-10-28','他文件同节名正文');").unwrap();
        conn
    }

    #[test]
    fn b2_chunk_anchor_hit_returns_block_detail() {
        let e = fx("chit");
        let _c = seed_chunks(&e);
        let obj = resolve_mem_object(&parse_mem_uri("mem://source/doc.md#c1").unwrap())
            .unwrap().expect("文件在库必须命中");
        let f = &obj["detail"]["fragment"];
        assert_eq!(f["matched"], serde_json::json!(true), "c 锚命中挂块级");
        assert_eq!(f["chunk_id"], serde_json::json!(1));
        assert_eq!(f["section"], serde_json::json!("H1 > H2"));
        assert_eq!(f["text"], serde_json::json!("第一条正文"));
        // 文件级字段照旧 + B1 裸形态 canonical uri 不变
        assert_eq!(obj["detail"]["sample"], serde_json::json!("第二条正文"));
        assert_eq!(obj["object"]["uri"], serde_json::json!("mem://source/doc.md"));
    }

    #[test]
    fn b2_chunk_anchor_miss_or_cross_file_falls_back() {
        let e = fx("cmiss");
        let _c = seed_chunks(&e);
        // rowid 不存在（重灌漂移形态）→ 降级文件级 matched:false，不报错
        let obj = resolve_mem_object(&parse_mem_uri("mem://source/doc.md#c999").unwrap())
            .unwrap().expect("降级仍须返回文件级对象");
        let f = &obj["detail"]["fragment"];
        assert_eq!(f["matched"], serde_json::json!(false));
        assert_eq!(f["anchor"], serde_json::json!("c999"));
        assert!(f.get("chunk_id").is_none(), "未命中不携带块级字段");
        assert_eq!(obj["detail"]["file"], serde_json::json!("doc.md"), "文件级字段保留");
        // rowid 在库但属他文件 → file 限定拦住，同样降级（防串文件）
        let obj = resolve_mem_object(&parse_mem_uri("mem://source/doc.md#c3").unwrap())
            .unwrap().unwrap();
        assert_eq!(obj["detail"]["fragment"]["matched"], serde_json::json!(false));
    }

    #[test]
    fn b2_section_anchor_hit_and_miss() {
        let e = fx("sec");
        let _c = seed_chunks(&e);
        // sec 稳定锚：百分号编码 "H1 > H2" 命中（同文件与他文件同节名以 file 限定区分）
        let obj = resolve_mem_object(
            &parse_mem_uri("mem://source/doc.md#sec-H1%20%3E%20H2").unwrap())
            .unwrap().unwrap();
        let f = &obj["detail"]["fragment"];
        assert_eq!(f["matched"], serde_json::json!(true));
        assert_eq!(f["section"], serde_json::json!("H1 > H2"));
        assert_eq!(f["text"], serde_json::json!("第一条正文"), "file 限定取本文件块");
        // 节名不存在 → 降级 matched:false
        let obj = resolve_mem_object(
            &parse_mem_uri("mem://source/doc.md#sec-%E4%B8%8D%E5%AD%98%E5%9C%A8").unwrap())
            .unwrap().unwrap();
        assert_eq!(obj["detail"]["fragment"]["matched"], serde_json::json!(false));
    }

    /// 会话加工台「复制引用」死链修复契约：UI 新生成的 thread 两段形态
    /// （threads_api 只列 inbox 的 -session-.md，与 Thread resolve 分支守卫同口径）
    /// 必须能 parse+resolve 走通；旧 source+编码路径+#message 形态已被 parse 拒（死链钉死）。
    #[test]
    fn b2_workbench_copy_ref_thread_uri_walks_through() {
        let e = fx("ref");
        let inbox = e.root.join("corpus/inbox");
        std::fs::create_dir_all(&inbox).unwrap();
        let file = "2026-10-28-session-zcode-b2.md";
        std::fs::write(inbox.join(file), "source: session_zcode\n\n#3 用户消息").unwrap();
        // UI 生成形态（纯 ASCII 文件名 encodeURIComponent 恒等）：parse → resolve 全链
        let uri = parse_mem_uri(&format!("mem://thread/{file}/message/3")).unwrap();
        assert_eq!(uri.message_id.as_deref(), Some("3"));
        let obj = resolve_mem_object(&uri).unwrap().expect("inbox 会话文件必须可 resolve");
        assert_eq!(obj["detail"]["message_id"], serde_json::json!("3"));
        // canonical 回环：envelope 的 uri 与生成形态一致（复制再打开不换形）
        assert_eq!(obj["object"]["uri"],
            serde_json::json!(format!("mem://thread/{file}/message/3")));
        // 旧死链形态（编码 / + #message）维持 parse 拒——防回归复活
        assert!(parse_mem_uri(
            "mem://source/corpus%2Finbox%2F2026-10-28-session-zcode-b2.md#message-3").is_err());
    }
}

// 增强项：导出里的「出自哪颗结晶」不把归档结晶当在册。
#[cfg(test)]
mod exp_t8_object_links_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    #[test]
    fn exp_t8_object_links_skip_archived_crystals() {
        let _lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_t8_links_{}", &crate::obs::uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        crate::log::log_path_override_set(Some(dir.join("logs/kernel.log").to_str().unwrap().to_string()));
        Connection::open(dir.join("memory.db")).unwrap().execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, source_ref TEXT DEFAULT '');
             INSERT INTO memories(id) VALUES('m1');
             CREATE TABLE crystals(id TEXT PRIMARY KEY, title TEXT, mem_ids TEXT, archived INTEGER DEFAULT 0);
             INSERT INTO crystals VALUES('live','在册结晶','[\"m1\"]',0);
             INSERT INTO crystals VALUES('old','已归档结晶','[\"m1\"]',1);").unwrap();
        let links = object_links(&MemUri { kind: MemObjectKind::Memory, id: "m1".into(), message_id: None, fragment: None });
        let crystal_links: Vec<&str> = links.iter().filter(|l| l["rel"] == "crystallized_in")
            .map(|l| l["label"].as_str().unwrap_or("")).collect();
        assert_eq!(crystal_links, ["在册结晶"], "归档结晶不出现在导出里: {links:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
