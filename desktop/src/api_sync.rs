//! 结构拆分（大文件治理）：自 lib.rs serve 体内按域迁出——纯结构搬移零行为
//! 变化。
use crate::*;
use axum::Json;
use crate::Connection;
// ═══ ：sync/push（幂等 inbox+冲突）+ sync/pull（游标分页）═══
// 尾项 + 通道定型：push/pull/blob 一律 Bearer 令牌（tokens.json，逐请求读盘——撤销即时生效）；
// 事件必须显式携带 space_id，且落在令牌授权空间内；viewer 只读不可推送。

/// 「本地行是现行行」的 SQL 判定：状态活跃且 is_latest 为 1（缺按 1 算，与读侧 COALESCE(is_latest,1) 同口径）。
/// 只拼常量片段，不进任何调用方给的文本。
const CURRENT_SQL: &str = "memories.status='active' AND COALESCE(CAST(memories.is_latest AS TEXT),'1')='1'";

/// 增强项：发件箱里记忆对象的 update 事件，发送时规整成 upsert。对端 apply 只认
/// upsert 与 delete，其余落兜底分支——不写库却回 accepted，推送方据此标已推送，改动静默丢失。
/// 存量 `fs_write_memory_in` 发的就是 update（发件箱里积着 83 条），泵线程发送前统一过这一道。
pub(crate) fn sync_outbox_op<'a>(object_type: &str, op: &'a str) -> &'a str {
    if object_type == "memory" && op == "update" { "upsert" } else { op }
}

