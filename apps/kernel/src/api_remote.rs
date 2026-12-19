//! 结构拆分（大文件治理）：自 lib.rs serve 体内按域迁出——纯结构搬移零行为
//! 变化。
use crate::*;
use axum::Json;
use crate::{Connection, Path};
// ═══ ：受控远程只读面 ═══
// 只在 ST_TRUST_REMOTE_AUTH=1 时启用；公网代理只能路由本前缀，禁止转发 /api。
pub(crate) fn remote_gate(headers: &axum::http::HeaderMap, space: Option<&str>, action: &str)
    -> Result<RemotePrincipal, axum::response::Response> {
    use axum::response::IntoResponse;
    let p = match remote_auth(headers) {
        Ok(p) => p,
        Err((status, error)) => {
            let claimed = headers.get("remote-user").and_then(|v| v.to_str().ok()).unwrap_or("anonymous");
            remote_audit(claimed, action, space.unwrap_or(""), "denied_auth");
            return Err((status, Json(serde_json::json!({"error": error}))).into_response());
        }
    };
    // 限流前置于空间校验——旧序（空间校验→限流）下 denied_space 是无成本通道，
    // 同一身份可无限刷审计行（每笔 denied_space 都落 audit_log 且不耗速率预算）。
    // 前移后越权空间探测与正常流量同池计量，超限先 429（denied_rate 审计照留）。
    if remote_rate_limit(&p).is_err() {
        remote_audit(&p.user, action, space.unwrap_or(""), "denied_rate");
        return Err((axum::http::StatusCode::TOO_MANY_REQUESTS,
            [(axum::http::header::RETRY_AFTER, "60")],
            Json(serde_json::json!({"error": "rate limit exceeded"}))).into_response());
    }
    if let Some(sp) = space {
        // shared 空间全员可读（检索并入的前提）；observed/strict 仍须授权
        let readable = remote_allow_space(&p, sp) || space_sharing(&mem_db(), sp) == "shared";
        if !readable {
            remote_audit(&p.user, action, sp, "denied_space");
            return Err((axum::http::StatusCode::FORBIDDEN,
                Json(serde_json::json!({"error": "space access denied"}))).into_response());
        }
    }
    Ok(p)
}

pub(crate) async fn remote_capabilities(headers: axum::http::HeaderMap) -> axum::response::Response {
    use axum::response::IntoResponse;
    let p = match remote_gate(&headers, None, "remote.capabilities") { Ok(p) => p, Err(r) => return r };
    remote_audit(&p.user, "remote.capabilities", "", "allowed");
    Json(serde_json::json!({
        "version": 1, "mode": "read-only-pilot", "identity": "trusted-proxy-allowlist",
        "user": p.user, "role": p.role, "spaces": p.spaces,
        "retrieval_mode": p.retrieval_mode,
        "endpoints": ["capabilities", "whoami", "spaces", "search", "memories", "memory", "graph", "sync-status"],
        "writes": false
    })).into_response()
}

/// 远程薄客户端身份探测——connect/doctor 验证 key 并取身份档案（user/role/spaces）。
pub(crate) async fn remote_whoami(headers: axum::http::HeaderMap) -> axum::response::Response {
    use axum::response::IntoResponse;
    let p = match remote_gate(&headers, None, "remote.whoami") { Ok(p) => p, Err(r) => return r };
    remote_audit(&p.user, "remote.whoami", "", "allowed");
    Json(serde_json::json!({
        "ok": true, "user": p.user, "role": p.role, "spaces": p.spaces,
        "retrieval_mode": p.retrieval_mode,
        "server_version": env!("CARGO_PKG_VERSION"),
        "tool_face": "/mcp", "mode": "remote-client",
        "note": "记忆全部记录于主机端；客户端自带模型，经 /mcp 工具面读写",
        // 0.6.65明示两面口径——/mcp 空间强制按白名单（不含 shared 并入），
        // /remote-api 保留 shared/merged 语义；无空间语义的工具（fs/图谱/结晶等）在 /mcp 身份作用域内不可用
        "space_semantics": "mcp=allowlist-only; remote-api=shared+merged"
    })).into_response()
}

