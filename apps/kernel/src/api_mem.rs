//! 结构拆分（大文件治理）：自 lib.rs serve 体内按域迁出——纯结构搬移零行为
//! 变化。
use crate::*;
use axum::Json;
use crate::{Connection, Path};
use crate::llm::{llm_chat, extract_json};
// ═══ 审裁加固：持久化状态/对象版本快照/过期/审计/事务化/幂等 ═══
pub(crate) fn obj_version(conn: &Connection, id: &str) -> Option<String> {
    conn.query_row(
        "SELECT title,content,status,is_latest FROM memories WHERE id=?",
        [id], |r| {
            let t: String = r.get(0)?;
            let c: String = r.get(1)?;
            let st: String = r.get(2)?;
            let il: i64 = r.get(3)?;
            Ok(format!("{t}|{c}|{st}|{il}"))
        }).ok()
        .map(|raw| {
            // DefaultHasher 跨版本不保证稳定（util.rs:31 自述）——升级后
            // 旧票恒「对象已变化」，与 fnv1a64 口径分裂；统一换 fnv1a64（确定性跨运行）
            format!("{:016x}", fnv1a64(&raw))
        })
}

pub(crate) fn adj_effect(action: &str, keep: &str, a: &str, b: &str) -> String {
    if action == "keep_memory" {
        let other = if keep == a { b } else { a };
        return format!("{other} 标记 superseded/is_latest=0（不删除，recall 不再返回）");
    }
    if action == "keep_both_linked" {
        return "两条都保留为 latest，links 记录 confirms/challenges 关系，flags 关闭".into();
    }
    "互不相关：移除两者间 links，flags 关闭，均保持 active".into()
}

// adjudicate 建单叠加授权集闸——既有「两条须同空间」
// 校验之上，身份下（/api 直连身份 key 或 /mcp dispatch 注入 body.scope_spaces）另校验
// 该空间 ∈ 授权集（同空间但整对落在他人空间的原路径放行=标题经预览响应外泄）。
// root/本机（scope=None）保持原有行为（兼容锚）。
pub(crate) async fn adjudicate_preview_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let scope = write_scope_spaces(&headers, &uri, &body);
    let mem_a = body["mem_a"].as_str().unwrap_or_default().to_string();
    let mem_b = body["mem_b"].as_str().unwrap_or_default().to_string();
    let action = body["action"].as_str().unwrap_or_default().to_string();
    let note = body["note"].as_str().unwrap_or_default().to_string();
    let keep = body["keep"].as_str().unwrap_or_default().to_string();
    if mem_a.is_empty() || mem_a==mem_b || note.trim().is_empty() {
        return Json(crate::api_err::err_json(
            "INVALID_ADJUDICATION_INPUT",
            "two distinct memories and a note are required",
        ));
    }
    if !["keep_memory", "keep_both_linked", "mark_unrelated"].contains(&action.as_str()) {
        return Json(crate::api_err::err_json(
            "INVALID_ACTION",
            "action must be keep_memory, keep_both_linked, or mark_unrelated",
        ));
    }
    if action == "keep_memory" && keep != mem_a && keep != mem_b {
        return Json(crate::api_err::err_json(
            "KEEP_TARGET_REQUIRED",
            "keep_memory requires keep to match mem_a or mem_b",
        ));
    }
    // 计划落库段入 spawn_blocking。
    // 事务边界：无显式事务——adjudication_plans INSERT 与 adjudication_audit INSERT
    //（memory.db 同连接各自自动提交）+ links/flags 影响面只读；闭包内纯同步无 await。
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        let conn = mem_db();
        let spaces:Vec<String>=[&mem_a,&mem_b].iter().filter_map(|id|conn.query_row("SELECT space_id FROM memories WHERE id=?",[*id],|r|r.get(0)).inspect_err(qr_noise).ok()).collect();
        if spaces.len()!=2 || spaces[0]!=spaces[1] {return serde_json::json!({"ok":false,"error":"记忆不存在或跨空间"});}
        // 授权集闸——同空间校验通过后，整对空间还须 ∈ 身份授权集（root None 直过）
        if let Some(allowed) = &scope {
            if !allowed.iter().any(|s| s == &spaces[0]) {
                return serde_json::json!({"ok": false, "error": format!(
                    "跨空间写越权：mem_a/mem_b 属空间 {}，不在你的可访问空间（{}）",
                    spaces[0], allowed.join(","))});
            }
        }
        let get = |id: &str| -> Option<(String, String, String)> {
            conn.query_row("SELECT title,claim_status,content FROM memories WHERE id=?",
                [id], |r| Ok((r.get(0)?, r.get::<_,String>(1).unwrap_or_default(), r.get(2)?))).inspect_err(qr_noise).ok()
        };
        let (ta, ca, _ct) = match get(&mem_a) { Some(v) => v, None =>
            return serde_json::json!({"ok": false, "error": "记忆不存在"}) };
        let (tb, cb, _ct2) = match get(&mem_b) { Some(v) => v, None =>
            return serde_json::json!({"ok": false, "error": "记忆不存在"}) };
        let (va, vb) = (obj_version(&conn, &mem_a).unwrap_or_default(),
                        obj_version(&conn, &mem_b).unwrap_or_default());
        let plan_id = format!("plan_{}", &uuid_v4()[..10]);
        let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S+00:00").to_string();
        let expires = (chrono::Utc::now() + chrono::Duration::days(7))
            .format("%Y-%m-%dT%H:%M:%S+00:00").to_string();
        let action_col = if keep.is_empty() { action.clone() } else { format!("{action}:{keep}") };
        conn.execute(
            "INSERT INTO adjudication_plans(plan_id,mem_a,mem_b,action,note,created_at,status,ver_a,ver_b,expires_at,applied_result)
             VALUES(?,?,?,?,?,?, 'pending',?,?,?, '')",
            rusqlite::params![plan_id, mem_a, mem_b, action_col, note, now, va, vb, expires]).unwrap();
        conn.execute("INSERT INTO adjudication_audit(plan_id,event,detail,ts) VALUES(?,?,?,?)",
            rusqlite::params![plan_id, "preview",
                format!("{action} keep={keep} ver_a={va} ver_b={vb}"), now]).unwrap();
        let mut linked = vec![];
        if let Ok(mut st) = conn.prepare(
            "SELECT relation FROM links WHERE (src=? AND dst=?) OR (src=? AND dst=?)") {
            if let Ok(rows) = st.query_map([&mem_a, &mem_b, &mem_a, &mem_b], |r| r.get::<_,String>(0)) {
                for x in rows.filter_map(row_ok) { linked.push(x); }
            }
        }
        let mut open_flags = vec![];
        if let Ok(mut st) = conn.prepare(
            "SELECT id,mem_ids FROM flags WHERE status='open'") {
            if let Ok(rows) = st.query_map([], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?))) {
                for (id,raw) in rows.filter_map(row_ok) {
                    if let Ok(ids)=serde_json::from_str::<Vec<String>>(&raw) {if ids.len()==2 && ids.contains(&mem_a) && ids.contains(&mem_b) {open_flags.push(id);}}
                }
            }
        }
        serde_json::json!({"ok": true, "plan_id": plan_id, "action": action,
            "keep": if keep.is_empty() { serde_json::Value::Null } else { serde_json::json!(keep.clone()) },
            "a": {"id": mem_a, "title": ta, "claim": ca,"content":_ct},
            "b": {"id": mem_b, "title": tb, "claim": cb,"content":_ct2},
            "impact": {"links": linked, "open_flags": open_flags,
                       "note": adj_effect(&action, &keep, &mem_a, &mem_b)},
            "expires_at": expires})
    }).await
    .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("预览工作线程异常: {e}")}));
    Json(v)
}

// adjudicate_apply 执行前同校验授权集——校验点放在
// Immediate 事务锁内（与状态/对象版本重查同窗口），预览到执行之间记忆被移动空间的
// TOCTOU 竞态不可能滑过（预览单落他人空间、身份带票执行的原路径=跨空间写）。
// root/本机（scope=None）保持原有行为（兼容锚）。
pub(crate) async fn adjudicate_apply_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let scope = write_scope_spaces(&headers, &uri, &body);
    let plan_id = body["plan_id"].as_str().unwrap_or_default().to_string();
    // **显式事务 handler**——ATTACH 镜像 + Immediate 事务整体
    //（开→校验重查→memories/links/flags 写→plans/audit 收尾→COMMIT）搬进 spawn_blocking
    // 闭包，事务不跨 await（异步并发约束 红线）。事务边界：tx 内=本库 memories 双
    // UPDATE + kernel_mirror.memories 双 UPDATE + links DELETE/INSERT + flags 批量
    // resolved + plans applied + audit apply 行；tx 外=前置校验读 + 提交后 L2 audit
    //（memory.db 单行自动提交）。闭包纯同步，join .await 在 COMMIT 之后。
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        let mut conn = mem_db();
        let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S+00:00").to_string();
        let row = conn.query_row(
            "SELECT status, mem_a, mem_b, action, note, created_at, ver_a, ver_b, expires_at, applied_result
             FROM adjudication_plans WHERE plan_id=?", [&plan_id], |r| Ok((
                r.get::<_,String>(0)?, r.get::<_,String>(1)?, r.get::<_,String>(2)?,
                r.get::<_,String>(3)?, r.get::<_,String>(4)?, r.get::<_,String>(5)?,
                r.get::<_,String>(6)?, r.get::<_,String>(7)?, r.get::<_,String>(8)?,
                r.get::<_,String>(9)?)));
        let (status, mem_a, mem_b, action_col, note, _created, ver_a, ver_b, expires_at, applied_result) =
            match row { Ok(v) => v, Err(_) =>
                return serde_json::json!({"ok": false,
                    "error": format!("计划 {plan_id} 不存在")}) };
        if status == "applied" {
            return serde_json::json!({"ok": true, "already": true,
                "result": serde_json::from_str::<serde_json::Value>(&applied_result)
                    .unwrap_or(serde_json::json!({}))});
        }
        // 二批：统一审阅流弃置的计划是终态，不可再应用
        if status == "dismissed" {
            return serde_json::json!({"ok": false, "error": "计划已弃置（dismissed 终态），请重新预览生成新计划"});
        }
        if status == "expired" || (!expires_at.is_empty() && expires_at.as_str() < now.as_str()) {
            let _ = conn.execute("UPDATE adjudication_plans SET status='expired' WHERE plan_id=?",
                                 [&plan_id]);
            let _ = conn.execute("INSERT INTO adjudication_audit(plan_id,event,detail,ts) VALUES(?,?,?,?)",
                                 rusqlite::params![plan_id, "expired", "", now]);
            return serde_json::json!({"ok": false, "error": "计划已过期，请重新预览"});
        }
        let (va_now, vb_now) = (obj_version(&conn, &mem_a).unwrap_or_default(),
                                obj_version(&conn, &mem_b).unwrap_or_default());
        if (!ver_a.is_empty() && va_now != ver_a) || (!ver_b.is_empty() && vb_now != ver_b) {
            return serde_json::json!({"ok": false, "error": "对象已变化，请重新预览"});
        }
        let (action, keep) = match action_col.split_once(':') {
            Some((a, k)) => (a.to_string(), k.to_string()),
            None => (action_col.clone(), String::new()),
        };
        if let Err(e)=conn.execute("ATTACH DATABASE ? AS kernel_mirror",[kernel_db()]) {return serde_json::json!({"ok":false,"error":e.to_string()});}
        let tx = match conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) { Ok(t) => t, Err(e) =>
            return serde_json::json!({"ok": false, "error": e.to_string()}) };
        let locked_status:String=tx.query_row("SELECT status FROM adjudication_plans WHERE plan_id=?",[&plan_id],|r|r.get(0)).unwrap_or_default();
        if locked_status!="pending" || obj_version(&tx,&mem_a).unwrap_or_default()!=ver_a || obj_version(&tx,&mem_b).unwrap_or_default()!=ver_b {
            return serde_json::json!({"ok":false,"error":"计划或对象已变化，请刷新并重新预览"});
        }
        // 授权集闸（tx 锁内重查——防预览→执行窗口的 TOCTOU；root None 直过）。
        // 记忆已删（查无行）得空串必不在授权集=拒（对象已变化的保守处置，与版本闸同向）
        if let Some(allowed) = &scope {
            for (what, mid) in [("mem_a", &mem_a), ("mem_b", &mem_b)] {
                let s: String = tx.query_row(
                    "SELECT COALESCE(space_id,'default') FROM memories WHERE id=?", [mid],
                    |r| r.get(0)).unwrap_or_default();
                if !allowed.iter().any(|x| x == &s) {
                    return serde_json::json!({"ok": false, "error": format!(
                        "跨空间写越权：{what} {mid} 属空间 {s}，不在你的可访问空间（{}）",
                        allowed.join(","))});
                }
            }
        }
        let mut resolved_flags: Vec<String> = vec![];
        let exec = (|| -> Result<(), rusqlite::Error> {
            if action == "keep_memory" {
                let other = if keep == mem_a { mem_b.clone() } else { mem_a.clone() };
                tx.execute("UPDATE memories SET status='superseded',is_latest=0,supersedes=?,relation='replaces' WHERE id=?",
                           rusqlite::params![keep, other])?;
                tx.execute("UPDATE memories SET is_latest=1,supersedes='' WHERE id=?",
                           [&keep])?;
                tx.execute("UPDATE kernel_mirror.memories SET status='superseded' WHERE id=?",[&other])?;
                tx.execute("UPDATE kernel_mirror.memories SET status='active' WHERE id=?",[&keep])?;
                tx.execute("DELETE FROM links WHERE (src=? AND dst=?) OR (src=? AND dst=?)",
                           rusqlite::params![mem_a, mem_b, mem_b, mem_a])?;
            } else if action == "keep_both_linked" {
                let rel = if note.contains("矛盾") || note.contains("冲突") { "challenges" } else { "confirms" };
                tx.execute("INSERT OR REPLACE INTO links(src,dst,relation,created_at,status,confidence) VALUES(?,?,?,?,'active',1.0)",
                           rusqlite::params![mem_a, mem_b, rel, now])?;
                tx.execute("UPDATE memories SET is_latest=1 WHERE id IN (?,?)",
                           [&mem_a, &mem_b])?;
            } else {
                tx.execute("DELETE FROM links WHERE (src=? AND dst=?) OR (src=? AND dst=?)",
                           rusqlite::params![mem_a, mem_b, mem_b, mem_a])?;
            }
            {
                let mut st = tx.prepare("SELECT id,mem_ids FROM flags WHERE status='open'")?;
                let rows = st.query_map([], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?)))?;
                for row in rows {
                    let (fid,raw)=row?;
                    if let Ok(ids)=serde_json::from_str::<Vec<String>>(&raw) {if ids.len()==2 && ids.contains(&mem_a) && ids.contains(&mem_b) {resolved_flags.push(fid);}}
                }
            }
            for fid in &resolved_flags {
                tx.execute("UPDATE flags SET status='resolved' WHERE id=?", [fid])?;
            }
            Ok(())
        })();
        if let Err(e) = exec {
            return serde_json::json!({"ok": false, "error": format!("执行回滚: {e}")});
        }
        let result = serde_json::json!({"applied": action, "keep": keep,
            "resolved_flags": resolved_flags, "note": note});
        if let Err(e) = tx.execute("UPDATE adjudication_plans SET status='applied', applied_result=? WHERE plan_id=?",
            rusqlite::params![result.to_string(), plan_id]) {
            return serde_json::json!({"ok": false, "error": e.to_string()});
        }
        if let Err(e) = tx.execute("INSERT INTO adjudication_audit(plan_id,event,detail,ts) VALUES(?,?,?,?)",
            rusqlite::params![plan_id, "apply", result.to_string(), now]) {
            return serde_json::json!({"ok": false, "error": e.to_string()});
        }
        if let Err(e) = tx.commit() {
            return serde_json::json!({"ok": false, "error": e.to_string()});
        }
        // L2 操作审计：裁决计划执行（resolved_flags 只记数量）——COMMIT 后单行自动提交
        audit("memory.adjudicate_apply", &plan_id, &serde_json::json!(
            {"action": result["applied"], "keep": result["keep"],
             "resolved_flags": result["resolved_flags"].as_array().map(|a| a.len()).unwrap_or(0)}).to_string());
        serde_json::json!({"ok": true, "already": false, "result": result})
    }).await
    .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("裁决执行工作线程异常: {e}")}));
    Json(v)
}


// ═══ 实体合并/归档：预览-应用双阶段 + 候选建议（不自动执行）═══
pub(crate) async fn entity_merge_candidates_api() -> Json<serde_json::Value> {
    // 候选建议：同名（大小写/空白差异）或包含关系的高计数实体对；仅建议不执行
    let conn = Connection::open(&kernel_db()).unwrap();
    let mut st2 = conn.prepare(
        "SELECT lower(trim(name)), COUNT(*) n, MIN(trim(name)), GROUP_CONCAT(trim(name),'|')
         FROM kg_entities WHERE archived=0 GROUP BY lower(trim(name)) HAVING n>1
         ORDER BY n DESC LIMIT 10").unwrap();
    let mut cands: Vec<serde_json::Value> = st2.query_map([], |r| {
        Ok(serde_json::json!({"variants": r.get::<_,String>(3)?, "rows": r.get::<_,i64>(1)?}))
    }).unwrap().flatten().collect();
    // 包含关系候选（高频实体名互为前缀/后缀）：抽样示意
    let mut st3 = conn.prepare(
        "SELECT a.name, b.name, a.count FROM entities a JOIN entities b
         ON a.name != b.name AND (a.name LIKE '%'||b.name||'%' OR b.name LIKE '%'||a.name||'%')
         WHERE a.count > 2 AND b.count > 2 LIMIT 5").unwrap();
    if let Ok(rows) = st3.query_map([], |r| {
        Ok(serde_json::json!({"a": r.get::<_,String>(0)?, "b": r.get::<_,String>(1)?,
            "count": r.get::<_,i64>(2)?, "kind": "containment"}))
    }) { for x in rows.filter_map(row_ok) { cands.push(x); } }
    Json(serde_json::json!({"candidates": cands, "note": "候选不自动执行，仅提示"}))
}

pub(crate) async fn entity_merge_preview_api(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let from = body["from"].as_str().unwrap_or_default().trim().to_string();
    let to = body["to"].as_str().unwrap_or_default().trim().to_string();
    if from.is_empty() || to.is_empty() || from == to {
        return Json(crate::api_err::err_json(
            "INVALID_MERGE_TARGET",
            "from and to are required and must be different",
        ));
    }
    // 计划落库段入 spawn_blocking。
    // 事务边界：无显式事务——entity_merge_plans INSERT+UPDATE journal（kernel.db 各自
    // 自动提交）+ 影响面只读；闭包内纯同步无 await。
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        let conn = Connection::open(&kernel_db()).unwrap();
        let cnt = |sql: &str| -> i64 { conn.query_row(sql, [&from], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0) };
        if let Err(error) = governance::validate(&conn, &from, &to) {
            return serde_json::json!({"ok":false,"error":error});
        }
        let before = match governance::snapshot(&conn, &from, &to) { Ok(v)=>v, Err(error)=>return serde_json::json!({"ok":false,"error":error}) };
        let rel_as_a: i64 = conn.query_row("SELECT COUNT(*) FROM kg_relations WHERE a=?", [&from], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
        let rel_as_b: i64 = conn.query_row("SELECT COUNT(*) FROM kg_relations WHERE b=?", [&from], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
        let self_would: i64 = conn.query_row(
            "SELECT COUNT(*) FROM kg_relations WHERE a=? AND b=?", [&from, &to], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
        let cooccur_n: i64 = conn.query_row(
            "SELECT (SELECT COUNT(*) FROM cooccur WHERE a=?) + (SELECT COUNT(*) FROM cooccur WHERE b=?)",
            [&from, &from], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
        let plan_id = format!("merge_{}", &uuid_v4()[..10]);
        let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S+00:00").to_string();
        let expires = (chrono::Utc::now() + chrono::Duration::days(7))
            .format("%Y-%m-%dT%H:%M:%S+00:00").to_string();
        conn.execute("INSERT INTO entity_merge_plans(plan_id,from_name,to_name,status,created_at,expires_at) VALUES(?,?,?,'pending',?,?)",
            rusqlite::params![plan_id, from, to, now, expires]).unwrap();
        conn.execute("UPDATE entity_merge_plans SET journal=? WHERE plan_id=?", rusqlite::params![serde_json::json!({"before":before}).to_string(),plan_id]).unwrap();
        serde_json::json!({"ok": true, "plan_id": plan_id, "from": from, "to": to,
            "impact": {"kg_relations_as_a": rel_as_a, "kg_relations_as_b": rel_as_b,
                       "self_loop_would": self_would, "cooccur_rows": cooccur_n,
                       "entities_row": cnt("SELECT COUNT(*) FROM entities WHERE name=?")},
            "expires_at": expires})
    }).await
    .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("合并预览工作线程异常: {e}")}));
    Json(v)
}

pub(crate) async fn entity_merge_apply_api(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let plan_id = body["plan_id"].as_str().unwrap_or_default().to_string();
    // **显式事务 handler**——Immediate 事务整体（开→状态重查→
    // validate→快照比对→governance:merge→journal 收尾→COMMIT）搬进 spawn_blocking
    // 闭包，事务不跨 await（异步并发约束 红线）。事务边界：tx 内=entity_merge_plans
    // 状态/journal 写 + governance:merge 的 kg_relations/kg_entities 重定向写；
    // tx 外=前置计划读取/过期收尾（各自自动提交）。闭包纯同步，join .await 在 COMMIT 后。
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        let mut conn = Connection::open(&kernel_db()).unwrap();
        let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S+00:00").to_string();
        let row = conn.query_row(
            "SELECT status, from_name, to_name, expires_at, applied_result FROM entity_merge_plans WHERE plan_id=?",
            [&plan_id], |r| Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?, r.get::<_,String>(2)?,
                r.get::<_,String>(3)?, r.get::<_,String>(4)?)));
        let (status, from, to, expires_at, applied_result) = match row { Ok(v) => v, Err(_) =>
            return serde_json::json!({"ok": false, "error": format!("计划 {plan_id} 不存在")}) };
        if status == "applied" {
            return serde_json::json!({"ok": true, "already": true,
                "result": serde_json::from_str::<serde_json::Value>(&applied_result)
                    .unwrap_or(serde_json::json!({}))});
        }
        if status == "expired" || (!expires_at.is_empty() && expires_at.as_str() < now.as_str()) {
            let _ = conn.execute("UPDATE entity_merge_plans SET status='expired' WHERE plan_id=?", [&plan_id]);
            return serde_json::json!({"ok": false, "error": "计划已过期，请重新预览"});
        }
        let tx = match conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) { Ok(t) => t, Err(e) =>
            return serde_json::json!({"ok": false, "error": e.to_string()}) };
        let exec = (|| -> Result<i64, String> {
            let current_status:String=tx.query_row("SELECT status FROM entity_merge_plans WHERE plan_id=?",[&plan_id],|r|r.get(0)).map_err(|e|e.to_string())?;
            if current_status!="pending" {return Err("计划状态已变化，请刷新".into())}
            governance::validate(&tx,&from,&to)?;
            let raw:String=tx.query_row("SELECT journal FROM entity_merge_plans WHERE plan_id=?",[&plan_id],|r|r.get(0)).map_err(|e|e.to_string())?;
            let mut journal:serde_json::Value=serde_json::from_str(&raw).map_err(|_|"旧计划缺少快照，请重新预览")?;
            if governance::snapshot(&tx,&from,&to)? != journal["before"] {return Err("预览后对象已变化，请重新预览".into())}
            governance::merge(&tx,&from,&to)?;
            journal["after"]=governance::snapshot(&tx,&from,&to)?;
            tx.execute("UPDATE entity_merge_plans SET journal=? WHERE plan_id=?",rusqlite::params![journal.to_string(),plan_id]).map_err(|e|e.to_string())?;
            Ok(journal["before"]["kg_relations"]["rows"].as_array().map(|a|a.len()).unwrap_or(0) as i64)
        })();
        let affected = match exec { Ok(n) => n, Err(e) =>
            return serde_json::json!({"ok": false, "error": format!("执行回滚: {e}")}) };
        let result = serde_json::json!({"merged": from, "into": to, "redirected_rows": affected});
        if let Err(e) = tx.execute("UPDATE entity_merge_plans SET status='applied', applied_result=? WHERE plan_id=?",
            rusqlite::params![result.to_string(), plan_id]) {
            return serde_json::json!({"ok": false, "error": e.to_string()});
        }
        if let Err(e) = tx.commit() {
            return serde_json::json!({"ok": false, "error": e.to_string()});
        }
        // CF-1：合并落地后入队既有 entities_rebuild 队列任务——
        // 派生 entities/cooccur 不刷新则人工归一要等下次偶然重建；且 merge 目标为存量
        // 日期形态实体名时可复活日期行、绕过 的日期准入过滤重算。对齐
        // adjudicate evt_apply 先例（adjudicate.rs CF-1）：queue_conn+queue_add_insert
        // 与 queue_add_api 同核心；COMMIT 后执行且失败不回滚合并（merged_into 已落地，
        // 重建可由 refresh_kernel 等周期任务兜底），warn 留痕。already 重放（幂等回查）
        // 不入队——原 apply 已入队过。
        if let Some(kc) = queue_conn() {
            if let Err(e) = queue_add_insert(&kc, "entities_rebuild",
                "实体合并执行后派生层重建（entities/cooccur 刷新）", "[\"entities_rebuild\"]") {
                log_event("warn", "queue",
                    &format!("entity_merge_apply 后 entities_rebuild 入队失败（待周期任务兜底）: {e}"));
            }
        }
        serde_json::json!({"ok": true, "already": false, "result": result})
    }).await
    .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("合并执行工作线程异常: {e}")}));
    Json(v)
}

pub(crate) async fn entity_merge_restore_api(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    // **显式事务 handler**——Immediate 事务整体（开→计划读取→
    // 状态校验→快照比对→governance:restore→状态改 restored→COMMIT）搬进
    // spawn_blocking 闭包，事务不跨 await（异步并发约束 红线）。事务边界：tx 内=
    // kg 侧恢复写 + entity_merge_plans 状态写；失败 ROLLBACK（conn Drop 兜底）。
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        // 返回值 bool=本次调用是否真实执行了恢复（status=restored 的幂等重放返回 false，
        // 不触发入队——原恢复已入队过）
        let result=(|| -> Result<bool,String> {
            let id=body["plan_id"].as_str().ok_or("plan_id 必填")?;
            let mut conn=Connection::open(kernel_db()).map_err(|e|e.to_string())?;
            let tx=conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(|e|e.to_string())?;
            let (status,from,to,raw):(String,String,String,String)=tx.query_row("SELECT status,from_name,to_name,journal FROM entity_merge_plans WHERE plan_id=?",[id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).map_err(|_|"计划不存在")?;
            if status=="restored" {return Ok(false)}
            if status!="applied" {return Err("仅已执行计划可恢复".into())}
            let journal:serde_json::Value=serde_json::from_str(&raw).map_err(|_|"旧计划没有恢复快照")?;
            if governance::snapshot(&tx,&from,&to)?!=journal["after"] {return Err("合并后对象已变化，禁止覆盖，请人工复核".into())}
            governance::restore(&tx,&from,&to,&journal["before"])?;
            tx.execute("UPDATE entity_merge_plans SET status='restored' WHERE plan_id=?",[id]).map_err(|e|e.to_string())?;
            tx.commit().map_err(|e|e.to_string())?;
            Ok(true)
        })();
        let fresh = match result {Ok(f)=>f,Err(error)=>return serde_json::json!({"ok":false,"error":error})};
        // CF-1：恢复把 from/to 邻接行写回 kg/entities/cooccur——派生层
        // 同样须重建，否则图谱页停留合并后状态。对齐 adjudicate evt_apply 先例：COMMIT 后
        // 入队，失败不回滚恢复（状态已落地，重建可由 refresh_kernel 等周期任务兜底），warn 留痕。
        if fresh {
            if let Some(kc) = queue_conn() {
                if let Err(e) = queue_add_insert(&kc, "entities_rebuild",
                    "实体合并恢复后派生层重建（entities/cooccur 刷新）", "[\"entities_rebuild\"]") {
                    log_event("warn", "queue",
                        &format!("entity_merge_restore 后 entities_rebuild 入队失败（待周期任务兜底）: {e}"));
                }
            }
        }
        serde_json::json!({"ok":true})
    }).await
    .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("合并恢复工作线程异常: {e}")}));
    Json(v)
}

// ═══ 记忆操作四端点（artifact_save/claim_review/memory_link/pending_resolve）═══

pub(crate) async fn claim_review_api(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let mid = body["id"].as_str().unwrap_or_default().to_string();
    let status = body["status"].as_str().unwrap_or_default().to_string();
    let grounding = check_grounding(&status,
        body["grounding"].as_str().unwrap_or_default());
    let Ok(grounding) = grounding else {
        return Json(crate::api_err::err_json(
            "INVALID_GROUNDING",
            grounding.unwrap_err(),
        ));
    };
    // 写段入 spawn_blocking。
    // 事务边界：无显式事务——memories 单条 UPDATE + L2 audit 单行 INSERT（均 memory.db
    // 各自自动提交）；闭包内纯同步无 await。
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        let conn = mem_db();
        let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S+00:00").to_string();
        let n = if status == "asserted" {
            conn.execute("UPDATE memories SET claim_status=?, last_confirmed=?, source_grounding=? WHERE id=?",
                         rusqlite::params![status, now, grounding, mid]).unwrap()
        } else if status == "corroborated" && !grounding.is_empty() {
            conn.execute("UPDATE memories SET claim_status=?, source_grounding=? WHERE id=?",
                         rusqlite::params![status, grounding, mid]).unwrap()
        } else {
            // 降回其他状态保留历史 grounding（留痕不抹除）
            conn.execute("UPDATE memories SET claim_status=? WHERE id=?",
                         rusqlite::params![status, mid]).unwrap()
        };
        if n == 0 {
            return crate::api_err::err_json("MEMORY_NOT_FOUND", "memory not found");
        }
        // L2 操作审计：claim_review 提交
        audit("memory.claim_review", &mid, &serde_json::json!(
            {"status": status, "grounding": grounding}).to_string());
        serde_json::json!({"ok": true, "id": mid, "claim_status": status})
    }).await
    .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("评审提交工作线程异常: {e}")}));
    Json(v)
}

// ═══ （EXP ）：审阅中心批量确认——未验证已归类记忆列表 + 整批确认 ═══
// 单条确认走 claim_review_api（详情页）；这里给三千多条存量未验证记忆一个按类型/模块筛选后
// 整批确认的入口。改动记 memory_meta_ledger（与 T3 update_memory_meta_on 同表同行形态），
// 可用 meta_rollback 按批号回滚。

/// 列表每页缺省 / 上限
pub(crate) const T9_PAGE_DEFAULT: usize = 50;
pub(crate) const T9_PAGE_MAX: usize = 200;
/// 批量确认单次上限
pub(crate) const T9_BATCH_MAX: usize = 200;
/// 模块清单最多带回的条数
pub(crate) const T9_MODULES_MAX: usize = 50;

/// 解析批量确认入参（纯函数）：ids 非空、≤ 上限、无重复、非空串；依据走 check_grounding
///（asserted 语义：空则拒，截 500 字）。
pub(crate) fn parse_confirm_batch_body(p: &serde_json::Value) -> Result<(Vec<String>, String), String> {
    let raw = p.get("ids").and_then(|v| v.as_array()).ok_or("ids 须为数组")?;
    if raw.is_empty() { return Err("ids 不能为空".into()); }
    if raw.len() > T9_BATCH_MAX { return Err(format!("单批最多 {} 条，本次 {} 条", T9_BATCH_MAX, raw.len())); }
    let mut ids = Vec::with_capacity(raw.len());
    for v in raw {
        let id = v.as_str().map(str::trim).filter(|s| !s.is_empty())
            .ok_or("ids 须为非空字符串数组")?;
        if ids.iter().any(|x| x == id) { return Err(format!("ids 含重复：{id}")); }
        ids.push(id.to_string());
    }
    let grounding = check_grounding("asserted", p.get("grounding").and_then(|v| v.as_str()).unwrap_or_default())?;
    Ok((ids, grounding))
}

/// 内核镜像库的模块旁表 → (mem_id, module) 清单。只读打开；库/表不可用按无归属处理（列表照常）。
fn t9_module_map(kpath: &str) -> std::collections::HashMap<String, String> {
    let conn = match Connection::open_with_flags(kpath, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY) {
        Ok(c) => c, Err(_) => return Default::default(),
    };
    let Ok(mut st) = conn.prepare("SELECT mem_id, module FROM memory_modules") else { return Default::default() };
    st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map(|it| it.filter_map(row_ok).collect()).unwrap_or_default()
}

/// 未验证已归类记忆列表（核心函数，收 &Connection；两库两个连接、不 ATTACH）：
/// 真源库全量取行（active + unverified + 非 note）→ 空间可达性过滤 → by_type/modules 全量计数
/// → type/module 过滤 → total → 分页窗口；模块按 id 从旁表补，无归属为 null。
/// 空间口径同 flags_api 读面：授权空间内的行可见，shared 空间全员可读；scope=None 全库。
pub(crate) fn unverified_list_on(mconn: &Connection, kpath: &str, mtype: Option<&str>, module: Option<&str>,
    scope: Option<&[String]>, limit: usize, offset: usize) -> serde_json::Value {
    let mut st = mconn.prepare(
        "SELECT COALESCE(id,''),COALESCE(title,''),COALESCE(type,''),COALESCE(importance,0.5), \
                COALESCE(created_at,''),COALESCE(source_ref,''),COALESCE(space_id,'default') \
         FROM memories WHERE status='active' AND claim_status='unverified' AND type<>'note' \
         ORDER BY created_at DESC, id").unwrap();
    let all: Vec<(String, String, String, f64, String, String, String)> = st.query_map([], |r|
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))
        .unwrap().flatten().collect();
    let in_scope: Vec<_> = all.into_iter().filter(|row| match scope {
        None => true,
        Some(sc) => sc.iter().any(|s| s == &row.6) || space_sharing(mconn, &row.6) == "shared",
    }).collect();
    let modules = t9_module_map(kpath);
    let mut by_type = std::collections::BTreeMap::<String, u64>::new();
    let mut mod_count = std::collections::BTreeMap::<String, u64>::new();
    for row in &in_scope {
        *by_type.entry(row.2.clone()).or_default() += 1;
        if let Some(m) = modules.get(&row.0) { *mod_count.entry(m.clone()).or_default() += 1; }
    }
    let mut mods: Vec<(String, u64)> = mod_count.into_iter().collect();
    mods.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let filtered: Vec<_> = in_scope.into_iter()
        .filter(|row| mtype.map(|t| t == row.2).unwrap_or(true))
        .filter(|row| match module {
            None => true,
            Some(m) => modules.get(&row.0).map(|x| x == m).unwrap_or(false),
        }).collect();
    let total = filtered.len();
    let items: Vec<serde_json::Value> = filtered.into_iter().skip(offset).take(limit)
        .map(|(id, title, ty, imp, created, sref, _)| serde_json::json!({
            "id": id, "title": title, "type": ty, "importance": imp,
            "created_at": created, "source_ref": sref,
            "module": modules.get(&id).cloned().map(serde_json::Value::String).unwrap_or(serde_json::Value::Null),
        })).collect();
    serde_json::json!({"ok": true, "total": total, "items": items, "by_type": by_type,
        "modules": mods.iter().take(T9_MODULES_MAX)
            .map(|(m, n)| serde_json::json!({"module": m, "count": n})).collect::<Vec<_>>()})
}

/// GET /api/v2/review/unverified（维护者）：?type=&module=&limit=&offset=[&space=]。
/// 身份/空间闸照 flags_api：身份缺省=全部授权空间，显式 space 经 api_space_gate_multi；
/// root/本机不带 space=全库。limit 钳 1..=200（缺省 50），offset 缺省 0。
pub(crate) async fn review_unverified_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String,String>>)
    -> Json<serde_json::Value> {
    let scope: Option<Vec<String>> = match identity_principal_of(&headers, &uri) {
        Some(pr) => match api_space_gate_multi(
            q.get("space").map(|s| s.trim()).unwrap_or(""), &pr.spaces) {
            Ok(v) => Some(v),
            Err(e) => return Json(crate::api_err::err_json("SPACE_FORBIDDEN", e)),
        },
        None => q.get("space").map(|s| s.trim()).filter(|s| !s.is_empty())
            .map(|s| s.split(',').map(str::trim).filter(|x| !x.is_empty())
                .map(str::to_string).collect::<Vec<String>>()),
    };
    let mtype = q.get("type").map(|s| s.trim()).filter(|s| !s.is_empty()).map(str::to_string);
    let module = q.get("module").map(|s| s.trim()).filter(|s| !s.is_empty()).map(str::to_string);
    let limit = q.get("limit").and_then(|s| s.trim().parse::<usize>().ok())
        .map(|n| n.clamp(1, T9_PAGE_MAX)).unwrap_or(T9_PAGE_DEFAULT);
    let offset = q.get("offset").and_then(|s| s.trim().parse::<i64>().ok()).unwrap_or(0).max(0) as usize;
    // 事务边界：只读；两库各一条连接（镜像库只读打开），闭包内纯同步无 await
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        let conn = mem_db();
        unverified_list_on(&conn, &kernel_db(), mtype.as_deref(), module.as_deref(),
            scope.as_deref(), limit, offset)
    }).await
    .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("未验证列表工作线程异常: {e}")}));
    Json(v)
}

/// 批量确认的事务体：只改当前仍是 active+unverified 的记忆，其余进 skipped（带原因）。
/// 出处只在原值为空时写（非空保留，不入账）。每条改动写 memory_meta_ledger 一行
///（field=claim_status；写了出处再加一行 field=source_grounding），整批共用批号。
fn t9_confirm_tx(tx: &Connection, ids: &[String], grounding: &str, batch_id: &str, now: &str)
    -> Result<(usize, Vec<serde_json::Value>), String> {
    tx.execute_batch(&format!("CREATE TABLE IF NOT EXISTS memory_meta_ledger({})", crate::adjudicate::META_LEDGER_COLUMNS))
        .map_err(|e| format!("账本建表失败: {e}"))?;
    let ledger = |mid: &str, field: &str, old: &str, new: &str| -> Result<(), String> {
        tx.execute(
            "INSERT INTO memory_meta_ledger(id,mem_id,field,old_value,new_value,reason,batch_id,ts)
             VALUES(?,?,?,?,?,?,?,?)",
            rusqlite::params![format!("{batch_id}:{mid}:{field}"), mid, field, old, new,
                "api:review_confirm_batch", batch_id, now])
            .map(|_| ()).map_err(|e| format!("账本写入失败: {e}"))
    };
    let mut updated = 0usize;
    let mut skipped = Vec::<serde_json::Value>::new();
    for id in ids {
        let cur: Option<(String, String, String)> = rusqlite::OptionalExtension::optional(tx.query_row(
            "SELECT status, COALESCE(claim_status,''), COALESCE(source_grounding,'') FROM memories WHERE id=?",
            [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))))
            .map_err(|e| e.to_string())?;
        let skip = |why: String| serde_json::json!({"id": id, "reason": why});
        let Some((status, claim, ground)) = cur else { skipped.push(skip("记忆不存在".into())); continue; };
        if status != "active" { skipped.push(skip(format!("非活跃（status={status}）"))); continue; }
        if claim.as_str() != "unverified" { skipped.push(skip(format!("当前状态为 {claim}（非未验证）"))); continue; }
        // 条件更新：事务内已读，WHERE 条件兜住并发改动；出处空才写
        let write_ground = ground.trim().is_empty();
        let n = tx.execute(
            "UPDATE memories SET claim_status='asserted', last_confirmed=?, \
                    source_grounding=CASE WHEN TRIM(COALESCE(source_grounding,''))='' THEN ? ELSE source_grounding END \
             WHERE id=? AND status='active' AND claim_status='unverified'",
            rusqlite::params![now, grounding, id]).map_err(|e| format!("真相源写入失败: {e}"))?;
        if n == 0 { skipped.push(skip("处理期间状态已变化".into())); continue; }
        ledger(id, "claim_status", &claim, "asserted")?;
        if write_ground { ledger(id, "source_grounding", &ground, grounding)?; }
        updated += 1;
    }
    Ok((updated, skipped))
}

/// 批量确认（核心函数，收 &Connection；一个事务）：写作用域先整体判——含越权 id 整批拒绝、
/// 零写入（scope=Some 才校验，None=root/本机全权；写面从严不套 shared 读面例外）。
pub(crate) fn confirm_batch_on(conn: &Connection, ids: &[String], grounding: &str,
    scope: Option<&[String]>) -> serde_json::Value {
    if let Some(allowed) = scope {
        for id in ids {
            // 查不到的 id（不存在，或查询出错）同样整批拒绝：否则「越权整批拒、不存在只是跳过」
            // 成了存在性探针，校验在出错时也成了放行。文案不分「不存在」与「越权」。
            let Some(sp) = conn.query_row(
                "SELECT COALESCE(space_id,'default') FROM memories WHERE id=?", [id], |r| r.get::<_, String>(0)).ok() else {
                return serde_json::json!({"ok": false, "error": format!("含不可确认的记忆（不存在或不在授权空间内）：{id}")});
            };
            if write_scope_check(Some(allowed), &format!("记忆 {id}"), &sp).is_err() {
                return serde_json::json!({"ok": false, "error": format!("含不可确认的记忆（不存在或不在授权空间内）：{id}")});
            }
        }
    }
    let batch_id = format!("mm_{}", &uuid_v4()[..10]);
    let now = now_utc();
    let err = |e: String| serde_json::json!({"ok": false, "error": e});
    let tx = match conn.unchecked_transaction() { Ok(t) => t, Err(e) => return err(format!("事务开启失败: {e}")) };
    let (updated, skipped) = match t9_confirm_tx(&tx, ids, grounding, &batch_id, &now) {
        Ok(v) => v,
        Err(e) => return err(format!("批量确认失败，已整批回滚：{e}")),
    };
    // L2 操作审计：与改动同事务（只存批号与计数）
    audit_on(&tx, "app", "memory.claim_review_batch", &batch_id, &serde_json::json!(
        {"total": ids.len(), "updated": updated, "skipped": skipped.len(), "grounding": grounding}).to_string());
    if let Err(e) = tx.commit() { return err(format!("批量确认提交失败，已整批回滚：{e}")); }
    serde_json::json!({"ok": true, "updated": updated, "batch_id": batch_id, "skipped": skipped})
}

/// POST /api/v2/review/confirm_batch（维护者）：body {ids:[...], grounding:"一句话依据"}。
/// 入参不合法 / 含越权 id → ok:false（零写入）。写作用域照 memory_link_api（write_scope_spaces）。
pub(crate) async fn review_confirm_batch_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let (ids, grounding) = match parse_confirm_batch_body(&body) {
        Ok(v) => v,
        Err(e) => return Json(serde_json::json!({"ok": false, "error": e})),
    };
    let scope = write_scope_spaces(&headers, &uri, &body);
    // 事务边界：显式事务——账本建表 + memories 逐条 UPDATE + 账本 INSERT + audit_log INSERT 同事务；
    // 闭包内纯同步无 await
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        confirm_batch_on(&mem_db(), &ids, &grounding, scope.as_deref())
    }).await
    .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("批量确认工作线程异常: {e}")}));
    Json(v)
}

// src/dst 记忆空间须同在授权集（越界可读错误）——
// 黑盒观测表明editor 身份经 /mcp 跨空间建链成功（原工具描述自认「跨空间链接允许不做
// 校验」）。身份 key 直连经 identity_principal_of；/mcp 身份经 dispatch 注入
// body.scope_spaces（SCOPED 移入）；root/本机（None）不限（保持原有行为兼容锚）。
pub(crate) async fn memory_link_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    const RELS: &[&str] = &["supports", "challenges", "same_topic", "depends_on",
                            "generalizes", "example_of", "enriches", "confirms"];
    let src = body["src"].as_str().unwrap_or_default().to_string();
    let dst = body["dst"].as_str().unwrap_or_default().to_string();
    // 先标准化再校验（same-topic/same topic 等变体自动收敛）
    let relation = normalize_relation(body["relation"].as_str().unwrap_or_default());
    let confidence = body["confidence"].as_f64().unwrap_or(1.0);
    // （三席审计 P3-6）：confidence 越界拒收（原直入库，links 表可落 -1/2 等脏值）
    if !(0.0..=1.0).contains(&confidence) {
        return Json(crate::api_err::err_json(
            "INVALID_CONFIDENCE",
            "confidence must be between 0 and 1",
        ));
    }
    if !RELS.contains(&relation.as_str()) {
        return Json(crate::api_err::err_json(
            "INVALID_RELATION",
            format!("relation must be one of {}", RELS.join("/")),
        ));
    }
    let scope = write_scope_spaces(&headers, &uri, &body);
    // 写段入 spawn_blocking。
    // 事务边界：无显式事务——存在性 COUNT 读 + links INSERT OR REPLACE（memory.db
    // 各自自动提交）；闭包内纯同步无 await。
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        let conn = mem_db();
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM memories WHERE id IN (?,?)", [&src, &dst], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
        if n < 2 {
            return crate::api_err::err_json("MEMORY_NOT_FOUND", "src or dst memory not found");
        }
        // 写作用域守卫——src/dst 空间 ∈ 授权集（写面从严，不套用读面
        // shared 例外：shared 是「全员可读」，不赋予跨空间建链权）
        if let Some(allowed) = &scope {
            let sp = |id: &str| conn.query_row(
                "SELECT COALESCE(space_id,'default') FROM memories WHERE id=?", [id],
                |r| r.get::<_, String>(0)).unwrap_or_else(|_| "default".to_string());
            for (what, id) in [("src", &src), ("dst", &dst)] {
                let s = sp(id);
                if let Err(e) = write_scope_check(Some(allowed), &format!("{what} 记忆 {id}"), &s) {
                    return serde_json::json!({"ok": false, "error": e});
                }
            }
        }
        let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S+00:00").to_string();
        conn.execute("INSERT OR REPLACE INTO links(src,dst,relation,created_at,confidence,status) VALUES(?,?,?,?,?,'active')",
            rusqlite::params![src, dst, relation, now, confidence]).unwrap();
        serde_json::json!({"ok": true, "linked": format!("{src} --{relation}--> {dst}")})
    }).await
    .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("关系落库工作线程异常: {e}")}));
    Json(v)
}

// 图谱中心度——pagerank top N（真相源 entities.db）
pub(crate) async fn graph_centrality_api(axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String,String>>)
    -> Json<serde_json::Value> {
    let limit: usize = q.get("limit").and_then(|v| v.parse().ok()).unwrap_or(20).min(100);
    // 图谱真相源查询段（v8 单库化后为 kernel.db 开库+DDL+读）
    // 入 spawn_blocking；早退分支（kg_conn Err/pagerank 未刷新）在
    // 闭包内以返回值承接，形状逐字保留
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        let conn = match kg_conn() { Ok(c) => c, Err(e) => return serde_json::json!({"error": e}) };
        let has: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('kg_entities') WHERE name='pagerank'",
            [], |r| r.get(0)).unwrap_or(0);
        if has == 0 { return serde_json::json!({"items": [], "note": "pagerank 未刷新——先跑社区检测"}); }
        let rows: Vec<(String, String, f64)> = conn.prepare(
                "SELECT name, COALESCE(type,''), pagerank FROM kg_entities WHERE pagerank > 0 \
                 ORDER BY pagerank DESC LIMIT ?1")
            .and_then(|mut st| st.query_map([limit as i64], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, f64>(2)?))
            }).map(|it| it.filter_map(row_ok).collect()))
            .unwrap_or_default();
        let items: Vec<serde_json::Value> = rows.iter().map(|(n, t, p)| {
            serde_json::json!({"entity": n, "type": t, "pagerank": p})
        }).collect();
        serde_json::json!({"items": items, "count": items.len()})
    }).await
    .unwrap_or_else(|e| serde_json::json!({"error": format!("中心度工作线程异常: {e}")}));
    Json(v)
}

// ═══ （查询调用方归因）：query_log 利用率统计端点 ═══
// GET /api/query_stats?days=30：只读 query_log（kernel.db；ts 为 RFC3339 UTC，
// log_search_hits 同源同格式），按调用方（user 列，U3 起落非空标签）/按周（周一锚）/
// 按 kind 三维聚合。历史空串行原样进 by_user（键为空串），不迁移不改写。
// 身份可达面：不进 identity_api_allowed 白名单（auth.rs GET_EXACT），身份 key 默认拒。

/// days 解析（纯函数可测）：缺省 30，非法回落 30，钳制 1..=365
fn query_stats_days(raw: Option<&str>) -> i64 {
    let d = raw.and_then(|s| s.parse::<i64>().ok()).unwrap_or(30);
    d.clamp(1, 365)
}

/// 聚合核心（只读）：窗口 ts >= 起——RFC3339 字符串序即时序（log_search_hits 同格式）。
/// 周从周一起算（ISO 周一为一周之首）。kernel.db 打不开降级 JSON（ 先例）。
pub(crate) fn query_stats_core(days: i64) -> serde_json::Value {
    use chrono::Datelike;
    let start = (chrono::Utc::now() - chrono::Duration::days(days)).to_rfc3339();
    let Ok(conn) = Connection::open(kernel_db()) else {
        return serde_json::json!({"error": "kernel.db 不可用"});
    };
    let rows: Vec<(String, String, String)> = conn.prepare(
            "SELECT COALESCE(user,''), COALESCE(kind,''), ts FROM query_log WHERE ts >= ?1")
        .and_then(|mut st| st.query_map([&start], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        }).map(|it| it.filter_map(row_ok).collect()))
        .unwrap_or_default();
    let mut by_user: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut by_week: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut by_kind: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for (u, k, ts) in &rows {
        *by_user.entry(u.clone()).or_default() += 1;
        *by_kind.entry(k.clone()).or_default() += 1;
        // 周锚：RFC3339 前 10 位即日期 → 回退到本周周一
        if let Ok(d) = chrono::NaiveDate::parse_from_str(ts.get(0..10).unwrap_or(""), "%Y-%m-%d") {
            let monday = d - chrono::Duration::days(d.weekday().num_days_from_monday() as i64);
            *by_week.entry(monday.format("%Y-%m-%d").to_string()).or_default() += 1;
        }
    }
    // n 降序；并列按 key 升序（确定性输出，防哈希序抖动让前端断言闪跳）
    let rank_desc = |m: &std::collections::HashMap<String, usize>| -> Vec<(String, usize)> {
        let mut v: Vec<(String, usize)> = m.iter().map(|(k, n)| (k.clone(), *n)).collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        v
    };
    let mut weeks: Vec<(String, usize)> = by_week.into_iter().collect();
    weeks.sort(); // 按周升序（YYYY-MM-DD 字符串序即时序）
    serde_json::json!({
        "days": days, "total": rows.len(),
        "by_user": rank_desc(&by_user).into_iter()
            .map(|(u, n)| serde_json::json!({"user": u, "n": n})).collect::<Vec<_>>(),
        "by_week": weeks.into_iter()
            .map(|(w, n)| serde_json::json!({"week": w, "n": n})).collect::<Vec<_>>(),
        "by_kind": rank_desc(&by_kind).into_iter()
            .map(|(k, n)| serde_json::json!({"kind": k, "n": n})).collect::<Vec<_>>(),
    })
}

/// GET /api/query_stats?days=30：查询量三维统计（利用率票包的画像底座）
pub(crate) async fn query_stats_api(axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String,String>>)
    -> Json<serde_json::Value> {
    let days = query_stats_days(q.get("days").map(|s| s.as_str()));
    // 批先例（graph_centrality 同款）：只读统计段入 spawn_blocking——大窗口可能
    // 全表扫（query_log 无 ts 索引），不让出执行器阻塞其他请求
    let v = tokio::task::spawn_blocking(move || query_stats_core(days)).await
        .unwrap_or_else(|e| serde_json::json!({"error": format!("查询统计工作线程异常: {e}")}));
    Json(v)
}

// ═══ ：关系治理——suggest（AI 起草不落库， 红线同构）+ 存量标准化 ═══
// R4-（审计 评审，跨空间泄漏收口）：建议列表按 space 过滤。space 来源双通道
// （claims_check_api T5 同款）：/mcp 身份作用域经 SPACE_SCOPED 注入 body.space
// （mcp_tools space_gate 已校验白名单，工具归类接线属 票）；身份 key 直连经
// identity_principal_of + api_space_gate（未指定=注入首个授权空间，越权=拒）；
// root/本地不带 space=全库（兼容旧调用）。目标本体与候选集同受过滤——
// self_title 亦不外泄他空间。
pub(crate) async fn links_suggest_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    if !Path::new(&gguf_path()).exists() {
        return Json(serde_json::json!({"error": crate::MODEL_NOT_INSTALLED, "suggestions": []}));
    }
    let id = body["id"].as_str().unwrap_or_default().to_string();
    let top = body["top"].as_u64().unwrap_or(3).clamp(1, 10) as usize;
    if id.is_empty() {
        return Json(serde_json::json!({"error": "id 必填", "suggestions": []}));
    }
    let space = match identity_principal_of(&headers, &uri) {
        Some(pr) => match api_space_gate(body["space"].as_str().unwrap_or("").trim(), &pr.spaces) {
            Ok(s) => Some(s),
            Err(e) => return Json(serde_json::json!({"error": e, "suggestions": []})),
        },
        None => body["space"].as_str().map(|s| s.trim())
            .filter(|s| !s.is_empty()).map(String::from),
    };
    // 同族：kernel.db 打不开降级 JSON（原 expect panic 断连）
    // kernel/memory 双库扫描+向量近邻打分段入 spawn_blocking
    // 。模型守卫/身份空间闸留闭包外
    //（错误先行语义不变）；空间收口经显式 space 参数随闭包传参——load_mem_rows 无
    // thread_local 依赖（与检索族 SEARCH_SPACE_SCOPE 无关），闭包内外语义等价，
    // 无需重压守卫。响应字节形状逐字保留（含 kernel.db 不可用/目标缺失降级形态）。
    let r = tokio::task::spawn_blocking(move || -> serde_json::Value {
        // 同族：kernel.db 打不开降级 JSON（原 expect panic 断连）
        let kconn = match Connection::open(&kernel_db()) {
            Ok(c) => c,
            Err(_) => return serde_json::json!({"error": "kernel.db 不可用", "suggestions": []}),
        };
        let mconn = mem_db();
        // 已连接集合（双向）——建议只给未连接的
        let linked: std::collections::HashSet<String> = mconn.prepare(
                "SELECT dst FROM links WHERE src=?1 UNION SELECT src FROM links WHERE dst=?1")
            .and_then(|mut st| st.query_map([&id], |r| r.get::<_, String>(0))
                .map(|it| it.filter_map(row_ok).collect()))
            .unwrap_or_default();
        // 目标本体也须落在 space 内（否则 self_title 泄漏他空间标题）
        let Some((qv, self_title)) = (|| {
            let v: Option<(Vec<u8>, String)> = match &space {
                Some(sp) => kconn.query_row(
                    "SELECT vector, COALESCE(title,'') FROM memories WHERE id=? AND space_id=?",
                    rusqlite::params![id, sp], |r| Ok((r.get(0)?, r.get(1)?))).ok(),
                None => kconn.query_row(
                    "SELECT vector, COALESCE(title,'') FROM memories WHERE id=?",
                    [&id], |r| Ok((r.get(0)?, r.get(1)?))).ok(),
            };
            v.map(|(b, t)| (blob_to_vec(&b), t))
        })() else {
            return serde_json::json!({"error": "记忆不存在（或镜像无向量）", "suggestions": []});
        };
        let rows = load_mem_rows(&kconn, space.as_deref());
        let mut scored: Vec<(f32, &MemHitRow)> = rows.iter()
            .filter(|r| r.id != id && !linked.contains(&r.id))
            .map(|r| (cosine(&qv, &r.vector), r))
            .filter(|(s, _)| *s > 0.55)
            .collect();
        scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap());
        let sugg: Vec<serde_json::Value> = scored.iter().take(top).map(|(s, r)| {
            serde_json::json!({
                "mem_b": r.id, "title": r.title, "relation": "same_topic",
                "reason": format!("向量近邻（cosine {:.2}）——AI 起草，确认后走 memory_link 落库", s),
                "confidence": s,
            })
        }).collect();
        serde_json::json!({"id": id, "self_title": self_title, "suggestions": sugg,
            "note": "AI 起草不落库：人工确认后调用 memory_link"})
    }).await
    .unwrap_or_else(|e| serde_json::json!({"error": format!("关系建议工作线程异常: {e}"), "suggestions": []}));
    Json(r)
}

pub(crate) async fn links_normalize_api(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let apply = body["apply"].as_bool().unwrap_or(false);
    // 全表扫描+改名写段入 spawn_blocking。
    // 事务边界：无显式事务——逐条 UPDATE links（PK (src,dst,relation) 改名=删旧插新
    // 语义，memory.db 各自自动提交，幂等可重跑）；闭包内纯同步无 await。
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        let conn = mem_db();
        let rows: Vec<(String, String, String, String)> = conn.prepare(
                "SELECT src, dst, relation, COALESCE(relation,'') FROM links")
            .and_then(|mut st| st.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?, r.get::<_, String>(2)?))
            }).map(|it| it.filter_map(row_ok).collect()))
            .unwrap_or_default();
        let mut changes: Vec<serde_json::Value> = vec![];
        for (src, dst, rel, _) in &rows {
            let norm = normalize_relation(rel);
            if &norm != rel {
                changes.push(serde_json::json!({"src": src, "dst": dst, "from": rel, "to": norm}));
                if apply {
                    // PK 是 (src,dst,relation)——改名需删旧插新
                    let n = conn.execute(
                        "UPDATE links SET relation=?1 WHERE src=?2 AND dst=?3 AND relation=?4",
                        rusqlite::params![norm, src, dst, rel]).unwrap_or(0);
                    let _ = n;
                }
            }
        }
        serde_json::json!({"ok": true, "apply": apply, "changes": changes,
            "total": changes.len(), "note": if apply { "已应用" } else { "干跑——apply:true 才执行" }})
    }).await
    .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("关系标准化工作线程异常: {e}")}));
    Json(v)
}

// pending_resolve 两收口——
// ① 归属校验：accept/reject 前校验 pending 行 space_id ∈ 授权集（原路径身份可越权
// 删/转正他空间待确认项）；② 空间透传：accept 转正自 remember_core（恒落 default）
// 改走 remember_core_event_spaced 透传行 space_id——pending 表实有 space_id 列
// （agent.rs ensure_pending DDL NOT NULL DEFAULT 'default'，存量库 ALTER 兜底），
// 非 default 空间待确认项不再被拖回 default。
// source_ref 仍不透传（原 remember_core 口径，此处不扩行为）。root/本机（scope=None）
// 归属校验直过；转正落点自 default→行空间是规范任务 4 的直接要求（default 行为不变）。
pub(crate) async fn pending_resolve_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    Json(body): Json<serde_json::Value>) -> axum::response::Response {
    use axum::response::IntoResponse;
    let scope = write_scope_spaces(&headers, &uri, &body);
    let pid = body["id"].as_str().unwrap_or_default().to_string();
    let accept = body["accept"].as_bool().unwrap_or(false);
    // 整段同步写（kernel 开库→pending 读→拒删/转正链）入
    // spawn_blocking。事务边界：remember_core→remember_event_persist
    // 内 conn.transaction（kernel memories INSERT+outbox INSERT 同事务开/提交，）
    // 事务在闭包内纯同步执行；pending 行 DELETE 在转正成功后（各自自动提交）。
    // 嵌入器装载/锁（全局 OnceLock+Mutex，无 thread_local 依赖）闭包内同序获取。
    // 与 list_pending 同源：待确认唯一真相源是 kernel.db（旧 memory.db pending 为历史遗留，不再读）
    // kernel 直连补 busy_timeout（与 30s sync pump 写并发可 BUSY→panic）；
    // expect/unwrap 收敛为 ok:false JSON（axum 无 CatchPanic，panic=连接中断前端只见网络错）
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        let conn = Connection::open(&kernel_db()).ok()
            .and_then(|c| c.execute_batch("PRAGMA busy_timeout=5000;").map(|_| c).ok());
        let Some(conn) = conn else {
            return serde_json::json!({"ok": false, "error": "kernel.db 不可用"});
        };
        ensure_pending(&conn);
        let row = conn.query_row(
            "SELECT title,content,type,importance,source_ref,COALESCE(space_id,'default') FROM pending WHERE id=?",
            [&pid], |r| Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?,
                r.get::<_,String>(2)?, r.get::<_,f64>(3)?, r.get::<_,String>(4)?, r.get::<_,String>(5)?)));
        let (title, content, mtype, imp, src, pspace) = match row { Ok(v) => v, Err(_) =>
            // 审计修复：文案补有效 id 来源指引（原裸 "not found"，调用方无从自救）
            return serde_json::json!({"ok": false,
                "error": "not found——先调 list_pending_memories 取有效 id"}) };
        // 归属校验——待确认行空间 ∈ 授权集（root None 直过）
        if let Err(e) = write_scope_check(scope.as_deref(), "待确认条目", &pspace) {
            return serde_json::json!({"ok": false, "error": e});
        }
        if !accept {
            conn.execute("DELETE FROM pending WHERE id=?", [&pid]).ok();
            // WeKnora （萃取抑制指纹表）：拒绝语义入指纹表（只存 topic+指纹绝不存
            // 原文；落行自身空间，跨空间同文不受此指纹抑制）——同空间同内容不再被
            // 萃取提候选；TTL 窗内持久（forget/归档不清指纹）
            crate::agent::extraction_fp_write(&content, "rejected", &title, &pspace);
            return serde_json::json!({"ok": true, "action": "rejected"});
        }
        // T6.3: Skill discovery candidates promoted directly to memory.db `skills` without requiring GGUF embedder.
        if mtype == "skill" {
            if scope.is_some() {
                return serde_json::json!({
                    "ok": false,
                    "error": "skill approval requires owner/root privileges"
                });
            }
            let mconn = mem_db();
            return promote_pending_skill_on(&conn, &mconn, &pid, &title, &content, &src);
        }
        // 转正走 remember_core（重复检测/入库 kernel.db + memory.db 详单）；enriches 链接属 后续。
        // 模型缺失/转正失败时 pending 行必须保留（原 DELETE 在验模之前，
        // 失败即数据丢失——无模型机器上「采纳」一步踩中）——删行移到转正成功之后
        if !Path::new(&gguf_path()).exists() {
            return serde_json::json!({"ok": false, "error": "请先下载本地检索模型（待确认项已保留）"});
        }
        let mut guard = match shared_embedder().lock() {
            Ok(g) => g,
            Err(_) => return serde_json::json!({"ok": false, "error": "嵌入器锁中毒（待确认项已保留）"}),
        };
        if guard.is_none() {
            // 坏 gguf（存在但装载失败）→ ok:false 可读错误 + 行保留。
            // 原 load panic 断连且毒化全局嵌入器锁，一坏全坏
            match Embedder::load() {
                Ok(e) => *guard = Some(e),
                Err(e) => return serde_json::json!({"ok": false,
                    "error": format!("嵌入器装载失败（待确认项已保留）: {e}")}),
            }
        }
        // 转正走带空间写入链（remember_core_event_spaced 透传行 space_id）——
        // source_ref/event_date 保持原 remember_core 口径（""/""），此处只透传空间不扩行为。
        // owner='agent'——萃取转正来源者不可知（pending 行无来源者字段），与
        // agent-run 链显式 'agent' 同语义（；作者归因由显式 remember 的
        // author 参数表达）
        let r = remember_core_event_spaced(guard.as_mut().unwrap(), &content, &title, &mtype, imp, 1.0, "", "", &pspace, "agent");
        if r["ok"].as_bool().unwrap_or(false) {
            conn.execute("DELETE FROM pending WHERE id=?", [&pid]).ok();
            // WeKnora ：转正同入指纹表（transferred，落行自身空间）——转正后同
            // 空间同内容不再被萃取提候选（省钱口径如实：省被抑候选的分类/
            // 入库与 pending 人工负担，萃取主 LLM 调用在过滤之前不省）；仅成功后
            // 写（失败行保留待人工，不预记指纹）
            crate::agent::extraction_fp_write(&content, "transferred", &title, &pspace);
        }
        pending_accept_resp(&r, &src)
    }).await
    .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("待确认裁决工作线程异常: {e}")}));
    // （G-8②，）：查无此 id 200+ok:false 伪成功改 404——错误文案不变，
    // 闭包内 Value 通道在出口处按 error 前缀判型回填状态码（闭包多返回点最小侵入）。
    // 消费方核证：UI api.ts 404 分支同读 JSON error 字段（review.tsx catch 展示）、
    // st-cli post ≥400 die（非零退出+可读原因，原亦 die 仅换文案前缀）、MCP
    // call_kernel 404 走 not_found_reply 原样透传 error——三方零适配零破坏。
    let not_found = v.get("error").and_then(|e| e.as_str())
        .map_or(false, |s| s.starts_with("not found"));
    if not_found {
        return (axum::http::StatusCode::NOT_FOUND, Json(v)).into_response();
    }
    Json(v).into_response()
}

/// Promote an approved `type='skill'` row from `kernel.db:pending` into `memory.db:skills`
/// and enqueue a sync outbox event without requiring the local GGUF embedder.
pub(crate) fn promote_pending_skill_on(
    kconn: &Connection,
    mconn: &Connection,
    pid: &str,
    title: &str,
    content: &str,
    src: &str,
) -> serde_json::Value {
    let name: String = title.trim().chars().take(40).collect();
    let body = content.trim();
    if name.is_empty() || body.is_empty() {
        return serde_json::json!({"ok": false, "error": "skill name/body cannot be empty"});
    }
    let _ = mconn.execute_batch(
        "CREATE TABLE IF NOT EXISTS skills(id TEXT PRIMARY KEY, name TEXT, body TEXT, enabled INTEGER DEFAULT 1, created_at TEXT);"
    );
    let dup: i64 = mconn
        .query_row("SELECT COUNT(*) FROM skills WHERE LOWER(name)=LOWER(?)", [&name], |r| r.get(0))
        .unwrap_or(0);
    if dup > 0 {
        return serde_json::json!({
            "ok": false,
            "action": "duplicate",
            "reason": "duplicate",
            "error": format!("skill '{name}' already exists (pending row retained for explicit reject)"),
        });
    }
    let sid = format!("skill_{}", &uuid_v4()[..8]);
    let created = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S+00:00").to_string();
    if let Err(e) = mconn.execute(
        "INSERT INTO skills(id,name,body,enabled,created_at) VALUES(?,?,?,1,?)",
        rusqlite::params![sid, name, body, created],
    ) {
        return serde_json::json!({"ok": false, "error": format!("skill insert failed: {e}")});
    }
    let has_outbox: bool = kconn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='outbox')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if has_outbox {
        crate::enqueue_outbox(
            kconn,
            "default",
            "skill",
            &sid,
            "upsert",
            0,
            1,
            &serde_json::json!({"name": name, "body": body, "enabled": 1}),
        );
    }
    let pending_deleted = kconn.execute("DELETE FROM pending WHERE id=?", [pid]).is_ok();
    let mut resp = serde_json::json!({
        "ok": true,
        "action": "accepted",
        "kind": "skill",
        "id": sid,
        "name": name,
        "source_ref": src,
    });
    if !pending_deleted {
        resp["warning"] = serde_json::json!("skill inserted but pending row deletion failed");
    }
    resp
}

/// 审计修复【P2】：pending 采纳结果统一成形——ok:false 时 action 如实报
/// accept_failed（原恒 "accepted" 的失败矛盾口径），查重拒绝（reason=duplicate）
/// 顶层透传 reason，detail 原样携带 sim/existing 供调用方不挖嵌套即判因。
pub(crate) fn pending_accept_resp(r: &serde_json::Value, src: &str) -> serde_json::Value {
    if r["ok"].as_bool().unwrap_or(false) {
        return serde_json::json!({"ok": true, "action": "accepted", "detail": r, "source_ref": src});
    }
    let mut resp = serde_json::json!({"ok": false, "action": "accept_failed",
        "detail": r, "source_ref": src});
    if r["reason"].as_str() == Some("duplicate") {
        resp["reason"] = serde_json::json!("duplicate");
    }
    resp
}


// ═══ improve（反馈调权）+ forget_stale（主动遗忘规则移植）═══
// improve 是写面（importance 调权+反馈落库+flag 建立）
// 目标记忆空间 ∈ 授权集才放行（身份 key 直连经 identity_principal_of；/mcp 身份
// 经 dispatch 注入 body.scope_spaces）；root/本机（None）不变（兼容锚）。
/// 统计从最新一条有效评分起的连续无用次数（rating=0 的纯备注不打断连续性）
fn consecutive_dislikes(conn: &Connection, mid: &str) -> i64 {
    let ratings: Vec<i64> = conn.prepare(
        "SELECT rating FROM memory_feedback WHERE memory_id=? AND rating!=0 ORDER BY id DESC")
        .and_then(|mut st| st.query_map([mid], |r| r.get::<_, i64>(0))
            .map(|it| it.filter_map(row_ok).collect()))
        .unwrap_or_default();
    ratings.into_iter().take_while(|&r| r == -1).count() as i64
}

pub(crate) async fn improve_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let mid = body["id"].as_str().unwrap_or_default().to_string();
    let feedback = body["feedback"].as_str().unwrap_or_default().to_string();
    // （三席审计 P3-2a）：rating 非 {1,-1,0} 明确拒收（原 as_i64.unwrap_or(0) 把
    // 非法值静默按 0 处理，调用方误以为已打分）；缺省/显式 null 保持默认 0=仅记反馈
    let rating = match body.get("rating") {
        None | Some(serde_json::Value::Null) => 0i64,
        Some(v) => match v.as_i64() {
            Some(r) if r == 1 || r == -1 || r == 0 => r,
            _ => return Json(serde_json::json!({"ok": false, "error": "rating 须为 1|-1|0"})),
        },
    };
    let scope = write_scope_spaces(&headers, &uri, &body);
    // 写段两段式入 spawn_blocking——本 handler
    // 的 LLM 矛盾判定（llm_chat.await）位于两段同步写之间，段 A（反馈 INSERT +
    // importance UPDATE + 连续差评 flag）与段 B（矛盾 flag INSERT）各自整体进闭包，
    // .await 留闭包外。事务边界：无显式事务——原实现各语句即逐条自动提交（memory.db），
    // 两段拆分不改变事务语义（段间本就无原子性承诺）；闭包内纯同步无 await。
    let mid_a = mid.clone();
    let feedback_a = feedback.clone();
    let a = tokio::task::spawn_blocking(move || -> Result<(f64, f64, String), serde_json::Value> {
        let conn = mem_db();
        let m = conn.query_row(
            "SELECT importance, content, COALESCE(space_id,'default') FROM memories WHERE id=?", [&mid_a],
            |r| Ok((r.get::<_,f64>(0)?, r.get::<_,String>(1)?, r.get::<_,String>(2)?)));
        let (mut new_imp, content, mem_space) = match m { Ok(v) => v, Err(_) =>
            // （三席审计 P3-2b）：not found 补有效 id 来源指引（pending_resolve 同款口径）
            return Err(serde_json::json!({"ok": false,
                "error": "memory not found——先调 memories_recent 取有效 id"})) };
        // 目标记忆空间归属校验（写面从严，不套用读面 shared 例外）
        if let Err(e) = write_scope_check(scope.as_deref(), "目标记忆", &mem_space) {
            return Err(serde_json::json!({"ok": false, "error": e}));
        }
        let old_imp = new_imp;
        let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S+00:00").to_string();
        conn.execute_batch("CREATE TABLE IF NOT EXISTS memory_feedback(
            id INTEGER PRIMARY KEY AUTOINCREMENT, memory_id TEXT, rating INTEGER,
            feedback TEXT, created_at TEXT);").ok();
        conn.execute("INSERT INTO memory_feedback(memory_id,rating,feedback,created_at) VALUES(?,?,?,?)",
            rusqlite::params![mid_a, rating, feedback_a, now]).unwrap();
        // （G-11，）：调权结果 round 2 位再落库/回显——f64 加权尾差
        // （0.85-0.2=0.6499999999999999）曾原样入库+回显；round 后落库值=回显值单源。
        // 量级影响 <0.005（显示噪声级），对调权语义无实质改变。
        if rating == 1 {
            new_imp = ((new_imp + 0.15).min(1.0) * 100.0).round() / 100.0;
            conn.execute("UPDATE memories SET importance=? WHERE id=?",
                         rusqlite::params![new_imp, mid_a]).unwrap();
        } else if rating == -1 {
            new_imp = ((new_imp - 0.2).max(0.1) * 100.0).round() / 100.0;
            conn.execute("UPDATE memories SET importance=? WHERE id=?",
                         rusqlite::params![new_imp, mid_a]).unwrap();
            let dislikes = consecutive_dislikes(&conn, &mid_a);
            if dislikes >= 2 {
                let fid = format!("f_improve_{}", head_chars(&mid_a, 10));
                conn.execute("INSERT OR REPLACE INTO flags(id,kind,mem_ids,reason,status,created_at,expires_at) VALUES(?,?,?,?,?,?,?)",
                    rusqlite::params![fid, "outdated", serde_json::json!([mid_a]).to_string(),
                        format!("用户连续 {dislikes} 次标记无用，建议清理"), "open", now, now]).ok();
            }
        }
        Ok((new_imp, old_imp, content))
    }).await
    .unwrap_or_else(|e| Err(serde_json::json!({"ok": false,
        "error": format!("反馈调权工作线程异常: {e}")})));
    let (new_imp, old_imp, content) = match a { Ok(v) => v, Err(v) => return Json(v) };
    // 反馈含过时类关键词 → LLM 矛盾判定建 flag（LLM 不可用静默跳过，沿旧实现异常容忍语义）
    if ["过时", "旧了", "不对", "错了", "已改", "不再"].iter().any(|k| feedback.contains(k)) {
        let sys = crate::prompts::prompt_for_space(crate::prompts::CONFLICT_JUDGE_SYS, None, None);
        if let Ok(judge) = llm_chat(&sys,
            &format!("反馈：{feedback}\n旧知识：{}", head_chars(&content, 500)), 300).await {
            if let Ok(jv) = extract_json(&judge).ok_or(()) {
                if jv["conflict"].as_bool() == Some(true) {
                    let reason = jv["reason"].as_str().unwrap_or("").to_string();
                    let fid = format!("f_evolv_{}", head_chars(&mid, 10));
                    let mid_b = mid.clone();
                    // X4 段 B：矛盾 flag INSERT（单条自动提交，无事务；闭包内纯同步）
                    let _ = tokio::task::spawn_blocking(move || -> rusqlite::Result<usize> {
                        let conn = mem_db();
                        let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S+00:00").to_string();
                        conn.execute("INSERT OR REPLACE INTO flags(id,kind,mem_ids,reason,status,created_at,expires_at) VALUES(?,?,?,?,?,?,?)",
                            rusqlite::params![fid, "feedback_conflict",
                                serde_json::json!([mid_b]).to_string(),
                                format!("反馈触发矛盾: {reason}"), "open", now, now])
                    }).await;
                }
            }
        }
    }
    // （三席审计 P3-2c）：importance 改数值输出（原格式化字符串 "0.65"）——消费方
    // 核查无字符串依赖（ui/src/pages.tsx act 只读 error；st-cli post_checked 原样
    // 打印不解析；全仓无测试断言字符串形态），故直接改数值、不加兼容字段
    // G-11：old_importance 回显同 round（存量行可能已带历史尾差，只影响回显不回写）
    let round2 = |x: f64| (x * 100.0).round() / 100.0;
    Json(serde_json::json!({"ok": true, "id": mid,
        "importance": round2(new_imp), "old_importance": round2(old_imp)}))
}

// ── ：三件管理命令 HTTP 化（原 st-kernel 子命令，UI/st-cli 共用）──
pub(crate) async fn memories_archive_api() -> Json<serde_json::Value> {
    // 归档清单查询段（memory.db 只读+幂等 DDL 补列）入
    // spawn_blocking。被调 forget_list 同步函数本体不动。
    let v = tokio::task::spawn_blocking(forget_list).await
        .unwrap_or_else(|e| serde_json::json!({"error": format!("归档清单工作线程异常: {e}")}));
    Json(v)
}

pub(crate) async fn memories_restore_api(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let id = body["id"].as_str().unwrap_or_default().to_string();
    if id.is_empty() {
        return Json(serde_json::json!({"ok": false, "error": "id 必填"}));
    }
    // 恢复写段（forget_restore 双库 UPDATE/INSERT）入
    // spawn_blocking。事务边界：无显式跨库事务——memory_archive
    // DELETE + memories INSERT（memory.db）与 kernel 镜像恢复（kernel.db）两库各自
    // 自动提交（conn.rs forget_restore_in 实现口径不变）；闭包内纯同步无 await。
    let id_for_audit = id.clone();
    let out = tokio::task::spawn_blocking(move || forget_restore(&id)).await
        .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("归档恢复工作线程异常: {e}")}));
    // L2 操作审计：归档恢复成功
    if out["ok"].as_bool() == Some(true) {
        audit("memory.restore", &id_for_audit, &serde_json::json!(
            {"title": out["title"].as_str().unwrap_or_default()}).to_string());
    }
    Json(out)
}

pub(crate) async fn entities_delete_api(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let name = body["name"].as_str().unwrap_or_default().to_string();
    if name.is_empty() {
        return Json(serde_json::json!({"ok": false, "error": "name 必填"}));
    }
    let apply = body["apply"].as_bool().unwrap_or(false);
    // 实体删除段入 spawn_blocking。
    // 事务边界：entities_delete_in（conn.rs）dry_run 只读 / apply 时 kg_entities+
    // kg_relations+cooccur 删写（kernel.db 自动提交，实现口径不变）；闭包内纯同步。
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        let conn = Connection::open(&kernel_db()).expect("kernel.db");
        entities_delete_in(&conn, &name, apply)
    }).await
    .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("实体删除工作线程异常: {e}")}));
    Json(v)
}

pub(crate) async fn crystals_run_api() -> Json<serde_json::Value> {
    // 结晶任务入队写（crystal_run_enqueue：jobs INSERT，kernel.db
    // 自动提交）入 spawn_blocking；无显式事务，闭包内纯同步无 await。
    let v = tokio::task::spawn_blocking(crystal_run_enqueue).await
        .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("结晶入队工作线程异常: {e}")}));
    Json(v)
}

// ═══ 增强项：结晶分桶与旧结晶归档 ═══
// 两个接口都是主人的操作面：结晶是跨空间全局层，身份 key 定性拒（同 crystal_detail_api）。
// 都缺省只算不写——rebuild 要带 apply=true 才把中心点落库；legacy 要带 apply=true 才归档、
// restore=true 才按最近一次归档记录恢复。路由（lib.rs）由维护者接线。
// sweep_archived=true (with apply=true) sweeps the corpus left behind by archived crystals.

pub(crate) async fn crystal_buckets_rebuild_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    Json(body): Json<serde_json::Value>) -> axum::response::Response {
    if identity_principal_of(&headers, &uri).is_some() { return t8_forbidden(); }
    let apply = body["apply"].as_bool().unwrap_or(false);
    let archive_existing = body["archive_existing"].as_bool().unwrap_or(false);
    // 拟合要嵌入全部已归类记忆（本地模型，秒级到分钟级）：整段入 spawn_blocking
    let v = tokio::task::spawn_blocking(move || crate::memhealth::crystal_bucket_rebuild(apply, archive_existing)).await
        .unwrap_or_else(|e| Err(format!("分桶工作线程异常: {e}")));
    t8_respond(v)
}

pub(crate) async fn crystal_legacy_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    Json(body): Json<serde_json::Value>) -> axum::response::Response {
    use axum::response::IntoResponse;
    if identity_principal_of(&headers, &uri).is_some() { return t8_forbidden(); }
    let (apply, restore, sweep) = match legacy_flags(&body) {
        Ok(f) => f,
        Err(e) => return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"ok": false, "error": e}))).into_response(),
    };
    let v = tokio::task::spawn_blocking(move || crate::memhealth::crystal_legacy_archive(apply, restore, sweep)).await
        .unwrap_or_else(|e| Err(format!("旧结晶归档工作线程异常: {e}")));
    t8_respond(v)
}

/// The three switches of the archive endpoint. A key that is present but not a boolean
/// (e.g. "true" or 1) is an error instead of silently meaning false: for `sweep_archived`
/// that would turn a sweep request into a different write (archiving legacy crystals).
/// `restore` and `sweep_archived` are mutually exclusive.
fn legacy_flags(body: &serde_json::Value) -> Result<(bool, bool, bool), String> {
    let one = |k: &str| match body.get(k) {
        None | Some(serde_json::Value::Null) => Ok(false),
        Some(serde_json::Value::Bool(b)) => Ok(*b),
        Some(v) => Err(format!("{k} must be a boolean, got {v}")),
    };
    let (apply, restore, sweep) = (one("apply")?, one("restore")?, one("sweep_archived")?);
    if restore && sweep { return Err("restore and sweep_archived cannot be combined".into()); }
    Ok((apply, restore, sweep))
}

fn t8_forbidden() -> axum::response::Response {
    use axum::response::IntoResponse;
    (axum::http::StatusCode::FORBIDDEN,
        Json(serde_json::json!({"ok": false, "error":
            "wiki/结晶为跨空间全局层，身份 key 不可用，请用本机/root 形态"}))).into_response()
}

/// Err → 500，原因在 error 里
fn t8_respond(v: Result<serde_json::Value, String>) -> axum::response::Response {
    use axum::response::IntoResponse;
    match v {
        Ok(v) => Json(v).into_response(),
        Err(e) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"ok": false, "error": e}))).into_response(),
    }
}

// forget_stale 候选集按授权空间过滤（dry-run 与
// execute 同口径——两候选源在构建 plan 时即过滤，execute 只消费已过滤 plan，天然
// 同口径）。保护类型过滤逻辑（filter_protected_plan）不动。root/本机（scope=None）
// 全库不变（兼容锚）。
pub(crate) async fn forget_stale_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let scope = write_scope_spaces(&headers, &uri, &body);
    let dry_run = body["dry_run"].as_bool().unwrap_or(true);
    let execute = body["execute"].as_bool().unwrap_or(false);
    // 遗忘计划全表扫描+归档执行段入 spawn_blocking（
    // 模式）。事务边界：无显式事务——逐条 INSERT OR IGNORE memory_archive + DELETE
    // memories（memory.db）+ kernel 镜像 UPDATE + L2 audit 行，各自自动提交（幂等可
    // 重跑：INSERT OR IGNORE 命中才计）；闭包内纯同步无 await。
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        let conn = mem_db();
        let since = (chrono::Utc::now() - chrono::Duration::days(30))
            .format("%Y-%m-%dT%H:%M:%S+00:00").to_string();
        let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S+00:00").to_string();
        let mut plan: Vec<serde_json::Value> = vec![];
    // 候选集空间过滤——空授权集 → 空计划（宁少勿泄）；None=全库（root 兼容）。
    // 两候选源在构建 plan 时即过滤，execute 只消费已过滤 plan（dry-run/execute 同口径）
    let space_ph = scope.as_ref().map(|sp| {
        std::iter::repeat("?").take(sp.len()).collect::<Vec<_>>().join(",")
    });
    {
        let (sql, sp): (String, Vec<String>) = match (&scope, &space_ph) {
            (Some(allowed), Some(ph)) if !allowed.is_empty() => (
                format!("SELECT id,title,importance,created_at,type FROM memories \
                 WHERE status='active' AND importance<0.2 AND created_at < ? \
                 AND COALESCE(space_id,'default') IN ({ph})"),
                allowed.clone()),
            (Some(_), _) => (String::new(), vec![]), // 空授权集=空计划
            _ => ("SELECT id,title,importance,created_at,type FROM memories \
                 WHERE status='active' AND importance<0.2 AND created_at < ?".into(),
                vec![]),
        };
        if !sql.is_empty() {
            let mut params: Vec<&dyn rusqlite::ToSql> = vec![&since];
            for s in &sp { params.push(s); }
            let mut st = conn.prepare(&sql).unwrap();
            let rows: Vec<_> = match st.query_map(params.as_slice(), |r| {
                Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?,
                    r.get::<_,f64>(2)?, r.get::<_,String>(3)?, r.get::<_,String>(4)?))
            }) { Ok(r) => r.flatten().collect(), Err(_) => vec![] };
            for (id, title, imp, ca, mtype) in rows {
                plan.push(serde_json::json!({"id": id, "title": title,
                    "reason": format!("低重要性({imp:.2})且超30天"),
                    "importance": imp, "created_at": ca, "type": mtype}));
            }
        }
    }
    {
        // 矛盾候选源同口径过滤——逐 id 反查带 space 条件（身份下他空间记忆
        // 按不存在处理，标题/矛盾原因不进计划；root None 全库原样）
        let mut st = conn.prepare(
            "SELECT mem_ids, reason FROM flags WHERE kind='contradiction' AND status='open'").unwrap();
        let rows: Vec<_> = match st.query_map([], |r| {
            Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?))
        }) { Ok(r) => r.flatten().collect(), Err(_) => vec![] };
        for (mem_ids, reason) in rows {
                if let Ok(ids) = serde_json::from_str::<Vec<String>>(&mem_ids) {
                    for mid in ids {
                        // 身份下逐 id 空间校验（在授权集才可见；root 直查全库）
                        let visible = match &scope {
                            Some(allowed) if !allowed.is_empty() => {
                                let ph = std::iter::repeat("?").take(allowed.len())
                                    .collect::<Vec<_>>().join(",");
                                let sql = format!(
                                    "SELECT COUNT(*) FROM memories WHERE id=? AND status='active' \
                                     AND COALESCE(space_id,'default') IN ({ph})");
                                let mut params: Vec<&dyn rusqlite::ToSql> = vec![&mid];
                                for s in allowed { params.push(s); }
                                conn.query_row(&sql, params.as_slice(), |r| r.get::<_,i64>(0))
                                    .unwrap_or(0) > 0
                            }
                            Some(_) => false, // 空授权集=不可见
                            None => true,
                        };
                        if !visible { continue; }
                        let m = conn.query_row(
                            "SELECT id,title,created_at,type FROM memories WHERE id=? AND status='active'",
                            [&mid], |r| Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?,
                                r.get::<_,String>(2)?, r.get::<_,String>(3)?)));
                        if let Ok((id, title, ca, mtype)) = m {
                            let r30 = reason.chars().take(30).collect::<String>();
                            plan.push(serde_json::json!({"id": id, "title": title,
                                "reason": format!("矛盾未解决: {r30}"),
                                "importance": 0, "created_at": ca, "type": mtype}));
                        }
                    }
                }
        }
    }
    // AC-REV-03 保护类型：决策/偏好/计划/流程/教训/规则不得被无人确认自动删除
    let protected = filter_protected_plan(&mut plan);
    // 去重
    let mut seen = std::collections::HashSet::new();
    plan.retain(|p| seen.insert(p["id"].as_str().unwrap_or_default().to_string()));
    let plan_count = plan.len();
    // （三席审计 P3-3）：实际归档条数（INSERT OR IGNORE 命中才计——dry_run/重复执行
    // 如实报 0，调用方可直接对账 memory_archive 行数）
    let mut archived_count: usize = 0;
    if execute && !dry_run {
        ensure_archive_space_cols(&conn);
        // 镜像 origin 须在归档 INSERT 前取好——真相源无 origin 列，
        // 唯一出处是 kernel.db 镜像行；镜像无此行视为 python 导入（镜像 schema 默认口径）。
        // kconn 复用：读 origin + 归档态同步。
        let kconn = Connection::open(kernel_db()).ok();
        for p in &plan {
            let id = p["id"].as_str().unwrap_or_default().to_string();
            let reason = p["reason"].as_str().unwrap_or_default().to_string();
            let origin: Option<String> = kconn.as_ref().and_then(|kc| {
                kc.query_row("SELECT origin FROM memories WHERE id=?", [&id], |r| r.get(0)).ok()
            });
            // 归档行携带真实 space_id（真相源同库直取）与 origin，
            // 恢复时才不至于把非 default 空间记忆拖回 default（跨空间越权可见）。
            if conn.execute(
                "INSERT OR IGNORE INTO memory_archive(id,title,content,type,importance,labels,source_ref,created_at,archived_at,archive_reason,space_id,origin)
                 SELECT id,title,content,type,importance,labels,source_ref,created_at,?,?,space_id,COALESCE(?,'python') FROM memories WHERE id=?",
                rusqlite::params![now, reason, origin, id]).unwrap() > 0 {
                archived_count += 1;
                conn.execute("DELETE FROM memories WHERE id=?", [&id]).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
                // 审计 ：镜像同步归档——只删真相源不碰 kernel.db 镜像时，
                // 已遗忘记忆仍被向量召回（claims_check 查镜像 status='active'）。
                if let Some(kc) = &kconn {
                    let _ = kc.execute("UPDATE memories SET status='archived' WHERE id=?", [&id]);
                }
                // L2 操作审计：记忆归档删除（id+标题+原因摘要）
                let t60: String = p["title"].as_str().unwrap_or_default().chars().take(60).collect();
                audit("memory.archive", &id, &serde_json::json!({"title": t60,
                    "reason": reason.chars().take(80).collect::<String>()}).to_string());
            }
        }
    }
        serde_json::json!({"plan_count": plan_count,
            "archived_count": archived_count,
            "plan": plan.into_iter().take(20).collect::<Vec<_>>(), "dry_run": dry_run,
            "executed": execute && !dry_run,
            "protected_types": PROTECTED_MEMORY_TYPES,
            "protected_skipped": protected})
    }).await
    .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("遗忘执行工作线程异常: {e}")}));
    Json(v)
}


// ═══ 配套：extract_memories / claims_check ═══
pub(crate) async fn extract_memories_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    // 萃取落库空间双通道（add_document 先例，session_write_space
    // 单源解析）——身份 key 直连（identity_principal_of→write_scope_spaces 第一通道）/
    // /mcp SCOPED 分发注入 body.space+body.scope_spaces（第二通道）：未指定=注入首个
    // 授权空间（原硬编码 default——身份萃取被拖回公共区，审计遗留三例外之一）；
    // 越权=拒。root/本机（None）：body.space 显式指定则用之，缺省 default（既有保持原有行为）。
    // 闸置于模型检查前（纯参数校验先于环境检查，I4 upload 先例——越权 space 在无嵌入
    // 模型环境亦可判）。
    let space = match crate::session_write_space(&headers, &uri, &body) {
        Ok(s) => s,
        Err(e) => return Json(serde_json::json!({"ok": false, "error": e})),
    };
    // （三席审计 P3-1）：模型缺失守卫——兄弟端点先例（claims_check/links_suggest 同族）
    // 先查 gguf。原实现直入 process_document → Embedder:load assert（obs.rs「找不到 gguf」）
    // 在 blocking 线程 panic，调用方拿到 JoinError panic 串而非标准下载指引。
    if !Path::new(&gguf_path()).exists() {
        return Json(serde_json::json!({"ok": false, "error": crate::MODEL_NOT_INSTALLED}));
    }
    // 萃取内联原生化（旧抽取工作进程已随 serve 退役）
    // （process_document：LLM 候选→噪声过滤→指纹止重→置信分流 auto/pending；route_mode=local 走 candle）
    let content = body["content"].as_str().unwrap_or_default().to_string();
    if content.is_empty() {
        return Json(serde_json::json!({"ok": false, "error": "content 必填"}));
    }
    // extraction_queue 记流水（审计与历史兼容），处理内联完成
    let conn = mem_db();
    conn.execute_batch("CREATE TABLE IF NOT EXISTS extraction_queue(
        id INTEGER PRIMARY KEY AUTOINCREMENT, content TEXT, source_ref TEXT,
        doc_type TEXT, status TEXT DEFAULT 'pending', created_at TEXT,
        processed_at TEXT, error TEXT DEFAULT '');").ok();
    let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S+00:00").to_string();
    let doc_type = body["doc_type"].as_str().unwrap_or("design").to_string();
    let source_ref = body["source_ref"].as_str().unwrap_or("").to_string();
    conn.execute(
        "INSERT INTO extraction_queue(content,doc_type,status,created_at,source_ref) VALUES(?,?,'processing',?,?)",
        rusqlite::params![content, doc_type, now, source_ref]).ok();
    let row_id: i64 = conn.last_insert_rowid();
    let r = tokio::task::spawn_blocking(move || process_document_spaced(&content, &source_ref, &space)).await;
    let done_at = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S+00:00").to_string();
    match r {
        Ok(v) if v.get("error").is_none() => {
            conn.execute("UPDATE extraction_queue SET status='done', processed_at=?, result=? WHERE id=?",
                rusqlite::params![done_at, v.to_string(), row_id]).ok();
            Json(serde_json::json!({"ok": true, "result": v}))
        }
        // process_document 装载失败以 {"error":...} 形态返回（原 load
        // panic 经 spawn_blocking 变 JoinError panic 串不可读）——识别后按失败落账
        Ok(v) => {
            let e = v["error"].as_str().unwrap_or_default().to_string();
            conn.execute("UPDATE extraction_queue SET status='failed', processed_at=?, error=? WHERE id=?",
                rusqlite::params![done_at, e, row_id]).ok();
            Json(serde_json::json!({"ok": false, "error": e}))
        }
        Err(e) => {
            conn.execute("UPDATE extraction_queue SET status='failed', processed_at=?, error=? WHERE id=?",
                rusqlite::params![done_at, e.to_string(), row_id]).ok();
            Json(serde_json::json!({"ok": false, "error": e.to_string()}))
        }
    }
}

pub(crate) async fn claims_check_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    // 主张核查：向量召回近似记忆 → 逐条 LLM 判定是否已被既有记忆支撑/反驳
    // sentences=true 走句级管道（拆句→混合召回→确定性裁定 SUPERSEDED/CONTESTED/OK/UNSUPPORTED）
    if !Path::new(&gguf_path()).exists() {
        return Json(serde_json::json!({"error": crate::MODEL_NOT_INSTALLED, "results": []}));
    }
    let text = body["text"].as_str().unwrap_or_default().to_string();
    if text.is_empty() {
        return Json(serde_json::json!({"error": "text 必填", "results": []}));
    }
    // （，评审 ）：空间收口——候选记忆按 space 过滤，堵跨空间读
    // （他空间记忆标题+基于其正文的 LLM 判定不再外泄）。space 来源两通道：
    // /mcp 身份作用域经 SPACE_SCOPED_TOOLS 注入 body.space（mcp_tools.rs space_gate
    // 已校验白名单）；身份 key 直连经 api_space_gate 注入首个授权空间（ 口径，
    // context_pack_api 同款）。root/本地不带 space 参数=全库（兼容旧调用）。
    let space = match identity_principal_of(&headers, &uri) {
        Some(pr) => match api_space_gate(body["space"].as_str().unwrap_or("").trim(), &pr.spaces) {
            Ok(s) => Some(s),
            Err(e) => return Json(serde_json::json!({"error": e, "results": []})),
        },
        None => body["space"].as_str().map(|s| s.trim())
            .filter(|s| !s.is_empty()).map(String::from),
    };
    if body["sentences"].as_bool().unwrap_or(false) {
        // 句级管道接空间参数（召回面收口），身份作用域内可用
        return Json(claims_check_sentences_spaced(&text, body["llm"].as_bool().unwrap_or(false), space.as_deref()).await);
    }
    // GUI 卡死票（spawn_blocking 模式）：缺省管道的嵌入+active 全表扫描
    // 段原内联跑在 runtime 线程上，与句级管道同源拖慢全服务；搬入阻塞线程池（后续逐候选
    // LLM 段本就走 async llm_chat，local 路由自带 spawn_blocking，不再占 runtime）。
    // 成功路径响应形状零变化（数组）；kernel.db 打不开原 unwrap panic 断连——现降级标准
    // 错误对象（与句级管道 口径对齐，失败本就无数组可给）。
    let text_for_scan = text.clone();
    let space_for_scan = space.clone();
    let mut scored: Vec<(f32, String, String, String)> = match tokio::task::spawn_blocking(
        move || -> Result<Vec<(f32, String, String, String)>, String> {
            let kconn = Connection::open(&kernel_db()).map_err(|e| e.to_string())?;
            let qv = embed_query_shared(&text_for_scan);
            // space 过滤（memories_list 同款参数化；无 space=全库兼容旧调用）
            let (sql, sp): (&str, Vec<String>) = match &space_for_scan {
                Some(s) => ("SELECT id,title,content,vector FROM memories WHERE status='active' AND space_id=?",
                    vec![s.clone()]),
                None => ("SELECT id,title,content,vector FROM memories WHERE status='active'", vec![]),
            };
            let mut st = kconn.prepare(sql).map_err(|e| e.to_string())?;
            let v: Vec<(f32, String, String, String)> = st.query_map(
                rusqlite::params_from_iter(sp.iter()), |r| {
                    Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?,
                        r.get::<_,String>(2)?, r.get::<_,Vec<u8>>(3)?))
                }).map_err(|e| e.to_string())?.flatten()
                .map(|(id, t, c, blob)| (cosine(&qv, &blob_to_vec(&blob)), id, t, c))
                .collect();
            Ok(v)
        }).await
    {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return Json(serde_json::json!({"error": format!("kernel.db 不可用: {e}"), "results": []})),
        Err(e) => return Json(serde_json::json!({"error": format!("核查扫描线程异常: {e}"), "results": []})),
    };
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    scored.truncate(3);
    let mut out = vec![];
    let claim_sys = {
        let mconn = mem_db();
        crate::prompts::prompt_for_space(crate::prompts::CLAIM_VERIFY_SYS, Some(&mconn), space.as_deref())
    };
    for (_, id, title, content) in scored {
        let judge = llm_chat(
            &claim_sys,
            &format!("新主张：{}\n既有记忆：{}", head_chars(&text, 400),
                     head_chars(&content, 400)), 300).await;
        let (relation, reason) = match judge {
            Ok(j) => {
                let jv = extract_json(&j);
                (jv.as_ref().and_then(|v| v["relation"].as_str()).unwrap_or("unknown").to_string(),
                 jv.as_ref().and_then(|v| v["reason"].as_str()).unwrap_or_default().to_string())
            }
            Err(e) => ("llm_error".to_string(), e),
        };
        out.push(serde_json::json!({"memory_id": id, "title": title,
            "relation": relation, "reason": reason}));
    }
    Json(serde_json::Value::Array(out))
}

// ═══ claims_check 异步任务面═══
// 形态选型（对照既有先例）：任务句柄存内存 + spawn_blocking 跑管线 + GET 轮询快照。
// jobs/queue 体系（落库+worker 队列）过重——票明示进度存内存即可；adjudicate 两段式
// 无进度语义；extract_memories spawn_blocking 内联无进度。text/模型闸与 claims_check_api
// 同款；space 显式透传（root/本机与 /mcp 主 key 内部跳），身份 key 定性拒（实例级面，
// queue v2 同款双保险）。句柄/进度/结果仅存内存：进程重启任务即失效（客户端可重试），
// 超限淘汰同样走 not_found；失败语义：管线 panic→failed+error，LLM 单句失败沿用既有
// 语义（llm_chat_json=None→该句无 llm 字段，不失败整任务）。
struct ClaimsTask {
    id: String,
    started: std::time::Instant,
    progress: ClaimsCheckProgress,
    inner: std::sync::Mutex<ClaimsTaskInner>,
}
#[derive(Default)]
struct ClaimsTaskInner {
    status: String,                 // running | done | failed
    result: Option<serde_json::Value>,
    error: Option<String>,
}

fn claims_tasks() -> &'static std::sync::Mutex<Vec<std::sync::Arc<ClaimsTask>>> {
    static T: std::sync::OnceLock<std::sync::Mutex<Vec<std::sync::Arc<ClaimsTask>>>> =
        std::sync::OnceLock::new();
    T.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}
/// 容量上限：超限先淘汰最旧已完结任务；全 running 时挤最旧（16 路并发核查不现实）。
/// 锁序纪律：只允许 tasks 锁内取 inner 锁，反向不存在（防死锁）。
const CLAIMS_TASK_CAP: usize = 16;

fn claims_task_status_of(t: &ClaimsTask) -> String {
    t.inner.lock().unwrap_or_else(|e| e.into_inner()).status.clone()
}

/// 建句柄入册并后台跑句级管线（spawn_blocking；进度逐句推进，完成/失败落册）
fn claims_task_spawn(text: String, use_llm: bool, space: Option<String>) -> String {
    let task = std::sync::Arc::new(ClaimsTask {
        id: uuid_v4(),
        started: std::time::Instant::now(),
        progress: ClaimsCheckProgress::new(),
        inner: std::sync::Mutex::new(ClaimsTaskInner {
            status: "running".into(), result: None, error: None }),
    });
    let id = task.id.clone();
    {
        let mut q = claims_tasks().lock().unwrap_or_else(|e| e.into_inner());
        if q.len() >= CLAIMS_TASK_CAP {
            let evict = q.iter().position(|t| claims_task_status_of(t) != "running").unwrap_or(0);
            q.remove(evict);
        }
        q.push(task.clone());
    }
    let watcher = task.clone();
    tokio::spawn(async move {
        // 双层：spawn_blocking 跑阻塞管线（不占 runtime），外层观察 JoinError——
        // 管线 panic 不殉职服务，落 failed+明确错误（超时/失败语义）
        let r = tokio::task::spawn_blocking(move || {
            claims_check_sentences_core(&text, use_llm, space.as_deref(), Some(&task.progress), None)
        }).await;
        let mut g = watcher.inner.lock().unwrap_or_else(|e| e.into_inner());
        match r {
            Ok(v) => { g.status = "done".into(); g.result = Some(v); }
            Err(e) => { g.status = "failed".into(); g.error = Some(format!("核查任务线程异常: {e}")); }
        }
    });
    id
}

/// 任务快照（只读，零状态变更；进度查询端点消费）
fn claims_task_snapshot(id: &str) -> serde_json::Value {
    let q = claims_tasks().lock().unwrap_or_else(|e| e.into_inner());
    let Some(t) = q.iter().find(|t| t.id == id) else {
        return serde_json::json!({"ok": false, "status": "not_found",
            "error": "任务不存在或已过期（进度仅存内存：进程重启/超限淘汰后失效，可重新提交）"});
    };
    let (done, total, stage) = t.progress.snapshot();
    let g = t.inner.lock().unwrap_or_else(|e| e.into_inner());
    let mut v = serde_json::json!({
        "ok": true, "task_id": t.id, "status": g.status,
        "stage": stage, "done": done, "total": total,
        "elapsed_ms": t.started.elapsed().as_millis() as u64,
    });
    if let Some(r) = &g.result { v["result"] = r.clone(); }
    if let Some(e) = &g.error { v["error"] = e.clone().into(); }
    v
}

/// POST /api/claims_check/start：立即返回任务句柄（异步面仅句级管道——20-36s 实测路径；
/// 缺省管道走同步 /api/claims_check 兼容面）。text/模型闸与 claims_check_api 同款；
/// 拆句总数 spawn 前先算（调用方首帧即可显示 句 0/N，不等首个进度快照）。
/// 空间面：任务句柄为实例级面（结果按 uuid id 取回，无逐请求空间复检），身份 key
/// 定性拒——middleware identity_api_allowed POST 白名单本就不含本端点（默认拒），
/// handler 守卫为纵深防御（queue v2 retry/log 同款双保险口径）；root/本机 / Master
///（/mcp dispatch 主 key 内部跳）显式 space 透传，缺省全库（与同步端点 root 语义一致）。
pub(crate) async fn claims_check_start_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    Json(body): Json<serde_json::Value>) -> axum::response::Response {
    use axum::response::IntoResponse;
    if identity_principal_of(&headers, &uri).is_some() {
        return (axum::http::StatusCode::FORBIDDEN,
            Json(serde_json::json!({"ok": false, "error":
                "核查任务句柄为实例级面（结果按任务 id 取回，无空间复检），身份 key 不可用，请用本机/root 形态"}))).into_response();
    }
    if !Path::new(&gguf_path()).exists() {
        return Json(crate::api_err::err_json("MODEL_NOT_INSTALLED", crate::MODEL_NOT_INSTALLED)).into_response();
    }
    let text = body["text"].as_str().unwrap_or_default().to_string();
    if text.is_empty() {
        return Json(crate::api_err::err_json("TEXT_REQUIRED", "text is required")).into_response();
    }
    let space = body["space"].as_str().map(|s| s.trim())
        .filter(|s| !s.is_empty()).map(String::from);
    if !body["sentences"].as_bool().unwrap_or(false) {
        return Json(serde_json::json!({"ok": false,
            "error": "异步面仅支持句级管道（sentences=true）；缺省管道请走同步 /api/claims_check"})).into_response();
    }
    let use_llm = body["llm"].as_bool().unwrap_or(false);
    let total = split_sentences(&text).len();
    let id = claims_task_spawn(text, use_llm, space);
    Json(serde_json::json!({"ok": true, "task_id": id, "total": total,
        "poll": format!("GET /api/claims_check/task?id={id}")})).into_response()
}

/// GET /api/claims_check/task?id=…：任务快照（只读，零状态变更；查无=明确 not_found）。
/// 身份 key 定性拒同 start（实例级面双保险，middleware 白名单本就不含）。
pub(crate) async fn claims_check_task_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String,String>>,
) -> Json<serde_json::Value> {
    if identity_principal_of(&headers, &uri).is_some() {
        return Json(serde_json::json!({"ok": false, "status": "not_found", "error":
            "核查任务句柄为实例级面，身份 key 不可用，请用本机/root 形态"}));
    }
    let id = q.get("id").map(|s| s.trim()).unwrap_or_default();
    if id.is_empty() {
        return Json(serde_json::json!({"ok": false, "status": "not_found", "error": "缺 id 参数"}));
    }
    Json(claims_task_snapshot(id))
}

/// 备份历史列表
pub(crate) async fn backup_history_api() -> Json<serde_json::Value> {
    let root = backup_root();
    let mut out = vec![];
    if let Ok(rd) = std::fs::read_dir(&root) {
        let mut dirs: Vec<_> = rd.flatten()
            .filter(|e| e.path().is_dir() && e.file_name().to_string_lossy().starts_with("backup_"))
            .collect();
        dirs.sort_by_key(|e| std::cmp::Reverse(e.file_name()));
        // 列表时顺带 GC——无 manifest（半成品/损坏）且目录 mtime 超 24h 的备份
        // 直接删除并从清单剔除（有 manifest 的完整包不受影响；24h 给「备份进行中」留窗口）
        let mut listed = 0usize;
        for d in dirs {
            let has_manifest = d.path().join("manifest.json").exists();
            if !has_manifest {
                let expired = d.metadata().ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.elapsed().ok())
                    .map(|e| e.as_secs() > 86_400)
                    .unwrap_or(false);
                if expired {
                    if let Err(e) = std::fs::remove_dir_all(d.path()) {
                        log_event("warn", "backup", &format!("半成品 GC 失败 {}: {e}", d.path().display()));
                    } else {
                        log_event("info", "backup", &format!("已清理超 24h 半成品备份 {}", d.file_name().to_string_lossy()));
                    }
                    continue;
                }
            }
            if listed >= 20 { continue; }   // 清单容量维持原 take(20) 口径（GC 仍扫全量）
            listed += 1;
            out.push(serde_json::json!({
                "dir": d.path().to_string_lossy(),
                "name": d.file_name().to_string_lossy(),
                "valid": has_manifest}));
        }
    }
    Json(serde_json::Value::Array(out))
}

// M1告警清理：本文件 ingest_api（ 目录摄取端点）删除——
// 票已将本 handler 逐字上移 lib.rs 根部同名定义（本地项优先于 glob 导入，
// serve 路由 post(ingest_api) 绑定 lib 根版本，r3_ingest_api_shadow_wired 锚测试
// 观测表明）；本副本自此零真实调用方（仅 lib.rs r3 测试一行人工 `let _` 压告警引用，
// 随此处移除），cargo check --lib 判 dead 属实，按「逐处核真死再删」处置。

pub(crate) async fn flags_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String,String>>)
    -> Json<serde_json::Value> {
    // （，评审 ）：空间收口——flags 行经 mem_ids 引用 memories，
    // 按引用可达性过滤：任一可解析引用落在不可访问空间即隐藏整行（矛盾对另一侧
    // 的标题/正文线索不随 reason 外泄）；解析不到的伪 id（"report" 等）不阻断；
    // root/本地不带 space=全库（兼容旧调用）。身份缺省=全部授权空间（非 gate 单空间
    // 注入——列表语义与 memory_detail 同款按行判可达）；显式 space 时 gate 校验白名单。
    // 身份/空间闸留闭包外（错误先行），memory.db flags 查询
    // +可达性过滤段入 spawn_blocking；scope 值随闭包传参（无
    // thread_local 依赖）。响应字节形状逐字保留。
    // 多空间闸/收口——身份缺省=授权集整集（现行已对）；显式
    // ?space= 经 api_space_gate_multi 逐段校验（单值路径同结果零变化，逗号多空间
    // 新入口）；None 分支（/mcp dispatch 注入通道+root 直连）逗号拆段收口
    let scope: Option<Vec<String>> = match identity_principal_of(&headers, &uri) {
        Some(pr) => match api_space_gate_multi(
            q.get("space").map(|s| s.trim()).unwrap_or(""), &pr.spaces) {
            Ok(v) => Some(v),
            Err(e) => return Json(crate::api_err::err_json("SPACE_FORBIDDEN", e)),
        },
        None => q.get("space").map(|s| s.trim()).filter(|s| !s.is_empty())
            .map(|s| s.split(',').map(str::trim).filter(|x| !x.is_empty())
                .map(str::to_string).collect::<Vec<String>>()),
    };
    // ── （审阅页待处理改造：总数徽章+分页+类别过滤）：新可选参，全缺省=原管道保持一致 ──
    // with_total=1 → 响应对象 {"items":[…],"total":N,"by_kind":{kind:n,…}}；非"1"/缺省=纯数组（现行形状）
    // limit 钳 1..=100（缺省 30）；offset 缺省 0（负值归 0）；kind 逗号多值精确过滤（空白段剔除）
    // with_evidence=1→ items 逐条附证据面：`evidence`（类别
    // 对应形态，review_feed_api 同款经公共函数 flag_evidence_actions 单源组装）+
    // `actions`（类型化动作数组）+ `recommended`（无推荐为空串）+ `expires_at`/`overdue`
    // 到期信息——修「标记卡片硬编码通用三键、类型化动作集/并排证据在 UI 全量失去
    // 渲染路径」（review_feed :1411-1513 后端逻辑在位，此前 flags 队列未暴露）。
    // 非缺省零变化锚：with_total 单用时 items 不带上述新键。
    // 坏参口径：非数字 limit/offset 一律忽略回缺省（无 400）——flags_api 无 400 先例，
    // 与既有 Query 白名单「坏值回缺省」风格一致；未知 kind 是合法过滤条件（合法空结果）。
    // 总数口径（设计）：可达性过滤在 Rust 层逐行做（/G4 语义），SQL 直 COUNT 会把
    // 越权行计入致徽章虚高——故 total/by_kind=全量取行→可达性同口径过滤→内存计数；
    // total 再叠 kind 过滤（与列表窗口同 WHERE 口径，分页边界由此推导）；by_kind 与
    // kind 无关（chip 全分布计数）。量级 ~500 行内存过滤无压力。
    let with_total = q.get("with_total").map(|s| s.trim()) == Some("1");
    let with_evidence = q.get("with_evidence").map(|s| s.trim()) == Some("1");
    let limit = q.get("limit").and_then(|s| s.trim().parse::<usize>().ok())
        .map(|n| n.clamp(1, 100)).unwrap_or(30);
    let offset = q.get("offset").and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(0).max(0) as usize;
    let kind_req: Option<Vec<String>> = q.get("kind").map(|s| s.split(',')
        .map(str::trim).filter(|k| !k.is_empty()).map(str::to_string)
        .collect::<Vec<String>>()).filter(|v| !v.is_empty());
    // 任一新参出现即走新管道；五参全缺省走原管道（LIMIT 30 先于可达性过滤「宁少勿泄」逐字节保留）
    let default_shape = !with_total && !with_evidence && q.get("limit").is_none()
        && q.get("offset").is_none() && kind_req.is_none();
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        let conn = mem_db();
        if default_shape {
        let mut stmt = conn.prepare(
            // F2 同族收口（统筹顺手修）：六列 COALESCE——NULL 不再使 get:<String> 吞行
            "SELECT COALESCE(id,''),COALESCE(kind,''),COALESCE(mem_ids,''),COALESCE(reason,''),COALESCE(status,''),COALESCE(created_at,'') FROM flags \
             WHERE status='open' \
               AND (COALESCE(deferred_until,'')='' OR datetime(deferred_until)<=datetime('now')) \
             ORDER BY created_at DESC LIMIT 30").unwrap();
        let rows: Vec<serde_json::Value> = stmt.query_map([], |r| {
            // （三席审计 P3-4）：mem_ids 解析后数组输出（adjudicate_preview_api :91
            // from_str:<Vec<String>> 先例同款；review_feed 同口径）——原始 JSON 字符串
            // 不再直接外泄；解析失败回空数组（历史行口径与 review_feed 一致）
            let raw: String = r.get::<_, String>(2)?;
            let ids: Vec<String> = serde_json::from_str(&raw).unwrap_or_default();
            Ok((serde_json::json!({"id": r.get::<_,String>(0)?, "kind": r.get::<_,String>(1)?,
                "mem_ids": ids, "reason": r.get::<_,String>(3)?,
                "status": r.get::<_,String>(4)?, "created_at": r.get::<_,String>(5)?}),
                raw))
        }).unwrap().flatten()
            .filter_map(|(row, mem_ids)| {
                // 空间作用域内：不可达引用的 flag 整行隐藏（LIMIT 先于过滤，宁少勿泄）
                if let Some(sc) = &scope {
                    if !flag_in_space_scope(&conn, &mem_ids, sc) { return None; }
                }
                Some(row)
            })
            .collect();
        return serde_json::Value::Array(rows);
        }
        // ── 新管道：全量取行（同 WHERE 无 LIMIT）→ 可达性/kind 同口径过滤 → total/by_kind → 窗口 ──
        // （expires_at 列为 with_evidence 到期信息/超期判定取数；非 with_evidence 请求
        // 不读不注入——响应形状与 逐字节一致）
        let mut stmt = conn.prepare(
            "SELECT COALESCE(id,''),COALESCE(kind,''),COALESCE(mem_ids,''),COALESCE(reason,''),COALESCE(status,''),COALESCE(created_at,''),COALESCE(expires_at,'') FROM flags \
             WHERE status='open' \
               AND (COALESCE(deferred_until,'')='' OR datetime(deferred_until)<=datetime('now')) \
             ORDER BY created_at DESC").unwrap();
        let all: Vec<(serde_json::Value, String, String)> = stmt.query_map([], |r| {
            let raw: String = r.get::<_, String>(2)?;
            let ids: Vec<String> = serde_json::from_str(&raw).unwrap_or_default();
            let kind: String = r.get(1)?;
            let reason: String = r.get(3)?;
            let (reason_code, reason_params) =
                crate::memhealth::derive_flag_reason_code(&kind, &reason);
            Ok((serde_json::json!({"id": r.get::<_,String>(0)?, "kind": kind,
                "mem_ids": ids, "reason": reason,
                "reason_code": reason_code, "reason_params": reason_params,
                "status": r.get::<_,String>(4)?, "created_at": r.get::<_,String>(5)?}),
                raw, r.get::<_, String>(6)?))
        }).unwrap().flatten().collect();
        // 可达性同口径过滤（/：任一引用越权整行隐藏；root/本机 scope=None 直过）
        let in_scope: Vec<&(serde_json::Value, String, String)> = all.iter().filter(|(_, mem_ids, _)| {
            match &scope { Some(sc) => flag_in_space_scope(&conn, mem_ids, sc), None => true }
        }).collect();
        // by_kind：可达性过滤后的全类别分布（chip 计数，kind 过滤无关）
        let mut by_kind: std::collections::BTreeMap<String, i64> = std::collections::BTreeMap::new();
        for (row, _, _) in &in_scope {
            let k = row.get("kind").and_then(|v| v.as_str()).unwrap_or("").to_string();
            *by_kind.entry(k).or_insert(0) += 1;
        }
        // kind 过滤（列表与 total 同 WHERE 口径）
        let filtered: Vec<(serde_json::Value, String, String)> = in_scope.into_iter()
            .filter(|(row, _, _)| match &kind_req {
                Some(ks) => row.get("kind").and_then(|v| v.as_str())
                    .map(|k| ks.iter().any(|x| x == k)).unwrap_or(false),
                None => true })
            .map(|(row, mem_ids, expires_at)| (row.clone(), mem_ids.clone(), expires_at.clone()))
            .collect();
        let total = filtered.len();
        // 窗口先行——证据组装（逐行查 memories/crystals）只对页内行做，页外不白查
        let mut items: Vec<serde_json::Value> = Vec::new();
        for (mut row, mem_ids_raw, expires_at) in filtered.into_iter().skip(offset).take(limit) {
            if with_evidence {
                // 评审修正：类型化动作集+类别证据+推荐+到期——review_feed_api
                // 同款逻辑经公共函数 flag_evidence_actions 单源复用（M4.1「零证据+
                // 通用动作=用户无从下手」已修缺陷不得在 flags 队列复归）；超期判定与
                // feed 同口径（expires_at RFC3339 过去时）。
                let kind = row.get("kind").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let mids: Vec<String> = serde_json::from_str(&mem_ids_raw).unwrap_or_default();
                let overdue = !expires_at.is_empty()
                    && chrono::DateTime::parse_from_rfc3339(&expires_at)
                        .map(|t| t.with_timezone(&chrono::Utc) < chrono::Utc::now())
                        .unwrap_or(false);
                let (evidence, actions, recommended) =
                    flag_evidence_actions(&conn, &kind, &mids, overdue);
                row["expires_at"] = serde_json::Value::String(expires_at);
                row["overdue"] = serde_json::Value::Bool(overdue);
                row["evidence"] = serde_json::Value::Array(evidence);
                row["actions"] = serde_json::json!(actions);
                row["recommended"] = serde_json::Value::String(recommended.to_string());
            }
            items.push(row);
        }
        if with_total {
            serde_json::json!({"items": items, "total": total, "by_kind": by_kind})
        } else {
            serde_json::Value::Array(items)
        }
    }).await
    .unwrap_or_else(|e| crate::api_err::err_json("TASK_FAILED", format!("flags worker failed: {e}")));
    Json(v)
}
// resolve_flag 归属校验——flag 的 mem_ids（JSON 数组串）
// 逐 id 查 memories.space_id ∈ 授权集（写面从严：不套读面 shared 例外，与
// memory_link/improve 同口径）；解析不到 memories 行的 id（crystal id/伪 id）不阻断
// （flag_in_space_scope 同款口径，无记忆正文可越权）。root/本机（scope=None）直过。
pub(crate) async fn flag_resolve_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let scope = write_scope_spaces(&headers, &uri, &body);
    let id = body["id"].as_str().unwrap_or("").to_string();
    let action = body["action"].as_str().unwrap_or("resolved").to_string();
    if id.is_empty() {
        return Json(crate::api_err::err_json("ID_REQUIRED", "id is required"));
    }
    // 写段入 spawn_blocking。
    // 事务边界：无显式事务——flags 单条 UPDATE + L2 audit 单行 INSERT（memory.db
    // 各自自动提交）；闭包内纯同步无 await。
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        let conn = mem_db();
        // 归属校验——mem_ids 逐 id 空间 ∈ 授权集（root None 直过；查不到
        // memories 行的 id 不阻断：crystal id/伪 id 无记忆正文可越权）
        if let Some(allowed) = &scope {
            if let Ok(raw) = conn.query_row("SELECT mem_ids FROM flags WHERE id=?", [&id],
                |r| r.get::<_, String>(0)) {
                for mid in serde_json::from_str::<Vec<String>>(&raw).unwrap_or_default() {
                    if let Ok(sp) = conn.query_row(
                        "SELECT COALESCE(space_id,'default') FROM memories WHERE id=?", [&mid],
                        |r| r.get::<_, String>(0)) {
                        if let Err(e) = write_scope_check(Some(allowed),
                            &format!("flag 关联记忆 {mid}"), &sp) {
                            return serde_json::json!({"ok": false, "error": e});
                        }
                    }
                }
            }
        }
        let st = if action == "ignored" { "ignored" } else { "resolved" };
        let n = conn.execute("UPDATE flags SET status=? WHERE id=?",
                             rusqlite::params![st, id]).unwrap();
        if n == 0 {
            return crate::api_err::err_json("FLAG_NOT_FOUND", "flag not found");
        }
        // L2 操作审计：flag 处置（resolve/ignored）
        audit("flag.resolve", &id, &serde_json::json!({"status": st, "action": action}).to_string());
        serde_json::json!({"ok": true})
    }).await
    .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("flag 处置工作线程异常: {e}")}));
    Json(v)
}

// ── 评审（·两高 /）：审阅流证据/类型化动作集组装抽公共函数 ──
// 原 review_feed_api 内联段（此前 :1409-1518）原样上提——flags_api with_evidence=1
// 与 review_feed 同口径单源复用（标记卡片动作集/推荐/证据四类别形态不再各写一份，
// 防与 evt_action_allowed、两段式分发、工具描述的「四处一致」约束漂移）。
// 逻辑逐字节不动：
// contradiction/duplicate → 并排 title+snippet 证据 + [keep_newer,keep_older,keep_both,defer]（推荐 keep_newer）
// stale → 结晶成员清单证据（superseded 标记）+ [archive_crystal,keep_visible,defer]（推荐 archive_crystal）
// provenance → claim_status/source_grounding 证据 + [mark_asserted,mark_unverified,keep_visible,defer]（推荐 mark_asserted）
// entity_canon → 实体名直出（kind=entity）+ [merge,no_change,defer]（推荐 merge；F3 uri 置空属卡片层不在此）
// feedback_conflict/outdated → claim_status 证据 + [mark_outdated,keep_visible,defer]（推荐 mark_outdated）
// 其余类别默认组 [keep_visible,archive,defer]；超期追加 suggest_invalidate；
// 有推荐动作的超期再补 no_change（CF-1：canon 基础组已含 no_change，防重复推入）
fn flag_evidence_actions(conn: &Connection, kind: &str, mids: &[String],
    overdue: bool) -> (Vec<serde_json::Value>, Vec<&'static str>, &'static str) {
    let mut evidence: Vec<serde_json::Value> = vec![];
    let mut actions = vec!["keep_visible", "archive", "defer"];
    let mut recommended = "";
    match kind {
        "contradiction" => {
            for mid in mids {
                let (t, d, c): (String, String, String) = conn.query_row(
                    "SELECT COALESCE(title,''), COALESCE(created_at,''), COALESCE(content,'') \
                     FROM memories WHERE id=?", [mid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap_or_default();
                evidence.push(serde_json::json!({"id": mid, "title": t,
                    "date": d.chars().take(10).collect::<String>(),
                    "snippet": c.chars().take(120).collect::<String>()}));
            }
            actions = ["keep_newer", "keep_older", "keep_both", "defer"].iter().map(|s| *s).collect();
            recommended = "keep_newer";
        }
        "stale" => {
            if let Some(cid) = mids.first() {
                let (t, members): (String, String) = conn.query_row(
                    "SELECT COALESCE(title,''), COALESCE(mem_ids,'[]') FROM crystals WHERE id=?",
                    [cid], |r| Ok((r.get(0)?, r.get(1)?))).unwrap_or_default();
                let mids_c: Vec<String> = serde_json::from_str(&members).unwrap_or_default();
                let detail: Vec<serde_json::Value> = mids_c.iter().map(|mid| {
                    let (mt, ms): (String, i64) = conn.query_row(
                        "SELECT COALESCE(title,''), CASE WHEN status='superseded' OR is_latest=0 \
                         THEN 1 ELSE 0 END FROM memories WHERE id=?", [mid],
                        |r| Ok((r.get(0)?, r.get(1)?))).unwrap_or_default();
                    serde_json::json!({"id": mid, "title": mt, "superseded": ms == 1})
                }).collect();
                evidence.push(serde_json::json!({"crystal": cid, "title": t,
                    "members": detail}));
            }
            actions = ["archive_crystal", "keep_visible", "defer"].iter().map(|s| *s).collect();
            recommended = "archive_crystal";
        }
        "provenance" => {
            for mid in mids {
                let (t, d, cs, sg): (String, String, String, String) = conn.query_row(
                    "SELECT COALESCE(title,''), COALESCE(created_at,''), \
                     COALESCE(claim_status,''), COALESCE(source_grounding,'') \
                     FROM memories WHERE id=?", [mid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap_or_default();
                evidence.push(serde_json::json!({"id": mid, "title": t,
                    "date": d.chars().take(10).collect::<String>(),
                    "claim_status": cs, "source_grounding": sg}));
            }
            actions = ["mark_asserted", "mark_unverified", "keep_visible", "defer"].iter().map(|s| *s).collect();
            recommended = "mark_asserted";
        }
        "duplicate" => {
            // M4.1：疑似重复同样给并排证据+类型化裁决（此前落默认分支=零证据+通用动作，用户无从下手）
            for mid in mids {
                let (t, d, c): (String, String, String) = conn.query_row(
                    "SELECT COALESCE(title,''), COALESCE(created_at,''), COALESCE(content,'') \
                     FROM memories WHERE id=?", [mid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap_or_default();
                evidence.push(serde_json::json!({"id": mid, "title": t,
                    "date": d.chars().take(10).collect::<String>(),
                    "snippet": c.chars().take(120).collect::<String>()}));
            }
            actions = ["keep_newer", "keep_older", "keep_both", "defer"].iter().map(|s| *s).collect();
            recommended = "keep_newer";
        }
        "entity_canon" => {
            // canon flags 的
            // mem_ids 是实体名数组（canon.rs canon_flag_push 写入形态，非记忆 id），
            // 此前落默认分支零证据 + 卡片 uri 硬拼 mem://memory/<实体名> → UI 点开
            // 按记忆 id 查记忆表 404。证据改实体名直出（id=title=名，不查 memories——
            // 实体名查记忆表无意义），evidence 项带 kind="entity" 供 UI 拼
            // mem://entity/<encodeURIComponent(名)> 前缀；含 / \ 或空名的项由 UI
            // 纯文本降级（后端 validate_mem_segment 段校验对解码后含 / \ 必拒），
            // 后端不剔除——名单完整性优先，裁决需看到全部成员。其余 flag 类
            // 不带 kind 字段=memory 语义保持现状（f3 零回归锚）。
            // CF-1：动作组 [merge,no_change,defer] 推荐 merge——
            // 原落默认组 [keep_visible,archive,defer]（归档/延期不写归一），owner
            // 一键并入诉求；merge 两段式写 manual 行（evt_apply_inner merge 分支），
            // 与 outdated 分支先例同型（四处一致：卡片/允许集/分发/工具描述）。
            for name in mids {
                evidence.push(serde_json::json!({"id": name, "title": name, "kind": "entity"}));
            }
            actions = ["merge", "no_change", "defer"].iter().map(|s| *s).collect();
            recommended = "merge";
        }
        // （G-5，）：反馈类事件（反馈矛盾/连续无用）此前落默认
        // 分支零证据+通用动作，卡片无从点按唯一合法动作 mark_outdated。补类型化
        // 分支：单记忆证据直出 + 动作集/推荐动作与 evt_action_allowed、两段式
        // 分发清单、工具描述四处一致。
        "feedback_conflict" | "outdated" => {
            for mid in mids {
                let (t, d, cs): (String, String, String) = conn.query_row(
                    "SELECT COALESCE(title,''), COALESCE(created_at,''), \
                     COALESCE(claim_status,'') FROM memories WHERE id=?", [mid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap_or_default();
                evidence.push(serde_json::json!({"id": mid, "title": t,
                    "date": d.chars().take(10).collect::<String>(),
                    "claim_status": cs}));
            }
            actions = ["mark_outdated", "keep_visible", "defer"].iter().map(|s| *s).collect();
            recommended = "mark_outdated";
        }
        _ => {
            if overdue { actions.push("suggest_invalidate"); }
        }
    }
    // CF-1：canon 分支基础组已含 no_change——防 overdue 重复推入
    if overdue && !recommended.is_empty() && !actions.contains(&"no_change") {
        actions.push("no_change");
    }
    (evidence, actions, recommended)
}

// ── BE-REVIEW-01：统一审阅流（flags + 待确认 + 健康建议同一 feed）──
pub(crate) async fn review_feed_api() -> Json<serde_json::Value> {
    let conn = mem_db();
    let mut items: Vec<serde_json::Value> = vec![];
    // deferred_until 未到期的条目不列出（defer 真隐藏；到期由查询层自然回归）
    // F2 快修：六列全 COALESCE 空串——canon_flag_push 曾低置信
    // INSERT expires_at 落 NULL（N2 真跑 125 条），get:<String> 对 NULL Err → flatten
    // 丢行，叠加 created_at 最新占满 LIMIT 50 → feed flags 段清零（与首页统计另路
    // COUNT 脱节）。六列齐防=resolve NULL 陷阱家族同款（防未来任何列 NULL 再吞行）；
    // 本函数其余 flags 相关查询经审查仅此一处（contradiction/stale/provenance/
    // duplicate 证据查询为 memories/crystals 且已 COALESCE+unwrap_or_default 兜底）。
    if let Ok(mut st) = conn.prepare(
        "SELECT COALESCE(id,''),COALESCE(kind,''),COALESCE(mem_ids,''),COALESCE(reason,''), \
                COALESCE(created_at,''),COALESCE(expires_at,'') \
         FROM flags \
         WHERE status='open' \
           AND (COALESCE(deferred_until,'')='' OR datetime(deferred_until)<=datetime('now')) \
         ORDER BY created_at DESC LIMIT 50") {
        for r in st.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?,
                r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, String>(5)?))
        }).unwrap().flatten() {
            let (id, kind, mem_ids, reason, created_at, expires_at) = r;
            let mids: Vec<String> = serde_json::from_str(&mem_ids).unwrap_or_default();
            let first_mem = mids.first().cloned().unwrap_or_default();
            let uri = if first_mem.is_empty() { String::new() } else { format!("mem://memory/{}", first_mem) };
            // 二批：观察项到期（expires_at 已过仍 open）= 搁置超期，标注并升级失效建议动作
            let overdue = !expires_at.is_empty()
                && chrono::DateTime::parse_from_rfc3339(&expires_at)
                    .map(|t| t.with_timezone(&chrono::Utc) < chrono::Utc::now())
                    .unwrap_or(false);
            // 三类裁决事件——证据并排 + 类型化动作集 + 推荐动作 + 到期倒计时
            // （评审：组装逻辑抽公共函数 flag_evidence_actions——flags_api
            // with_evidence=1 同口径复用；本调用点逻辑保持一致）
            let (evidence, actions, recommended) = flag_evidence_actions(&conn, &kind, &mids, overdue);
            // entity_canon 卡片 uri 不再按 memory 形态拼实体名（mem://memory/<名>
            // 点开必 404）——置空走 stale 同款「无卡片级 uri」，逐名跳转由证据链接承担
            let uri = if kind.as_str() == "stale" || kind.as_str() == "entity_canon" {
                String::new()
            } else {
                uri
            };
            let (reason_code, reason_params) =
                crate::memhealth::derive_flag_reason_code(&kind, &reason);
            items.push(serde_json::json!({"kind": "flag", "flag_kind": kind, "id": id,
                "title": format!("{kind}: {}", reason.chars().take(60).collect::<String>()),
                "detail": reason, "reason_code": reason_code, "reason_params": reason_params,
                "created_at": created_at, "expires_at": expires_at,
                "overdue": overdue, "evidence": evidence, "recommended": recommended,
                "uri": uri, "actions": actions}));
        }
    }
    for p in list_pending(20) {
        items.push(serde_json::json!({"kind": "pending", "id": p["id"], "title": p["title"],
            "detail": p["content"], "created_at": p["created_at"],
            "confidence": p["confidence"], "uri": format!("mem://pending/{}", p["id"].as_str().unwrap_or_default()),
            "actions": ["confirm", "reject"]}));
    }
    items.extend(review_plan_items(&conn, &now_utc()));
    let dup: i64 = Connection::open(kernel_db()).ok()
        .and_then(|c| c.query_row(
            "SELECT COALESCE(SUM(c-1),0) FROM (SELECT COUNT(*) c FROM chunks GROUP BY file, text HAVING COUNT(*)>1)",
            [], |r| r.get(0)).inspect_err(qr_noise).ok()).unwrap_or(0);
    if dup > 0 {
        items.push(serde_json::json!({"kind": "health", "id": "index:duplicates",
            "title": format!("索引存在 {dup} 个同文件冗余块"),
            "detail": "会话快照追加写入导致同文件内同段文本重复入库；检索已按文本合并不稀释权重，确认后可一键收敛（入库已防再生）",
            "created_at": now_utc(), "uri": "", "actions": ["view"]}));
    }
    // S1-A：过期语料源聚合入 feed——只收「有账且指纹不符」的可行动项
    // （python 导入的无账旧文件 reason 已注明可忽略，不进 feed 防刷屏）
    let mut stale_files: Vec<String> = vec![];
    if let Ok(kc) = Connection::open(kernel_db()) {
        let errors = ingest_error_map(&kc);
        if let Ok(mut st) = kc.prepare("SELECT file,sig FROM ingest_ledger") {
            for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .unwrap().flatten() {
                let (f, sig) = r;
                if errors.contains_key(&f) { continue; } // error 态另有条目口径
                // 内容指纹比对（存量 mtime:len 旧账经 ledger_sig_state 回退，
                // 未动过的文件不因口径升级被误报过期）
                if ledger_sig_state(&crate::api_kg::corpus_inbox_dir().join(&f), &sig) == Some(false) {
                    stale_files.push(f);
                }
            }
        }
        let err_n = errors.len();
        if err_n > 0 {
            let mut names: Vec<String> = errors.keys().cloned().collect();
            names.sort();
            items.push(serde_json::json!({"kind": "health", "id": "source:error",
                "title": format!("{err_n} 个语料源上次入库失败"),
                "detail": format!("失败文件：{}（旧索引块仍可检索；修复后一键重解析自动清除）",
                    names.iter().take(10).cloned().collect::<Vec<_>>().join("、")),
                "created_at": now_utc(), "uri": "", "actions": ["reparse", "view"]}));
        }
    }
    if !stale_files.is_empty() {
        let n = stale_files.len();
        items.push(serde_json::json!({"kind": "health", "id": "source:stale",
            "title": format!("{n} 个语料源已过期（源文件变更未重解析）"),
            "detail": format!("过期文件：{}（检索仍走旧索引；重解析增量换血，仅指纹变化的文件会重算）",
                stale_files.iter().take(10).cloned().collect::<Vec<_>>().join("、")),
            "created_at": now_utc(), "uri": "", "actions": ["reparse", "view"]}));
    }
    // 评测回归门禁——evalset50 hybrid 较前次基线跌超 5% 时在审阅流示警
    let trend_text = std::fs::read_to_string(format!("{}/docs/eval-trend.jsonl", repo_root())).unwrap_or_default();
    let scores = eval_trend_scores(&trend_text);
    if scores.len() >= 2 {
        let (pd, ps) = scores[scores.len() - 2].clone();
        let (ld, ls) = scores[scores.len() - 1].clone();
        if eval_is_regression(ps, ls) {
            items.push(serde_json::json!({"kind": "health", "id": "eval:regression",
                "title": format!("检索评测回归：hybrid {ls:.3}（{ld}）较基线 {ps:.3}（{pd}）跌幅超 5%"),
                "detail": "检索质量可能受语料/嵌入模型/索引变更影响；核对模型指纹（st-cli eval）与最近索引变更后复测",
                "created_at": now_utc(), "uri": "", "actions": ["view"]}));
        }
    }
    Json(serde_json::json!({"items": items, "count": items.len(),
        "action_contract": {
            "keep_visible": "保持可见——不做任何数据变更",
            "archive": "归档——标记 resolved，不再出现在待处理",
            "defer": "延期——expires_at 顺延 N 天（默认 7），期间不再列入",
            "confirm": "采纳——pending 转正入库存记忆",
            "reject": "拒绝——删除 pending，不入库",
            "apply": "应用——执行该演化计划（写库+乐观锁校验）",
            "dismiss": "弃置——计划标记 dismissed 终态，不再出现（可重新预览再生成）",
            "keep_newer": "裁决矛盾——保留较新记忆为现行（旧版标 superseded，正文不动）",
            "keep_older": "裁决矛盾——保留较旧记忆为现行（新版标 superseded）",
            "keep_both": "裁决矛盾——确认并存（不改数据，仅关闭事件留痕）",
            "archive_crystal": "裁决过时结晶——旧结晶标记 archived=1（可追溯不删除，不再进列表/检索）",
            "mark_asserted": "溯源补证——claim_status=asserted，source_grounding 记裁决留痕",
            "mark_unverified": "溯源降级——claim_status=unverified（待验证）",
            "mark_outdated": "反馈裁决——记忆标 superseded（正文保留，演化链可回放，待新口径补位）",
            "merge": "实体归一确认并入——按事件建议方向写 manual 归一行（优先级最高、不覆盖已有规则），派生层重建入队",
            "no_change": "无需处理——关闭事件（数据零修改）",
            "reparse": "重解析——入队语料增量重算（仅指纹变化文件重算；成功后 error/stale 自动消除）",
            "view": "跳转索引维护页查看详情"},
        "suggest_invalidate": "生成失效建议——观察项超期，按关联记忆生成关系边失效建议（只建议不自动失效，边操作去图谱页人工确认）",
          "two_phase": "裁决类动作两段式：先 dry_run 预览拿 plan_id（不写库），再带 confirm_plan_id 应用；plan 当日有效，数据变动后自动失效（409）"}))
}

// BE-REVIEW-01：语义动作（保持可见/归档/延期含影响说明；pending 走原确认链）
// 统一审阅流入口收口——MCP adjudicate_apply 工具
// （kind=flag 两段式）经 /mcp dispatch 到达本端点，且调用方可自行携带 kind 字段
// （kind=pending/plan/health 分支同样身份可达），故：
// kind=pending / kind=plan：scope 透传下游（pending_resolve/adjudicate_apply 各自把关）
// kind=flag：入口统一校验该 flag 的 mem_ids 空间 ∈ 授权集（覆盖裁决两段式与
// keep_visible/archive/defer/suggest_invalidate 全部动作）
// kind=health reparse：运维动作，身份下拒（最小暴露）
// root/本机（scope=None）保持原有行为（兼容锚）。
pub(crate) async fn review_act_api(
    headers: axum::http::HeaderMap,
    uri: axum::http::Uri,
    Json(body): Json<serde_json::Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let scope = write_scope_spaces(&headers, &uri, &body);
    let kind = body["kind"].as_str().unwrap_or("").to_string();
    let id = body["id"].as_str().unwrap_or("").to_string();
    let action = body["action"].as_str().unwrap_or("").to_string();
    if kind.is_empty() || id.is_empty() || action.is_empty() {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(crate::api_err::err_json("MISSING_REQUIRED_FIELDS", "kind, id, and action are required"))).into_response();
    }
    if kind == "pending" {
        if !["confirm", "reject"].contains(&action.as_str()) {
            return (axum::http::StatusCode::BAD_REQUEST,
                Json(crate::api_err::err_json("INVALID_ACTION", "pending only supports confirm or reject"))).into_response();
        }
        let accepted = action == "confirm";
        // headers/uri 原样转递（直连身份通道）；dispatch 注入的 scope_spaces 随构造体
        // 到达下游（write_scope_spaces 双通道在下游汇合）
        let mut j = serde_json::json!({"id": id, "accept": accepted});
        if let Some(sc) = &scope { j["scope_spaces"] = serde_json::json!(sc); }
        let result = pending_resolve_api(headers, uri, Json(j)).await;
        return result.into_response();
    }
    if kind == "plan" {
        // 计划归属校验——mem_a/mem_b 均落在授权集才可操作（否则身份伪造
        // kind=plan 可弃置他人空间计划；计划/记忆查无行不阻断，走下游「不存在」错误）。
        // R：原实现该校验对 apply/dismiss 共用且在
        // dismiss 的 spawn_blocking 闭包**外**执行——「校验→跨 await→闭包内 UPDATE」
        // 之间有窄 TOCTOU 窗口（校验后计划被并发改挂他人空间记忆仍会被弃置）。
        // 收敛：apply 分支保留前置闸（adjudicate_apply 的 tx 内另有锁内重查，双保险，
        // 行为不变锚）；dismiss 的归属校验移入其 spawn_blocking 闭包内与 UPDATE 同段
        //（adjudicate_apply tx 内重查同款封闭），窗口封死。
        if action == "apply" {
            if let Some(allowed) = &scope {
            let mconn = mem_db();
            let row = mconn.query_row(
                "SELECT mem_a, mem_b FROM adjudication_plans WHERE plan_id=?", [&id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)));
            if let Ok((ma, mb)) = row {
                for (what, mid) in [("mem_a", &ma), ("mem_b", &mb)] {
                    if let Ok(sp) = mconn.query_row(
                        "SELECT COALESCE(space_id,'default') FROM memories WHERE id=?", [mid],
                        |r| r.get::<_, String>(0)) {
                        if let Err(e) = write_scope_check(Some(allowed), what, &sp) {
                            return (axum::http::StatusCode::FORBIDDEN,
                                Json(serde_json::json!({"ok": false, "error": e}))).into_response();
                        }
                    }
                }
            }
            }
        }
        // 二批：演化建议——apply 复用 adjudicate_apply（幂等/乐观锁/过期校验全继承）；dismiss 终态
        if action == "apply" {
            // scope 透传同 pending 分支（adjudicate_apply 事务内把关）
            let mut j = serde_json::json!({"plan_id": id});
            if let Some(sc) = &scope { j["scope_spaces"] = serde_json::json!(sc); }
            let Json(r) = adjudicate_apply_api(headers, uri, Json(j)).await;
            let ok = r.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
            let effect = if ok { "计划已应用（写库完成）" }
                else { r.get("error").and_then(|e| e.as_str()).unwrap_or("应用失败") };
            // 不存在/已终态=404，其余（版本/状态冲突）=409
            let not_found = !ok && effect.contains("不存在");
            return (if ok { axum::http::StatusCode::OK }
                    else if not_found { axum::http::StatusCode::NOT_FOUND }
                    else { axum::http::StatusCode::CONFLICT },
                Json(serde_json::json!({"ok": ok, "action": "applied", "effect": effect}))).into_response();
        }
        if action == "dismiss" {
            // dismiss 同步写段入 spawn_blocking（事务边界：无显式
            // 事务——adjudication_plans UPDATE + adjudication_audit INSERT 各自自动提交）。
            let (code, v) = tokio::task::spawn_blocking(move || -> (axum::http::StatusCode, serde_json::Value) {
                let conn = mem_db();
                // R·修4：归属校验与 UPDATE 同段（TOCTOU 封窗）——scope 有值且计划
                // mem_a/mem_b 空间越授权集 → 403 不落 UPDATE；查无行不阻断（走下方
                // 「不存在」错误，语义不变）；root/本机（scope=None）直过（兼容锚）
                if let Some(allowed) = &scope {
                    let row = conn.query_row(
                        "SELECT mem_a, mem_b FROM adjudication_plans WHERE plan_id=?", [&id],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)));
                    if let Ok((ma, mb)) = row {
                        for (what, mid) in [("mem_a", &ma), ("mem_b", &mb)] {
                            if let Ok(sp) = conn.query_row(
                                "SELECT COALESCE(space_id,'default') FROM memories WHERE id=?", [mid],
                                |r| r.get::<_, String>(0)) {
                                if let Err(e) = write_scope_check(Some(allowed), what, &sp) {
                                    return (axum::http::StatusCode::FORBIDDEN,
                                        serde_json::json!({"ok": false, "error": e}));
                                }
                            }
                        }
                    }
                }
                let n = conn.execute(
                    "UPDATE adjudication_plans SET status='dismissed' WHERE plan_id=? AND status='pending'",
                    [&id]).unwrap_or(0);
                if n == 0 { return (axum::http::StatusCode::NOT_FOUND,
                    serde_json::json!({"ok": false, "error": "计划不存在或已终态（applied/expired/dismissed）"})); }
                conn.execute("INSERT INTO adjudication_audit(plan_id,event,detail,ts) VALUES(?,?,?,?)",
                    rusqlite::params![id, "dismissed", "统一审阅流弃置", &now_utc()]).ok();
                (axum::http::StatusCode::OK,
                    serde_json::json!({"ok": true, "action": "dismissed",
                        "effect": "计划已弃置（终态，可重新预览再生成）"}))
            }).await
            .unwrap_or_else(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({"ok": false, "error": format!("计划弃置工作线程异常: {e}")})));
            return (code, Json(v)).into_response();
        }
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"ok": false, "error": "plan 仅支持 apply/dismiss"}))).into_response();
    }
    if kind == "health" && action == "reparse" {
        // 运维动作（触发语料增量重解析入队）——身份作用域内整面拒（最小暴露；
        // root/本机照常——统一审阅流 health 卡片的本机入口不受影响）
        if scope.is_some() {
            return (axum::http::StatusCode::FORBIDDEN,
                Json(serde_json::json!({"ok": false,
                    "error": "语料重解析为运维动作，身份作用域内不可用，请用本机/root 形态"}))).into_response();
        }
        // S1-A：source:stale / source:error 一键重解析——入队增量 ingest，
        // 仅指纹变化的文件重算，成功后 error 行自动清除、stale 回归 indexed
        if !["source:stale", "source:error"].contains(&id.as_str()) {
            return (axum::http::StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"ok": false, "error": "reparse 仅支持 source:stale/source:error"}))).into_response();
        }
        let Json(r) = source_reparse_api(axum::extract::Path("all".to_string())).await;
        return Json(serde_json::json!({"ok": true, "action": "reparse", "effect":
            "已入队语料增量重解析（队列执行后 error/stale 自动消除）", "enqueue": r})).into_response();
    }
    if kind != "flag" {
        return (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"ok": false, "error": "未知审阅对象类型"}))).into_response();
    }
    let conn = mem_db();
    // kind=flag 入口统一归属校验（该 flag 的 mem_ids 空间 ∈ 授权集；覆盖裁决两段式
    // 与 keep_visible/archive/defer/suggest_invalidate 全部动作；root None 直过；
    // 查不到 memories 行的 id 不阻断——flag_in_space_scope 同款口径）
    if let Some(allowed) = &scope {
        if let Ok(raw) = conn.query_row("SELECT mem_ids FROM flags WHERE id=? AND status='open'",
            [&id], |r| r.get::<_, String>(0)) {
            for mid in serde_json::from_str::<Vec<String>>(&raw).unwrap_or_default() {
                if let Ok(sp) = conn.query_row(
                    "SELECT COALESCE(space_id,'default') FROM memories WHERE id=?", [&mid],
                    |r| r.get::<_, String>(0)) {
                    if !allowed.iter().any(|s| s == &sp) {
                        return (axum::http::StatusCode::FORBIDDEN,
                            Json(serde_json::json!({"ok": false, "error": format!(
                                "跨空间写越权：flag 关联记忆 {mid} 属空间 {sp}，不在你的可访问空间（{}）",
                                allowed.join(","))}))).into_response();
                    }
                }
            }
        }
    }
    // 裁决类动作两段式——预览返回 plan（零写入），带 confirm_plan_id 才应用。
    // （G-5，）：补 mark_outdated——evt_action_allowed（adjudicate.rs
    // ）对 feedback_conflict/outdated 事件放行该动作、MCP 工具描述与动作处理器
    // （evt_plan_changes/evt_apply）齐备，唯本分发清单漏列 → 实调落兜底 400「未知动作」，
    // 反馈类事件人工标注 superseded 的唯一通道不可达（review_auto AI 侧同动作可达）。
    // CF-1：补 merge——entity_canon 一键并入（merge 仅 entity_canon，
    // 其他 kind 在 evt_action_allowed 拒 409）。
    if matches!(action.as_str(), "keep_newer" | "keep_older" | "keep_both"
        | "archive_crystal" | "mark_asserted" | "mark_unverified" | "mark_outdated"
        | "merge" | "no_change") {
        return match adjudicate_evt(&conn, &id, &action,
                body["confirm_plan_id"].as_str().unwrap_or("")) {
            Ok(v) => {
                let applied = v.get("phase").and_then(|p| p.as_str()) == Some("applied");
                (if applied { axum::http::StatusCode::OK } else { axum::http::StatusCode::ACCEPTED },
                    Json(v)).into_response()
            }
            Err(e) => (axum::http::StatusCode::CONFLICT,
                Json(serde_json::json!({"ok": false, "error": e}))).into_response(),
        };
    }
    match action.as_str() {
        "keep_visible" => {
            let n = conn.query_row("SELECT COUNT(*) FROM flags WHERE id=? AND status='open'", [&id], |r| r.get::<_, i64>(0)).inspect_err(qr_noise).unwrap_or(0);
            if n == 0 { return (axum::http::StatusCode::NOT_FOUND,
                Json(serde_json::json!({"ok": false, "error": "flag 不存在或已关闭"}))).into_response(); }
            Json(serde_json::json!({"ok": true, "action": "keep_visible",
                "effect": "保持可见——未修改任何数据"})).into_response()
        }
        "archive" => {
            let n = conn.execute("UPDATE flags SET status='resolved' WHERE id=? AND status='open'", [&id]).unwrap_or(0);
            if n == 0 { return (axum::http::StatusCode::NOT_FOUND,
                Json(serde_json::json!({"ok": false, "error": "flag 不存在或已关闭"}))).into_response(); }
            Json(serde_json::json!({"ok": true, "action": "archive",
                "effect": "已归档（status=resolved）——不再出现在待处理列表"})).into_response()
        }
        // 二批：观察项到期 → 生成失效建议（红线：只建议不自动失效；边操作须去图谱页人工确认）
        "suggest_invalidate" => {
            let row: Option<(String, String)> = conn.query_row(
                "SELECT mem_ids, reason FROM flags WHERE id=? AND status='open'", [&id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).ok();
            let Some((mem_ids, _flag_reason)) = row else {
                return (axum::http::StatusCode::NOT_FOUND,
                    Json(serde_json::json!({"ok": false, "error": "flag 不存在或已关闭"}))).into_response();
            };
            let mids: Vec<String> = serde_json::from_str(&mem_ids).unwrap_or_default();
            let content: String = mids.first()
                .and_then(|mid| conn.query_row(
                    "SELECT COALESCE(content,'') FROM memories WHERE id=?", [mid],
                    |r| r.get::<_, String>(0)).ok())
                .unwrap_or_default();
            if content.is_empty() {
                return (axum::http::StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({"ok": false,
                        "error": "flag 无关联记忆正文，无法生成失效建议"}))).into_response();
            }
            // 提及实体（检索面镜像 instr）→ 真相源有效边清单
            // expect → ok:false（panic=连接中断，前端只见网络错）
            let Ok(kconn) = Connection::open(&kernel_db()) else {
                return (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({"ok": false, "error": "kernel.db 不可用"}))).into_response();
            };
            let ents: Vec<String> = kconn.prepare(
                    "SELECT name FROM entities WHERE instr(?1, name)>0 ORDER BY count DESC LIMIT 5")
                .and_then(|mut st| st.query_map([&content], |r| r.get::<_, String>(0))
                    .map(|it| it.filter_map(row_ok).collect()))
                .unwrap_or_default();
            let mut edge_lines: Vec<String> = vec![];
            if let Ok(econn) = kg_conn() {
                for ent in &ents {
                    let rows: Vec<(String, String, String)> = econn.prepare(
                            "SELECT a, b, type FROM kg_relations \
                             WHERE (a=?1 OR b=?1) AND COALESCE(invalid_at,'')='' LIMIT 6")
                        .and_then(|mut st| st.query_map([ent], |r| {
                            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
                        }).map(|it| it.filter_map(row_ok).collect()))
                        .unwrap_or_default();
                    for (a, b, t) in rows {
                        edge_lines.push(format!("{a} -{t}- {b}"));
                    }
                }
            }
            if edge_lines.is_empty() {
                return (axum::http::StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({"ok": false,
                        "error": "未在该记忆提及的实体上找到有效关系边——无可失效对象"}))).into_response();
            }
            // 去重：同源记忆已有 open 失效建议则不重复生成
            let dup: i64 = conn.query_row(
                "SELECT COUNT(*) FROM flags WHERE kind='invalidation_suggest' AND status='open' AND mem_ids=?",
                [&mem_ids], |r| r.get::<_, i64>(0)).inspect_err(qr_noise).unwrap_or(0);
            if dup > 0 {
                return (axum::http::StatusCode::CONFLICT,
                    Json(serde_json::json!({"ok": false,
                        "error": "该记忆已有待处理的失效建议（审阅页查看）"}))).into_response();
            }
            let fid = format!("f_{}", &uuid_v4()[..10]);
            let until = (chrono::Utc::now() + chrono::Duration::days(14))
                .to_rfc3339();
            let suggest = format!(
                "失效建议（源自观察项 {} 超期）：以下边可能随知识过期，请去图谱页逐条人工失效——{}",
                id, edge_lines.join("；"));
            conn.execute(
                "INSERT INTO flags(id,kind,mem_ids,reason,status,created_at,expires_at) \
                 VALUES(?,'invalidation_suggest',?,?,'open',?,?)",
                rusqlite::params![fid, mem_ids, suggest, now_utc(), until])
                .map_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
            let _ = conn.execute(
                "INSERT INTO audit_log(ts,user,action,target_id,details) VALUES(datetime('now'),?,?,?,?)",
                rusqlite::params![format!("review/{id}"), "kg.invalidate_suggest", fid,
                    serde_json::json!({"edges": edge_lines.len(), "entities": ents}).to_string()]);
            Json(serde_json::json!({"ok": true, "action": "suggest_invalidate",
                "suggestion_id": fid, "edges": edge_lines, "entities": ents,
                "effect": "已生成失效建议（审阅页可见，14 天有效）——边本身未被修改，请去图谱页人工确认"})).into_response()
        }
        "defer" => {
            let days = body["defer_days"].as_i64().unwrap_or(7).clamp(1, 90);
            let until = (chrono::Utc::now() + chrono::Duration::days(days))
                .format("%Y-%m-%dT%H:%M:%S+00:00").to_string();
            // defer 真隐藏语义——deferred_until 期间
            // feed/flags 查询层直接过滤（到期自然回归显示）；expires_at（观察期钟，
            // 控「到期自动无变化」）同步顺延，回归时观察期仍在
            let n = conn.execute(
                "UPDATE flags SET expires_at=?, deferred_until=? WHERE id=? AND status='open'",
                rusqlite::params![until, until, id]).unwrap_or(0);
            if n == 0 { return (axum::http::StatusCode::NOT_FOUND,
                Json(serde_json::json!({"ok": false, "error": "flag 不存在或已关闭"}))).into_response(); }
            Json(serde_json::json!({"ok": true, "action": "defer", "defer_until": until,
                "effect": format!("已延期 {days} 天（至 {}）——期间不再列入待处理，到期自动回归", &until[..10])})).into_response()
        }
        // （G-9，）：默认分支文案补全动作集——原「keep_visible/archive/defer」
        // 漏 suggest_invalidate 与裁决两段式八动作（mark_outdated 分发补齐后尤易误导：
        // 调用方按文案传合法动作仍 400）。文案类改动，动作集与上方分发逐项对齐。
        _ => (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"ok": false, "error":
                "未知动作，可选 keep_visible/archive/defer/suggest_invalidate；裁决两段式（先预览后带 confirm_plan_id 应用）keep_newer/keep_older/keep_both/archive_crystal/mark_asserted/mark_unverified/mark_outdated/no_change"})))
            .into_response(),
    }
}

/// duplicate 中心簇聚合查询：复用 flags_api 同款空间可达性闸，返回按簇大小降序排列的候选簇
pub(crate) async fn review_duplicate_clusters_api(
    headers: axum::http::HeaderMap,
    uri: axum::http::Uri,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Json<serde_json::Value> {
    let scope: Option<Vec<String>> = match identity_principal_of(&headers, &uri) {
        Some(pr) => match api_space_gate_multi(
            q.get("space").map(|s| s.trim()).unwrap_or(""),
            &pr.spaces,
        ) {
            Ok(v) => Some(v),
            Err(e) => return Json(crate::api_err::err_json("SPACE_FORBIDDEN", e)),
        },
        None => q
            .get("space")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| {
                s.split(',')
                    .map(str::trim)
                    .filter(|x| !x.is_empty())
                    .map(str::to_string)
                    .collect::<Vec<String>>()
            }),
    };
    let min_flags = q
        .get("min_flags")
        .and_then(|s| s.trim().parse::<usize>().ok())
        .map(|n| n.clamp(1, 50))
        .unwrap_or(2);
    let v = tokio::task::spawn_blocking(move || {
        crate::adjudicate::duplicate_clusters_on(&mem_db(), scope.as_deref(), min_flags)
    })
    .await
    .unwrap_or_else(|e| serde_json::json!({"error": format!("duplicate_clusters 工作线程异常: {e}")}));
    Json(v)
}

/// duplicate 中心簇两段式批量裁决端点（I3 同口径写空间归属校验）
pub(crate) async fn review_duplicate_cluster_act_api(
    headers: axum::http::HeaderMap,
    uri: axum::http::Uri,
    Json(body): Json<serde_json::Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let scope = write_scope_spaces(&headers, &uri, &body);
    let flag_ids: Vec<String> = body["flag_ids"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let action = body["action"].as_str().unwrap_or("").to_string();
    let hub_id = body["hub_id"].as_str().unwrap_or("").to_string();
    let confirm_plan_id = body["confirm_plan_id"].as_str().unwrap_or("").to_string();
    let defer_days = body["defer_days"].as_i64().unwrap_or(7);

    let res = tokio::task::spawn_blocking(move || -> (axum::http::StatusCode, serde_json::Value) {
        let conn = mem_db();
        if let Some(allowed) = &scope {
            for fid in &flag_ids {
                if let Ok(raw) = conn.query_row(
                    "SELECT mem_ids FROM flags WHERE id=? AND status='open'",
                    [fid],
                    |r| r.get::<_, String>(0),
                ) {
                    for mid in serde_json::from_str::<Vec<String>>(&raw).unwrap_or_default() {
                        if let Ok(sp) = conn.query_row(
                            "SELECT COALESCE(space_id,'default') FROM memories WHERE id=?",
                            [&mid],
                            |r| r.get::<_, String>(0),
                        ) {
                            if !allowed.iter().any(|s| s == &sp) {
                                return (
                                    axum::http::StatusCode::FORBIDDEN,
                                    serde_json::json!({
                                        "ok": false,
                                        "error": format!(
                                            "跨空间写越权：flag {fid} 关联记忆 {mid} 属空间 {sp}，不在你的可访问空间（{}）",
                                            allowed.join(",")
                                        )
                                    }),
                                );
                            }
                        }
                    }
                }
            }
        }
        match crate::adjudicate::adjudicate_duplicate_cluster(
            &conn,
            &flag_ids,
            &action,
            &hub_id,
            &confirm_plan_id,
            defer_days,
        ) {
            Ok(v) => {
                let applied = v.get("phase").and_then(|p| p.as_str()) == Some("applied");
                let st = if applied {
                    axum::http::StatusCode::OK
                } else {
                    axum::http::StatusCode::ACCEPTED
                };
                (st, v)
            }
            Err(e) => {
                let st = if e.starts_with("不支持的簇批量动作")
                    || e.starts_with("缺少待处理标记")
                    || e.starts_with("单次簇批量裁决最多")
                    || e.starts_with("keep_hub 须指定")
                {
                    axum::http::StatusCode::BAD_REQUEST
                } else {
                    axum::http::StatusCode::CONFLICT
                };
                (st, serde_json::json!({"ok": false, "error": e}))
            }
        }
    })
    .await;

    match res {
        Ok((st, v)) => (st, Json(v)).into_response(),
        Err(e) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"ok": false, "error": format!("簇批量裁决工作线程异常: {e}")})),
        )
            .into_response(),
    }
}

// /：健康容量指标（全部可由底层数据复算）
pub(crate) async fn health_metrics_api() -> Json<serde_json::Value> {
    // 双库聚合查询段入 spawn_blocking；
    // 响应形状逐字保留
    let v = tokio::task::spawn_blocking(|| -> serde_json::Value {
        let m = mem_db();
        let k = Connection::open(kernel_db()).ok();
        let q = |conn: &Connection, sql: &str| -> i64 { conn.query_row(sql, [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0) };
        let memories_total = q(&m, "SELECT COUNT(*) FROM memories WHERE status='active'");
        let memories_7d = q(&m, "SELECT COUNT(*) FROM memories WHERE status='active' \
             AND datetime(created_at)>=datetime('now','-7 day')");
        let open_flags = q(&m, "SELECT COUNT(*) FROM flags WHERE status='open'");
        let resolved_7d = q(&m, "SELECT COUNT(*) FROM flags WHERE status!='open' \
             AND datetime(created_at)>=datetime('now','-7 day')");
        let pending_n = k.as_ref().map(|c| { let _ = ensure_pending(c);
            q(c, "SELECT COUNT(*) FROM pending") }).unwrap_or(0);
        // automation_runs 在 queue.db（ 留痕器逮到此前错查 kernel.db 静默恒 0）
        let (runs_done_7d, runs_open) = Connection::open(kernel_db()).ok().map(|c| (
            q(&c, "SELECT COUNT(*) FROM automation_runs WHERE status IN ('completed','stopped','skipped') \
                  AND datetime(finished_at)>=datetime('now','-7 day')"),
            q(&c, "SELECT COUNT(*) FROM automation_runs WHERE status IN ('queued','running')"),
        )).unwrap_or((0, 0));
        let chunks_total = k.as_ref().map(|c| q(c, "SELECT COUNT(*) FROM chunks")).unwrap_or(0);
        let growth_per_day = memories_7d as f64 / 7.0;
        let doubling_days = if growth_per_day > 0.0 {
            (2f64.ln() * memories_total as f64 / growth_per_day) as i64
        } else { -1 };
        let backlog = open_flags + pending_n + runs_open;
        let throughput_per_day = (resolved_7d as f64 + runs_done_7d as f64) / 7.0;
        let eta_days = if throughput_per_day > 0.0 { (backlog as f64 / throughput_per_day) as i64 } else { -1 };
        serde_json::json!({
            "coverage": {"memories": memories_total, "chunks": chunks_total,
                "relations_per_memory": if memories_total > 0 { (k.as_ref().map(|c| q(c, "SELECT COUNT(*) FROM kg_relations")).unwrap_or(0) as f64 / memories_total as f64 * 100.0).round() / 100.0 } else { 0.0 }},
            "growth": {"memories_7d": memories_7d, "growth_per_day": growth_per_day,
                "doubling_days": doubling_days},
            "backlog": {"open_flags": open_flags, "pending": pending_n, "runs_open": runs_open,
                "total": backlog},
            "throughput": {"flags_resolved_7d": resolved_7d, "runs_done_7d": runs_done_7d,
                "actions_per_day": throughput_per_day},
            "eta_days": eta_days,
            "note": "翻倍天数=ln2×总量/日增；ETA=积压/日吞吐；-1 表示无法估算（无增长或无吞吐）"})
    }).await
    .unwrap_or_else(|e| serde_json::json!({"error": format!("健康指标工作线程异常: {e}")}));
    Json(v)
}

pub(crate) async fn follow_ups_api() -> Json<serde_json::Value> {
    // 跟进事项查询段入 spawn_blocking
    let v = tokio::task::spawn_blocking(|| -> serde_json::Value {
        let conn = mem_db();
        let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
        let mut stmt = conn.prepare(
            "SELECT id,title,follow_up_at FROM memories WHERE status='active' \
             AND follow_up_at!='' AND follow_up_at<=? ORDER BY follow_up_at").unwrap();
        let rows: Vec<serde_json::Value> = stmt.query_map([today], |r| {
            Ok(serde_json::json!({"id": r.get::<_,String>(0)?,
                "title": r.get::<_,String>(1)?, "follow_up_at": r.get::<_,String>(2)?}))
        }).unwrap().flatten().collect();
        serde_json::Value::Array(rows)
    }).await
    .unwrap_or_else(|e| serde_json::json!({"error": format!("跟进事项工作线程异常: {e}")}));
    Json(v)
}
pub(crate) async fn follow_up_api(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let id = body["id"].as_str().unwrap_or("").to_string();
    let when = body["when"].as_str().unwrap_or("").to_string();
    let re = regex::Regex::new(r"^\d{4}-\d{2}-\d{2}$").unwrap();
    if !when.is_empty() && !re.is_match(&when) {
        return Json(serde_json::json!({"ok": false, "error": "日期格式 YYYY-MM-DD"}));
    }
    // 写段入 spawn_blocking。
    // 事务边界：无显式事务——memories 单条 UPDATE follow_up_at（memory.db 自动提交）；
    // 闭包内纯同步无 await。
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        let conn = mem_db();
        let n = conn.execute("UPDATE memories SET follow_up_at=? WHERE id=?",
                             rusqlite::params![when, id]).unwrap();
        if n == 0 {
            return crate::api_err::err_json("MEMORY_NOT_FOUND", "memory not found");
        }
        serde_json::json!({"ok": true, "id": id,
            "follow_up_at": if when.is_empty() { serde_json::Value::Null } else { when.into() }})
    }).await
    .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("跟进设置工作线程异常: {e}")}));
    Json(v)
}

pub(crate) async fn crystals_api() -> Json<serde_json::Value> {
    // 结晶清单查询段入 spawn_blocking
    let v = tokio::task::spawn_blocking(|| -> serde_json::Value {
        let conn = mem_db();
        let mut stmt = conn.prepare(
            "SELECT id,title,content,mem_ids,score,updated_at FROM crystals \
             WHERE COALESCE(archived,0)=0 ORDER BY updated_at DESC LIMIT 20").unwrap();
        let rows: Vec<serde_json::Value> = stmt.query_map([], |r| {
            Ok(serde_json::json!({"id": r.get::<_,String>(0)?, "title": r.get::<_,String>(1)?,
                "content": r.get::<_,String>(2)?, "mem_ids": r.get::<_,String>(3)?,
                "score": r.get::<_,f64>(4)?, "updated_at": r.get::<_,String>(5)?}))
        }).unwrap().flatten().collect();
        serde_json::Value::Array(rows)
    }).await
    .unwrap_or_else(|e| serde_json::json!({"error": format!("结晶列表工作线程异常: {e}")}));
    Json(v)
}
// wiki/结晶为跨空间全局层（crystals 表无空间维度，
// 聚合全库记忆正文），身份 key 定性拒——auth.rs identity_api_allowed 注释自认的
// 「已知边界（crystal 视图跨空间）」在此落地收口（与图谱 UNSUPPORTED 同语义）。
// root/本机（identity_principal_of=None）保持原有行为（兼容锚）。
pub(crate) async fn crystal_detail_api(
    headers: axum::http::HeaderMap,
    uri: axum::http::Uri,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    if identity_principal_of(&headers, &uri).is_some() {
        return (axum::http::StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error":
                "wiki/结晶为跨空间全局层，身份 key 不可用，请用本机/root 形态"}))).into_response();
    }
    let id = q.get("id").cloned().unwrap_or_default();
    let conn = mem_db();
    let row = conn.query_row(
        "SELECT id,title,content,mem_ids,score,updated_at FROM crystals WHERE id=?", [&id],
        |r| Ok(serde_json::json!({"id": r.get::<_,String>(0)?, "title": r.get::<_,String>(1)?,
            "content": r.get::<_,String>(2)?, "mem_ids": r.get::<_,String>(3)?,
            "score": r.get::<_,f64>(4)?, "updated_at": r.get::<_,String>(5)?}))).ok();
    let mut d = match row { Some(d) => d, None =>
        return Json(serde_json::json!({})).into_response() };
    // 贡献来源记忆标题
    if let Some(ids) = d["mem_ids"].as_str() {
        let mut src = vec![];
        for mid in ids.split(',').filter(|x| !x.is_empty()).take(10) {
            if let Ok(t) = conn.query_row(
                "SELECT title,status FROM memories WHERE id=?", [mid.trim()],
                |r| Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?))) {
                src.push(serde_json::json!({"id": mid.trim(), "title": t.0, "status": t.1}));
            }
        }
        d["sources"] = serde_json::Value::Array(src);
    }
    Json(d).into_response()
}

pub(crate) async fn threads_api() -> Json<serde_json::Value> {
    // 内联副本改调唯一真相源 crate:queue:corpus_inbox_dir
    let inbox = crate::queue::corpus_inbox_dir();
    let mut items: Vec<(std::time::SystemTime, serde_json::Value)> = vec![];
    if let Ok(rd) = std::fs::read_dir(&inbox) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if !name.contains("-session-") || !name.ends_with(".md") { continue; }
            let meta = match e.metadata() { Ok(m) => m, Err(_) => continue };
            let head = std::fs::read_to_string(e.path()).unwrap_or_default();
            let head: String = head.chars().take(400).collect();
            let tool = head.lines().find(|l| l.starts_with("source:"))
                .and_then(|l| l.trim_start_matches("source: session_").trim().to_string().into())
                .unwrap_or_default();
            items.push((meta.modified().unwrap_or(std::time::UNIX_EPOCH),
                serde_json::json!({"file": name, "size": meta.len(), "tool": tool})));
        }
    }
    items.sort_by(|a, b| b.0.cmp(&a.0));
    Json(serde_json::Value::Array(items.into_iter().take(100)
        .map(|(_, v)| v).collect()))
}
pub(crate) async fn thread_detail_api(
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Json<serde_json::Value> {
    let file = q.get("file").cloned().unwrap_or_default();
    if file.contains("..") { return Json(serde_json::json!({"error": "bad path"})); }
    // 内联副本改调唯一真相源 crate:queue:corpus_inbox_dir
    let inbox = crate::queue::corpus_inbox_dir();
    match std::fs::read_to_string(inbox.join(&file)) {
        Ok(t) => Json(serde_json::json!({"file": file, "content": t})),
        Err(_) => Json(serde_json::json!({})),
    }
}

// artifacts 表无空间列 + 并入 wiki 虚拟条目（跨空间
// 全局层）——身份 key 定性拒（受限身份实测 artifacts_list 全库产物清单泄漏；/mcp 面
// 由 artifacts_list 移入 SPACE_UNSUPPORTED_TOOLS 拒；/api/artifacts 不在
// identity_api_allowed 白名单，本守卫为纵深防御）。root/本机保持原有行为（兼容锚）。
pub(crate) async fn artifacts_api(headers: axum::http::HeaderMap, uri: axum::http::Uri)
    -> axum::response::Response {
    use axum::response::IntoResponse;
    if identity_principal_of(&headers, &uri).is_some() {
        return (axum::http::StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error":
                "产物清单为跨空间全局层，身份 key 不可用，请用本机/root 形态"}))).into_response();
    }
    let conn = mem_db();
    // 每 id 取最新版本（(id,version) 复合 PK 追加不覆盖）
    let mut stmt = conn.prepare(
        "SELECT a.id,a.version,a.title,a.kind,a.updated_at FROM artifacts a \
         JOIN (SELECT id,MAX(version) v FROM artifacts GROUP BY id) b \
         ON a.id=b.id AND a.version=b.v ORDER BY a.updated_at DESC LIMIT 100").unwrap();
    let mut rows: Vec<serde_json::Value> = stmt.query_map([], |r| {
        Ok(serde_json::json!({"id": r.get::<_,String>(0)?, "version": r.get::<_,i64>(1)?,
            "title": r.get::<_,String>(2)?, "kind": r.get::<_,String>(3)?,
            "updated_at": r.get::<_,String>(4)?}))
    }).unwrap().flatten().collect();
    // Wiki 知识库页面并入产物清单（AI 加工交付物带证据链，与产物同性质；
    // 虚拟条目 kind=wiki 不落 artifacts 表，详情由 wiki 目录直读）
    if let Ok(rd) = std::fs::read_dir(data_file("wiki")) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if !name.ends_with(".md") { continue }
            let title = name.trim_end_matches(".md").to_string();
            let mtime = e.metadata().ok()
                .and_then(|m| m.modified().ok())
                .map(|st| chrono::DateTime::<chrono::Utc>::from(st).format("%Y-%m-%dT%H:%M:%SZ").to_string());
            rows.push(serde_json::json!({"id": format!("wiki:{title}"), "version": 0,
                "title": title, "kind": "wiki", "updated_at": mtime.unwrap_or_default()}));
        }
    }
    rows.sort_by(|a, b| b["updated_at"].as_str().unwrap_or("")
        .cmp(a["updated_at"].as_str().unwrap_or("")));
    rows.truncate(160);
    Json(serde_json::Value::Array(rows)).into_response()
}
pub(crate) async fn artifact_detail_api(
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Json<serde_json::Value> {
    let id = q.get("id").cloned().unwrap_or_default();
    // wiki: 前缀 = 知识库虚拟条目，从 data/wiki 直读（id 消毒防穿越）
    if let Some(topic) = id.strip_prefix("wiki:") {
        let safe: String = topic.chars().filter(|c|
            c.is_alphanumeric() || "._-".contains(*c) || ('\u{4e00}'..='\u{9fff}').contains(c)).collect();
        if safe.is_empty() { return Json(serde_json::json!({"error": "wiki 页不存在"})); }
        let path = std::path::PathBuf::from(data_file("wiki")).join(format!("{safe}.md"));
        let Ok(content) = std::fs::read_to_string(&path) else {
            return Json(serde_json::json!({"error": "wiki 页不存在"})); };
        let mtime = std::fs::metadata(&path).ok().and_then(|m| m.modified().ok())
            .map(|st| chrono::DateTime::<chrono::Utc>::from(st).format("%Y-%m-%dT%H:%M:%SZ").to_string())
            .unwrap_or_default();
        // wiki 页版本链 = artifacts 表 wiki:{entity} 行（覆写落盘前
        // 旧文快照，kind=wiki_rev）。version = 快照数+1（活文件是第 N 版）；history 行
        // {version,created_at,size,content_md}（对齐 artifacts 自身 history 的逐版本形状）。
        // 无快照（首生成/旧数据）→ version:1/history:[]。直读活文件返回全文的主体行为
        // 零变化（content_md 照旧来自活文件）。快照 id 用原始 topic（快照写入即按原始
        // entity 落键）；文件读沿用 safe 消毒（防穿越口径不变）。
        let history = wiki_rev_history(&format!("wiki:{topic}"));
        let version = history.len() as i64 + 1;
        return Json(serde_json::json!({"id": id, "version": version, "title": safe,
            "kind": "wiki", "content_md": content, "source_refs": "",
            "updated_at": mtime, "history": history}));
    }
    let conn = mem_db();
    let mut stmt = conn.prepare(
        "SELECT id,version,title,kind,content_md,source_refs,created_at,updated_at \
         FROM artifacts WHERE id=? ORDER BY version").unwrap();
    let rows: Vec<serde_json::Value> = stmt.query_map([&id], |r| {
        Ok(serde_json::json!({"id": r.get::<_,String>(0)?, "version": r.get::<_,i64>(1)?,
            "title": r.get::<_,String>(2)?, "kind": r.get::<_,String>(3)?,
            "content_md": r.get::<_,String>(4)?, "source_refs": r.get::<_,String>(5)?,
            "created_at": r.get::<_,String>(6)?, "updated_at": r.get::<_,String>(7)?}))
    }).unwrap().flatten().collect();
    if rows.is_empty() { return Json(serde_json::json!({})); }
    let top = rows.last().cloned().unwrap();
    Json(serde_json::json!({"id": top["id"], "version": top["version"],
        "title": top["title"], "kind": top["kind"], "content_md": top["content_md"],
        "source_refs": top["source_refs"], "updated_at": top["updated_at"],
        "history": rows}))
}
/// 产物追加核心（自动生产者共用）——有 id 追加新版本，无 id 新建
/// artifact_save 同款
/// identity_principal_of 拒守卫加到本端点——artifacts 无空间列（跨空间全局层，
/// D3 方案 a 定性），与 artifact_save/artifacts_list 对称收口；/api/artifact_append
/// 不在 identity_api_allowed POST 白名单，本守卫为纵深防御。root/本机保持原有行为。
pub(crate) async fn artifact_append_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    if identity_principal_of(&headers, &uri).is_some() {
        return Json(serde_json::json!({"ok": false, "error":
            "产物写入为跨空间全局层（artifacts 无空间列），身份 key 不可用，请用本机/root 形态"}));
    }
    // 写段入 spawn_blocking。
    // 事务边界：无显式事务——artifact_append 的版本链 INSERT（memory.db 自动提交，
    // 实现口径不变）；闭包内纯同步无 await。
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        let conn = mem_db();
        match artifact_append(&conn,
            body["id"].as_str().unwrap_or(""),
            body["title"].as_str().unwrap_or(""),
            body["kind"].as_str().unwrap_or("note"),
            body["content_md"].as_str().unwrap_or(""),
            &body["source_refs"]) {
            Ok(ver) => serde_json::json!({"ok": true, "id": body["id"], "version": ver}),
            Err(e) => serde_json::json!({"ok": false, "error": e}),
        }
    }).await
    .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("产物追加工作线程异常: {e}")}));
    Json(v)
}

// artifact_create/artifact_update（同端点 POST /api/
// artifact_save）身份定性拒——artifacts 表无空间列 + 并入 wiki 虚拟条目（跨空间全局
// 层，D3 方案 a 同款定性），与 artifacts_list（I2 已拒）对称收口，关闭「身份能写
// 不能读」不对称；/mcp 面由两工具移入 SPACE_UNSUPPORTED_TOOLS 拒；/api/artifact_save
// 不在 identity_api_allowed POST 白名单，本守卫为纵深防御。root/本机保持原有行为。
pub(crate) async fn artifact_save_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    if identity_principal_of(&headers, &uri).is_some() {
        return Json(serde_json::json!({"ok": false, "error":
            "产物写入为跨空间全局层（artifacts 无空间列），身份 key 不可用，请用本机/root 形态"}));
    }
    // 写段入 spawn_blocking。
    // 事务边界：无显式事务——MAX(version) 读 + INSERT..SELECT 版本快照 / 新建 INSERT
    // （memory.db 自动提交）；闭包内纯同步无 await。 审计修复注释随段搬移（口径不变）。
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        let conn = mem_db();
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        if let Some(id) = body["id"].as_str().filter(|s| !s.is_empty()) {
            let top: Option<i64> = conn.query_row(
                "SELECT MAX(version) FROM artifacts WHERE id=?", [id], |r| r.get(0)).inspect_err(qr_noise).ok();
            let Some(top) = top else {
                return serde_json::json!({"ok": false, "error": "产物不存在"});
            };
            // 审计修复【P2】：source_refs 缺省（未传/显式 null）不再落字面 "null"——
            // update 沿用旧版值（与 title 同口径）并回 source_refs_inherited 标记；
            // 显式给值保持 JSON 序列化存储口径
            let (srefs, inherited) = match body.get("source_refs") {
                Some(v) if !v.is_null() => (v.to_string(), false),
                _ => (conn.query_row("SELECT source_refs FROM artifacts WHERE id=? AND version=?",
                        rusqlite::params![id, top], |r| r.get::<_, String>(0)).unwrap_or_default(), true),
            };
            // 审计修复【P2】（同票附带）：INSERT..SELECT 无列名清单，目标列序为
            // (id,version,title,...)——原参序 (title,top+1) 使 title 落 version 列、
            // 版本号落 title 列（SQLite 弱类型静默存下），二次 update MAX(version) 取到
            // 文本即报「产物不存在」。参序对齐列序 (top+1,title) 修正。
            conn.execute(
                "INSERT INTO artifacts SELECT id,?,?,kind,?,?,created_at,? FROM artifacts \
                 WHERE id=? AND version=?",
                rusqlite::params![
                    top + 1,
                    body["title"].as_str().filter(|s| !s.is_empty()).unwrap_or(
                        &conn.query_row("SELECT title FROM artifacts WHERE id=? AND version=?",
                            rusqlite::params![id, top], |r| r.get::<_, String>(0)).unwrap_or_default()),
                    body["content_md"].as_str().unwrap_or(""),
                    srefs,
                    now, id, top]).unwrap();
            serde_json::json!({"ok": true, "id": id, "version": top + 1,
                "source_refs_inherited": inherited})
        } else {
            let title = body["title"].as_str().unwrap_or("");
            if title.is_empty() { return serde_json::json!({"ok": false, "error": "title 必填"}); }
            let kind = body["kind"].as_str().unwrap_or("note");
            let id = format!("art_{}", &uuid_v4()[..12]);
            // 审计修复【P2】：create 缺省 source_refs 写空串（原 Value:Null.to_string
            // 落字面 "null" 污染库）；显式给值保持 JSON 序列化
            let srefs = match body.get("source_refs") {
                Some(v) if !v.is_null() => v.to_string(),
                _ => String::new(),
            };
            conn.execute(
                "INSERT INTO artifacts(id,version,title,kind,content_md,source_refs,created_at,updated_at) VALUES(?,?,?,?,?,?,?,?)",
                rusqlite::params![id, 1, title, kind,
                    body["content_md"].as_str().unwrap_or(""),
                    srefs, now, now]).unwrap();
            serde_json::json!({"ok": true, "id": id, "version": 1})
        }
    }).await
    .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("产物保存工作线程异常: {e}")}));
    Json(v)
}

// ═══ ：wiki 页修订历史 + 回滚（复用 artifacts 版本链）═══
// wiki 页是纯文件 data/wiki/{entity}.md，生成即覆写零历史。本节把覆写落盘前的旧文
// 快照进 artifacts（id="wiki:{entity}"、kind="wiki_rev"，与产物自身 art_* id 空间
// 互不重叠），版本元数据全在 artifacts 表——wiki 正文保持纯正文，不加 frontmatter。
// 句柄复用既有 mem_db plumbing（与 artifact_save/artifact_append 写路径同一条连接
// 路径，不开第二条连接），版本链写入复用 kg:artifact_append（BEGIN IMMEDIATE +
// MAX(version)+1，首张 v1）。artifacts 自身 save/detail 语义零变化（只加 wiki: 前缀
// 的读写分支与快照写入）。

/// wiki 覆写落盘统一入口——旧文快照进 artifacts 版本链后再写盘。
/// 两个落盘点（agent:wiki_generate 核心 / lib:wiki_gen_api 落盘段）共调本函数，
/// 快照钩子单点；无旧文件（首生成）不快照；幂等缓存秒回路径（!force 且文件存在）
/// 在调用方函数头已 return，不进本函数，天然不触发快照。
/// 路径构造与原两处落盘点逐字符同构（wiki_dir + {entity}.md），行为面只多快照一步；
/// 快照失败尽力而为（warn 留痕不阻断落盘——wiki 落盘本身即失败容忍口径）。
pub(crate) fn wiki_write_with_rev(entity: &str, out: &str) -> std::io::Result<()> {
    let wiki_dir = data_file("wiki");
    std::fs::create_dir_all(&wiki_dir)?;
    let target = std::path::Path::new(&wiki_dir).join(format!("{entity}.md"));
    // 覆写前旧文快照：读得到旧文才快照（读不到=首生成或文件异常，无从快照）
    if let Ok(old) = std::fs::read_to_string(&target) {
        wiki_rev_snapshot(entity, &old);
    }
    std::fs::write(&target, out)
}

/// 旧文快照进 artifacts 版本链（自开 mem_db 连接的便捷壳；落盘点接线用）。
pub(crate) fn wiki_rev_snapshot(entity: &str, old_content: &str) -> Option<i64> {
    let conn = mem_db();
    wiki_rev_snapshot_conn(&conn, entity, old_content)
}

/// 快照核心（外部连接变体，回滚留痕复用同一连接）：id=wiki:{entity}、title=entity、
/// kind=wiki_rev、content_md=旧全文、source_refs=["data/wiki/{entity}.md"]（数组 JSON
/// 序列化存储，与 artifact_save 显式数组同口径）；版本=当前 max+1（首张 v1，即
/// artifact_append 既有语义）。失败 warn 留痕返回 None（不 panic 不阻断调用方）。
fn wiki_rev_snapshot_conn(conn: &Connection, entity: &str, old_content: &str) -> Option<i64> {
    match artifact_append(conn, &format!("wiki:{entity}"), entity, "wiki_rev",
        old_content, &serde_json::json!([format!("data/wiki/{entity}.md")])) {
        Ok(v) => Some(v),
        Err(e) => {
            log_event("warn", "wiki", &format!("修订快照失败（不阻断落盘）: {entity}: {e}"));
            None
        }
    }
}

/// wiki 页版本链读侧：artifacts 全版本（version asc）装配 history 行
/// {version, created_at, size, content_md}（size=content_md 字节数，对齐文件体积语义）。
/// 表缺失/查询失败按无快照处理（空 vec——detail 落 version:1/history:[] 形状，不 panic）。
pub(crate) fn wiki_rev_history(art_id: &str) -> Vec<serde_json::Value> {
    let conn = mem_db();
    let Ok(mut stmt) = conn.prepare(
        "SELECT version, created_at, content_md FROM artifacts WHERE id=? ORDER BY version") else {
        return vec![];
    };
    let mut out = vec![];
    if let Ok(rows) = stmt.query_map([art_id], |r| {
        let content_md: String = r.get(2)?;
        Ok(serde_json::json!({"version": r.get::<_, i64>(0)?,
            "created_at": r.get::<_, String>(1)?,
            "size": content_md.len(),
            "content_md": content_md}))
    }) {
        for row in rows.flatten() { out.push(row); }
    }
    out
}

/// wiki 回滚核心（同步可测）：①当前活文先快照成新 max+1（回滚本身留痕，回滚前的
/// 状态不丢）②把目标版本 content_md 写回 data/wiki/{entity}.md。
/// 校验：entity 形状（与 wiki_gen_api 同口径：非空且不含路径符号）、快照存在、
/// version ∈ 1..=快照数；Err 中文原因（handler 映射 400）。
pub(crate) fn wiki_rollback_core(entity: &str, version: i64) -> Result<serde_json::Value, String> {
    let entity = entity.trim();
    if entity.is_empty() || entity.contains("..") || entity.contains('/') {
        return Err("entity 必填（且不得含路径符号）".into());
    }
    let art_id = format!("wiki:{entity}");
    let conn = mem_db();
    let top: Option<i64> = conn.query_row(
        "SELECT MAX(version) FROM artifacts WHERE id=?", [&art_id], |r| r.get(0))
        .inspect_err(qr_noise).ok();
    let Some(top) = top else {
        return Err(format!("该 wiki 页无修订快照，无可回滚版本：{entity}"));
    };
    if version < 1 || version > top {
        return Err(format!("版本越界：{version} 不在可回滚范围 1..={top}"));
    }
    let path = std::path::PathBuf::from(data_file("wiki")).join(format!("{entity}.md"));
    let cur = std::fs::read_to_string(&path)
        .map_err(|e| format!("wiki 活页文件不可读，回滚中止：{e}"))?;
    // ① 回滚留痕：活文先快照再写回（序不可倒——留痕失败即中止，活文件保持未改动）
    let Some(new_snap) = wiki_rev_snapshot_conn(&conn, entity, &cur) else {
        return Err("回滚留痕快照写入失败，回滚中止（活文件未被改动）".into());
    };
    // ② 目标版本写回活文件
    let target: String = conn.query_row(
        "SELECT content_md FROM artifacts WHERE id=? AND version=?",
        rusqlite::params![art_id, version], |r| r.get(0))
        .map_err(|e| format!("目标版本读取失败：{e}"))?;
    std::fs::create_dir_all(data_file("wiki")).map_err(|e| format!("wiki 目录创建失败：{e}"))?;
    std::fs::write(&path, target).map_err(|e| format!("回写活文件失败：{e}"))?;
    Ok(serde_json::json!({"ok": true, "entity": entity, "restored_version": version,
        "new_snapshot_version": new_snap}))
}

/// wiki 回滚端点：body {entity, version}。成功 {ok,entity,restored_version,new_snapshot_version}；
/// 校验失败 400 + 中文原因（ 先例：错误走真实状态码，不伪 200）。
/// /api/wiki_rollback 与 /api/wiki_gen 同性质（本机写面，身份 key 经 middleware 统一
/// 403——不在 identity_api_allowed POST 白名单），handler 不另设守卫，与 wiki_gen 对称。
pub(crate) async fn wiki_rollback_api(
    Json(body): Json<serde_json::Value>) -> axum::response::Response {
    use axum::response::IntoResponse;
    let entity = body["entity"].as_str().unwrap_or_default().trim().to_string();
    let version = body["version"].as_i64();
    // 模式：SQLite 写 + 文件 IO 段入 spawn_blocking（不占 tokio worker）；
    // 事务边界：无显式事务——留痕快照走 artifact_append 自带 BEGIN IMMEDIATE 单事务，
    // 活文件写在其后（core 内保证先留痕后写回的次序）；闭包内纯同步无 await。
    let v = tokio::task::spawn_blocking(move || -> Result<serde_json::Value, String> {
        let Some(version) = version else {
            return Err("version 必填（1..=快照数的整数）".into());
        };
        wiki_rollback_core(&entity, version)
    }).await
    .unwrap_or_else(|e| Err(format!("wiki 回滚工作线程异常: {e}")));
    match v {
        Ok(j) => (axum::http::StatusCode::OK, Json(j)).into_response(),
        Err(e) => (axum::http::StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"ok": false, "error": e}))).into_response(),
    }
}

// 技能清单为管理面内容全量正文（skills 表无空间归属列）——
// 身份 key 定性拒（受限身份实测 skill_report 全库运维数据泄漏；objects/resolve 的
// Skill kind 身份拒同口径先例；/mcp 面由 skill_report 移入 SPACE_UNSUPPORTED_TOOLS
// 拒；/api/skill_list 不在 identity_api_allowed 白名单，本守卫为纵深防御）。
// root/本机保持原有行为（兼容锚）。
pub(crate) async fn skill_list_api(headers: axum::http::HeaderMap, uri: axum::http::Uri)
    -> axum::response::Response {
    use axum::response::IntoResponse;
    if identity_principal_of(&headers, &uri).is_some() {
        return (axum::http::StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error":
                "技能清单为管理面内容（无空间归属），身份 key 不可用，请用本机/root 形态"}))).into_response();
    }
    let conn = mem_db();
    skill_proposals_ensure(&conn);
    let mut stmt = conn.prepare(
        "SELECT id,name,body,enabled,created_at FROM skills ORDER BY created_at DESC").unwrap();
    let rows: Vec<serde_json::Value> = stmt.query_map([], |r| {
        let id: String = r.get(0)?;
        let badges = skill_badges(&conn, &id);
        Ok(serde_json::json!({"id": id, "name": r.get::<_,String>(1)?,
            "body": r.get::<_,String>(2)?, "enabled": r.get::<_,i64>(3)?,
            "created_at": r.get::<_,String>(4)?, "badges": badges}))
    }).unwrap().flatten().collect();
    Json(serde_json::Value::Array(rows)).into_response()
}

pub(crate) async fn charts_api() -> Json<serde_json::Value> {
    use std::collections::BTreeMap;
    let since = (chrono::Utc::now() - chrono::Duration::days(30)).format("%Y-%m-%d").to_string();
    // 内联副本改调唯一真相源 crate:queue:corpus_inbox_dir
    let inbox = crate::queue::corpus_inbox_dir();
    let mut corpus: BTreeMap<String, i64> = BTreeMap::new();
    if let Ok(rd) = std::fs::read_dir(&inbox) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let d: String = name.chars().take(10).collect();
            if d >= since { *corpus.entry(d).or_insert(0) += 1; }
        }
    }
    let queries = {
        let conn = Connection::open(kernel_db()).ok();
        let mut m: BTreeMap<String, i64> = BTreeMap::new();
        if let Some(c) = conn {
            if let Ok(mut stmt) = c.prepare("SELECT ts FROM query_log WHERE ts>=?") {
                for ts in stmt.query_map([&since], |r| r.get::<_, String>(0)).unwrap().filter_map(row_ok) {
                    let d: String = ts.chars().take(10).collect();
                    *m.entry(d).or_insert(0) += 1;
                }
            }
        }
        m
    };
    Json(serde_json::json!({
        "corpus": corpus.into_iter().map(|(d, v)| serde_json::json!({"d": d, "v": v})).collect::<Vec<_>>(),
        "queries": queries.into_iter().map(|(d, v)| serde_json::json!({"d": d, "v": v})).collect::<Vec<_>>(),
        "llm": [],
    }))
}

pub(crate) async fn briefing_api(headers: axum::http::HeaderMap, uri: axum::http::Uri)
    -> Json<serde_json::Value> {
    // 简报文件检索段（data_root 目录扫描+读取）入
    // spawn_blocking。被调 latest_briefing 同步函数本体不动；
    // 形状 {"briefing": ...} 逐字保留（异常形态同为字符串，不破形状）。
    // R：身份分支收口——/api/briefing 在
    // identity_api_allowed GET 白名单内（auth.rs），原实现无身份分支直回全局简报
    // 文件，其中跨空间记忆标题/近 7 天语料文件名/洞察/待处理标记为全库产物（bot_demo
    // 身份实测取回 BETA-SECRET 标记内容）。修复：身份下不读全局 briefing 文件，
    // 复用 I1 的 rules_api:identity_briefing_preview（按授权空间渲染+notes 标注，
    // 与 /api/v2/context/bundle 的 briefing_preview 段同一真相源）；空间解析与
    // context_bundle_api 同款（?space= 经 api_space_gate 校验，缺省注入首个授权
    // 空间）。root/本机（identity_principal_of=None）保持原有行为（兼容锚——仍读
    // 全局文件）。
    if let Some(pr) = identity_principal_of(&headers, &uri) {
        // ?space= 解析走 uri.query 手工拆串（extract_remote_key 的 key= 同款）：
        // 不给本路由新增 Query 提取器，root 路径的请求形态（含畸形 query）零变化。
        // 值做 percent 解码（/mcp dispatch urlencode 逗号串 space=alpha%2Cbeta
        // 到达时不解则逗号丢失；单值无转义字符解码零变化）。
        let raw = uri.query().unwrap_or("").split('&')
            .find_map(|kv| kv.strip_prefix("space="))
            .unwrap_or_default().to_string();
        let requested = crate::percent_decode_segment(&raw).unwrap_or(raw).trim().to_string();
        // 多空间闸——缺省注入全部授权空间（红=现状首空间单值注入）；显式逗号
        // 串逐段校验（任一越权整体拒，文案同现行）；显式单空间零变化
        let spaces = match api_space_gate_multi(&requested, &pr.spaces) {
            Ok(v) => v,
            Err(e) => return Json(crate::api_err::err_json("SPACE_FORBIDDEN", e)),
        };
        // 渲染段（memory.db+kernel.db 双库读）入 spawn_blocking，与 root 段同纪律
        let (b, notes) = tokio::task::spawn_blocking(move || {
            let mconn = mem_db();
            crate::rules_api::identity_briefing_preview(&mconn, &spaces)
        }).await
        .unwrap_or_else(|e| (format!("# 简报读取异常\n\n工作线程异常: {e}"), vec![]));
        return Json(serde_json::json!({"briefing": b, "briefing_notes": notes}));
    }
    let (b, metrics) = tokio::task::spawn_blocking(|| {
        let txt = latest_briefing();
        let kdb = crate::conn::kernel_db();
        let tm = if Path::new(&kdb).exists() {
            Connection::open_with_flags(
                &kdb,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .map(|c| crate::memhealth::compute_task_metrics(&c))
            .unwrap_or_else(|_| serde_json::json!({}))
        } else {
            serde_json::json!({})
        };
        (txt, tm)
    }).await
    .unwrap_or_else(|e| (format!("# 简报读取异常\n\n工作线程异常: {e}"), serde_json::json!({})));
    Json(serde_json::json!({"briefing": b, "task_metrics": metrics}))
}

// ═══ 审计修复：pending_resolve 矛盾口径 + artifact source_refs 假值 ═══
// 夹具照 agent.rs t13 模式（ST_HOME_TEST_LOCK 串行 + 临时 ST_HOME：handler 内
// kernel_db/mem_db 随钉定解析到测试库）。
#[cfg(test)]
mod r2_mem_fix_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// a②：handler 返回 Response 后的响应体解包助手（状态码断言走 oneshot 红测）
    async fn pj(r: axum::response::Response) -> serde_json::Value {
        serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap()
    }


    /// 钉 ST_HOME → kernel.db（pending）+ memory.db（artifacts 最小超集，conn.rs DDL 同构）
    fn fx(tag: &str) -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_r2mem_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        Connection::open(dir.join("kernel.db")).unwrap()
            .execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;").unwrap();
        Connection::open(dir.join("memory.db")).unwrap().execute_batch(
            "CREATE TABLE IF NOT EXISTS artifacts(
               id TEXT, version INTEGER, title TEXT, kind TEXT, content_md TEXT,
               source_refs TEXT, created_at TEXT, updated_at TEXT, PRIMARY KEY(id,version));").unwrap();
        (lock, dir)
    }

    /// 【P2 条2】not found 错误文案须指引有效 id 来源（先调 list_pending_memories）
    #[tokio::test]
    async fn r2_pending_resolve_not_found_error_hints_list_pending() {
        let (_g, _dir) = fx("nf");
        let r = pj(pending_resolve_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!(
            {"id": "p_ghost", "accept": true}))).await).await;
        assert_eq!(r["ok"], serde_json::json!(false), "{r}");
        let err = r["error"].as_str().unwrap_or_default();
        assert!(err.contains("not found"), "保留 not found 语义: {err}");
        assert!(err.contains("list_pending_memories"), "指引有效 id 来源: {err}");
    }

    /// 【P2 条2】拒绝路径不回归：ok:true + action=rejected + 删行
    #[tokio::test]
    async fn r2_pending_resolve_reject_path_unchanged() {
        let (_g, _dir) = fx("rej");
        {
            let c = Connection::open(kernel_db()).unwrap();
            ensure_pending(&c);
            c.execute(
                "INSERT INTO pending(id,title,content,type,importance,confidence,source_ref,created_at,space_id) \
                 VALUES('p1','t','c','fact',0.5,0.9,'','2026-10-20T00:00:00+00:00','default')",
                []).unwrap();
        }
        let r = pj(pending_resolve_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!({"id": "p1", "accept": false}))).await).await;
        assert_eq!(r["ok"], serde_json::json!(true), "{r}");
        assert_eq!(r["action"], serde_json::json!("rejected"), "{r}");
        let c = Connection::open(kernel_db()).unwrap();
        let n: i64 = c.query_row("SELECT COUNT(*) FROM pending WHERE id='p1'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "拒绝即删行");
    }

    /// 【P2 条2】采纳失败不再矛盾报 accepted；查重拒绝顶层透传 reason + detail 携 sim/existing
    #[test]
    fn r2_pending_accept_resp_failed_paths() {
        // ok:true → accepted（原行为不回归）
        let r = pending_accept_resp(&serde_json::json!({"ok": true, "id": "mem_x"}), "src.md");
        assert_eq!(r["ok"], serde_json::json!(true));
        assert_eq!(r["action"], serde_json::json!("accepted"), "{r}");
        assert_eq!(r["detail"]["id"], serde_json::json!("mem_x"), "detail 原样透传");
        assert_eq!(r["source_ref"], serde_json::json!("src.md"));
        // 查重拒绝（remember_core reason=duplicate 形态）：action 如实 + reason 顶层可判
        let dup = serde_json::json!({"ok": false, "reason": "duplicate", "sim": 0.95, "existing": "旧标题"});
        let r = pending_accept_resp(&dup, "s");
        assert_eq!(r["ok"], serde_json::json!(false));
        assert_eq!(r["action"], serde_json::json!("accept_failed"), "失败不得再报 accepted: {r}");
        assert_eq!(r["reason"], serde_json::json!("duplicate"), "查重拒绝顶层透传 reason: {r}");
        assert_eq!(r["detail"]["sim"], serde_json::json!(0.95), "detail 携 sim");
        assert_eq!(r["detail"]["existing"], serde_json::json!("旧标题"), "detail 携 existing");
        // 其他失败（error 形态）：action 如实，不造 reason 字段
        let r = pending_accept_resp(&serde_json::json!({"ok": false, "error": "事务开启失败"}), "");
        assert_eq!(r["ok"], serde_json::json!(false));
        assert_eq!(r["action"], serde_json::json!("accept_failed"), "{r}");
        assert!(r.get("reason").is_none(), "非 duplicate 失败不造 reason: {r}");
        assert_eq!(r["detail"]["error"], serde_json::json!("事务开启失败"), "error 经 detail 透传");
    }

    /// 【P2 条3】create 缺省 source_refs 落空串，不得写字面 "null"
    #[tokio::test]
    async fn r2_artifact_create_source_refs_default_not_literal_null() {
        let (_g, _dir) = fx("acnull");
        let Json(r) = artifact_save_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!(
            {"title": "周报", "content_md": "x"}))).await;
        assert_eq!(r["ok"], serde_json::json!(true), "{r}");
        let id = r["id"].as_str().unwrap().to_string();
        let sr: String = mem_db().query_row(
            "SELECT source_refs FROM artifacts WHERE id=? AND version=1", [&id], |x| x.get(0)).unwrap();
        assert_eq!(sr, "", "缺省 source_refs 写空串，不得落字面 null: {sr:?}");
    }

    /// 【P2 条3】create 显式数组 source_refs 序列化口径不回归（仍存 JSON 文本）
    #[tokio::test]
    async fn r2_artifact_create_source_refs_array_serialization_preserved() {
        let (_g, _dir) = fx("acarr");
        let Json(r) = artifact_save_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!(
            {"title": "t", "content_md": "x", "source_refs": ["a.md", "b.md"]}))).await;
        assert_eq!(r["ok"], serde_json::json!(true), "{r}");
        let id = r["id"].as_str().unwrap().to_string();
        let sr: String = mem_db().query_row(
            "SELECT source_refs FROM artifacts WHERE id=? AND version=1", [&id], |x| x.get(0)).unwrap();
        assert_eq!(sr, r#"["a.md","b.md"]"#, "数组序列化存储口径不回归: {sr:?}");
    }

    /// 【P2 条3】update 缺省 source_refs 沿用旧版（与 title 同口径）+ 响应标记 inherited
    #[tokio::test]
    async fn r2_artifact_update_omitted_source_refs_inherits_latest() {
        let (_g, _dir) = fx("upinh");
        let Json(c) = artifact_save_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!(
            {"title": "t", "content_md": "v1", "source_refs": ["old.md"]}))).await;
        let id = c["id"].as_str().unwrap().to_string();
        let Json(r) = artifact_save_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!(
            {"id": id, "content_md": "v2"}))).await;
        assert_eq!(r["ok"], serde_json::json!(true), "{r}");
        assert_eq!(r["version"], serde_json::json!(2), "{r}");
        assert_eq!(r["source_refs_inherited"], serde_json::json!(true), "缺省沿用要标记: {r}");
        let sr: String = mem_db().query_row(
            "SELECT source_refs FROM artifacts WHERE id=? AND version=2", [&id], |x| x.get(0)).unwrap();
        assert_eq!(sr, r#"["old.md"]"#, "v2 沿用 v1 的 source_refs: {sr:?}");
        // title 同口径锚：update 缺省 title 仍沿用旧版（此处不回归）
        let t: String = mem_db().query_row(
            "SELECT title FROM artifacts WHERE id=? AND version=2", [&id], |x| x.get(0)).unwrap();
        assert_eq!(t, "t", "title 缺省沿用不回归");
        // 显式 null 与缺省同口径（继承）
        let Json(r2) = artifact_save_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!(
            {"id": id, "content_md": "v3", "source_refs": null}))).await;
        assert_eq!(r2["source_refs_inherited"], serde_json::json!(true), "显式 null 视同缺省: {r2}");
        let sr3: String = mem_db().query_row(
            "SELECT source_refs FROM artifacts WHERE id=? AND version=3", [&id], |x| x.get(0)).unwrap();
        assert_eq!(sr3, r#"["old.md"]"#, "null 沿用旧版: {sr3:?}");
    }

    /// 【P2 条3】update 显式 source_refs 写新值且不标 inherited
    #[tokio::test]
    async fn r2_artifact_update_explicit_source_refs_written_and_not_inherited() {
        let (_g, _dir) = fx("upexp");
        let Json(c) = artifact_save_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!(
            {"title": "t", "content_md": "v1"}))).await;
        let id = c["id"].as_str().unwrap().to_string();
        let Json(r) = artifact_save_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!(
            {"id": id, "content_md": "v2", "source_refs": ["new.md"]}))).await;
        assert_eq!(r["ok"], serde_json::json!(true), "{r}");
        assert_eq!(r["source_refs_inherited"], serde_json::json!(false), "显式给值不标 inherited: {r}");
        let sr: String = mem_db().query_row(
            "SELECT source_refs FROM artifacts WHERE id=? AND version=2", [&id], |x| x.get(0)).unwrap();
        assert_eq!(sr, r#"["new.md"]"#, "显式新值落库: {sr:?}");
    }
}

// ═══ （G-8②，）：pending_resolve / review_act kind=pending 查无此 id
// 200+ok:false 伪成功 → 404。oneshot 过 Router 层取真实状态码（handler 返回类型
// Json→Response 改造前后本组测试零改动；文案不变锚：not found 指引保留）。
// 消费方核证（报告附）：UI api.ts 404 分支同读 JSON error 字段、review.tsx catch
// 展示；st-cli post ≥400 die（非零退出+可读原因，原亦经 biz_fail_reason die）；
// MCP call_kernel 404 走 not_found_reply 原样透传 error 字段——三方零适配零破坏。
#[cfg(test)]
mod fix5_low_family_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;
    use tower::ServiceExt;

    /// 钉 ST_HOME → kernel.db（pending 表由 handler ensure_pending 自建）
    fn fx(tag: &str) -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_fix5g8_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        Connection::open(dir.join("kernel.db")).unwrap()
            .execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;").unwrap();
        (lock, dir)
    }

    async fn post_json(app: axum::Router, path: &str, body: serde_json::Value)
        -> (axum::http::StatusCode, serde_json::Value) {
        let resp = app.oneshot(axum::http::Request::builder()
            .method("POST").uri(path)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.to_string())).unwrap()).await.unwrap();
        let st = resp.status();
        let v = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        (st, v)
    }

    /// 回归测试（红=200+ok:false）：/api/pending_resolve 查无此 id → 404，指引文案不变
    #[tokio::test]
    async fn g8_pending_resolve_ghost_id_404() {
        let (_g, _dir) = fx("pr404");
        let app = axum::Router::new().route("/api/pending_resolve",
            axum::routing::post(pending_resolve_api));
        let (st, v) = post_json(app, "/api/pending_resolve",
            serde_json::json!({"id": "p_ghost", "accept": true})).await;
        assert_eq!(st, axum::http::StatusCode::NOT_FOUND, "查无此 id 须 404: {v}");
        assert_eq!(v["ok"], serde_json::json!(false), "{v}");
        let err = v["error"].as_str().unwrap_or_default();
        assert!(err.contains("not found") && err.contains("list_pending_memories"),
            "404 体保留 not found 指引文案: {v}");
    }

    /// 回归测试（红=200）：review_act kind=pending 查无此 id → 404（透传下游状态码）
    #[tokio::test]
    async fn g8_review_act_pending_ghost_id_404() {
        let (_g, _dir) = fx("ra404");
        let app = axum::Router::new().route("/api/v2/review/act",
            axum::routing::post(review_act_api));
        let (st, v) = post_json(app, "/api/v2/review/act",
            serde_json::json!({"kind": "pending", "id": "p_ghost", "action": "confirm"})).await;
        assert_eq!(st, axum::http::StatusCode::NOT_FOUND, "review_act pending 查无此 id 须 404: {v}");
        assert!(v["error"].as_str().unwrap_or_default().contains("not found"),
            "透传体保留指引: {v}");
    }

    /// 零变化锚：存在行的 reject 路径仍 200（404 化只作用于 not-found 分支）
    #[tokio::test]
    async fn g8_pending_resolve_existing_row_still_200() {
        let (_g, _dir) = fx("prok");
        {
            let c = Connection::open(kernel_db()).unwrap();
            ensure_pending(&c);
            c.execute(
                "INSERT INTO pending(id,title,content,type,importance,confidence,source_ref,created_at,space_id) \
                 VALUES('p1','t','c','fact',0.5,0.9,'','2026-10-26T00:00:00+00:00','default')",
                []).unwrap();
        }
        let app = axum::Router::new().route("/api/pending_resolve",
            axum::routing::post(pending_resolve_api));
        let (st, v) = post_json(app, "/api/pending_resolve",
            serde_json::json!({"id": "p1", "accept": false})).await;
        assert_eq!(st, axum::http::StatusCode::OK, "存在行 reject 仍 200（零变化锚）: {v}");
        assert_eq!(v["action"], serde_json::json!("rejected"), "{v}");
    }

    // ── G-9：review_act 默认分支 400 文案补全两段式动作集 ──

    /// 回归测试（红=文案只有 keep_visible/archive/defer 三项）：未知动作 400 文案须列全
    /// 直达四动作（含 suggest_invalidate）与裁决两段式八动作（含 mark_outdated）
    #[tokio::test]
    async fn g9_review_act_unknown_action_text_lists_full_set() {
        let (_g, _dir) = fx("g9txt");
        let (st, v) = post_json(axum::Router::new().route("/api/v2/review/act",
                axum::routing::post(review_act_api)),
            "/api/v2/review/act",
            serde_json::json!({"kind": "flag", "id": "f_ghost", "action": "bogus_action"})).await;
        assert_eq!(st, axum::http::StatusCode::BAD_REQUEST, "{v}");
        let msg = v["error"].as_str().unwrap_or_default();
        for act in ["keep_visible", "archive", "defer", "suggest_invalidate",
                    "keep_newer", "keep_older", "keep_both", "archive_crystal",
                    "mark_asserted", "mark_unverified", "mark_outdated", "no_change"] {
            assert!(msg.contains(act), "400 文案须列全动作集，缺 {act}: {msg}");
        }
    }

    // ── G-11：improve 重要性回显浮点尾差 → round 2 位 ──

    /// 回归测试（红=0.85-0.2 回显 0.6499999999999999）：importance/old_importance 回显
    /// 两位小数干净值，且落库值与回显一致（echo=stored，杜绝显示层/存储层双口径）
    #[tokio::test]
    async fn g11_improve_importance_echo_rounded_2dp() {
        let (_g, _dir) = fx("g11imp");
        {
            let c = mem_db();
            // mem_db 不自动建表（s2 fx_mem 同款显式超集）：improve 路径所需 memories 最小列
            c.execute_batch(
                "CREATE TABLE IF NOT EXISTS memories(
                   id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
                   importance REAL DEFAULT 0.5, labels TEXT DEFAULT '', source_ref TEXT DEFAULT '',
                   created_at TEXT DEFAULT '', status TEXT DEFAULT 'active', supersedes TEXT DEFAULT '',
                   owner TEXT DEFAULT 'shared', last_confirmed TEXT DEFAULT '',
                   claim_status TEXT DEFAULT 'asserted', importance_cap REAL DEFAULT 1.0,
                   relation TEXT DEFAULT '', is_latest INTEGER DEFAULT 1,
                   valid_from TEXT DEFAULT '', valid_to TEXT DEFAULT '', cognitive_type TEXT DEFAULT '',
                   follow_up_at TEXT DEFAULT '', source_grounding TEXT DEFAULT '',
                   hit_count INTEGER NOT NULL DEFAULT 0, last_accessed_at TEXT NOT NULL DEFAULT '',
                   space_id TEXT DEFAULT 'default');
                 CREATE TABLE IF NOT EXISTS memory_feedback(
                   id INTEGER PRIMARY KEY AUTOINCREMENT, memory_id TEXT, rating INTEGER,
                   feedback TEXT, created_at TEXT);").unwrap();
            c.execute(
                "INSERT INTO memories(id,title,content,type,importance,status,created_at,space_id) \
                 VALUES('m1','t','c','fact',0.85,'active','2026-10-26T00:00:00+00:00','default')",
                []).unwrap();
        }
        let Json(r) = improve_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!({"id": "m1", "rating": -1}))).await;
        assert_eq!(r["ok"], serde_json::json!(true), "{r}");
        // 红=0.6499999999999999（1e-12 步长下必现尾差）
        assert!((r["importance"].as_f64().unwrap_or(-1.0) - 0.65).abs() < 1e-12,
            "回显 importance 须 round 2 位=0.65: {}", r["importance"]);
        assert!((r["old_importance"].as_f64().unwrap_or(-1.0) - 0.85).abs() < 1e-12, "{r}");
        // 落库值与回显一致（不再存带尾差的原值）
        let imp: f64 = mem_db().query_row(
            "SELECT importance FROM memories WHERE id='m1'", [], |x| x.get(0)).unwrap();
        assert!((imp - 0.65).abs() < 1e-12, "落库 importance 同步干净值: {imp}");
        // 加权路径同锚：0.5+0.15=0.65 亦须两位干净（回归锚）
        {
            let c = mem_db();
            c.execute(
                "INSERT INTO memories(id,title,content,type,importance,status,created_at,space_id) \
                 VALUES('m2','t','c','fact',0.5,'active','2026-10-26T00:00:00+00:00','default')",
                []).unwrap();
        }
        let Json(r2) = improve_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!({"id": "m2", "rating": 1}))).await;
        assert!((r2["importance"].as_f64().unwrap_or(-1.0) - 0.65).abs() < 1e-12,
            "加权路径回显 0.65: {}", r2["importance"]);
    }
}



// ═══ R4-（审计 评审）：links_suggest 跨空间泄漏回归 ═══
// 双空间夹具：sp_a 本体+同空间高相似近邻；sp_b 同向量高相似行——修复前必进建议
// 列表（load_mem_rows 无 space 过滤），修复后 space=sp_a 时不得出现他空间标题。
#[cfg(test)]
pub(crate) mod r4_links_suggest_space_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// env 类测试纪律（api_sync t3 同款）：全程持锁 + ST_HOME 钉临时目录
    fn pin_home(tag: &str) -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_r4links_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        (g, dir)
    }

    /// 双空间 kernel.db memories 镜像 + 占位 gguf（handler 只查模型文件存在性，
    /// 向量直接取镜像行，不加载模型）
    fn init_dual_space_fixture() {
        std::fs::create_dir_all(data_file("models")).unwrap();
        std::fs::write(data_file("models/Qwen3-Embedding-0.6B-Q4_K_M-imat.gguf"), b"").unwrap();
        let k = Connection::open(kernel_db()).unwrap();
        k.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
             importance REAL, labels TEXT, status TEXT, vector BLOB, space_id TEXT);").unwrap();
        let ins = |id: &str, title: &str, sp: &str, v: [f32; 3]| {
            k.execute("INSERT INTO memories(id,title,content,type,importance,labels,status,vector,space_id)
                 VALUES(?,?,?,?,?,?,?,?,?)",
                rusqlite::params![id, title, "正文", "fact", 0.5, "", "active", vec_to_blob(&v), sp]).unwrap();
        };
        ins("mem_a", "查询本体", "sp_a", [1.0, 0.0, 0.0]);
        ins("mem_b", "同空间近邻记忆", "sp_a", [1.0, 0.0, 0.0]);      // cosine=1 → 应入选
        ins("mem_c", "他空间高相似记忆", "sp_b", [1.0, 0.0, 0.0]);    // cosine=1 → 泄漏即入选
        ins("mem_d", "低相似记忆", "sp_a", [0.0, 1.0, 0.0]);          // cosine=0 → 低于 0.55 阈
        // memory.db 不建 links 表：prepare 失败 → unwrap_or_default 空集合（既定行为）
    }

    fn titles(v: &serde_json::Value) -> Vec<String> {
        v["suggestions"].as_array().unwrap().iter()
            .map(|s| s["title"].as_str().unwrap_or_default().to_string()).collect()
    }

    /// 核心断言：space=sp_a 时建议列表只含同空间标题，不含他空间标题
    #[tokio::test]
    async fn r4_space_scoped_suggestions_exclude_other_space_titles() {
        let (_g, _dir) = pin_home("scoped");
        init_dual_space_fixture();
        let r = links_suggest_api(axum::http::HeaderMap::new(),
            axum::http::Uri::from_static("/api/v2/links/suggest"),
            Json(serde_json::json!({"id": "mem_a", "space": "sp_a", "top": 5}))).await;
        let Json(v) = r;
        let ts = titles(&v);
        assert!(ts.contains(&"同空间近邻记忆".to_string()), "同空间高相似应入选: {v}");
        assert!(!ts.iter().any(|t| t.contains("他空间")), "跨空间标题泄漏进建议列表: {v}");
        // 候选 id 全部落在 sp_a（标题断言之外的第二道口径）
        let k = Connection::open(kernel_db()).unwrap();
        for s in v["suggestions"].as_array().unwrap() {
            let sp: String = k.query_row("SELECT space_id FROM memories WHERE id=?", 
                [s["mem_b"].as_str().unwrap_or_default()], |x| x.get(0)).unwrap();
            assert_eq!(sp, "sp_a", "建议候选跨空间: {v}");
        }
        // 阈值回归：低相似同空间行不因过滤放宽入选
        assert!(!ts.contains(&"低相似记忆".to_string()), "cosine 阈值 0.55 失效: {v}");
    }

    /// 无 space = 全库（root 直连兼容旧调用）：他空间行照常可见
    #[tokio::test]
    async fn r4_no_space_keeps_full_db_root_semantics() {
        let (_g, _dir) = pin_home("root");
        init_dual_space_fixture();
        let r = links_suggest_api(axum::http::HeaderMap::new(),
            axum::http::Uri::from_static("/api/v2/links/suggest"),
            Json(serde_json::json!({"id": "mem_a", "top": 5}))).await;
        let Json(v) = r;
        let ts = titles(&v);
        assert!(ts.contains(&"同空间近邻记忆".to_string())
            && ts.contains(&"他空间高相似记忆".to_string()),
            "root 无 space 应全库可见（兼容旧调用）: {v}");
    }

    /// 目标本体越空间：space 过滤下按不存在处理（self_title 不外泄）
    #[tokio::test]
    async fn r4_cross_space_target_id_treated_as_missing() {
        let (_g, _dir) = pin_home("xtarget");
        init_dual_space_fixture();
        let r = links_suggest_api(axum::http::HeaderMap::new(),
            axum::http::Uri::from_static("/api/v2/links/suggest"),
            Json(serde_json::json!({"id": "mem_c", "space": "sp_a"}))).await;
        let Json(v) = r;
        assert_eq!(v["error"].as_str().unwrap_or_default(), "记忆不存在（或镜像无向量）",
            "越空间 id 应按不存在处理（self_title 防泄漏）: {v}");
    }

    /// kernel.db 打不开降级 JSON 不 panic（ 同族，原 expect panic 断连）
    #[tokio::test]
    async fn r4_kernel_open_failure_degrades_to_json() {
        let (_g, dir) = pin_home("openfail");
        // S4 测试卫生：Drop 守卫摘 ST_KERNEL_DB（被测函数 panic 时也不泄漏毒化并行夹具）
        struct KdbGuard;
        impl Drop for KdbGuard {
            fn drop(&mut self) { std::env::remove_var("ST_KERNEL_DB"); }
        }
        let _kg = KdbGuard;
        std::env::set_var("ST_KERNEL_DB", dir.join("nodir").join("kernel.db").to_str().unwrap());
        std::fs::create_dir_all(data_file("models")).unwrap();
        std::fs::write(data_file("models/Qwen3-Embedding-0.6B-Q4_K_M-imat.gguf"), b"").unwrap();
        let r = links_suggest_api(axum::http::HeaderMap::new(),
            axum::http::Uri::from_static("/api/v2/links/suggest"),
            Json(serde_json::json!({"id": "mem_a"}))).await;
        let Json(v) = r;
        assert_eq!(v["error"].as_str().unwrap_or_default(), "kernel.db 不可用", "{v}");
        assert_eq!(v["suggestions"].as_array().map(|a| a.len()), Some(0), "{v}");
    }
}

// ═══ （三席审计 P3 遗留）：api_mem.rs 域六项守卫/口径修复的回归 ═══
// 夹具照 r2/r4 模式（ST_HOME_TEST_LOCK 串行 + 临时 ST_HOME：handler 内 mem_db/
// kernel_db/gguf_path 随钉定解析到测试库）。P3-5（adjudicate_plans 响应）不在
// 本模块——该 handler 现驻 lib.rs（serve 体内联， 拆分未迁出），非此处文件。
#[cfg(test)]
mod s2_p3_fix_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 钉 ST_HOME（全程持锁，env 类测试纪律）
    fn pin_home(tag: &str) -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_s2p3_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        (g, dir)
    }

    /// memory.db 最小超集（conn.rs memory schema 同构，含 flags 查询引用的 deferred_until）
    fn fx_mem(tag: &str) -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let (g, dir) = pin_home(tag);
        Connection::open(dir.join("memory.db")).unwrap().execute_batch(
            "CREATE TABLE IF NOT EXISTS memories(
               id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL DEFAULT 0.5, labels TEXT DEFAULT '', source_ref TEXT DEFAULT '',
               created_at TEXT DEFAULT '', status TEXT DEFAULT 'active', supersedes TEXT DEFAULT '',
               owner TEXT DEFAULT 'shared', last_confirmed TEXT DEFAULT '',
               claim_status TEXT DEFAULT 'asserted', importance_cap REAL DEFAULT 1.0,
               relation TEXT DEFAULT '', is_latest INTEGER DEFAULT 1,
               valid_from TEXT DEFAULT '', valid_to TEXT DEFAULT '', cognitive_type TEXT DEFAULT '',
               follow_up_at TEXT DEFAULT '', source_grounding TEXT DEFAULT '',
               hit_count INTEGER NOT NULL DEFAULT 0, last_accessed_at TEXT NOT NULL DEFAULT '',
               space_id TEXT DEFAULT 'default');
             CREATE TABLE IF NOT EXISTS flags(
               id TEXT PRIMARY KEY, kind TEXT, mem_ids TEXT, reason TEXT,
               status TEXT DEFAULT 'open', created_at TEXT, expires_at TEXT DEFAULT '',
               deferred_until TEXT DEFAULT '');
             CREATE TABLE IF NOT EXISTS links(
               src TEXT, dst TEXT, relation TEXT, title TEXT DEFAULT '', created_at TEXT,
               confidence REAL DEFAULT 1.0, status TEXT DEFAULT 'active',
               PRIMARY KEY(src,dst,relation));").unwrap();
        (g, dir)
    }

    fn ins_mem(conn: &Connection, id: &str, mtype: &str, imp: f64, created: &str) {
        conn.execute(
            "INSERT INTO memories(id,title,content,type,importance,status,created_at,space_id) \
             VALUES(?,?,?,?,?,'active',?,'default')",
            rusqlite::params![id, format!("t_{id}"), format!("c_{id}"), mtype, imp, created]).unwrap();
    }

    // ── P3-1：extract_memories 模型缺失守卫 ──

    /// 模型缺失返回标准中文指引（原直入 process_document → Embedder:load assert panic）
    #[tokio::test]
    async fn s2_extract_memories_missing_model_returns_not_installed() {
        let (_g, _dir) = pin_home("extnomodel"); // 无 models 目录 → gguf 不存在
        let Json(r) = extract_memories_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(), Json(serde_json::json!(
            {"content": "某设计文档正文"}))).await;
        assert_eq!(r["ok"], serde_json::json!(false), "{r}");
        assert_eq!(r["error"].as_str().unwrap_or_default(), crate::MODEL_NOT_INSTALLED,
            "须走兄弟端点同款模型缺失文案: {r}");
    }

    // ── P3-2：improve 三口径 ──

    /// not found 补有效 id 来源指引（memories_recent）
    #[tokio::test]
    async fn s2_improve_not_found_error_hints_memories_recent() {
        let (_g, _dir) = fx_mem("impnf");
        // root 视角（空 HeaderMap=无身份）——既有行为兼容锚
        let Json(r) = improve_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!({"id": "ghost", "rating": 1}))).await;
        assert_eq!(r["ok"], serde_json::json!(false), "{r}");
        let err = r["error"].as_str().unwrap_or_default();
        assert!(err.contains("memory not found"), "保留 not found 语义: {err}");
        assert!(err.contains("memories_recent"), "指引有效 id 来源: {err}");
    }

    /// rating 非 {1,-1,0}（含字符串/小数形态）明确拒收，不再静默按 0 打分
    #[tokio::test]
    async fn s2_improve_rating_out_of_domain_rejected() {
        let (_g, _dir) = fx_mem("imprating");
        ins_mem(&mem_db(), "m1", "fact", 0.5, "2026-10-20T00:00:00+00:00");
        for bad in [serde_json::json!(2), serde_json::json!(-2),
                    serde_json::json!(1.5), serde_json::json!("1")] {
            let Json(r) = improve_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
                Json(serde_json::json!({"id": "m1", "rating": bad}))).await;
            assert_eq!(r["ok"], serde_json::json!(false), "rating={bad} 须拒收: {r}");
            assert_eq!(r["error"].as_str().unwrap_or_default(), "rating 须为 1|-1|0",
                "rating={bad} 错误口径: {r}");
        }
        // 拒收即零副作用：importance 不动
        let imp: f64 = mem_db().query_row(
            "SELECT importance FROM memories WHERE id='m1'", [], |r| r.get(0)).unwrap();
        assert!((imp - 0.5).abs() < 1e-9, "拒收不得改重要度: {imp}");
    }

    /// rating 缺省=0、合法值照常调权；importance/old_importance 数值输出（原字符串）
    #[tokio::test]
    async fn s2_improve_valid_ratings_numeric_importance() {
        let (_g, _dir) = fx_mem("impnum");
        ins_mem(&mem_db(), "m1", "fact", 0.5, "2026-10-20T00:00:00+00:00");
        // 缺省 rating=0：ok 且重要度不动
        let Json(r0) = improve_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!({"id": "m1"}))).await;
        assert_eq!(r0["ok"], serde_json::json!(true), "{r0}");
        assert!((r0["importance"].as_f64().unwrap_or(-1.0) - 0.5).abs() < 1e-9,
            "缺省 rating=0 仅记反馈: {r0}");
        // rating=1：+0.15；两字段均为数值而非格式化字符串
        let Json(r1) = improve_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!({"id": "m1", "rating": 1}))).await;
        assert_eq!(r1["ok"], serde_json::json!(true), "{r1}");
        assert!(!r1["importance"].is_string() && !r1["old_importance"].is_string(),
            "importance 须为数值输出: {r1}");
        assert!((r1["importance"].as_f64().unwrap_or(-1.0) - 0.65).abs() < 1e-9,
            "rating=1 加 0.15: {r1}");
        assert!((r1["old_importance"].as_f64().unwrap_or(-1.0) - 0.5).abs() < 1e-9, "{r1}");
    }

    #[tokio::test]
    async fn improve_outdated_flag_requires_consecutive_dislikes() {
        let (_g, _dir) = fx_mem("impstreak");
        let c = mem_db();
        c.execute_batch("CREATE TABLE IF NOT EXISTS flags(id TEXT PRIMARY KEY, kind TEXT,
            mem_ids TEXT, reason TEXT, status TEXT, created_at TEXT, expires_at TEXT,
            deferred_until TEXT DEFAULT '');").unwrap();
        ins_mem(&c, "m_break", "fact", 0.9, "2026-10-20T00:00:00+00:00");
        ins_mem(&c, "m_keep", "fact", 0.9, "2026-10-20T00:00:00+00:00");
        drop(c);

        let call = |id: &str, rating: i64| improve_api(
            axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!({"id": id, "rating": rating})));

        // [-1, 1, -1]：中间出现 +1 打断连续无用，不应出 outdated 票
        let _ = call("m_break", -1).await;
        let _ = call("m_break", 1).await;
        let _ = call("m_break", -1).await;
        let break_cnt: i64 = mem_db().query_row(
            "SELECT COUNT(*) FROM flags WHERE id LIKE 'f_improve_%' AND mem_ids LIKE '%m_break%'",
            [], |r| r.get(0)).unwrap();
        assert_eq!(break_cnt, 0, "非连续 -1 不应生成 outdated flag");

        // [-1, 0, -1]：rating=0 纯备注不打断连续无用，须出 outdated 票
        let _ = call("m_keep", -1).await;
        let _ = call("m_keep", 0).await;
        let _ = call("m_keep", -1).await;
        let reason: String = mem_db().query_row(
            "SELECT reason FROM flags WHERE kind='outdated' AND mem_ids LIKE '%m_keep%'",
            [], |r| r.get(0)).unwrap();
        assert!(reason.contains("连续 2 次"), "连续 2 次 -1 须建 outdated flag: {reason}");
    }

    // ── P3-3：forget_stale archived_count ──

    /// 备忘夹具：2 条可归档过期低重要度 + 1 条新鲜 + 1 条保护类型（decision）
    fn forget_fixture() {
        let c = mem_db();
        // 相对日期防时间炸弹（x1_stats 先例）：原硬编码 于 恰满 30 天
        // 出窗炸 s2 系列——「30 天内不入计划」的 fresh 记忆改为 now-10d，边界不敏感
        let fresh_at = (chrono::Utc::now() - chrono::Duration::days(10))
            .format("%Y-%m-%dT%H:%M:%S+00:00").to_string();
        ins_mem(&c, "stale1", "fact", 0.1, "2020-01-01T00:00:00+00:00");
        ins_mem(&c, "stale2", "fact", 0.1, "2020-01-02T00:00:00+00:00");
        ins_mem(&c, "fresh", "fact", 0.1, &fresh_at); // 30 天内不入计划
        ins_mem(&c, "prot", "decision", 0.1, "2020-01-03T00:00:00+00:00"); // 保护类型跳过
        // kernel.db 镜像（origin 读取 + 归档态同步路径）
        let k = Connection::open(kernel_db()).unwrap();
        k.execute_batch("CREATE TABLE IF NOT EXISTS memories(id TEXT PRIMARY KEY, origin TEXT, status TEXT)").unwrap();
        for id in ["stale1", "stale2", "fresh", "prot"] {
            k.execute("INSERT OR REPLACE INTO memories(id,origin,status) VALUES(?, 'ui','active')",
                [id]).unwrap();
        }
    }

    /// execute=true 响应携带实际归档条数；重复执行如实报 0
    #[tokio::test]
    async fn s2_forget_stale_execute_reports_archived_count() {
        let (_g, _dir) = fx_mem("forgexec");
        forget_fixture();
        let Json(r) = forget_stale_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!(
            {"execute": true, "dry_run": false}))).await;
        assert_eq!(r["executed"], serde_json::json!(true), "{r}");
        assert_eq!(r["plan_count"], serde_json::json!(2), "保护类型不入计划: {r}");
        assert_eq!(r["archived_count"], serde_json::json!(2), "实际归档 2 条: {r}");
        assert!(r["protected_skipped"].as_array().unwrap().contains(&serde_json::json!("prot")),
            "保护类型 id 进 skipped 清单: {r}");
        let c = mem_db();
        let remain: i64 = c.query_row(
            "SELECT COUNT(*) FROM memories WHERE id IN ('stale1','stale2')", [], |x| x.get(0)).unwrap();
        assert_eq!(remain, 0, "过期低重要度已删（入档）");
        let arch: i64 = c.query_row("SELECT COUNT(*) FROM memory_archive", [], |x| x.get(0)).unwrap();
        assert_eq!(arch, 2, "归档表对账 = archived_count");
        // 重复执行：计划已空，archived_count 如实归零
        let Json(r2) = forget_stale_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!(
            {"execute": true, "dry_run": false}))).await;
        assert_eq!(r2["archived_count"], serde_json::json!(0), "重复执行报 0: {r2}");
    }

    /// dry_run（缺省）零归档：archived_count=0 且记忆原样保留
    #[tokio::test]
    async fn s2_forget_stale_dry_run_archived_count_zero() {
        let (_g, _dir) = fx_mem("forgdry");
        forget_fixture();
        let Json(r) = forget_stale_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!({}))).await;
        assert_eq!(r["executed"], serde_json::json!(false), "{r}");
        assert_eq!(r["archived_count"], serde_json::json!(0), "dry_run 零归档: {r}");
        let n: i64 = mem_db().query_row("SELECT COUNT(*) FROM memories", [], |x| x.get(0)).unwrap();
        assert_eq!(n, 4, "dry_run 不删行");
    }

    // ── P3-4：list_flags mem_ids 数组输出 ──

    async fn call_flags() -> serde_json::Value {
        let Json(v) = flags_api(axum::http::HeaderMap::new(),
            axum::http::Uri::from_static("/api/v2/flags"),
            axum::extract::Query(std::collections::HashMap::<String, String>::new())).await;
        v
    }

    /// mem_ids 输出解析后数组（adjudicate_preview :91 先例同款），不再外泄原始 JSON 串
    #[tokio::test]
    async fn s2_flags_mem_ids_output_as_parsed_array() {
        let (_g, _dir) = fx_mem("flagsarr");
        mem_db().execute(
            "INSERT INTO flags(id,kind,mem_ids,reason,status,created_at) \
             VALUES('f1','contradiction','[\"m1\",\"m2\"]','r','open','2026-10-19T00:00:00+00:00')",
            []).unwrap();
        let v = call_flags().await;
        let row = &v.as_array().unwrap()[0];
        assert_eq!(row["id"], serde_json::json!("f1"), "{v}");
        assert!(row["mem_ids"].is_array() && !row["mem_ids"].is_string(),
            "mem_ids 须为数组而非原始字符串: {row}");
        assert_eq!(row["mem_ids"], serde_json::json!(["m1", "m2"]), "{row}");
    }

    /// 历史非 JSON 行解析失败回空数组（review_feed unwrap_or_default 同口径）
    #[tokio::test]
    async fn s2_flags_mem_ids_unparseable_falls_back_empty_array() {
        let (_g, _dir) = fx_mem("flagslegacy");
        mem_db().execute(
            "INSERT INTO flags(id,kind,mem_ids,reason,status,created_at) \
             VALUES('f2','stale','legacy,comma','r','open','2026-10-18T00:00:00+00:00')",
            []).unwrap();
        let v = call_flags().await;
        assert_eq!(v.as_array().unwrap()[0]["mem_ids"], serde_json::json!([]), "{v}");
    }

    // ── P3-6：memory_link confidence 越界拒收 ──

    /// 越界（<0 / >1）拒收且不落库；边界 0/1 与缺省 1.0 照常
    #[tokio::test]
    async fn s2_memory_link_confidence_bounds() {
        let (_g, _dir) = fx_mem("linkconf");
        let c = mem_db();
        ins_mem(&c, "m1", "fact", 0.5, "2026-10-20T00:00:00+00:00");
        ins_mem(&c, "m2", "fact", 0.5, "2026-10-20T00:00:00+00:00");
        for bad in [-0.01f64, 1.5f64] {
            let Json(r) = memory_link_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
                Json(serde_json::json!(
                {"src": "m1", "dst": "m2", "relation": "supports", "confidence": bad}))).await;
            assert_eq!(r["ok"], serde_json::json!(false), "confidence={bad} 须拒收: {r}");
            assert_eq!(r["error"].as_str().unwrap_or_default(), "confidence must be between 0 and 1", "{r}");
        }
        let n: i64 = c.query_row("SELECT COUNT(*) FROM links", [], |x| x.get(0)).unwrap();
        assert_eq!(n, 0, "越界拒收不得落库");
        for (tag, body) in [
            ("边界0", serde_json::json!({"src": "m1", "dst": "m2", "relation": "supports", "confidence": 0.0})),
            ("边界1", serde_json::json!({"src": "m2", "dst": "m1", "relation": "confirms", "confidence": 1.0})),
            ("缺省", serde_json::json!({"src": "m1", "dst": "m2", "relation": "challenges"})),
        ] {
            let Json(r) = memory_link_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
                Json(body)).await;
            assert_eq!(r["ok"], serde_json::json!(true), "{tag}: {r}");
        }
        let conf: f64 = c.query_row(
            "SELECT confidence FROM links WHERE src='m1' AND dst='m2' AND relation='challenges'",
            [], |x| x.get(0)).unwrap();
        assert!((conf - 1.0).abs() < 1e-9, "缺省 confidence=1.0: {conf}");
        let n2: i64 = c.query_row("SELECT COUNT(*) FROM links", [], |x| x.get(0)).unwrap();
        assert_eq!(n2, 3, "合法三条全落库");
    }
}

// ═══ ：Embedder:load Result 化——坏 gguf 端点行为回归 ═══
// 坏 gguf=垃圾字节占位（存在性守卫放行、真装载必失败）：原 load 内 expect panic
// 在 async handler 语境=断连；收口后端点须返回 ok:false 可读错误且不丢已存数据。
// env 纪律：ST_HOME_TEST_LOCK 全程锁 + ST_HOME 钉临时目录 + Drop 守卫清场
// （kg.rs R4Env 口径：保 ST_HOME 粘性防并行未钉窗口，见 Drop 注），禁止裸 remove_var。
#[cfg(test)]
mod x2_load_result_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;
    use crate::obs::uuid_v4;

    /// a②：handler 返回 Response 后的响应体解包助手（状态码断言走 oneshot 红测）
    async fn pj(r: axum::response::Response) -> serde_json::Value {
        serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap()
    }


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
    /// 钉 ST_HOME + 写坏 gguf 占位（模型文件存在但内容非法）
    fn x2_bad_gguf_env(tag: &str) -> X2Env {
        let g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_x2mem_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(dir.join("models")).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        std::fs::write(dir.join("models/Qwen3-Embedding-0.6B-Q4_K_M-imat.gguf"),
            b"x2 corrupt gguf placeholder: not a real model file").unwrap();
        X2Env { _g: g, dir }
    }

    /// pending 采纳：坏 gguf → ok:false 可读错误 + 待确认行保留（原 Embedder:load
    /// panic 断连； 的「失败不删行」口径不得回归）
    #[tokio::test]
    async fn x2_pending_accept_bad_gguf_readable_error_row_kept() {
        let _env = x2_bad_gguf_env("pend");
        let conn = Connection::open(&kernel_db()).unwrap();
        ensure_pending(&conn);
        conn.execute(
            "INSERT INTO pending(id,title,content,type,importance,source_ref) \
             VALUES('p1','标题','正文内容','fact',0.5,'x2test')", []).unwrap();
        let r = pj(pending_resolve_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!({"id":"p1","accept":true}))).await).await;
        assert_eq!(r["ok"], serde_json::json!(false), "坏 gguf 须 ok:false 可读错误: {r}");
        let e = r["error"].as_str().unwrap_or_default();
        assert!(e.contains("gguf") && (e.contains("加载失败") || e.contains("装载失败")),
            "错误须可读且指出模型装载失败: {e}");
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM pending WHERE id='p1'",
            [], |x| x.get(0)).unwrap();
        assert_eq!(n, 1, "失败时待确认行必须保留（不丢数据）");
    }
}

// ═══ ：api_mem 读路径迁移——形状锚 + 包裹锚（X1 双锚先例）═══
// 迁移对象：links_suggest/flags/briefing+ crystals/
// follow_ups/health_metrics/memories_archive/graph_centrality 七读 handler。
// 形状锚迁移前书写且全绿，迁移后必须仍绿；包裹锚迁移前红（缺口观测表明）迁移后绿。
// 既有覆盖（作形状锚不再重复）：links_suggest=r4_links_suggest_space_tests 四测；
// flags=s2_flags_mem_ids_output_as_parsed_array / _unparseable_falls_back_empty_array。
#[cfg(test)]
mod x3_spawn_blocking_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// api_native X3Env 同款粘性口径：ST_KERNEL_DB 照摘（毒值）、ST_HOME 保持钉定
    /// （摘了开「未钉窗口」毒化并行，X2 教训）；Drop 清 uuid 临时目录
    struct X3Env {
        _g: std::sync::MutexGuard<'static, ()>,
        dir: std::path::PathBuf,
    }
    impl Drop for X3Env {
        fn drop(&mut self) {
            std::env::remove_var("ST_KERNEL_DB");
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
    fn fx(tag: &str) -> X3Env {
        let g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_x3m_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        X3Env { _g: g, dir }
    }
    fn mem_at(e: &X3Env) -> Connection {
        Connection::open(e.dir.join("memory.db")).unwrap()
    }
    fn kernel_at(e: &X3Env) -> Connection {
        Connection::open(e.dir.join("kernel.db")).unwrap()
    }
    fn qmap(pairs: &[(&str, &str)]) -> std::collections::HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    /// briefing：取字典序最大日期简报；全部缺失 → 占位文案（形状 {"briefing": ...}）
    #[tokio::test]
    async fn x3_briefing_shape() {
        let e = fx("bf");
        std::fs::write(e.dir.join("briefing-2026-10-21.md"), "昨日简报").unwrap();
        std::fs::write(e.dir.join("briefing-2026-10-22.md"), "今日简报正文").unwrap();
        let Json(v) = briefing_api(axum::http::HeaderMap::new(), axum::http::Uri::default()).await;
        assert_eq!(v["briefing"], serde_json::json!("今日简报正文"),
            "取字典序最大日期: {v}");
        std::fs::remove_file(e.dir.join("briefing-2026-10-22.md")).unwrap();
        std::fs::remove_file(e.dir.join("briefing-2026-10-21.md")).unwrap();
        let Json(v2) = briefing_api(axum::http::HeaderMap::new(), axum::http::Uri::default()).await;
        assert!(v2["briefing"].as_str().unwrap_or("").contains("简报生成中"),
            "缺省占位文案: {v2}");
    }

    /// crystals：archived=0 行在列（六键形状）、归档行不进列表
    #[tokio::test]
    async fn x3_crystals_shape() {
        let e = fx("cx");
        mem_at(&e).execute_batch(
            "CREATE TABLE crystals(id TEXT PRIMARY KEY, title TEXT, content TEXT, mem_ids TEXT,
                score REAL, updated_at TEXT, archived INTEGER NOT NULL DEFAULT 0);
             INSERT INTO crystals VALUES('c1','标题甲','正文','m1,m2',0.7,'2026-10-01',0);
             INSERT INTO crystals VALUES('c2','已归档','旧','',0.0,'2026-09-01',1);").unwrap();
        let Json(v) = crystals_api().await;
        let arr = v.as_array().cloned().unwrap_or_default();
        assert_eq!(arr.len(), 1, "归档行不进列表: {v}");
        assert_eq!(arr[0]["id"], serde_json::json!("c1"), "{v}");
        for k in ["id", "title", "content", "mem_ids", "score", "updated_at"] {
            assert!(arr[0].get(k).is_some(), "缺键 {k}: {}", arr[0]);
        }
    }

    /// follow_ups：仅已到期行（follow_up_at<=今日）在列
    #[tokio::test]
    async fn x3_follow_ups_shape() {
        let e = fx("fu");
        mem_at(&e).execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, status TEXT, follow_up_at TEXT);
             INSERT INTO memories VALUES('m1','到期事项','active','2026-10-01');
             INSERT INTO memories VALUES('m2','未到期','active','2099-01-01');
             INSERT INTO memories VALUES('m3','无跟进','active','');").unwrap();
        let Json(v) = follow_ups_api().await;
        let arr = v.as_array().cloned().unwrap_or_default();
        assert_eq!(arr.len(), 1, "仅已到期行: {v}");
        assert_eq!(arr[0]["id"], serde_json::json!("m1"), "{v}");
        assert_eq!(arr[0]["follow_up_at"], serde_json::json!("2026-10-01"), "{v}");
    }

    /// health_metrics：六键形状 + 空库全零降级不失形
    #[tokio::test]
    async fn x3_health_metrics_shape() {
        let _e = fx("hm");
        let Json(v) = health_metrics_api().await;
        for k in ["coverage", "growth", "backlog", "throughput", "eta_days", "note"] {
            assert!(v.get(k).is_some(), "缺键 {k}: {v}");
        }
        assert_eq!(v["backlog"]["total"], serde_json::json!(0), "空库全零: {v}");
    }

    /// memories_archive：归档清单行形状（archived 计数 + items 行五键）
    #[tokio::test]
    async fn x3_memories_archive_shape() {
        let e = fx("ar");
        let m = mem_at(&e);
        m.execute_batch(
            "CREATE TABLE memory_archive(id TEXT PRIMARY KEY, title TEXT, type TEXT,
                archive_reason TEXT, archived_at TEXT);").unwrap();
        m.execute(
            "INSERT INTO memory_archive VALUES('m1','被遗忘的标题','fact','低重要性','2026-10-01')",
            []).unwrap();
        drop(m);
        let Json(v) = memories_archive_api().await;
        assert_eq!(v["archived"], serde_json::json!(1), "{v}");
        let items = v["items"].as_array().cloned().unwrap_or_default();
        assert_eq!(items.len(), 1, "{v}");
        assert_eq!(items[0]["id"], serde_json::json!("m1"), "{v}");
        assert_eq!(items[0]["title"], serde_json::json!("被遗忘的标题"), "{v}");
        assert_eq!(items[0]["reason"], serde_json::json!("低重要性"), "{v}");
    }

    /// graph_centrality：无 pagerank 列 → items:[] + 固定 note（升级指引文案锚）
    #[tokio::test]
    async fn x3_graph_centrality_shape() {
        let e = fx("gc");
        let k = kernel_at(&e);
        k.execute_batch("CREATE TABLE kg_entities(name TEXT PRIMARY KEY);").unwrap();
        drop(k);
        let Json(v) = graph_centrality_api(axum::extract::Query(qmap(&[("limit", "20")]))).await;
        assert_eq!(v["items"], serde_json::json!([]), "{v}");
        assert_eq!(v["note"], serde_json::json!("pagerank 未刷新——先跑社区检测"), "{v}");
    }

    /// spaces_stats（lib.rs 迁出件）：双库聚合行形状（memories/chunks/entities 计数 +
    /// 十键全在）
    #[tokio::test]
    async fn x3_spaces_stats_shape() {
        let e = fx("ss");
        mem_at(&e).execute_batch(
            "CREATE TABLE spaces(id TEXT PRIMARY KEY, name TEXT, created_at TEXT);
             CREATE TABLE memories(id TEXT PRIMARY KEY, space_id TEXT, status TEXT, created_at TEXT);
             INSERT INTO spaces VALUES('default','默认','2026-10-01');
             INSERT INTO memories VALUES('m1','default','active','2026-10-20');").unwrap();
        let Json(v) = spaces_stats_api().await;
        let arr = v["spaces"].as_array().cloned().unwrap_or_default();
        assert_eq!(arr.len(), 1, "{v}");
        assert_eq!(arr[0]["id"], serde_json::json!("default"), "{v}");
        assert_eq!(arr[0]["memories"], serde_json::json!(1), "{v}");
        assert_eq!(arr[0]["memories_active"], serde_json::json!(1), "{v}");
        for k in ["name", "sharing", "archived", "created_at", "chunks", "files",
                  "entities", "last_activity"] {
            assert!(arr[0].get(k).is_some(), "缺键 {k}: {}", arr[0]);
        }
    }

    /// 包裹锚（api_mem 域）：此处迁移的七 handler 函数体内须含 spawn_blocking。
    /// 迁移前红=缺口观测表明；迁移后绿且防回退（X1 同型）。
    #[test]
    fn x3_blocking_wrap_anchored() {
        let src = include_str!("api_mem.rs");
        for fn_name in ["links_suggest_api", "flags_api", "briefing_api", "crystals_api",
            "follow_ups_api", "health_metrics_api", "memories_archive_api",
            "graph_centrality_api"] {
            let seg = src.split(&format!("\npub(crate) async fn {fn_name}")).nth(1)
                .unwrap_or_else(|| panic!("{fn_name} 定义可定位"));
            let body = &seg[..seg.find("\n}").unwrap_or(seg.len())];
            assert!(body.contains("spawn_blocking"),
                "{fn_name} 同步段须在 spawn_blocking 内执行（X3 批二迁移不得回退）");
        }
    }

    /// 包裹锚（lib.rs 域）：spaces_stats_api 函数体内须含 spawn_blocking（X3 迁出+迁移；
    /// 扫描的是 lib.rs 源、针头不带可见性前缀兼容迁出前嵌套形态）
    #[test]
    fn x3_lib_spaces_stats_wrap_anchored() {
        let src = include_str!("lib.rs");
        let seg = src.split("async fn spaces_stats_api").nth(1)
            .unwrap_or_else(|| panic!("spaces_stats_api 定义可定位"));
        let body = &seg[..seg.find("\n}").unwrap_or(seg.len())];
        assert!(body.contains("spawn_blocking"),
            "spaces_stats_api 双库聚合段须在 spawn_blocking 内执行（X3 批二迁移不得回退）");
    }
}

// ═══ /3：crystal_detail 身份拒 + 写面空间归属 ═══
// 隔离域串扰 实锤：①身份 key 直连 /api/crystal_detail 拿到 BETA 结晶全文（crystals 无
// 空间维度）；②身份经 /mcp memory_link 跨空间建链 ok:true。修复：crystal_detail 身份
// 定性拒（403 可读文案）；memory_link/improve 按 write_scope_spaces 校验目标空间。
#[cfg(test)]
mod crit23_mem_scope_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 钉 ST_HOME + memory.db（memories/links/crystals）+ 身份 key（ed1/editor/[alpha]）
    fn fx(tag: &str) -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_c23_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        Connection::open(dir.join("kernel.db")).unwrap()
            .execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        Connection::open(dir.join("memory.db")).unwrap().execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL DEFAULT 0.5, labels TEXT DEFAULT '', source_ref TEXT DEFAULT '',
               created_at TEXT DEFAULT '', status TEXT DEFAULT 'active', supersedes TEXT DEFAULT '',
               is_latest INTEGER DEFAULT 1, follow_up_at TEXT DEFAULT '',
               source_grounding TEXT DEFAULT '', hit_count INTEGER DEFAULT 0,
               last_accessed_at TEXT DEFAULT '', space_id TEXT DEFAULT 'default');
             CREATE TABLE links(src TEXT, dst TEXT, relation TEXT, created_at TEXT,
               confidence REAL DEFAULT 1.0, status TEXT DEFAULT 'active');
             CREATE TABLE crystals(id TEXT PRIMARY KEY, title TEXT, content TEXT,
               mem_ids TEXT, score REAL, updated_at TEXT, archived INTEGER DEFAULT 0);").unwrap();
        std::fs::write(dir.join("remote_access.json"),
            r#"{"enabled":true,"users":{"ed1":{"key":"k_c23_ed","role":"editor","spaces":["alpha"],"enabled":true}}}"#
        ).unwrap();
        (lock, dir)
    }

    fn id_headers() -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", axum::http::HeaderValue::from_static("k_c23_ed"));
        h
    }

    async fn body_of(r: axum::response::Response) -> (axum::http::StatusCode, serde_json::Value) {
        let st = r.status();
        let v = serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
        (st, v)
    }

    /// 修2 回归测试（红=修复前 200 全文）：身份 key 请求 crystal_detail → 403 + 可读文案，
    /// 正文绝不携带结晶内容
    #[tokio::test]
    async fn crit2_crystal_detail_denied_for_identity() {
        let (_g, dir) = fx("cry");
        Connection::open(dir.join("memory.db")).unwrap().execute(
            "INSERT INTO crystals(id,title,content,mem_ids,score,updated_at) VALUES\
             ('c_beta','BETA-CRYSTAL','BETA-CRYSTAL-SECRET-FULLTEXT','[]',0.9,'2026-10-23')",
            []).unwrap();
        let mut q = std::collections::HashMap::new();
        q.insert("id".to_string(), "c_beta".to_string());
        let (st, v) = body_of(crystal_detail_api(id_headers(), axum::http::Uri::default(),
            axum::extract::Query(q)).await).await;
        assert_eq!(st, axum::http::StatusCode::FORBIDDEN, "身份 key 须 403: {v}");
        assert!(v["error"].as_str().unwrap_or("").contains("跨空间全局层"),
            "可读拒绝文案（指引本机/root 形态）: {v}");
        assert!(!v.to_string().contains("BETA-CRYSTAL-SECRET"),
            "拒绝体不得携带结晶正文: {v}");
    }

    /// 修2 兼容锚：root/本机（无身份头）crystal_detail 保持原有行为（200 全文照常）
    #[tokio::test]
    async fn crit2_crystal_detail_root_unchanged() {
        let (_g, dir) = fx("cryroot");
        Connection::open(dir.join("memory.db")).unwrap().execute(
            "INSERT INTO crystals(id,title,content,mem_ids,score,updated_at) VALUES\
             ('c1','标题','正文内容','[]',0.9,'2026-10-23')", []).unwrap();
        let mut q = std::collections::HashMap::new();
        q.insert("id".to_string(), "c1".to_string());
        let (st, v) = body_of(crystal_detail_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(), axum::extract::Query(q)).await).await;
        assert_eq!(st, axum::http::StatusCode::OK, "{v}");
        assert_eq!(v["content"], serde_json::json!("正文内容"), "root 全文照常: {v}");
    }

    /// 修3 回归测试（红=修复前 ok:true 跨空间链落库）：身份 key（[alpha]）alpha→beta 建链拒，
    /// links 表零写入
    #[tokio::test]
    async fn crit3_memory_link_cross_space_denied_for_identity() {
        let (_g, dir) = fx("linkdeny");
        let c = Connection::open(dir.join("memory.db")).unwrap();
        c.execute("INSERT INTO memories(id,title,space_id) VALUES('m_a','a','alpha')", []).unwrap();
        c.execute("INSERT INTO memories(id,title,space_id) VALUES('m_b','b','beta')", []).unwrap();
        let Json(r) = memory_link_api(id_headers(), axum::http::Uri::default(),
            Json(serde_json::json!({"src": "m_a", "dst": "m_b", "relation": "supports"}))).await;
        assert_eq!(r["ok"], serde_json::json!(false), "跨空间建链须拒: {r}");
        assert!(r["error"].as_str().unwrap_or("").contains("跨空间写越权"),
            "可读越权错误: {r}");
        let n: i64 = c.query_row("SELECT COUNT(*) FROM links WHERE dst='m_b'", [], |x| x.get(0)).unwrap();
        assert_eq!(n, 0, "拒收不得落库");
    }

    /// 修3 正当路径锚：授权空间内（alpha→alpha）身份建链成功
    #[tokio::test]
    async fn crit3_memory_link_authorized_space_ok_for_identity() {
        let (_g, dir) = fx("linkok");
        let c = Connection::open(dir.join("memory.db")).unwrap();
        c.execute("INSERT INTO memories(id,title,space_id) VALUES('m_a','a','alpha')", []).unwrap();
        c.execute("INSERT INTO memories(id,title,space_id) VALUES('m_a2','a2','alpha')", []).unwrap();
        let Json(r) = memory_link_api(id_headers(), axum::http::Uri::default(),
            Json(serde_json::json!({"src": "m_a", "dst": "m_a2", "relation": "supports"}))).await;
        assert_eq!(r["ok"], serde_json::json!(true), "授权空间内建链须成功: {r}");
    }

    /// 修3 兼容锚：root/本机跨空间建链保持原有行为（ok:true——全权形态不限）
    #[tokio::test]
    async fn crit3_memory_link_root_cross_space_unchanged() {
        let (_g, dir) = fx("linkroot");
        let c = Connection::open(dir.join("memory.db")).unwrap();
        c.execute("INSERT INTO memories(id,title,space_id) VALUES('m_a','a','alpha')", []).unwrap();
        c.execute("INSERT INTO memories(id,title,space_id) VALUES('m_b','b','beta')", []).unwrap();
        let Json(r) = memory_link_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!({"src": "m_a", "dst": "m_b", "relation": "supports"}))).await;
        assert_eq!(r["ok"], serde_json::json!(true), "root 跨空间链不受新校验影响: {r}");
    }

    /// 修3：improve 写面同型收口——身份 key 对 beta 空间记忆调权拒（importance 不动）
    #[tokio::test]
    async fn crit3_improve_cross_space_denied_for_identity() {
        let (_g, dir) = fx("imp");
        let c = Connection::open(dir.join("memory.db")).unwrap();
        c.execute("INSERT INTO memories(id,title,content,type,importance,space_id) \
             VALUES('m_b','beta','beta 正文','fact',0.5,'beta')", []).unwrap();
        let Json(r) = improve_api(id_headers(), axum::http::Uri::default(),
            Json(serde_json::json!({"id": "m_b", "rating": 1}))).await;
        assert_eq!(r["ok"], serde_json::json!(false), "跨空间调权须拒: {r}");
        assert!(r["error"].as_str().unwrap_or("").contains("跨空间写越权"), "可读越权错误: {r}");
        let imp: f64 = c.query_row("SELECT importance FROM memories WHERE id='m_b'",
            [], |x| x.get(0)).unwrap();
        assert!((imp - 0.5).abs() < 1e-9, "拒收不得改重要度: {imp}");
    }
}

// ═══ ：受限身份实测泄漏收口的红绿回归 ═══
// 泄漏实锤（审计报告）：forget_stale_memories dry-run 列出跨空间记忆标题+矛盾原因、
// adjudicate_plans 返回跨空间审裁计划含备注；：adjudicate 族不校验授权集、
// pending_resolve 落 default 不透传空间。夹具照 crit23 模式（ST_HOME_TEST_LOCK 串行 +
// 临时 ST_HOME + 身份 key ed1/editor/[alpha]；memory.db 最小超集 + kernel.db）。
// 通道双覆盖：身份 key 直连（headers x-shutong-key → identity_principal_of）与
// /mcp dispatch 模拟（body.scope_spaces 注入，write_scope_spaces 第二通道）。
#[cfg(test)]
mod i3_governance_scope_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// a②：handler 返回 Response 后的响应体解包助手（状态码断言走 oneshot 红测）
    async fn pj(r: axum::response::Response) -> serde_json::Value {
        serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap()
    }

    /// 钉 ST_HOME + memory.db（memories/flags/links/adjudication 双表最小超集）+
    /// kernel.db（pending + 镜像 memories 窄表）+ 身份 key（ed1/editor/[alpha]）
    fn fx(tag: &str) -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_i3gov_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        Connection::open(dir.join("kernel.db")).unwrap()
            .execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;
             CREATE TABLE pending(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL, confidence REAL, source_ref TEXT, created_at TEXT,
               space_id TEXT NOT NULL DEFAULT 'default');
             CREATE TABLE memories(id TEXT PRIMARY KEY, status TEXT);").unwrap();
        Connection::open(dir.join("memory.db")).unwrap().execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL DEFAULT 0.5, labels TEXT DEFAULT '', source_ref TEXT DEFAULT '',
               created_at TEXT DEFAULT '', status TEXT DEFAULT 'active', supersedes TEXT DEFAULT '',
               owner TEXT DEFAULT 'shared', last_confirmed TEXT DEFAULT '',
               claim_status TEXT DEFAULT 'asserted', importance_cap REAL DEFAULT 1.0,
               relation TEXT DEFAULT '', is_latest INTEGER DEFAULT 1,
               valid_from TEXT DEFAULT '', valid_to TEXT DEFAULT '', cognitive_type TEXT DEFAULT '',
               follow_up_at TEXT DEFAULT '', source_grounding TEXT DEFAULT '',
               hit_count INTEGER NOT NULL DEFAULT 0, last_accessed_at TEXT NOT NULL DEFAULT '',
               space_id TEXT DEFAULT 'default');
             CREATE TABLE flags(id TEXT PRIMARY KEY, kind TEXT, mem_ids TEXT, reason TEXT,
               status TEXT DEFAULT 'open', created_at TEXT, expires_at TEXT DEFAULT '',
               deferred_until TEXT DEFAULT '');
             CREATE TABLE links(src TEXT, dst TEXT, relation TEXT, created_at TEXT,
               confidence REAL DEFAULT 1.0, status TEXT DEFAULT 'active',
               PRIMARY KEY(src,dst,relation));
             CREATE TABLE adjudication_plans(plan_id TEXT PRIMARY KEY, mem_a TEXT, mem_b TEXT,
               action TEXT, note TEXT, created_at TEXT, status TEXT, ver_a TEXT, ver_b TEXT,
               expires_at TEXT, applied_result TEXT);
             CREATE TABLE adjudication_audit(plan_id TEXT, event TEXT, detail TEXT, ts TEXT);").unwrap();
        std::fs::write(dir.join("remote_access.json"),
            r#"{"enabled":true,"users":{"ed1":{"key":"k_i3_ed","role":"editor","spaces":["alpha"],"enabled":true}}}"#
        ).unwrap();
        (lock, dir)
    }

    /// 身份 key 直连通道（/api 形态；write_scope_spaces 第一通道）
    fn id_headers() -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", axum::http::HeaderValue::from_static("k_i3_ed"));
        h
    }

    fn ins_mem(conn: &Connection, id: &str, space: &str, imp: f64, created: &str) {
        conn.execute(
            "INSERT INTO memories(id,title,content,type,importance,status,created_at,space_id) \
             VALUES(?,?,?,?,?,'active',?,?)",
            rusqlite::params![id, format!("t_{id}"), format!("c_{id}"), "fact", imp, created, space]).unwrap();
    }

    // ── 面1：forget_stale_memories 候选集按授权空间过滤（dry-run 与 execute 同口径）──

    /// 回归测试（红=现状 plan 含 beta 标题+矛盾原因）：身份 [alpha] dry-run 只出 alpha
    /// 候选；execute 同口径不归档 beta 行
    #[tokio::test]
    async fn i3_forget_stale_identity_excludes_other_space() {
        let (_g, _dir) = fx("forget");
        let c = mem_db();
        ins_mem(&c, "stale_a", "alpha", 0.1, "2020-01-01T00:00:00+00:00");
        ins_mem(&c, "stale_b", "beta", 0.1, "2020-01-02T00:00:00+00:00");
        // beta 矛盾 flag（第二候选源：矛盾未解决）
        c.execute(
            "INSERT INTO flags(id,kind,mem_ids,reason,status,created_at) VALUES\
             ('f_contra','contradiction','[\"stale_b\"]','BETA-SECRET-CONFLICT','open','2026-10-01')",
            []).unwrap();
        let Json(r) = forget_stale_api(id_headers(), axum::http::Uri::default(),
            Json(serde_json::json!({"dry_run": true}))).await;
        assert_eq!(r["plan_count"], serde_json::json!(1),
            "身份候选集只含授权空间 alpha 行: {r}");
        assert!(!r.to_string().contains("stale_b") && !r.to_string().contains("BETA-SECRET"),
            "beta 标题/矛盾原因不得进清理计划: {r}");
        // execute 同口径：beta 记忆不得被归档删除
        let Json(r2) = forget_stale_api(id_headers(), axum::http::Uri::default(),
            Json(serde_json::json!({"execute": true, "dry_run": false}))).await;
        let n: i64 = c.query_row("SELECT COUNT(*) FROM memories WHERE id='stale_b'",
            [], |x| x.get(0)).unwrap();
        assert_eq!(n, 1, "execute 与 dry-run 同口径——beta 记忆保留: {r2}");
    }

    /// root/本机（无身份头）全库候选不变（兼容锚）
    #[tokio::test]
    async fn i3_forget_stale_root_full_db_unchanged() {
        let (_g, _dir) = fx("forgeroot");
        let c = mem_db();
        ins_mem(&c, "stale_a", "alpha", 0.1, "2020-01-01T00:00:00+00:00");
        ins_mem(&c, "stale_b", "beta", 0.1, "2020-01-02T00:00:00+00:00");
        c.execute(
            "INSERT INTO flags(id,kind,mem_ids,reason,status,created_at) VALUES\
             ('f_contra','contradiction','[\"stale_b\"]','BETA-SECRET-CONFLICT','open','2026-10-01')",
            []).unwrap();
        let Json(r) = forget_stale_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!({"dry_run": true}))).await;
        assert_eq!(r["plan_count"], serde_json::json!(2),
            "root 全库候选（stale_a 低重要 + stale_b 去重合并两源）: {r}");
    }

    /// /mcp dispatch 通道（body.scope_spaces 注入）同口径过滤
    #[tokio::test]
    async fn i3_forget_stale_dispatch_scope_channel() {
        let (_g, _dir) = fx("forgetdisp");
        let c = mem_db();
        ins_mem(&c, "stale_a", "alpha", 0.1, "2020-01-01T00:00:00+00:00");
        ins_mem(&c, "stale_b", "beta", 0.1, "2020-01-02T00:00:00+00:00");
        let Json(r) = forget_stale_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!({"dry_run": true, "scope_spaces": ["alpha"]}))).await;
        assert_eq!(r["plan_count"], serde_json::json!(1),
            "dispatch 注入授权集同样过滤（write_scope_spaces 第二通道）: {r}");
    }

    // ── 面2：adjudicate 建单授权集闸（同空间但整对在他人空间）──

    /// 回归测试（红=现状 ok:true 建单+beta 标题经预览响应外泄）：身份对 beta-beta 对建单拒
    #[tokio::test]
    async fn i3_adjudicate_outside_scope_pair_denied() {
        let (_g, _dir) = fx("adjdeny");
        let c = mem_db();
        ins_mem(&c, "m_b1", "beta", 0.5, "2026-10-20T00:00:00+00:00");
        ins_mem(&c, "m_b2", "beta", 0.5, "2026-10-20T00:00:00+00:00");
        let Json(r) = adjudicate_preview_api(id_headers(), axum::http::Uri::default(),
            Json(serde_json::json!({"mem_a": "m_b1", "mem_b": "m_b2",
                "action": "keep_memory", "keep": "m_b1", "note": "越权审裁"}))).await;
        assert_eq!(r["ok"], serde_json::json!(false), "同空间但整对在 beta=越权建单: {r}");
        assert!(r["error"].as_str().unwrap_or_default().contains("跨空间写越权"),
            "可读越权错误: {r}");
        assert!(!r.to_string().contains("t_m_b"), "预览响应不得外泄 beta 标题: {r}");
        let n: i64 = c.query_row("SELECT COUNT(*) FROM adjudication_plans", [], |x| x.get(0)).unwrap();
        assert_eq!(n, 0, "越权建单不得落库");
    }

    /// 授权内成功锚：alpha-alpha 对建单 ok
    #[tokio::test]
    async fn i3_adjudicate_authorized_pair_ok() {
        let (_g, _dir) = fx("adjok");
        let c = mem_db();
        ins_mem(&c, "m_a1", "alpha", 0.5, "2026-10-20T00:00:00+00:00");
        ins_mem(&c, "m_a2", "alpha", 0.5, "2026-10-20T00:00:00+00:00");
        let Json(r) = adjudicate_preview_api(id_headers(), axum::http::Uri::default(),
            Json(serde_json::json!({"mem_a": "m_a1", "mem_b": "m_a2",
                "action": "keep_memory", "keep": "m_a1", "note": "授权内审裁"}))).await;
        assert_eq!(r["ok"], serde_json::json!(true), "授权空间内建单须成功: {r}");
    }

    /// root 兼容锚：无身份对 beta-beta 建单照常（零变化）
    #[tokio::test]
    async fn i3_adjudicate_root_cross_space_unchanged() {
        let (_g, _dir) = fx("adjroot");
        let c = mem_db();
        ins_mem(&c, "m_b1", "beta", 0.5, "2026-10-20T00:00:00+00:00");
        ins_mem(&c, "m_b2", "beta", 0.5, "2026-10-20T00:00:00+00:00");
        let Json(r) = adjudicate_preview_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!({"mem_a": "m_b1", "mem_b": "m_b2",
                "action": "keep_memory", "keep": "m_b1", "note": "root 全权"}))).await;
        assert_eq!(r["ok"], serde_json::json!(true), "root 建单不受授权集闸影响: {r}");
    }

    // ── 面3：adjudicate_apply 执行前同校验（tx 锁内防 TOCTOU）──

    /// 回归测试（红=现状放行到执行段）：身份带票执行 beta-beta 计划拒，plan 保持 pending
    #[tokio::test]
    async fn i3_adjudicate_apply_outside_scope_denied() {
        let (_g, _dir) = fx("applydeny");
        let c = mem_db();
        ins_mem(&c, "m_b1", "beta", 0.5, "2026-10-20T00:00:00+00:00");
        ins_mem(&c, "m_b2", "beta", 0.5, "2026-10-20T00:00:00+00:00");
        let (va, vb) = (obj_version(&c, "m_b1").unwrap_or_default(),
                        obj_version(&c, "m_b2").unwrap_or_default());
        c.execute(
            "INSERT INTO adjudication_plans(plan_id,mem_a,mem_b,action,note,created_at,status,ver_a,ver_b,expires_at,applied_result)
             VALUES('p_beta','m_b1','m_b2','keep_memory:m_b1','root 预造','2026-10-22T00:00:00+00:00','pending',?,?,'2099-01-01T00:00:00+00:00','')",
            rusqlite::params![va, vb]).unwrap();
        let Json(r) = adjudicate_apply_api(id_headers(), axum::http::Uri::default(),
            Json(serde_json::json!({"plan_id": "p_beta"}))).await;
        assert_eq!(r["ok"], serde_json::json!(false), "身份执行他人空间计划须拒: {r}");
        assert!(r["error"].as_str().unwrap_or_default().contains("跨空间写越权"),
            "可读越权错误（tx 内校验）: {r}");
        let (st, mb_status): (String, String) = c.query_row(
            "SELECT (SELECT status FROM adjudication_plans WHERE plan_id='p_beta'), \
                    (SELECT status FROM memories WHERE id='m_b2')", [], |x| Ok((x.get(0)?, x.get(1)?))).unwrap();
        assert_eq!(st, "pending", "越权拒后计划保持 pending（不落 applied）");
        assert_eq!(mb_status, "active", "beta 记忆状态不得被改动");
    }

    /// root 兼容锚：无身份执行 beta-beta 计划照常成功
    #[tokio::test]
    async fn i3_adjudicate_apply_root_unchanged() {
        let (_g, _dir) = fx("applyroot");
        let c = mem_db();
        ins_mem(&c, "m_b1", "beta", 0.5, "2026-10-20T00:00:00+00:00");
        ins_mem(&c, "m_b2", "beta", 0.5, "2026-10-20T00:00:00+00:00");
        let (va, vb) = (obj_version(&c, "m_b1").unwrap_or_default(),
                        obj_version(&c, "m_b2").unwrap_or_default());
        c.execute(
            "INSERT INTO adjudication_plans(plan_id,mem_a,mem_b,action,note,created_at,status,ver_a,ver_b,expires_at,applied_result)
             VALUES('p_beta','m_b1','m_b2','keep_memory:m_b1','root 执行','2026-10-22T00:00:00+00:00','pending',?,?,'2099-01-01T00:00:00+00:00','')",
            rusqlite::params![va, vb]).unwrap();
        let Json(r) = adjudicate_apply_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!({"plan_id": "p_beta"}))).await;
        assert_eq!(r["ok"], serde_json::json!(true), "root 执行不受闸影响: {r}");
    }

    // ── 面4：adjudicate_plans 身份下仅见授权空间内记忆的计划 ──

    /// 回归测试（红=现状三条全返回含 beta note 备注）：身份 [alpha] 仅见 alpha-alpha 计划
    #[tokio::test]
    async fn i3_adjudicate_plans_identity_scoped() {
        let (_g, _dir) = fx("plans");
        let c = mem_db();
        ins_mem(&c, "m_a1", "alpha", 0.5, "2026-10-20T00:00:00+00:00");
        ins_mem(&c, "m_a2", "alpha", 0.5, "2026-10-20T00:00:00+00:00");
        ins_mem(&c, "m_b1", "beta", 0.5, "2026-10-20T00:00:00+00:00");
        ins_mem(&c, "m_b2", "beta", 0.5, "2026-10-20T00:00:00+00:00");
        for (pid, a, b, note) in [("p_aa", "m_a1", "m_a2", "授权内计划"),
                                  ("p_bb", "m_b1", "m_b2", "BETA-SECRET-NOTE"),
                                  ("p_ab", "m_a1", "m_b1", "历史跨空间对")] {
            c.execute(
                "INSERT INTO adjudication_plans(plan_id,mem_a,mem_b,action,note,created_at,status,applied_result) \
                 VALUES(?,?,?,'keep_both_linked',?,'2026-10-22T00:00:00+00:00','pending','')",
                rusqlite::params![pid, a, b, note]).unwrap();
        }
        let axum::Json(v) = adjudicate_plans_api(id_headers(), axum::http::Uri::default(),
            axum::extract::Query(std::collections::HashMap::<String, String>::new())).await;
        let ids: Vec<String> = v.as_array().cloned().unwrap_or_default().iter()
            .map(|row| row["plan_id"].as_str().unwrap_or_default().to_string()).collect();
        assert_eq!(ids, vec!["p_aa".to_string()], "身份仅见 alpha-alpha 计划: {v}");
        assert!(!v.to_string().contains("BETA-SECRET"), "beta 计划备注不得外泄: {v}");
    }

    /// root 兼容锚：无身份三条全见（含跨空间历史行）
    #[tokio::test]
    async fn i3_adjudicate_plans_root_full_list_unchanged() {
        let (_g, _dir) = fx("plansroot");
        let c = mem_db();
        ins_mem(&c, "m_a1", "alpha", 0.5, "2026-10-20T00:00:00+00:00");
        ins_mem(&c, "m_b1", "beta", 0.5, "2026-10-20T00:00:00+00:00");
        for (pid, a, b) in [("p_aa", "m_a1", "m_a1"), ("p_bb", "m_b1", "m_b1"), ("p_ab", "m_a1", "m_b1")] {
            c.execute(
                "INSERT INTO adjudication_plans(plan_id,mem_a,mem_b,action,note,created_at,status,applied_result) \
                 VALUES(?,?,?,'keep_both_linked','n','2026-10-22T00:00:00+00:00','pending','')",
                rusqlite::params![pid, a, b]).unwrap();
        }
        let axum::Json(v) = adjudicate_plans_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            axum::extract::Query(std::collections::HashMap::<String, String>::new())).await;
        assert_eq!(v.as_array().cloned().unwrap_or_default().len(), 3, "root 全量可见: {v}");
    }

    // ── 面5：resolve_flag 归属校验（mem_ids 逐 id）──

    /// 回归测试（红=现状 ok:true 关掉他人空间 flag）：身份 resolve beta flag 拒且保持 open
    #[tokio::test]
    async fn i3_resolve_flag_outside_scope_denied() {
        let (_g, _dir) = fx("flagdeny");
        let c = mem_db();
        ins_mem(&c, "m_b1", "beta", 0.5, "2026-10-20T00:00:00+00:00");
        c.execute(
            "INSERT INTO flags(id,kind,mem_ids,reason,status,created_at) VALUES\
             ('f_beta','contradiction','[\"m_b1\"]','beta 矛盾','open','2026-10-01')", []).unwrap();
        let Json(r) = flag_resolve_api(id_headers(), axum::http::Uri::default(),
            Json(serde_json::json!({"id": "f_beta", "action": "resolved"}))).await;
        assert_eq!(r["ok"], serde_json::json!(false), "越权关 flag 须拒: {r}");
        assert!(r["error"].as_str().unwrap_or_default().contains("跨空间写越权"), "可读错误: {r}");
        let st: String = c.query_row("SELECT status FROM flags WHERE id='f_beta'", [], |x| x.get(0)).unwrap();
        assert_eq!(st, "open", "flag 保持 open");
    }

    /// 授权内成功锚：alpha flag 身份 resolve ok
    #[tokio::test]
    async fn i3_resolve_flag_authorized_ok() {
        let (_g, _dir) = fx("flagok");
        let c = mem_db();
        ins_mem(&c, "m_a1", "alpha", 0.5, "2026-10-20T00:00:00+00:00");
        c.execute(
            "INSERT INTO flags(id,kind,mem_ids,reason,status,created_at) VALUES\
             ('f_alpha','contradiction','[\"m_a1\"]','alpha 矛盾','open','2026-10-01')", []).unwrap();
        let Json(r) = flag_resolve_api(id_headers(), axum::http::Uri::default(),
            Json(serde_json::json!({"id": "f_alpha", "action": "resolved"}))).await;
        assert_eq!(r["ok"], serde_json::json!(true), "授权空间内 flag 处置须成功: {r}");
    }

    /// root 兼容锚：无身份处置 beta flag 照常
    #[tokio::test]
    async fn i3_resolve_flag_root_unchanged() {
        let (_g, _dir) = fx("flagroot");
        let c = mem_db();
        ins_mem(&c, "m_b1", "beta", 0.5, "2026-10-20T00:00:00+00:00");
        c.execute(
            "INSERT INTO flags(id,kind,mem_ids,reason,status,created_at) VALUES\
             ('f_beta','contradiction','[\"m_b1\"]','beta 矛盾','open','2026-10-01')", []).unwrap();
        let Json(r) = flag_resolve_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!({"id": "f_beta"}))).await;
        assert_eq!(r["ok"], serde_json::json!(true), "root 处置不受闸影响: {r}");
    }

    // ── 面6：pending_resolve 归属校验 + 空间透传 ──

    /// 回归测试（红=现状走到模型检查/gguf 错误，行归属无人把关）：身份对 beta 待确认项
    /// accept 拒且行保留
    #[tokio::test]
    async fn i3_pending_resolve_outside_scope_denied() {
        let (_g, _dir) = fx("penddeny");
        let k = Connection::open(kernel_db()).unwrap();
        k.execute(
            "INSERT INTO pending(id,title,content,type,importance,confidence,source_ref,created_at,space_id) \
             VALUES('p_beta','BETA-PENDING-TITLE','beta 待确认正文','fact',0.5,0.9,'','2026-10-22T00:00:00+00:00','beta')",
            []).unwrap();
        let r = pj(pending_resolve_api(id_headers(), axum::http::Uri::default(),
            Json(serde_json::json!({"id": "p_beta", "accept": true}))).await).await;
        assert_eq!(r["ok"], serde_json::json!(false), "越权转正须拒: {r}");
        assert!(r["error"].as_str().unwrap_or_default().contains("跨空间写越权"), "可读错误: {r}");
        let n: i64 = k.query_row("SELECT COUNT(*) FROM pending WHERE id='p_beta'", [], |x| x.get(0)).unwrap();
        assert_eq!(n, 1, "拒后行保留");
        // reject（accept:false）同样受归属校验——越权删行也不给
        let r2 = pj(pending_resolve_api(id_headers(), axum::http::Uri::default(),
            Json(serde_json::json!({"id": "p_beta", "accept": false}))).await).await;
        assert_eq!(r2["ok"], serde_json::json!(false), "越权拒绝（删行）同样须拒: {r2}");
        let n2: i64 = k.query_row("SELECT COUNT(*) FROM pending WHERE id='p_beta'", [], |x| x.get(0)).unwrap();
        assert_eq!(n2, 1, "越权删行不得生效");
    }

    /// root 兼容锚：无身份 reject 照常删行（空间透传不改变 root 路径行为面）
    #[tokio::test]
    async fn i3_pending_resolve_root_reject_unchanged() {
        let (_g, _dir) = fx("pendroot");
        let k = Connection::open(kernel_db()).unwrap();
        k.execute(
            "INSERT INTO pending(id,title,content,type,importance,confidence,source_ref,created_at,space_id) \
             VALUES('p_beta','BETA-PENDING-TITLE','beta 待确认正文','fact',0.5,0.9,'','2026-10-22T00:00:00+00:00','beta')",
            []).unwrap();
        let r = pj(pending_resolve_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!({"id": "p_beta", "accept": false}))).await).await;
        assert_eq!(r["ok"], serde_json::json!(true), "root reject 不受闸影响: {r}");
        assert_eq!(r["action"], serde_json::json!("rejected"), "{r}");
    }

    /// 空间透传静态检查（真模型不可得，accept 成功路径按 x 型静态检查把关）：pending 转正
    /// 须走 remember_core_event_spaced 透传行 space_id（不再恒落 default）
    #[test]
    fn i3_pending_accept_space_passthrough_anchored() {
        let src = include_str!("api_mem.rs");
        let seg = src.split("pub(crate) async fn pending_resolve_api").nth(1)
            .unwrap_or_else(|| panic!("pending_resolve_api 定义可定位"));
        let body = &seg[..seg.find("\n}").unwrap_or(seg.len())];
        assert!(body.contains("remember_core_event_spaced"),
            "pending 转正须走带空间写入链 remember_core_event_spaced（透传行 space_id）: 见函数体");
    }

    // ── 面7：review_act 统一审阅流入口（MCP adjudicate_apply 实际落点）──

    /// 回归测试（红=现状返回 preview 携 beta 标题证据）：身份经 review/act 裁决 beta flag 拒
    #[tokio::test]
    async fn i3_review_act_flag_outside_scope_denied() {
        let (_g, _dir) = fx("ractdeny");
        let c = mem_db();
        ins_mem(&c, "m_b1", "beta", 0.5, "2026-10-20T00:00:00+00:00");
        ins_mem(&c, "m_b2", "beta", 0.5, "2026-10-21T00:00:00+00:00");
        c.execute(
            "INSERT INTO flags(id,kind,mem_ids,reason,status,created_at) VALUES\
             ('f_beta','contradiction','[\"m_b1\",\"m_b2\"]','beta 矛盾','open','2026-10-01')", []).unwrap();
        let resp = review_act_api(id_headers(), axum::http::Uri::default(),
            Json(serde_json::json!({"kind": "flag", "id": "f_beta", "action": "keep_newer"}))).await;
        let st = resp.status();
        let v: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(st, axum::http::StatusCode::FORBIDDEN, "身份越权裁决须 403: {v}");
        assert!(v["error"].as_str().unwrap_or_default().contains("跨空间写越权"), "可读错误: {v}");
        assert!(!v.to_string().contains("t_m_b"), "裁决响应不得外泄 beta 标题证据: {v}");
    }

    /// 回归测试（红=现状透传缺失走到 gguf 错误）：身份 kind=pending 对 beta 待确认项
    /// confirm → 拒（scope 透传下游生效）
    #[tokio::test]
    async fn i3_review_act_pending_scope_transferred() {
        let (_g, _dir) = fx("ractpend");
        let k = Connection::open(kernel_db()).unwrap();
        k.execute(
            "INSERT INTO pending(id,title,content,type,importance,confidence,source_ref,created_at,space_id) \
             VALUES('p_beta','BETA-PENDING-TITLE','beta 待确认正文','fact',0.5,0.9,'','2026-10-22T00:00:00+00:00','beta')",
            []).unwrap();
        let resp = review_act_api(id_headers(), axum::http::Uri::default(),
            Json(serde_json::json!({"kind": "pending", "id": "p_beta", "action": "confirm"}))).await;
        let v: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(v["ok"], serde_json::json!(false), "透传 scope 后下游须拒: {v}");
        assert!(v["error"].as_str().unwrap_or_default().contains("跨空间写越权"),
            "下游可读越权错误（scope_spaces 透传生效）: {v}");
    }

    /// 回归测试（红=现状身份可弃置他人空间计划）：身份对 beta-beta 计划 dismiss → 403，
    /// 计划保持 pending
    #[tokio::test]
    async fn i3_review_act_plan_dismiss_outside_scope_denied() {
        let (_g, _dir) = fx("ractplan");
        let c = mem_db();
        ins_mem(&c, "m_b1", "beta", 0.5, "2026-10-20T00:00:00+00:00");
        c.execute(
            "INSERT INTO adjudication_plans(plan_id,mem_a,mem_b,action,note,created_at,status,ver_a,ver_b,expires_at,applied_result) \
             VALUES('p_beta','m_b1','m_b1','keep_both_linked','root 预造','2026-10-22T00:00:00+00:00','pending','','','2099-01-01T00:00:00+00:00','')",
            []).unwrap();
        let resp = review_act_api(id_headers(), axum::http::Uri::default(),
            Json(serde_json::json!({"kind": "plan", "id": "p_beta", "action": "dismiss"}))).await;
        let st = resp.status();
        let v: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(st, axum::http::StatusCode::FORBIDDEN, "身份弃置他人空间计划须 403: {v}");
        let pst: String = c.query_row(
            "SELECT status FROM adjudication_plans WHERE plan_id='p_beta'", [], |x| x.get(0)).unwrap();
        assert_eq!(pst, "pending", "越权 dismiss 不得生效（计划保持 pending）");
        // root 对照：dismiss 照常生效
        let resp2 = review_act_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!({"kind": "plan", "id": "p_beta", "action": "dismiss"}))).await;
        assert_eq!(resp2.status(), axum::http::StatusCode::OK, "root dismiss 不受闸影响");
        let pst2: String = c.query_row(
            "SELECT status FROM adjudication_plans WHERE plan_id='p_beta'", [], |x| x.get(0)).unwrap();
        assert_eq!(pst2, "dismissed", "root dismiss 生效（终态）");
    }

    /// root 兼容锚：无身份 kind=flag keep_visible 照常
    #[tokio::test]
    async fn i3_review_act_root_unchanged() {
        let (_g, _dir) = fx("ractroot");
        let c = mem_db();
        ins_mem(&c, "m_b1", "beta", 0.5, "2026-10-20T00:00:00+00:00");
        c.execute(
            "INSERT INTO flags(id,kind,mem_ids,reason,status,created_at) VALUES\
             ('f_beta','contradiction','[\"m_b1\"]','beta 矛盾','open','2026-10-01')", []).unwrap();
        let resp = review_act_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!({"kind": "flag", "id": "f_beta", "action": "keep_visible"}))).await;
        assert_eq!(resp.status(), axum::http::StatusCode::OK, "root 审阅动作不受闸影响");
    }
}

// ═══ ：artifacts/skill_list 身份分支（api_mem 域）═══
// 回归测试：身份 403（红=修复前 200 全库产物/技能清单）；root 对照锚（形状不变）。
#[cfg(test)]
mod i2_mem_global_guard_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 钉 ST_HOME + 身份 key（edi2/editor/[alpha]）+ memory.db artifacts/skills 表
    fn fx(tag: &str) -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_i2m_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        Connection::open(dir.join("memory.db")).unwrap().execute_batch(
            "CREATE TABLE artifacts(id TEXT, version INTEGER, title TEXT, kind TEXT,
              content_md TEXT, source_refs TEXT, created_at TEXT, updated_at TEXT);
             INSERT INTO artifacts(id,version,title,kind,content_md,created_at,updated_at)
               VALUES('art_beta',1,'beta 产物','note','BETA-ARTIFACT','t','t');
             CREATE TABLE skills(id TEXT PRIMARY KEY, name TEXT, body TEXT, enabled INTEGER, created_at TEXT);
             INSERT INTO skills(id,name,body,enabled,created_at)
               VALUES('sk_beta','beta 技能','BETA-SKILL-BODY',1,'t');
             CREATE TABLE skill_badges(skill_id TEXT, badge TEXT);").unwrap();
        std::fs::write(dir.join("remote_access.json"),
            r#"{"enabled":true,"users":{"edi2":{"key":"k_i2_m","role":"editor","spaces":["alpha"],"enabled":true}}}"#
        ).unwrap();
        (lock, dir)
    }

    fn id_headers() -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", axum::http::HeaderValue::from_static("k_i2_m"));
        h
    }

    async fn body_of(r: axum::response::Response) -> (axum::http::StatusCode, serde_json::Value) {
        let st = r.status();
        let v = serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
        (st, v)
    }

    /// artifacts：身份 403（红=修复前 200 全库产物清单）；root 对照 200 含行（兼容锚）
    #[tokio::test]
    async fn i2_artifacts_denied_for_identity_root_unchanged() {
        let (_g, _dir) = fx("art");
        let (st, v) = body_of(artifacts_api(id_headers(), axum::http::Uri::default()).await).await;
        assert_eq!(st, axum::http::StatusCode::FORBIDDEN, "身份 key 须 403: {v}");
        assert!(v["error"].as_str().unwrap_or("").contains("跨空间全局层"), "可读文案: {v}");
        assert!(!v.to_string().contains("BETA-ARTIFACT"), "拒绝体不得携带清单: {v}");
        // root 对照（兼容锚）
        let (st2, v2) = body_of(artifacts_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default()).await).await;
        assert_eq!(st2, axum::http::StatusCode::OK, "root 照常可读: {v2}");
        assert!(v2.to_string().contains("beta 产物"), "root 产物清单全量: {v2}");
    }

    /// skill_list：身份 403（红=修复前 200 技能全量正文）；root 对照 200 含正文（兼容锚）
    #[tokio::test]
    async fn i2_skill_list_denied_for_identity_root_unchanged() {
        let (_g, _dir) = fx("sk");
        let (st, v) = body_of(skill_list_api(id_headers(), axum::http::Uri::default()).await).await;
        assert_eq!(st, axum::http::StatusCode::FORBIDDEN, "身份 key 须 403: {v}");
        assert!(v["error"].as_str().unwrap_or("").contains("无空间归属"), "可读文案: {v}");
        assert!(!v.to_string().contains("BETA-SKILL-BODY"), "拒绝体不得携带技能正文: {v}");
        // root 对照（兼容锚）
        let (st2, v2) = body_of(skill_list_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default()).await).await;
        assert_eq!(st2, axum::http::StatusCode::OK, "root 照常可读: {v2}");
        assert!(v2.to_string().contains("BETA-SKILL-BODY"), "root 技能全量正文: {v2}");
    }
}

// ═══ R修1/api/briefing 身份泄漏全库简报 + 修4dismiss TOCTOU ═══
// 修1 黑盒实锤：/api/briefing 在 identity_api_allowed GET 白名单内，briefing_api 原无
// 身份分支直回全局 briefing 文件（跨空间记忆标题/近 7 天语料文件名/洞察/待处理标记为
// 全库产物），身份实测取回 BETA-SECRET-HI-TITLE+BETA-INSIGHT-SECRET。修复：身份分支
// 复用 I1 的 rules_api:identity_briefing_preview（授权空间渲染+notes 标注）。
// 修4：kind=plan dismiss 归属校验移入 spawn_blocking 闭包（与 UPDATE 同段，封 TOCTOU）。
// 夹具照 crit23/i3 模式（ST_HOME_TEST_LOCK 串行 + 临时 ST_HOME + 身份 key ed1/editor/[alpha]）。
#[cfg(test)]
mod r_mac_fix_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;
    use std::str::FromStr;

    /// 钉 ST_HOME + memory.db（memories 最小超集）+ kernel.db（chunks 最小）+
    /// 全局简报文件（含 BETA 秘密标记，镜像审计复现件）+ 身份 key ed1/editor/[alpha]
    fn fx(tag: &str) -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_rfix_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        Connection::open(dir.join("memory.db")).unwrap().execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL DEFAULT 0.5, created_at TEXT DEFAULT '', space_id TEXT DEFAULT 'default');").unwrap();
        Connection::open(dir.join("kernel.db")).unwrap().execute_batch(
            "CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, type TEXT, date TEXT,
               space_id TEXT NOT NULL DEFAULT 'default');").unwrap();
        // 全局简报文件：审计同型泄漏载体（跨空间高重要性记忆标题+洞察正文直书文件）
        std::fs::write(dir.join("briefing-2026-10-23.md"), concat!(
            "# 每日简报\n\n## 高重要性记忆\n- BETA-SECRET-HI-TITLE（beta 空间）\n\n",
            "## 洞察\n- BETA-INSIGHT-SECRET（beta 空间洞察正文）\n")).unwrap();
        std::fs::write(dir.join("remote_access.json"),
            r#"{"enabled":true,"users":{"ed1":{"key":"k_rfix_ed","role":"editor","spaces":["alpha"],"enabled":true}}}"#
        ).unwrap();
        (lock, dir)
    }

    fn id_headers() -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", axum::http::HeaderValue::from_static("k_rfix_ed"));
        h
    }

    // ── 修1：/api/briefing 身份分支 ──

    /// 回归测试（红=修复前身份取回全局文件 BETA 秘密）：身份 key 简报不含 beta 秘密，
    /// 按授权空间渲染 + notes 标注（identity_briefing_preview 单一真相源）
    #[tokio::test]
    async fn r1fix_briefing_identity_scoped_no_beta_secret() {
        let (_g, dir) = fx("brief");
        let c = Connection::open(dir.join("memory.db")).unwrap();
        c.execute("INSERT INTO memories(id,title,content,type,importance,created_at,space_id) \
             VALUES('m_hi','BETA-SECRET-HI-TITLE','beta 秘密正文','fact',0.9,'2026-10-20T00:00:00+00:00','beta')", []).unwrap();
        c.execute("INSERT INTO memories(id,title,content,type,importance,created_at,space_id) \
             VALUES('m_a','alpha 高重要','a 正文','decision',0.9,'2026-10-21T00:00:00+00:00','alpha')", []).unwrap();
        let Json(v) = briefing_api(id_headers(), axum::http::Uri::default()).await;
        let b = v["briefing"].as_str().unwrap_or_default();
        assert!(!b.contains("BETA-SECRET-HI-TITLE") && !b.contains("BETA-INSIGHT-SECRET"),
            "身份简报不得携带 beta 秘密（红=修复前全局文件全文直回）: {v}");
        assert!(!v.to_string().contains("BETA-INSIGHT-SECRET"), "全响应无 beta 洞察秘密: {v}");
        assert!(b.contains("空间 alpha") && b.contains("身份视角"),
            "按授权空间现场渲染（identity_briefing_preview 单源）: {v}");
        assert!(b.contains("alpha 高重要"), "授权空间高重要性记忆可见: {v}");
        let notes = v["briefing_notes"].as_array().cloned().unwrap_or_default();
        assert!(!notes.is_empty(), "全局段省略须 notes 标注: {v}");
        assert!(notes.iter().any(|n| n.as_str().unwrap_or("").contains("全局简报文件对身份不可见")),
            "notes 须标注不读全局文件: {v}");
    }

    /// 修1 兼容锚：root/本机（无身份头）保持原有行为——仍读全局 briefing 文件，
    /// 形状 {"briefing": ...} 逐字保留（无 notes 键、beta 内容照常可见=全权形态）
    #[tokio::test]
    async fn r1fix_briefing_root_reads_global_file_unchanged() {
        let (_g, _dir) = fx("briefroot");
        let Json(v) = briefing_api(axum::http::HeaderMap::new(), axum::http::Uri::default()).await;
        assert_eq!(v["briefing"], serde_json::json!(concat!(
            "# 每日简报\n\n## 高重要性记忆\n- BETA-SECRET-HI-TITLE（beta 空间）\n\n",
            "## 洞察\n- BETA-INSIGHT-SECRET（beta 空间洞察正文）\n")),
            "root 取全局文件全文（逐字锚）: {v}");
        assert!(v.get("briefing_notes").is_none(), "root 响应不得多出 notes 键: {v}");
    }

    /// 修1 空间闸：身份 ?space=beta 越权 → gate 错误（api_space_gate 同款文案）
    #[tokio::test]
    async fn r1fix_briefing_identity_space_gate_denies_beta() {
        let (_g, _dir) = fx("briefgate");
        let uri = axum::http::Uri::from_str("/api/briefing?space=beta").unwrap();
        let Json(v) = briefing_api(id_headers(), uri).await;
        assert!(v["error"].as_str().unwrap_or_default().contains("不在该身份可访问范围"),
            "越权空间须 gate 拒（context_bundle_api 同款）: {v}");
    }

    // ── 修4：kind=plan dismiss 归属校验封闭 ──

    /// 修4 静态检查：plan 归属校验（write_scope_check）只允许存在于 apply 前置闸与
    /// dismiss 的 spawn_blocking 闭包内；dismiss 分支之前不得再有共用前置校验
    ///（红=修复前校验在 dismiss 闭包外、与 UPDATE 隔 await——TOCTOU 窗口）
    #[test]
    fn r4fix_plan_dismiss_scope_check_inside_closure_anchored() {
        let src = include_str!("api_mem.rs");
        let seg = src.split("if kind == \"plan\"").nth(1)
            .expect("kind=plan 分支可定位");
        let seg = &seg[..seg.find("if kind == \"health\"").unwrap_or(seg.len())];
        let dismiss_at = seg.find("if action == \"dismiss\"")
            .expect("dismiss 分支可定位");
        let before = &seg[..dismiss_at];
        let apply_at = before.find("if action == \"apply\"")
            .expect("apply 前置闸可定位");
        // apply 分支（前置闸→return）内允许有校验；apply 之外的共用段不得残留
        let shared = &before[..apply_at];
        assert!(!shared.contains("write_scope_check"),
            "apply 前的共用段不得残留 plan 归属校验（校验已下沉：apply 闸/闭包内）");
        let after = &seg[dismiss_at..];
        let closure_body = &after[..after.find("}).await").unwrap_or(after.len())];
        assert!(closure_body.contains("write_scope_check"),
            "归属校验须在 dismiss 的 spawn_blocking 闭包内（与 UPDATE 同段，TOCTOU 封窗）");
    }

    /// 修4 行为锚（绿=校验移位不破正当路径）：身份对授权空间（alpha）计划 dismiss
    /// 照常生效——闭包内校验只拦越权，不拦授权内操作
    #[tokio::test]
    async fn r4fix_plan_dismiss_authorized_space_still_works_for_identity() {
        let (_g, _dir) = fx("dismissok");
        let c = mem_db();
        c.execute_batch(
            "CREATE TABLE adjudication_plans(plan_id TEXT PRIMARY KEY, mem_a TEXT, mem_b TEXT,
               action TEXT, note TEXT, created_at TEXT, status TEXT, ver_a TEXT, ver_b TEXT,
               expires_at TEXT, applied_result TEXT);
             CREATE TABLE adjudication_audit(plan_id TEXT, event TEXT, detail TEXT, ts TEXT);").unwrap();
        c.execute("INSERT INTO memories(id,title,content,type,importance,created_at,space_id) \
             VALUES('m_a1','a1','正文','fact',0.5,'2026-10-20T00:00:00+00:00','alpha')", []).unwrap();
        c.execute(
            "INSERT INTO adjudication_plans(plan_id,mem_a,mem_b,action,note,created_at,status,ver_a,ver_b,expires_at,applied_result) \
             VALUES('p_alpha','m_a1','m_a1','keep_both_linked','授权内','2026-10-22T00:00:00+00:00','pending','','','2099-01-01T00:00:00+00:00','')",
            []).unwrap();
        let resp = review_act_api(id_headers(), axum::http::Uri::default(),
            Json(serde_json::json!({"kind": "plan", "id": "p_alpha", "action": "dismiss"}))).await;
        assert_eq!(resp.status(), axum::http::StatusCode::OK,
            "授权空间计划 dismiss 不受校验移位影响");
        let pst: String = c.query_row(
            "SELECT status FROM adjudication_plans WHERE plan_id='p_alpha'", [], |x| x.get(0)).unwrap();
        assert_eq!(pst, "dismissed", "授权内 dismiss 生效（终态）");
    }
}

// ═══ 面1/面2：萃取落授权空间 + artifacts 写拒 ═══
// 审计背景：①extract_memories 萃取
// 链（ensure_pending/INSERT/process_document→remember_event_persist）原一律落
// default——身份萃取被拖回公共区；②artifact_create/artifact_update 写 artifacts
// 表（无空间列，D3 方案 a 定性跨空间全局层）——artifacts_list 已拒而写面放行=
// 「身份能写不能读」不对称；③queue_add/ingest_corpus 属全局队列运维/内核机路径
// 摄取（root 运维域，锚在 lib.rs w_queue_ingest_scope_tests）。
// 夹具照 i3/i4 模式（ST_HOME_TEST_LOCK 串行 + 临时 ST_HOME + 身份 key
// ed1/editor/[alpha]）；萃取 core 级断言走 process_document_core 假向量接缝
// （add_document_core 同款），handler 级断言取「闸错误先于模型错误」形态
// （i4_upload 先例——钉定 ST_HOME 无 gguf）。
#[cfg(test)]
mod w_write_scope_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 钉 ST_HOME + kernel.db（pending+镜像 memories 窄表+outbox）+ memory.db
    /// （21 列真相源）+ 身份 key ed1/editor/[alpha]（crit23/i3 夹具同款）
    fn fx(tag: &str) -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_w_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        Connection::open(dir.join("kernel.db")).unwrap().execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;
             CREATE TABLE pending(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL, confidence REAL, source_ref TEXT, created_at TEXT,
               space_id TEXT NOT NULL DEFAULT 'default');
             CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL, labels TEXT, source_ref TEXT, status TEXT, vector BLOB,
               origin TEXT, space_id TEXT, rev INTEGER);
             CREATE TABLE outbox(event_id TEXT PRIMARY KEY, space_id TEXT, object_type TEXT,
               object_id TEXT, op TEXT, base_revision INTEGER, revision INTEGER,
               payload TEXT, created_at TEXT);").unwrap();
        Connection::open(dir.join("memory.db")).unwrap().execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL DEFAULT 0.5, labels TEXT DEFAULT '', source_ref TEXT DEFAULT '',
               created_at TEXT DEFAULT '', status TEXT DEFAULT 'active', supersedes TEXT DEFAULT '',
               owner TEXT DEFAULT 'shared', last_confirmed TEXT DEFAULT '',
               claim_status TEXT DEFAULT 'asserted', importance_cap REAL DEFAULT 1.0,
               relation TEXT DEFAULT '', is_latest INTEGER DEFAULT 1,
               valid_from TEXT DEFAULT '', valid_to TEXT DEFAULT '', cognitive_type TEXT DEFAULT '',
               follow_up_at TEXT DEFAULT '', event_date TEXT DEFAULT '', space_id TEXT DEFAULT 'default');
             CREATE TABLE artifacts(
               id TEXT NOT NULL, version INTEGER NOT NULL, title TEXT, kind TEXT,
               content_md TEXT, source_refs TEXT, created_at TEXT, updated_at TEXT,
               PRIMARY KEY(id, version));").unwrap();
        std::fs::write(dir.join("remote_access.json"),
            r#"{"enabled":true,"users":{"ed1":{"key":"k_w_ed","role":"editor","spaces":["alpha"],"enabled":true}}}"#
        ).unwrap();
        (lock, dir)
    }

    fn id_headers() -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", axum::http::HeaderValue::from_static("k_w_ed"));
        h
    }

    /// 假向量（write_document_core 测试同款形态）：确定性填充，无需模型
    fn fake_embed(texts: &[String]) -> Result<Vec<Vec<f32>>, String> {
        Ok(texts.iter().map(|t| {
            let mut v = vec![0.01f32; 8];
            v[0] = t.len() as f32;
            v
        }).collect())
    }

    /// 规则回退样例文本（无 LLM 环境 extract_candidates 走 rule_fallback）：
    /// 行 importance 0.7 / confidence 0.6（< 缺省 auto_accept 0.75 → pending 路径）
    const RULE_TEXT: &str = "评审结论：【高】索引分片变更期间必须先双写再切换防止查询抖动故障重演再次发生";

    // ── 面1：extract_memories 萃取落授权空间 ──

    /// 回归测试·handler（红=现状无闸直落模型错误）：身份 key 显式 space=beta 越权 →
    /// 闸错误先于模型错误（i4_upload 先例）
    #[tokio::test]
    async fn w1_extract_identity_denies_foreign_space_before_model() {
        let (_g, _dir) = fx("extdeny");
        let Json(r) = extract_memories_api(id_headers(), axum::http::Uri::default(),
            Json(serde_json::json!({"content": RULE_TEXT, "space": "beta"}))).await;
        assert_eq!(r["ok"], serde_json::json!(false), "越权 space 须拒: {r}");
        assert!(r["error"].as_str().unwrap_or_default().contains("不在该身份可访问范围"),
            "可读越权文案（api_space_gate 同款）先于模型检查: {r}");
    }

    /// 回归测试·dispatch 通道（红=现状 body.scope_spaces 注入被无视）：机器令牌形态
    /// 模拟 /mcp SCOPED 注入（space=alpha + scope_spaces=[alpha]）→ 落库空间=alpha
    /// （无模型环境断言取 core 级：pending 行 space_id）
    #[test]
    fn w1_extract_core_pending_lands_injected_space() {
        let (_g, _dir) = fx("extpend");
        let r = process_document_core(RULE_TEXT, "w1.md", "alpha", fake_embed);
        assert!(r.get("error").is_none(), "假向量路径不应报错: {r}");
        assert_eq!(r["pending"], serde_json::json!(1), "规则回退候选入 pending: {r}");
        let (space,): (String,) = Connection::open(_dir.join("kernel.db")).unwrap()
            .query_row("SELECT space_id FROM pending", [], |x| Ok((x.get(0)?,))).unwrap();
        assert_eq!(space, "alpha", "pending 行须落注入空间（红=现状落 default）");
    }

    /// 回归测试·auto 路径（红=现状 remember_event_persist 硬编码 default）：
    /// config 降 auto_accept=0.5（conf 0.6 过线）→ 转正记忆/镜像/outbox/真相源
    /// 四处 space_id=alpha
    #[test]
    fn w1_extract_core_auto_accept_lands_injected_space() {
        let (_g, dir) = fx("extauto");
        std::fs::write(dir.join("config.json"),
            r#"{"extraction":{"auto_accept":0.5}}"#).unwrap();
        let r = process_document_core(RULE_TEXT, "w1a.md", "alpha", fake_embed);
        assert!(r.get("error").is_none(), "{r}");
        assert_eq!(r["auto_accepted"], serde_json::json!(1), "降阈后候选转正: {r}");
        let kconn = Connection::open(dir.join("kernel.db")).unwrap();
        let (kspace, okspace): (String, String) = kconn.query_row(
            "SELECT (SELECT COALESCE(space_id,'') FROM memories LIMIT 1), \
                    (SELECT COALESCE(space_id,'') FROM outbox LIMIT 1)",
            [], |x| Ok((x.get(0)?, x.get(1)?))).unwrap();
        assert_eq!(kspace, "alpha", "检索镜像 memories 须落注入空间: {r}");
        assert_eq!(okspace, "alpha", "outbox 同步事件须落注入空间: {r}");
        let mspace: String = Connection::open(dir.join("memory.db")).unwrap()
            .query_row("SELECT COALESCE(space_id,'') FROM memories LIMIT 1", [], |x| x.get(0)).unwrap();
        assert_eq!(mspace, "alpha", "真相源 memories 须落注入空间: {r}");
    }

    /// root/本机零变化锚：兼容壳 process_document 恒 default（pending 行落 default）
    #[test]
    fn w1_extract_compat_shell_defaults_to_default_space() {
        let (_g, _dir) = fx("extroot");
        // 钉定环境无 gguf → 兼容壳真实嵌入器版返回装载失败（X2 形态锚，不落库）
        let r = process_document(RULE_TEXT, "w1r.md");
        assert!(r["error"].as_str().unwrap_or_default().contains("嵌入器装载失败"),
            "无模型环境兼容壳保持 X2 降级形态（零变化锚）: {r}");
        // core 直调 default → pending 落 default（root 缺省空间行为锚）
        let r2 = process_document_core(RULE_TEXT, "w1r2.md", "default", fake_embed);
        assert!(r2.get("error").is_none(), "{r2}");
        let (space,): (String,) = Connection::open(_dir.join("kernel.db")).unwrap()
            .query_row("SELECT space_id FROM pending", [], |x| Ok((x.get(0)?,))).unwrap();
        assert_eq!(space, "default", "root/本机缺省空间不变");
    }

    /// root/本机 handler 零变化锚：无身份头直连不经空间闸，首错=模型缺失
    #[tokio::test]
    async fn w1_extract_root_proceeds_to_model_check() {
        let (_g, _dir) = fx("extmodel");
        let Json(r) = extract_memories_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(), Json(serde_json::json!({"content": RULE_TEXT}))).await;
        assert_eq!(r["ok"], serde_json::json!(false), "{r}");
        assert_eq!(r["error"].as_str().unwrap_or_default(), crate::MODEL_NOT_INSTALLED,
            "root 缺省路径不经空间闸，首错=模型缺失（零变化锚）: {r}");
    }

    // ── 面2：artifact_create/artifact_update 身份定性拒（D3 方案 a 对称收口）──

    /// 回归测试（红=现状身份 ok:true 落库）：身份 key 建产物 → ok:false + 身份文案，
    /// artifacts 表零写入
    #[tokio::test]
    async fn w2_artifact_save_identity_denied() {
        let (_g, dir) = fx("artdeny");
        let Json(r) = artifact_save_api(id_headers(), axum::http::Uri::default(),
            Json(serde_json::json!({"title": "身份产物", "content_md": "x"}))).await;
        assert_eq!(r["ok"], serde_json::json!(false), "身份 key 建产物须拒: {r}");
        assert!(r["error"].as_str().unwrap_or_default().contains("身份"),
            "可读拒绝文案（artifacts 无空间列，D3 方案 a）: {r}");
        let n: i64 = Connection::open(dir.join("memory.db")).unwrap()
            .query_row("SELECT COUNT(*) FROM artifacts", [], |x| x.get(0)).unwrap();
        assert_eq!(n, 0, "拒收不得落库");
        // update 同端点同守卫：身份更新既有产物同样拒
        Connection::open(dir.join("memory.db")).unwrap().execute(
            "INSERT INTO artifacts(id,version,title,kind,content_md,source_refs,created_at,updated_at) \
             VALUES('art_x',1,'root 造','note','v1','','2026-10-24','2026-10-24')", []).unwrap();
        let Json(r2) = artifact_save_api(id_headers(), axum::http::Uri::default(),
            Json(serde_json::json!({"id": "art_x", "content_md": "v2"}))).await;
        assert_eq!(r2["ok"], serde_json::json!(false), "身份 key 更新产物须拒: {r2}");
        assert!(r2["error"].as_str().unwrap_or_default().contains("身份"), "{r2}");
    }

    /// root/本机零变化锚：无身份头建产物照常（r2 既有回归另锚，此处只锚守卫不拦 root）
    #[tokio::test]
    async fn w2_artifact_save_root_unchanged() {
        let (_g, _dir) = fx("artroot");
        let Json(r) = artifact_save_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!({"title": "root 产物", "content_md": "x"}))).await;
        assert_eq!(r["ok"], serde_json::json!(true), "root 建产物零变化: {r}");
    }

    // ── ：owner 作者溯源 + artifact_append 纵深 ──

    /// 回归测试（红=真相源恒落 DDL 缺省 'shared'）：萃取 auto-accept 转正记忆
    /// owner='agent'——萃取来源者不可知（队列行无来源者字段），与
    /// agent-run 链显式 'agent' 同语义；作者归因由显式 remember 的 author 参数表达。
    #[test]
    fn o_extract_auto_accept_owner_agent() {
        let (_g, dir) = fx("oownera");
        std::fs::write(dir.join("config.json"),
            r#"{"extraction":{"auto_accept":0.5}}"#).unwrap();
        let r = process_document_core(RULE_TEXT, "o_owner.md", "alpha", fake_embed);
        assert!(r.get("error").is_none(), "{r}");
        assert_eq!(r["auto_accepted"], serde_json::json!(1), "降阈后候选转正: {r}");
        let owner: String = Connection::open(dir.join("memory.db")).unwrap()
            .query_row("SELECT owner FROM memories LIMIT 1", [], |x| x.get(0)).unwrap();
        assert_eq!(owner, "agent", "萃取 auto 转正 owner='agent'（红=现状 'shared'）");
    }

    /// 静态检查：pending_resolve 转正必须以 owner='agent' 走带空间写入链（同上裁定；
    /// 行为级由 o_extract_auto_accept_owner_agent 覆盖同语义——同走
    /// remember_event_persist 单源，此处锚 pending_resolve 接线不回退）
    #[test]
    fn o_pending_resolve_promotes_with_agent_owner_anchored() {
        let src = include_str!("api_mem.rs");
        let seg = src.split("pub(crate) async fn pending_resolve_api").nth(1)
            .expect("pending_resolve_api 定义可定位");
        let body = &seg[..seg.find("\npub(crate) async fn").unwrap_or(seg.len())];
        assert!(body.contains("&pspace, \"agent\")"),
            "pending 转正调用须以 owner='agent' 收尾（萃取来源者不可知裁定）: 见函数体");
    }

    /// 回归测试·任务2纵深（红=现状身份 ok:true 落库）：artifact_append 与 artifact_save
    /// 对称拒——artifacts 无空间列（D3 方案 a 定性跨空间全局层）；/api/artifact_append
    /// 不在 identity_api_allowed POST 白名单，本守卫为纵深防御（append 自动生产者链
    /// 同受保护）。
    #[tokio::test]
    async fn o_artifact_append_identity_denied() {
        let (_g, dir) = fx("oappdeny");
        let Json(r) = artifact_append_api(id_headers(), axum::http::Uri::default(),
            Json(serde_json::json!({"title": "身份产物", "content_md": "x"}))).await;
        assert_eq!(r["ok"], serde_json::json!(false), "身份 key 追加产物须拒: {r}");
        assert!(r["error"].as_str().unwrap_or_default().contains("身份"),
            "可读拒绝文案（与 artifact_save 同款定性）: {r}");
        let n: i64 = Connection::open(dir.join("memory.db")).unwrap()
            .query_row("SELECT COUNT(*) FROM artifacts", [], |x| x.get(0)).unwrap();
        assert_eq!(n, 0, "拒收不得落库");
    }

    /// root/本机零变化锚：无身份头追加照常走版本链（id+title 同版追加+跨版推进，
    /// 行为不变；artifact_append 核心要求 id/title 非空——M4-T11 口径）
    #[tokio::test]
    async fn o_artifact_append_root_unchanged() {
        let (_g, _dir) = fx("oapproot");
        let Json(r) = artifact_append_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!({"id": "art_o_root", "title": "root 产物", "content_md": "v1"}))).await;
        assert_eq!(r["ok"], serde_json::json!(true), "root 首版零变化: {r}");
        assert_eq!(r["version"], serde_json::json!(1), "{r}");
        let Json(r2) = artifact_append_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!({"id": "art_o_root", "title": "root 产物", "content_md": "v2"}))).await;
        assert_eq!(r2["ok"], serde_json::json!(true), "root 追加版本零变化: {r2}");
        assert_eq!(r2["version"], serde_json::json!(2), "版本链推进: {r2}");
    }
}

// ═══ WeKnora P1 吸收：萃取抑制指纹表（extraction_fingerprints）═══
// tombstone 只存 topic+指纹绝不存
// 原文，「表存在即为止重」。挂点：pending_resolve 拒绝（rejected）/转正（transferred）
// /萃取 auto-accept（transferred）写指纹；extract 候选前置过滤 sha1 命中即丢弃
// （过滤位于 extract_candidates 主 LLM 调用之后，主调用不省——省被抑候选的分类/
// 入库与 pending 人工负担，M1 如实口径）。指纹按 (space_id, content_sha1) 分域
// （：A 空间拒绝不影响 B 空间同文提取）；topic 在短文/原文切片场景置空。
// 夹具照 w_write_scope_tests 惯例（ST_HOME_TEST_LOCK 串行 + 临时 ST_HOME + 假向量
// 接缝 + RULE_TEXT 规则回退免真 LLM）；转正挂点（pending_resolve accept）无模型
// 环境不可行为级触发，静态检查补位（o_pending_resolve_promotes_with_agent_owner_anchored 先例）。
#[cfg(test)]
mod fp_suppress_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 钉 ST_HOME + kernel.db（pending+镜像 memories+outbox）+ memory.db（21 列
    /// 真相源；extraction_fingerprints 由被测链自建——顺带验证缺表自动补）
    fn fx(tag: &str) -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_fp_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        Connection::open(dir.join("kernel.db")).unwrap().execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;
             CREATE TABLE pending(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL, confidence REAL, source_ref TEXT, created_at TEXT,
               space_id TEXT NOT NULL DEFAULT 'default');
             CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL, labels TEXT, source_ref TEXT, status TEXT, vector BLOB,
               origin TEXT, space_id TEXT, rev INTEGER);
             CREATE TABLE outbox(event_id TEXT PRIMARY KEY, space_id TEXT, object_type TEXT,
               object_id TEXT, op TEXT, base_revision INTEGER, revision INTEGER,
               payload TEXT, created_at TEXT);").unwrap();
        Connection::open(dir.join("memory.db")).unwrap().execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL DEFAULT 0.5, labels TEXT DEFAULT '', source_ref TEXT DEFAULT '',
               created_at TEXT DEFAULT '', status TEXT DEFAULT 'active', supersedes TEXT DEFAULT '',
               owner TEXT DEFAULT 'shared', last_confirmed TEXT DEFAULT '',
               claim_status TEXT DEFAULT 'asserted', importance_cap REAL DEFAULT 1.0,
               relation TEXT DEFAULT '', is_latest INTEGER DEFAULT 1,
               valid_from TEXT DEFAULT '', valid_to TEXT DEFAULT '', cognitive_type TEXT DEFAULT '',
               follow_up_at TEXT DEFAULT '', event_date TEXT DEFAULT '', space_id DEFAULT 'default');").unwrap();
        (lock, dir)
    }

    /// 假向量（w_write_scope_tests 同款）：确定性填充，无需模型
    fn fake_embed(texts: &[String]) -> Result<Vec<Vec<f32>>, String> {
        Ok(texts.iter().map(|t| {
            let mut v = vec![0.01f32; 8];
            v[0] = t.len() as f32;
            v
        }).collect())
    }

    /// 规则回退样例（无 LLM 环境 extract_candidates 走 rule_fallback）：conf 0.6 <
    /// 缺省 auto_accept 0.75 → pending 路径。rule_fallback content约
    /// 36 字符——fp5b 短文场景夹具（≤60）。
    const RULE_TEXT: &str = "评审结论：【高】索引分片变更期间必须先双写再切换防止查询抖动故障重演再次发生";
    /// 长文场景夹具：rule_fallback content>60 字符——fp5 靶文
    const RULE_TEXT_LONG: &str = "评审结论：【高】索引分片变更期间必须先双写再切换防止查询抖动故障重演再次发生且校验与切换必须在三十分钟内完成否则触发自动回滚与值班告警通知通道";
    /// 相似非同文：同前缀一字之差（精确匹配语义下不得误伤）
    const RULE_TEXT_MUT: &str = "评审结论：【高】索引分片变更期间必须先双写再切换防止查询抖动故障重演再次发甦";

    async fn pj_resolve(id: &str, accept: bool) -> serde_json::Value {
        let resp = pending_resolve_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(serde_json::json!({"id": id, "accept": accept}))).await;
        let (parts, body) = resp.into_parts();
        let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(parts.status, axum::http::StatusCode::OK, "root 拒绝路径 200: {v}");
        v
    }

    fn fp_rows(dir: &std::path::Path) -> Vec<(String, String, String, String, String)> {
        Connection::open(dir.join("memory.db")).unwrap()
            .prepare("SELECT COALESCE(space_id,'default'),content_sha1,action,COALESCE(topic,''),COALESCE(created_at,'') \
                      FROM extraction_fingerprints").unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).unwrap()
            .flatten().collect()
    }

    fn pending_ids(dir: &std::path::Path) -> Vec<String> {
        Connection::open(dir.join("kernel.db")).unwrap()
            .prepare("SELECT id FROM pending").unwrap()
            .query_map([], |r| r.get(0)).unwrap().flatten().collect()
    }

    /// TTL 配置读法：无 config 缺省 90；显式值透传；负值并入 0（永不过期侧）
    #[test]
    fn fp0_ttl_config_default_and_override() {
        let (_g, _dir) = fx("ttlcfg");
        assert_eq!(crate::agent::extraction_fp_ttl_days(), 90, "缺省 90 天");
        std::fs::write(_dir.join("config.json"),
            r#"{"extraction":{"fp_ttl_days":30}}"#).unwrap();
        assert_eq!(crate::agent::extraction_fp_ttl_days(), 30, "显式值透传");
        std::fs::write(_dir.join("config.json"),
            r#"{"extraction":{"fp_ttl_days":-5}}"#).unwrap();
        assert_eq!(crate::agent::extraction_fp_ttl_days(), 0, "负值并入 0=永不过期");
        std::fs::write(_dir.join("config.json"),
            r#"{"extraction":{"fp_ttl_days":0}}"#).unwrap();
        assert_eq!(crate::agent::extraction_fp_ttl_days(), 0, "0=永不过期原样");
    }

    /// 拒绝后同内容不再出候选：第一次萃取入 pending → 拒绝 → 再萃取 suppressed=1、
    /// pending 零新增；响应形状零变化（rejected 照旧）
    #[tokio::test]
    async fn fp1_reject_then_same_content_not_reproposed() {
        let (_g, dir) = fx("rej");
        let r1 = process_document_core(RULE_TEXT, "fp1.md", "default", fake_embed);
        assert_eq!(r1["pending"], serde_json::json!(1), "首跑入队: {r1}");
        assert_eq!(r1["suppressed"], serde_json::json!(0), "无指纹基线: {r1}");
        let pid = pending_ids(&dir)[0].clone();
        let v = pj_resolve(&pid, false).await;
        assert_eq!(v["action"], serde_json::json!("rejected"), "响应形状零变化: {v}");
        let r2 = process_document_core(RULE_TEXT, "fp1b.md", "default", fake_embed);
        assert_eq!(r2["suppressed"], serde_json::json!(1), "同文候选被抑制: {r2}");
        assert_eq!(r2["candidates"], serde_json::json!(0), "候选计数如实扣减: {r2}");
        assert_eq!(r2["pending"], serde_json::json!(0), "不再入队: {r2}");
        assert!(pending_ids(&dir).is_empty(), "pending 队列零残留");
        let rows = fp_rows(&dir);
        assert_eq!(rows.len(), 1, "指纹表恰一行");
        assert_eq!(rows[0].0, "default", "指纹落 pending 行自身空间");
        assert_eq!(rows[0].2, "rejected", "action=rejected");
    }

    /// 转正（auto-accept 变体）后同内容不再出候选：降阈转正 → 再萃取 suppressed=1
    /// 「省钱大头」行为锚（pending_resolve accept 无模型环境不可行为级触发，
    /// 接线由 fp7 静态检查补位）
    #[test]
    fn fp2_transferred_auto_accept_not_reproposed() {
        let (_g, _dir) = fx("acc");
        std::fs::write(_dir.join("config.json"),
            r#"{"extraction":{"auto_accept":0.5}}"#).unwrap();
        let r1 = process_document_core(RULE_TEXT, "fp2.md", "default", fake_embed);
        assert_eq!(r1["auto_accepted"], serde_json::json!(1), "降阈转正: {r1}");
        let rows = fp_rows(&_dir);
        assert_eq!(rows.len(), 1, "转正即写指纹");
        assert_eq!(rows[0].2, "transferred", "action=transferred");
        assert_eq!(rows[0].0, "default", "指纹落萃取空间");
        let r2 = process_document_core(RULE_TEXT, "fp2b.md", "default", fake_embed);
        assert_eq!(r2["suppressed"], serde_json::json!(1), "转正后同文不再提候选: {r2}");
        assert_eq!(r2["auto_accepted"], serde_json::json!(0), "{r2}");
        assert_eq!(r2["pending"], serde_json::json!(0), "{r2}");
    }

    /// 相似非同文不受影响（精确匹配语义）：一字之差照常入队
    #[tokio::test]
    async fn fp3_similar_not_identical_passes() {
        let (_g, dir) = fx("sim");
        let r1 = process_document_core(RULE_TEXT, "fp3.md", "default", fake_embed);
        assert_eq!(r1["pending"], serde_json::json!(1), "{r1}");
        let pid = pending_ids(&dir)[0].clone();
        pj_resolve(&pid, false).await;
        let r2 = process_document_core(RULE_TEXT_MUT, "fp3b.md", "default", fake_embed);
        assert_eq!(r2["suppressed"], serde_json::json!(0), "一字之差不得误伤: {r2}");
        assert_eq!(r2["pending"], serde_json::json!(1), "相似新文照常入队: {r2}");
        assert_eq!(fp_rows(&dir).len(), 1, "指纹表不新增（精确语义）");
    }

    /// TTL 过期恢复萃取且过期行被清扫；0=永不过期（回填远古时间仍抑制、不清扫）
    #[tokio::test]
    async fn fp4_ttl_expiry_restores_and_purges() {
        let (_g, dir) = fx("ttl");
        std::fs::write(dir.join("config.json"),
            r#"{"extraction":{"fp_ttl_days":1}}"#).unwrap();
        let r1 = process_document_core(RULE_TEXT, "fp4.md", "default", fake_embed);
        assert_eq!(r1["pending"], serde_json::json!(1), "{r1}");
        let pid = pending_ids(&dir)[0].clone();
        pj_resolve(&pid, false).await;
        assert_eq!(fp_rows(&dir).len(), 1, "拒绝指纹在册");
        // 回填 2 天前（> TTL 1 天）→ 过期
        let old = (chrono::Utc::now() - chrono::Duration::days(2))
            .format("%Y-%m-%dT%H:%M:%S+00:00").to_string();
        Connection::open(dir.join("memory.db")).unwrap().execute(
            "UPDATE extraction_fingerprints SET created_at=?", [&old]).unwrap();
        let r2 = process_document_core(RULE_TEXT, "fp4b.md", "default", fake_embed);
        assert_eq!(r2["suppressed"], serde_json::json!(0), "过期指纹不再抑制: {r2}");
        assert_eq!(r2["pending"], serde_json::json!(1), "恢复萃取入队: {r2}");
        assert!(fp_rows(&dir).iter().all(|r| r.4 != old),
            "过期行已被清扫（防表膨胀）");
        // 0=永不过期：重拒 + 回填 10 年前 → 仍抑制、行保留
        std::fs::write(dir.join("config.json"),
            r#"{"extraction":{"fp_ttl_days":0}}"#).unwrap();
        let pid2 = pending_ids(&dir)[0].clone();
        pj_resolve(&pid2, false).await;
        let ancient = (chrono::Utc::now() - chrono::Duration::days(3650))
            .format("%Y-%m-%dT%H:%M:%S+00:00").to_string();
        Connection::open(dir.join("memory.db")).unwrap().execute(
            "UPDATE extraction_fingerprints SET created_at=?", [&ancient]).unwrap();
        let r3 = process_document_core(RULE_TEXT, "fp4c.md", "default", fake_embed);
        assert_eq!(r3["suppressed"], serde_json::json!(1), "ttl=0 永不过期: {r3}");
        assert_eq!(fp_rows(&dir).len(), 1, "ttl=0 不清扫");
    }

    /// 防泄漏红线（M2 长文场景）：真实长文（rule_fallback content >60 字符）入库后
    /// schema 无 content 列、任一单元格不含候选全文、topic ≤60 字符、指纹=内容
    /// sha1（trim 归一口径）而非原文
    #[tokio::test]
    async fn fp5_table_stores_no_raw_content() {
        let (_g, dir) = fx("red");
        let r1 = process_document_core(RULE_TEXT_LONG, "fp5.md", "default", fake_embed);
        assert_eq!(r1["pending"], serde_json::json!(1), "{r1}");
        let pid = pending_ids(&dir)[0].clone();
        let pcontent: String = Connection::open(dir.join("kernel.db"))
            .unwrap().query_row("SELECT content FROM pending WHERE id=?", [&pid],
                |r| r.get(0)).unwrap();
        assert!(pcontent.chars().count() > 60, "夹具前提：长文 content >60 字符");
        pj_resolve(&pid, false).await;
        let cols: Vec<String> = Connection::open(dir.join("memory.db")).unwrap()
            .prepare("PRAGMA table_info(extraction_fingerprints)").unwrap()
            .query_map([], |r| r.get::<_, String>(1)).unwrap().flatten().collect();
        assert_eq!(cols, vec!["space_id", "content_sha1", "action", "topic", "created_at"],
            "表结构只含指纹五列（无任何原文列）: {cols:?}");
        let rows = fp_rows(&dir);
        assert_eq!(rows.len(), 1, "恰一行");
        for (_space, fp, action, topic, created) in &rows {
            for cell in [fp.as_str(), action.as_str(), topic.as_str(), created.as_str()] {
                assert!(!cell.contains(pcontent.as_str()),
                    "红线：任何单元格不得含原文（cell 长度 {}）", cell.chars().count());
            }
            assert_eq!(action, "rejected");
            assert!(topic.chars().count() <= 60, "topic 封顶 60 字符");
            assert_eq!(fp.len(), 40, "sha1 十六进制 40 位");
            assert!(fp.chars().all(|c| c.is_ascii_hexdigit()), "hex 指纹");
        }
        assert_eq!(rows[0].1, crate::agent::extraction_fp_sha1(&pcontent),
            "指纹=候选内容全文 sha1（trim 归一）");
        assert_ne!(rows[0].3, pcontent, "topic 非原文");
    }

    /// M2 短文场景：content ≤60 字符的候选（topic 60 上限装得下全文——实测 36 字符
    /// 正文可整体塞进 topic 列）拒绝后 topic 必为空串、表内任何列不含原文
    #[tokio::test]
    async fn fp5b_short_content_topic_blank_and_no_raw() {
        let (_g, dir) = fx("redshort");
        let r1 = process_document_core(RULE_TEXT, "fp5b.md", "default", fake_embed);
        assert_eq!(r1["pending"], serde_json::json!(1), "{r1}");
        let pid = pending_ids(&dir)[0].clone();
        let pcontent: String = Connection::open(dir.join("kernel.db"))
            .unwrap().query_row("SELECT content FROM pending WHERE id=?", [&pid],
                |r| r.get(0)).unwrap();
        assert!(pcontent.chars().count() <= 60, "夹具前提：短文 content ≤60 字符");
        pj_resolve(&pid, false).await;
        let rows = fp_rows(&dir);
        assert_eq!(rows.len(), 1, "恰一行");
        assert_eq!(rows[0].3, "", "短文候选 topic 必为空串（≤60 判据）");
        for (_space, fp, action, topic, created) in &rows {
            for cell in [fp.as_str(), action.as_str(), topic.as_str(), created.as_str()] {
                assert!(!cell.contains(pcontent.as_str()),
                    "红线：任何列不得含原文（含空 topic 兜底）");
            }
        }
    }

    /// M2 topic 置空判据直测（不经管线，确定性）：≤60 全文可容纳→置空；topic 为
    /// content 子串（rule_fallback 标题=原文切片）→置空；非子串短标题→保留且 ≤60
    #[test]
    fn fp5c_topic_blanking_rule() {
        let (_g, _dir) = fx("topicrule");
        let long_body = "长文候选正文".to_string()
            + &"并发限流与双写校验流程详述".repeat(6);   // >60 字符
        assert!(long_body.chars().count() > 60);
        let distinct_title = "并发限流规则";             // 非原文子串的短标题
        // 判据1：content ≤60 → topic 置空（即使标题与正文无关）
        crate::agent::extraction_fp_write("短文候选正文一二三四五六七八九十", "rejected", distinct_title, "default");
        // 判据2：content >60 且标题=原文切片 → topic 置空
        let slice_title: String = long_body.chars().skip(3).take(20).collect();
        crate::agent::extraction_fp_write(&long_body, "rejected", &slice_title, "default");
        // 判据3：content >60 且标题非子串 → topic 保留（≤60 封顶）
        crate::agent::extraction_fp_write(&long_body, "transferred", distinct_title, "sp_c");
        let rows = fp_rows(&_dir);
        assert_eq!(rows.len(), 3, "三指纹各行独立: {:?}", rows);
        let short_fp = crate::agent::extraction_fp_sha1("短文候选正文一二三四五六七八九十");
        let long_fp = crate::agent::extraction_fp_sha1(&long_body);
        assert_eq!(rows.iter().find(|r| r.1 == short_fp).unwrap().3, "",
            "判据1（≤60 全文可容纳）：topic 置空");
        assert_eq!(rows.iter().find(|r| r.1 == long_fp && r.0 == "default").unwrap().3, "",
            "判据2（topic=原文切片，content 子串）：topic 置空");
        let kept = rows.iter().find(|r| r.1 == long_fp && r.0 == "sp_c").unwrap();
        assert_eq!(kept.3, distinct_title, "判据3（非子串短标题）：topic 保留");
        assert!(kept.3.chars().count() <= 60, "保留 topic 仍 ≤60");
    }

    /// M3 双空间独立止重：alpha 空间拒绝后 alpha 同文抑制；beta 空间同文照常提取
    /// （复合主键 (space_id, content_sha1)，WeKnora (scope, fingerprint) 同构）
    #[tokio::test]
    async fn fp8_dual_space_independent_suppression() {
        let (_g, dir) = fx("dual");
        let r1 = process_document_core(RULE_TEXT, "fp8.md", "alpha", fake_embed);
        assert_eq!(r1["pending"], serde_json::json!(1), "{r1}");
        let pid = pending_ids(&dir)[0].clone();
        pj_resolve(&pid, false).await;                    // 拒绝（root 直连，行落 alpha）
        let rows = fp_rows(&dir);
        assert_eq!((rows.len(), rows[0].0.as_str()), (1, "alpha"),
            "指纹落 alpha 空间: {rows:?}");
        let r2 = process_document_core(RULE_TEXT, "fp8b.md", "alpha", fake_embed);
        assert_eq!(r2["suppressed"], serde_json::json!(1), "alpha 同文抑制: {r2}");
        let r3 = process_document_core(RULE_TEXT, "fp8c.md", "beta", fake_embed);
        assert_eq!(r3["suppressed"], serde_json::json!(0), "beta 同文不受 alpha 拒绝影响: {r3}");
        assert_eq!(r3["pending"], serde_json::json!(1), "beta 照常提取入队: {r3}");
        let (bspace,): (String,) = Connection::open(dir.join("kernel.db")).unwrap()
            .query_row("SELECT space_id FROM pending", [], |x| Ok((x.get(0)?,))).unwrap();
        assert_eq!(bspace, "beta", "beta pending 行落 beta 空间");
    }

    /// 观测：suppressed 计数进响应 + kernel.log 带抑制行（debug/extraction）
    #[tokio::test]
    async fn fp6_suppressed_count_and_log_line() {
        let (_g, dir) = fx("obs");
        let r1 = process_document_core(RULE_TEXT, "fp6.md", "default", fake_embed);
        assert_eq!(r1["suppressed"], serde_json::json!(0), "{r1}");
        let pid = pending_ids(&dir)[0].clone();
        pj_resolve(&pid, false).await;
        let r2 = process_document_core(RULE_TEXT, "fp6b.md", "default", fake_embed);
        assert_eq!(r2["suppressed"], serde_json::json!(1), "计数正确: {r2}");
        crate::log::log_flush_wait(2000);
        let log = std::fs::read_to_string(dir.join("logs/kernel.log")).unwrap_or_default();
        assert!(log.contains("抑制 1 条（指纹命中）"),
            "kernel.log 须带抑制观测行（debug/extraction）: {log}");
    }

    /// 静态检查：pending_resolve 两挂点接线不回退（accept 路径无模型环境不可行为级
    /// 触发——先例 o_pending_resolve_promotes_with_agent_owner_anchored）
    #[test]
    fn fp7_resolve_wiring_anchored() {
        let src = include_str!("api_mem.rs");
        let seg = src.split("pub(crate) async fn pending_resolve_api").nth(1)
            .expect("pending_resolve_api 定义可定位");
        let body = &seg[..seg.find("\npub(crate) async fn").unwrap_or(seg.len())];
        assert!(body.contains("extraction_fp_write(&content, \"rejected\", &title, &pspace)"),
            "拒绝路径须写 rejected 指纹（落行空间）");
        assert!(body.contains("extraction_fp_write(&content, \"transferred\", &title, &pspace)"),
            "转正成功路径须写 transferred 指纹（落行空间）");
    }
}


// ═══ F2 快修票═══
// 根因（统筹观测表明）：①写侧 canon.rs canon_flag_push 低置信 INSERT flags 时
// expires_at 落 NULL（N2 真跑 125 条）；②读侧 review_feed_api 的 flags 查询
// query_map 闭包 get:<String>(5) 对 NULL expires_at Err → flatten 丢行；叠加
// canon 125 条 created_at 最新占满 LIMIT 50 → 50 条 canon 被解码丢弃 + 331 条旧
// flag 被 LIMIT 截断 → feed flags 段清零（用户看到「没有需要处理的」），首页统计
// 另路 COUNT 456 → 两数脱节。修复：读侧六列全 COALESCE 空串（resolve NULL 陷阱
// 家族同款防御，防未来任何列 NULL 再吞行）+ 写侧 INSERT 落空串（canon.rs 侧
// n2_low_conf_flag_expires_at_empty_string_not_null 锚）+ 存量生产回填（交付执行）。
// 夹具照 i3/w 模式（ST_HOME_TEST_LOCK 串行 + 临时 ST_HOME；feed 为 root 面，无身份头）。
#[cfg(test)]
mod f2_review_feed_null_flags_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 钉 ST_HOME + memory.db（flags 最小超集，entity_canon 类无需 memories 证据表）
    /// + kernel.db（pending 由 list_pending→ensure_pending 自建；adjudication_plans
    /// 缺表 review_plan_items 自降级空）
    fn fx(tag: &str) -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_f2_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        Connection::open(dir.join("kernel.db")).unwrap()
            .execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;").unwrap();
        Connection::open(dir.join("memory.db")).unwrap().execute_batch(
            "CREATE TABLE flags(id TEXT PRIMARY KEY, kind TEXT, mem_ids TEXT, reason TEXT,
               status TEXT DEFAULT 'open', created_at TEXT, expires_at TEXT DEFAULT '',
               deferred_until TEXT DEFAULT '');").unwrap();
        (lock, dir)
    }

    /// 造 open flag（entity_canon 类，mem_ids 空数组零证据查询）；expires=None 造 NULL
    fn ins_flag(conn: &Connection, id: &str, created: &str, expires: Option<&str>) {
        conn.execute(
            "INSERT INTO flags(id,kind,mem_ids,reason,status,created_at,expires_at) \
             VALUES(?,'entity_canon','[]','实体归一待人工审（置信 0.70）：测试组','open',?,?)",
            rusqlite::params![id, created, expires]).unwrap();
    }

    /// feed flags 段收集（kind=flag 条目的 id 列表；health/pending/plan 不计入）
    async fn feed_flag_ids() -> Vec<String> {
        let Json(r) = review_feed_api().await;
        r["items"].as_array().cloned().unwrap_or_default().into_iter()
            .filter(|it| it["kind"] == "flag")
            .filter_map(|it| it["id"].as_str().map(|s| s.to_string()))
            .collect()
    }

    /// 回归测试·吞行最小复现（红=缺条目）：expires_at=NULL 的 open flag 被
    /// get:<String>(5) Err → flatten 丢行——用户症状最小形态；绿=NULL 行与
    /// 空串行并列可见（旧条目可见性在此断言）
    #[tokio::test]
    async fn f2_null_expires_flag_not_swallowed() {
        let (_g, _dir) = fx("nullflag");
        let c = mem_db();
        // canon 形态：新 flag expires_at=NULL（N2 真跑写入形态），旧 flag 空串（正常形态）
        ins_flag(&c, "f_canon_new", "2026-10-25T10:00:00+00:00", None);
        ins_flag(&c, "f_old_ok", "2026-10-20T00:00:00+00:00", Some(""));
        let ids = feed_flag_ids().await;
        assert!(ids.contains(&"f_canon_new".to_string()),
            "NULL expires_at 的 open flag 不得被解码丢行: {ids:?}");
        assert!(ids.contains(&"f_old_ok".to_string()), "既有空串行不受影响: {ids:?}");
        assert_eq!(ids.len(), 2, "两条均可见（红=缺 f_canon_new 条目）: {ids:?}");
    }

    /// 回归测试·331 场景（LIMIT 竞争）：50 条 NULL 最新 flag 占满 LIMIT 50 窗口 +
    /// 1 条旧空串 flag——红=窗口 50 条全被解码丢弃 → feed flags 段清零（用户所见
    /// 「没有需要处理的」，与首页统计另路 COUNT 脱节）；绿=窗口内 50 条全部解码
    /// 可见不再吞。旧条目列位 51 超出既有 LIMIT 50——分页截断口径非吞行（行为
    /// 不改），其可见性由 f2_null_expires_flag_not_swallowed 无竞争场景覆盖。
    #[tokio::test]
    async fn f2_limit_competition_null_flags_not_dropped() {
        let (_g, _dir) = fx("limit50");
        let c = mem_db();
        for i in 0..50 {
            ins_flag(&c, &format!("f_null_{i:02}"),
                &format!("2026-10-25T10:{i:02}:00+00:00"), None);
        }
        ins_flag(&c, "f_old_beyond", "2026-10-01T00:00:00+00:00", Some(""));
        let ids = feed_flag_ids().await;
        assert_eq!(ids.len(), 50,
            "LIMIT 窗口内 50 条 NULL 行全部解码可见（红=清零 0 条）: 实得 {} 条", ids.len());
        for i in 0..50 {
            assert!(ids.contains(&format!("f_null_{i:02}")), "f_null_{i:02} 须可见: {ids:?}");
        }
    }
}

// ═══ F3 快修票═══
// 根因（统筹观测表明+默认部署形态核）：canon flags 的 mem_ids 是实体名数组（canon.rs
// canon_flag_push 写入形态，如 ["/reset","/reset命令","/reset指令"]），此前
// review_feed_api 落默认分支零证据 + 卡片 uri 硬拼 mem://memory/<实体名> →
// UI 点开按记忆 id 查记忆表 404。修复：entity_canon 证据改实体名直出
// （id=title=名，不查 memories——实体名查记忆表无意义）+ evidence 项带
// kind="entity"（其余 flag 类保持现状不带=memory 语义）+ 卡片 uri 置空
// （stale 同款，逐名跳转由证据链接承担）。
// 夹具照 f2 模式（ST_HOME_TEST_LOCK 串行 + 临时 ST_HOME；feed 为 root 面）。
#[cfg(test)]
mod f3_canon_evidence_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 钉 ST_HOME + memory.db（flags + memories 最小超集——memories 供 contradiction
    /// 零回归锚的证据查询）+ kernel.db（pending 由 list_pending→ensure_pending 自建；
    /// adjudication_plans 缺表 review_plan_items 自降级空）
    fn fx(tag: &str) -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_f3_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        Connection::open(dir.join("kernel.db")).unwrap()
            .execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;").unwrap();
        Connection::open(dir.join("memory.db")).unwrap().execute_batch(
            "CREATE TABLE flags(id TEXT PRIMARY KEY, kind TEXT, mem_ids TEXT, reason TEXT,
               status TEXT DEFAULT 'open', created_at TEXT, expires_at TEXT DEFAULT '',
               deferred_until TEXT DEFAULT '');
             CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT,
               created_at TEXT, space_id TEXT DEFAULT 'default');").unwrap();
        (lock, dir)
    }

    /// 造 open flag（kind/mem_ids 可指定；expires 空串=canon_flag_push 修复后写入形态）
    fn ins_flag(conn: &Connection, id: &str, kind: &str, mem_ids_json: &str, created: &str) {
        conn.execute(
            "INSERT INTO flags(id,kind,mem_ids,reason,status,created_at,expires_at) \
             VALUES(?,?,?,?,'open',?, '')",
            rusqlite::params![id, kind, mem_ids_json, "实体归一待人工审（置信 0.70）：测试组", created])
            .unwrap();
    }

    /// 造记忆行（contradiction 零回归锚的证据源）
    fn ins_mem(conn: &Connection, id: &str, title: &str) {
        conn.execute(
            "INSERT INTO memories(id,title,content,created_at) VALUES(?,?,'正文','2026-10-25T00:00:00+00:00')",
            rusqlite::params![id, title]).unwrap();
    }

    /// feed flags 段按 id 取条目（kind=flag）
    async fn feed_flag_item(id: &str) -> Option<serde_json::Value> {
        let Json(r) = review_feed_api().await;
        r["items"].as_array().cloned().unwrap_or_default().into_iter()
            .find(|it| it["kind"] == "flag" && it["id"] == id)
    }

    /// 证据形态测试（斜杠实体族 + 普通命名族）：
    /// entity_canon 证据须逐实体名直出——kind=entity、title=id=名、条数=名单长度。
    #[tokio::test]
    async fn f3_canon_evidence_entity_kind_and_name_title() {
        let (_g, _dir) = fx("evidence");
        let c = mem_db();
        // 生产真实形态：斜杠实体名族（/reset 三名）
        ins_flag(&c, "f_slash", "entity_canon", r#"["/reset","/reset命令","/reset指令"]"#,
            "2026-10-25T10:00:00+00:00");
        // 生产真实形态：普通名族（4 名）
        ins_flag(&c, "f_normal", "entity_canon",
            r#"["15-pointclarificationchecklist","15_Point_Checklist","15pointclarificationlist","15点澄清清单"]"#,
            "2026-10-25T10:01:00+00:00");
        for (fid, names) in [
            ("f_slash", vec!["/reset", "/reset命令", "/reset指令"]),
            ("f_normal", vec!["15-pointclarificationchecklist", "15_Point_Checklist",
                "15pointclarificationlist", "15点澄清清单"]),
        ] {
            let it = feed_flag_item(fid).await
                .unwrap_or_else(|| panic!("{fid} 须出现在 feed flags 段"));
            let ev = it["evidence"].as_array().cloned().unwrap_or_default();
            assert_eq!(ev.len(), names.len(),
                "{fid} 证据条数=实体名数（红=现状默认分支零证据）: {ev:?}");
            for (i, name) in names.iter().enumerate() {
                assert_eq!(ev[i]["kind"], "entity", "{fid} 证据[{i}] 带 kind=entity: {ev:?}");
                assert_eq!(ev[i]["id"], *name, "{fid} 证据[{i}] id=实体名: {ev:?}");
                assert_eq!(ev[i]["title"], *name,
                    "{fid} 证据[{i}] title=实体名直出（红=查 memories 拿空 title）: {ev:?}");
            }
        }
    }

    /// 回归测试·卡片 uri（红=现状 mem://memory//reset 点开查记忆表 404）+ 零回归锚：
    /// entity_canon 卡片 uri 置空（stale 同款——逐名跳转由证据链接承担）；
    /// contradiction 类卡片 uri 保持 mem://memory/<首 id>、证据项不带 kind 字段
    /// 且 title 仍查 memories（其余 flag 类=memory 语义零变化）。
    #[tokio::test]
    async fn f3_canon_card_uri_empty_memory_flags_unchanged() {
        let (_g, _dir) = fx("uri");
        let c = mem_db();
        ins_mem(&c, "mem_a", "记忆甲"); ins_mem(&c, "mem_b", "记忆乙");
        ins_flag(&c, "f_canon", "entity_canon", r#"["/reset","/reset命令"]"#,
            "2026-10-25T10:00:00+00:00");
        ins_flag(&c, "fcontra", "contradiction", r#"["mem_a","mem_b"]"#,
            "2026-10-25T10:01:00+00:00");
        // 回归测试：canon 卡片 uri 不再按 memory 形态拼实体名（红=mem://memory//reset）
        let it = feed_flag_item("f_canon").await.unwrap();
        assert_eq!(it["uri"], "", "entity_canon 卡片 uri 置空（红=mem://memory//reset 404 链接）: {it}");
        // 零回归锚：contradiction 卡片 uri 与证据形态保持现状（不带 kind 字段）
        let it = feed_flag_item("fcontra").await.unwrap();
        assert_eq!(it["uri"], "mem://memory/mem_a", "contradiction 卡片 uri 零变化: {it}");
        let ev = it["evidence"].as_array().cloned().unwrap_or_default();
        assert_eq!(ev.len(), 2, "contradiction 证据两条: {ev:?}");
        assert!(ev.iter().all(|e| e.get("kind").is_none()),
            "其余 flag 类证据项不带 kind 字段=memory 语义保持现状: {ev:?}");
        assert_eq!(ev[0]["title"], "记忆甲", "contradiction 证据 title 仍查 memories: {ev:?}");
    }
}

// ═══ （G-5，回归回顾：）：review_act 分发补 mark_outdated ═══
// 红根：evt_action_allowed（adjudicate.rs）对 feedback_conflict/outdated 事件放行
// mark_outdated、mcp_tools 工具描述亦列为合法动作、动作处理器（evt_plan_changes/
// evt_apply）齐备，但 review_act 两段式分发清单漏列 → MCP 调用实落兜底 400「未知动作」，
// outdated/feedback_conflict 人工标注 superseded 的唯一通道不可达（review_auto AI 侧
// 同动作可达，人工/AI 不对称）。修复：分发清单补列（处理器已在，一行分发）+ feed 卡片
// 动作集与 action_contract 同步补列（四处一致：工具描述/允许集/分发/卡片动作）。
// 夹具照 f2 模式（ST_HOME_TEST_LOCK 串行 + 临时 ST_HOME；root 面）。
#[cfg(test)]
mod fix3_mark_outdated_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 钉 ST_HOME + memory.db（memories+flags 最小超集）+ kernel.db（evt_apply
    /// 镜像同步段开 kernel_db——无 memories 镜像表时 warn 留痕不炸，t147 先例）
    fn fx(tag: &str) -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_fix3a_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        Connection::open(dir.join("kernel.db")).unwrap()
            .execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;").unwrap();
        Connection::open(dir.join("memory.db")).unwrap().execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL DEFAULT 0.5, labels TEXT DEFAULT '', source_ref TEXT DEFAULT '',
               created_at TEXT DEFAULT '', status TEXT DEFAULT 'active', supersedes TEXT DEFAULT '',
               owner TEXT DEFAULT 'shared', last_confirmed TEXT DEFAULT '',
               claim_status TEXT DEFAULT 'asserted', importance_cap REAL DEFAULT 1.0,
               relation TEXT DEFAULT '', is_latest INTEGER DEFAULT 1,
               valid_from TEXT DEFAULT '', valid_to TEXT DEFAULT '', cognitive_type TEXT DEFAULT '',
               follow_up_at TEXT DEFAULT '', source_grounding TEXT DEFAULT '',
               hit_count INTEGER NOT NULL DEFAULT 0, last_accessed_at TEXT NOT NULL DEFAULT '',
               space_id TEXT DEFAULT 'default');
             CREATE TABLE flags(id TEXT PRIMARY KEY, kind TEXT, mem_ids TEXT, reason TEXT,
               status TEXT DEFAULT 'open', created_at TEXT, expires_at TEXT DEFAULT '',
               deferred_until TEXT DEFAULT '');").unwrap();
        (lock, dir)
    }

    fn ins_mem(conn: &Connection, id: &str) {
        conn.execute(
            "INSERT INTO memories(id,title,content,type,created_at) VALUES(?,?,?,'fact','2026-10-01T00:00:00+00:00')",
            rusqlite::params![id, format!("旧口径{id}"), format!("旧内容{id}")]).unwrap();
    }

    fn ins_flag(conn: &Connection, id: &str, kind: &str, mid: &str) {
        conn.execute(
            "INSERT INTO flags(id,kind,mem_ids,reason,status,created_at,expires_at) \
             VALUES(?,?,?,'连续无用反馈','open','2026-10-20T00:00:00+00:00','')",
            rusqlite::params![id, kind, serde_json::json!([mid]).to_string()]).unwrap();
    }

    async fn act(id: &str, action: &str, extra: serde_json::Value)
        -> (axum::http::StatusCode, serde_json::Value) {
        let mut body = serde_json::json!({"kind": "flag", "id": id, "action": action});
        if let Some(obj) = extra.as_object() {
            for (k, v) in obj { body[k] = v.clone(); }
        }
        let resp = review_act_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(body)).await;
        let st = resp.status();
        let v: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        (st, v)
    }

    /// 红测（红=修复前 400「未知动作，可选 keep_visible/archive/defer」）：outdated flag
    /// 两段式全链——预览（无 confirm_plan_id）拿 plan- 票 → 带票应用 → 记忆 superseded
    /// + 事件 resolved
    #[tokio::test]
    async fn fix3_outdated_mark_outdated_two_phase_full_chain() {
        let (_g, _dir) = fx("outdated");
        let c = mem_db();
        ins_mem(&c, "mem_o1");
        ins_flag(&c, "f_improve_o1", "outdated", "mem_o1");
        // 预览段：mark_outdated 须进两段式分发（红=分发清单漏列落 400 兜底）
        let (st, v) = act("f_improve_o1", "mark_outdated", serde_json::json!({})).await;
        assert_eq!(st, axum::http::StatusCode::ACCEPTED,
            "mark_outdated 预览须走两段式分发返回 202（红=400 未知动作）: {v}");
        assert_eq!(v["phase"], "preview", "无票=预览零写入: {v}");
        let plan_id = v["plan_id"].as_str().unwrap_or_default().to_string();
        assert!(plan_id.starts_with("plan-"), "evt 票据 plan- 形态: {plan_id}");
        // 应用段：带票 → superseded + 事件关
        let (st2, v2) = act("f_improve_o1", "mark_outdated",
            serde_json::json!({"confirm_plan_id": plan_id})).await;
        assert_eq!(st2, axum::http::StatusCode::OK, "带票应用须 200: {v2}");
        assert_eq!(v2["phase"], "applied", "应用段落地: {v2}");
        let (mst, latest): (String, i64) = c.query_row(
            "SELECT status, is_latest FROM memories WHERE id='mem_o1'", [],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((mst.as_str(), latest), ("superseded", 0),
            "mark_outdated 语义=记忆标 superseded（正文保留）");
        let fst: String = c.query_row(
            "SELECT status FROM flags WHERE id='f_improve_o1'", [], |r| r.get(0)).unwrap();
        assert_eq!(fst, "resolved", "事件随裁决关闭");
    }

    /// feedback_conflict 同链绿锚（允许集两事件类同动作， 契约）
    #[tokio::test]
    async fn fix3_feedback_conflict_mark_outdated_also_dispatched() {
        let (_g, _dir) = fx("fbconf");
        let c = mem_db();
        ins_mem(&c, "mem_x1");
        ins_flag(&c, "f_evolv_x1", "feedback_conflict", "mem_x1");
        let (st, v) = act("f_evolv_x1", "mark_outdated", serde_json::json!({})).await;
        assert_eq!(st, axum::http::StatusCode::ACCEPTED, "feedback_conflict 同样可预览: {v}");
        let plan_id = v["plan_id"].as_str().unwrap_or_default().to_string();
        let (st2, v2) = act("f_evolv_x1", "mark_outdated",
            serde_json::json!({"confirm_plan_id": plan_id})).await;
        assert_eq!(st2, axum::http::StatusCode::OK, "feedback_conflict 带票应用: {v2}");
        let mst: String = c.query_row(
            "SELECT status FROM memories WHERE id='mem_x1'", [], |r| r.get(0)).unwrap();
        assert_eq!(mst, "superseded");
    }

    /// feed 卡片动作集与 action_contract 同步：feedback_conflict/outdated 卡片列
    /// mark_outdated（推荐动作）+ 带单记忆证据；action_contract 补 mark_outdated 条目
    #[tokio::test]
    async fn fix3_feed_card_actions_and_contract_list_mark_outdated() {
        let (_g, _dir) = fx("feedcard");
        let c = mem_db();
        ins_mem(&c, "mem_o2");
        ins_flag(&c, "f_improve_o2", "outdated", "mem_o2");
        ins_flag(&c, "f_evolv_o2", "feedback_conflict", "mem_o2");
        let Json(r) = review_feed_api().await;
        let items: Vec<serde_json::Value> = r["items"].as_array().cloned().unwrap_or_default()
            .into_iter().filter(|it| it["kind"] == "flag").collect();
        let mut checked = 0;
        for it in &items {
            if it["flag_kind"].as_str().unwrap_or_default() == "entity_canon" { continue; }
            if !["outdated", "feedback_conflict"].contains(&it["flag_kind"].as_str().unwrap_or_default()) { continue; }
            checked += 1;
            let actions: Vec<String> = it["actions"].as_array().cloned().unwrap_or_default()
                .into_iter().filter_map(|a| a.as_str().map(|s| s.to_string())).collect();
            assert!(actions.contains(&"mark_outdated".to_string()),
                "{} 卡片动作集须含 mark_outdated: {actions:?}", it["flag_kind"]);
            assert_eq!(it["recommended"], "mark_outdated",
                "推荐动作=mark_outdated（审阅中心点按直达）: {it}");
            let ev = it["evidence"].as_array().cloned().unwrap_or_default();
            assert!(!ev.is_empty(), "反馈类卡片带单记忆证据（title/snippet 可读）: {it}");
        }
        assert_eq!(checked, 2, "两类反馈事件卡片均须覆盖");
        let contract = r["action_contract"]["mark_outdated"].as_str().unwrap_or_default();
        assert!(!contract.is_empty(), "action_contract 须补 mark_outdated 语义条目: {contract}");
    }
}

// ═══ CF-1：实体归一卡片一键并入（merge）═══
// 红根：entity_canon 卡片 feed 落默认动作组 [keep_visible,archive,defer]——归档/延期
// 不写归一，owner 真正确认同指需幕后手工补 manual 行（无产品化通道）。
// 方向编码核证（canon.rs canon_flag_push）：mem_ids = sort(members + [canonical])——
// 全量字母序混排，首元素无 variant 语义（设计不成立：例「模块A校验规则」
// 作 canonical 时字节序恰排在「模块A配置规则」前）；方向唯一载体=reason 文案锚点
// 「→ 建议并入「X」」。merge apply 由此解析 canonical，variants=mem_ids 差集。
// 修复四处一致：feed 动作组 / evt_action_allowed / review_act 分发 / action_contract
// （+mcp_tools 描述）；apply 写 kernel.db entity_canon source='manual'（优先级最高，
// INSERT OR IGNORE 不覆盖已有行），apply 后入队既有 entities_rebuild 队列任务消费。
#[cfg(test)]
mod cf1_canon_merge_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// canon_flag_push 同形夹具：reason 文案与 canon.rs:442 逐字同型、mem_ids 全排序
    /// （参数表与 canon_flag_push 的语义输入同形：id 对应其内部 fnv1a64 算出的 flag id，夹具不重算故未用）
    fn canon_flag_row(_id: &str, members: &[&str], canonical: &str, confidence: f64) -> (String, String) {
        let mut all: Vec<String> = members.iter().map(|s| s.to_string()).collect();
        all.push(canonical.to_string());
        all.sort();
        let reason = format!(
            "实体归一待人工审（置信 {confidence:.2}）：{} → 建议并入「{canonical}」；\
             确认同指后补 manual 行，否则忽略本条", members.join("、"));
        (serde_json::json!(all).to_string(), reason)
    }

    /// 钉 ST_HOME + memory.db（memories+flags+audit_log）+ kernel.db（entity_canon+
    /// jobs——apply 写 manual 行/状态指纹/入队 rebuild 三段都开 kernel_db）
    fn fx(tag: &str) -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_cf1_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        Connection::open(dir.join("kernel.db")).unwrap().execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;
             CREATE TABLE IF NOT EXISTS entity_canon(
               canonical TEXT NOT NULL, variant TEXT PRIMARY KEY,
               source TEXT NOT NULL, created_at TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS jobs(id INTEGER PRIMARY KEY AUTOINCREMENT,
               kind TEXT,label TEXT,argv TEXT,status TEXT DEFAULT 'queued',progress TEXT,
               pid INTEGER,exit_code INTEGER,created_at TEXT,started_at TEXT,
               finished_at TEXT,log TEXT DEFAULT '');").unwrap();
        Connection::open(dir.join("memory.db")).unwrap().execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL DEFAULT 0.5, labels TEXT DEFAULT '', source_ref TEXT DEFAULT '',
               created_at TEXT DEFAULT '', status TEXT DEFAULT 'active', supersedes TEXT DEFAULT '',
               owner TEXT DEFAULT 'shared', last_confirmed TEXT DEFAULT '',
               claim_status TEXT DEFAULT 'asserted', importance_cap REAL DEFAULT 1.0,
               relation TEXT DEFAULT '', is_latest INTEGER DEFAULT 1,
               valid_from TEXT DEFAULT '', valid_to TEXT DEFAULT '', cognitive_type TEXT DEFAULT '',
               follow_up_at TEXT DEFAULT '', source_grounding TEXT DEFAULT '',
               hit_count INTEGER NOT NULL DEFAULT 0, last_accessed_at TEXT NOT NULL DEFAULT '',
               space_id TEXT DEFAULT 'default');
             CREATE TABLE flags(id TEXT PRIMARY KEY, kind TEXT, mem_ids TEXT, reason TEXT,
               status TEXT DEFAULT 'open', created_at TEXT, expires_at TEXT DEFAULT '',
               deferred_until TEXT DEFAULT '');
             CREATE TABLE IF NOT EXISTS audit_log(ts TEXT,user TEXT,action TEXT,target_id TEXT,details TEXT);")
            .unwrap();
        (lock, dir)
    }

    fn ins_canon_flag(conn: &Connection, id: &str, members: &[&str], canonical: &str) {
        let (mem_ids, reason) = canon_flag_row(id, members, canonical, 0.62);
        conn.execute(
            "INSERT INTO flags(id,kind,mem_ids,reason,status,created_at,expires_at) \
             VALUES(?,'entity_canon',?,?,'open','2026-10-26T00:00:00+00:00','')",
            rusqlite::params![id, mem_ids, reason]).unwrap();
    }

    fn kernel(dir: &std::path::PathBuf) -> Connection {
        Connection::open(dir.join("kernel.db")).unwrap()
    }

    async fn act(id: &str, action: &str, extra: serde_json::Value)
        -> (axum::http::StatusCode, serde_json::Value) {
        let mut body = serde_json::json!({"kind": "flag", "id": id, "action": action});
        if let Some(obj) = extra.as_object() {
            for (k, v) in obj { body[k] = v.clone(); }
        }
        let resp = review_act_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            Json(body)).await;
        let st = resp.status();
        let v: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        (st, v)
    }

    /// 红①：feed canon 卡片动作组 [merge,no_change,defer] + 推荐 merge（现状红=
    /// 默认组 [keep_visible,archive,defer]+无推荐）；evidence kind=entity 形态不动
    #[tokio::test]
    async fn cf1_feed_canon_actions_merge_recommended() {
        let (_g, dir) = fx("feed");
        let c = mem_db();
        ins_canon_flag(&c, "canonllm_cf1a", &["模块A配置规则"], "模块A校验规则");
        let Json(r) = review_feed_api().await;
        let it = r["items"].as_array().cloned().unwrap_or_default().into_iter()
            .find(|it| it["id"] == "canonllm_cf1a")
            .unwrap_or_else(|| panic!("canon 卡片须在 feed"));
        let actions: Vec<String> = it["actions"].as_array().cloned().unwrap_or_default()
            .into_iter().filter_map(|a| a.as_str().map(|s| s.to_string())).collect();
        assert_eq!(actions, vec!["merge", "no_change", "defer"],
            "canon 卡片动作组（红=默认 [keep_visible,archive,defer]）: {actions:?}");
        assert_eq!(it["recommended"], "merge", "推荐动作=merge（红=空）: {it}");
        let ev = it["evidence"].as_array().cloned().unwrap_or_default();
        assert_eq!(ev.len(), 2, "evidence 两实体（F3 形态不动）: {ev:?}");
        assert!(ev.iter().all(|e| e["kind"] == "entity"), "证据项 kind=entity 零回归: {ev:?}");
        drop(kernel(&dir));
    }

    /// 红②：两段式全链——预览零写入拿票 → 带票应用 → kernel.db entity_canon 多
    /// manual 行且方向=reason 锚点（canonical=模块A校验规则、variant=模块A配置规则
    /// ）+ flag resolved 留痕 + audit_log evt.merge + rebuild 入队
    #[tokio::test]
    async fn cf1_merge_two_phase_full_chain() {
        let (_g, dir) = fx("chain");
        let c = mem_db();
        ins_canon_flag(&c, "canonllm_cf1b", &["模块A配置规则"], "模块A校验规则");
        // 预览段：merge 须进两段式分发（红=409「动作 merge 不适用于 entity_canon 事件」）
        let (st, v) = act("canonllm_cf1b", "merge", serde_json::json!({})).await;
        assert_eq!(st, axum::http::StatusCode::ACCEPTED,
            "merge 预览须 202（红=动作不适用）: {v}");
        assert_eq!(v["phase"], "preview", "无票=预览零写入: {v}");
        let changes: Vec<String> = v["changes"].as_array().cloned().unwrap_or_default()
            .into_iter().filter_map(|s| s.as_str().map(|x| x.to_string())).collect();
        assert!(changes.iter().any(|s| s.contains("模块A配置规则") && s.contains("模块A校验规则")
            && s.contains("manual")), "预览清单须逐变体列 manual 写入行: {changes:?}");
        let plan_id = v["plan_id"].as_str().unwrap_or_default().to_string();
        assert!(plan_id.starts_with("plan-"), "evt 票据 plan- 形态: {plan_id}");
        // 预览零写入锚
        let n0: i64 = kernel(&dir).query_row(
            "SELECT COUNT(*) FROM entity_canon", [], |r| r.get(0)).unwrap();
        assert_eq!(n0, 0, "预览段 entity_canon 零写入: {n0}");
        // 应用段
        let (st2, v2) = act("canonllm_cf1b", "merge",
            serde_json::json!({"confirm_plan_id": plan_id})).await;
        assert_eq!(st2, axum::http::StatusCode::OK, "带票应用须 200: {v2}");
        assert_eq!(v2["phase"], "applied", "应用段落地: {v2}");
        // manual 行方向=reason 锚点（非 mem_ids 首元素——本例首元素恰是 canonical）
        let kc = kernel(&dir);
        let (canon, source): (String, String) = kc.query_row(
            "SELECT canonical, source FROM entity_canon WHERE variant='模块A配置规则'", [],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((canon.as_str(), source.as_str()), ("模块A校验规则", "manual"),
            "manual 行方向=reason 锚点 canonical（红=方向缺失/写错边）");
        // flag resolved + 裁决留痕（同款审计文案）
        let (fst, freason): (String, String) = c.query_row(
            "SELECT status, reason FROM flags WHERE id='canonllm_cf1b'", [],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(fst, "resolved", "事件随裁决关闭");
        assert!(freason.contains("（裁决：merge @ "), "留痕「裁决：merge @ 日期」同款: {freason}");
        // audit_log evt.merge 行（既有约定：user=review/{flag_id}、target_id=首 mem_id）
        let audit: i64 = c.query_row(
            "SELECT COUNT(*) FROM audit_log WHERE action='evt.merge' \
             AND user='review/canonllm_cf1b'", [], |r| r.get(0)).unwrap();
        assert_eq!(audit, 1, "audit_log 审计行: {audit}");
        // rebuild 派生层重建入队（既有 entities_rebuild 队列任务，非同步重算）
        let job: i64 = kc.query_row(
            "SELECT COUNT(*) FROM jobs WHERE kind='entities_rebuild' AND status='queued'",
            [], |r| r.get(0)).unwrap();
        assert_eq!(job, 1, "apply 后 entities_rebuild 入队（消费 manual 行的既有机制）: {job}");
    }

    /// 红③：优先级/幂等——已有 llm 行指向他处 → manual 不覆盖（保持 llm 行）；
    /// 已有同向 manual 行 → 重放 apply 幂等不翻倍
    #[tokio::test]
    async fn cf1_merge_priority_and_idempotent() {
        let (_g, dir) = fx("prio");
        let c = mem_db();
        ins_canon_flag(&c, "canonllm_cf1c", &["模块甲分支"], "模块甲扩展分支");
        let kc = kernel(&dir);
        kc.execute(
            "INSERT INTO entity_canon(canonical,variant,source,created_at) \
             VALUES('模块甲','模块甲分支','llm','2026-10-20')", []).unwrap();
        let (st, v) = act("canonllm_cf1c", "merge", serde_json::json!({})).await;
        assert_eq!(st, axum::http::StatusCode::ACCEPTED, "预览可达（清单须标注让位）: {v}");
        let changes: Vec<String> = v["changes"].as_array().cloned().unwrap_or_default()
            .into_iter().filter_map(|s| s.as_str().map(|x| x.to_string())).collect();
        assert!(changes.iter().any(|s| s.contains("已有归一行") && s.contains("llm")),
            "预览须标注既有行让位（不覆盖）: {changes:?}");
        let plan_id = v["plan_id"].as_str().unwrap_or_default().to_string();
        let (st2, v2) = act("canonllm_cf1c", "merge",
            serde_json::json!({"confirm_plan_id": plan_id})).await;
        assert_eq!(st2, axum::http::StatusCode::OK, "带票应用 200: {v2}");
        // llm 行不被覆盖（优先级 manual>llm 的另一面：先到行不被后到 manual 改写）
        let (canon, source): (String, String) = kc.query_row(
            "SELECT canonical, source FROM entity_canon WHERE variant='模块甲分支'", [],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((canon.as_str(), source.as_str()), ("模块甲", "llm"),
            "INSERT OR IGNORE——已有行让位不被 manual 覆盖（红=覆盖写破坏优先级）");
        // 幂等：同组第二次确认（新 flag 同名单）重放 apply → 行数不翻倍
        ins_canon_flag(&c, "canonllm_cf1c2", &["模块甲分支"], "模块甲扩展分支");
        let (st3, v3) = act("canonllm_cf1c2", "merge", serde_json::json!({})).await;
        let plan2 = v3["plan_id"].as_str().unwrap_or_default().to_string();
        assert_eq!(st3, axum::http::StatusCode::ACCEPTED);
        let (st4, _) = act("canonllm_cf1c2", "merge",
            serde_json::json!({"confirm_plan_id": plan2})).await;
        assert_eq!(st4, axum::http::StatusCode::OK, "重放 apply 幂等成功: {v3:?}");
        let n: i64 = kc.query_row(
            "SELECT COUNT(*) FROM entity_canon WHERE variant='模块甲分支'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "INSERT OR IGNORE 幂等——行数不翻倍: {n}");
    }

    /// 红④：merge 仅 entity_canon——其他 kind 用 merge 须拒（防误用写归一行）
    #[tokio::test]
    async fn cf1_merge_rejected_for_other_kinds() {
        let (_g, _dir) = fx("reject");
        let c = mem_db();
        c.execute(
            "INSERT INTO memories(id,title,content,type,created_at) VALUES\
             ('mem_r1','记忆甲','内容','fact','2026-10-01T00:00:00+00:00')", []).unwrap();
        c.execute(
            "INSERT INTO memories(id,title,content,type,created_at) VALUES\
             ('mem_r2','记忆乙','内容','fact','2026-10-01T00:00:00+00:00')", []).unwrap();
        c.execute(
            "INSERT INTO flags(id,kind,mem_ids,reason,status,created_at,expires_at) \
             VALUES('evt-contra-r','contradiction','[\"mem_r1\",\"mem_r2\"]','矛盾对','open',\
             '2026-10-20T00:00:00+00:00','')", []).unwrap();
        let (st, v) = act("evt-contra-r", "merge", serde_json::json!({})).await;
        assert_eq!(st, axum::http::StatusCode::CONFLICT,
            "merge 用于 contradiction 须拒: {v}");
        assert!(v["error"].as_str().unwrap_or_default().contains("不适用于"),
            "可读错误文案: {v}");
        let n: i64 = kernel(&_dir).query_row(
            "SELECT COUNT(*) FROM entity_canon", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "拒用路径零写入: {n}");
    }

    /// 红⑤：reason 缺方向锚点 → 预览即报可读错误（不静默、不猜方向）
    #[tokio::test]
    async fn cf1_merge_reason_parse_failure_readable() {
        let (_g, _dir) = fx("parse");
        let c = mem_db();
        c.execute(
            "INSERT INTO flags(id,kind,mem_ids,reason,status,created_at,expires_at) \
             VALUES('canonllm_bad','entity_canon','[\"甲\",\"乙\"]','实体归一待人工审（无方向锚点）','open',\
             '2026-10-20T00:00:00+00:00','')", []).unwrap();
        let (st, v) = act("canonllm_bad", "merge", serde_json::json!({})).await;
        assert_eq!(st, axum::http::StatusCode::CONFLICT, "解析失败须报错不静默: {v}");
        let err = v["error"].as_str().unwrap_or_default();
        assert!(err.contains("归一方向") || err.contains("建议并入"),
            "错误文案须指明方向解析失败（可读）: {err}");
    }

    /// 红⑥：迭代数据变动失效——预览拿票后旁路改 kernel.db entity_canon →
    /// 旧票 409 退回重新预览（状态指纹含 canon 现行映射+reason 方向锚）
    #[tokio::test]
    async fn cf1_merge_plan_invalidated_on_data_change() {
        let (_g, dir) = fx("invalid");
        let c = mem_db();
        ins_canon_flag(&c, "canonllm_cf1f", &["Apex"], "顶点");
        let (st, v) = act("canonllm_cf1f", "merge", serde_json::json!({})).await;
        assert_eq!(st, axum::http::StatusCode::ACCEPTED);
        let plan_id = v["plan_id"].as_str().unwrap_or_default().to_string();
        // 旁路数据变动：variant 已被写入归一行（如高置信 llm 直写抢先落地）
        kernel(&dir).execute(
            "INSERT INTO entity_canon(canonical,variant,source,created_at) \
             VALUES('Apex服务','Apex','llm','2026-10-26')", []).unwrap();
        let (st2, v2) = act("canonllm_cf1f", "merge",
            serde_json::json!({"confirm_plan_id": plan_id})).await;
        assert_eq!(st2, axum::http::StatusCode::CONFLICT,
            "数据变动后旧票失效 409（红=旧票仍可应用）: {v2}");
        assert!(v2["error"].as_str().unwrap_or_default().contains("失效"),
            "失效文案: {v2}");
        // 新票可走通（旁路行让位不覆盖，方向仍由 reason 锚点决定）
        let (_, v3) = act("canonllm_cf1f", "merge", serde_json::json!({})).await;
        let plan2 = v3["plan_id"].as_str().unwrap_or_default().to_string();
        assert_ne!(plan_id, plan2, "重新预览出新票");
        let (st4, v4) = act("canonllm_cf1f", "merge",
            serde_json::json!({"confirm_plan_id": plan2})).await;
        assert_eq!(st4, axum::http::StatusCode::OK, "新票应用成功: {v4}");
        let canon: String = kernel(&dir).query_row(
            "SELECT canonical FROM entity_canon WHERE variant='Apex'", [], |r| r.get(0)).unwrap();
        assert_eq!(canon, "Apex服务", "既有行保持（不被新 manual 覆盖）");
    }

    /// 红⑦：对照 no_change——事件关闭留痕、entity_canon 零写入、不入队 rebuild
    #[tokio::test]
    async fn cf1_no_change_closes_without_writing() {
        let (_g, dir) = fx("nochange");
        let c = mem_db();
        ins_canon_flag(&c, "canonllm_cf1g", &["APEX"], "顶点");
        let (st, v) = act("canonllm_cf1g", "no_change", serde_json::json!({})).await;
        assert_eq!(st, axum::http::StatusCode::ACCEPTED, "no_change 预览: {v}");
        let plan_id = v["plan_id"].as_str().unwrap_or_default().to_string();
        let (st2, v2) = act("canonllm_cf1g", "no_change",
            serde_json::json!({"confirm_plan_id": plan_id})).await;
        assert_eq!(st2, axum::http::StatusCode::OK, "no_change 应用: {v2}");
        let fst: String = c.query_row(
            "SELECT status FROM flags WHERE id='canonllm_cf1g'", [], |r| r.get(0)).unwrap();
        assert_eq!(fst, "resolved", "no_change 关闭事件");
        let n: i64 = kernel(&dir).query_row(
            "SELECT COUNT(*) FROM entity_canon", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "no_change 零写入（红=误写归一行）: {n}");
        let job: i64 = kernel(&dir).query_row(
            "SELECT COUNT(*) FROM jobs WHERE kind='entities_rebuild'", [], |r| r.get(0)).unwrap();
        assert_eq!(job, 0, "no_change 不触发 rebuild: {job}");
    }
}

// ═══ ：GET 通道多空间注入——/api/briefing 与 /api/flags 消费端 ═══
// 红=现状：多空间身份（idb=alpha+beta）briefing 缺省只渲染首授权空间（identity_
// briefing_preview 单值 space）；显式 ?space=alpha,beta 按 gate 字面校验必拒。
// 目标：缺省渲染全部授权空间；显式逗号多空间逐段校验放行；任一越权整体拒（现行
// 文案风格）；显式单空间/单空间身份/root 零变化（r_mac_fix 既有测试兼任锚）。
#[cfg(test)]
mod g4_get_multi_space_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;
    use std::str::FromStr;

    struct G4Env { _g: std::sync::MutexGuard<'static, ()>, dir: std::path::PathBuf }
    fn fx(tag: &str) -> G4Env {
        let g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_g4m_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        let c = Connection::open(dir.join("memory.db")).unwrap();
        c.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL DEFAULT 0.5, created_at TEXT DEFAULT '', space_id TEXT DEFAULT 'default');
             CREATE TABLE flags(id TEXT PRIMARY KEY, kind TEXT, mem_ids TEXT, reason TEXT,
               status TEXT, created_at TEXT, deferred_until TEXT DEFAULT '');").unwrap();
        Connection::open(dir.join("kernel.db")).unwrap().execute_batch(
            "CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, type TEXT, date TEXT,
               space_id TEXT NOT NULL DEFAULT 'default');").unwrap();
        // 双身份：ida 单空间（alpha）、idb 双空间（alpha+beta）
        std::fs::write(dir.join("remote_access.json"),
            r#"{"enabled":true,"users":{
                 "ida":{"key":"k_g4a","role":"editor","spaces":["alpha"],"enabled":true},
                 "idb":{"key":"k_g4ab","role":"editor","spaces":["alpha","beta"],"enabled":true}}}"#
        ).unwrap();
        G4Env { _g: g, dir }
    }
    fn ida() -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", axum::http::HeaderValue::from_static("k_g4a"));
        h
    }
    fn idb() -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", axum::http::HeaderValue::from_static("k_g4ab"));
        h
    }
    fn seed_brief(c: &Connection) {
        c.execute_batch(
            "INSERT INTO memories(id,title,content,type,importance,created_at,space_id) VALUES
             ('m_a','ALPHA-G4-HI','a 正文','decision',0.9,'2026-10-21T00:00:00+00:00','alpha'),
             ('m_b','BETA-G4-HI','b 正文','decision',0.9,'2026-10-21T00:00:00+00:00','beta');").unwrap();
    }

    // ── briefing：缺省=全部授权空间（红=只见首空间 alpha）──

    #[tokio::test]
    async fn g4_briefing_dual_identity_default_all_spaces() {
        let f = fx("bdef");
        let dir = f.dir.clone();
        seed_brief(&Connection::open(dir.join("memory.db")).unwrap());
        let Json(v) = briefing_api(idb(), axum::http::Uri::default()).await;
        let b = v["briefing"].as_str().unwrap_or_default();
        assert!(b.contains("空间 alpha,beta"),
            "缺省渲染标题须列全授权空间（红=现状「空间 alpha」）: {b}");
        assert!(b.contains("ALPHA-G4-HI") && b.contains("BETA-G4-HI"),
            "双空间高重要性记忆均可见（红=现状 beta 缺席）: {b}");
    }

    #[tokio::test]
    async fn g4_briefing_explicit_multi_and_overreach() {
        let f = fx("bexp");
        let dir = f.dir.clone();
        seed_brief(&Connection::open(dir.join("memory.db")).unwrap());
        // 显式 ?space=alpha,beta：授权内放行，双空间渲染
        let uri = axum::http::Uri::from_str("/api/briefing?space=alpha,beta").unwrap();
        let Json(v) = briefing_api(idb(), uri).await;
        let b = v["briefing"].as_str().unwrap_or_default();
        assert!(b.contains("空间 alpha,beta") && b.contains("ALPHA-G4-HI") && b.contains("BETA-G4-HI"),
            "显式双空间放行并渲染（红=gate 字面拒）: {b}");
        // 显式 ?space=beta（单段）零变化锚：idb 对 beta 有授权 → 只渲染 beta
        let uri2 = axum::http::Uri::from_str("/api/briefing?space=beta").unwrap();
        let Json(v2) = briefing_api(idb(), uri2).await;
        let b2 = v2["briefing"].as_str().unwrap_or_default();
        assert!(b2.contains("空间 beta") && b2.contains("BETA-G4-HI") && !b2.contains("ALPHA-G4-HI"),
            "显式单空间零变化: {b2}");
        // 任一段越权 → 整体拒，逐段文案
        let uri3 = axum::http::Uri::from_str("/api/briefing?space=alpha,secret").unwrap();
        let Json(v3) = briefing_api(idb(), uri3).await;
        assert_eq!(v3["error"].as_str().unwrap_or_default(),
            "空间 secret 不在该身份可访问范围",
            "逐段校验文案同现行风格（红=字面串拒）: {v3}");
    }

    #[tokio::test]
    async fn g4_briefing_single_identity_unchanged_anchor() {
        let f = fx("bone");
        let dir = f.dir.clone();
        seed_brief(&Connection::open(dir.join("memory.db")).unwrap());
        // ida（仅 alpha）：缺省零变化=只见 alpha；显式 alpha 同
        let Json(v) = briefing_api(ida(), axum::http::Uri::default()).await;
        let b = v["briefing"].as_str().unwrap_or_default();
        assert!(b.contains("空间 alpha") && b.contains("ALPHA-G4-HI") && !b.contains("BETA-G4-HI"),
            "单空间身份缺省零变化: {b}");
        let uri = axum::http::Uri::from_str("/api/briefing?space=alpha").unwrap();
        let Json(v2) = briefing_api(ida(), uri).await;
        assert!(v2["briefing"].as_str().unwrap_or_default().contains("空间 alpha"),
            "显式单空间零变化: {v2}");
    }

    // ── flags：dispatch 通道（无身份头）显式双空间 + 身份缺省整集（锚）──

    fn seed_flags(c: &Connection) {
        c.execute_batch(
            "INSERT INTO flags(id,kind,mem_ids,reason,status,created_at) VALUES
             ('f_a','dup','[\"m_a\"]','alpha 矛盾','open','2026-10-20T00:00:00+00:00'),
             ('f_b','dup','[\"m_b\"]','beta 矛盾','open','2026-10-21T00:00:00+00:00');").unwrap();
    }

    #[tokio::test]
    async fn g4_flags_dispatch_channel_explicit_multi() {
        let f = fx("fdsp");
        let dir = f.dir.clone();
        seed_brief(&Connection::open(dir.join("memory.db")).unwrap());
        seed_flags(&Connection::open(dir.join("memory.db")).unwrap());
        // /mcp dispatch 形态：机器令牌无身份头 + ?space=alpha,beta（G4 起 dispatch 注入全授权集）
        let Json(v) = flags_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            axum::extract::Query([("space".to_string(), "alpha,beta".to_string())].into_iter().collect())).await;
        let ids: Vec<&str> = v.as_array().unwrap().iter()
            .filter_map(|r| r["id"].as_str()).collect();
        assert!(ids.contains(&"f_a") && ids.contains(&"f_b"),
            "逗号双空间两车道均命中（红=字面串零命中）: {ids:?}");
        // root 缺省零变化：全库
        let Json(v2) = flags_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            axum::extract::Query(std::collections::HashMap::new())).await;
        assert_eq!(v2.as_array().unwrap().len(), 2, "root 缺省全库零变化: {v2}");
    }

    #[tokio::test]
    async fn g4_flags_identity_multi_and_default() {
        let f = fx("fidn");
        let dir = f.dir.clone();
        seed_brief(&Connection::open(dir.join("memory.db")).unwrap());
        seed_flags(&Connection::open(dir.join("memory.db")).unwrap());
        // idb 显式双空间（红=gate 字面拒 {"error"}）
        let Json(v) = flags_api(idb(), axum::http::Uri::default(),
            axum::extract::Query([("space".to_string(), "alpha,beta".to_string())].into_iter().collect())).await;
        assert!(v.get("error").is_none(), "显式双空间授权内须放行: {v}");
        assert_eq!(v.as_array().unwrap().len(), 2, "{v}");
        // idb 越权段整体拒
        let Json(v2) = flags_api(idb(), axum::http::Uri::default(),
            axum::extract::Query([("space".to_string(), "alpha,secret".to_string())].into_iter().collect())).await;
        assert_eq!(v2["error"].as_str().unwrap_or_default(),
            "空间 secret 不在该身份可访问范围", "{v2}");
        // idb 缺省=授权集整集（现行已对，锚）
        let Json(v3) = flags_api(idb(), axum::http::Uri::default(),
            axum::extract::Query(std::collections::HashMap::new())).await;
        assert_eq!(v3.as_array().unwrap().len(), 2, "双空间身份缺省全授权（现行锚）: {v3}");
        // ida 单空间身份缺省零变化
        let Json(v4) = flags_api(ida(), axum::http::Uri::default(),
            axum::extract::Query(std::collections::HashMap::new())).await;
        let ids4: Vec<&str> = v4.as_array().unwrap().iter()
            .filter_map(|r| r["id"].as_str()).collect();
        assert_eq!(ids4, vec!["f_a"], "单空间身份缺省零变化: {ids4:?}");
    }
}

// ═══ flags_api 分页/总数/类别过滤（审阅页待处理改造后端面）═══
// 夹具照 g4_get_multi_space_tests 模式（ST_HOME_TEST_LOCK 串行 + 临时 ST_HOME；
// mem_db 随钉定解析到测试库，生产 data/ 零触碰）。红线：四参全缺省=原管道
// 保持一致（锚1 序列化字节断言锁死）；总数口径=可达性同口径过滤后计数（锚6）。
#[cfg(test)]
mod flags_paging_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    struct FpEnv { _g: std::sync::MutexGuard<'static, ()>, dir: std::path::PathBuf }
    fn fx(tag: &str) -> FpEnv {
        let g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_fpp_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        Connection::open(dir.join("memory.db")).unwrap().execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL DEFAULT 0.5, created_at TEXT DEFAULT '', space_id TEXT DEFAULT 'default');
             CREATE TABLE flags(id TEXT PRIMARY KEY, kind TEXT, mem_ids TEXT, reason TEXT,
               status TEXT, created_at TEXT, expires_at TEXT DEFAULT '', deferred_until TEXT DEFAULT '');").unwrap();
        // 单身份 ia：仅 alpha（可达性总数口径测试用；m3∈beta 引用行须被整行隐藏）
        std::fs::write(dir.join("remote_access.json"),
            r#"{"enabled":true,"users":{
                 "ia":{"key":"k_fpa","role":"editor","spaces":["alpha"],"enabled":true}}}"#).unwrap();
        FpEnv { _g: g, dir }
    }

    fn ida() -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", axum::http::HeaderValue::from_static("k_fpa"));
        h
    }

    /// 8 行种子：open 未 defer 6（duplicate×3/contradiction×1/stale×1/unverified×1）
    /// + resolved 1 + defer 未到期 1（后两者不入任何口径）
    fn seed(dir: &std::path::Path) {
        Connection::open(dir.join("memory.db")).unwrap().execute_batch(
            "INSERT INTO memories(id,title,content,type,created_at,space_id) VALUES
               ('m1','t1','c','decision','2026-10-01','alpha'),
               ('m2','t2','c','decision','2026-10-02','alpha'),
               ('m3','t3','c','decision','2026-10-03','beta');
             INSERT INTO flags(id,kind,mem_ids,reason,status,created_at) VALUES
               ('d1','duplicate','[\"m1\"]','r1','open','2026-10-20T00:00:00+00:00'),
               ('d2','duplicate','[\"m2\"]','r2','open','2026-10-21T00:00:00+00:00'),
               ('d3','duplicate','[\"m3\"]','r3','open','2026-10-22T00:00:00+00:00'),
               ('c1','contradiction','[\"m1\",\"m2\"]','r4','open','2026-10-23T00:00:00+00:00'),
               ('s1','stale','[\"m1\"]','r5','open','2026-10-24T00:00:00+00:00'),
               ('u1','unverified','[\"m2\"]','r6','open','2026-10-25T00:00:00+00:00'),
               ('x1','duplicate','[\"m1\"]','已决','resolved','2026-10-26T00:00:00+00:00'),
               ('f1','duplicate','[\"m1\"]','延后','open','2026-10-27T00:00:00+00:00');
             UPDATE flags SET deferred_until='2099-01-01T00:00:00+00:00' WHERE id='f1';").unwrap();
    }

    async fn q(params: &[(&str, &str)]) -> serde_json::Value {
        let Json(v) = flags_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            axum::extract::Query(params.iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<std::collections::HashMap<_, _>>())).await;
        v
    }

    async fn q_as(params: &[(&str, &str)], h: axum::http::HeaderMap) -> serde_json::Value {
        let Json(v) = flags_api(h, axum::http::Uri::default(),
            axum::extract::Query(params.iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<std::collections::HashMap<_, _>>())).await;
        v
    }

    /// 锚1（红线）：四参全缺省=原管道保持一致——序列化字节断言（数组形状 +
    /// 六键字母序 + created_at DESC 全序列），resolved/defer 不入列
    #[tokio::test]
    async fn fp_default_shape_bytes_unchanged() {
        let f = fx("bytes");
        seed(&f.dir);
        let v = q(&[]).await;
        let expected = r#"[{"created_at":"2026-10-25T00:00:00+00:00","id":"u1","kind":"unverified","mem_ids":["m2"],"reason":"r6","status":"open"},{"created_at":"2026-10-24T00:00:00+00:00","id":"s1","kind":"stale","mem_ids":["m1"],"reason":"r5","status":"open"},{"created_at":"2026-10-23T00:00:00+00:00","id":"c1","kind":"contradiction","mem_ids":["m1","m2"],"reason":"r4","status":"open"},{"created_at":"2026-10-22T00:00:00+00:00","id":"d3","kind":"duplicate","mem_ids":["m3"],"reason":"r3","status":"open"},{"created_at":"2026-10-21T00:00:00+00:00","id":"d2","kind":"duplicate","mem_ids":["m2"],"reason":"r2","status":"open"},{"created_at":"2026-10-20T00:00:00+00:00","id":"d1","kind":"duplicate","mem_ids":["m1"],"reason":"r1","status":"open"}]"#;
        assert_eq!(serde_json::to_string(&v).unwrap(), expected,
            "缺省响应逐字节不变（红=默认管道形状/顺序/字段被改）");
    }

    /// with_total=1：对象形状 {items,total,by_kind}；total=open 未 defer 总数；
    /// by_kind=可达性无关的全类别分布（BTreeMap 字母序不敏感，按对象比较）
    #[tokio::test]
    async fn fp_with_total_shape_and_counts() {
        let f = fx("wtotal");
        seed(&f.dir);
        let v = q(&[("with_total", "1")]).await;
        assert!(v.get("items").and_then(|x| x.as_array()).map(|a| a.len()) == Some(6), "{v}");
        assert_eq!(v["total"], serde_json::json!(6), "open 未 defer 总数: {v}");
        assert_eq!(v["by_kind"], serde_json::json!(
            {"contradiction": 1, "duplicate": 3, "stale": 1, "unverified": 1}), "{v}");
        // with_total=0（非 "1"）→ 数组形状不破（形状开关只认字面 "1"）
        let v0 = q(&[("with_total", "0")]).await;
        assert!(v0.is_array(), "with_total=0 须保持数组形状: {v0}");
    }

    /// limit 窗口与钳制 1..=100：窗口从最新端取；0 → 1；超大 → 100（不足全量）
    #[tokio::test]
    async fn fp_limit_window_and_clamp() {
        let f = fx("limit");
        seed(&f.dir);
        let v = q(&[("limit", "2")]).await;
        let ids: Vec<&str> = v.as_array().unwrap().iter()
            .filter_map(|r| r["id"].as_str()).collect();
        assert_eq!(ids, vec!["u1", "s1"], "limit 窗口自最新端取: {ids:?}");
        assert_eq!(q(&[("limit", "0")]).await.as_array().unwrap().len(), 1, "下钳到 1");
        assert_eq!(q(&[("limit", "-5")]).await.as_array().unwrap().len(), 6,
            "非数字忽略回缺省 30（负数 parse 失败同口径）");
        assert_eq!(q(&[("limit", "999")]).await.as_array().unwrap().len(), 6, "上钳 100 不足全量");
        assert_eq!(q(&[("limit", "abc")]).await.as_array().unwrap().len(), 6,
            "坏参忽略回缺省（白名单风格，无 400）");
    }

    /// offset 分页：窗口顺延；越界页空数组不炸；with_total 下 total 不随页跳变
    #[tokio::test]
    async fn fp_offset_paging() {
        let f = fx("offset");
        seed(&f.dir);
        let v = q(&[("offset", "2"), ("limit", "2")]).await;
        let ids: Vec<&str> = v.as_array().unwrap().iter()
            .filter_map(|r| r["id"].as_str()).collect();
        assert_eq!(ids, vec!["c1", "d3"], "offset 顺延窗口: {ids:?}");
        let v2 = q(&[("with_total", "1"), ("offset", "99")]).await;
        assert_eq!(v2["total"], serde_json::json!(6), "越界页 total 不变: {v2}");
        assert_eq!(v2["items"].as_array().unwrap().len(), 0, "越界页空列表: {v2}");
        let vn = q(&[("offset", "-3")]).await;
        assert_eq!(vn.as_array().unwrap()[0]["id"], serde_json::json!("u1"),
            "负 offset 归 0（parse 失败同回缺省）: {vn}");
    }

    /// kind 过滤：单值/逗号多值/空白段剔除/未知类别合法空结果；total 随 kind 口径、
    /// by_kind 恒为全分布（chip 计数与分页口径各司其职）
    #[tokio::test]
    async fn fp_kind_filter_multi_and_totals() {
        let f = fx("kind");
        seed(&f.dir);
        let v = q(&[("with_total", "1"), ("kind", "duplicate")]).await;
        assert_eq!(v["total"], serde_json::json!(3), "total 随 kind 口径: {v}");
        assert!(v["items"].as_array().unwrap().iter()
            .all(|r| r["kind"] == serde_json::json!("duplicate")), "{v}");
        assert_eq!(v["by_kind"], serde_json::json!(
            {"contradiction": 1, "duplicate": 3, "stale": 1, "unverified": 1}),
            "by_kind 与 kind 过滤无关（全分布）: {v}");
        let v2 = q(&[("with_total", "1"), ("kind", " duplicate , stale , ")]).await;
        assert_eq!(v2["total"], serde_json::json!(4), "逗号多值+空白段剔除: {v2}");
        let v3 = q(&[("with_total", "1"), ("kind", "nosuch")]).await;
        assert_eq!(v3["total"], serde_json::json!(0), "未知类别=合法过滤条件空结果（无 400）: {v3}");
        assert_eq!(v3["items"].as_array().unwrap().len(), 0, "{v3}");
    }

    /// 锚2（设计）：可达性过滤后的总数口径——身份缺省（授权集整集）下 beta 引用行
    /// 整行隐藏，total/by_kind/items 三处口径一致（SQL 直 COUNT 会虚高到 6，红）
    #[tokio::test]
    async fn fp_scope_reachability_total_consistency() {
        let f = fx("reach");
        seed(&f.dir);
        let v = q_as(&[("with_total", "1")], ida()).await;
        assert_eq!(v["total"], serde_json::json!(5), "beta 引用行 d3 不入总数: {v}");
        assert_eq!(v["by_kind"], serde_json::json!(
            {"contradiction": 1, "duplicate": 2, "stale": 1, "unverified": 1}), "{v}");
        let ids: Vec<&str> = v["items"].as_array().unwrap().iter()
            .filter_map(|r| r["id"].as_str()).collect();
        assert!(!ids.contains(&"d3"), "不可达行不入 items: {ids:?}");
        assert_eq!(ids.len(), 5, "{ids:?}");
    }
}

// ═══ flags_api with_evidence=1 证据面锚 ═══
// H1 动作集不可达 + H2 证据面降级——标记队列（/api/flags）此前不暴露 review_feed 的
// 类型化动作集/并排证据（UI 落硬编码三键）。本组锚四类别证据形态（矛盾两侧/重复并排/
// stale 结晶成员/entity_canon 实体名）+ 类型化动作集/推荐 + 超期升级动作 + 与 with_total
// 组合 + 缺省（无 with_evidence）新管道不带新键。
// 夹具照 flags_paging_tests 模式（ST_HOME_TEST_LOCK 串行 + 临时 ST_HOME）；memories 加
// status/is_latest（stale 成员 superseded 判定取数）+ crystals 表（stale 证据源）。
#[cfg(test)]
mod flags_evidence_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    struct FeEnv { _g: std::sync::MutexGuard<'static, ()>, dir: std::path::PathBuf }
    fn fx(tag: &str) -> FeEnv {
        let g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_fev_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        Connection::open(dir.join("memory.db")).unwrap().execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL DEFAULT 0.5, created_at TEXT DEFAULT '', space_id TEXT DEFAULT 'default',
               status TEXT DEFAULT 'active', is_latest INTEGER DEFAULT 1, claim_status TEXT DEFAULT '',
               source_grounding TEXT DEFAULT '');
             CREATE TABLE crystals(id TEXT PRIMARY KEY, title TEXT, mem_ids TEXT DEFAULT '[]');
             CREATE TABLE flags(id TEXT PRIMARY KEY, kind TEXT, mem_ids TEXT, reason TEXT,
               status TEXT, created_at TEXT, expires_at TEXT DEFAULT '', deferred_until TEXT DEFAULT '');").unwrap();
        // 单身份 ia：仅 alpha（可达性×证据不泄漏锚用；m3∈beta 引用行须被整行隐藏）
        std::fs::write(dir.join("remote_access.json"),
            r#"{"enabled":true,"users":{
                 "ia":{"key":"k_fea","role":"editor","spaces":["alpha"],"enabled":true}}}"#).unwrap();
        FeEnv { _g: g, dir }
    }

    fn ida() -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", axum::http::HeaderValue::from_static("k_fea"));
        h
    }

    /// 种子（全 open 未 defer；created_at DESC 序 = ev/u1/o1/c2/d1/s1/c1）：
    /// c1 contradiction [m1,m2]——两侧并排 title+date+snippet 证据
    /// s1 stale [cr1]——结晶 cr1（成员 m1 active + m2 superseded）
    /// c2 contradiction [m1,m2] expires_at 未来（倒计时锚：overdue=false 无 no_change）
    /// d1 duplicate [m1]——并排证据
    /// u1 unverified [m1]——默认分支锚（零证据+通用三键+空推荐）
    /// o1 unverified [m1] expires_at 过去（超期锚：suggest_invalidate）
    /// e1 entity_canon ["/reset","权重要点"]——实体名直出锚
    /// e2 entity_canon ["X","Y"] expires_at 过去（CF-1 锚：no_change 不重复推入）
    /// x1 resolved / f1 defer 未到期——不入任何口径
    fn seed(dir: &std::path::Path) {
        Connection::open(dir.join("memory.db")).unwrap().execute_batch(
            "INSERT INTO memories(id,title,content,type,created_at,space_id) VALUES
               ('m1','t1','c1正文','decision','2026-10-01','alpha'),
               ('m2','t2','c2正文','decision','2026-10-02','alpha'),
               ('m3','t3','c','decision','2026-10-03','beta');
             UPDATE memories SET status='superseded', is_latest=0 WHERE id='m2';
             INSERT INTO crystals(id,title,mem_ids) VALUES
               ('cr1','结晶甲','[\"m1\",\"m2\"]');
             INSERT INTO flags(id,kind,mem_ids,reason,status,created_at,expires_at) VALUES
               ('c1','contradiction','[\"m1\",\"m2\"]','rc','open','2026-10-23T00:00:00+00:00',''),
               ('s1','stale','[\"cr1\"]','rs','open','2026-10-24T00:00:00+00:00',''),
               ('c2','contradiction','[\"m1\",\"m2\"]','rc2','open','2026-10-25T00:00:00+00:00','2099-01-01T00:00:00+00:00'),
               ('d1','duplicate','[\"m1\"]','rd','open','2026-10-26T00:00:00+00:00',''),
               ('u1','unverified','[\"m1\"]','ru','open','2026-10-27T00:00:00+00:00',''),
               ('o1','unverified','[\"m1\"]','ro','open','2026-10-01T00:00:00+00:00','2026-10-02T00:00:00+00:00'),
               ('e1','entity_canon','[\"/reset\",\"权重要点\"]','re','open','2026-10-28T00:00:00+00:00',''),
               ('e2','entity_canon','[\"X\",\"Y\"]','re2','open','2026-10-29T00:00:00+00:00','2026-10-02T00:00:00+00:00'),
               ('x1','duplicate','[\"m1\"]','已决','resolved','2026-10-30T00:00:00+00:00',''),
               ('f1','duplicate','[\"m1\"]','延后','open','2026-10-31T00:00:00+00:00','');
             UPDATE flags SET deferred_until='2099-01-01T00:00:00+00:00' WHERE id='f1';").unwrap();
    }

    async fn q(params: &[(&str, &str)]) -> serde_json::Value {
        let Json(v) = flags_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            axum::extract::Query(params.iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<std::collections::HashMap<_, _>>())).await;
        v
    }

    async fn q_as(params: &[(&str, &str)], h: axum::http::HeaderMap) -> serde_json::Value {
        let Json(v) = flags_api(h, axum::http::Uri::default(),
            axum::extract::Query(params.iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<std::collections::HashMap<_, _>>())).await;
        v
    }

    fn item<'a>(v: &'a serde_json::Value, id: &str) -> &'a serde_json::Value {
        v["items"].as_array().or_else(|| v.as_array()).unwrap().iter()
            .find(|r| r["id"] == serde_json::json!(id))
            .unwrap_or_else(|| panic!("{id} 须在响应中"))
    }

    /// 锚·四类别证据形态+类型化动作集+推荐（/H2 主锚）：
    /// contradiction 两侧 title+date+snippet、duplicate 并排、stale 结晶成员（superseded
    /// 标记）、entity_canon 实体名 kind=entity、默认类别零证据+通用三键+空推荐
    #[tokio::test]
    async fn fe_four_kinds_evidence_and_typed_actions() {
        let f = fx("kinds");
        seed(&f.dir);
        let v = q(&[("with_evidence", "1")]).await;
        let arr = v.as_array().unwrap();
        assert_eq!(arr.len(), 8, "open 未 defer 全量（resolved/defer 不入）: {v}");
        // contradiction：两侧并排 title+date+snippet（feed 同款 120 字截断形态）
        let c1 = item(&v, "c1");
        let ev = c1["evidence"].as_array().unwrap();
        assert_eq!(ev.len(), 2, "{c1}");
        assert_eq!(ev[0], serde_json::json!({"id": "m1", "title": "t1",
            "date": "2026-10-01", "snippet": "c1正文"}), "{c1}");
        assert_eq!(ev[1], serde_json::json!({"id": "m2", "title": "t2",
            "date": "2026-10-02", "snippet": "c2正文"}), "{c1}");
        assert_eq!(c1["actions"], serde_json::json!(["keep_newer", "keep_older", "keep_both", "defer"]), "{c1}");
        assert_eq!(c1["recommended"], serde_json::json!("keep_newer"), "{c1}");
        // duplicate：同族动作集+推荐 keep_newer（M4.1 形态）
        let d1 = item(&v, "d1");
        assert_eq!(d1["evidence"].as_array().unwrap().len(), 1, "{d1}");
        assert_eq!(d1["actions"], serde_json::json!(["keep_newer", "keep_older", "keep_both", "defer"]), "{d1}");
        assert_eq!(d1["recommended"], serde_json::json!("keep_newer"), "{d1}");
        // stale：结晶成员清单（m1 active / m2 superseded）+ archive_crystal 推荐
        let s1 = item(&v, "s1");
        let ev = s1["evidence"].as_array().unwrap();
        assert_eq!(ev.len(), 1, "{s1}");
        assert_eq!(ev[0]["crystal"], serde_json::json!("cr1"), "{s1}");
        assert_eq!(ev[0]["title"], serde_json::json!("结晶甲"), "{s1}");
        assert_eq!(ev[0]["members"], serde_json::json!([
            {"id": "m1", "title": "t1", "superseded": false},
            {"id": "m2", "title": "t2", "superseded": true}]), "{s1}");
        assert_eq!(s1["actions"], serde_json::json!(["archive_crystal", "keep_visible", "defer"]), "{s1}");
        assert_eq!(s1["recommended"], serde_json::json!("archive_crystal"), "{s1}");
        // entity_canon：实体名直出（id=title=名，kind=entity；斜杠名不剔除——名单完整性）
        let e1 = item(&v, "e1");
        assert_eq!(e1["evidence"], serde_json::json!([
            {"id": "/reset", "title": "/reset", "kind": "entity"},
            {"id": "权重要点", "title": "权重要点", "kind": "entity"}]), "{e1}");
        assert_eq!(e1["actions"], serde_json::json!(["merge", "no_change", "defer"]), "{e1}");
        assert_eq!(e1["recommended"], serde_json::json!("merge"), "{e1}");
        // 默认类别（unverified）：零证据+通用三键+空推荐（feed 默认分支同口径）
        let u1 = item(&v, "u1");
        assert_eq!(u1["evidence"], serde_json::json!([]), "{u1}");
        assert_eq!(u1["actions"], serde_json::json!(["keep_visible", "archive", "defer"]), "{u1}");
        assert_eq!(u1["recommended"], serde_json::json!(""), "{u1}");
    }

    /// 锚·到期信息与超期升级动作：过去 expires_at → overdue=true（默认类别补
    /// suggest_invalidate；canon 已含 no_change 不重复推入=CF-1）；未来 expires_at →
    /// overdue=false 无 no_change（倒计时取数）；空 expires_at → overdue=false
    #[tokio::test]
    async fn fe_overdue_and_expires_semantics() {
        let f = fx("overdue");
        seed(&f.dir);
        let v = q(&[("with_evidence", "1")]).await;
        // 超期·默认类别：suggest_invalidate 追加（recommended 空 → 不补 no_change）
        let o1 = item(&v, "o1");
        assert_eq!(o1["overdue"], serde_json::json!(true), "{o1}");
        assert_eq!(o1["expires_at"], serde_json::json!("2026-10-02T00:00:00+00:00"), "{o1}");
        assert_eq!(o1["actions"], serde_json::json!(
            ["keep_visible", "archive", "defer", "suggest_invalidate"]), "{o1}");
        // 超期·entity_canon：no_change 已在基础组，不重复（CF-1）
        let e2 = item(&v, "e2");
        assert_eq!(e2["overdue"], serde_json::json!(true), "{e2}");
        assert_eq!(e2["actions"], serde_json::json!(["merge", "no_change", "defer"]), "{e2}");
        // 未来到期：overdue=false，裁决组无 no_change（到期倒计时属 UI 展示层）
        let c2 = item(&v, "c2");
        assert_eq!(c2["overdue"], serde_json::json!(false), "{c2}");
        assert_eq!(c2["actions"], serde_json::json!(["keep_newer", "keep_older", "keep_both", "defer"]), "{c2}");
        // 空 expires_at：overdue=false
        assert_eq!(item(&v, "c1")["overdue"], serde_json::json!(false), "{v}");
    }

    /// 锚·with_evidence 与 with_total/分页组合：对象形状+计数不变；证据只挂页内行；
    /// offset 顺延后窗口行证据齐全
    #[tokio::test]
    async fn fe_combined_with_total_and_paging() {
        let f = fx("combo");
        seed(&f.dir);
        let v = q(&[("with_total", "1"), ("with_evidence", "1"), ("limit", "3")]).await;
        assert_eq!(v["total"], serde_json::json!(8), "{v}");
        assert_eq!(v["by_kind"], serde_json::json!({
            "contradiction": 2, "duplicate": 1, "entity_canon": 2, "stale": 1, "unverified": 2}), "{v}");
        let items = v["items"].as_array().unwrap();
        assert_eq!(items.len(), 3, "limit 窗口: {v}");
        for r in items {
            assert!(r.get("evidence").is_some(), "页内行带证据: {r}");
            assert!(r.get("actions").is_some() && r.get("recommended").is_some(), "{r}");
            assert!(r.get("overdue").is_some() && r.get("expires_at").is_some(), "{r}");
        }
        // offset 顺延：窗口行证据齐全（created_at DESC 第 4 行起 = d1/c2/s1）
        let v2 = q(&[("with_total", "1"), ("with_evidence", "1"), ("limit", "3"), ("offset", "3")]).await;
        let ids: Vec<&str> = v2["items"].as_array().unwrap().iter()
            .filter_map(|r| r["id"].as_str()).collect();
        assert_eq!(ids, vec!["d1", "c2", "s1"], "{ids:?}");
        assert_eq!(item(&v2, "d1")["evidence"].as_array().unwrap().len(), 1, "{v2}");
        assert_eq!(v2["total"], serde_json::json!(8), "total 不随页跳变: {v2}");
    }

    /// 锚·形状零回归：with_total 单用（无 with_evidence）→ items 不带
    /// evidence/actions/recommended/overdue/expires_at 任一新键（缺陷只在
    /// 显式开关下修复，既有消费方形状逐字节保留）
    #[tokio::test]
    async fn fe_without_evidence_no_new_keys() {
        let f = fx("nokeys");
        seed(&f.dir);
        let v = q(&[("with_total", "1")]).await;
        for r in v["items"].as_array().unwrap() {
            for k in ["evidence", "actions", "recommended", "overdue", "expires_at"] {
                assert!(r.get(k).is_none(), "with_total 单用不得带新键 {k}: {r}");
            }
        }
        // 纯数组形状同口径（kind 过滤走新管道时同样不带新键）
        let v2 = q(&[("kind", "duplicate")]).await;
        assert!(v2.is_array(), "{v2}");
        assert!(v2.as_array().unwrap().iter().all(|r| r.get("evidence").is_none()), "{v2}");
    }

    /// 锚·可达性×证据不泄漏（T5 同族）：身份 ia 仅 alpha——beta 引用行整行隐藏，
    /// 证据组装（逐行查 memories）不会为隐藏行构建/外泄 beta 记忆内容
    #[tokio::test]
    async fn fe_scope_reachability_no_evidence_leak() {
        let f = fx("scope");
        seed(&f.dir);
        // 补一枚 beta 引用 flag（m3∈beta）——整行隐藏口径锚
        Connection::open(f.dir.join("memory.db")).unwrap().execute(
            "INSERT INTO flags(id,kind,mem_ids,reason,status,created_at) VALUES
             ('b1','duplicate','[\"m3\"]','rb','open','2026-10-26T12:00:00+00:00')", []).unwrap();
        let v = q_as(&[("with_evidence", "1")], ida()).await;
        let arr = v.as_array().unwrap();
        assert!(!arr.iter().any(|r| r["id"] == serde_json::json!("b1")),
            "beta 引用行整行隐藏（证据面不开旁路）: {v}");
        // c1 引用全在 alpha：证据可见且内容与 root 直连一致
        let c1 = item(&v, "c1");
        assert_eq!(c1["evidence"].as_array().unwrap().len(), 2, "{c1}");
        assert_eq!(c1["evidence"][0]["snippet"], serde_json::json!("c1正文"), "{c1}");
    }
}

// ═══ ：wiki 页修订历史 + 回滚（复用 artifacts 版本链）═══
// 夹具照 r2_mem_fix_tests 模式（ST_HOME_TEST_LOCK 串行 + 临时 ST_HOME；data_file/mem_db
// 随钉定解析到测试目录，生产 data/ 零触碰）。生成走 wiki_write_with_rev（两个真实落盘点
// 的共调核心——快照钩子同源，且不依赖 LLM）；detail/回滚走真实 handler/core。
#[cfg(test)]
mod b14_wiki_rev_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;
    use tower::ServiceExt;

    /// 钉 ST_HOME → kernel.db + memory.db（artifacts 最小超集，conn.rs DDL 同构）
    fn fx(tag: &str) -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_b14wiki_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        Connection::open(dir.join("kernel.db")).unwrap()
            .execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;").unwrap();
        Connection::open(dir.join("memory.db")).unwrap().execute_batch(
            "CREATE TABLE IF NOT EXISTS artifacts(
               id TEXT, version INTEGER, title TEXT, kind TEXT, content_md TEXT,
               source_refs TEXT, created_at TEXT, updated_at TEXT, PRIMARY KEY(id,version));").unwrap();
        (lock, dir)
    }

    fn wiki_file(dir: &std::path::Path, entity: &str) -> std::path::PathBuf {
        dir.join("wiki").join(format!("{entity}.md"))
    }

    async fn detail(entity: &str) -> serde_json::Value {
        let mut q = std::collections::HashMap::new();
        q.insert("id".to_string(), format!("wiki:{entity}"));
        let Json(v) = artifact_detail_api(axum::extract::Query(q)).await;
        v
    }

    /// 规范条件1：首次生成（无旧文件）→ 无 artifacts 行；detail 返回 version:1/history:[]
    #[tokio::test]
    async fn b14_first_generation_no_snapshot_detail_v1_empty_history() {
        let (_g, dir) = fx("first");
        wiki_write_with_rev("实体甲", "首版正文").unwrap();
        assert!(wiki_file(&dir, "实体甲").exists(), "落盘行为保留");
        let n: i64 = mem_db().query_row(
            "SELECT COUNT(*) FROM artifacts WHERE id='wiki:实体甲'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "首生成无旧文件，不得产生快照行");
        let v = detail("实体甲").await;
        assert_eq!(v["version"], serde_json::json!(1), "{v}");
        assert_eq!(v["history"], serde_json::json!([]), "{v}");
        assert_eq!(v["content_md"], serde_json::json!("首版正文"),
            "主体行为保留：content 照旧来自活文件");
        assert_eq!(v["kind"], serde_json::json!("wiki"), "{v}");
    }

    /// 规范条件2：force 重生成（覆写）→ v1 快照存在且 content=旧全文；
    /// detail history=[v1]、version=2
    #[tokio::test]
    async fn b14_regen_snapshots_old_fulltext_detail_v2() {
        let (_g, dir) = fx("regen");
        std::fs::create_dir_all(dir.join("wiki")).unwrap();
        std::fs::write(wiki_file(&dir, "实体乙"), "旧全文A").unwrap();
        wiki_write_with_rev("实体乙", "新版B").unwrap();
        {
            let conn = mem_db();
            let (ver, content, kind, srefs): (i64, String, String, String) = conn.query_row(
                "SELECT version, content_md, kind, source_refs FROM artifacts WHERE id='wiki:实体乙'",
                [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap();
            assert_eq!(ver, 1, "首张快照 v1");
            assert_eq!(content, "旧全文A", "快照=覆写前旧全文");
            assert_eq!(kind, "wiki_rev", "{kind}");
            assert_eq!(srefs, r#"["data/wiki/实体乙.md"]"#, "source_refs 数组序列化口径: {srefs}");
        }
        let v = detail("实体乙").await;
        assert_eq!(v["version"], serde_json::json!(2), "活文件=第 2 版: {v}");
        let h = v["history"].as_array().unwrap();
        assert_eq!(h.len(), 1, "{v}");
        assert_eq!(h[0]["version"], serde_json::json!(1));
        assert_eq!(h[0]["content_md"], serde_json::json!("旧全文A"));
        assert_eq!(h[0]["size"], serde_json::json!("旧全文A".len()), "size=字节数");
        assert!(!h[0]["created_at"].as_str().unwrap_or_default().is_empty(),
            "history 行带 created_at");
    }

    /// 规范条件3：再 force → v2 快照（内容=第一次覆写产物）；history=[v1,v2]、version=3
    #[tokio::test]
    async fn b14_second_regen_history_two_rows() {
        let (_g, dir) = fx("regen2");
        std::fs::create_dir_all(dir.join("wiki")).unwrap();
        std::fs::write(wiki_file(&dir, "实体丙"), "旧全文A").unwrap();
        wiki_write_with_rev("实体丙", "新版B").unwrap();
        wiki_write_with_rev("实体丙", "新版C").unwrap();
        let v = detail("实体丙").await;
        let h = v["history"].as_array().unwrap();
        assert_eq!(h.len(), 2, "{v}");
        assert_eq!(h[0]["version"], serde_json::json!(1));
        assert_eq!(h[0]["content_md"], serde_json::json!("旧全文A"));
        assert_eq!(h[1]["version"], serde_json::json!(2));
        assert_eq!(h[1]["content_md"], serde_json::json!("新版B"), "第二次覆写快照的是第一次产物");
        assert_eq!(v["version"], serde_json::json!(3), "{v}");
        assert_eq!(v["content_md"], serde_json::json!("新版C"), "活文件始终是最新生成");
    }

    /// 规范条件4：回滚到 v1 → 活文件内容==v1 内容、新增 v3 快照（回滚前内容）；detail version=4
    #[tokio::test]
    async fn b14_rollback_to_v1_restores_and_snapshots_current() {
        let (_g, dir) = fx("rb");
        std::fs::create_dir_all(dir.join("wiki")).unwrap();
        std::fs::write(wiki_file(&dir, "实体丁"), "旧全文A").unwrap();
        wiki_write_with_rev("实体丁", "新版B").unwrap();
        wiki_write_with_rev("实体丁", "新版C").unwrap();
        let r = wiki_rollback_core("实体丁", 1).unwrap();
        assert_eq!(r["ok"], serde_json::json!(true), "{r}");
        assert_eq!(r["entity"], serde_json::json!("实体丁"), "{r}");
        assert_eq!(r["restored_version"], serde_json::json!(1), "{r}");
        assert_eq!(r["new_snapshot_version"], serde_json::json!(3), "回滚留痕=新 max+1: {r}");
        assert_eq!(std::fs::read_to_string(wiki_file(&dir, "实体丁")).unwrap(), "旧全文A",
            "活文件内容==v1 内容");
        let v = detail("实体丁").await;
        assert_eq!(v["version"], serde_json::json!(4), "{v}");
        let h = v["history"].as_array().unwrap();
        assert_eq!(h.len(), 3, "{v}");
        assert_eq!(h[2]["version"], serde_json::json!(3));
        assert_eq!(h[2]["content_md"], serde_json::json!("新版C"), "v3 快照=回滚前活文（状态不丢）");
    }

    /// 规范条件5：回滚越界 version → 400（handler 层 oneshot 取真实状态码）；
    /// core 层越界/无快照 Err 中文原因
    #[tokio::test]
    async fn b14_rollback_out_of_range_400() {
        let (_g, dir) = fx("rb400");
        std::fs::create_dir_all(dir.join("wiki")).unwrap();
        std::fs::write(wiki_file(&dir, "实体戊"), "旧全文").unwrap();
        wiki_write_with_rev("实体戊", "新版").unwrap();
        // core 层：越界 Err（上界外与 0）
        let e = wiki_rollback_core("实体戊", 9).unwrap_err();
        assert!(e.contains("越界"), "{e}");
        let e0 = wiki_rollback_core("实体戊", 0).unwrap_err();
        assert!(e0.contains("越界"), "{e0}");
        // core 层：无快照页 Err
        let e2 = wiki_rollback_core("无快照页", 1).unwrap_err();
        assert!(e2.contains("无修订快照"), "{e2}");
        // core 层：entity 形状校验（路径符号拒，与 wiki_gen_api 同口径）
        assert!(wiki_rollback_core("../逃逸", 1).is_err());
        // handler 层：越界 → 400 + 中文原因
        let app = axum::Router::new().route("/api/wiki_rollback",
            axum::routing::post(wiki_rollback_api));
        let resp = app.clone().oneshot(axum::http::Request::builder()
            .method("POST").uri("/api/wiki_rollback")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(
                r#"{"entity":"实体戊","version":99}"#.to_string())).unwrap()).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::BAD_REQUEST);
        let v: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(v["ok"], serde_json::json!(false), "{v}");
        assert!(v["error"].as_str().unwrap_or_default().contains("越界"), "{v}");
        // handler 层：version 缺失/非整数 → 400
        let resp2 = app.clone().oneshot(axum::http::Request::builder()
            .method("POST").uri("/api/wiki_rollback")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(r#"{"entity":"实体戊"}"#.to_string())).unwrap()).await.unwrap();
        assert_eq!(resp2.status(), axum::http::StatusCode::BAD_REQUEST);
        // handler 层：合法回滚 200 锚（oneshot 过 Router，真实状态码）
        let resp3 = app.oneshot(axum::http::Request::builder()
            .method("POST").uri("/api/wiki_rollback")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(
                r#"{"entity":"实体戊","version":1}"#.to_string())).unwrap()).await.unwrap();
        assert_eq!(resp3.status(), axum::http::StatusCode::OK, "合法回滚 200");
        let v3: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(resp3.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(v3["ok"], serde_json::json!(true), "{v3}");
        assert_eq!(v3["restored_version"], serde_json::json!(1), "{v3}");
        assert_eq!(v3["new_snapshot_version"], serde_json::json!(2), "{v3}");
        assert_eq!(std::fs::read_to_string(wiki_file(&dir, "实体戊")).unwrap(), "旧全文",
            "活文件已写回 v1 内容");
    }

    /// 设计：幂等缓存秒回路径（!force 且文件存在）不触发快照——
    /// wiki_generate 缓存命中路径零快照行（该路径不进落盘函数）
    #[test]
    fn b14_wiki_generate_cache_hit_no_snapshot() {
        let (_g, dir) = fx("cache");
        std::fs::create_dir_all(dir.join("wiki")).unwrap();
        std::fs::write(wiki_file(&dir, "缓存页"), "缓存正文").unwrap();
        let r = crate::agent::wiki_generate("缓存页", false);
        assert_eq!(r["cached"], serde_json::json!(true), "{r}");
        let n: i64 = mem_db().query_row(
            "SELECT COUNT(*) FROM artifacts WHERE id='wiki:缓存页'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "幂等缓存秒回路径不得触发快照");
    }
}

// ═══ GUI 卡死claims_check 异步任务面（内存句柄+进度快照+失败语义）═══
#[cfg(test)]
mod claims_task_registry_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 夹具：钉 ST_HOME → 双库最小超集（related.rs claims_async_pipeline_tests:claims_fx
    /// 同款口径独立副本——跨模块测试夹具不互相依赖）；无模型环境 embed 降级空向量、
    /// hits 空——本域锚任务生命周期/淘汰/not_found 语义，非召回质量。
    fn fx(tag: &str) -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_claimstask_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        Connection::open(dir.join("kernel.db")).unwrap().execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;
             CREATE TABLE IF NOT EXISTS memories(
               id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL, labels TEXT, status TEXT, vector BLOB,
               origin TEXT NOT NULL DEFAULT 'python', space_id TEXT NOT NULL DEFAULT 'default',
               rev INTEGER DEFAULT 1, source_ref TEXT);").unwrap();
        Connection::open(dir.join("memory.db")).unwrap().execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;
             CREATE TABLE IF NOT EXISTS memories(
               id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL DEFAULT 0.5, labels TEXT DEFAULT '', source_ref TEXT DEFAULT '',
               created_at TEXT DEFAULT '', status TEXT DEFAULT 'active', supersedes TEXT DEFAULT '',
               owner TEXT DEFAULT 'shared', is_latest INTEGER DEFAULT 1,
               claim_status TEXT DEFAULT 'asserted', valid_to TEXT DEFAULT '',
               space_id TEXT DEFAULT 'default');
             CREATE TABLE IF NOT EXISTS links(
               src TEXT, dst TEXT, relation TEXT, status TEXT DEFAULT 'active');").unwrap();
        (lock, dir)
    }

    /// 等任务离开 running（watcher 是 tokio 后台任务：current_thread 测试轮 sleep 让出，
    /// spawn_blocking 完成后 watcher 落终态）；超时兜底返回末次快照供断言报错可见。
    async fn wait_terminal(id: &str) -> serde_json::Value {
        for _ in 0..300 {
            let v = claims_task_snapshot(id);
            if v["status"] != "running" { return v; }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        claims_task_snapshot(id)
    }

    /// 生命周期：spawn→终态 done + 快照形状（stage/done/total/elapsed_ms/result=句级管道
    /// 响应）；not_found 语义：未知 id=明确错误（进程重启/淘汰后同形态，可重试）。
    #[tokio::test]
    async fn task_lifecycle_done_result_and_not_found() {
        let (_g, _dir) = fx("life");
        let text = "这句足有六个字了。第二句也有六个字。".to_string();
        let total = split_sentences(&text).len();
        assert_eq!(total, 2, "样例须拆出两句");
        let id = claims_task_spawn(text, false, None);
        assert!(!id.is_empty(), "须返回任务句柄 id");
        let v = wait_terminal(&id).await;
        assert_eq!(v["status"], "done", "{v}");
        assert_eq!(v["stage"], "done", "{v}");
        assert_eq!(v["done"], serde_json::json!(total), "{v}");
        assert_eq!(v["total"], serde_json::json!(total), "{v}");
        assert!(v["elapsed_ms"].is_u64(), "须带已耗时: {v}");
        assert!(v["result"].get("sentences").is_some() && v["result"]["verdict"].is_string(),
            "result 须为句级管道响应形状: {v}");
        // not_found：未知 id——票第 5 条「任务查无（重启后）返回明确错误」
        let nf = claims_task_snapshot("no-such-id");
        assert_eq!(nf["ok"], serde_json::json!(false), "{nf}");
        assert_eq!(nf["status"], "not_found", "{nf}");
        assert!(nf["error"].as_str().unwrap_or_default().contains("内存"), "错误文案注明内存语义: {nf}");
    }

    /// 容量淘汰：逐个灌满 CAP 个【已完结】任务后再入册——最旧已完结被淘汰为 not_found，
    /// 最新任务完好（淘汰优先级：已完结先于 running）；失败落账形态（status=failed+error）
    /// 经直改 inner 模拟 watcher 失败分支验证（不真造 panic 污染进程）。
    #[tokio::test]
    async fn task_cap_evicts_oldest_finished_and_failed_shape() {
        let (_g, _dir) = fx("cap");
        let mut ids = vec![];
        for _ in 0..CLAIMS_TASK_CAP {
            let id = claims_task_spawn("这句足有六个字了。".into(), false, None);
            let _ = wait_terminal(&id).await;   // 逐个落终态再灌下一个（淘汰断言确定性）
            ids.push(id);
        }
        let newest = claims_task_spawn("这句足有六个字了。".into(), false, None);
        let _ = wait_terminal(&newest).await;
        assert_eq!(claims_task_snapshot(&ids[0])["status"], "not_found",
            "超限入册须淘汰最旧已完结任务");
        assert_eq!(claims_task_snapshot(&newest)["status"], "done", "最新任务须完好");
        // 失败落账：快照带 status=failed + 明确 error 文案（票第 5 条「LLM 失败/任务异常明确报错」；
        // 单句 LLM 失败不失败任务已在 related.rs core_llm_failure_none_keeps_task_semantics 锚定）
        let f = claims_task_spawn("这句足有六个字了。".into(), false, None);
        {
            let q = claims_tasks().lock().unwrap_or_else(|e| e.into_inner());
            let t = q.iter().find(|t| t.id == f).expect("任务在册");
            let mut g = t.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.status = "failed".into();
            g.error = Some("核查任务线程异常: 模拟 JoinError".into());
        }
        let fv = claims_task_snapshot(&f);
        assert_eq!(fv["status"], "failed", "{fv}");
        assert!(fv["error"].as_str().unwrap_or_default().contains("核查任务线程异常"), "{fv}");
    }
}

// ═══ CF-1：entity_merge_apply/restore 成功后入队 entities_rebuild ═══
// 对齐 adjudicate evt_apply CF-1 先例：COMMIT 后 queue_conn+queue_add_insert 入队，
// 失败不回滚主操作（warn 留痕待周期任务兜底）。两测各钉一条：apply/restore 成功后
// jobs 表必须出现 kind='entities_rebuild' 入队行——派生 entities/cooccur 不再等下次偶然重建。
#[cfg(test)]
mod cf1_merge_rebuild_queue_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 钉 ST_HOME + kernel.db（entity_merge_plans + kg 四表 + 派生 entities/cooccur
    /// 最小超集；jobs 表由 queue_conn 自建）。返回 (锁守卫, 目录, 计划 id)。
    fn fx(tag: &str, from: &str, to: &str) -> (std::sync::MutexGuard<'static, ()>, String, String) {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_cf1merge_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        let conn = Connection::open(dir.join("kernel.db")).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;
             CREATE TABLE entity_merge_plans(plan_id TEXT PRIMARY KEY, from_name TEXT, to_name TEXT,
               status TEXT NOT NULL DEFAULT 'pending', journal TEXT NOT NULL DEFAULT '',
               created_at TEXT NOT NULL DEFAULT '', expires_at TEXT NOT NULL DEFAULT '',
               applied_result TEXT NOT NULL DEFAULT '');
             CREATE TABLE kg_entities(name TEXT PRIMARY KEY, space_id TEXT NOT NULL DEFAULT 'default',
               archived INTEGER NOT NULL DEFAULT 0, merged_into TEXT NOT NULL DEFAULT '');
             CREATE TABLE kg_relations(a TEXT, b TEXT, type TEXT, source TEXT, weight REAL,
               PRIMARY KEY(a,b,type,source));
             CREATE TABLE entities(name TEXT PRIMARY KEY, count INTEGER,
               space_id TEXT NOT NULL DEFAULT 'default');
             CREATE TABLE cooccur(a TEXT, b TEXT, n INTEGER, space_id TEXT NOT NULL DEFAULT 'default',
               PRIMARY KEY(a,b));").unwrap();
        // 种子：from 邻接行（关系/派生/共现各≥1）让 merge 真重定向、restore 真回写
        conn.execute("INSERT INTO kg_entities(name) VALUES(?),(?)",
            rusqlite::params![from, to]).unwrap();
        conn.execute("INSERT INTO kg_relations VALUES(?,?,'相关','test',1.0)",
            rusqlite::params![from, to]).unwrap();
        conn.execute("INSERT INTO entities(name,count) VALUES(?,3)",
            rusqlite::params![from]).unwrap();
        conn.execute("INSERT INTO cooccur VALUES(?,?,2,'default')",
            rusqlite::params![from, to]).unwrap();
        // 造 pending 计划：journal.before 用 governance:snapshot 真算（与 apply 端
        // 快照比对必然一致——生产 preview 同款生成方式）
        let before = governance::snapshot(&conn, from, to).unwrap();
        let plan_id = format!("merge_cf1_{}", &uuid_v4()[..10]);
        let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S+00:00").to_string();
        let expires = (chrono::Utc::now() + chrono::Duration::days(7))
            .format("%Y-%m-%dT%H:%M:%S+00:00").to_string();
        conn.execute("INSERT INTO entity_merge_plans(plan_id,from_name,to_name,status,created_at,expires_at,journal) \
                      VALUES(?,? ,?,'pending',?,?,?)",
            rusqlite::params![plan_id, from, to, now, expires,
                serde_json::json!({"before": before}).to_string()]).unwrap();
        (lock, dir.to_str().unwrap().to_string(), plan_id)
    }

    fn rebuild_jobs(db: &str) -> i64 {
        Connection::open(db).unwrap()
            .query_row("SELECT COUNT(*) FROM jobs WHERE kind='entities_rebuild' AND status='queued'",
                [], |r| r.get(0)).unwrap()
    }

    /// apply 成功 → jobs 表出现 entities_rebuild 入队行（派生层重建不再靠偶然）
    #[tokio::test]
    async fn cf1_merge_apply_enqueues_entities_rebuild() {
        let (_g, dir, plan_id) = fx("apply", "实体甲", "实体乙");
        let db = format!("{dir}/kernel.db");
        let Json(r) = entity_merge_apply_api(Json(serde_json::json!({"plan_id": plan_id}))).await;
        assert_eq!(r["ok"], serde_json::json!(true), "合并执行须成功: {r}");
        assert_eq!(r["already"], serde_json::json!(false), "须真实执行非幂等重放: {r}");
        assert_eq!(rebuild_jobs(&db), 1,
            "apply 成功后 jobs 表须出现一条 entities_rebuild 入队行: {r}");
        // 幂等重放（already=true）不重复入队——原 apply 已入队过
        let Json(r2) = entity_merge_apply_api(Json(serde_json::json!({"plan_id": plan_id}))).await;
        assert_eq!(r2["already"], serde_json::json!(true), "重放须命中 already: {r2}");
        assert_eq!(rebuild_jobs(&db), 1, "already 重放不得重复入队: {r2}");
    }

    /// restore 成功 → jobs 表再添一条 entities_rebuild 入队行（kg/entities/cooccur
    /// 回写后派生层同样刷新，图谱页不停留合并后状态）
    #[tokio::test]
    async fn cf1_merge_restore_enqueues_entities_rebuild() {
        let (_g, dir, plan_id) = fx("restore", "实体丙", "实体丁");
        let db = format!("{dir}/kernel.db");
        let Json(r) = entity_merge_apply_api(Json(serde_json::json!({"plan_id": plan_id}))).await;
        assert_eq!(r["ok"], serde_json::json!(true), "前置合并执行须成功: {r}");
        let n_after_apply = rebuild_jobs(&db);
        assert_eq!(n_after_apply, 1, "前置 apply 自身入队 1 条: {r}");
        let Json(r2) = entity_merge_restore_api(Json(serde_json::json!({"plan_id": plan_id}))).await;
        assert_eq!(r2["ok"], serde_json::json!(true), "恢复须成功: {r2}");
        assert_eq!(rebuild_jobs(&db), 2,
            "restore 成功后 jobs 表须再添一条 entities_rebuild 入队行: {r2}");
        // 幂等重放（已 restored）不再入队
        let Json(r3) = entity_merge_restore_api(Json(serde_json::json!({"plan_id": plan_id}))).await;
        assert_eq!(r3["ok"], serde_json::json!(true), "重放恢复须幂等成功: {r3}");
        assert_eq!(rebuild_jobs(&db), 2, "已 restored 重放不得重复入队: {r3}");
    }
}

// ═══ （查询调用方归因）：/api/query_stats 统计端点测试 ═══
#[cfg(test)]
mod u3_query_stats_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 夹具：钉 ST_HOME + kernel.db query_log 全列最小表（对齐 log_search_hits 自愈后
    /// 生产列集）+ 指定行集。RAII 守卫（G4Fx 同款）：持锁到测试结束，Drop 时删临时
    /// 目录；ST_HOME 粘性口径——不 remove_var，防并行测试窗口撕裂。
    struct U3Fx { _g: std::sync::MutexGuard<'static, ()>, dir: std::path::PathBuf }
    impl Drop for U3Fx {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dir); }
    }
    fn fx(tag: &str, rows: &[(&str, &str, &str)]) -> U3Fx {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_u3qs_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        let c = Connection::open(dir.join("kernel.db")).unwrap();
        c.execute_batch(
            "CREATE TABLE query_log(
               id INTEGER PRIMARY KEY AUTOINCREMENT, ts TEXT, query TEXT DEFAULT '',
               user TEXT DEFAULT '', top1_file TEXT DEFAULT '', top1_type TEXT DEFAULT '',
               top_ids TEXT DEFAULT '', kind TEXT DEFAULT '', query_id TEXT DEFAULT '');").unwrap();
        for (ts, user, kind) in rows {
            c.execute("INSERT INTO query_log(ts,user,kind) VALUES(?,?,?)",
                rusqlite::params![ts, user, kind]).unwrap();
        }
        U3Fx { _g: lock, dir }
    }

    /// days 解析：缺省 30 / 非法回落 30 / 钳制 1..=365
    #[test]
    fn u3_days_parse_clamp() {
        assert_eq!(query_stats_days(None), 30, "缺省 30");
        assert_eq!(query_stats_days(Some("")), 30, "空串非法回落 30");
        assert_eq!(query_stats_days(Some("abc")), 30, "非数字非法回落 30");
        assert_eq!(query_stats_days(Some("0")), 1, "0 下钳 1");
        assert_eq!(query_stats_days(Some("-5")), 1, "负数下钳 1");
        assert_eq!(query_stats_days(Some("9999")), 365, "上钳 365");
        assert_eq!(query_stats_days(Some("7")), 7, "合法值原样");
    }

    /// 聚合核心：total / by_user（n 降序+并列 key 升序，历史空串行原样进 by_user）/
    /// by_week（周一锚+升序）/ by_kind（n 降序）；窗口外行不计。
    /// 日期锚（实测历法）：与 均为周一；/03 落同一周
    ///
    #[test]
    fn u3_core_aggregates_week_user_kind() {
        let _g = fx("agg", &[
            ("2026-11-23T08:00:00+00:00", "owner", "memory"),
            ("2026-11-23T09:00:00+00:00", "owner", "memory"),
            ("2026-11-30T10:00:00+00:00", "owner", "all"),
            ("2026-12-02T10:00:00+00:00", "bob", "chunk"),
            ("2026-12-02T11:00:00+00:00", "bob", "chunk"),
            ("2026-12-03T08:00:00+00:00", "", "chunk"),           // 历史空串行原样保留
            ("2026-12-03T09:00:00+00:00", "hook:UserPromptSubmit:zcode", "all"),
            ("2019-01-01T00:00:00+00:00", "远古行", "memory"),     // 窗口外不计
        ]);
        // days=365：2026 行全在窗内、2019 行窗外（长稳锚——不随测试运行日期漂移）
        let v = query_stats_core(365);
        assert_eq!(v["days"], serde_json::json!(365));
        assert_eq!(v["total"], serde_json::json!(7), "窗口外远古行不计: {v}");
        let by_user: Vec<(String, i64)> = v["by_user"].as_array().unwrap().iter()
            .map(|r| (r["user"].as_str().unwrap().to_string(), r["n"].as_i64().unwrap())).collect();
        assert_eq!(by_user, vec![
            ("owner".to_string(), 3), ("bob".to_string(), 2),
            ("".to_string(), 1), ("hook:UserPromptSubmit:zcode".to_string(), 1)],
            "by_user n 降序、并列按 user 升序、空串历史行原样保留: {by_user:?}");
        let by_week: Vec<(String, i64)> = v["by_week"].as_array().unwrap().iter()
            .map(|r| (r["week"].as_str().unwrap().to_string(), r["n"].as_i64().unwrap())).collect();
        assert_eq!(by_week, vec![
            ("2026-11-23".to_string(), 2), ("2026-11-30".to_string(), 5)],
            "周锚回退周一且按周升序（12-02/03 与 11-30 同周并周）: {by_week:?}");
        let by_kind: Vec<(String, i64)> = v["by_kind"].as_array().unwrap().iter()
            .map(|r| (r["kind"].as_str().unwrap().to_string(), r["n"].as_i64().unwrap())).collect();
        assert_eq!(by_kind, vec![
            ("chunk".to_string(), 3), ("all".to_string(), 2), ("memory".to_string(), 2)],
            "by_kind n 降序、并列按 kind 升序: {by_kind:?}");
    }

    /// 端点装配：days=400 → 钳 365 且随响应回显；spawn_blocking 路径形状完整
    #[tokio::test]
    async fn u3_api_handler_days_clamp_and_shape() {
        let _g = fx("api", &[
            ("2026-12-01T08:00:00+00:00", "owner", "memory"),
            ("2026-12-02T08:00:00+00:00", "bob", "chunk"),
        ]);
        let q: std::collections::HashMap<String, String> =
            [("days".to_string(), "400".to_string())].into_iter().collect();
        let Json(v) = query_stats_api(axum::extract::Query(q)).await;
        assert_eq!(v["days"], serde_json::json!(365), "上钳 365 且回显: {v}");
        assert_eq!(v["total"], serde_json::json!(2), "{v}");
        for k in ["by_user", "by_week", "by_kind"] {
            assert!(v[k].as_array().is_some(), "聚合键 {k} 须为数组: {v}");
        }
    }
}

#[cfg(test)]
mod dup_cluster_http_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;
    use tower::ServiceExt;

    struct DcEnv {
        _g: std::sync::MutexGuard<'static, ()>,
        dir: std::path::PathBuf,
        prev_st: Option<std::ffi::OsString>,
        prev_home: Option<std::ffi::OsString>,
    }

    impl Drop for DcEnv {
        fn drop(&mut self) {
            match &self.prev_st {
                Some(v) => std::env::set_var("ST_HOME", v),
                None => std::env::remove_var("ST_HOME"),
            }
            match &self.prev_home {
                Some(v) => std::env::set_var("HOME", v),
                None => std::env::remove_var("HOME"),
            }
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn fx(tag: &str) -> DcEnv {
        let g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_dchttp_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        let prev_st = std::env::var_os("ST_HOME");
        let prev_home = std::env::var_os("HOME");
        std::env::set_var("ST_HOME", &dir);
        std::env::set_var("HOME", &dir);

        let conn = Connection::open(dir.join("memory.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE memories(
               id TEXT PRIMARY KEY, title TEXT DEFAULT '', content TEXT DEFAULT '',
               type TEXT DEFAULT 'fact', importance REAL DEFAULT 0.5, created_at TEXT DEFAULT '2026-11-01',
               status TEXT DEFAULT 'active', is_latest INTEGER DEFAULT 1, supersedes TEXT DEFAULT '',
               relation TEXT DEFAULT '', space_id TEXT DEFAULT 'default');
             CREATE TABLE flags(
               id TEXT PRIMARY KEY, kind TEXT, mem_ids TEXT, reason TEXT,
               status TEXT DEFAULT 'open', created_at TEXT, expires_at TEXT DEFAULT '',
               deferred_until TEXT DEFAULT '');
             CREATE TABLE audit_log(
               ts TEXT, user TEXT, action TEXT, target_id TEXT, details TEXT);",
        )
        .unwrap();
        let future_exp = (chrono::Utc::now() + chrono::Duration::days(30)).to_rfc3339();
        conn.execute_batch(
            &format!(
                "INSERT INTO memories(id,title,content,space_id) VALUES
                   ('m1','中心A','正文1','alpha'),
                   ('m2','旁支B','正文2','alpha'),
                   ('m3','旁支C','正文3','alpha'),
                   ('b1','他域D','正文4','beta');
                 INSERT INTO flags(id,kind,mem_ids,reason,status,created_at,expires_at) VALUES
                   ('f1','duplicate','[\"m1\",\"m2\"]','疑似重复（相似度 0.91）','open','2026-12-01T00:00:00+00:00','{future_exp}'),
                   ('f2','duplicate','[\"m1\",\"m3\"]','疑似重复（相似度 0.90）','open','2026-12-01T01:00:00+00:00','{future_exp}'),
                   ('fb','duplicate','[\"m1\",\"b1\"]','疑似重复（相似度 0.91）','open','2026-12-01T02:00:00+00:00','{future_exp}');"
            ),
        )
        .unwrap();
        std::fs::write(
            dir.join("remote_access.json"),
            r#"{"enabled":true,"users":{"ia":{"key":"k_dca","role":"editor","spaces":["alpha"],"enabled":true}}}"#,
        )
        .unwrap();
        DcEnv {
            _g: g,
            dir,
            prev_st,
            prev_home,
        }
    }

    async fn post_cluster(
        app: axum::Router,
        body: serde_json::Value,
        key: Option<&str>,
    ) -> (axum::http::StatusCode, serde_json::Value) {
        let mut req = axum::http::Request::builder()
            .method("POST")
            .uri("/api/v2/review/duplicate_clusters/act")
            .header("content-type", "application/json");
        if let Some(k) = key {
            req = req.header("x-shutong-key", k);
        }
        let resp = app
            .oneshot(req.body(axum::body::Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let st = resp.status();
        let v = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        (st, v)
    }

    #[tokio::test]
    async fn duplicate_clusters_http_preview_conflict_apply_and_scope_403() {
        let _env = fx("flow");

        // 1) scope=alpha 读簇：隐藏跨越到 beta 的 fb，仅聚合 f1+f2
        let mut hdr = axum::http::HeaderMap::new();
        hdr.insert("x-shutong-key", axum::http::HeaderValue::from_static("k_dca"));
        let Json(cl_alpha) = review_duplicate_clusters_api(
            hdr,
            axum::http::Uri::default(),
            axum::extract::Query(std::collections::HashMap::new()),
        )
        .await;
        assert_eq!(cl_alpha["cluster_count"], serde_json::json!(1), "{cl_alpha}");
        assert_eq!(cl_alpha["clustered_flags"], serde_json::json!(2), "{cl_alpha}");

        let router = || {
            axum::Router::new().route(
                "/api/v2/review/duplicate_clusters/act",
                axum::routing::post(review_duplicate_cluster_act_api),
            )
        };

        // 2) alpha 用户写涉 beta 的 fb → 403
        let (st403, v403) = post_cluster(
            router(),
            serde_json::json!({"flag_ids": ["f1", "fb"], "action": "keep_both"}),
            Some("k_dca"),
        )
        .await;
        assert_eq!(st403, axum::http::StatusCode::FORBIDDEN, "{v403}");

        // 3) 非法动作 → 400
        let (st400, v400) = post_cluster(
            router(),
            serde_json::json!({"flag_ids": ["f1", "f2"], "action": "bogus"}),
            None,
        )
        .await;
        assert_eq!(st400, axum::http::StatusCode::BAD_REQUEST, "{v400}");

        // 4) 预览 (202) → 错票 (409) → 确认应用 (200)
        let (st202, pv) = post_cluster(
            router(),
            serde_json::json!({"flag_ids": ["f1", "f2"], "action": "keep_both", "hub_id": "m1"}),
            Some("k_dca"),
        )
        .await;
        assert_eq!(st202, axum::http::StatusCode::ACCEPTED, "{pv}");
        let pid = pv["plan_id"].as_str().unwrap().to_string();

        let (st409, v409) = post_cluster(
            router(),
            serde_json::json!({
                "flag_ids": ["f1", "f2"],
                "action": "keep_both",
                "hub_id": "m1",
                "confirm_plan_id": "cplan-stale"
            }),
            Some("k_dca"),
        )
        .await;
        assert_eq!(st409, axum::http::StatusCode::CONFLICT, "{v409}");

        let (st200, ap) = post_cluster(
            router(),
            serde_json::json!({
                "flag_ids": ["f1", "f2"],
                "action": "keep_both",
                "hub_id": "m1",
                "confirm_plan_id": pid
            }),
            Some("k_dca"),
        )
        .await;
        assert_eq!(st200, axum::http::StatusCode::OK, "{ap}");
        assert_eq!(ap["resolved_flags"], serde_json::json!(2));

        // 5) root 查询全库：仅剩 fb 一条孤旗（min_flags=2 时不再有簇）
        let Json(cl_root) = review_duplicate_clusters_api(
            axum::http::HeaderMap::new(),
            axum::http::Uri::default(),
            axum::extract::Query(std::collections::HashMap::new()),
        )
        .await;
        assert_eq!(cl_root["cluster_count"], serde_json::json!(0), "{cl_root}");
        assert_eq!(cl_root["total_duplicate_flags"], serde_json::json!(1), "{cl_root}");
    }

    #[tokio::test]
    async fn claim_review_corroborated_accepts_optional_grounding_while_asserted_requires_it() {
        let env = fx("claim_corr");
        mem_db()
            .execute_batch(
                "ALTER TABLE memories ADD COLUMN claim_status TEXT DEFAULT 'unverified';
                 ALTER TABLE memories ADD COLUMN last_confirmed TEXT DEFAULT '';
                 ALTER TABLE memories ADD COLUMN source_grounding TEXT DEFAULT '';
                 INSERT INTO memories(id,title,content,space_id) VALUES('mc1','标题','正文','default');",
            )
            .unwrap();
        let _ = &env;

        // 1) asserted 空依据必须拒绝（/ 红线不变）
        let Json(rej) = claim_review_api(Json(serde_json::json!({
            "id": "mc1",
            "status": "asserted",
            "grounding": "   "
        })))
        .await;
        assert_eq!(rej["ok"], serde_json::json!(false), "{rej}");

        // 2) corroborated 可带或不带依据
        let Json(ok_no_g) = claim_review_api(Json(serde_json::json!({
            "id": "mc1",
            "status": "corroborated"
        })))
        .await;
        assert_eq!(ok_no_g["ok"], serde_json::json!(true), "{ok_no_g}");
        assert_eq!(ok_no_g["claim_status"], serde_json::json!("corroborated"));

        let Json(ok_with_g) = claim_review_api(Json(serde_json::json!({
            "id": "mc1",
            "status": "corroborated",
            "grounding": "独立来源 docA+docB 印证"
        })))
        .await;
        assert_eq!(ok_with_g["ok"], serde_json::json!(true), "{ok_with_g}");
        let (cs, sg): (String, String) = mem_db()
            .query_row(
                "SELECT claim_status, source_grounding FROM memories WHERE id='mc1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(cs, "corroborated");
        assert_eq!(sg, "独立来源 docA+docB 印证");
    }
}

// ═══ （EXP 票包 ）：批量分类器与只读演练接口 ═══
// P0 演练工具：量「分类吻合率」。核心函数 classify_notes 由 （新语料出口）与
// （存量回填）复用。本接口零写入：不落账本、不建不改类型（模型用量照常记账）。

/// 类型闭集（方案 3.1：7 类，不新增；业务口径与规则归 fact）
pub(crate) const CLASSIFY_TYPES: [&str; 7] = ["fact", "decision", "lesson", "procedure", "preference", "plan", "context"];
/// 每批条数
pub(crate) const CLASSIFY_BATCH: usize = 25;
/// 归一门槛：闭集内且置信度 ≥ 门槛才采信，否则 note
pub(crate) const CLASSIFY_CONF_MIN: f32 = 0.7;
/// 演练接口单次上限
pub(crate) const CLASSIFY_DRY_RUN_MAX: usize = 500;
/// 每条正文按字符截断的上限（避免个别超长记忆撑爆一批）
pub(crate) const CLASSIFY_CONTENT_MAX: usize = 2000;
/// 允许模型返回不确定，避免对缺少证据的样本强行分类。
pub(crate) const CLASSIFY_APPLY_CONF_MIN: f32 = 0.9;

#[derive(Debug, Clone)]
pub(crate) struct ClassifyItem {
    pub id: String,
    /// 模型给的类型（小写归一；闭集外的原样保留供统计混淆；调用失败为空）
    pub raw_type: String,
    pub confidence: f32,
    /// 所在批调用失败
    pub failed: bool,
    /// 模型选的服务模块（传了模块清单才有值；不在清单里的一律空串）
    pub module: String,
}

pub(crate) struct ClassifyOutcome {
    pub items: Vec<ClassifyItem>,
    pub batches: usize,
    pub failed_batches: usize,
}

/// 分类提示（入参 id / 标题 / 正文；返回系统提示与用户内容；纯函数）。
/// modules 为空：不出现模块段、不要求 module 字段；非空：列清单并要求每条输出 module。
pub(crate) fn classify_prompt(notes: &[(String, String, String)], modules: &[String]) -> (String, String) {
    let module_part = if modules.is_empty() { String::new() } else {
        format!("\n服务模块清单：{}。每条额外输出 \"module\"：从清单里选一个最贴切的服务模块；\
            判断不了就给空串；不要输出清单外的名字。", modules.join("、"))
    };
    let system = format!("{}{}", "你是知识库记忆的分类器。给每条记忆归入以下 7 类之一：\n\
        - fact：稳定的客观陈述——业务口径、规则、表结构与字段含义、系统现状。团队规则与业务口径一律归 fact。\n\
        - decision：已经拍板的选择，含被否决的替代方案。\n\
        - lesson：可复用的教训、坑、失败模式。\n\
        - procedure：可以照着做的操作步骤、命令序列。\n\
        - preference：人的偏好、风格、约束。\n\
        - plan：还没做的打算、路线图、待办。\n\
        - context：背景信息、项目状态、范围界定，放不进以上任何一类的叙事。\n\
        输出 JSON 数组，每条 {\"id\": …, \"type\": \"7 类之一或 note\", \"confidence\": 0 到 1}。\
        拿不准给 note 并降低置信度。一条不漏，id 原样带回。只输出 JSON，不要解释。", module_part);
    let user = serde_json::to_string(&notes.iter().map(|(id, title, content)| serde_json::json!({
        "id": id, "title": title, "content": content})).collect::<Vec<_>>()).unwrap_or_default();
    (system, user)
}

/// 从回复文本里解出第一个 JSON 值（容忍围栏与前后多余文字）
fn classify_first_json(text: &str) -> Option<serde_json::Value> {
    let t = text.trim();
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(t) { return Some(v); }
    let mut starts: Vec<usize> = t.match_indices(['[', '{']).map(|(i, _)| i).collect();
    starts.sort();
    for i in starts {
        if let Some(Ok(v)) = serde_json::Deserializer::from_str(&t[i..]).into_iter::<serde_json::Value>().next() {
            return Some(v);
        }
    }
    None
}

/// 解析分类回复（纯函数）：容忍 ```json 围栏、前后多余文字、对象包装；类型不在闭集 →
/// 小写归一后原样保留在 raw_type；confidence 钳到 0–1、缺省 0；回复里缺的 id 不补。
pub(crate) fn parse_classify_reply(text: &str, ids: &[String], modules: &[String]) -> Vec<ClassifyItem> {
    let Some(v) = classify_first_json(text) else { return Vec::new() };
    let arr = match v {
        serde_json::Value::Array(a) => a,
        serde_json::Value::Object(ref m) => {
            let pick = m.get("items").and_then(|x| x.as_array()).cloned().or_else(|| {
                m.values().find_map(|x| x.as_array().cloned())
            });
            match pick {
                Some(a) => a,
                // 单条请求可能只返回一个对象。
                // 只在本次请求确实只有一条时接受：25 条一批却只回一个对象，
                // 仍按整批解不出处理，否则其余 24 条既没有结果也不带失败标记
                None if ids.len() == 1 && m.get("id").is_some() => vec![v.clone()],
                None => Vec::new(),
            }
        }
        _ => return Vec::new(),
    };
    let mut out: Vec<ClassifyItem> = Vec::new();
    for it in arr {
        let Some(o) = it.as_object() else { continue };
        let id = o.get("id").and_then(|x| x.as_str()).unwrap_or_default().trim().to_string();
        if id.is_empty() || !ids.contains(&id) || out.iter().any(|x| x.id == id) { continue; }
        let raw_type = o.get("type").and_then(|x| x.as_str()).unwrap_or_default()
            .trim().to_lowercase();
        let conf = match o.get("confidence") {
            Some(serde_json::Value::Number(n)) => n.as_f64(),
            Some(serde_json::Value::String(s)) => s.trim().parse::<f64>().ok(),
            _ => None,
        }.filter(|c| c.is_finite()).unwrap_or(0.0).clamp(0.0, 1.0) as f32;
        let module = o.get("module").and_then(|x| x.as_str()).unwrap_or_default().trim().to_string();
        let module = if modules.contains(&module) { module } else { String::new() };
        out.push(ClassifyItem { id, raw_type, confidence: conf, failed: false, module });
    }
    out
}

/// 闭集内且置信度 ≥ 门槛 → 该类型；否则 note（统一兜底）
pub(crate) fn normalize_classify(raw_type: &str, confidence: f32) -> &'static str {
    let lc = raw_type.trim().to_lowercase();
    if confidence >= CLASSIFY_CONF_MIN {
        if let Some(t) = CLASSIFY_TYPES.iter().find(|t| **t == lc) { return t; }
    }
    "note"
}

/// 可以落库的类型：没失败、在七类闭集内、置信度 ≥ 自动定型门槛——返回 (类型, 置信度)。
/// （提炼出口）与 （存量回填）共用；其余情况调用方保持 note。
pub(crate) fn confident_type(item: &ClassifyItem) -> Option<(&'static str, f32)> {
    if item.failed { return None; }
    let t = CLASSIFY_TYPES.iter().find(|t| **t == item.raw_type)?;
    (item.confidence >= CLASSIFY_APPLY_CONF_MIN).then(|| (*t, item.confidence))
}

/// 待分类的一条：正文按字符截断到 CLASSIFY_CONTENT_MAX（与演练接口同口径）。
pub(crate) fn classify_note_input(id: &str, title: &str, content: &str) -> (String, String, String) {
    (id.to_string(), title.to_string(), content.chars().take(CLASSIFY_CONTENT_MAX).collect())
}

/// 逐批调用分类（调用经闭包注入，便于不调真实模型地测分批与失败口径）。
/// 某批调用失败或整批解不出 → 该批每条 failed=true、raw_type 为空。
pub(crate) fn classify_notes_with(
    notes: &[(String, String, String)],
    modules: &[String],
    mut call: impl FnMut(&str, &str) -> Result<String, String>,
) -> ClassifyOutcome {
    let mut items = Vec::with_capacity(notes.len());
    let (mut batches, mut failed_batches) = (0usize, 0usize);
    for chunk in notes.chunks(CLASSIFY_BATCH) {
        batches += 1;
        let (system, user) = classify_prompt(chunk, modules);
        let ids: Vec<String> = chunk.iter().map(|(id, _, _)| id.clone()).collect();
        let got = match call(&system, &user) {
            Ok(text) => parse_classify_reply(&text, &ids, modules),
            Err(_) => Vec::new(),
        };
        if got.is_empty() {
            failed_batches += 1;
            items.extend(chunk.iter().map(|(id, _, _)| ClassifyItem {
                id: id.clone(), raw_type: String::new(), confidence: 0.0, failed: true, module: String::new() }));
            continue;
        }
        items.extend(got);
    }
    ClassifyOutcome { items, batches, failed_batches }
}

/// 批量分类：每批 25 条，逐批关思考调模型后解析（同步阻塞，调用方须放 spawn_blocking）。
/// 调用方：提炼出口（，agent.rs 的 distill_classify_types）与分类演练的便捷路径。
pub(crate) fn classify_notes(notes: &[(String, String, String)]) -> Vec<ClassifyItem> {
    classify_notes_with(notes, &[], classify_llm_call).items
}

/// 关思考的分类调用：错误压成可读短文案（只进内存，不落库）。
/// 测试构建在 this 边界直接回错：提炼出口的单测会一路走到这里，绝不触真实云模型；
/// 要断言定型结果的地方经调用闭包或提炼出口的测试钩子注入。
pub(crate) fn classify_llm_call(system: &str, user: &str) -> Result<String, String> {
    #[cfg(test)]
    {
        let _ = (system, user);
        return Err("测试构建不调模型".to_string());
    }
    #[cfg(not(test))]
    {
        crate::llm::llm_chat_as_reason_think(system, user, 4000, "classify", Some(false))
            .map_err(|e| match e {
                crate::llm::LlmSendError::NotSent(s) => s,
                crate::llm::LlmSendError::AttemptFailed => "模型无响应".to_string(),
                crate::llm::LlmSendError::AttemptFailedWhy(w) => format!("模型调用失败：{w}"),
            })
    }
}

/// 演练接口的待分类输入（notes：id / 标题 / 正文；before：id / 标题 / 现有类型）
pub(crate) struct ClassifyDryRunInput {
    pub notes: Vec<(String, String, String)>,
    pub before: Vec<(String, String, String)>,
    /// 入参里的模块清单（非空数组原样透传，否则为空）
    pub modules: Vec<String>,
}

/// 按 ids 从真相源（memory.db）读标题、正文、现有类型；只读、零写入。
/// space=Some 时只读该空间的行（身份作用域收口，同 claims_check_api 口径）。
pub(crate) fn classify_dry_run_load(
    conn: &Connection,
    body: &serde_json::Value,
    space: Option<&str>,
) -> Result<ClassifyDryRunInput, String> {
    let mut inp = ClassifyDryRunInput {
        notes: Vec::new(), before: Vec::new(),
        modules: body["modules"].as_array().map(|a| a.iter()
            .filter_map(|m| m.as_str().map(String::from)).collect()).unwrap_or_default(),
    };
    if let Some(list) = body["ids"].as_array() {
        if list.is_empty() { return Err("ids 与 notes 至少给一个，且不能为空".into()); }
        if list.len() > CLASSIFY_DRY_RUN_MAX {
            return Err(format!("单次最多 {} 条", CLASSIFY_DRY_RUN_MAX));
        }
        for id in list {
            let Some(id) = id.as_str() else { continue };
            let row = match space {
                Some(sp) => conn.query_row(
                    "SELECT COALESCE(title,''), COALESCE(content,''), COALESCE(type,'') FROM memories \
                     WHERE id=?1 AND COALESCE(space_id,'default')=?2",
                    rusqlite::params![id, sp],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))).ok(),
                None => conn.query_row(
                    "SELECT COALESCE(title,''), COALESCE(content,''), COALESCE(type,'') FROM memories WHERE id=?1",
                    rusqlite::params![id],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))).ok(),
            };
            if let Some((title, content, ty)) = row {
                inp.notes.push((id.to_string(), title.clone(),
                    content.chars().take(CLASSIFY_CONTENT_MAX).collect::<String>()));
                inp.before.push((id.to_string(), title, ty));
            }
        }
    } else if let Some(list) = body["notes"].as_array() {
        if list.is_empty() { return Err("ids 与 notes 至少给一个，且不能为空".into()); }
        if list.len() > CLASSIFY_DRY_RUN_MAX {
            return Err(format!("单次最多 {} 条", CLASSIFY_DRY_RUN_MAX));
        }
        for n in list {
            let id = n["id"].as_str().unwrap_or_default().trim().to_string();
            if id.is_empty() { continue; }
            let title = n["title"].as_str().unwrap_or_default().to_string();
            inp.notes.push((id.clone(), title.clone(),
                n["content"].as_str().unwrap_or_default().chars().take(CLASSIFY_CONTENT_MAX).collect()));
            inp.before.push((id, title, String::new()));
        }
    } else {
        return Err("ids 与 notes 至少给一个，且不能为空".into());
    }
    if inp.notes.is_empty() { return Err("没有可分类的条目".into()); }
    Ok(inp)
}

/// 组装演练响应（纯函数）：results 每项 {id, title(截 40 字), before, raw_type, confidence,
/// type, module, failed}
pub(crate) fn classify_dry_run_build(inp: &ClassifyDryRunInput, out: &ClassifyOutcome) -> serde_json::Value {
    let items: std::collections::HashMap<&str, &ClassifyItem> =
        out.items.iter().map(|x| (x.id.as_str(), x)).collect();
    let results: Vec<serde_json::Value> = inp.before.iter().filter_map(|(id, title, before)| {
        let it = items.get(id.as_str())?;
        // f32 直出会成 0.899999976：按 3 位小数出，便于对账
        let confidence = ((it.confidence as f64) * 1000.0).round() / 1000.0;
        Some(serde_json::json!({
            "id": id,
            "title": title.chars().take(40).collect::<String>(),
            "before": before,
            "raw_type": it.raw_type,
            "confidence": confidence,
            "type": normalize_classify(&it.raw_type, it.confidence),
            "module": it.module,
            // 调用失败的条目显式标记：下游算吻合率时须剔除（否则会被当成 note）
            "failed": it.failed,
        }))
    }).collect();
    serde_json::json!({
        "ok": true, "results": results,
        "batches": out.batches, "failed_batches": out.failed_batches,
    })
}

/// 只读演练接口（维护者到 POST /api/v2/memories/classify_dry_run）。
/// 入参 {"ids": [...]}（真相源读）或 {"notes": [{"id","title","content"}]}；
/// 可选 "modules": [...]（非空时让模型从清单里选服务模块，结果带 module）。
/// 不写任何库：不落账本、不建不改类型。
pub(crate) async fn classify_dry_run_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    // 空间收口照 claims_check_api：身份 key 经 api_space_gate（缺省首个授权空间，越权拒）；
    // root/本机不带 space = 全库
    let space = match identity_principal_of(&headers, &uri) {
        Some(pr) => match api_space_gate(body["space"].as_str().unwrap_or("").trim(), &pr.spaces) {
            Ok(s) => Some(s),
            Err(e) => return Json(serde_json::json!({"ok": false, "error": e})),
        },
        None => body["space"].as_str().map(|s| s.trim())
            .filter(|s| !s.is_empty()).map(String::from),
    };
    let space_for_load = space.clone();
    let body_for_load = body.clone();
    let mut loaded = match tokio::task::spawn_blocking(move || {
        let conn = match mem_db_raw() { Ok(c) => c, Err(e) => return Err(e.to_string()) };
        classify_dry_run_load(&conn, &body_for_load, space_for_load.as_deref())
    }).await {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return Json(serde_json::json!({"ok": false, "error": e})),
        Err(e) => return Json(serde_json::json!({"ok": false, "error": e.to_string()})),
    };
    let notes = std::mem::take(&mut loaded.notes);
    let modules = std::mem::take(&mut loaded.modules);
    let out = match tokio::task::spawn_blocking(move ||
        classify_notes_with(&notes, &modules, classify_llm_call)).await {
        Ok(v) => v,
        Err(e) => return Json(serde_json::json!({"ok": false, "error": e.to_string()})),
    };
    Json(classify_dry_run_build(&loaded, &out))
}

// ═══ T4 补（EXP ）：自动定型门槛与单对象解析 ═══
#[cfg(test)]
mod exp_t4n_apply_conf_tests {
    use super::*;

    fn it(raw: &str, conf: f32, failed: bool) -> ClassifyItem {
        ClassifyItem { id: "x".into(), raw_type: raw.into(), confidence: conf, failed, module: String::new() }
    }

    /// 落库条件三条同时成立：没失败、在七类闭集内、置信度 ≥ 自动定型门槛。
    #[test]
    fn confident_type_requires_closed_set_threshold_and_success() {
        assert_eq!(confident_type(&it("fact", 0.9, false)).map(|(t, _)| t), Some("fact"), "恰在门槛上算");
        assert_eq!(confident_type(&it("fact", 0.899, false)), None, "不到门槛不定型");
        assert_eq!(confident_type(&it("note", 0.99, false)), None, "note 不在七类闭集内");
        assert_eq!(confident_type(&it("insight", 0.99, false)), None, "闭集外的不收");
        assert_eq!(confident_type(&it("lesson", 0.99, true)), None, "调用失败的条目不定型");
        assert_eq!(confident_type(&it("PLAN", 0.95, false)), None, "不做大小写归一（调用方已小写化）");
        let (t, c) = confident_type(&it("decision", 0.93, false)).unwrap();
        assert_eq!((t, (c - 0.93).abs() < 1e-6), ("decision", true));
        assert_eq!(CLASSIFY_APPLY_CONF_MIN, 0.9);
    }

    /// 送分类器的正文按字符截断（与演练接口同口径），不按字节切坏汉字。
    #[test]
    fn classify_note_input_truncates_content_by_chars() {
        let (id, title, content) = classify_note_input("m1", "标题", &"字".repeat(CLASSIFY_CONTENT_MAX + 500));
        assert_eq!((id.as_str(), title.as_str(), content.chars().count()), ("m1", "标题", CLASSIFY_CONTENT_MAX));
        let (_, _, short) = classify_note_input("m2", "t", "短正文");
        assert_eq!(short, "短正文", "不超长的不动");
    }

    /// 兼容单条请求返回对象。
    #[test]
    fn parse_accepts_single_object_for_one_note_request() {
        let ids = ["only".to_string()];
        let got = parse_classify_reply(r#"{"id":"only","type":"fact","confidence":0.93}"#, &ids, &[]);
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].id.as_str(), got[0].raw_type.as_str(), got[0].failed), ("only", "fact", false));
        assert!((got[0].confidence - 0.93).abs() < 1e-6);
        // 对象里没有 id、也不是已知包装 → 仍然解不出（不把任意对象当成结果）
        assert!(parse_classify_reply(r#"{"status":"done"}"#, &ids, &[]).is_empty());
        // id 不在本次请求里 → 不收
        assert!(parse_classify_reply(r#"{"id":"other","type":"fact","confidence":0.93}"#, &ids, &[]).is_empty());
        // 数组包装照旧
        let got = parse_classify_reply(r#"[{"id":"only","type":"lesson","confidence":0.8}]"#, &ids, &[]);
        assert_eq!(got.len(), 1);
        // 多条请求只回一个对象 → 仍按整批解不出（调用方把这一批每条标成 failed）
        let two = ["a".to_string(), "b".to_string()];
        assert!(parse_classify_reply(r#"{"id":"a","type":"fact","confidence":0.9}"#, &two, &[]).is_empty());
    }
}

// ═══ （EXP 票包 ）：批量分类器与只读演练接口 ═══
// 纯函数 + 接收 &Connection 的核心函数；不调真实模型（分类走注入的调用闭包）。
#[cfg(test)]
mod exp_t4_classify_tests {
    use super::*;

    fn ids(n: usize) -> Vec<String> { (0..n).map(|i| format!("n{i}")).collect() }

    fn notes(n: usize) -> Vec<(String, String, String)> {
        (0..n).map(|i| (format!("n{i}"), format!("标题{i}"), format!("正文{i}"))).collect()
    }

    /// 注入的假调用：从用户提示里解出本批 id，按脚本回显
    fn echo(_s: &str, u: &str, ty: &str) -> Result<String, String> {
        let a: serde_json::Value = serde_json::from_str(u).map_err(|e| e.to_string())?;
        let items: Vec<serde_json::Value> = a.as_array().unwrap().iter()
            .map(|x| serde_json::json!({"id": x["id"], "type": ty, "confidence": 0.9})).collect();
        Ok(serde_json::json!({"items": items}).to_string())
    }

    #[test]
    fn t4_prompt_lists_types_and_rule() {
        let (sys, user) = classify_prompt(&notes(2), &[]);
        for t in CLASSIFY_TYPES { assert!(sys.contains(t), "系统提示缺类型 {t}"); }
        assert!(sys.contains("note"), "须给出 note 兜底口径");
        assert!(sys.contains("团队规则与业务口径一律归 fact"), "规则归 fact 口径缺席: {sys}");
        let a: serde_json::Value = serde_json::from_str(&user).unwrap();
        assert_eq!(a.as_array().unwrap().len(), 2);
        assert_eq!(a[1]["id"], "n1");
        assert_eq!(a[1]["title"], "标题1");
        assert_eq!(a[1]["content"], "正文1");
    }

    #[test]
    fn t4_parse_fences_wrapper_and_trailing() {
        let ids = ids(3);
        // ```json 围栏 + 前后散文 + 对象包装
        let t = "结果如下：\n```json\n{\"items\":[{\"id\":\"n0\",\"type\":\"fact\",\"confidence\":0.8},\n\
                 {\"id\":\"n1\",\"type\":\"Decision\",\"confidence\":\"0.75\"}]}\n```\n希望有帮助";
        let r = parse_classify_reply(t, &ids, &[]);
        assert_eq!(r.len(), 2, "缺失的 n2 不补: {:?}", r.len());
        assert_eq!((r[0].id.as_str(), r[0].raw_type.as_str(), r[0].confidence), ("n0", "fact", 0.8));
        assert_eq!((r[1].raw_type.as_str(), r[1].confidence), ("decision", 0.75), "大小写归一+字符串置信度");
        // 裸数组
        let r2 = parse_classify_reply("[{\"id\":\"n2\",\"type\":\"plan\",\"confidence\":1}]", &ids, &[]);
        assert_eq!((r2[0].id.as_str(), r2[0].raw_type.as_str()), ("n2", "plan"));
        // 完全解不出 → 空
        assert!(parse_classify_reply("模型跑题了", &ids, &[]).is_empty());
    }

    #[test]
    fn t4_parse_invalid_type_conf_clamp_and_foreign_id() {
        let ids = ids(3);
        let t = r#"[
            {"id":"n0","type":"RULE","confidence":5},
            {"id":"n1","type":"note","confidence":-2},
            {"id":"zzz","type":"fact","confidence":0.9},
            {"id":"n2","type":123},
            {"id":""}]"#;
        let r = parse_classify_reply(t, &ids, &[]);
        let by: std::collections::HashMap<&str, &ClassifyItem> = r.iter().map(|x| (x.id.as_str(), x)).collect();
        assert_eq!(r.len(), 3, "陌生 id 与空 id 丢弃: {r:?}");
        assert_eq!(by["n0"].raw_type, "rule", "闭集外类型小写原样保留");
        assert_eq!(by["n0"].confidence, 1.0, "越界钳到 1");
        assert_eq!(by["n1"].confidence, 0.0, "负值钳到 0");
        assert_eq!(by["n2"].raw_type, "", "非字符串类型 → 空");
        assert_eq!(by["n2"].confidence, 0.0, "置信度缺省 0");
        assert!(r.iter().all(|x| !x.failed));
    }

    #[test]
    fn t4_normalize_threshold() {
        assert_eq!(normalize_classify("fact", 0.7), "fact");
        assert_eq!(normalize_classify("Lesson", 0.95), "lesson");
        assert_eq!(normalize_classify("fact", 0.69), "note", "低于门槛兜底");
        assert_eq!(normalize_classify("rule", 0.99), "note", "闭集外兜底");
        assert_eq!(normalize_classify("note", 0.99), "note");
        assert_eq!(normalize_classify("", 0.9), "note");
    }

    #[test]
    fn t4_classify_51_notes_three_batches() {
        let mut calls = 0;
        let mut sizes = Vec::new();
        let out = classify_notes_with(&notes(51), &[], |s, u| {
            calls += 1;
            assert!(s.contains("团队规则与业务口径一律归 fact"));
            let a: serde_json::Value = serde_json::from_str(u).unwrap();
            sizes.push(a.as_array().unwrap().len());
            echo(s, u, "fact")
        });
        assert_eq!(calls, 3, "51 条须 3 批");
        assert_eq!(sizes, vec![25, 25, 1], "分批形态 25/25/1: {sizes:?}");
        assert_eq!((out.batches, out.failed_batches), (3, 0));
        assert_eq!(out.items.len(), 51);
        assert!(out.items.iter().all(|x| x.raw_type == "fact" && !x.failed && x.confidence == 0.9));
        assert!(out.items.iter().all(|x| normalize_classify(&x.raw_type, x.confidence) == "fact"));
    }

    #[test]
    fn t4_classify_failed_batch_and_partial_reply() {
        // 第 2 批调用失败 → 该批每条 failed=true、raw_type 空；其余批照常
        let mut calls = 0;
        let out = classify_notes_with(&notes(30), &[], |s, u| {
            calls += 1;
            if calls == 2 { return Err("预算触顶（测试假值）".into()); }
            echo(s, u, "decision")
        });
        assert_eq!((out.batches, out.failed_batches), (2, 1));
        assert_eq!(out.items.len(), 30);
        for x in &out.items {
            let second = x.id[1..].parse::<usize>().map(|n| n >= 25).unwrap_or(false);
            if second { assert!(x.failed && x.raw_type.is_empty(), "{x:?}"); }
            else { assert!(!x.failed && x.raw_type == "decision", "{x:?}"); }
        }
        // 回复漏条：缺的不补，批不算失败
        let out2 = classify_notes_with(&notes(3), &[], |_, _| Ok(
            r#"{"items":[{"id":"n1","type":"fact","confidence":0.8}]}"#.into()));
        assert_eq!(out2.items.len(), 1, "只带回回复里有的 id");
        assert_eq!(out2.failed_batches, 0);
    }

    fn fx(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("st_t4_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        Connection::open(dir.join("memory.db")).unwrap().execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               status TEXT DEFAULT 'active', space_id TEXT DEFAULT 'default');
             INSERT INTO memories VALUES('a1','ALPHA 标题','alpha 正文','fact','active','alpha');
             INSERT INTO memories VALUES('b1','BETA 秘密标题','beta 秘密正文','lesson','active','beta');")
            .unwrap();
        Connection::open(dir.join("kernel.db")).unwrap().execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, type TEXT);
             INSERT INTO memories VALUES('a1','ALPHA 标题','fact');").unwrap();
        dir
    }

    fn digest(p: &std::path::Path) -> Vec<u8> {
        std::fs::read(p).unwrap()
    }

    /// 覆盖面如实说明：只测「按 ids 从真相源读取」这条核心函数的零写入
    /// （classify_dry_run_load 只打开传入的 memory.db 连接）。kernel.db 是被测代码
    /// 根本不会打开的桩表，其文件比对只是旁证、不是有效断言。接口处理函数
    /// classify_dry_run_api 的路径（含模型调用）没有单测覆盖。
    #[test]
    fn t4_load_by_ids_scope_and_zero_write() {
        let dir = fx("ids");
        let mem_before = digest(&dir.join("memory.db"));
        let c = Connection::open(dir.join("memory.db")).unwrap();
        // root：全库可见
        let inp = classify_dry_run_load(&c,
            &serde_json::json!({"ids": ["b1", "a1", "ghost"]}), None).unwrap();
        assert_eq!(inp.notes.len(), 2, "不存在的 id 跳过");
        assert_eq!(inp.notes[0].0, "b1", "按入参顺序");
        assert_eq!((inp.notes[0].1.as_str(), inp.notes[0].2.as_str()), ("BETA 秘密标题", "beta 秘密正文"));
        assert_eq!((inp.before[1].0.as_str(), inp.before[1].1.as_str(), inp.before[1].2.as_str()),
            ("a1", "ALPHA 标题", "fact"), "before=现有类型");
        // 身份作用域 alpha：beta 行不可见
        let scoped = classify_dry_run_load(&c, &serde_json::json!({"ids": ["a1", "b1"]}), Some("alpha")).unwrap();
        assert_eq!(scoped.notes.len(), 1, "越权空间行不得读出");
        assert_eq!(scoped.notes[0].0, "a1");
        // 只读连接也能跑（证明读取路径不依赖写权限）
        let ro = Connection::open_with_flags(dir.join("memory.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        assert_eq!(classify_dry_run_load(&ro, &serde_json::json!({"ids": ["a1"]}), None).unwrap().notes.len(), 1);
        // 零写入：只针对真相源 memory.db（连接计数 + 文件字节）
        assert_eq!(c.total_changes(), 0, "加载函数对真相源零写入");
        assert_eq!(mem_before, digest(&dir.join("memory.db")), "真相源 memory.db 文件字节不变");
    }

    #[test]
    fn t4_load_notes_mode_limit_and_empty_rejected() {
        let dir = fx("lim");
        let c = Connection::open(dir.join("memory.db")).unwrap();
        let before = (digest(&dir.join("memory.db")), digest(&dir.join("kernel.db")));
        let mk = |n: usize| serde_json::json!({"notes": (0..n).map(|i| serde_json::json!({
            "id": format!("x{i}"), "title": "t", "content": "c"})).collect::<Vec<_>>() });
        assert!(classify_dry_run_load(&c, &serde_json::json!({}), None).is_err(), "空输入拒绝");
        assert!(classify_dry_run_load(&c, &serde_json::json!({"ids": []}), None).is_err());
        assert!(classify_dry_run_load(&c, &mk(501), None).is_err(), "超过 500 条拒绝");
        let ok = classify_dry_run_load(&c, &mk(500), None).unwrap();
        assert_eq!(ok.notes.len(), 500);
        let ok1 = classify_dry_run_load(&c, &mk(1), None).unwrap();
        assert_eq!((ok1.notes[0].0.as_str(), ok1.before[0].2.as_str()), ("x0", ""), "notes 模式 before 为空");
        assert_eq!(before, (digest(&dir.join("memory.db")), digest(&dir.join("kernel.db"))));
        assert_eq!(c.total_changes(), 0);
        // 模块清单：非空数组原样透传；缺席/空数组为空
        let mut b = mk(1);
        b["modules"] = serde_json::json!(["检索服务", "索引服务"]);
        assert_eq!(classify_dry_run_load(&c, &b, None).unwrap().modules, vec!["检索服务", "索引服务"]);
        b["modules"] = serde_json::json!([]);
        assert!(classify_dry_run_load(&c, &b, None).unwrap().modules.is_empty());
    }

    fn mods() -> Vec<String> { vec!["检索服务".to_string(), "索引服务".to_string()] }

    /// 清单为空：提示词不出现模块段、不要求 module（与追加前完全一样）
    #[test]
    fn t4_prompt_no_module_when_list_empty() {
        let (sys, _) = classify_prompt(&notes(2), &[]);
        assert!(!sys.contains("module"), "清单为空不得出现 module: {sys}");
    }

    /// 清单非空：提示词含全部模块名并要求输出 module
    #[test]
    fn t4_prompt_lists_modules() {
        let (sys, _) = classify_prompt(&notes(2), &mods());
        assert!(sys.contains("检索服务") && sys.contains("索引服务"), "须列出全部模块名: {sys}");
        assert!(sys.contains("module"), "须要求输出 module: {sys}");
        assert!(sys.contains("团队规则与业务口径一律归 fact"), "原口径保留");
    }

    /// 解析：清单外的模块名清成空串，清单内的原样保留，缺省空串
    #[test]
    fn t4_parse_module_whitelist() {
        let ids = ids(3);
        let t = r#"{"items":[
            {"id":"n0","type":"fact","confidence":0.9,"module":"索引服务"},
            {"id":"n1","type":"fact","confidence":0.9,"module":"同步服务"},
            {"id":"n2","type":"fact","confidence":0.9}]}"#;
        let r = parse_classify_reply(t, &ids, &mods());
        let by: std::collections::HashMap<&str, &ClassifyItem> = r.iter().map(|x| (x.id.as_str(), x)).collect();
        assert_eq!(by["n0"].module, "索引服务", "清单内原样保留");
        assert_eq!(by["n1"].module, "", "清单外清成空串");
        assert_eq!(by["n2"].module, "", "缺省空串");
        // 清单为空时一律清空（不要求 module 字段）
        let r2 = parse_classify_reply(t, &ids, &[]);
        assert!(r2.iter().all(|x| x.module.is_empty()));
    }

    /// 低-6：调用失败的条目在结果里带 failed=true（下游算吻合率时须剔除）
    #[test]
    fn t4_build_marks_failed_items() {
        let notes = notes(3);
        let mut out = classify_notes_with(&notes, &[], |_, _| Ok(
            r#"{"items":[{"id":"n0","type":"fact","confidence":0.9}]}"#.into()));
        let inp = ClassifyDryRunInput {
            before: notes.iter().map(|(id, t, _)| (id.clone(), t.clone(), "fact".into())).collect(),
            notes, modules: Vec::new(),
        };
        let v = classify_dry_run_build(&inp, &out);
        let by: std::collections::HashMap<&str, &serde_json::Value> =
            v["results"].as_array().unwrap().iter().map(|r| (r["id"].as_str().unwrap(), r)).collect();
        assert_eq!(by["n0"]["failed"], serde_json::json!(false), "成功条目 failed=false");
        // 人为把一条标成调用失败（调用失败的原型形态：类型空、置信度 0）
        if let Some(it) = out.items.iter_mut().find(|x| x.id == "n0") {
            it.failed = true; it.raw_type = String::new(); it.confidence = 0.0;
        }
        let v2 = classify_dry_run_build(&inp, &out);
        let r = &v2["results"][0];
        assert_eq!(r["failed"], serde_json::json!(true), "失败条目须带 failed=true: {r}");
        assert_eq!((r["raw_type"].as_str().unwrap(), r["type"].as_str().unwrap()), ("", "note"));
    }

    /// 低-7：两种模式读进来的正文都按字符截到 CLASSIFY_CONTENT_MAX（2000）
    #[test]
    fn t4_load_truncates_content() {
        let dir = fx("trunc");
        let long_text = "长".repeat(5000);
        Connection::open(dir.join("memory.db")).unwrap().execute(
            "INSERT INTO memories VALUES('big','大正文',?,'fact','active','alpha')", [&long_text]).unwrap();
        let c = Connection::open(dir.join("memory.db")).unwrap();
        assert_eq!(CLASSIFY_CONTENT_MAX, 2000);
        let by_ids = classify_dry_run_load(&c, &serde_json::json!({"ids": ["big", "a1"]}), None).unwrap();
        let big = &by_ids.notes.iter().find(|n| n.0 == "big").unwrap().2;
        assert_eq!(big.chars().count(), CLASSIFY_CONTENT_MAX, "ids 模式正文须截断");
        assert_eq!(&big[..], "长".repeat(CLASSIFY_CONTENT_MAX));
        let short = &by_ids.notes.iter().find(|n| n.0 == "a1").unwrap().2;
        assert_eq!(short, "alpha 正文", "未超限的正文原样保留");
        let by_notes = classify_dry_run_load(&c, &serde_json::json!({"notes": [
            {"id": "x", "title": "t", "content": long_text}]}), None).unwrap();
        assert_eq!(by_notes.notes[0].2.chars().count(), CLASSIFY_CONTENT_MAX, "notes 模式正文须截断");
    }

    #[test]
    fn t4_build_response_shape() {
        let dir = fx("build");
        let c = Connection::open(dir.join("memory.db")).unwrap();
        let inp = classify_dry_run_load(&c, &serde_json::json!({"ids": ["a1"]}), None).unwrap();
        let out = classify_notes_with(&inp.notes, &inp.modules, |_, _| Ok(
            r#"{"items":[{"id":"a1","type":"rule","confidence":0.9}]}"#.into()));
        let v = classify_dry_run_build(&inp, &out);
        assert_eq!(v["ok"], serde_json::json!(true));
        assert_eq!(v["batches"], serde_json::json!(1));
        assert_eq!(v["failed_batches"], serde_json::json!(0));
        let r = &v["results"][0];
        assert_eq!(r["id"], "a1");
        assert_eq!(r["title"], "ALPHA 标题");
        assert_eq!(r["before"], "fact");
        assert_eq!((r["raw_type"].as_str().unwrap(), r["type"].as_str().unwrap()), ("rule", "note"));
        assert_eq!(r["confidence"], serde_json::json!(0.9));
        assert_eq!(r["module"], serde_json::json!(""));
        // 标题截 40 字
        let long = vec![("x".to_string(), "长".repeat(60), "c".to_string())];
        let inp2 = ClassifyDryRunInput { notes: long.clone(), before: vec![("x".into(), long[0].1.clone(), "".into())], modules: Vec::new() };
        let out2 = classify_notes_with(&long, &[], |_, _| Err("e".into()));
        let v2 = classify_dry_run_build(&inp2, &out2);
        let t = v2["results"][0]["title"].as_str().unwrap();
        assert_eq!(t.chars().count(), 40);
        assert_eq!(v2["failed_batches"], serde_json::json!(1));
        assert_eq!(v2["results"][0]["type"], "note");
        assert_eq!(v2["results"][0]["module"], serde_json::json!(""));
        // 带模块清单：清单内的模块名随结果带回
        let dir3 = fx("mod");
        let c3 = Connection::open(dir3.join("memory.db")).unwrap();
        let inp3 = classify_dry_run_load(&c3, &serde_json::json!({"ids": ["a1"], "modules": mods()}), None).unwrap();
        let out3 = classify_notes_with(&inp3.notes, &inp3.modules, |_, _| Ok(
            r#"{"items":[{"id":"a1","type":"fact","confidence":0.9,"module":"索引服务"}]}"#.into()));
        let v3 = classify_dry_run_build(&inp3, &out3);
        assert_eq!(v3["results"][0]["module"], serde_json::json!("索引服务"));
        assert_eq!(v3["results"][0]["type"], "fact");
    }
}

// ═══ （EXP ）：审阅中心批量确认——未验证已归类记忆列表 + 整批确认 ═══
// 夹具照 crit23 模式（ST_HOME_TEST_LOCK 串行 + 临时 ST_HOME + 身份 key ed1/editor/[alpha]）；
// 直接调接口处理函数（不经 HTTP），断言响应形状与落库结果。
#[cfg(test)]
mod exp_t9_batch_confirm_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    type Guard = std::sync::MutexGuard<'static, ()>;

    /// 钉 ST_HOME + memory.db（memories 含验证状态列）+ kernel.db（镜像 rev/outbox + 模块旁表）
    fn fx(tag: &str) -> (Guard, std::path::PathBuf) {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_t9_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        Connection::open(dir.join("kernel.db")).unwrap().execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL, labels TEXT, status TEXT, space_id TEXT, rev INTEGER);
             CREATE TABLE outbox(event_id TEXT PRIMARY KEY, space_id TEXT, object_type TEXT,
               object_id TEXT, op TEXT, base_revision INTEGER, revision INTEGER, payload TEXT, created_at TEXT);
             CREATE TABLE memory_modules(mem_id TEXT PRIMARY KEY, module TEXT NOT NULL,
               anchor TEXT NOT NULL, updated_at TEXT NOT NULL);").unwrap();
        Connection::open(dir.join("memory.db")).unwrap().execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL DEFAULT 0.5, labels TEXT DEFAULT '', source_ref TEXT DEFAULT '', created_at TEXT DEFAULT '',
               status TEXT DEFAULT 'active', space_id TEXT DEFAULT 'default',
               source_grounding TEXT DEFAULT '', claim_status TEXT DEFAULT 'unverified',
               last_confirmed TEXT DEFAULT '');
             CREATE TABLE audit_log(id INTEGER PRIMARY KEY AUTOINCREMENT, ts TEXT, user TEXT,
               action TEXT, target_id TEXT, details TEXT);").unwrap();
        std::fs::write(dir.join("remote_access.json"),
            r#"{"enabled":true,"users":{"ed1":{"key":"k_t9_ed","role":"editor","spaces":["alpha"],"enabled":true}}}"#
        ).unwrap();
        (lock, dir)
    }

    fn id_headers() -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", axum::http::HeaderValue::from_static("k_t9_ed"));
        h
    }

    fn q(pairs: &[(&str, &str)]) -> axum::extract::Query<std::collections::HashMap<String, String>> {
        axum::extract::Query(pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect())
    }

    async fn list(h: axum::http::HeaderMap, pairs: &[(&str, &str)]) -> serde_json::Value {
        let Json(v) = review_unverified_api(h, axum::http::Uri::default(), q(pairs)).await;
        v
    }

    async fn confirm(h: axum::http::HeaderMap, body: serde_json::Value) -> serde_json::Value {
        let Json(v) = review_confirm_batch_api(h, axum::http::Uri::default(), Json(body)).await;
        v
    }

    /// 一条记忆：(id, 类型, 空间, 模块或 None, claim_status, status, 创建日期)
    fn seed(dir: &std::path::Path, id: &str, ty: &str, space: &str, module: Option<&str>,
            claim: &str, status: &str, created: &str) {
        Connection::open(dir.join("memory.db")).unwrap().execute(
            "INSERT INTO memories(id,title,content,type,space_id,claim_status,status,created_at) \
             VALUES(?1,?1,'正文',?2,?3,?4,?5,?6)",
            rusqlite::params![id, ty, space, claim, status, created]).unwrap();
        Connection::open(dir.join("kernel.db")).unwrap().execute(
            "INSERT INTO memories(id,title,type,status,space_id,rev) VALUES(?1,?1,?2,'active',?3,1)",
            rusqlite::params![id, ty, space]).unwrap();
        if let Some(m) = module {
            Connection::open(dir.join("kernel.db")).unwrap().execute(
                "INSERT INTO memory_modules(mem_id,module,anchor,updated_at) VALUES(?1,?2,'a','t')",
                [id, m]).unwrap();
        }
    }

    /// 标准数据集：5 条未验证已归类（a1-a4 在 alpha、b1 在 beta）+ 各类应被排除的行
    fn dataset(dir: &std::path::Path) {
        seed(dir, "a1", "fact", "alpha", Some("api-gateway"), "unverified", "active", "2026-12-05");
        seed(dir, "a2", "lesson", "alpha", Some("api-gateway"), "unverified", "active", "2026-12-04");
        seed(dir, "a3", "decision", "alpha", None, "unverified", "active", "2026-12-03");
        seed(dir, "a4", "fact", "alpha", Some("index-svc"), "unverified", "active", "2026-12-02");
        seed(dir, "b1", "fact", "beta", Some("api-gateway"), "unverified", "active", "2026-12-01");
        seed(dir, "n1", "note", "alpha", Some("api-gateway"), "unverified", "active", "2026-12-06");
        seed(dir, "v1", "fact", "alpha", Some("api-gateway"), "asserted", "active", "2026-12-06");
        seed(dir, "c1", "fact", "alpha", Some("api-gateway"), "corroborated", "active", "2026-12-06");
        seed(dir, "s1", "fact", "alpha", Some("api-gateway"), "unverified", "superseded", "2026-12-06");
    }

    fn sids(v: &serde_json::Value) -> Vec<&str> {
        v["items"].as_array().unwrap().iter().map(|x| x["id"].as_str().unwrap()).collect()
    }

    fn mem_col(dir: &std::path::Path, id: &str, col: &str) -> String {
        Connection::open(dir.join("memory.db")).unwrap()
            .query_row(&format!("SELECT COALESCE({col},'') FROM memories WHERE id=?"), [id], |r| r.get(0)).unwrap()
    }

    /// 列表：只含未验证、非 note、活跃；type/module 过滤与分页正确；by_type/modules 是不受筛选影响的全量计数
    #[tokio::test]
    async fn t9_list_filters_paging_and_global_counts() {
        let (_g, dir) = fx("list");
        dataset(&dir);
        let root = axum::http::HeaderMap::new();
        let v = list(root.clone(), &[]).await;
        assert_eq!(v["ok"], serde_json::json!(true), "{v}");
        assert_eq!(v["total"], serde_json::json!(5), "note/已确认/非活跃不进列表: {v}");
        assert_eq!(sids(&v), vec!["a1", "a2", "a3", "a4", "b1"], "按创建日期降序");
        assert_eq!(v["by_type"], serde_json::json!({"fact": 3, "lesson": 1, "decision": 1}));
        assert_eq!(v["modules"], serde_json::json!([{"module": "api-gateway", "count": 3}, {"module": "index-svc", "count": 1}]));
        let it = &v["items"][0];
        assert_eq!((it["title"].as_str().unwrap(), it["type"].as_str().unwrap(),
                    it["source_ref"].as_str().unwrap(), it["module"].as_str().unwrap(), it["created_at"].as_str().unwrap()),
                   ("a1", "fact", "", "api-gateway", "2026-12-05"));
        assert!((it["importance"].as_f64().unwrap() - 0.5).abs() < 1e-9);

        // type 过滤
        let f = list(root.clone(), &[("type", "fact")]).await;
        assert_eq!((f["total"].as_u64().unwrap(), sids(&f)), (3, vec!["a1", "a4", "b1"]));
        // module 过滤
        let m = list(root.clone(), &[("module", "api-gateway")]).await;
        assert_eq!((m["total"].as_u64().unwrap(), sids(&m)), (3, vec!["a1", "a2", "b1"]));
        // 叠加过滤
        let fm = list(root.clone(), &[("type", "fact"), ("module", "api-gateway")]).await;
        assert_eq!((fm["total"].as_u64().unwrap(), sids(&fm)), (2, vec!["a1", "b1"]));
        // 全量计数不受筛选影响
        for x in [&f, &m, &fm] {
            assert_eq!(x["total"].as_u64().unwrap() < 5, true);
            assert_eq!(x["by_type"], serde_json::json!({"fact": 3, "lesson": 1, "decision": 1}), "by_type 须全量: {x}");
            assert_eq!(x["modules"], serde_json::json!([{"module": "api-gateway", "count": 3}, {"module": "index-svc", "count": 1}]));
        }
        // 分页
        let p1 = list(root.clone(), &[("limit", "2")]).await;
        let p3 = list(root.clone(), &[("limit", "2"), ("offset", "4")]).await;
        assert_eq!((p1["total"].as_u64().unwrap(), sids(&p1)), (5, vec!["a1", "a2"]));
        assert_eq!((p3["total"].as_u64().unwrap(), sids(&p3)), (5, vec!["b1"]));
        assert_eq!(list(root.clone(), &[("limit", "500")]).await["items"].as_array().unwrap().len(), 5);
        assert_eq!(list(root.clone(), &[("offset", "99")]).await["items"], serde_json::json!([]));
    }

    /// 没有模块归属的记忆 module 为 null，且出现在「全部模块」里
    #[tokio::test]
    async fn t9_list_module_null_without_attribution() {
        let (_g, dir) = fx("nomod");
        dataset(&dir);
        let v = list(axum::http::HeaderMap::new(), &[]).await;
        let a3 = v["items"].as_array().unwrap().iter().find(|x| x["id"] == "a3").unwrap();
        assert_eq!(a3["module"], serde_json::json!(null), "无归属为 null: {a3}");
        assert!(v["items"].as_array().unwrap().iter().all(|x| x.get("module").is_some()), "每行都带 module 键");
        // 旁表为空：全部 null、modules 为空数组，列表照常
        Connection::open(dir.join("kernel.db")).unwrap().execute("DELETE FROM memory_modules", []).unwrap();
        let e = list(axum::http::HeaderMap::new(), &[]).await;
        assert_eq!((e["total"].as_u64().unwrap(), e["modules"].as_str().is_none()), (5, true));
        assert!(e["items"].as_array().unwrap().iter().all(|x| x["module"].is_null()));
    }

    /// 批量确认：条数、claim_status、last_confirmed、source_grounding 空则写非空则保留
    #[tokio::test]
    async fn t9_confirm_batch_writes_status_and_grounding() {
        let (_g, dir) = fx("confirm");
        dataset(&dir);
        Connection::open(dir.join("memory.db")).unwrap().execute_batch(
            "UPDATE memories SET source_grounding='旧出处原文' WHERE id='a2';").unwrap();
        let r = confirm(axum::http::HeaderMap::new(), serde_json::json!({
            "ids": ["a1", "a2", "a3"], "grounding": "  逐条对照工单 1000001 核实  "})).await;
        assert_eq!(r["ok"], serde_json::json!(true), "{r}");
        assert_eq!(r["updated"], serde_json::json!(3));
        assert_eq!(r["skipped"], serde_json::json!([]));
        let bid = r["batch_id"].as_str().unwrap();
        assert!(bid.starts_with("mm_") && bid.len() == 13, "批号 mm_<10 位>: {bid}");
        for id in ["a1", "a2", "a3"] {
            assert_eq!(mem_col(&dir, id, "claim_status"), "asserted", "{id}");
            assert!(!mem_col(&dir, id, "last_confirmed").is_empty(), "last_confirmed 须写入: {id}");
        }
        assert_eq!(mem_col(&dir, "a1", "source_grounding"), "逐条对照工单 1000001 核实", "空则写（trim）");
        assert_eq!(mem_col(&dir, "a2", "source_grounding"), "旧出处原文", "非空保留原值");
        // 未选中的不动
        assert_eq!(mem_col(&dir, "a4", "claim_status"), "unverified");
        assert_eq!(mem_col(&dir, "a4", "last_confirmed"), "");
        // 审计：一条 memory.claim_review_batch，带批号与条数
        let (action, target, details): (String, String, String) = Connection::open(dir.join("memory.db")).unwrap()
            .query_row("SELECT action,target_id,details FROM audit_log", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!((action.as_str(), target.as_str()), ("memory.claim_review_batch", bid));
        let d: serde_json::Value = serde_json::from_str(&details).unwrap();
        assert_eq!((d["updated"].as_u64().unwrap(), d["total"].as_u64().unwrap()), (3, 3));
    }

    /// 入参校验：依据为空 / ids 为空 / 超过 200 / 有重复 一律拒绝且零写入
    #[tokio::test]
    async fn t9_confirm_batch_rejects_bad_input() {
        let (_g, dir) = fx("reject");
        dataset(&dir);
        let root = axum::http::HeaderMap::new();
        let many: Vec<String> = (0..201).map(|i| format!("x{i}")).collect();
        for (name, body) in [
            ("依据为空", serde_json::json!({"ids": ["a1"], "grounding": "   "})),
            ("ids 为空", serde_json::json!({"ids": [], "grounding": "依据"})),
            ("ids 缺失", serde_json::json!({"grounding": "依据"})),
            ("超过 200", serde_json::json!({"ids": many, "grounding": "依据"})),
            ("有重复", serde_json::json!({"ids": ["a1", "a1"], "grounding": "依据"})),
            ("id 为空串", serde_json::json!({"ids": [""], "grounding": "依据"})),
        ] {
            let r = confirm(root.clone(), body.clone()).await;
            assert_eq!(r["ok"], serde_json::json!(false), "{name}: {body}");
            let want = match name {
                "依据为空" => "依据", "ids 为空" | "ids 缺失" => "ids", "超过 200" => "最多",
                "有重复" => "重复", _ => "非空字符串",
            };
            assert!(r["error"].as_str().unwrap_or("").contains(want), "{name} 的错误要说在点上（应含「{want}」）: {r}");
        }
        assert_eq!(mem_col(&dir, "a1", "claim_status"), "unverified", "拒收不得落库");
        // 恰 200 个不重复 id 合法（都是不存在的 id → 全部跳过）
        let ok200: Vec<String> = (0..200).map(|i| format!("x{i}")).collect();
        let r = confirm(root, serde_json::json!({"ids": ok200, "grounding": "依据"})).await;
        assert_eq!(r["ok"], serde_json::json!(true), "{r}");
        assert_eq!((r["updated"].as_u64().unwrap(), r["skipped"].as_array().unwrap().len()), (0, 200));
    }

    /// 已不是未验证的 id 被跳过并出现在 skipped；非活跃与不存在的 id 同样跳过
    #[tokio::test]
    async fn t9_confirm_batch_skips_non_unverified() {
        let (_g, dir) = fx("skip");
        dataset(&dir);
        let r = confirm(axum::http::HeaderMap::new(), serde_json::json!({
            "ids": ["v1", "s1", "ghost", "a1"], "grounding": "依据"})).await;
        assert_eq!(r["updated"], serde_json::json!(1), "{r}");
        let sk: std::collections::HashMap<String, String> = r["skipped"].as_array().unwrap().iter()
            .map(|s| (s["id"].as_str().unwrap().to_string(), s["reason"].as_str().unwrap().to_string())).collect();
        assert_eq!(sk.len(), 3, "{r}");
        // 跳过的原因要分得清：已确认的、已下线的、不存在的各是各的说法
        assert!(sk["v1"].contains("非未验证"), "v1 已确认过: {}", sk["v1"]);
        assert!(sk["s1"].contains("非活跃"), "s1 已下线: {}", sk["s1"]);
        assert!(sk["ghost"].contains("不存在"), "{}", sk["ghost"]);
        assert_eq!(mem_col(&dir, "v1", "claim_status"), "asserted", "已确认的不动");
        assert_eq!(mem_col(&dir, "v1", "last_confirmed"), "");
        assert_eq!(mem_col(&dir, "s1", "claim_status"), "unverified", "非活跃的不动");
        assert_eq!(mem_col(&dir, "a1", "claim_status"), "asserted");
    }

    /// 流水：每条改动都有行、共用批号；meta_rollback 按批号回滚后 claim_status 与 source_grounding 复原
    #[tokio::test]
    async fn t9_ledger_rows_and_meta_rollback_restores() {
        let (_g, dir) = fx("rollback");
        dataset(&dir);
        let mc = Connection::open(dir.join("memory.db")).unwrap();
        mc.execute_batch("UPDATE memories SET source_grounding='旧出处原文' WHERE id='a2';").unwrap();
        let r = confirm(axum::http::HeaderMap::new(), serde_json::json!({
            "ids": ["a1", "a2", "v1"], "grounding": "新依据"})).await;
        let bid = r["batch_id"].as_str().unwrap().to_string();
        // 账本行：a1 两行（claim_status + source_grounding）、a2 一行（出处保留不入账）、v1 无行
        let rows: Vec<(String, String, Option<String>, String, String)> = mc.prepare(
            "SELECT mem_id,field,old_value,new_value,batch_id FROM memory_meta_ledger ORDER BY id")
            .unwrap().query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
            .unwrap().collect::<Result<_, _>>().unwrap();
        assert_eq!(rows, vec![
            ("a1".into(), "claim_status".into(), Some("unverified".into()), "asserted".into(), bid.clone()),
            ("a1".into(), "source_grounding".into(), Some("".into()), "新依据".into(), bid.clone()),
            ("a2".into(), "claim_status".into(), Some("unverified".into()), "asserted".into(), bid.clone()),
        ]);
        assert_eq!(mc.query_row("SELECT COUNT(*) FROM memory_meta_ledger WHERE rolled_back_at<>''", [], |x| x.get::<_, i64>(0)).unwrap(), 0);
        // 按批号回滚
        let mut kernel = Connection::open(dir.join("kernel.db")).unwrap();
        let rb = crate::adjudicate::rollback_memory_meta_on(&mut kernel, dir.join("memory.db").to_str().unwrap(), &bid).unwrap();
        assert_eq!((rb["ok"].as_bool().unwrap(), rb["rolled_back"].as_u64().unwrap(), rb["skipped_changed"].as_u64().unwrap()),
                   (true, 3, 0), "{rb}");
        assert_eq!(mem_col(&dir, "a1", "claim_status"), "unverified");
        assert_eq!(mem_col(&dir, "a2", "claim_status"), "unverified");
        assert_eq!(mem_col(&dir, "a1", "source_grounding"), "", "空旧值复原为空");
        assert_eq!(mem_col(&dir, "a2", "source_grounding"), "旧出处原文", "未改动的出处仍是原值");
        assert_eq!(mem_col(&dir, "v1", "claim_status"), "asserted", "不在批里的不动");
        assert_eq!(mc.query_row("SELECT COUNT(*) FROM memory_meta_ledger WHERE rolled_back_at=''", [], |x| x.get::<_, i64>(0)).unwrap(), 0);
    }

    /// 身份 key（授权 alpha）：读不到、也改不到 beta 空间的记忆
    #[tokio::test]
    async fn t9_identity_key_scoped_to_authorized_spaces() {
        let (_g, dir) = fx("scope");
        dataset(&dir);
        let h = id_headers();
        let v = list(h.clone(), &[]).await;
        assert_eq!(v["ok"], serde_json::json!(true), "{v}");
        assert_eq!((v["total"].as_u64().unwrap(), sids(&v)), (4, vec!["a1", "a2", "a3", "a4"]), "beta 行不得读出: {v}");
        assert_eq!(v["by_type"], serde_json::json!({"fact": 2, "lesson": 1, "decision": 1}), "计数只算授权空间: {v}");
        assert_eq!(v["modules"], serde_json::json!([{"module": "api-gateway", "count": 2}, {"module": "index-svc", "count": 1}]));
        assert_eq!(list(h.clone(), &[("type", "fact")]).await["total"], serde_json::json!(2));
        assert_eq!(list(h.clone(), &[("module", "api-gateway")]).await["total"], serde_json::json!(2));

        // 含越权 id → 整批拒绝、零写入
        let r = confirm(h.clone(), serde_json::json!({"ids": ["a1", "b1"], "grounding": "依据"})).await;
        assert_eq!(r["ok"], serde_json::json!(false), "{r}");
        assert!(r["error"].as_str().unwrap_or("").contains("含不可确认的记忆"), "越权与不存在用同一句文案: {r}");
        for id in ["a1", "b1"] { assert_eq!(mem_col(&dir, id, "claim_status"), "unverified", "整批拒绝: {id}"); }
        // 查不到的 id 同样整批拒绝，不是「跳过」——否则越权与不存在的反应不一样，成了存在性探针
        let r = confirm(h.clone(), serde_json::json!({"ids": ["a2", "ghost"], "grounding": "依据"})).await;
        assert_eq!(r["ok"], serde_json::json!(false), "{r}");
        assert!(r["error"].as_str().unwrap_or("").contains("含不可确认的记忆"), "不分不存在与越权的文案: {r}");
        assert_eq!(mem_col(&dir, "a2", "claim_status"), "unverified", "整批拒绝、零写入");
        // 授权空间内的 id 正常确认
        let ok = confirm(h, serde_json::json!({"ids": ["a1", "a3"], "grounding": "依据"})).await;
        assert_eq!((ok["ok"].as_bool().unwrap(), ok["updated"].as_u64().unwrap()), (true, 2), "{ok}");
        assert_eq!(mem_col(&dir, "b1", "claim_status"), "unverified");
    }
}

// T9 的两条路由是主人的操作面（审阅与确认），不得进身份 key 的放行名单。
#[cfg(test)]
mod exp_t9_routes_tests {
    #[test]
    fn exp_t9_routes_not_in_identity_whitelist() {
        use axum::http::Method;
        for (m, path) in [(Method::GET, "/api/v2/review/unverified"), (Method::POST, "/api/v2/review/confirm_batch")] {
            assert!(!crate::auth::identity_api_allowed(&m, path), "{path} 不得对身份密钥开放");
        }
    }

    /// The switches of the archive endpoint must be booleans; a non-boolean value is an
    /// error (for `sweep_archived` read as false, apply=true would archive legacy crystals
    /// instead of sweeping), and restore + sweep_archived are mutually exclusive.
    #[test]
    fn exp_t8_legacy_flags_must_be_bool() {
        let j = |s: &str| serde_json::from_str::<serde_json::Value>(s).unwrap();
        assert_eq!(super::legacy_flags(&j("{}")).unwrap(), (false, false, false));
        assert_eq!(super::legacy_flags(&j(r#"{"apply": true, "sweep_archived": true}"#)).unwrap(), (true, false, true));
        assert_eq!(super::legacy_flags(&j(r#"{"apply": null, "restore": true}"#)).unwrap(), (false, true, false));
        for bad in [r#"{"sweep_archived": "true"}"#, r#"{"sweep_archived": 1}"#,
            r#"{"apply": "yes", "sweep_archived": true}"#, r#"{"restore": []}"#] {
            let e = super::legacy_flags(&j(bad)).unwrap_err();
            assert!(e.contains("must be a boolean"), "{bad} -> {e}");
        }
        let e = super::legacy_flags(&j(r#"{"restore": true, "sweep_archived": true}"#)).unwrap_err();
        assert!(e.contains("cannot be combined"), "{e}");
    }

    #[test]
    fn t63_promote_pending_skill_without_embedder() {
        let k = rusqlite::Connection::open_in_memory().unwrap();
        let m = rusqlite::Connection::open_in_memory().unwrap();
        k.execute_batch(
            "CREATE TABLE pending(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT, importance REAL, confidence REAL, source_ref TEXT, created_at TEXT, space_id TEXT DEFAULT 'default');
             CREATE TABLE outbox(id INTEGER PRIMARY KEY AUTOINCREMENT, space_id TEXT, obj_type TEXT, obj_id TEXT, op TEXT, base_rev INTEGER, new_rev INTEGER, payload TEXT, device_id TEXT, created_at TEXT, sent_at TEXT DEFAULT '');
             INSERT INTO pending VALUES ('pend_sk_1', 'Release Checklist', '## Steps\n1. Check CI', 'skill', 0.7, 0.9, 'skill_discover', '2026-12-29', 'default');
             INSERT INTO pending VALUES ('pend_sk_2', 'Release Checklist', '## Steps\n1. Duplicate', 'skill', 0.7, 0.9, 'skill_discover', '2026-12-29', 'default');"
        ).unwrap();
        let r1 = super::promote_pending_skill_on(
            &k,
            &m,
            "pend_sk_1",
            "Release Checklist",
            "## Steps\n1. Check CI",
            "skill_discover",
        );
        assert_eq!(r1["ok"], true);
        assert_eq!(r1["kind"], "skill");
        let n_skills: i64 = m.query_row("SELECT COUNT(*) FROM skills WHERE name='Release Checklist' AND enabled=1", [], |r| r.get(0)).unwrap();
        assert_eq!(n_skills, 1);
        let n_pend_left: i64 = k.query_row("SELECT COUNT(*) FROM pending WHERE id='pend_sk_1'", [], |r| r.get(0)).unwrap();
        assert_eq!(n_pend_left, 0);

        let r2 = super::promote_pending_skill_on(
            &k,
            &m,
            "pend_sk_2",
            "Release Checklist",
            "## Steps\n1. Duplicate",
            "skill_discover",
        );
        assert_eq!(r2["ok"], false);
        assert_eq!(r2["reason"], "duplicate");
    }
}