pub(crate) async fn sync_push_api(headers: axum::http::HeaderMap,
                       Json(body): Json<serde_json::Value>) -> axum::response::Response {
    use axum::response::IntoResponse;
    let auth = match sync_bearer_auth(&headers) {
        Ok(a) => a,
        Err(e) => return (axum::http::StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"error": e}))).into_response(),
    };
    if auth["role"].as_str() == Some("viewer") {
        return (axum::http::StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error": "只读令牌不可推送"}))).into_response();
    }
    let conn = Connection::open(&kernel_db()).unwrap();
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS sync_inbox(
           event_id TEXT PRIMARY KEY, space_id TEXT, object_type TEXT, object_id TEXT,
           op TEXT, revision INTEGER, payload TEXT, server_seq INTEGER, received_at TEXT);
         CREATE TABLE IF NOT EXISTS sync_meta(key TEXT PRIMARY KEY, value TEXT);
         CREATE UNIQUE INDEX IF NOT EXISTS idx_sync_inbox_seq ON sync_inbox(server_seq);
         ALTER TABLE memories ADD COLUMN rev INTEGER NOT NULL DEFAULT 0;")
        .inspect_err(|e| log_event("warn", "sync",
            &format!("sync_inbox 兜底索引/补列失败（存量重号？纵深防御缺席）: {e}"))).ok();
    let mut results = vec![];
    for ev in body["events"].as_array().map(|a| a.clone()).unwrap_or_default() {
        let event_id = ev["event_id"].as_str().unwrap_or_default().to_string();
        if event_id.is_empty() { results.push(serde_json::json!({"error": "缺 event_id"})); continue; }
        let dup: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sync_inbox WHERE event_id=?", [&event_id], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
        if dup > 0 {
            results.push(serde_json::json!({"event_id": event_id, "status": "accepted", "dup": true}));
            continue;
        }
        // 远程多空间显式语义：space_id 必填，不静默回落 default
        let Some(space) = ev["space_id"].as_str().map(str::to_string) else {
            results.push(serde_json::json!({"event_id": event_id, "status": "rejected",
                "reason": "缺 space_id（多空间必须显式指定）"}));
            continue;
        };
        let obj_type = ev["object_type"].as_str().unwrap_or("memory").to_string();
        let obj_id = ev["object_id"].as_str().unwrap_or_default().to_string();
        let op = ev["op"].as_str().unwrap_or("upsert").to_string();
        let base_rev = ev["base_revision"].as_i64().unwrap_or(0);
        let rev = ev["revision"].as_i64().unwrap_or(1);
        let payload = ev["payload"].to_string();
        let pj = ev["payload"].clone();
        let cur: Option<i64> = conn.query_row(
            "SELECT rev FROM memories WHERE id=?", [&obj_id], |r| r.get(0)).inspect_err(qr_noise).ok();
        // 跨空间/未知空间事件直接拒绝（memory.db 为 spaces 权威库）
        let space_ok: i64 = mem_db().query_row(
            "SELECT COUNT(*) FROM spaces WHERE id=?", [&space], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
        if space_ok == 0 {
            results.push(serde_json::json!({"event_id": event_id, "status": "rejected",
                "reason": "跨空间或未知空间事件"}));
            continue;
        }
        // 空间级令牌权限：事件空间必须在令牌授权范围内
        if !token_space_allowed(&auth, &space) {
            results.push(serde_json::json!({"event_id": event_id, "status": "rejected",
                "reason": format!("令牌无空间 {space} 权限")}));
            continue;
        }
        // 对象现居空间校验——原逻辑只看事件声明空间，space A 令牌可
        // 覆写/删除/搬移 space B 的既有对象（kg_relation 分支早有端点同空间先例）。
        // 对象存在时其当前空间也必须在令牌授权内，upsert/delete 一并拦截
        if obj_type == "memory" {
            let cur_space: Option<String> = conn.query_row(
                "SELECT COALESCE(space_id,'default') FROM memories WHERE id=?", [&obj_id], |r| r.get(0))
                .inspect_err(qr_noise).ok();
            if cur_space.as_deref().map(|cs| !token_space_allowed(&auth, cs)).unwrap_or(false) {
                results.push(serde_json::json!({"event_id": event_id, "status": "rejected",
                    "reason": "space_mismatch"}));
                continue;
            }
        }
        // 尾项：协议版本协商（仅接受 <=1；更高版本要求升级）
        if ev["protocol_version"].as_i64().unwrap_or(1) > 1 {
            results.push(serde_json::json!({"event_id": event_id, "status": "rejected",
                "reason": "协议版本过高，请升级服务端"}));
            continue;
        }
        if !["memory", "kg_relation", "skill"].contains(&obj_type.as_str()) {
            results.push(serde_json::json!({"event_id": event_id, "status": "rejected",
                "reason": format!("未知对象类型 {obj_type}")}));
            continue;
        }
        // kg_relation 校验前移到 inbox 插入之前——原先先占 server_seq 再
        // rejected，客户端重推命中 dup 返回 accepted 假确认（关系从未落库）。校验口径
        // 不变：ontology 词表 + 两端点存在且同事件空间
        if obj_type == "kg_relation" && op == "upsert" {
            let (a, b, ty) = (pj["a"].as_str().unwrap_or_default().to_string(),
                              pj["b"].as_str().unwrap_or_default().to_string(),
                              pj["type"].as_str().unwrap_or_default().to_string());
            let onto = load_ontology();
            let type_ok = onto["relations"].as_object()
                .map(|r| r.contains_key(&ty)).unwrap_or(false);
            if !type_ok {
                results.push(serde_json::json!({"event_id": event_id, "status": "rejected",
                    "reason": format!("关系类型 {ty} 不在词表")}));
                continue;
            }
            let spa: Option<String> = conn.query_row(
                "SELECT space_id FROM kg_entities WHERE name=?", [&a], |r| r.get(0)).inspect_err(qr_noise).ok();
            let spb: Option<String> = conn.query_row(
                "SELECT space_id FROM kg_entities WHERE name=?", [&b], |r| r.get(0)).inspect_err(qr_noise).ok();
            if spa.is_none() || spb.is_none() || spa != spb || spa.as_deref() != Some(space.as_str()) {
                results.push(serde_json::json!({"event_id": event_id, "status": "rejected",
                    "reason": "关系端点不存在或跨空间"}));
                continue;
            }
        }
        // delete 纳入 base_rev<cur 冲突判定——原只盖 upsert，
        // 旧基线删除事件可静默抹掉更新的版本
        // 增强项：对端版本号原样取事件版本，不再加一。原先落库记「事件版本 + 1」，而冲突判定是
        // 「事件基线版本 < 本地版本」——同一条记忆对端应用过一次之后，后续事件的基线版本恒小于本地版本，
        // 永远被判冲突、不落库。
        // 不设兼容旧行的口子：曾想用「本地版本等于事件版本就照常应用」解卡旧口径留下的
        // 加一行，但它分不清「旧加一行」和「两端在同一基线上各改一次」——后者第二条到达时本地版本也恰好
        // 等于事件版本，放行等于静默覆盖先到的那条。查收件箱只能挡住「两端都推给同一接收方」，挡不住
        // 「接收方自己改过」（本地改动只写发件箱）。
        let status = match (op.as_str(), cur) {
            ("upsert", Some(cur_rev)) | ("delete", Some(cur_rev))
                if obj_type == "memory" && base_rev < cur_rev => {
        // 冲突 flag 写 memory.db（flags 表所在地）
                let mconn = mem_db();
                let _ = mconn.execute(
                    "INSERT OR IGNORE INTO flags(id,kind,mem_ids,reason,status,created_at,expires_at)
                     VALUES('f_sync_'||substr(?1,1,18),'sync_conflict',?2,'同步并发修改（rev 不一致）','open',datetime('now'),'')",
                    rusqlite::params![event_id, serde_json::json!([obj_id]).to_string()]);
                "conflict"
            }
            _ => "accepted",
        };
        // 写入 rev 取 MAX(cur, event_rev)——事件携带旧 rev 时（迟到重推）不得把现值回退。
        // 增强项：去掉原先的 +1（见上）。
        let new_rev = cur.map_or(rev, |c| c.max(rev));
        if status == "accepted" {
            // 应用段两阶段——先 memory.db（幂等 REPLACE/DELETE，失败即
            // error 且不留 inbox 行，客户端重推不被 dup 假确认）；后 kernel 单事务把
            // 镜像/图谱应用与 inbox 取号落库捆绑（任一失败 Drop=整体回滚，不再产生
            // 「半完成已占号」被 dup 判定永久化的状态）。mem_db 先行的失败窗口由
            // 幂等重放覆盖（重推重建同内容行），kernel 镜像缺失由 refresh_kernel 兜底
            let mconn = mem_db();
            let phase1 = match (op.as_str(), obj_type.as_str()) {
                ("upsert", "memory") => {
                    // 增强项：整行替换改成只更新同步携带的列。INSERT OR REPLACE 是「先删后插」，
                    // 会把出处、创建时间、印证状态这些 payload 不带的列重置成默认值。
                    // 复活就复活彻底：被取代的行状态置回 active 时，取代关系三个列一并
                    // 重置，否则会留下「active、is_latest=0、supersedes 指向保留者」这种原先不存在的组合。
                    // 只重置被取代的行：现行行可以带着「新版指向旧版」的指针（时间轴视图靠它），
                    // 不能每次同步更新都抹掉（补审中-2）。is_latest 在运行库是文本亲和性，按文本比。
                    // 归属（owner）只在新建行时写：payload 不带它，更新时保留对端原值。
                    // 出处：payload 带了就带过去；没带（空串）就保留对端原值。
                    // 事件里没带的 labels / importance 不动（附带）：老格式事件（新建记忆、
                    // 恢复归档）不带它们，原先会把对端的标签清成空串、重要性冲成 0.5。
                    let has_labels = pj.get("labels").map(|v| !v.is_null()).unwrap_or(false);
                    let has_imp = pj.get("importance").and_then(|v| v.as_f64()).is_some();
                    let sql = format!(
                        "INSERT INTO memories(id,title,content,type,importance,labels,source_ref,source_grounding,
                            created_at,status,is_latest,supersedes,relation,owner,space_id)
                         VALUES(?,?,?,?,?,?,'sync',?,datetime('now'),'active',1,'','','shared',?)
                         ON CONFLICT(id) DO UPDATE SET
                           title=excluded.title, content=excluded.content, type=excluded.type, {}{}
                           source_grounding=CASE WHEN excluded.source_grounding<>'' THEN excluded.source_grounding
                                                 ELSE memories.source_grounding END,
                           status=excluded.status,
                           is_latest=CASE WHEN {} THEN memories.is_latest ELSE 1 END,
                           supersedes=CASE WHEN {} THEN memories.supersedes ELSE '' END,
                           relation=CASE WHEN {} THEN memories.relation ELSE '' END,
                           space_id=excluded.space_id",
                        if has_labels { "labels=excluded.labels, " } else { "" },
                        if has_imp { "importance=excluded.importance, " } else { "" },
                        // 本地行是不是现行行（缺 is_latest 按 1 算，与读侧 COALESCE(is_latest,1) 同口径）
                        CURRENT_SQL, CURRENT_SQL, CURRENT_SQL);
                    mconn.execute(&sql, rusqlite::params![obj_id,
                        pj["title"].as_str().unwrap_or_default(),
                        pj["content"].as_str().unwrap_or_default(),
                        pj["type"].as_str().unwrap_or("fact"),
                        pj["importance"].as_f64().unwrap_or(0.5),
                        pj["labels"].as_str().unwrap_or(""),
                        pj["source_grounding"].as_str().unwrap_or(""), space]).map(|_| ())
                }
                ("delete", "memory") => mconn.execute(
                    "DELETE FROM memories WHERE id=?", [&obj_id]).map(|_| ()),
                ("upsert", "skill") => mconn.execute(
                    "INSERT OR REPLACE INTO skills(id,name,body,enabled,created_at) VALUES(?,?,?,?,COALESCE((SELECT created_at FROM skills WHERE id=?1),datetime('now')))",
                    rusqlite::params![obj_id,
                        pj["name"].as_str().unwrap_or_default(),
                        pj["body"].as_str().unwrap_or(""),
                        pj["enabled"].as_i64().unwrap_or(1)]).map(|_| ()),
                ("delete", "skill") => mconn.execute(
                    "DELETE FROM skills WHERE id=?", [&obj_id]).map(|_| ()),
                // kg_relation 数据面在 kernel 侧，无 mem_db 语句
                _ => Ok(()),
            };
            if let Err(e) = phase1 {
                log_event("warn", "db-write", &format!("sync push 详情库应用失败 {event_id}: {e}"));
                results.push(serde_json::json!({"event_id": event_id, "status": "error",
                    "reason": format!("详情库应用失败: {e}")}));
                continue;
            }
            // kernel 事务：应用语句 + inbox 取号落库同生共死
            let tx = match conn.unchecked_transaction() {
                Ok(t) => t,
                Err(e) => {
                    log_event("warn", "sync", &format!("sync push 事务开启失败 {event_id}: {e}"));
                    results.push(serde_json::json!({"event_id": event_id, "status": "error",
                        "reason": format!("事务开启失败: {e}")}));
                    continue;
                }
            };
            // 取号与写入合并为单语句原子操作——原 MAX+1 读号与 INSERT 分离，
            // 并发 push 读到同一 MAX 时同号互踩；残余冲突由 server_seq 唯一索引显式报错
            let apply = if op == "upsert" {
                match obj_type.as_str() {
                    // 修复：镜像行必须携带事件空间（否则非 default 空间记忆落成 default）
                    // 审计 ：ON CONFLICT 只更新事件携带的业务列，vector/计量列不碰
                    "memory" => {
                        // 事件里没带的 labels / importance 不动（与真相源同口径，两库一致）
                        let has_labels = pj.get("labels").map(|v| !v.is_null()).unwrap_or(false);
                        let has_imp = pj.get("importance").and_then(|v| v.as_f64()).is_some();
                        let sql = format!(
                            "INSERT INTO memories(id,title,content,type,importance,labels,status,origin,space_id,rev)
                             VALUES(?,?,?,?,?,?, 'active','sync',?,?)
                             ON CONFLICT(id) DO UPDATE SET
                               title=excluded.title, content=excluded.content, type=excluded.type, {}{}
                               space_id=excluded.space_id, rev=excluded.rev, status='active'",
                            if has_labels { "labels=excluded.labels, " } else { "" },
                            if has_imp { "importance=excluded.importance, " } else { "" });
                        tx.execute(&sql, rusqlite::params![obj_id,
                            pj["title"].as_str().unwrap_or_default(),
                            pj["content"].as_str().unwrap_or_default(),
                            pj["type"].as_str().unwrap_or("fact"),
                            pj["importance"].as_f64().unwrap_or(0.5),
                            pj["labels"].as_str().unwrap_or(""),
                            space, new_rev])
                    }
                    // 对象扩展：kg_relation（校验已前移，此处仅落库；
                    // ON CONFLICT 只更 weight：REPLACE 会抹 confidence/desc 等真相列，对齐 kg_upsert_relation）
                    "kg_relation" => tx.execute(
                        "INSERT INTO kg_relations(a,b,type,source,weight) VALUES(?,?,?,?,?)
                         ON CONFLICT(a,b,type,source) DO UPDATE SET weight=excluded.weight",
                        rusqlite::params![pj["a"].as_str().unwrap_or_default(),
                            pj["b"].as_str().unwrap_or_default(),
                            pj["type"].as_str().unwrap_or_default(),
                            pj["source"].as_str().unwrap_or("sync"),
                            pj["weight"].as_f64().unwrap_or(1.0)]),
                    _ => Ok(0),
                }
            } else if op == "delete" {
                match obj_type.as_str() {
                    "memory" => tx.execute(
                        "DELETE FROM memories WHERE id=?", [&obj_id]),
                    // kg_relation 删除：payload 携带 a/b/type/source 定位
                    "kg_relation" => tx.execute(
                        "DELETE FROM kg_relations WHERE a=? AND b=? AND type=? AND source=?",
                        rusqlite::params![pj["a"].as_str().unwrap_or_default(),
                            pj["b"].as_str().unwrap_or_default(),
                            pj["type"].as_str().unwrap_or_default(),
                            pj["source"].as_str().unwrap_or("sync")]),
                    _ => Ok(0),
                }
            } else { Ok(0) };
            let staged = apply.and_then(|_| tx.execute(
                "INSERT INTO sync_inbox(event_id,space_id,object_type,object_id,op,revision,payload,server_seq,received_at)
                 VALUES(?,?,?,?,?,?,?,(SELECT COALESCE(MAX(server_seq),0)+1 FROM sync_inbox), datetime('now'))",
                rusqlite::params![event_id, space, obj_type, obj_id, op, rev, payload]));
            match staged.and_then(|_| tx.commit()) {
                Ok(_) => {}
                // 应用/落库/提交任一失败：tx Drop=回滚（镜像与 inbox 同生共死），error
                // 返回客户端可重推（inbox 无行，不命中 dup 假确认）
                Err(e) => {
                    log_event("warn", "sync", &format!("sync push 应用失败已回滚 {event_id}: {e}"));
                    results.push(serde_json::json!({"event_id": event_id, "status": "error",
                        "reason": format!("应用失败已回滚: {e}")}));
                    continue;
                }
            }
        } else {
            // conflict：不应用，仅 inbox 留痕（重推 dup→accepted 自然收敛，push_accepted_ids 口径）
            if let Err(e) = conn.execute(
                "INSERT INTO sync_inbox(event_id,space_id,object_type,object_id,op,revision,payload,server_seq,received_at)
                 VALUES(?,?,?,?,?,?,?,(SELECT COALESCE(MAX(server_seq),0)+1 FROM sync_inbox), datetime('now'))",
                rusqlite::params![event_id, space, obj_type, obj_id, op, rev, payload]) {
                results.push(serde_json::json!({"event_id": event_id, "status": "rejected",
                    "reason": format!("落库失败: {e}")}));
                log_event("warn", "sync", &format!("sync_inbox 落库失败 {event_id}: {e}"));
                continue;
            }
        }
        // 回读仅用于 results 上报（取号已由 INSERT 内子语句完成，此处无竞态）
        let seq: i64 = conn.query_row(
            "SELECT server_seq FROM sync_inbox WHERE event_id=?", [&event_id], |r| r.get(0))
            .inspect_err(qr_noise).unwrap_or(0);
        results.push(serde_json::json!({"event_id": event_id, "status": status, "server_seq": seq}));
    }
    Json(serde_json::json!({"protocol_version": 1, "results": results})).into_response()
}