pub(crate) async fn remote_spaces(headers: axum::http::HeaderMap) -> axum::response::Response {
    use axum::response::IntoResponse;
    let p = match remote_gate(&headers, None, "remote.spaces") { Ok(p) => p, Err(r) => return r };
    let conn = mem_db();
    spaces_ensure_sharing(&conn);
    let mut rows = vec![];
    if let Ok(mut st) = conn.prepare(
        "SELECT id,name,created_at,COALESCE(sharing,'strict') FROM spaces ORDER BY created_at") {
        rows = st.query_map([], |r| Ok(serde_json::json!({
            "id": r.get::<_,String>(0)?, "name": r.get::<_,String>(1)?,
            "created_at": r.get::<_,String>(2)?, "sharing": r.get::<_,String>(3)?
        }))).map(|it| it.filter_map(row_ok).filter(|v| {
            // （G-12，）：判定 id/name 归一——身份授权列表（remote_access
            // users.*.spaces）存空间**名**（运营配置口径），旧实现拿 spaces 表 **id** 判
            // remote_allow_space：UI 建空间 id=sp_xxx 与名不同 → 授权空间被整行滤除
            // （身份恒 []，多滤不泄漏）。归一为 id 或 name 任一命中即可见；未授权照旧
            // 滤除（只放宽到授权面，不越界）。既有测试锚：auth.rs remote_allow_space
            // 纯函数锚不动；本模块 g12_remote_spaces 回归测试把关。
            let sp = v["id"].as_str().unwrap_or("");
            let nm = v["name"].as_str().unwrap_or("");
            let sh = v["sharing"].as_str().unwrap_or("strict");
            // 授权空间全可见（id/name 双判定）；shared 全员可见；observed 未授权滤除（strict 未授权同理）
            remote_allow_space(&p, sp) || remote_allow_space(&p, nm) || sh == "shared"
        }).collect()).unwrap_or_default();
    }
    remote_audit(&p.user, "remote.spaces", "", "allowed");
    Json(serde_json::Value::Array(rows)).into_response()
}

