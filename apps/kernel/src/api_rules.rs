//! 结构拆分（大文件治理）：自 lib.rs serve 体内按域迁出——纯结构搬移零行为
//! 变化。
use crate::*;
use axum::Json;
// ═══ ：规则栈管理 + 上下文包 ═══
// 二批：learned 自动提议（insights 联动）——手动触发，人工确认链不变
pub(crate) async fn rules_propose_auto_api() -> Json<serde_json::Value> {
    let m = mem_db();
    Json(rule_propose_from_insights(&m))
}

pub(crate) async fn rules_api(axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String,String>>)
    -> Json<serde_json::Value> {
    let conn = mem_db(); guidance_ensure(&conn); rule_outcomes_ensure(&conn);
    let space = q.get("space").cloned().unwrap_or_default();
    let status = q.get("status").cloned().unwrap_or_default();
    let mut sql = String::from("SELECT id,scope,space_id,kind,title,content,status,confidence,evidence,updated_at FROM guidance_rules");
    let mut conds: Vec<&str> = Vec::new();
    let mut params: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
    if !status.is_empty() { conds.push("status=?"); params.push(Box::new(status.clone())); }
    if !space.is_empty() { conds.push("(scope!='space' OR space_id=?)"); params.push(Box::new(space.clone())); }
    if !conds.is_empty() { sql.push_str(" WHERE "); sql.push_str(&conds.join(" AND ")); }
    sql.push_str(" ORDER BY scope, updated_at");
    let mut rows: Vec<serde_json::Value> = Vec::new();
    if let Ok(mut st) = conn.prepare(&sql) {
        let pr: Vec<&dyn rusqlite::ToSql> = params.iter().map(|b| b.as_ref()).collect();
        if let Ok(it) = st.query_map(pr.as_slice(), |r| Ok(serde_json::json!({
            "id": r.get::<_,String>(0)?, "scope": r.get::<_,String>(1)?, "space_id": r.get::<_,String>(2)?,
            "kind": r.get::<_,String>(3)?, "title": r.get::<_,String>(4)?, "content": r.get::<_,String>(5)?,
            "status": r.get::<_,String>(6)?, "confidence": r.get::<_,f64>(7)?,
            "evidence": serde_json::from_str::<serde_json::Value>(&r.get::<_,String>(8)?).unwrap_or(serde_json::json!([])),
            "updated_at": r.get::<_,String>(9)? }))) {
            rows.extend(it.filter_map(row_ok));
        }
    }
    // 附加 outcome 四态计数徽标数据（UI 规则栈页渲染）
    {
        let mut counts: std::collections::HashMap<String, serde_json::Value> = std::collections::HashMap::new();
        if let Ok(mut st) = conn.prepare(
            "SELECT rule_id, outcome, COUNT(*) FROM rule_outcomes GROUP BY rule_id, outcome") {
            for (rid, oc, n) in st.query_map([], |r|
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)))
                    .map(|it| it.filter_map(row_ok).collect::<Vec<_>>()).unwrap_or_default() {
                counts.entry(rid).or_insert_with(|| {
                    let mut d = serde_json::Map::new();
                    for k in RULE_OUTCOME_SET { d.insert(k.to_string(), serde_json::json!(0)); }
                    serde_json::Value::Object(d)
                })[oc.as_str()] = serde_json::json!(n);
            }
        }
        for r in rows.iter_mut() {
            if let Some(id) = r["id"].as_str() {
                r["outcomes"] = counts.get(id).cloned()
                    .unwrap_or_else(|| rule_outcome_counts(&conn, id));
            }
        }
    }
    Json(serde_json::json!({"rules": rows, "stack": rules_stack(&conn, &space)}))
}
pub(crate) async fn rules_post(axum::Json(p): axum::Json<serde_json::Value>) -> Json<serde_json::Value> {
    match rules_add_on(&mem_db(), &p, "app") {
        Ok(v) => Json(v),
        Err(e) => Json(serde_json::json!({"error": e})),
    }
}
pub(crate) async fn rules_act_api(axum::Json(p): axum::Json<serde_json::Value>) -> Json<serde_json::Value> {
    let id = p["id"].as_str().unwrap_or_default().to_string();
    let action = p["action"].as_str().unwrap_or_default().to_string();
    let expected = p["expected_status"].as_str().unwrap_or_default().to_string();
    if id.is_empty() || expected.is_empty() { return Json(serde_json::json!({"error": "id/expected_status 必填"})); }
    match rules_act_on(&mem_db(), &id, &action, &expected, "app") {
        Ok(v) => Json(v),
        Err(e) => Json(serde_json::json!({"error": e})),
    }
}
/// scope_spaces 参数解析（授权空间集注入链消费端）。
/// GET=逗号串（call_kernel 注入）、POST 体另支持字符串数组（既有 形态）；
/// 空/缺失 → None（root/本机全量口径）。该参数只可能收窄不可能放宽：身份直连时
/// principal 优先（本函数值被忽略），机器令牌路径由 /mcp 分发层权威注入。
/// M2项4：含通配 "*" 归一 None（root 轨）——与 G2 write_scope_spaces
/// 同语义。红=现状 Some(["*"]) 按字面空间过滤，组装层规则栈/洞察/记忆逐段空渲染
/// （「"*" 查无数据」家族）；通配=全空间授权语义，按 root 全权处理。
pub(crate) fn scope_spaces_parse(raw: &str) -> Option<Vec<String>> {
    let list: Vec<String> = raw.split(',').map(str::trim)
        .filter(|s| !s.is_empty()).map(str::to_string).collect();
    (!list.is_empty()).then_some(list).filter(|v| !spaces_wildcard(v))
}