pub(crate) async fn sync_pull_api(headers: axum::http::HeaderMap,
                       axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String,String>>) -> axum::response::Response {
    use axum::response::IntoResponse;
    let auth = match sync_bearer_auth(&headers) {
        Ok(a) => a,
        Err(e) => return (axum::http::StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"error": e}))).into_response(),
    };
    // 远程多空间显式语义：space 必填，缺省不回落 default
    let Some(space) = q.get("space").cloned() else {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "缺 space 参数（远程多空间必须显式指定，不默认回落 default）"}))).into_response();
    };
    if !token_space_allowed(&auth, &space) {
        return (axum::http::StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error": format!("令牌无空间 {space} 权限")}))).into_response();
    }
    let cursor: i64 = q.get("cursor").and_then(|v| v.parse().ok()).unwrap_or(0);
    let limit: i64 = q.get("limit").and_then(|v| v.parse().ok()).unwrap_or(100).min(500);
    let conn = Connection::open(&kernel_db()).unwrap();
    let mut st = match conn.prepare(
        "SELECT event_id, object_type, object_id, op, revision, payload, server_seq FROM sync_inbox
         WHERE space_id=? AND server_seq>? ORDER BY server_seq LIMIT ?") {
        Ok(s) => s, Err(_) => return Json(serde_json::json!({"events": [], "next_cursor": cursor})).into_response(),
    };
    let events: Vec<serde_json::Value> = st.query_map(rusqlite::params![space, cursor, limit], |r| {
        Ok(serde_json::json!({"event_id": r.get::<_,String>(0)?, "object_type": r.get::<_,String>(1)?,
            "object_id": r.get::<_,String>(2)?, "op": r.get::<_,String>(3)?,
            "revision": r.get::<_,i64>(4)?,
            "payload": r.get::<_,String>(5)?, "server_seq": r.get::<_,i64>(6)?}))
    }).unwrap().flatten().collect();
    let next = events.last().and_then(|e| e["server_seq"].as_i64()).unwrap_or(cursor);
    Json(serde_json::json!({"protocol_version": 1, "space": space, "events": events, "next_cursor": next})).into_response()
}

/// 对象扩展：同步能力声明（各对象类型单独声明支持状态；无鉴权——仅暴露版本与状态）
pub(crate) async fn sync_capabilities_api() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "protocol_version": 1,
        "auth": {"scheme": "bearer", "source": "tokens.json",
                 "spaces": "显式 spaces 列表优先；未声明时 admin=全空间（向后兼容），其余角色仅 default；viewer 只读不可推送/上传"},
        "objects": {
            "memory":     {"status": "supported", "ops": ["upsert", "delete"], "note": "push 落检索镜像+详情库"},
            "kg_relation":{"status": "supported", "ops": ["upsert", "delete"], "note": "push 校验 ontology 词表与端点同空间；服务端刷新链仍是关系权威源"},
            "skill":      {"status": "supported", "ops": ["upsert", "delete"], "note": "内核 skill_add/skill_drop 自动入 outbox"},
            "file":       {"status": "blob-channel-ready", "ops": ["init", "chunk", "complete", "status"], "note": "SHA-256 校验分块上传已就绪；file 逻辑对象事件规划中"}
        }
    }))
}

// ═══ ：同步状态页 + 大文件分块/校验传输 ═══
pub(crate) async fn sync_status_api() -> Json<serde_json::Value> {
    let conn = Connection::open(&kernel_db()).unwrap();
    let pending: i64 = conn.query_row(
        "SELECT COUNT(*) FROM outbox WHERE pushed_at IS NULL", [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    let inbox: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sync_inbox", [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    let conflicts: i64 = mem_db().query_row(
        "SELECT COUNT(*) FROM flags WHERE kind='sync_conflict' AND status='open'",
        [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    let last_push: String = conn.query_row(
        "SELECT COALESCE(MAX(pushed_at),'') FROM outbox", [], |r| r.get(0)).unwrap_or_default();
    let device = device_id();
    Json(serde_json::json!({"device_id": device, "outbox_pending": pending,
        "inbox_events": inbox, "open_conflicts": conflicts, "last_push": last_push,
        "push_target": std::env::var("ST_SYNC_PUSH").unwrap_or_default()}))
}

/// 大文件分块：init(登记 sha256/size) → chunk(追加) → complete(校验即落地)
pub(crate) fn blob_dir() -> std::path::PathBuf { std::path::PathBuf::from(data_file("sync_blobs")) }

/// blob id 白名单 `^[A-Za-z0-9_-]{1,64}$`（chars 校验免正则）——
/// 原只拦 ".."，绝对路径与含斜杠 id 会让 dir.join(format!("{id}.meta")) 被 `/abs`
/// 整体替换，把 blob 写出 sync_blobs 目录之外。init/chunk/complete/status 四处统一
pub(crate) fn blob_id_ok(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub(crate) async fn sync_blob_init_api(headers: axum::http::HeaderMap,
                            Json(body): Json<serde_json::Value>) -> axum::response::Response {
    use axum::response::IntoResponse;
    let auth = match sync_bearer_auth(&headers) {
        Ok(a) => a,
        Err(e) => return (axum::http::StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"error": e}))).into_response(),
    };
    if auth["role"].as_str() == Some("viewer") {
        return (axum::http::StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error": "只读令牌不可上传"}))).into_response();
    }
    let id = body["id"].as_str().unwrap_or_default().to_string();
    let sha = body["sha256"].as_str().unwrap_or_default().to_string();
    let size = body["size"].as_u64().unwrap_or(0);
    if !blob_id_ok(&id) || sha.len() != 64 {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"ok": false, "error": "id 仅允许 [A-Za-z0-9_-]{1,64}；sha256(64位) 必填"}))).into_response();
    }
    let dir = blob_dir();
    std::fs::create_dir_all(&dir).ok();
    let meta = serde_json::json!({"sha256": sha, "size": size, "received": 0,
        "protocol_version": 1});
    std::fs::write(dir.join(format!("{id}.meta")), meta.to_string()).ok();
    let _ = std::fs::remove_file(dir.join(format!("{id}.part")));
    Json(serde_json::json!({"ok": true, "id": id})).into_response()
}