pub(crate) async fn remote_memories(headers: axum::http::HeaderMap,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String,String>>)
    -> axum::response::Response {
    use axum::response::IntoResponse;
    let Some(space) = q.get("space").map(String::as_str).filter(|s| !s.is_empty()) else {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error":"space is required"}))).into_response();
    };
    let p = match remote_gate(&headers, Some(space), "remote.memories") { Ok(p) => p, Err(r) => return r };
    let limit = q.get("limit").and_then(|v| v.parse::<i64>().ok()).unwrap_or(30).clamp(1, 50);
    // merged 检索并入——primary 首位（限额内），并入空间各带来源标记（sharing 字段）
    let Ok(spaces) = effective_read_spaces(&mem_db(), &p, space) else {
        return (axum::http::StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error":"space access denied"}))).into_response();
    };
    let conn = Connection::open(kernel_db()).unwrap();
    let mut out = vec![];
    for (sid, sh) in &spaces {
        let cap = if sid == space { limit } else { 10 };
        let mark = if sid == space { String::new() } else { sh.clone() };
        if let Ok(mut st) = conn.prepare(
            "SELECT id,title,type,importance,labels,status,content FROM memories WHERE space_id=? ORDER BY importance DESC,rowid DESC LIMIT ?") {
            if let Ok(rows) = st.query_map(rusqlite::params![sid, cap], |r| Ok(serde_json::json!({
                "id":r.get::<_,String>(0)?, "title":r.get::<_,String>(1)?, "type":r.get::<_,String>(2)?,
                "importance":r.get::<_,f64>(3)?, "labels":r.get::<_,String>(4)?,
                "status":r.get::<_,String>(5)?, "content":r.get::<_,String>(6)?,
                "space_id": sid.clone(), "sharing": mark.clone()
            }))) {
                out.extend(rows.filter_map(row_ok));
            }
        }
    }
    remote_audit(&p.user, "remote.memories", space, "allowed");
    Json(serde_json::Value::Array(out)).into_response()
}

pub(crate) async fn remote_memory(headers: axum::http::HeaderMap,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String,String>>)
    -> axum::response::Response {
    use axum::response::IntoResponse;
    let space = q.get("space").map(String::as_str).unwrap_or("");
    let id = q.get("id").map(String::as_str).unwrap_or("");
    if space.is_empty() || id.is_empty() {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error":"space and id are required"}))).into_response();
    }
    let p = match remote_gate(&headers, Some(space), "remote.memory") { Ok(p) => p, Err(r) => return r };
    let conn = mem_db();
    let row = conn.query_row(
        "SELECT id,title,content,type,importance,labels,status,created_at,source_ref FROM memories WHERE id=? AND space_id=?",
        rusqlite::params![id, space], |r| Ok(serde_json::json!({
            "id":r.get::<_,String>(0)?, "title":r.get::<_,String>(1)?, "content":r.get::<_,String>(2)?,
            "type":r.get::<_,String>(3)?, "importance":r.get::<_,f64>(4)?, "labels":r.get::<_,String>(5)?,
            "status":r.get::<_,String>(6)?, "created_at":r.get::<_,String>(7)?,
            "source_ref":r.get::<_,String>(8)?
        }))).ok();
    remote_audit(&p.user, "remote.memory", id, if row.is_some() { "allowed" } else { "not_found" });
    match row {
        Some(v) => Json(v).into_response(),
        None => (axum::http::StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error":"memory not found"}))).into_response(),
    }
}

// 移动端离线草稿落库——remote-api 唯一写端点。
// 幂等键 event_id 由客户端生成（重放安全）；viewer 只读拒写；
// 同 event_id 同内容=重放返回原 memory_id，异内容=409 冲突（不静默覆盖）。
pub(crate) async fn remote_drafts(headers: axum::http::HeaderMap,
    axum::extract::Json(body): axum::extract::Json<serde_json::Value>)
    -> axum::response::Response {
    use axum::response::IntoResponse;
    let space = body["space"].as_str().unwrap_or("").trim().to_string();
    let event_id = body["event_id"].as_str().unwrap_or("").trim().to_string();
    let title = body["title"].as_str().unwrap_or("").trim().to_string();
    let content = body["content"].as_str().unwrap_or("").trim().to_string();
    let dtype = body["type"].as_str().unwrap_or("fact").trim().to_string();
    let labels = body["labels"].as_str().unwrap_or("").trim().to_string();
    if space.is_empty() || event_id.chars().count() < 8 || content.chars().count() < 8 {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error":"space/event_id/content 必填（event_id 与正文≥8字符）"}))).into_response();
    }
    let p = match remote_gate(&headers, Some(&space), "remote.drafts") { Ok(p) => p, Err(r) => return r };
    if p.role == "viewer" {
        remote_audit(&p.user, "remote.drafts", &space, "denied_role");
        return (axum::http::StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error":"viewer 角色只读，不可提交草稿"}))).into_response();
    }
    // 空间存在性校验（对齐 api_sync 口径：mem_db 为 spaces 权威库）——
    // 无此校验时 owner 通配/身份白名单笔误可把草稿写进不存在的幽灵空间（写检查
    // remote_allow_space 只看授权列表，不查空间实存）。未知空间 4xx 拒收不落库。
    let space_ok: i64 = mem_db().query_row(
        "SELECT COUNT(*) FROM spaces WHERE id=?", [&space], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    if space_ok == 0 {
        remote_audit(&p.user, "remote.drafts", &space, "denied_unknown_space");
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error":"未知空间，不可提交草稿"}))).into_response();
    }
    // observed 空间拒写（owner 除外）；shared 仍须在授权列表（默认 strict 防误写）
    if let Err(e) = write_allowed(&mem_db(), &p, &space) {
        remote_audit(&p.user, "remote.drafts", &space, "denied_write");
        return (axum::http::StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error": e}))).into_response();
    }
    let mut mconn = mem_db();
    mconn.execute_batch(
        "CREATE TABLE IF NOT EXISTS remote_draft_events(
           event_id TEXT PRIMARY KEY, user TEXT, space TEXT,
           memory_id TEXT, content TEXT, created_at TEXT);").unwrap();
    // 幂等判定（锁内先查后写，SQLite 串行写入天然防双发竞态）
    let existing: Option<(String, String)> = mconn.query_row(
        "SELECT memory_id,content FROM remote_draft_events WHERE event_id=?",
        [&event_id], |r| Ok((r.get(0)?, r.get(1)?))).inspect_err(qr_noise).ok();
    if let Some((mid, prev)) = existing {
        if prev == content {
            remote_audit(&p.user, "remote.drafts", &space, "idempotent_replay");
            return Json(serde_json::json!({"ok": true, "memory_id": mid, "replayed": true})).into_response();
        }
        remote_audit(&p.user, "remote.drafts", &space, "conflict");
        return (axum::http::StatusCode::CONFLICT,
            Json(serde_json::json!({"error":"同 event_id 内容不同，疑为草稿版本冲突",
                "memory_id": mid}))).into_response();
    }
    let mid = format!("mem_{}", &uuid_v4().replace('-', "")[..20]);
    let now = now_utc();
    let tx = mconn.transaction().unwrap();
    tx.execute(
        "INSERT INTO memories(id,title,content,type,importance,labels,source_ref,created_at,
            status,owner,claim_status,space_id)
         VALUES(?,?,?,?,?,?,?,?, 'active', ?, 'unverified', ?)",
        rusqlite::params![mid, title, content, dtype,
            body["importance"].as_f64().unwrap_or(0.5), labels,
            format!("remote-draft:{event_id}"), now, p.user, space]).unwrap();
    tx.execute(
        "INSERT INTO remote_draft_events VALUES(?,?,?,?,?,?)",
        rusqlite::params![event_id, p.user, space, mid, content, now]).unwrap();
    tx.commit().unwrap();
    // kernel 检索面即时可见：现算向量入 kernel.db（origin='remote'，refresh 对账不删非 python 行）
    {
        // 必须走 shared_embedder：llama 后端全局只许 init 一次，内联 load 二次
        // init 会 panic 丢请求
        // 坏 gguf 装载失败 → 检索面降级 NULL 向量（agent.rs 无模型
        // 同口径：refresh 补嵌）+ warn 留痕——真相源事务已提交不回滚，请求照常 ok，
        // 不因检索面镜像失败谎报 draft 失败（客户端重试只会撞 event 幂等）
        let vec_blob: Option<Vec<u8>> = {
            let mut g = shared_embedder().lock().unwrap();
            if g.is_none() { *g = Embedder::load().ok(); }
            g.as_mut().map(|e| vec_to_blob(&e.embed(&[content.clone()]).remove(0)))
        };
        if vec_blob.is_none() {
            log_event("warn", "remote",
                &format!("草稿 {mid} 检索面嵌入降级 NULL 向量（嵌入器装载失败）"));
        }
        let kconn = Connection::open(kernel_db()).unwrap();
        let _ = kconn.execute(
            "INSERT OR REPLACE INTO memories(id,title,content,type,importance,labels,status,vector,origin,space_id,source_ref)
             VALUES(?,?,?,?,?,?, 'active', ?, 'remote', ?, ?)",
            rusqlite::params![mid, title, content, dtype,
                body["importance"].as_f64().unwrap_or(0.5), labels, vec_blob, space,
                format!("remote-draft:{event_id}")]);
    }
    remote_audit(&p.user, "remote.drafts", &space, "created");
    Json(serde_json::json!({"ok": true, "memory_id": mid, "replayed": false})).into_response()
}

pub(crate) async fn remote_graph(headers: axum::http::HeaderMap,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String,String>>)
    -> axum::response::Response {
    use axum::response::IntoResponse;
    let space = q.get("space").cloned().unwrap_or_default();
    if space.is_empty() {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error":"space is required"}))).into_response();
    }
    let p = match remote_gate(&headers, Some(&space), "remote.graph") { Ok(p) => p, Err(r) => return r };
    let result = graph_api(axum::extract::Query(q)).await;
    remote_audit(&p.user, "remote.graph", &space, "allowed");
    result.into_response()
}

pub(crate) async fn remote_search(headers: axum::http::HeaderMap, Json(body): Json<serde_json::Value>)
    -> axum::response::Response {
    use axum::response::IntoResponse;
    let space = body["space"].as_str().unwrap_or("");
    let query = body["query"].as_str().unwrap_or("").trim();
    if space.is_empty() || query.is_empty() || query.chars().count() > 500 {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error":"valid space and query are required"}))).into_response();
    }
    let p = match remote_gate(&headers, Some(space), "remote.search") { Ok(p) => p, Err(r) => return r };
    if !Path::new(&gguf_path()).exists() {
        return (axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"error":"search model unavailable"}))).into_response();
    }
    let top = body["top_n"].as_u64().unwrap_or(5).clamp(1, 20) as usize;
    let qv = embed_query_shared(query);
    let conn = Connection::open(kernel_db()).unwrap();
    let mut scored: Vec<(f32, serde_json::Value)> = vec![];
    // merged 检索并入 shared/observed 空间并集（结果按分排序，带来源标记）
    let spaces = effective_read_spaces(&mem_db(), &p, space).unwrap_or_default();
    for (sid, sh) in &spaces {
        let mark = if sid == space { String::new() } else { sh.clone() };
        if let Ok(mut st) = conn.prepare(
            "SELECT id,title,content,type,importance,labels,status,vector FROM memories WHERE space_id=? AND status='active'") {
            if let Ok(rows) = st.query_map([sid], |r| Ok((
                r.get::<_,String>(0)?, r.get::<_,String>(1)?, r.get::<_,String>(2)?,
                r.get::<_,String>(3)?, r.get::<_,f64>(4)?, r.get::<_,String>(5)?,
                r.get::<_,String>(6)?, r.get::<_,Option<Vec<u8>>>(7)?))) {
                for (id, title, content, kind, importance, labels, status, vector) in rows.filter_map(row_ok) {
                    let lexical = if title.to_lowercase().contains(&query.to_lowercase()) ||
                        content.to_lowercase().contains(&query.to_lowercase()) { 0.2 } else { 0.0 };
                    let semantic = vector.as_ref().map(|v| cosine(&qv, &blob_to_vec(v))).unwrap_or(0.0);
                    scored.push((semantic + lexical, serde_json::json!({
                        "id":id,"title":title,"content":content,"type":kind,"importance":importance,
                        "labels":labels,"status":status,"score":semantic + lexical,
                        "space_id":sid.clone(),"sharing":mark.clone()
                    })));
                }
            }
        }
    }
    scored.sort_by(|a,b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let result: Vec<serde_json::Value> = scored.into_iter().take(top).map(|(_,v)| v).collect();
    remote_audit(&p.user, "remote.search", space, "allowed");
    Json(serde_json::Value::Array(result)).into_response()
}

pub(crate) async fn remote_sync_status(headers: axum::http::HeaderMap,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String,String>>)
    -> axum::response::Response {
    use axum::response::IntoResponse;
    let space = q.get("space").map(String::as_str).unwrap_or("");
    if space.is_empty() {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error":"space is required"}))).into_response();
    }
    let p = match remote_gate(&headers, Some(space), "remote.sync_status") { Ok(p) => p, Err(r) => return r };
    let conn = Connection::open(kernel_db()).unwrap();
    let received: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sync_inbox WHERE space_id=?", [space], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    let pending: i64 = conn.query_row(
        "SELECT COUNT(*) FROM outbox WHERE space_id=? AND pushed_at IS NULL", [space], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    let last_received: String = conn.query_row(
        "SELECT COALESCE(MAX(received_at),'') FROM sync_inbox WHERE space_id=?", [space], |r| r.get(0)).unwrap_or_default();
    remote_audit(&p.user, "remote.sync_status", space, "allowed");
    Json(serde_json::json!({"space":space,"received_events":received,
        "pending_outbox":pending,"last_received_at":last_received})).into_response()
}

pub(crate) async fn remote_ui_index(uri: axum::extract::OriginalUri) -> axum::response::Response {
    use axum::response::IntoResponse;
    let target = match uri.query() {
        Some(q) if !q.is_empty() => format!("/ui/?{q}"),
        _ => "/ui/".to_string(),
    };
    axum::response::Redirect::temporary(&target).into_response()
}
pub(crate) async fn remote_ui_file(axum::extract::Path(file): axum::extract::Path<String>) -> axum::response::Response {
    use axum::response::IntoResponse;
    if file.contains("..") { return (axum::http::StatusCode::BAD_REQUEST, "bad path").into_response(); }
    if file == "sw.js" {
        let kill_sw = "self.addEventListener('install',()=>self.skipWaiting());self.addEventListener('activate',e=>e.waitUntil(caches.keys().then(ks=>Promise.all(ks.filter(k=>k.startsWith('shutong-remote-')).map(k=>caches.delete(k)))).then(()=>self.registration.unregister()).then(()=>self.clients.claim())));";
        return ([
            (axum::http::header::CONTENT_TYPE, "application/javascript; charset=utf-8"),
            (axum::http::header::CACHE_CONTROL, "no-cache"),
        ], kill_sw).into_response();
    }
    match read_ui_file(&file) {
        Some((b, mime)) => ([(axum::http::header::CONTENT_TYPE, mime)], b).into_response(),
        None => (axum::http::StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

pub(crate) async fn remote_not_found() -> axum::response::Response {
    use axum::response::IntoResponse;
    (axum::http::StatusCode::NOT_FOUND,
        Json(serde_json::json!({"error":"remote endpoint not allowed"}))).into_response()
}

// 页面启动即调用的 GET 端点全量兜底（列表型→[]，其余→{}），未移植功能优雅降级

// ── ui 静态服务 ──
// ═══ ：新前端壳静态服务（/ui；磁盘多候选：$ST_HOME/ui → cwd ui/dist）═══
mod bundled_ui { include!(concat!(env!("OUT_DIR"), "/ui_assets.rs")); }
pub(crate) fn read_ui_file(rel: &str) -> Option<(Vec<u8>, &'static str)> {
    let mime = match rel.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js") => "application/javascript; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("json") => "application/json",
        Some("webmanifest") => "application/manifest+json",
        _ => "application/octet-stream",
    };
    bundled_ui::UI_ASSETS.iter().find(|(name, _)| *name == rel)
        .map(|(_, bytes)| (bytes.to_vec(), mime))
}
pub(crate) async fn ui_index() -> axum::response::Response {
    use axum::response::IntoResponse;
    // index.html 必须 no-cache：资产文件名带 hash 可长缓存，但壳页缓存会让
    // WebView（Android 壳/远程浏览器）在发版后继续用旧 UI（0.3.1 实测注意事项）
    match read_ui_file("index.html") {
        Some((b, mime)) => ([
            (axum::http::header::CONTENT_TYPE, mime),
            (axum::http::header::CACHE_CONTROL, "no-cache"),
        ], b).into_response(),
        None => (axum::http::StatusCode::NOT_FOUND,
                 axum::Json(serde_json::json!({"error": "ui 未构建（desktop/ui: npm run build）"}))).into_response(),
    }
}
pub(crate) async fn ui_asset(axum::extract::Path(file): axum::extract::Path<String>) -> axum::response::Response {
    use axum::response::IntoResponse;
    if file.contains("..") {
        return (axum::http::StatusCode::BAD_REQUEST, "bad path").into_response();
    }
    match read_ui_file(&format!("assets/{file}")) {
        Some((b, mime)) => ([(axum::http::header::CONTENT_TYPE, mime)], b).into_response(),
        None => (axum::http::StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

/// （鉴权/远程域评审修复）回归组：限流前置于空间校验（denied_space 不再是
/// 无成本刷审计通道）+ remote_drafts 空间存在性校验（对齐 api_sync 口径）。
#[cfg(test)]
mod fix5_g14_version_tests {
    /// G-14：版本单源锚——server_version 即 env!(CARGO_PKG_VERSION)
    ///（api_remote.rs remote_whoami/capabilities），Cargo.toml version bump 一处即生效。
    /// 红=0.1.0 从未跟版（恒落后真实水位）；绿=与发版水位一致。
    /// 注：st-cli/st-mcp 为同 crate [[bin]]，无独立版本源；发版 F 票清单须加
    /// 「Cargo.toml bump」项（报告备注）。
    #[test]
    fn g14_cargo_version_tracks_release() {
        let pkg_ver = env!("CARGO_PKG_VERSION");
        assert_ne!(pkg_ver, "0.1.0", "Cargo.toml version 不得停留在占位版本");
        let tauri_cfg: serde_json::Value =
            serde_json::from_str(include_str!("../../../desktop/src-tauri/tauri.conf.json"))
                .expect("tauri.conf.json 须为合法 JSON");
        let tauri_ver = tauri_cfg["version"]
            .as_str()
            .expect("tauri.conf.json 须包含字符串 version");
        assert_eq!(
            pkg_ver, tauri_ver,
            "Cargo.toml version 须与 tauri.conf.json 发版水位一致（G-14 双版本源收口）"
        );
    }
}

#[cfg(test)]
mod remote_gate_order_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 长持锁 + 内联钉定（e1b 纪律）：测试全程占 ST_HOME_TEST_LOCK，防并行邻居
    /// 重钉 ST_HOME 撕裂本测试的数据根（注意不得再调内部加锁的 pin 助手——非重入死锁）
    fn pin_home_locked(tag: &str) -> String {
        let dir = std::env::temp_dir().join(format!("st_t7r_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        dir.to_string_lossy().to_string()
    }

    /// remote_gate 限流前置于空间校验——旧序下同一身份对越权空间可无限
    /// 403（每笔 denied_space 都落审计且不耗速率预算）；新序下越权探测与正常
    /// 流量同池计量，超限先 429。默认限 60/min：额度内 403，第 61 笔起 429。
    #[test]
    fn remote_gate_rate_limits_before_space_denial() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _dir = pin_home_locked("gate");
        std::fs::write(crate::conn::data_file("remote_access.json"),
            serde_json::json!({"enabled": true, "key": "MASTERKEY000000000000000000000",
                "users": {"rlprobe": {"enabled": true, "role": "editor",
                    "spaces": ["default"], "key": "RLPROBEKEY000000000000000000000"}}}).to_string()).unwrap();
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", "RLPROBEKEY000000000000000000000".parse().unwrap());
        let mut saw_denied_space = false;
        let mut saw_rate_limited = false;
        // 限流窗口跨分钟界会清账重来——多打若干轮保证必然经历 403 与 429 两种态
        for _ in 0..130 {
            let resp = remote_gate(&h, Some("ghost_sp"), "remote.memories").unwrap_err();
            if resp.status() == 403 { saw_denied_space = true; }
            if resp.status() == 429 { saw_rate_limited = true; }
            if saw_denied_space && saw_rate_limited { break; }
        }
        assert!(saw_denied_space, "额度内：越权空间 denied_space 403 照旧");
        assert!(saw_rate_limited, "超限后必须 429——旧序会永远 403（审计可无限刷）");
        // 钉定目录不回收（env 一致性约束：ST_HOME 仍指向它，后续未钉定测试要能解析）
    }

    /// remote_drafts 拒未知空间——editor 授权列表含 ghost 空间（笔误形态）也
    /// 不可落库：mem_db spaces 权威库无此行 → 400，写路径（含嵌入/落库）不触达。
    #[tokio::test]
    async fn remote_drafts_reject_unknown_space() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _dir = pin_home_locked("drafts");
        std::fs::write(crate::conn::data_file("remote_access.json"),
            serde_json::json!({"enabled": true, "key": "MASTERKEY000000000000000000000",
                "users": {"ed": {"enabled": true, "role": "editor",
                    "spaces": ["ghost_sp"], "key": "EDKEY0000000000000000000000000"}}}).to_string()).unwrap();
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", "EDKEY0000000000000000000000000".parse().unwrap());
        let body = serde_json::json!({"space": "ghost_sp",
            "event_id": "evt-unknown-space-1", "title": "t", "content": "内容长度必须大于八个字符",
            "type": "fact", "labels": ""});
        let resp = remote_drafts(h, axum::extract::Json(body)).await;
        assert_eq!(resp.status(), 400, "未知空间必须拒收（对齐 api_sync R10-03）");
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(v["error"].as_str().unwrap_or("").contains("未知空间"), "错误信息明示原因: {v}");
        // 审计留痕（denied_unknown_space）；全新钉定目录下 memories 表不存在，
        // 落库路径未被触达本身即证明（存在性校验先于一切写入）
        let conn = mem_db();
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM audit_log WHERE action='remote.drafts' AND details LIKE '%denied_unknown_space%'",
            [], |r| r.get(0)).unwrap_or(0);
        assert!(n >= 1, "未知空间拒收须留审计行");
        // 钉定目录不回收（env 一致性约束：ST_HOME 仍指向它，后续未钉定测试要能解析）
    }

    /// G-12：remote-api/v1/spaces 身份判定 id/name 归一（红=恒 []）。
    /// 身份授权列表（remote_access.json users.*.spaces）存空间**名**（运营配置口径），
    /// 旧实现拿 spaces 表 **id** 判 remote_allow_space——UI 建空间 id=sp_xxx 与名不同，
    /// 授权空间被整行滤除（多滤不泄漏）。归一后 id 或 name 任一命中即可见；
    /// 未授权空间照旧不可见（只放宽到授权面，不越界）。
    #[tokio::test]
    async fn g12_remote_spaces_matches_authorized_by_name() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _dir = pin_home_locked("g12sp");
        // 身份 alice 授权列表存空间名「甲空间」；spaces 表 id=sp_ab12cd34（UI 建空间形态）
        std::fs::write(crate::conn::data_file("remote_access.json"),
            serde_json::json!({"enabled": true, "key": "MASTERKEY000000000000000000000",
                "users": {"alice": {"enabled": true, "role": "editor",
                    "spaces": ["甲空间"], "key": "ALICEKEY0000000000000000000000"}}}).to_string()).unwrap();
        let conn = mem_db();
        // mem_db 不自动建 spaces（conn.rs DDL 同构显式建）——sharing 列由 spaces_ensure_sharing 补
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS spaces(id TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE,
               created_at TEXT NOT NULL);").unwrap();
        spaces_ensure_sharing(&conn);
        conn.execute(
            "INSERT OR IGNORE INTO spaces(id,name,created_at,sharing) VALUES('sp_ab12cd34','甲空间','2026-10-26T00:00:00+00:00','strict')",
            []).unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO spaces(id,name,created_at,sharing) VALUES('sp_ffff0000','他空间','2026-10-26T00:00:00+00:00','strict')",
            []).unwrap();
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", "ALICEKEY0000000000000000000000".parse().unwrap());
        let resp = remote_spaces(h).await;
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        let ids: Vec<&str> = v.as_array().map(|a| a.iter()
            .filter_map(|s| s["id"].as_str()).collect()).unwrap_or_default();
        assert!(ids.contains(&"sp_ab12cd34"),
            "授权空间（按名配置）须可见（红=旧 id 判定恒滤除）: {v}");
        assert!(!ids.contains(&"sp_ffff0000"), "未授权空间照旧不可见（不越界）: {v}");
        // 钉定目录不回收（env 一致性约束）
    }
}