/// M2项4：scope_spaces 数组/字符串双形态统一解析（G2 通配归一入口）。
/// context_pack_api POST 体消费：数组形态（既有 形态）与字符串形态同判据，
/// 含 "*" 归一 None；抽出单源防 GET/POST 两通道口径漂移。
fn scope_spaces_from_value(v: &serde_json::Value) -> Option<Vec<String>> {
    match v {
        serde_json::Value::Array(a) => {
            let list: Vec<String> = a.iter().filter_map(|x| x.as_str())
                .map(str::to_string).filter(|s| !s.is_empty()).collect();
            (!list.is_empty()).then_some(list).filter(|v| !spaces_wildcard(v))
        }
        serde_json::Value::String(s) => scope_spaces_parse(s),
        _ => None,
    }
}

pub(crate) async fn context_bundle_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String,String>>)
    -> Json<serde_json::Value> {
    // GET 通道多空间——?space= 支持逗号分隔多空间（身份经
    // api_space_gate_multi 逐段校验；root/机器令牌按逗号拆段自限，缺省 default
    // 零变化）。身份缺省（无 space 参数/空值）注入全部授权空间——红=现状被
    // unwrap_or("default") 短路成显式 "default" 越权误拒（无 default 空间身份
    // 缺省即 403，与 TOOLS schema「缺省注入首个授权空间」文档相悖的潜伏 quirk，
    // 此处顺带修正并在设计报告说明）。
    let mut spaces: Vec<String>;
    let mut agent = q.get("agent_id").cloned().unwrap_or_default();
    // 身份调用收口——原实现对任意 agent_id/space 原样回包，
    // 身份 key 持有者可枚举他人 role/spaces（remote_identities 原样回传）与任意空间规则栈
    // 身份授权集透传组装层（rules/briefing 逐段收口）；机器令牌
    // 内部分发路径（/mcp call_kernel 权威注入 scope_spaces）同款消费
    let mut scope: Option<Vec<String>> = None;
    if let Some(p) = identity_principal_of(&headers, &uri) {
        let requested = q.get("space").map(|s| s.trim()).unwrap_or("");
        match api_space_gate_multi(requested, &p.spaces) {
            Ok(v) => spaces = v,
            Err(e) => return Json(serde_json::json!({"error": e})),
        }
        agent = p.user.clone();  // 身份视角只看本人档案
        scope = Some(p.spaces.clone());
    } else {
        let requested = q.get("space").map(|s| s.trim()).unwrap_or("");
        spaces = requested.split(',').map(str::trim).filter(|s| !s.is_empty())
            .map(str::to_string).collect();
        if spaces.is_empty() { spaces = vec!["default".into()]; }  // root 缺省零变化锚
        if let Some(raw) = q.get("scope_spaces") {
            scope = scope_spaces_parse(raw);
        }
    }
    // cwd 路由追加——cwd 是调用方输入，只作前缀匹配查询用，
    // 绝不落库、不写日志、不进审计行（安全红线，先例 context_pack 的 diff_text/ticket）。
    // 命中路由表 → 路由空间追加在 spaces 末尾（已显式请求过的不重复追加；cwd 只增不减，
    // 不改既有 space 参数语义）。权限收口闸=上文已解析的 scope：root 全权（None）放行；
    // 身份直连/机器令牌自限（Some 授权集）须包含路由空间，否则静默丢弃（不报错、不回显
    // 身份会话开在无权空间对应的目录里，拿到的仍是原样上下文包）。
    let cwd_opt = q.get("cwd").map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let bundle = tokio::task::spawn_blocking(move || {
        if let Some(cwd) = cwd_opt.as_deref() {
            if let Some(sid) = route_space_for(&mem_db(), cwd) {
                if !spaces.contains(&sid) && scope.as_deref().map_or(true, |a| a.contains(&sid)) {
                    spaces.push(sid);
                }
            }
        }
        context_bundle(&spaces, &agent, scope.as_deref())
    })
    .await
    .unwrap_or_else(|e| serde_json::json!({"error": format!("context_bundle failed: {e}")}));
    Json(bundle)
}