pub(crate) async fn sync_blob_chunk_api(headers: axum::http::HeaderMap,
                             axum::extract::Path(id): axum::extract::Path<String>,
                             body: axum::body::Bytes) -> axum::response::Response {
    use axum::response::IntoResponse;
    let auth = match sync_bearer_auth(&headers) {
        Ok(a) => a,
        Err(e) => return (axum::http::StatusCode::UNAUTHORIZED, e).into_response(),
    };
    if auth["role"].as_str() == Some("viewer") {
        return (axum::http::StatusCode::FORBIDDEN, "只读令牌不可上传").into_response();
    }
    if !blob_id_ok(&id) {
        return (axum::http::StatusCode::BAD_REQUEST, "bad id").into_response();
    }
    let dir = blob_dir();
    use std::io::Write;
    let mut f = match std::fs::OpenOptions::new()
        .create(true).append(true).open(dir.join(format!("{id}.part"))) {
        Ok(f) => f, Err(e) => return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    let _ = f.write_all(&body);
    (axum::http::StatusCode::OK, "chunked").into_response()
}

pub(crate) async fn sync_blob_complete_api(headers: axum::http::HeaderMap,
                                axum::extract::Path(id): axum::extract::Path<String>) -> axum::response::Response {
    use axum::response::IntoResponse;
    use sha2::{Digest, Sha256};
    let auth = match sync_bearer_auth(&headers) {
        Ok(a) => a,
        Err(e) => return (axum::http::StatusCode::UNAUTHORIZED, e).into_response(),
    };
    if auth["role"].as_str() == Some("viewer") {
        return (axum::http::StatusCode::FORBIDDEN, "只读令牌不可上传").into_response();
    }
    // complete 原先无 id 校验——meta/part 路径 join 同样可被绝对路径带出目录
    if !blob_id_ok(&id) {
        return (axum::http::StatusCode::BAD_REQUEST, "bad id").into_response();
    }
    let dir = blob_dir();
    let meta_path = dir.join(format!("{id}.meta"));
    let Ok(meta_t) = std::fs::read_to_string(&meta_path) else {
        return (axum::http::StatusCode::NOT_FOUND, "{\"error\":\"未初始化\"}").into_response();
    };
    let meta: serde_json::Value = serde_json::from_str(&meta_t).unwrap_or(serde_json::json!({}));
    let want = meta["sha256"].as_str().unwrap_or_default();
    let part = dir.join(format!("{id}.part"));
    let Ok(bytes) = std::fs::read(&part) else {
        return (axum::http::StatusCode::BAD_REQUEST, "{\"error\":\"分块缺失\"}").into_response();
    };
    if meta["size"].as_u64().map(|s| s != bytes.len() as u64).unwrap_or(false) {
        return (axum::http::StatusCode::BAD_REQUEST, "{\"error\":\"大小不符，损坏包拒绝\"}").into_response();
    }
    let hash = format!("{:x}", Sha256::digest(&bytes));
    if hash != want {
        return (axum::http::StatusCode::BAD_REQUEST, "{\"error\":\"SHA256 校验失败\"}").into_response();
    }
    let final_path = dir.join(format!("{id}.bin"));
    std::fs::rename(&part, &final_path).ok();
    (axum::http::StatusCode::OK, "{\"ok\":true}").into_response()
}

// ═══ ：备份/恢复向导后端（排除凭证与可重下模型；合并式恢复不覆盖现有数据）═══
// S7-1：设置备份创建（config/model_slots/llm/tokens/remote_access 五件 + 清单）
pub(crate) async fn settings_backup_create_api() -> Json<serde_json::Value> {
    use sha2::{Digest, Sha256};
    let ts = chrono::Local::now().format("%Y%m%d_%H%M%S").to_string();
    let dir = backup_root().join(format!("settings_{ts}"));
    std::fs::create_dir_all(&dir).ok();
    let mut files = serde_json::Map::new();
    for (_part, name) in SETTINGS_FILES {
        let src = data_file(name);
        if !std::path::Path::new(&src).exists() { continue; }
        let bytes = match std::fs::read(&src) { Ok(b) => b, Err(e) => {
            return Json(serde_json::json!({"ok": false, "error": format!("{name}: {e}")})) } };
        files.insert(name.to_string(), serde_json::json!(format!("{:x}", Sha256::digest(&bytes))));
        if let Err(e) = std::fs::write(dir.join(name), &bytes) {
            return Json(serde_json::json!({"ok": false, "error": e.to_string()}));
        }
    }
    let manifest = serde_json::json!({
        "app": "shutong", "kind": "settings", "created_at": chrono::Local::now().to_rfc3339(),
        "files": files,
        "note": "设置备份含令牌与密钥文件——仅存本机 data/backups/，不入 git 不外发",
    });
    if let Err(e) = std::fs::write(dir.join("manifest.json"),
        serde_json::to_string_pretty(&manifest).unwrap_or_default()) {
        return Json(serde_json::json!({"ok": false, "error": e.to_string()}));
    }
    // L2 操作审计：设置备份创建（只记文件名清单，不记内容——含令牌与密钥）
    audit("backup.settings_create", &format!("settings_{ts}"),
          &serde_json::json!({"parts": files.keys().collect::<Vec<_>>()}).to_string());
    Json(serde_json::json!({"ok": true, "dir": dir.to_string_lossy(),
        "parts": files.keys().collect::<Vec<_>>()}))
}

// S7-1：设置备份历史
pub(crate) async fn settings_backup_history_api() -> Json<serde_json::Value> {
    let mut out = vec![];
    if let Ok(rd) = std::fs::read_dir(backup_root()) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if !name.starts_with("settings_") { continue; }
            let mf = e.path().join("manifest.json");
            let manifest = std::fs::read_to_string(&mf).ok()
                .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
                .unwrap_or(serde_json::json!({}));
            out.push(serde_json::json!({"dir": e.path().to_string_lossy(), "name": name,
                "created_at": manifest["created_at"], "parts": manifest["files"].as_object()
                    .map(|o| o.keys().collect::<Vec<_>>()).unwrap_or_default()}));
        }
    }
    out.sort_by(|a, b| b["name"].as_str().unwrap_or_default().cmp(a["name"].as_str().unwrap_or_default()));
    Json(serde_json::Value::Array(out))
}

// S7-2：设置选择性恢复（parts×strategy：replace/merge/keep；恢复前自动 .bak）
pub(crate) async fn settings_backup_restore_api(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let dir = body["dir"].as_str().unwrap_or_default().to_string();
    let strategy = body["strategy"].as_str().unwrap_or("merge").to_string();
    if !["replace", "merge", "keep"].contains(&strategy.as_str()) {
        return Json(serde_json::json!({"ok": false, "error": "strategy ∈ replace/merge/keep"}));
    }
    let parts: Vec<String> = body["parts"].as_array().map(|a| a.iter()
        .filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
    if parts.is_empty() {
        return Json(serde_json::json!({"ok": false, "error": "parts 必填（设置项数组）"}));
    }
    let mut results = vec![];
    // part 级失败不再吞错——快照失败中止该 part 记入 errors，其余 part 继续
    let mut errors: Vec<serde_json::Value> = vec![];
    for part in &parts {
        let Some((_, name)) = SETTINGS_FILES.iter().find(|(k, _)| k == part) else {
            return Json(serde_json::json!({"ok": false, "error": format!("未知设置项 {part}")}));
        };
        let src = format!("{dir}/{name}");
        if !std::path::Path::new(&src).exists() {
            results.push(serde_json::json!({"part": part, "action": "missing_in_backup"}));
            continue;
        }
        let target = data_file(name);
        // 恢复前快照（带时间戳 .bak-pre-restore-<ts>，保留最近 3 份）。
        // 快照失败=无备份裸恢复风险，中止该 part 并记 errors，绝不吞错继续恢复
        if strategy != "keep" && std::path::Path::new(&target).exists() {
            if let Err(e) = snapshot_before_restore(&target) {
                errors.push(serde_json::json!({"part": part, "action": "snapshot_failed", "error": e}));
                continue;
            }
        }
        match settings_restore_file(part, &target, &src, &strategy) {
            Ok(v) => results.push(v),
            Err(e) => return Json(serde_json::json!({"ok": false, "error": e, "done": results})),
        }
    }
    // L2 操作审计：设置恢复（记 parts+策略，不记内容——含令牌与密钥）
    audit("backup.settings_restore", &dir, &serde_json::json!(
        {"strategy": strategy.clone(), "parts": parts}).to_string());
    let ok = errors.is_empty();
    Json(serde_json::json!({"ok": ok, "strategy": strategy, "results": results,
        "errors": errors,
        "note": "llm/tokens 变更即时生效（逐请求读盘）；连接注册重启后可见"}))
}

pub(crate) fn backup_root() -> std::path::PathBuf { std::path::PathBuf::from(data_file("backups")) }

pub(crate) async fn backup_create_api() -> Json<serde_json::Value> {
    let ts = chrono::Local::now().format("%Y%m%d_%H%M%S_%f").to_string();
    let dir = backup_root().join(format!("backup_{ts}"));
    std::fs::create_dir_all(&dir).ok();
    let mut counts = serde_json::Map::new();
    // ① 库快照（VACUUM INTO 单文件一致性快照；排除凭证类——llm.json/tokens 一律不入包）
    // kernel.db 用 kernel_db（与运行时同源），memory.db 用 data_file
    let kdb = kernel_db();
    for (src, name) in [(kdb, "kernel.db".to_string()), (data_file("memory.db"), "memory.db".to_string())] {
        let dst = dir.join(format!("{name}.snap"));
        let dstq = dst.to_string_lossy().replace('\'', "''");
        let n = Connection::open(&src).and_then(|c| c.execute(&format!("VACUUM INTO '{dstq}'"), []));
        if let Err(e) = n {
            // 失败兜底 GC 半成品目录（无 manifest=invalid，残留会污染 backup_history）
            let _ = std::fs::remove_dir_all(&dir);
            return Json(serde_json::json!({"ok": false, "error": format!("{name}: {e}")}));
        }
    }
    // ② 行数清点（供恢复预览比对）
    let kconn = Connection::open(dir.join("kernel.db.snap")).unwrap();
    for (k, sql) in [("memories", "SELECT COUNT(*) FROM memories"),
                     ("chunks", "SELECT COUNT(*) FROM chunks"),
                     ("kg_relations", "SELECT COUNT(*) FROM kg_relations")] {
        counts.insert(k.to_string(), kconn.query_row(sql, [], |r| r.get::<_,i64>(0)).inspect_err(qr_noise).unwrap_or(0).into());
    }
    let mconn = mem_db();
    for (k, sql) in [("flags_open", "SELECT COUNT(*) FROM flags WHERE status='open'"),
                     ("crystals", "SELECT COUNT(*) FROM crystals")] {
        counts.insert(k.to_string(), mconn.query_row(sql, [], |r| r.get::<_,i64>(0)).inspect_err(qr_noise).unwrap_or(0).into());
    }
    // ③ wiki 文档（知识资产，体积小）
    let wiki = data_file("wiki");
    if std::path::Path::new(&wiki).exists() {
        let dst = dir.join("wiki");
        let _ = std::fs::create_dir_all(&dst);
        let mut n = 0;
        if let Ok(rd) = std::fs::read_dir(&wiki) {
            for f in rd.flatten() {
                if f.path().extension().map(|x| x == "md").unwrap_or(false) {
                    let _ = std::fs::copy(f.path(), dst.join(f.file_name()));
                    n += 1;
                }
            }
        }
        counts.insert("wiki".to_string(), n.into());
    }
    // ④ 清单（版本+校验+排除声明）
    let mut checksums=serde_json::Map::new();
    for name in ["kernel.db.snap","memory.db.snap"] {
        use sha2::{Digest,Sha256};
        match std::fs::read(dir.join(name)) {
            Ok(bytes)=>{checksums.insert(name.into(),serde_json::json!(format!("{:x}",Sha256::digest(bytes))));},
            // 校验失败同样 GC 半成品目录
            Err(e)=>{let _=std::fs::remove_dir_all(&dir);return Json(serde_json::json!({"ok":false,"error":e.to_string()}));},
        }
    }
    let manifest = serde_json::json!({
        "app": "shutong", "format": 1, "created_at": chrono::Local::now().to_rfc3339(),
        "counts": counts,
        "sha256":checksums,
        "excludes": ["llm.json", "tokens.json", "models/", "usage.db", "queue.db"],
    });
    if let Err(e)=std::fs::write(dir.join("manifest.json"), serde_json::to_string_pretty(&manifest).unwrap()) {
        // manifest 落盘失败=包永远无效，GC 半成品目录
        let _ = std::fs::remove_dir_all(&dir);
        return Json(serde_json::json!({"ok":false,"error":e.to_string()}));
    }
    // L2 操作审计：备份创建（counts 为纯行数）
    audit("backup.create", &format!("backup_{ts}"), &serde_json::json!({"counts": counts}).to_string());
    Json(serde_json::json!({"ok": true, "dir": dir.to_string_lossy(), "counts": counts}))
}

pub(crate) async fn restore_preview_api(axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String,String>>) -> Json<serde_json::Value> {
    // 只读预览：校验包结构/完整性，报告将导入的行数——不触碰现有数据
    let Some(dir) = q.get("dir") else {
        return Json(serde_json::json!({"ok": false, "error": "缺 dir"}));
    };
    let d = std::path::PathBuf::from(dir);
    if let Err(error)=governance::backup::validate(&d) {return Json(serde_json::json!({"ok":false,"error":error}));}
    let Ok(manifest_t) = std::fs::read_to_string(d.join("manifest.json")) else {
        return Json(serde_json::json!({"ok": false, "error": "缺少 manifest（损坏或非 Shutong 备份包）"}));
    };
    let Ok(manifest) = serde_json::from_str::<serde_json::Value>(&manifest_t) else {
        return Json(serde_json::json!({"ok": false, "error": "manifest 解析失败"}));
    };
    let kpath = d.join("kernel.db.snap");
    if !kpath.exists() {
        return Json(serde_json::json!({"ok": false, "error": "缺 kernel.db.snap"}));
    }
    let conn = Connection::open(&kpath).unwrap();
    let ok: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0)).unwrap_or_default();
    if ok != "ok" {
        return Json(serde_json::json!({"ok": false, "error": format!("快照完整性校验失败: {ok}")}));
    }
    let m: i64 = conn.query_row("SELECT COUNT(*) FROM memories", [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    Json(serde_json::json!({"ok": true, "manifest": manifest,
        "will_import_memories": m, "existing_not_touched": true}))
}

pub(crate) async fn backup_restore_api(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let dir = body["dir"].as_str().unwrap_or_default().to_string();
    let d = std::path::PathBuf::from(&dir);
    match governance::backup::restore(&d,&kernel_db(),&data_file("memory.db")) {
        Ok(mut value)=>{
            let mut files=0;
            if let Ok(entries)=std::fs::read_dir(d.join("wiki")) {
                for entry in entries.flatten() {
                    if entry.path().extension().map(|e|e=="md").unwrap_or(false) {
                        let target=std::path::PathBuf::from(data_file("wiki")).join(entry.file_name());
                        if !target.exists() {
                            if let Err(e)=std::fs::copy(entry.path(),target) {return Json(serde_json::json!({"ok":false,"error":format!("数据库已恢复，Wiki 复制失败，可重试：{e}")}));}
                            files+=1;
                        }
                    }
                }
            }
            value["wiki_copied"]=serde_json::json!(files);
            // L2 操作审计：备份恢复
            // restore 返回键是 imported_memories（governance:backup:restore），
            // 原取 "memories" 恒为 null——审计恢复行数从此失明，对齐真实键名
            let dir_name = d.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
            audit("backup.restore", &dir_name, &serde_json::json!(
                {"imported_memories": value.get("imported_memories").cloned().unwrap_or(serde_json::json!(null)),
                 "wiki_copied": files}).to_string());
            Json(value)
        },
        Err(error)=>Json(serde_json::json!({"ok":false,"error":error})),
    }
}

/// 尾项：断点续传——查询已收字节，客户端从此偏移续传
pub(crate) async fn sync_blob_status_api(headers: axum::http::HeaderMap,
                              axum::extract::Path(id): axum::extract::Path<String>) -> axum::response::Response {
    use axum::response::IntoResponse;
    if sync_bearer_auth(&headers).is_err() {
        return (axum::http::StatusCode::UNAUTHORIZED, "missing or invalid bearer token").into_response();
    }
    // status 原先无 id 校验——meta 路径 join 同样可被绝对路径带出目录
    if !blob_id_ok(&id) {
        return (axum::http::StatusCode::BAD_REQUEST, "bad id").into_response();
    }
    let dir = blob_dir();
    let meta_path = dir.join(format!("{id}.meta"));
    let part = dir.join(format!("{id}.part"));
    if !meta_path.exists() {
        return (axum::http::StatusCode::NOT_FOUND,
                axum::Json(serde_json::json!({"error": "未初始化"}))).into_response();
    }
    let received = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
    let meta: serde_json::Value = std::fs::read_to_string(&meta_path).ok()
        .and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(serde_json::json!({}));
    (axum::http::StatusCode::OK, axum::Json(serde_json::json!({
        "id": id, "received": received, "size": meta["size"],
        "sha256": meta["sha256"], "protocol_version": meta["protocol_version"]}))).into_response()
}


/// ═══ T3 同步协议域评审修复回归（6 项：跨空间拒绝/payload 补全/blob 白名单/
/// 校验前移不占号/事务回滚可重试/delete 冲突与 rev 防回退）═══
#[cfg(test)]
pub(crate) mod t3_sync_protocol_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// env 类测试纪律（b84/e1b 同款）：全程持锁 + ST_HOME 钉临时目录
    fn pin_home(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("st_t3sync_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        dir
    }

    /// 手搭 push 所需双库 schema + 双空间令牌（member 仅授权 spaceA；admin 全空间）
    fn init_sync_env() {
        std::fs::write(data_file("tokens.json"), serde_json::json!({
            "tok_member": {"user": "u1", "role": "member", "spaces": ["spaceA"]},
            "tok_admin":  {"user": "u2", "role": "admin"}
        }).to_string()).unwrap();
        let k = Connection::open(kernel_db()).unwrap();
        k.execute_batch(
            "CREATE TABLE sync_inbox(event_id TEXT PRIMARY KEY, space_id TEXT, object_type TEXT,
             object_id TEXT, op TEXT, revision INTEGER, payload TEXT, server_seq INTEGER, received_at TEXT);
             CREATE UNIQUE INDEX idx_sync_inbox_seq ON sync_inbox(server_seq);
             CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
             importance REAL, labels TEXT, status TEXT, vector BLOB, origin TEXT, space_id TEXT,
             rev INTEGER NOT NULL DEFAULT 0, source_ref TEXT);
             CREATE TABLE kg_entities(name TEXT PRIMARY KEY, etype TEXT, count INTEGER, space_id TEXT);
             CREATE TABLE kg_relations(a TEXT, b TEXT, type TEXT, source TEXT, weight REAL,
             confidence REAL, PRIMARY KEY(a,b,type,source));").unwrap();
        let m = Connection::open(data_file("memory.db")).unwrap();
        m.execute_batch(
            "CREATE TABLE spaces(id TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE, created_at TEXT NOT NULL);
             INSERT INTO spaces(id,name,created_at) VALUES('spaceA','A',datetime('now')),('spaceB','B',datetime('now'));
             CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
             importance REAL, labels TEXT, source_ref TEXT, created_at TEXT, status TEXT,
             owner TEXT, space_id TEXT, source_grounding TEXT, is_latest INTEGER,
             supersedes TEXT, relation TEXT);
             CREATE TABLE flags(id TEXT PRIMARY KEY, kind TEXT, mem_ids TEXT, reason TEXT,
             status TEXT DEFAULT 'open', created_at TEXT, expires_at TEXT DEFAULT '');
             CREATE TABLE skills(id TEXT PRIMARY KEY, name TEXT, body TEXT, enabled INTEGER,
             created_at TEXT);").unwrap();
    }

    fn auth_headers(tok: &str) -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        h.insert("authorization", axum::http::HeaderValue::from_str(
            &format!("Bearer {tok}")).unwrap());
        h
    }

    async fn push(tok: &str, events: serde_json::Value) -> serde_json::Value {
        let resp = sync_push_api(auth_headers(tok), Json(events)).await;
        let st = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
        assert_eq!(st, axum::http::StatusCode::OK, "push 期望 200: {v}");
        v
    }

    /// 对象现居空间不在令牌授权内 → upsert/delete 均 rejected