// ═══ 变更影响知识包（diff-aware context pack）═══
// 安全红线：diff_text/ticket 只作查询输入，绝不落库、不写日志。
pub(crate) async fn context_pack_api(headers: axum::http::HeaderMap, uri: axum::http::Uri, axum::Json(p): axum::Json<serde_json::Value>) -> Json<serde_json::Value> {
    let query = p["query"].as_str().unwrap_or_default().trim().to_string();
    let diff_text = p["diff_text"].as_str().unwrap_or_default().to_string();
    let ticket = p["ticket"].as_str().unwrap_or_default().trim().to_string();
    if query.is_empty() && diff_text.trim().is_empty() && ticket.is_empty() {
        return Json(serde_json::json!({"error": "query/diff_text/ticket 至少一项非空"}));
    }
    let depth = p["depth"].as_u64().unwrap_or(2).clamp(1, 5) as usize;
    // 身份 key 按 p.space 收口（传空串让 gate 走「未指定→注入首个授权空间」分支，
    // 原 unwrap_or("default") 使注入分支永不触发）；root 全空间
    // 身份授权集透传组装层（规则/技能/图谱逐段收口）；
    // 机器令牌内部分发路径消费 body.scope_spaces（call_kernel 既有注入）
    let principal = identity_principal_of(&headers, &uri);
    let space = match &principal {
        Some(pr) => match api_space_gate(p["space"].as_str().unwrap_or(""), &pr.spaces) {
            Ok(s) => s,
            Err(e) => return Json(serde_json::json!({"error": e})),
        },
        None => p["space"].as_str().unwrap_or("default").to_string(),
    };
    let scope: Option<Vec<String>> = match &principal {
        Some(pr) => Some(pr.spaces.clone()),
        // M2项4：双形态解析收口 scope_spaces_from_value（通配归一 None）
        None => scope_spaces_from_value(&p["scope_spaces"]),
    };
    let do_log = p["log"].as_bool().unwrap_or(true);
    let caller = crate::api_native::search_caller_of(
        principal.as_ref().map(|pr| pr.user.as_str()),
        &p,
        headers.get("x-st-caller").and_then(|v| v.to_str().ok()),
    );
    let out = context_pack_core(&space, &query, &diff_text, &ticket, depth, scope.as_deref());
    // SECURITY: only log `query` (never `diff_text` or `ticket`).
    if do_log {
        crate::related::log_search_hits("context_pack", &query, &[], &[], &caller);
    }
    Json(out)
}