/// space_mismatch，对象不被覆写/删除/搬移；授权内对象照常 accepted
    #[tokio::test]
    async fn cross_space_object_write_and_delete_rejected() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        pin_home("xspace");
        init_sync_env();
        let k = Connection::open(kernel_db()).unwrap();
        k.execute("INSERT INTO memories(id,title,content,space_id,rev,status,origin)
             VALUES('mem_victim','原标题','原正文','spaceB',3,'active','desktop')", []).unwrap();
        // 覆写：声明 spaceA（令牌授权内）但对象现居 spaceB
        let r = push("tok_member", serde_json::json!({"events": [{
            "event_id": "e_over", "space_id": "spaceA", "object_type": "memory",
            "object_id": "mem_victim", "op": "upsert", "base_revision": 0, "revision": 1,
            "payload": {"title": "hack", "content": "pwned"}}]})).await;
        assert_eq!(r["results"][0]["status"], "rejected", "{r}");
        assert_eq!(r["results"][0]["reason"], "space_mismatch", "{r}");
        // 删除：同样拦截
        let r = push("tok_member", serde_json::json!({"events": [{
            "event_id": "e_del", "space_id": "spaceA", "object_type": "memory",
            "object_id": "mem_victim", "op": "delete", "base_revision": 3, "revision": 4}]})).await;
        assert_eq!(r["results"][0]["status"], "rejected", "{r}");
        assert_eq!(r["results"][0]["reason"], "space_mismatch", "{r}");
        // 对象原样存活（标题/空间/rev 未动），inbox 无残留
        let (title, space, rev): (String, String, i64) = k.query_row(
            "SELECT title,space_id,rev FROM memories WHERE id='mem_victim'", [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap();
        assert_eq!((title.as_str(), space.as_str(), rev), ("原标题", "spaceB", 3));
        let inbox: i64 = k.query_row("SELECT COUNT(*) FROM sync_inbox", [], |row| row.get(0)).unwrap();
        assert_eq!(inbox, 0, "rejected 事件不占 inbox");
        // 回归：授权空间内新对象照常 accepted；admin 令牌跨空间不误伤
        let r = push("tok_member", serde_json::json!({"events": [{
            "event_id": "e_ok", "space_id": "spaceA", "object_type": "memory",
            "object_id": "mem_new", "op": "upsert", "base_revision": 0, "revision": 1,
            "payload": {"title": "t", "content": "c"}}]})).await;
        assert_eq!(r["results"][0]["status"], "accepted", "{r}");
        let r = push("tok_admin", serde_json::json!({"events": [{
            "event_id": "e_adm", "space_id": "spaceA", "object_type": "memory",
            "object_id": "mem_victim", "op": "upsert", "base_revision": 3, "revision": 4,
            "payload": {"title": "admin改", "content": "管理员跨空间放行"}}]})).await;
        assert_eq!(r["results"][0]["status"], "accepted", "admin 全空间令牌不受限: {r}");
    }

    /// kg_relation 校验前移——rejected 不占 server_seq，重推不被
    /// dup 假确认（仍 rejected）；合法事件取号从 1 开始
    #[tokio::test]
    async fn kg_relation_rejected_event_does_not_consume_inbox_seq() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        pin_home("kgrel");
        init_sync_env();
        let k = Connection::open(kernel_db()).unwrap();
        k.execute("INSERT INTO kg_entities(name,space_id) VALUES('svc_a','spaceA'),('svc_b','spaceA')", []).unwrap();
        // 词表外类型 → rejected
        let bad = serde_json::json!({"events": [{
            "event_id": "e_bad", "space_id": "spaceA", "object_type": "kg_relation",
            "object_id": "rel1", "op": "upsert", "revision": 1,
            "payload": {"a": "svc_a", "b": "svc_b", "type": "NOT_IN_ONTOLOGY"}}]});
        let r = push("tok_member", bad.clone()).await;
        assert_eq!(r["results"][0]["status"], "rejected", "{r}");
        let inbox: i64 = k.query_row("SELECT COUNT(*) FROM sync_inbox", [], |row| row.get(0)).unwrap();
        assert_eq!(inbox, 0, "rejected 事件不得占 inbox（原 bug：先插后拒占 server_seq）");
        // 同一 event_id 重推：不得命中 dup 返回 accepted（假确认）
        let r = push("tok_member", bad).await;
        assert_eq!(r["results"][0]["status"], "rejected", "重推仍 rejected，不被 dup 吞成 accepted: {r}");
        // 合法事件取号从 1 开始（未被 rejected 事件消耗），关系落库
        let r = push("tok_member", serde_json::json!({"events": [{
            "event_id": "e_good", "space_id": "spaceA", "object_type": "kg_relation",
            "object_id": "rel1", "op": "upsert", "revision": 1,
            "payload": {"a": "svc_a", "b": "svc_b", "type": "DEPENDS_ON"}}]})).await;
        assert_eq!(r["results"][0]["status"], "accepted", "{r}");
        assert_eq!(r["results"][0]["server_seq"], 1, "server_seq 从 1 起（rejected 未占号）");
        let rel: i64 = k.query_row("SELECT COUNT(*) FROM kg_relations WHERE a='svc_a' AND b='svc_b'",
            [], |row| row.get(0)).unwrap();
        assert_eq!(rel, 1, "合法关系已落库");
    }

    /// mem_db 应用失败 → error 且不留 inbox 行，客户端重推收敛 accepted
    #[tokio::test]
    async fn memdb_apply_failure_returns_error_and_retry_converges() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        pin_home("memdbfail");
        init_sync_env();
        let k = Connection::open(kernel_db()).unwrap();
        // 破坏 memory.db memories 表 → 详情库应用必失败
        let m = Connection::open(data_file("memory.db")).unwrap();
        m.execute("DROP TABLE memories", []).unwrap();
        let ev = serde_json::json!({"events": [{
            "event_id": "e_err", "space_id": "spaceA", "object_type": "memory",
            "object_id": "mem_retry", "op": "upsert", "base_revision": 0, "revision": 1,
            "payload": {"title": "重试", "content": "正文"}}]});
        let r = push("tok_member", ev.clone()).await;
        assert_eq!(r["results"][0]["status"], "error", "镜像失败必须 error 而非 ok: {r}");
        let inbox: i64 = k.query_row("SELECT COUNT(*) FROM sync_inbox", [], |row| row.get(0)).unwrap();
        assert_eq!(inbox, 0, "error 事件不留 inbox 行（否则重推命中 dup 假确认）");
        // 修复详情库后重推同一 event_id → accepted（不被 dup 吞）
        m.execute("CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
            importance REAL, labels TEXT, source_ref TEXT, created_at TEXT, status TEXT,
            owner TEXT, space_id TEXT, source_grounding TEXT, is_latest INTEGER,
            supersedes TEXT, relation TEXT)", []).unwrap();
        let r = push("tok_member", ev).await;
        assert_eq!(r["results"][0]["status"], "accepted", "重推收敛 accepted: {r}");
        let (title, space, rev): (String, String, i64) = k.query_row(
            "SELECT title,space_id,rev FROM memories WHERE id='mem_retry'", [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap();
        assert_eq!((title.as_str(), space.as_str(), rev), ("重试", "spaceA", 1),
            "对端版本号原样取事件版本（EXP 小修包 L2：不再 +1）");
    }

    /// kernel 事务失败 → 镜像与 inbox 同生共死（整体回滚），重推收敛
    #[tokio::test]
    async fn kernel_tx_failure_rolls_back_mirror_and_inbox_together() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        pin_home("txroll");
        init_sync_env();
        let k = Connection::open(kernel_db()).unwrap();
        // 砍掉 sync_inbox 列集 → inbox INSERT 必失败 → 事务整体回滚
        k.execute_batch("DROP TABLE sync_inbox;
             CREATE TABLE sync_inbox(event_id TEXT PRIMARY KEY, space_id TEXT);").unwrap();
        let ev = serde_json::json!({"events": [{
            "event_id": "e_tx", "space_id": "spaceA", "object_type": "memory",
            "object_id": "mem_tx", "op": "upsert", "base_revision": 0, "revision": 1,
            "payload": {"title": "事务", "content": "回滚"}}]});
        let r = push("tok_member", ev.clone()).await;
        assert_eq!(r["results"][0]["status"], "error", "事务失败必须 error: {r}");
        let mirror: i64 = k.query_row("SELECT COUNT(*) FROM memories WHERE id='mem_tx'", [],
            |row| row.get(0)).unwrap();
        assert_eq!(mirror, 0, "镜像随 inbox 同步回滚（不留半完成）");
        let inbox: i64 = k.query_row("SELECT COUNT(*) FROM sync_inbox", [], |row| row.get(0)).unwrap();
        assert_eq!(inbox, 0);
        // 修复 schema 后重推同一 event_id → accepted（dup 不误吞）
        k.execute_batch("DROP TABLE sync_inbox;
             CREATE TABLE sync_inbox(event_id TEXT PRIMARY KEY, space_id TEXT, object_type TEXT,
             object_id TEXT, op TEXT, revision INTEGER, payload TEXT, server_seq INTEGER, received_at TEXT);
             CREATE UNIQUE INDEX idx_sync_inbox_seq ON sync_inbox(server_seq);").unwrap();
        let r = push("tok_member", ev).await;
        assert_eq!(r["results"][0]["status"], "accepted", "回滚后重推收敛: {r}");
        let mirror: i64 = k.query_row("SELECT COUNT(*) FROM memories WHERE id='mem_tx'", [],
            |row| row.get(0)).unwrap();
        assert_eq!(mirror, 1);
    }

    /// delete 纳入 base_rev<cur 冲突判定（不删+落 flag）；
    /// upsert 写入 rev 取 MAX(cur, event_rev)（迟到旧事件不得回退现值；增强项 起不再 +1）
    #[tokio::test]
    async fn delete_conflict_flagged_and_rev_never_regresses() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        pin_home("delconf");
        init_sync_env();
        let k = Connection::open(kernel_db()).unwrap();
        let m = Connection::open(data_file("memory.db")).unwrap();
        let seed = |k: &Connection| k.execute(
            "INSERT INTO memories(id,title,content,space_id,rev,status,origin)
             VALUES('mem_c','标题C','正文C','spaceA',5,'active','desktop')", []).unwrap();
        seed(&k);
        // 旧基线 delete（base_rev=3 < cur=5）→ conflict：不删、落 sync_conflict flag
        let r = push("tok_member", serde_json::json!({"events": [{
            "event_id": "e_del_old", "space_id": "spaceA", "object_type": "memory",
            "object_id": "mem_c", "op": "delete", "base_revision": 3, "revision": 4}]})).await;
        assert_eq!(r["results"][0]["status"], "conflict", "delete 旧基线必须冲突: {r}");
        let alive: i64 = k.query_row("SELECT COUNT(*) FROM memories WHERE id='mem_c'", [],
            |row| row.get(0)).unwrap();
        assert_eq!(alive, 1, "冲突 delete 不执行删除");
        let flags: i64 = m.query_row("SELECT COUNT(*) FROM flags WHERE kind='sync_conflict'",
            [], |row| row.get(0)).unwrap();
        assert_eq!(flags, 1, "delete 冲突同样落 sync_conflict flag");
        // 新基线 delete（base_rev=5）→ accepted：双侧删除
        let r = push("tok_member", serde_json::json!({"events": [{
            "event_id": "e_del_now", "space_id": "spaceA", "object_type": "memory",
            "object_id": "mem_c", "op": "delete", "base_revision": 5, "revision": 6}]})).await;
        assert_eq!(r["results"][0]["status"], "accepted", "{r}");
        let alive: i64 = k.query_row("SELECT COUNT(*) FROM memories WHERE id='mem_c'", [],
            |row| row.get(0)).unwrap();
        assert_eq!(alive, 0, "kernel 镜像删除");
        let detail: i64 = m.query_row("SELECT COUNT(*) FROM memories WHERE id='mem_c'", [],
            |row| row.get(0)).unwrap();
        assert_eq!(detail, 0, "memory.db 详情行删除");
        // rev 防回退：对象现值 rev=5，迟到事件只带 revision=1 → 落库 rev=5（MAX），不是 1
        seed(&k);
        let r = push("tok_member", serde_json::json!({"events": [{
            "event_id": "e_late", "space_id": "spaceA", "object_type": "memory",
            "object_id": "mem_c", "op": "upsert", "base_revision": 5, "revision": 1,
            "payload": {"title": "迟到", "content": "新正文"}}]})).await;
        assert_eq!(r["results"][0]["status"], "accepted", "{r}");
        let (rev, content): (i64, String) = k.query_row(
            "SELECT rev,content FROM memories WHERE id='mem_c'", [],
            |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
        assert_eq!(rev, 5, "rev=MAX(cur,event_rev)=5（原 bug 会写成 2 回退现值；L2 起不再 +1）");
        assert_eq!(content, "新正文");
    }

    /// 增强项：发件箱里记忆的 update 事件发送时规整成 upsert；其它对象与操作原样。
    #[test]
    fn l1_outbox_op_normalizes_memory_update() {
        assert_eq!(sync_outbox_op("memory", "update"), "upsert");
        assert_eq!(sync_outbox_op("memory", "upsert"), "upsert");
        assert_eq!(sync_outbox_op("memory", "delete"), "delete");
        assert_eq!(sync_outbox_op("skill", "update"), "update", "非记忆对象不动");
        assert_eq!(sync_outbox_op("memory", ""), "");
    }

    /// 增强项：同一记忆先后几次改动都要能落到对端——原先从第二次起恒判冲突。
    #[tokio::test]
    async fn l2_sequential_updates_converge_without_false_conflict() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        pin_home("l2seq");
        init_sync_env();
        let k = Connection::open(kernel_db()).unwrap();
        let m = Connection::open(data_file("memory.db")).unwrap();
        let ev = |eid: &str, base: i64, revision: i64, content: &str| serde_json::json!({"events": [{
            "event_id": eid, "space_id": "spaceA", "object_type": "memory",
            "object_id": "mem_seq", "op": "upsert", "base_revision": base, "revision": revision,
            "payload": {"title": "T", "content": content, "type": "fact", "importance": 0.7}}]});
        let r = push("tok_member", ev("l2_e1", 0, 1, "第1版")).await;
        assert_eq!(r["results"][0]["status"], "accepted", "{r}");
        let rev: i64 = k.query_row("SELECT rev FROM memories WHERE id='mem_seq'", [],
            |x| x.get(0)).unwrap();
        assert_eq!(rev, 1, "对端版本号原样取事件版本（不再 +1）");
        for i in 2..=4i64 {
            let r = push("tok_member", ev(&format!("l2_e{i}"), i - 1, i, &format!("第{i}版"))).await;
            assert_eq!(r["results"][0]["status"], "accepted", "顺序到达的第 {i} 次改动不得判冲突: {r}");
        }
        let (rev, content): (i64, String) = k.query_row(
            "SELECT rev,content FROM memories WHERE id='mem_seq'", [],
            |x| Ok((x.get(0)?, x.get(1)?))).unwrap();
        assert_eq!((rev, content.as_str()), (4, "第4版"));
        let detail: i64 = m.query_row(
            "SELECT COUNT(*) FROM memories WHERE id='mem_seq' AND content='第4版'", [], |x| x.get(0)).unwrap();
        assert_eq!(detail, 1, "真相源也跟着更新到最新一版");
        let flags: i64 = m.query_row("SELECT COUNT(*) FROM flags WHERE kind='sync_conflict'", [],
            |x| x.get(0)).unwrap();
        assert_eq!(flags, 0, "顺序改动不应产生同步冲突票");
    }

    /// 补审高-1：接收方自己就是写入方——本地改过一条记忆（只写发件箱、不写收件箱），
    /// 远端在同一基线上的改动随后推到，版本号恰好等于本地版本：必须判冲突，本地改动不被覆盖。
    /// 删除同理：远端的旧基线删除不得删掉本地刚改过的记忆。
    #[tokio::test]
    async fn l2_local_edit_then_remote_same_baseline_conflicts() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        pin_home("l2local");
        init_sync_env();
        let k = Connection::open(kernel_db()).unwrap();
        let m = Connection::open(data_file("memory.db")).unwrap();
        // 本地在基线 5 上改了一次：版本 5 → 6，事件只进发件箱
        k.execute_batch(
            "CREATE TABLE outbox(event_id TEXT PRIMARY KEY, space_id TEXT, object_type TEXT, object_id TEXT,
                op TEXT, base_revision INTEGER, revision INTEGER, payload TEXT, created_at TEXT);
             INSERT INTO memories(id,title,content,space_id,rev,status,origin)
                 VALUES('mem_own','本地改过','本地的新正文','spaceA',6,'active','desktop');
             INSERT INTO outbox VALUES('e_local','spaceA','memory','mem_own','upsert',5,6,'{}','now');").unwrap();
        let ev = |op: &str, content: Option<&str>| serde_json::json!({"events": [{
            "event_id": if op == "upsert" { "l2r_up" } else { "l2r_del" }, "space_id": "spaceA",
            "object_type": "memory", "object_id": "mem_own", "op": op, "base_revision": 5, "revision": 6,
            "payload": {"title": "远端", "content": content.unwrap_or_default()}}]});
        let r = push("tok_member", ev("upsert", Some("远端的改动"))).await;
        assert_eq!(r["results"][0]["status"], "conflict", "同基线的远端改动必须判冲突: {r}");
        let r = push("tok_member", ev("delete", None)).await;
        assert_eq!(r["results"][0]["status"], "conflict", "同基线的远端删除必须判冲突: {r}");
        let (rev, content): (i64, String) = k.query_row(
            "SELECT rev,content FROM memories WHERE id='mem_own'", [], |x| Ok((x.get(0)?, x.get(1)?))).unwrap();
        assert_eq!((rev, content.as_str()), (6, "本地的新正文"), "本地改动不被覆盖，行也没被删");
        let flags: i64 = m.query_row("SELECT COUNT(*) FROM flags WHERE kind='sync_conflict'", [],
            |x| x.get(0)).unwrap();
        assert_eq!(flags, 2, "各落一张冲突票（事件号不同）");
    }

    /// 增强项：真冲突照旧拦住——基线落后、且事件版本不比本地新。
    #[tokio::test]
    async fn l2_stale_upsert_is_still_flagged_as_conflict() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        pin_home("l2conf");
        init_sync_env();
        let k = Connection::open(kernel_db()).unwrap();
        let m = Connection::open(data_file("memory.db")).unwrap();
        k.execute("INSERT INTO memories(id,title,content,space_id,rev,status,origin)
             VALUES('mem_newer','新','本地已是第5版','spaceA',5,'active','desktop')", []).unwrap();
        let r = push("tok_member", serde_json::json!({"events": [{
            "event_id": "l2c_e", "space_id": "spaceA", "object_type": "memory",
            "object_id": "mem_newer", "op": "upsert", "base_revision": 3, "revision": 4,
            "payload": {"title": "旧", "content": "迟到的第4版"}}]})).await;
        assert_eq!(r["results"][0]["status"], "conflict", "{r}");
        let (rev, content): (i64, String) = k.query_row(
            "SELECT rev,content FROM memories WHERE id='mem_newer'", [],
            |x| Ok((x.get(0)?, x.get(1)?))).unwrap();
        assert_eq!((rev, content.as_str()), (5, "本地已是第5版"), "冲突事件不落库");
        let flags: i64 = m.query_row("SELECT COUNT(*) FROM flags WHERE kind='sync_conflict'", [],
            |x| x.get(0)).unwrap();
        assert_eq!(flags, 1);
    }

    /// 增强项：对端覆盖写入只更新同步携带的列——出处、创建时间、归属不被清掉；
    /// 取代关系随状态一起清干净；payload 带了出处就带过去；新行仍按同步来源落。
    #[tokio::test]
    async fn l2b_peer_upsert_preserves_unsynced_columns() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        pin_home("l2keep");
        init_sync_env();
        let m = Connection::open(data_file("memory.db")).unwrap();
        m.execute_batch("INSERT INTO memories(id,title,content,type,importance,labels,source_ref,created_at,
                status,owner,space_id,source_grounding,is_latest,supersedes,relation)
            VALUES('mem_keep','旧题','旧正文','fact',0.5,'','lib-distill:a.md','2026-01-01T00:00:00Z',
                'superseded','agent','spaceA','出处甲',0,'mem_k','replaces');").unwrap();
        // payload 不带出处：对端原值保留
        let r = push("tok_member", serde_json::json!({"events": [{
            "event_id": "l2b_e1", "space_id": "spaceA", "object_type": "memory",
            "object_id": "mem_keep", "op": "upsert", "base_revision": 0, "revision": 1,
            "payload": {"title": "新题", "content": "新正文", "type": "lesson", "labels": "同步"}}]})).await;
        assert_eq!(r["results"][0]["status"], "accepted", "{r}");
        let (title, content, sref, created, grounding, status, owner, latest, supersedes, relation): (
            String, String, String, String, String, String, String, i64, String, String) = m.query_row(
            "SELECT title,content,source_ref,created_at,source_grounding,status,owner,is_latest,supersedes,relation
                FROM memories WHERE id='mem_keep'", [],
                |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?, x.get(3)?, x.get(4)?, x.get(5)?,
                        x.get(6)?, x.get(7)?, x.get(8)?, x.get(9)?))).unwrap();
        assert_eq!((title.as_str(), content.as_str()), ("新题", "新正文"), "携带的列更新");
        assert_eq!((sref.as_str(), created.as_str(), grounding.as_str(), owner.as_str()),
            ("lib-distill:a.md", "2026-01-01T00:00:00Z", "出处甲", "agent"),
            "不携带的列保留原值（原先被整行替换清掉；归属不再被冲成 shared）");
        assert_eq!((status.as_str(), latest, supersedes.as_str(), relation.as_str()),
            ("active", 1, "", ""), "复活就复活彻底：取代关系的三个列随状态一起清干净");
        let n: i64 = m.query_row("SELECT COUNT(*) FROM memories WHERE id='mem_keep'", [], |x| x.get(0)).unwrap();
        assert_eq!(n, 1, "仍是同一行，不是删后重插");
        // 现行行可以带「新版指向旧版」的指针：同步更新不能抹掉（补审中-2）
        m.execute_batch("INSERT INTO memories(id,title,content,type,importance,labels,source_ref,created_at,
                status,owner,space_id,source_grounding,is_latest,supersedes,relation)
            VALUES('mem_cur','现行','正文','fact',0.5,'','','2026-01-02','active','agent','spaceA','',1,'mem_old','replaces');
            INSERT INTO memories(id,title,content,type,importance,labels,source_ref,created_at,
                status,owner,space_id,source_grounding,is_latest,supersedes,relation)
            VALUES('mem_cur2','现行二','正文','fact',0.5,'','','2026-01-02','active','agent','spaceA','',NULL,'mem_old2','');")
            .unwrap();
        for id in ["mem_cur", "mem_cur2"] {
            let r = push("tok_member", serde_json::json!({"events": [{
                "event_id": format!("l2b_{id}"), "space_id": "spaceA", "object_type": "memory",
                "object_id": id, "op": "upsert", "base_revision": 0, "revision": 1,
                "payload": {"title": "现行", "content": "同步改过正文"}}]})).await;
            assert_eq!(r["results"][0]["status"], "accepted", "{r}");
            let (supersedes, latest): (String, Option<String>) = m.query_row(
                "SELECT COALESCE(supersedes,''), CAST(is_latest AS TEXT) FROM memories WHERE id=?", [id],
                |x| Ok((x.get(0)?, x.get(1)?))).unwrap();
            assert!(!supersedes.is_empty(), "现行行的取代指针要保留：{id}");
            assert!(latest.as_deref().unwrap_or("1") == "1", "仍是现行行：{id}");
        }
        // payload 带了出处：带到对端
        let r = push("tok_member", serde_json::json!({"events": [{
            "event_id": "l2b_e1b", "space_id": "spaceA", "object_type": "memory",
            "object_id": "mem_keep", "op": "upsert", "base_revision": 1, "revision": 2,
            "payload": {"title": "新题", "content": "第二版", "source_grounding": "提炼出口分类（置信度 0.95）"}}]})).await;
        assert_eq!(r["results"][0]["status"], "accepted", "{r}");
        let grounding: String = m.query_row("SELECT source_grounding FROM memories WHERE id='mem_keep'", [],
            |x| x.get(0)).unwrap();
        assert_eq!(grounding, "提炼出口分类（置信度 0.95）", "回填写的出处随同步带到对端");
        let r = push("tok_member", serde_json::json!({"events": [{
            "event_id": "l2b_e2", "space_id": "spaceA", "object_type": "memory",
            "object_id": "mem_fresh", "op": "upsert", "base_revision": 0, "revision": 1,
            "payload": {"title": "新行", "content": "正文"}}]})).await;
        assert_eq!(r["results"][0]["status"], "accepted", "{r}");
        let sref: String = m.query_row("SELECT source_ref FROM memories WHERE id='mem_fresh'", [],
            |x| x.get(0)).unwrap();
        assert_eq!(sref, "sync", "对端没有的新行照旧记同步来源");
    }

    /// 两端在同一基线上各改一次，第二条到达时本地版本恰等于事件版本——必须判冲突，
    /// 不能当成「旧口径的加一行」放行（否则第一条被静默覆盖）。
    #[tokio::test]
    async fn l2_concurrent_same_baseline_second_write_conflicts() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        pin_home("l2conc");
        init_sync_env();
        let k = Connection::open(kernel_db()).unwrap();
        let m = Connection::open(data_file("memory.db")).unwrap();
        k.execute("INSERT INTO memories(id,title,content,space_id,rev,status,origin)
             VALUES('mem_cb','基线','基线正文','spaceA',5,'active','desktop')", []).unwrap();
        let ev = |eid: &str, content: &str| serde_json::json!({"events": [{
            "event_id": eid, "space_id": "spaceA", "object_type": "memory",
            "object_id": "mem_cb", "op": "upsert", "base_revision": 5, "revision": 6,
            "payload": {"title": "基线", "content": content}}]});
        let r = push("tok_member", ev("l2c_a", "甲端的改动")).await;
        assert_eq!(r["results"][0]["status"], "accepted", "{r}");
        let r = push("tok_member", ev("l2c_b", "乙端的改动")).await;
        assert_eq!(r["results"][0]["status"], "conflict", "同基线的第二条改动必须判冲突: {r}");
        let (rev, content): (i64, String) = k.query_row(
            "SELECT rev,content FROM memories WHERE id='mem_cb'", [],
            |x| Ok((x.get(0)?, x.get(1)?))).unwrap();
        assert_eq!((rev, content.as_str()), (6, "甲端的改动"), "第一条不被静默覆盖");
        let flags: i64 = m.query_row("SELECT COUNT(*) FROM flags WHERE kind='sync_conflict'", [],
            |x| x.get(0)).unwrap();
        assert_eq!(flags, 1, "落冲突票");
    }

    /// blob id 白名单——绝对路径/斜杠/超长一律 400，blob 目录不泄露
    #[tokio::test]
    async fn blob_ids_with_paths_or_slashes_are_rejected() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = pin_home("blobid");
        std::fs::write(data_file("tokens.json"),
            serde_json::json!({"tok_up": {"user": "u3", "role": "member"}}).to_string()).unwrap();
        let h = auth_headers("tok_up");
        // 纯函数护栏：白名单 ^[A-Za-z0-9_-]{1,64}$
        assert!(blob_id_ok("abc_DEF-123"));
        assert!(!blob_id_ok(""), "空 id 拒绝");
        assert!(!blob_id_ok(".."), "穿越拒绝");
        assert!(!blob_id_ok("/abs"), "绝对路径拒绝");
        assert!(!blob_id_ok("a/b"), "斜杠拒绝");
        assert!(!blob_id_ok(&"a".repeat(65)), "超 64 位拒绝");
        assert!(blob_id_ok(&"a".repeat(64)));
        // init：恶意绝对路径 id → 400，且不写出 blob 目录
        // 恶意路径样例经 temp_dir 构造（去 /tmp 硬编码；仍带分隔符=白名单
        // ^[A-Za-z0-9_-]{1,64}$ 必拒，两平台同语义）
        let evil = std::env::temp_dir().join("st_t3_evil").to_string_lossy().into_owned();
        let resp = sync_blob_init_api(h.clone(), Json(serde_json::json!({
            "id": evil, "sha256": "a".repeat(64), "size": 1}))).await;
        assert_eq!(resp.status(), axum::http::StatusCode::BAD_REQUEST);
        assert!(!std::env::temp_dir().join("st_t3_evil.meta").exists(),
            "绝对路径 id 不得把 meta 写出 sync_blobs 目录");
        let resp = sync_blob_init_api(h.clone(), Json(serde_json::json!({
            "id": "sub/dir", "sha256": "a".repeat(64), "size": 1}))).await;
        assert_eq!(resp.status(), axum::http::StatusCode::BAD_REQUEST);
        let resp = sync_blob_init_api(h.clone(), Json(serde_json::json!({
            "id": "..", "sha256": "a".repeat(64), "size": 1}))).await;
        assert_eq!(resp.status(), axum::http::StatusCode::BAD_REQUEST);
        // 合法 id → 200，meta 落在 blob 目录内
        let resp = sync_blob_init_api(h.clone(), Json(serde_json::json!({
            "id": "ok_1-x", "sha256": "b".repeat(64), "size": 1}))).await;
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        assert!(home.join("sync_blobs").join("ok_1-x.meta").exists(), "合法 id meta 落在目录内");
        // chunk/complete/status 三处同口径
        let resp = sync_blob_chunk_api(h.clone(), axum::extract::Path(evil.clone()),
            axum::body::Bytes::from("xx")).await;
        assert_eq!(resp.status(), axum::http::StatusCode::BAD_REQUEST);
        let resp = sync_blob_complete_api(h.clone(), axum::extract::Path(evil.clone())).await;
        assert_eq!(resp.status(), axum::http::StatusCode::BAD_REQUEST);
        let resp = sync_blob_status_api(h.clone(), axum::extract::Path("a/b".to_string())).await;
        assert_eq!(resp.status(), axum::http::StatusCode::BAD_REQUEST);
    }
}