// ═══ 规则 outcome 回填（有效/带偏差/失效/放弃 + 证据 URI；失效≥2 自动出 flag）═══
pub(crate) async fn rule_outcome_api(axum::extract::Path(rule_id): axum::extract::Path<String>,
                          axum::Json(p): axum::Json<serde_json::Value>) -> Json<serde_json::Value> {
    let outcome = p["outcome"].as_str().unwrap_or_default().trim().to_string();
    let evidence_uri = p["evidence_uri"].as_str().unwrap_or_default().to_string();
    if rule_id.trim().is_empty() {
        return Json(serde_json::json!({"error": "rule_id 必填"}));
    }
    match rule_outcome_record(&mem_db(), rule_id.trim(), &outcome, &evidence_uri) {
        Ok(v) => Json(v),
        Err(e) => Json(serde_json::json!({"error": e})),
    }
}

// ═══ 角色化视图（保存的过滤器，filter_json 原样存取不校验结构）═══
pub(crate) async fn views_api() -> Json<serde_json::Value> {
    // 评审修正：契约=裸数组，{"views":...} 包裹致 UI 解析失败、下拉永远为空
    Json(serde_json::json!(views_list_on(&mem_db())))
}
pub(crate) async fn views_post_api(axum::Json(p): axum::Json<serde_json::Value>) -> Json<serde_json::Value> {
    match views_create_on(&mem_db(), &p) {
        Ok(v) => Json(v),
        Err(e) => Json(serde_json::json!({"error": e})),
    }
}
pub(crate) async fn views_delete_api(axum::extract::Path(id): axum::extract::Path<String>) -> Json<serde_json::Value> {
    match views_delete_on(&mem_db(), &id) {
        Ok(v) => Json(v),
        Err(e) => Json(serde_json::json!({"error": e})),
    }
}


/// M2 一致性修正项4：scope_spaces 自限 ["*"] 字面归一 None（G2 语义统一）。
/// 红=现状（改动前）GET 通道 scope_spaces_parse("*") 返 Some(["*"])——context_bundle/
/// context_pack 组装层按字面空间 "*" 过滤，规则栈/简报/记忆逐段空渲染（「"*" 查无
/// 数据」家族，G2 write_scope_spaces 同款归一 None）；POST 数组通道同判据。
#[cfg(test)]
mod m2_scope_spaces_wildcard_tests {
    use super::*;

    /// GET 通道（逗号串）：通配归一 None；混入通配同归一；真实集/空串不变锚
    #[test]
    fn m2_get_channel_wildcard_normalized() {
        assert!(scope_spaces_parse("*").is_none(),
            "通配 [*] 须归一 None（root 轨，G2 同款；红=现状 Some([\"*\"]) 空渲染）");
        assert!(scope_spaces_parse("alpha,*").is_none(),
            "含通配的逗号串同归一 None（半截过滤同样空渲染）");
        assert_eq!(scope_spaces_parse("alpha,work"),
            Some(vec!["alpha".to_string(), "work".to_string()]), "真实空间集照常自限");
        assert!(scope_spaces_parse("").is_none(), "空串 → None 既有语义不变");
        assert!(scope_spaces_parse(" , ").is_none(), "纯空白 → None 既有语义不变");
    }

    /// POST 数组通道（scope_spaces_from_value 单源）：通配数组归一 None；真实数组/
    /// 字符串形态/缺失键不变锚
    #[test]
    fn m2_post_channel_wildcard_normalized() {
        assert!(scope_spaces_from_value(&serde_json::json!(["*"])).is_none(),
            "通配数组归一 None（红=现状 Some([\"*\"])）");
        assert!(scope_spaces_from_value(&serde_json::json!(["alpha", "*"])).is_none(),
            "含通配数组同归一 None");
        assert_eq!(scope_spaces_from_value(&serde_json::json!(["alpha"])),
            Some(vec!["alpha".to_string()]), "真实数组照常自限");
        assert_eq!(scope_spaces_from_value(&serde_json::json!("alpha,work")),
            Some(vec!["alpha".to_string(), "work".to_string()]), "字符串形态经同源解析");
        assert!(scope_spaces_from_value(&serde_json::json!(null)).is_none(),
            "缺失键（Null）→ None 既有语义不变");
        assert!(scope_spaces_from_value(&serde_json::json!([])).is_none(),
            "空数组 → None 既有语义不变");
        assert!(scope_spaces_from_value(&serde_json::json!(42)).is_none(),
            "非数组非字符串 → None 既有语义不变");
    }
}
