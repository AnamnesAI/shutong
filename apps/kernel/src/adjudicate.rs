//! 结构拆分（大文件治理）：自 queue.rs 按域迁出——纯结构搬移零行为变化
//!
use crate::*;
use crate::queue::*;
use rusqlite::Connection;
/// Phase E3：归一化作用域标签（空串=global；常见 chat/code/architecture/project:<name>）。
pub(crate) fn normalize_scope(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| if matches!(c, '\r' | '\n' | '\t') { ' ' } else { c })
        .collect();
    cleaned.trim().to_ascii_lowercase().chars().take(64).collect()
}

/// Phase E3：两记忆是否处于互不相交的显式作用域（双方非空且不等 → 不判冲突/重复）。
pub(crate) fn scopes_disjoint(a: &str, b: &str) -> bool {
    let na = normalize_scope(a);
    let nb = normalize_scope(b);
    !na.is_empty() && !nb.is_empty() && na != nb
}

/// Phase E3（OWASP ASI06）：外部/受限来源识别（含 `lib-distill:` 包装的外链来源）。
pub(crate) fn is_restricted_source(source_ref: &str) -> bool {
    let s = source_ref.trim().to_ascii_lowercase();
    let inner = s.strip_prefix("lib-distill:").unwrap_or(&s).trim_start();
    [
        "http://",
        "https://",
        "web:",
        "url:",
        "import:",
        "external:",
        "external/",
        "crawl:",
        "fetch:",
        "rss:",
        "nmem://",
    ]
    .iter()
    .any(|pfx| inner.starts_with(pfx))
}

/// Phase E3：是否受保护的人类断言（已确认 preference / decision）。
pub(crate) fn is_protected_asserted(mtype: &str, claim_status: &str) -> bool {
    matches!(
        mtype.trim().to_ascii_lowercase().as_str(),
        "preference" | "decision"
    ) && claim_status.trim().eq_ignore_ascii_case("asserted")
}

/// Phase E3：`review_auto` 防覆盖守卫——禁止自动覆盖或废止已确认的 preference/decision。
pub(crate) fn review_auto_protected_guard(
    conn: &Connection,
    action: &str,
    mids: &[String],
) -> Option<String> {
    let fetch_meta = |mid: &str| -> (String, String, String) {
        let cols: std::collections::HashSet<String> = conn
            .prepare("PRAGMA table_info(memories)")
            .ok()
            .and_then(|mut st| {
                st.query_map([], |r| r.get::<_, String>(1))
                    .ok()
                    .map(|rows| rows.flatten().collect())
            })
            .unwrap_or_default();
        let c_type = if cols.contains("type") { "COALESCE(type,'')" } else { "''" };
        let c_claim = if cols.contains("claim_status") { "COALESCE(claim_status,'')" } else { "''" };
        let c_sref = if cols.contains("source_ref") { "COALESCE(source_ref,'')" } else { "''" };
        let sql = format!("SELECT {c_type}, {c_claim}, {c_sref} FROM memories WHERE id=?1");
        conn.query_row(&sql, [mid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap_or_default()
    };
    match action {
        "keep_newer" | "keep_older" if mids.len() >= 2 => {
            let (ka, kb) = (mem_created_key(conn, &mids[0]), mem_created_key(conn, &mids[1]));
            let keep_first = (action == "keep_newer") == (ka >= kb);
            let (keep, drop) = if keep_first { (&mids[0], &mids[1]) } else { (&mids[1], &mids[0]) };
            let (drop_type, drop_claim, _) = fetch_meta(drop);
            if is_protected_asserted(&drop_type, &drop_claim) {
                let (_, keep_claim, keep_sref) = fetch_meta(keep);
                if !keep_claim.trim().eq_ignore_ascii_case("asserted") || is_restricted_source(&keep_sref) {
                    return Some(format!(
                        "受保护断言防覆盖：{drop} 为 asserted {drop_type}，竞品 {keep} 不可自动覆盖（需人工裁决）"
                    ));
                }
            }
            None
        }
        "mark_outdated" if !mids.is_empty() => {
            let mid = &mids[0];
            let (mtype, claim, _) = fetch_meta(mid);
            if is_protected_asserted(&mtype, &claim) {
                return Some(format!(
                    "受保护断言防覆盖：{mid} 为 asserted {mtype}，禁止 review_auto 自动标过时（需人工裁决）"
                ));
            }
            None
        }
        _ => None,
    }
}

/// 裁决事件确定性 id——同内容重复检测天然幂等（flags.id 主键）
pub(crate) fn evt_id(kind: &str, payload: &str) -> String {
    format!("evt-{kind}-{:08x}", fnv1a64(payload))
}

/// 审阅检测落票/复报共用核心。
/// 无既有新建 `open` 票。
/// 已有 `open` / `ignored`：不重复建也不改状态。
/// 已有 `resolved`：若属于人工明确豁免（`keep_both` / `no_change`）或「到期自动无变化」
/// 则保持终态（防同轮刚过期立刻反弹）；其余关闭原因（如 `archive_crystal` 后恢复结晶、
/// `mark_asserted` 后依据被清、手工 `resolve_flag` 后条件再成立）重开为 `open` 并刷新原因与到期窗。
pub(crate) fn upsert_detect_flag(
    m: &Connection, fid: &str, kind: &str, mem_ids_json: &str,
    reason: &str, now: &str, expires_at: &str,
) -> bool {
    let existing: Option<(String, String)> = m.query_row(
        "SELECT COALESCE(status,''), COALESCE(reason,'') FROM flags WHERE id=?1",
        [fid], |r| Ok((r.get(0)?, r.get(1)?))).ok();
    match existing {
        None => {
            let n = m.execute(
                "INSERT INTO flags(id,kind,mem_ids,reason,status,created_at,expires_at) \
                 VALUES(?,?,?,?, 'open', ?, ?)",
                rusqlite::params![fid, kind, mem_ids_json, reason, now, expires_at])
                .inspect_err(|e| log_event("warn", "db-write", &format!("flags: {e}"))).unwrap_or(0);
            n > 0
        }
        Some((st, old_reason)) if st == "resolved" => {
            if old_reason.contains("裁决：keep_both")
                || old_reason.contains("裁决：no_change")
                || old_reason.contains("到期自动无变化")
            {
                return false;
            }
            let n = m.execute(
                "UPDATE flags SET kind=?2, mem_ids=?3, reason=?4, status='open', \
                 created_at=?5, expires_at=?6 WHERE id=?1 AND status='resolved'",
                rusqlite::params![fid, kind, mem_ids_json, reason, now, expires_at])
                .inspect_err(|e| log_event("warn", "db-write", &format!("flags reopen: {e}"))).unwrap_or(0);
            if n > 0 {
                // 兼容不含 deferred_until 列的精简夹具表，最佳努力清零延后标记
                let _ = m.execute("UPDATE flags SET deferred_until='' WHERE id=?1", [fid]);
            }
            n > 0
        }
        Some(_) => false,
    }
}

/// 恢复被归档结晶时清理其历史 `stale` 避免旧终态票污染或阻断后续状态。
#[allow(dead_code)] // 供结晶恢复入口复用，当前由单元测试覆盖
pub(crate) fn crystal_restore_clear_stale_flag(m: &Connection, cid: &str) -> usize {
    let fid = evt_id("stale", cid);
    m.execute("DELETE FROM flags WHERE id=?1 AND kind='stale'", [&fid])
        .inspect_err(|e| log_event("warn", "db-write", &format!("flags clear stale: {e}"))).unwrap_or(0)
}

/// 审阅三检测器（矛盾/过时结晶/溯源缺口）——本地零配额，03:07 链第 7 件。
/// 幂等：确定性 id + INSERT OR IGNORE；到期事件自动「无变化」关闭（expired_no_change 语义）。
pub(crate) fn review_detect_native() -> Result<serde_json::Value, String> {
    let m = Connection::open(data_file("memory.db")).map_err(|e| e.to_string())?;
    // 与兄弟任务（aging/health 的 busy_timeout=8000）同口径——
    // API 侧裁决持写锁并发时整日检测静默空跑
    m.execute_batch("PRAGMA busy_timeout=8000;").map_err(|e| e.to_string())?;
    review_detect_core(&m)
}

pub(crate) fn review_detect_core(m: &Connection) -> Result<serde_json::Value, String> {
    let now = now_utc();
    let mut made = (0usize, 0usize, 0usize);
    // 0) 到期自动无变化：裁决事件超期仍 open → 自动 resolved（不静默改数据，只关事件）
    // 清场范围补 duplicate/feedback_conflict/outdated——原仅三类且 duplicate 永无
    // 到期路径（积压主因）。review_auto 健康时这些票在 7/14 天宽限已被处置（此处空转兜底）；
    // review_auto 停用或 LLM 低置信留开的30 天寿终由此清场，不再永久积压
    let expired = m.execute(
        "UPDATE flags SET status='resolved', \
         reason=reason||'（到期自动无变化）' \
         WHERE status='open' AND kind IN ('contradiction','stale','provenance','duplicate','feedback_conflict','outdated','impact') \
         AND expires_at!='' AND datetime(expires_at)<datetime('now')", []).unwrap_or(0);

    // 1) 矛盾对：challenges/contradicts 活跃链接两端都是现行记忆（不同非空 scope 允许并存不入旗）
    let has_scope = m.prepare("SELECT scope FROM memories WHERE 1=0").is_ok();
    let pair_sql = if has_scope {
        "SELECT l.src, l.dst, COALESCE(l.relation,''), COALESCE(a.scope,''), COALESCE(b.scope,'') \
         FROM links l JOIN memories a ON a.id=l.src JOIN memories b ON b.id=l.dst \
         WHERE l.relation IN ('challenges','contradicts') \
           AND COALESCE(l.status,'active') IN ('active','') \
           AND a.status='active' AND a.is_latest=1 \
           AND b.status='active' AND b.is_latest=1"
    } else {
        "SELECT l.src, l.dst, COALESCE(l.relation,''), '', '' \
         FROM links l JOIN memories a ON a.id=l.src JOIN memories b ON b.id=l.dst \
         WHERE l.relation IN ('challenges','contradicts') \
           AND COALESCE(l.status,'active') IN ('active','') \
           AND a.status='active' AND a.is_latest=1 \
           AND b.status='active' AND b.is_latest=1"
    };
    let pairs: Vec<(String, String, String, String, String)> = m.prepare(pair_sql)
        .and_then(|mut st| st.query_map([], |r|
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?,
                r.get::<_, String>(3)?, r.get::<_, String>(4)?)))
            .map(|it| it.filter_map(row_ok).collect()))
        .unwrap_or_default();
    for (src, dst, relation, sa, sb) in &pairs {
        if scopes_disjoint(sa, sb) { continue; }
        let key = if src < dst { format!("{src}|{dst}") } else { format!("{dst}|{src}") };
        let (ta, tb): (String, String) = (mem_title(m, src), mem_title(m, dst));
        let fid = evt_id("contradiction", &key);
        let reason = format!(
            "矛盾对（{relation}）：「{ta}」⇄「{tb}」。两条记忆互斥且均为现行版，请裁决保留方向（默认推荐保留较新者）；\
             裁决只改标记不改正文，完整历史保留。");
        let exp = (chrono::Utc::now() + chrono::Duration::days(30)).to_rfc3339();
        let inserted = upsert_detect_flag(
            m, &fid, "contradiction",
            &serde_json::json!([src, dst]).to_string(), &reason, &now, &exp);
        made.0 += usize::from(inserted);
    }

    // 2) 过时结晶：成员过半被取代的现行结晶 → 建议归档重新结晶
    let crystals: Vec<(String, String, String)> = m.prepare(
            "SELECT id, title, COALESCE(mem_ids,'[]') FROM crystals \
             WHERE COALESCE(archived,0)=0")
        .and_then(|mut st| st.query_map([], |r|
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))
            .map(|it| it.filter_map(row_ok).collect()))
        .unwrap_or_default();
    for (cid, title, mem_ids) in &crystals {
        let ids: Vec<String> = serde_json::from_str(mem_ids).unwrap_or_default();
        if ids.len() < CRYSTAL_MIN_CLUSTER { continue; }
        // 失效计数含物理删除成员（sleep_maintenance 归档后行不存在，
        // 原查询计 0 漏报）——改为「行存在且仍现行」才不计失效
        // 比较须 CAST 成文本。运行库 memories.is_latest 是 TEXT 列（历史迁移遗留，
        // 存量 '1'/'0' 均为文本）而代码 DDL 写的是 INTEGER；COALESCE(...) 的结果没有类型
        // 亲和性，原写法 COALESCE(is_latest,1)=1 里文本 '1' 与整数 1 永不相等 → 每条源记忆
        // 都被计为失效、每颗结晶都被判过时并被 review_auto 自动归档（误归档
        // 60 颗）。CAST 后整数列（新库/测试库）与文本列（运行库）结果一致。
        let superseded: usize = ids.iter().filter(|id| {
            let active: i64 = m.query_row(
                "SELECT COUNT(*) FROM memories WHERE id=?1 AND status!='superseded' \
                 AND CAST(COALESCE(is_latest,1) AS TEXT)='1'",
                rusqlite::params![*id], |r| r.get(0)).unwrap_or(0);
            active == 0
        }).count();
        if superseded * 2 <= ids.len() { continue; }  // 严格过半
        let fid = evt_id("stale", cid);
        let reason = format!(
            "过时结晶：「{title}」的 {superseded}/{ids_len} 条源记忆已被取代，结论可能失真。\
             推荐归档旧结晶（archived=1，可追溯不删除），随后自然重结晶。"
            , ids_len = ids.len());
        let exp = (chrono::Utc::now() + chrono::Duration::days(30)).to_rfc3339();
        let inserted = upsert_detect_flag(
            m, &fid, "stale",
            &serde_json::json!([cid]).to_string(), &reason, &now, &exp);
        made.1 += usize::from(inserted);
    }

    // 3) 溯源缺口：来源派生的事实型现行记忆缺 claim_status 或 source_grounding（接 立项）
    let gaps: Vec<(String, String, String)> = m.prepare(
            "SELECT id, COALESCE(claim_status,''), COALESCE(source_grounding,'') FROM memories \
             WHERE status='active' AND is_latest=1 AND type='fact' \
               AND COALESCE(source_ref,'')!='' \
               AND (COALESCE(claim_status,'')='' OR COALESCE(source_grounding,'')='') \
               AND NOT EXISTS (SELECT 1 FROM flags f WHERE f.status='open' \
                 AND f.kind='provenance' \
                 AND instr(f.mem_ids, char(34)||memories.id||char(34))>0) \
             LIMIT 10")
        .and_then(|mut st| st.query_map([], |r|
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))
            .map(|it| it.filter_map(row_ok).collect()))
        .unwrap_or_default();
    for (mid, claim_status, grounding) in &gaps {
        let fid = evt_id("provenance", mid);
        let mut codes: Vec<&str> = vec![];
        if claim_status.is_empty() { codes.push("missing_claim_status"); }
        if grounding.is_empty() { codes.push("missing_source_grounding"); }
        let title = mem_title(m, &mid);
        let reason = format!(
            "溯源缺口（{}）：来源派生事实「{}」缺 {}，请补一句依据后标 asserted，或降级 unverified。\
             推荐动作：mark_asserted。",
            codes.join("+"), title,
            if codes.len() == 2 { "claim_status 与 source_grounding" } else { codes[0] });
        let exp = (chrono::Utc::now() + chrono::Duration::days(30)).to_rfc3339();
        let inserted = upsert_detect_flag(
            m, &fid, "provenance",
            &serde_json::json!([mid]).to_string(), &reason, &now, &exp);
        made.2 += usize::from(inserted);
    }
    Ok(serde_json::json!({"ok": true, "expired_auto_closed": expired,
        "contradiction": made.0, "stale": made.1, "provenance": made.2}))
}

pub(crate) fn mem_title(m: &Connection, id: &str) -> String {
    m.query_row("SELECT COALESCE(title,'') FROM memories WHERE id=?", [id],
        |r| r.get(0)).unwrap_or_default()
}

/// 日审限额公式——⌈积压/30 + 增速×0.5⌉ 钳位 [36, 216]（量级对齐旧版基础/上限）
pub(crate) fn gov_daily_limit(backlog: i64, per_day_new: f64) -> i64 {
    ((backlog as f64 / 30.0 + per_day_new * 0.5).ceil() as i64).clamp(36, 216)
}

/// 涉事对象状态指纹——预览后记忆/结晶被旁路修改则指纹变化，旧票失效（409 退回预览）。
/// CF-1：加参 flag_id——entity_canon 的方向载体是 flag reason（非 mem_ids，见
/// canon_reason_canonical 核证），指纹须含 reason 才能封「预览后同组重跑换向」窗口。
pub(crate) fn evt_state_fp(conn: &Connection, kind: &str, flag_id: &str, mids: &[String]) -> String {
    match kind {
        "entity_canon" => {
            // CF-1：指纹=flag reason（方向锚：同组重跑置信变化可换向）+ kernel.db
            // entity_canon 现行映射（旁路写入 manual/llm/规则行 → 旧票失效 409）。
            // kernel.db 不可达退化空段（保守：可用性抖动宁可 409 重预览，不放旧票）
            let reason: String = conn.query_row(
                "SELECT COALESCE(reason,'') FROM flags WHERE id=?", [flag_id],
                |r| r.get(0)).unwrap_or_default();
            let canon = Connection::open(kernel_db()).ok()
                .map(|kc| mids.iter().filter_map(|mid| kc.query_row(
                    "SELECT canonical||'|'||source FROM entity_canon WHERE variant=?",
                    [mid], |r| r.get::<_, String>(0)).ok()
                    .map(|s| format!("{mid}={s}"))).collect::<Vec<_>>().join("||"))
                .unwrap_or_default();
            format!("reason={reason}||canon={canon}")
        }
        "stale" => mids.first().map(|cid| {
            let (arch, mem_ids): (i64, String) = conn.query_row(
                "SELECT COALESCE(archived,0), COALESCE(mem_ids,'[]') FROM crystals WHERE id=?",
                [cid], |r| Ok((r.get(0)?, r.get(1)?))).unwrap_or_default();
            let members: Vec<String> = serde_json::from_str(&mem_ids).unwrap_or_default();
            let st: Vec<String> = members.iter().map(|mid| {
                let (s, il): (String, String) = conn.query_row(
                    "SELECT COALESCE(status,''), COALESCE(CAST(is_latest AS TEXT),'') \
                     FROM memories WHERE id=?", [mid],
                    |r| Ok((r.get(0)?, r.get(1)?))).unwrap_or_default();
                format!("{mid}:{s}:{il}")
            }).collect();
            format!("{cid}|{arch}|{}", st.join(","))
        }).unwrap_or_default(),
        _ => mids.iter().map(|mid| {
            let (st, il, sup, cs, sg): (String, String, String, String, String) = conn.query_row(
                "SELECT COALESCE(status,''), COALESCE(CAST(is_latest AS TEXT),''), \
                 COALESCE(supersedes,''), COALESCE(claim_status,''), COALESCE(source_grounding,'') \
                 FROM memories WHERE id=?", [mid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).unwrap_or_default();
            format!("{mid}|{st}|{il}|{sup}|{cs}|{sg}")
        }).collect::<Vec<_>>().join("||"),
    }
}

/// 裁决 plan 票（无状态）——{flag_id}|{action}|{UTC 日}|{状态指纹} FNV 哈希。
/// 当日有效、换动作即失效、数据变动即失效；无盐哈希仅本地单用户防误触/防过期不承担对抗性安全。
pub(crate) fn evt_plan_id(conn: &Connection, kind: &str, flag_id: &str, action: &str, mids: &[String]) -> String {
    let day = chrono::Utc::now().format("%Y-%m-%d").to_string();
    format!("plan-{:016x}",
        fnv1a64(&format!("{flag_id}|{action}|{day}|{}", evt_state_fp(conn, kind, flag_id, mids))))
}

/// 动作×事件类型合法性（no_change 对三类裁决事件通用）
pub(crate) fn evt_action_allowed(kind: &str, action: &str) -> bool {
    matches!((kind, action),
        ("contradiction", "keep_newer" | "keep_older" | "keep_both")
        | ("duplicate", "keep_newer" | "keep_older" | "keep_both")
        | ("stale", "archive_crystal")
        | ("provenance", "mark_asserted" | "mark_unverified")
        // 单记忆反馈类事件（反馈矛盾/连续无用）——原误挂 contradiction 双记忆
        // 契约，审阅中心点 keep_newer 即 409「缺两条涉事记忆」（f_evolv_* 观测表明）
        | ("feedback_conflict" | "outdated", "mark_outdated")
        // CF-1：实体归一确认并入——merge 仅 entity_canon（防其他类误用
        // 误写归一行）；方向解析/写入见 evt_apply_inner merge 分支
        | ("entity_canon", "merge")
        | (_, "no_change"))
}

/// 裁决两段式——无 confirm_plan_id（或不匹配）= 预览（零写入）；匹配 = 应用并关事件。
/// 应用前重查 flag 仍 open：数据/状态变动后旧票自动 409，绝不静默改。
pub(crate) fn adjudicate_evt(conn: &Connection, flag_id: &str, action: &str,
                  confirm_plan_id: &str) -> Result<serde_json::Value, String> {
    let (kind, mem_ids): (String, String) = conn.query_row(
        "SELECT kind, COALESCE(mem_ids,'[]') FROM flags WHERE id=? AND status='open'",
        [flag_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(|_| "裁决事件不存在或已关闭".to_string())?;
    if !evt_action_allowed(&kind, action) {
        return Err(format!("动作 {action} 不适用于 {kind} 事件"));
    }
    let mids: Vec<String> = serde_json::from_str(&mem_ids).unwrap_or_default();
    let changes = evt_plan_changes(conn, &kind, flag_id, action, &mids)?;
    let plan_id = evt_plan_id(conn, &kind, flag_id, action, &mids);
    // 带票应用但票不匹配（数据变动/跨 UTC 日/换动作）必须
    // 显式 409 退回——原实现静默重出 preview，前端把「确认被拒」当「首次预览」，
    // 与 action_contract 自述的「数据变动后自动失效（409）」不符
    if !confirm_plan_id.is_empty() && confirm_plan_id != plan_id {
        return Err(format!(
            "裁决票已失效（对象状态已变化或跨日），请重新预览核对——新票 {plan_id}"));
    }
    if confirm_plan_id.is_empty() {
        return Ok(serde_json::json!({"ok": true, "phase": "preview", "plan_id": plan_id,
            "flag_id": flag_id, "action": action, "changes": changes,
            "hint": "确认无误后带 confirm_plan_id 重发应用；plan 当日有效，事件状态变动后失效"}));
    }
    let effect = evt_apply(conn, flag_id, action, &mids, &kind)?;
    Ok(serde_json::json!({"ok": true, "phase": "applied", "plan_id": plan_id,
        "flag_id": flag_id, "action": action, "effect": effect}))
}

/// 预览变更清单（纯读）
pub(crate) fn evt_plan_changes(conn: &Connection, _kind: &str, flag_id: &str, action: &str,
                    mids: &[String]) -> Result<Vec<String>, String> {
    let close = format!("裁决事件 {flag_id} → resolved（留痕「裁决：{action}」）");
    match action {
        "keep_newer" | "keep_older" => {
            if mids.len() < 2 { return Err("裁决事件缺两条涉事记忆".into()); }
            // 归一化比较（混格式字典序会留错边，见 mem_created_key）
            let (ka, kb) = (mem_created_key(conn, &mids[0]), mem_created_key(conn, &mids[1]));
            let (keep, drop) = if (action == "keep_newer") == (ka >= kb) {
                (&mids[0], &mids[1]) } else { (&mids[1], &mids[0]) };
            Ok(vec![
                format!("记忆「{}」→ status=superseded、is_latest=0、supersedes={}",
                    mem_title(conn, drop), drop),
                format!("记忆「{}」保持现行（created_at={}）", mem_title(conn, keep), mem_created(conn, keep)),
                close,
            ])
        }
        "keep_both" => Ok(vec!["数据零修改".into(), close]),
        "mark_outdated" => {
            let mid = mids.first().ok_or("反馈事件缺记忆 id")?;
            Ok(vec![
                format!("记忆「{}」→ status=superseded、is_latest=0（待新版本记忆补位）",
                    mem_title(conn, mid)),
                "正文未删，演化链可回放；建议随后 remember 新口径".into(),
                close,
            ])
        }
        "archive_crystal" => {
            let cid = mids.first().ok_or("stale 事件缺结晶 id")?;
            let title: String = conn.query_row("SELECT COALESCE(title,'') FROM crystals WHERE id=?",
                [cid], |r| r.get(0)).unwrap_or_default();
            Ok(vec![format!("结晶「{title}」→ archived=1（列表/检索退场，数据可追溯不删除）"), close])
        }
        "mark_asserted" | "mark_unverified" => {
            let mid = mids.first().ok_or("溯源事件缺记忆 id")?;
            let cs = if action == "mark_asserted" { "asserted" } else { "unverified" };
            let mut ch = vec![format!(
                "记忆「{}」→ claim_status={cs}", mem_title(conn, mid))];
            if action == "mark_asserted" {
                ch.push(format!("source_grounding ← 「人工裁决 {flag_id} 确认」"));
            }
            ch.push(close);
            Ok(ch)
        }
        "no_change" => Ok(vec!["数据零修改".into(), close]),
        // CF-1：实体归一确认并入——方向取 reason 锚点（mem_ids 全排序
        // 无方向语义）；逐变体列写入行/既有行让位，预览纯读零写入
        "merge" => {
            let reason: String = conn.query_row(
                "SELECT COALESCE(reason,'') FROM flags WHERE id=?", [flag_id],
                |r| r.get(0)).map_err(|e| format!("事件留言不可读: {e}"))?;
            let canonical = crate::canon::canon_reason_canonical(&reason).ok_or_else(|| format!(
                "无法从事件留言解析归一方向（缺「→ 建议并入「X」」锚点，flag_id={flag_id}）\
                 ——本动作不猜方向，请人工到图谱页核对后处理"))?;
            let variants: Vec<&String> = mids.iter().filter(|m| *m != &canonical).collect();
            if variants.is_empty() {
                return Err("实体归一事件缺变体（mem_ids 仅含 canonical 自身），无需并入".into());
            }
            let existing: std::collections::HashMap<String, (String, String)> =
                Connection::open(kernel_db()).ok().map(|kc|
                    variants.iter().filter_map(|v| kc.query_row(
                        "SELECT canonical, source FROM entity_canon WHERE variant=?", [v],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).ok()
                        .map(|(c, s)| ((*v).clone(), (c, s)))).collect()).unwrap_or_default();
            let mut ch: Vec<String> = variants.iter().map(|v| match existing.get(*v) {
                Some((c, s)) => format!("entity_canon：「{v}」已有归一行 →「{c}」（source={s}）\
                    ——manual 不覆盖，保持现状"),
                None => format!("entity_canon：「{v}」→「{canonical}」（source=manual，优先级最高）"),
            }).collect();
            ch.push("派生层（entities/cooccur）重建随应用入队（既有 entities_rebuild 任务）".into());
            ch.push(close);
            Ok(ch)
        }
        _ => Err(format!("未知动作 {action}")),
    }
}

pub(crate) fn mem_created(conn: &Connection, id: &str) -> String {
    conn.query_row("SELECT COALESCE(created_at,'') FROM memories WHERE id=?", [id],
        |r| r.get(0)).unwrap_or_default()
}

/// created_at 归一化为可比较键——运行库两种格式并存（remember 主路径
/// `07:25:32` 空格本地时 vs 提炼/同步路径 RFC3339 `…T…+00:00`），裸字典序
/// 比较时空格(0x20)<T(0x54) 使空格格式恒判旧，keep_newer 会留错边。归一化：两种格式
/// 都解析为 UTC epoch 秒，解析失败退化字典序（返回 (epoch, 原串) 双元组做稳定全序）。
pub(crate) fn mem_created_key(conn: &Connection, id: &str) -> (i64, String) {
    let raw = mem_created(conn, id);
    let ts = parse_created_ts(&raw).unwrap_or(i64::MIN);
    (ts, raw.clone())
}

/// created_at 解析（纯函数）：RFC3339（含小数秒/时区）→ "%Y-%m-%d %H:%M:%S"（按 UTC）→ 失败 None
pub(crate) fn parse_created_ts(s: &str) -> Option<i64> {
    if s.is_empty() { return None }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return Some(dt.timestamp())
    }
    chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").ok()
        .map(|n| n.and_utc().timestamp())
}

/// 应用裁决（写库 + 关事件 + 审计，事务化防半成品）；调用方保证动作×类型已校验、flag 已确认 open
pub(crate) fn evt_apply(conn: &Connection, flag_id: &str, action: &str, mids: &[String],
             kind: &str) -> Result<String, String> {
    conn.execute_batch("BEGIN IMMEDIATE").map_err(|e| format!("事务开启失败: {e}"))?;
    let result = match evt_apply_inner(conn, flag_id, action, mids, kind) {
        Ok(effect) => {
            conn.execute_batch("COMMIT").map_err(|e| format!("事务提交失败: {e}"))?;
            Ok(effect)
        }
        Err(e) => { let _ = conn.execute_batch("ROLLBACK"); Err(e) }
    };
    // CF-1：merge 落地后入队既有 entities_rebuild 队列任务（kg.rs entities_rebuild_core
    // 经 canon_map_load 消费 entity_canon——N1 既有链路；日链不含本任务，须显式入队；
    // queue_conn+queue_add_insert 与 queue_add_api 同核心）。COMMIT 后执行且失败不回滚
    // 裁决：manual 行已落地，重建可由 refresh_kernel 等周期任务兜底，warn 留痕。
    if result.is_ok() && action == "merge" {
        if let Some(kc) = queue_conn() {
            if let Err(e) = queue_add_insert(&kc, "entities_rebuild",
                "实体归一确认并入后派生层重建", "[\"entities_rebuild\"]") {
                log_event("warn", "queue",
                    &format!("merge 后 entities_rebuild 入队失败（待周期任务兜底）: {e}"));
            }
        }
    }
    result
}

pub(crate) fn evt_apply_inner(conn: &Connection, flag_id: &str, action: &str, mids: &[String],
                   kind: &str) -> Result<String, String> {
    // open 检查此前在事务外——并发异动作（keep_newer 与
    // keep_older 各自持有效票）双双通过校验后串行落库，两条记忆都被 superseded、无现行版。
    // 事务内重查 + close 行数校验，0 行即并发已被处理，ROLLBACK 退出。
    let still_open: i64 = conn.query_row(
        "SELECT COUNT(*) FROM flags WHERE id=? AND status='open'", [flag_id],
        |r| r.get(0)).map_err(|e| e.to_string())?;
    if still_open == 0 { return Err("裁决事件已被并发处理（或已关闭），请刷新列表".into()); }
    let close = |conn: &Connection| -> Result<(), String> {
        let n = conn.execute(
            "UPDATE flags SET status='resolved', reason=reason||? WHERE id=? AND status='open'",
            rusqlite::params![format!("（裁决：{action} @ {}）",
                chrono::Utc::now().format("%Y-%m-%d")), flag_id])
            .map_err(|e| e.to_string())?;
        if n == 0 { return Err("裁决事件已被并发处理（或已关闭），请刷新列表".into()); }
        Ok(())
    };
    let effect = match action {
        "keep_newer" | "keep_older" => {
            if mids.len() < 2 { return Err("裁决事件缺两条涉事记忆".into()); }
            // 归一化比较（与 evt_plan_changes 同款）
            let (ka, kb) = (mem_created_key(conn, &mids[0]), mem_created_key(conn, &mids[1]));
            // keep_newer：留新弃旧；keep_older：留旧弃新
            let keep_first = (action == "keep_newer") == (ka >= kb);
            let (keep, drop) = if keep_first { (&mids[0], &mids[1]) } else { (&mids[1], &mids[0]) };
            conn.execute(
                "UPDATE memories SET status='superseded',is_latest=0,supersedes=?,relation='replaces' WHERE id=?",
                rusqlite::params![keep, drop]).map_err(|e| e.to_string())?;
            // superseded 不同步镜像=被取代记忆仍被向量召回（ 同款）；
            // 失败留痕（镜像 status 过滤是召回闸，静默失败=复活此处形态）
            if let Err(e) = Connection::open(kernel_db())
                .and_then(|kc| kc.execute("UPDATE memories SET status='superseded' WHERE id=?", [drop]).map(|_| ())) {
                log_event("warn", "mirror", &format!("裁决 superseded 镜像同步失败（检索仍会命中，待 refresh 兜底）: {e}"));
            }
            format!("已裁决：保留「{}」为现行，「{}」标 superseded（正文未动，历史可回放）",
                mem_title(conn, keep), mem_title(conn, drop))
        }
        "keep_both" => "已确认并存（数据零修改，事件关闭留痕）".into(),
        "mark_outdated" => {
            let mid = mids.first().ok_or("反馈事件缺记忆 id")?;
            conn.execute(
                "UPDATE memories SET status='superseded',is_latest=0 WHERE id=?",
                [mid]).map_err(|e| e.to_string())?;
            if let Err(e) = Connection::open(kernel_db())
                .and_then(|kc| kc.execute("UPDATE memories SET status='superseded' WHERE id=?", [mid]).map(|_| ())) {
                log_event("warn", "mirror", &format!("mark_outdated 镜像同步失败（检索仍会命中，待 refresh 兜底）: {e}"));
            }
            format!("已标记「{}」为过时（superseded，正文保留）；建议 remember 新口径补位",
                mem_title(conn, mid))
        }
        "archive_crystal" => {
            let cid = mids.first().ok_or("stale 事件缺结晶 id")?;
            conn.execute("UPDATE crystals SET archived=1 WHERE id=?", [cid])
                .map_err(|e| e.to_string())?;
            "旧结晶已归档（archived=1，列表/检索退场，可追溯）".into()
        }
        "mark_asserted" | "mark_unverified" => {
            let mid = mids.first().ok_or("溯源事件缺记忆 id")?;
            let cs = if action == "mark_asserted" { "asserted" } else { "unverified" };
            if action == "mark_asserted" {
                conn.execute(
                    "UPDATE memories SET claim_status='asserted', source_grounding=? WHERE id=?",
                    rusqlite::params![format!("人工裁决 {flag_id} 确认"), mid])
                    .map_err(|e| e.to_string())?;
            } else {
                conn.execute("UPDATE memories SET claim_status='unverified' WHERE id=?", [mid])
                    .map_err(|e| e.to_string())?;
            }
            format!("已标 {cs}（溯源缺口关闭）")
        }
        "no_change" => "无需处理（数据零修改，事件关闭）".into(),
        // CF-1：实体归一确认并入——方向解析（reason 锚点，mem_ids 全排
        // 序无方向语义）→ kernel.db entity_canon 写 manual 行。INSERT OR IGNORE：manual
        // 优先级最高（canon.rs 优先级序 manual>llm>规则），不覆盖已有行、重放幂等；
        // 规则重灌只清 ticket/casefold/sep 来源行，manual 行永久存活。写入走独立
        // kernel.db 连接（与 keep_newer 镜像段同款跨库形态——内存库回滚不追写）。
        "merge" => {
            let reason: String = conn.query_row(
                "SELECT COALESCE(reason,'') FROM flags WHERE id=?", [flag_id],
                |r| r.get(0)).map_err(|e| e.to_string())?;
            let canonical = crate::canon::canon_reason_canonical(&reason).ok_or_else(|| format!(
                "无法从事件留言解析归一方向（缺「→ 建议并入「X」」锚点，flag_id={flag_id}）\
                 ——未写入，本动作不猜方向，请人工到图谱页核对后处理"))?;
            let variants: Vec<&String> = mids.iter().filter(|m| *m != &canonical).collect();
            if variants.is_empty() {
                return Err("实体归一事件缺变体（mem_ids 仅含 canonical 自身），未写入".into());
            }
            let kconn = Connection::open(kernel_db())
                .map_err(|e| format!("kernel.db 不可达，归一行未写入: {e}"))?;
            kconn.execute_batch("PRAGMA busy_timeout=8000;").map_err(|e| e.to_string())?;
            crate::canon::entity_canon_ensure(&kconn).map_err(|e| e)?;
            let mut written = 0usize;
            let mut kept = 0usize;
            for v in &variants {
                let n = kconn.execute(
                    "INSERT OR IGNORE INTO entity_canon(canonical,variant,source,created_at) \
                     VALUES(?,?,'manual',?)",
                    rusqlite::params![canonical, v, now_utc()]).map_err(|e| e.to_string())?;
                if n > 0 { written += 1 } else { kept += 1 }
            }
            format!("已确认并入：{written} 个变体 →「{canonical}」（manual 行，优先级最高）{}\
                ；派生层重建已入队（entities_rebuild）",
                if kept > 0 { format!("，既有 {kept} 行让位不覆盖") } else { String::new() })
        }
        _ => return Err(format!("未知动作 {action}")),
    };
    close(conn)?;
    conn.execute(
        "INSERT INTO audit_log(ts,user,action,target_id,details) VALUES(datetime('now'),?,?,?,?)",
        rusqlite::params![format!("review/{flag_id}"), format!("evt.{action}"),
            mids.first().cloned().unwrap_or_default(),
            serde_json::json!({"kind": kind, "phase": "applied"}).to_string()])
        .inspect_err(|e| log_event("warn", "db-write", &format!("audit_log: {e}"))).ok();
    Ok(effect)
}

// ═══ ：审阅到期自动裁决（review_auto）═══
// 设计：。双计时器——AI 宽限（分档 7/14 天）与票
// 寿终 expires_at（30 天，检测器写入）解耦；自动只碰可逆动作；AI 从不「关闭」判不了的票
// （低置信/LLM 不可用 → 留 open 到自然到期，review_detect 第 0 步清场兜底）；contradiction
// 永留人工。全部动作走人工同款两段式 adjudicate_evt——状态指纹/409/镜像同步/关票留痕
// 零新副作用面；AI 留痕双件（flag reason 前缀 + audit_log user='review_auto'）与人裁可区分。

/// AI 可动手的分档宽限期（天）；不在表内（contradiction/unverified/stale_task 等）= 永不自动
fn review_auto_grace_days(kind: &str) -> i64 {
    match kind {
        "feedback_conflict" | "outdated" => 7,
        "stale" | "duplicate" | "provenance" => 14,
        _ => i64::MAX,
    }
}

/// 每轮上限缺省（与 memory_aging 缺省 20 同风格——防单轮大动作，日链节奏自然限流）
const REVIEW_AUTO_PER_ROUND_DEFAULT: usize = 10;

/// 每轮上限三层配置——ST_REVIEW_AUTO_PER_ROUND > config review_auto_per_round > 默认 10。
/// 0/非法值逐层回落（与 agent.rs agent_run_cap 同款小函数；跨票不共享文件，各自内联）
fn review_auto_per_round() -> usize {
    if let Ok(v) = std::env::var("ST_REVIEW_AUTO_PER_ROUND") {
        if let Ok(n) = v.trim().parse::<usize>() { if n > 0 { return n; } }
    }
    read_config()["review_auto_per_round"].as_u64().filter(|v| *v > 0)
        .map_or(REVIEW_AUTO_PER_ROUND_DEFAULT, |v| v as usize)
}

/// config 杀闸：review_auto=false 关闭。缺省 true（与 intel_on 缺省 false 相反——本功能
/// 应用户「91 条积压」诉求上线即生效，关掉才是需要显式表达的状态）
fn review_auto_enabled() -> bool {
    read_config()["review_auto"].as_bool().unwrap_or(true)
}

/// duplicate LLM 复核输出解析（纯函数）：容错提取 {...} 段 → (action, confidence, rationale)；
/// 解析失败/动作非法 → None（调用方按「判不了」处理，不动作不关票）
fn dup_judge_parse(out: &str) -> Option<(String, f64, String)> {
    let seg = &out[out.find('{')?..=out.rfind('}')?];
    let v: serde_json::Value = serde_json::from_str(seg).ok()?;
    let action = v["action"].as_str()?.to_string();
    if !matches!(action.as_str(), "keep_newer" | "no_change") { return None; }
    let confidence = v["confidence"].as_f64()?;
    let rationale = v["rationale"].as_str().unwrap_or("").to_string();
    Some((action, confidence.clamp(0.0, 1.0), rationale))
}

/// duplicate LLM 复核。None=模型不可用（日池耗尽/无供应商/闸拒绝）→ 调用方留票跳过下轮再试。
/// 只裁 keep_newer / no_change——留哪条边由 evt_apply 的 mem_created_key 归一化比较确定性
/// 决定（AI 不自选边，与人工同款）。置信阈值 0.85 在调用方判定。
fn dup_judge_llm(conn: &Connection, mids: &[String]) -> Option<(String, f64, String)> {
    if mids.len() < 2 { return Some(("no_change".into(), 0.0, "涉事记忆不足两条".into())); }
    let fetch = |mid: &str| -> Option<(String, String, String)> { conn.query_row(
        "SELECT COALESCE(title,''), COALESCE(content,''), COALESCE(created_at,'') FROM memories WHERE id=?",
        [mid], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))).ok() };
    let (ta, ca, _) = fetch(&mids[0])?;
    let (tb, cb, _) = fetch(&mids[1])?;
    let clip = |s: &str| if s.chars().count() > 1200 {
        let t: String = s.chars().take(1200).collect(); format!("{t}…") } else { s.to_string() };
    let system = "你是记忆库到期审阅的自动裁决助手。两条记忆已被向量检测判定疑似重复（余弦>0.90）。\
判断它们是否表达同一事实/决策/偏好（旧版信息被新版完全覆盖也算重复），还是互补的不同信息。\
明确重复输出 {\"action\":\"keep_newer\",\"confidence\":0到1,\"rationale\":\"一句话理由\"}；\
不确定、部分重叠或信息互补输出 {\"action\":\"no_change\",\"confidence\":0到1,\"rationale\":\"一句话理由\"}。\
confidence≥0.85 的 keep_newer 才会被执行；只输出一个 JSON 对象，不要输出其他文字。";
    let user = format!("记忆A（标题：{ta}）：\n{}\n\n记忆B（标题：{tb}）：\n{}", clip(&ca), clip(&cb));
    let out = llm_chat_as(system, &user, 400, "review_auto")?;
    dup_judge_parse(&out)
}

/// review_auto 任务体：捞宽限期到点的 open 按矩阵经两段式自动处置。
/// backlog=true 忽略宽限期（存量清积压手动触发）；dry_run=true 只出清单零写入。
pub(crate) fn review_auto_run(backlog: bool, dry_run: bool) -> Result<serde_json::Value, String> {
    if !review_auto_enabled() {
        return Ok(serde_json::json!({"skipped": "review_auto disabled（config review_auto=false）"}));
    }
    let conn = Connection::open(data_file("memory.db")).map_err(|e| e.to_string())?;
    // 与 review_detect_native 同口径：API 侧裁决持写锁并发时整轮静默空跑
    conn.execute_batch("PRAGMA busy_timeout=8000;").map_err(|e| e.to_string())?;
    let now = chrono::Utc::now().timestamp();
    // stale 不再自动处置——「过半源记忆被取代」只说明有了更新表述，不证明结晶结论失真，
    // 且纯计数无内容复核；2026-10 类型比较 bug 期间它把 60 颗结晶无依据归档。stale 票永留人工
    // （到期由 review_detect 第 0 步「无变化」关不动结晶），人工 archive_crystal 路径不变。
    let rows: Vec<(String, String, String, String)> = conn.prepare(
        "SELECT id, kind, COALESCE(mem_ids,'[]'), COALESCE(created_at,'') FROM flags \
         WHERE status='open' AND kind IN ('duplicate','provenance','feedback_conflict','outdated') \
         ORDER BY created_at")
        .map_err(|e| e.to_string())?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .map_err(|e| e.to_string())?.filter_map(row_ok).collect();
    let mut acted: Vec<serde_json::Value> = vec![];
    let mut planned: Vec<serde_json::Value> = vec![];
    let mut skipped: Vec<serde_json::Value> = vec![];
    let mut considered = 0usize;
    let per_round = review_auto_per_round();  // 0.6.154：三层配置（env > config > 默认）
    for (fid, kind, mem_ids, created) in rows {
        if acted.len() + planned.len() >= per_round { break; }
        let age_days = parse_created_ts(&created).map(|ts| (now - ts) / 86_400).unwrap_or(0);
        if !backlog && age_days < review_auto_grace_days(&kind) { continue; }
        let mids: Vec<String> = serde_json::from_str(&mem_ids).unwrap_or_default();
        // duplicate 先 LLM 复核；判不了（模型不可用/低置信/no_change）一律留 open——
        // AI 只执行判得了的，不关闭判不了的，自然到期由 review_detect 第 0 步清场
        let (action, conf, rationale) = if kind == "duplicate" {
            match dup_judge_llm(&conn, &mids) {
                None => { skipped.push(serde_json::json!(
                    {"flag": fid, "kind": kind, "why": "llm_unavailable"})); continue; }
                Some((a, c, r)) if a == "no_change" || c < 0.85 => {
                    skipped.push(serde_json::json!(
                        {"flag": fid, "kind": kind, "why": "low_confidence",
                         "confidence": c, "rationale": r})); continue; }
                Some(v) => v,
            }
        } else {
            match kind.as_str() {
                "feedback_conflict" | "outdated" => ("mark_outdated".to_string(), 1.0,
                    "用户反馈驱动（矛盾反馈/连续无用）".to_string()),
                "provenance" => ("mark_unverified".to_string(), 1.0,
                    "溯源缺口满宽限期无人补，降级处理".to_string()),
                _ => unreachable!("SQL 已按 kind IN 过滤"),
            }
        };
        if let Some(detail) = review_auto_protected_guard(&conn, &action, &mids) {
            skipped.push(serde_json::json!({
                "flag": fid, "kind": kind, "action": action,
                "why": "protected_asserted_guard", "detail": detail
            }));
            continue;
        }
        considered += 1;
        if dry_run {
            planned.push(serde_json::json!(
                {"flag": fid, "kind": kind, "age_days": age_days, "action": action,
                 "confidence": conf, "rationale": rationale}));
            continue;
        }
        // 两段式（人工同款路径）：preview 拿当日票 → 带票应用；人先处理/数据变动 → Err 跳过留 open
        let plan_id = match adjudicate_evt(&conn, &fid, &action, "") {
            Ok(v) => v["plan_id"].as_str().unwrap_or_default().to_string(),
            Err(e) => { skipped.push(serde_json::json!(
                {"flag": fid, "kind": kind, "why": format!("preview 失败: {e}")})); continue; }
        };
        match adjudicate_evt(&conn, &fid, &action, &plan_id) {
            Ok(_) => {
                // AI 留痕双件：flag reason 标记（审阅中心可见）+ 独立审计行（与人裁 user=review/{fid} 区分）
                conn.execute("UPDATE flags SET reason=reason||'（AI 到期裁决）' WHERE id=?", [&fid])
                    .inspect_err(|e| log_event("warn", "review-auto",
                        &format!("flag AI 标记写入失败: {e}"))).ok();
                conn.execute(
                    "INSERT INTO audit_log(ts,user,action,target_id,details) VALUES(datetime('now'),'review_auto',?,?,?)",
                    rusqlite::params![format!("auto.{action}"), mids.first().cloned().unwrap_or_default(),
                        serde_json::json!({"flag": fid, "kind": kind, "confidence": conf,
                            "rationale": rationale, "grace_days": review_auto_grace_days(&kind),
                            "age_days": age_days}).to_string()])
                    .inspect_err(|e| log_event("warn", "review-auto",
                        &format!("review_auto 审计写入失败: {e}"))).ok();
                acted.push(serde_json::json!(
                    {"flag": fid, "kind": kind, "action": action, "confidence": conf}));
            }
            Err(e) => skipped.push(serde_json::json!(
                {"flag": fid, "kind": kind, "why": format!("应用失败（并发/状态变动，留人工）: {e}")})),
        }
    }
    Ok(serde_json::json!({"ok": true, "dry_run": dry_run, "backlog": backlog,
        "considered": considered, "acted": acted, "planned": planned, "skipped": skipped,
        "cap": per_round}))
}

// ═══ ：反馈矛盾单记忆事件契约 ═══
#[cfg(test)]
mod t147_feedback_conflict_tests {
    use super::*;
    use crate::Connection;

    fn fx() -> Connection {
        // evt_apply 的镜像同步开 kernel_db——钉 ST_HOME 防触生产
        let _g = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_t147_{}", &crate::uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE flags(id TEXT PRIMARY KEY, kind TEXT, mem_ids TEXT, reason TEXT,
               status TEXT, created_at TEXT, expires_at TEXT, deferred_until TEXT DEFAULT '');
             CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL DEFAULT 0.5, labels TEXT DEFAULT '', source_ref TEXT DEFAULT '',
               created_at TEXT DEFAULT '', status TEXT DEFAULT 'active', owner TEXT DEFAULT 'shared',
               claim_status TEXT DEFAULT 'asserted', source_grounding TEXT DEFAULT '',
               space_id TEXT DEFAULT 'default',
               rev INTEGER DEFAULT 1, supersedes TEXT DEFAULT '', is_latest INTEGER DEFAULT 1,
               relation TEXT DEFAULT '', updated_at TEXT DEFAULT '');").unwrap();
        c
    }

    #[test]
    fn t147_feedback_conflict_mark_outdated_full_chain() {
        let c = fx();
        c.execute("INSERT INTO memories(id,title,content,created_at) VALUES('mem_x1','旧口径','旧内容','2026-10-01T00:00:00+00:00')", []).unwrap();
        c.execute("INSERT INTO flags(id,kind,mem_ids,reason,status,created_at,expires_at) VALUES('f_evolv_x1','feedback_conflict','[\"mem_x1\"]','反馈触发矛盾: r','open','2026-10-14T00:00:00+00:00','')", []).unwrap();
        // 误用双记忆动作 → 不适用（而非 409 缺两条）
        assert!(adjudicate_evt(&c, "f_evolv_x1", "keep_newer", "").unwrap_err().contains("不适用于"));
        // 预览：单记忆语义
        let p = adjudicate_evt(&c, "f_evolv_x1", "mark_outdated", "").unwrap();
        assert_eq!(p["phase"], "preview");
        let plan_id = p["plan_id"].as_str().unwrap().to_string();
        // 应用：superseded + 镜像不可达（kernel_db 打不开→warn 留痕不炸）
        let done = adjudicate_evt(&c, "f_evolv_x1", "mark_outdated", &plan_id).unwrap();
        assert_eq!(done["phase"], "applied");
        let (st, latest): (String, i64) = c.query_row(
            "SELECT status, is_latest FROM memories WHERE id='mem_x1'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((st.as_str(), latest), ("superseded", 0));
        let fs: String = c.query_row("SELECT status FROM flags WHERE id='f_evolv_x1'", [], |r| r.get(0)).unwrap();
        assert_eq!(fs, "resolved");
        // 重复应用 → 已关闭
        assert!(adjudicate_evt(&c, "f_evolv_x1", "mark_outdated", &plan_id).unwrap_err().contains("不存在或已关闭"));
    }

    #[test]
    fn t147_outdated_kind_also_covered() {
        let c = fx();
        c.execute("INSERT INTO memories(id,title,created_at) VALUES('mem_o','无用心智','2026-09-01T00:00:00+00:00')", []).unwrap();
        c.execute("INSERT INTO flags(id,kind,mem_ids,reason,status,created_at,expires_at) VALUES('f_improve_o','outdated','[\"mem_o\"]','连续无用','open','2026-10-14T00:00:00+00:00','')", []).unwrap();
        let p = adjudicate_evt(&c, "f_improve_o", "mark_outdated", "").unwrap();
        let done = adjudicate_evt(&c, "f_improve_o", "mark_outdated", p["plan_id"].as_str().unwrap()).unwrap();
        assert_eq!(done["phase"], "applied");
        let st: String = c.query_row("SELECT status FROM memories WHERE id='mem_o'", [], |r| r.get(0)).unwrap();
        assert_eq!(st, "superseded", "dislikes 路径的 outdated 票同接裁决面");
    }
}


// ═══ ：review_auto 到期自动裁决 ═══
#[cfg(test)]
mod t148_review_auto_tests {
    use super::*;

    /// review_auto_run 自开 data_file("memory.db")——夹具须真实文件库（t147 是 in-memory，
    /// 本模块不同）。调用方先持 ST_HOME_TEST_LOCK 再调 fx（锁全程持有，防并行测试
    /// 在 fx 与 run 之间改写 ST_HOME）。
    fn fx() -> Connection {
        let dir = std::env::temp_dir().join(format!("st_t148_{}", &crate::uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        let c = Connection::open(dir.join("memory.db")).unwrap();
        c.execute_batch(
            "CREATE TABLE flags(id TEXT PRIMARY KEY, kind TEXT, mem_ids TEXT, reason TEXT,
               status TEXT, created_at TEXT, expires_at TEXT, deferred_until TEXT DEFAULT '');
             CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL DEFAULT 0.5, labels TEXT DEFAULT '', source_ref TEXT DEFAULT '',
               created_at TEXT DEFAULT '', status TEXT DEFAULT 'active', owner TEXT DEFAULT 'shared',
               claim_status TEXT DEFAULT 'asserted', source_grounding TEXT DEFAULT '',
               space_id TEXT DEFAULT 'default',
               rev INTEGER DEFAULT 1, supersedes TEXT DEFAULT '', is_latest INTEGER DEFAULT 1,
               relation TEXT DEFAULT '', updated_at TEXT DEFAULT '');
             CREATE TABLE crystals(id TEXT PRIMARY KEY, title TEXT DEFAULT '',
               mem_ids TEXT DEFAULT '[]', archived INTEGER DEFAULT 0);
             CREATE TABLE audit_log(ts TEXT, user TEXT, action TEXT, target_id TEXT, details TEXT);").unwrap();
        c
    }
    fn lock() -> std::sync::MutexGuard<'static, ()> {
        crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn days_ago(n: i64) -> String {
        (chrono::Utc::now() - chrono::Duration::days(n)).to_rfc3339()
    }
    fn add_mem(c: &Connection, id: &str, created: &str) {
        c.execute("INSERT INTO memories(id,title,content,type,created_at) VALUES(?,?,?,'fact',?)",
            rusqlite::params![id, format!("标题{id}"), format!("正文{id}"), created]).unwrap();
    }
    fn add_flag(c: &Connection, id: &str, kind: &str, mids: &[&str], created: &str) {
        c.execute(
            "INSERT INTO flags(id,kind,mem_ids,reason,status,created_at,expires_at) \
             VALUES(?,?,?,'测试票','open',?,?)",
            rusqlite::params![id, kind, serde_json::json!(mids).to_string(), created,
                (chrono::Utc::now() + chrono::Duration::days(30)).to_rfc3339()]).unwrap();
    }
    fn flag_status(c: &Connection, id: &str) -> String {
        c.query_row("SELECT status FROM flags WHERE id=?", [id], |r| r.get(0)).unwrap()
    }
    fn mem_status(c: &Connection, id: &str) -> (String, i64) {
        c.query_row("SELECT status, COALESCE(is_latest,1) FROM memories WHERE id=?", [id],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap()
    }
    fn review_auto_audit(c: &Connection) -> i64 {
        c.query_row("SELECT COUNT(*) FROM audit_log WHERE user='review_auto'", [],
            |r| r.get(0)).unwrap()
    }

    #[test]
    fn t148_grace_matrix_and_dual_timer() {
        let _g = lock();
        let c = fx();
        add_mem(&c, "m1", &days_ago(20));
        add_flag(&c, "f1", "feedback_conflict", &["m1"], &days_ago(8));  // 8d≥7d → mark_outdated
        add_mem(&c, "m2", &days_ago(20));
        add_flag(&c, "f2", "feedback_conflict", &["m2"], &days_ago(6));  // 6d<7d → 宽限未到
        add_mem(&c, "m3", &days_ago(200));
        add_mem(&c, "m4", &days_ago(200));
        add_flag(&c, "f3", "contradiction", &["m3", "m4"], &days_ago(100)); // 永不自动
        let r = review_auto_run(false, false).unwrap();
        assert_eq!(r["considered"].as_i64().unwrap(), 1);
        assert_eq!(r["acted"].as_array().unwrap().len(), 1);
        assert_eq!(flag_status(&c, "f1"), "resolved");
        let reason: String = c.query_row("SELECT reason FROM flags WHERE id='f1'", [], |r| r.get(0)).unwrap();
        assert!(reason.contains("AI 到期裁决"), "审阅中心可见 AI 标记: {reason}");
        assert_eq!(mem_status(&c, "m1"), ("superseded".to_string(), 0));
        assert_eq!(flag_status(&c, "f2"), "open", "宽限未到不动");
        assert_eq!(mem_status(&c, "m2").0, "active");
        assert_eq!(flag_status(&c, "f3"), "open", "contradiction 永留人工");
        assert_eq!(review_auto_audit(&c), 1, "AI 留痕审计行");
    }

    /// stale 永不自动归档——过宽限期、backlog 清积压两种入口都不碰结晶，票留人工。
    #[test]
    fn t148_stale_never_auto_archived() {
        let _g = lock();
        let c = fx();
        // 3 成员中 2 条已取代（严格过半）→ stale 语义成立，但取代≠结论失真
        for (mid, st) in [("cx", "superseded"), ("cy", "superseded"), ("cz", "active")] {
            c.execute("INSERT INTO memories(id,title,created_at,status,is_latest) VALUES(?,?,?,?,1)",
                rusqlite::params![mid, mid, days_ago(60), st]).unwrap();
        }
        c.execute("INSERT INTO crystals(id,title,mem_ids,archived) VALUES('cr1','旧结晶',?,0)",
            rusqlite::params![serde_json::json!(["cx", "cy", "cz"]).to_string()]).unwrap();
        add_flag(&c, "fs15", "stale", &["cr1"], &days_ago(15));
        let arch = |c: &Connection| -> i64 {
            c.query_row("SELECT COALESCE(archived,0) FROM crystals WHERE id='cr1'", [], |r| r.get(0)).unwrap()
        };
        let r = review_auto_run(false, false).unwrap();
        assert_eq!(r["considered"].as_i64().unwrap(), 0, "stale 不进自动处置: {r}");
        let r = review_auto_run(true, false).unwrap();
        assert_eq!(r["considered"].as_i64().unwrap(), 0, "backlog 入口同样不碰: {r}");
        assert_eq!(arch(&c), 0, "结晶保持活跃");
        assert_eq!(flag_status(&c, "fs15"), "open", "票留人工");
        assert_eq!(review_auto_audit(&c), 0, "无自动留痕");
        // 人工路径不变：archive_crystal 仍可归档
        let plan = adjudicate_evt(&c, "fs15", "archive_crystal", "").unwrap();
        let pid = plan["plan_id"].as_str().unwrap_or_default().to_string();
        adjudicate_evt(&c, "fs15", "archive_crystal", &pid).unwrap();
        assert_eq!(arch(&c), 1, "人工归档仍生效");
    }

    #[test]
    fn t148_dry_run_zero_writes() {
        let _g = lock();
        let c = fx();
        add_mem(&c, "m1", &days_ago(20));
        add_flag(&c, "f1", "feedback_conflict", &["m1"], &days_ago(8));
        let r = review_auto_run(false, true).unwrap();
        assert_eq!(r["planned"].as_array().unwrap().len(), 1);
        assert_eq!(r["acted"].as_array().unwrap().len(), 0);
        assert_eq!(r["considered"].as_i64().unwrap(), 1);
        assert_eq!(flag_status(&c, "f1"), "open", "dry-run 零写入");
        assert_eq!(mem_status(&c, "m1").0, "active");
        assert_eq!(review_auto_audit(&c), 0);
    }

    #[test]
    fn t148_backlog_ignores_grace() {
        let _g = lock();
        let c = fx();
        add_mem(&c, "m1", &days_ago(1));
        add_flag(&c, "f1", "feedback_conflict", &["m1"], &days_ago(0));  // 0 天——宽限远未到
        let r = review_auto_run(true, false).unwrap();
        assert_eq!(r["acted"].as_array().unwrap().len(), 1, "backlog 忽略宽限期（存量清积压）");
        assert_eq!(flag_status(&c, "f1"), "resolved");
    }

    #[test]
    fn t148_cap_ten_per_round() {
        let _g = lock();
        let c = fx();
        for i in 0..12 {
            let (m, f) = (format!("m{i}"), format!("f{i}"));
            add_mem(&c, &m, &days_ago(20));
            add_flag(&c, &f, "feedback_conflict", &[&m], &days_ago(8));
        }
        let r = review_auto_run(false, false).unwrap();
        assert_eq!(r["acted"].as_array().unwrap().len(), 10, "每轮上限 10 票防单轮大动作");
        let open: i64 = c.query_row("SELECT COUNT(*) FROM flags WHERE status='open'", [], |r| r.get(0)).unwrap();
        assert_eq!(open, 2, "剩余下轮再消化");
    }

    /// 每轮上限三层配置——env 层。ST_REVIEW_AUTO_PER_ROUND=3 时 12 票库只处置
    /// 3 票。set_var/remove_var 全程持 ST_HOME_TEST_LOCK（夹具同款锁防并行测试 env 串扰），
    /// remove_var 放断言前防 panic 泄漏污染后续测试。
    #[test]
    fn t154_env_cap_three_per_round() {
        let _g = lock();
        let c = fx();
        for i in 0..12 {
            let (m, f) = (format!("m{i}"), format!("f{i}"));
            add_mem(&c, &m, &days_ago(20));
            add_flag(&c, &f, "feedback_conflict", &[&m], &days_ago(8));
        }
        std::env::set_var("ST_REVIEW_AUTO_PER_ROUND", "3");
        let r = review_auto_run(false, false).unwrap();
        std::env::remove_var("ST_REVIEW_AUTO_PER_ROUND");
        assert_eq!(r["acted"].as_array().unwrap().len(), 3, "env 覆盖每轮上限: {r}");
        assert_eq!(r["cap"], serde_json::json!(3), "响应回显实际生效值");
        let open: i64 = c.query_row("SELECT COUNT(*) FROM flags WHERE status='open'", [], |r| r.get(0)).unwrap();
        assert_eq!(open, 9, "剩余下轮再消化");
    }

    /// 每轮上限三层配置——config 层。env 未设时 config review_auto_per_round=4
    /// 覆盖缺省 10（写入 fx 临时 ST_HOME 的 config.json，测试完随临时目录废弃）。
    #[test]
    fn t154_config_cap_four_per_round() {
        let _g = lock();
        let c = fx();
        std::fs::write(data_file("config.json"), r#"{"review_auto_per_round": 4}"#).unwrap();
        for i in 0..12 {
            let (m, f) = (format!("m{i}"), format!("f{i}"));
            add_mem(&c, &m, &days_ago(20));
            add_flag(&c, &f, "feedback_conflict", &[&m], &days_ago(8));
        }
        let r = review_auto_run(false, false).unwrap();
        assert_eq!(r["acted"].as_array().unwrap().len(), 4, "config 覆盖每轮上限: {r}");
        assert_eq!(r["cap"], serde_json::json!(4));
        let open: i64 = c.query_row("SELECT COUNT(*) FROM flags WHERE status='open'", [], |r| r.get(0)).unwrap();
        assert_eq!(open, 8, "剩余下轮再消化");
    }

    #[test]
    fn t148_duplicate_llm_unavailable_leaves_open() {
        let _g = lock();
        let c = fx();
        add_mem(&c, "d1", &days_ago(30));
        add_mem(&c, "d2", &days_ago(25));
        add_flag(&c, "fd", "duplicate", &["d1", "d2"], &days_ago(15));
        // 测试 ST_HOME 无 llm.json → llm_cfgs_id 空 → llm_chat_as=None（不触网）
        let r = review_auto_run(false, false).unwrap();
        assert_eq!(r["acted"].as_array().unwrap().len(), 0);
        let skipped = r["skipped"].as_array().unwrap();
        assert_eq!(skipped[0]["why"], "llm_unavailable", "模型不可用留 open 下轮再试");
        assert_eq!(flag_status(&c, "fd"), "open");
        assert_eq!(mem_status(&c, "d1").0, "active");
        assert_eq!(mem_status(&c, "d2").0, "active");
    }

    #[test]
    fn t148_dup_judge_parse_variants() {
        assert_eq!(
            dup_judge_parse(r#"废话 {"action":"keep_newer","confidence":0.92,"rationale":"同一决策记录两次"} 尾巴"#)
                .map(|(a, c, _)| (a, c)),
            Some(("keep_newer".to_string(), 0.92)));
        assert!(dup_judge_parse(r#"{"action":"no_change","confidence":0.4,"rationale":"互补"}"#).is_some());
        assert!(dup_judge_parse(r#"{"action":"delete_all","confidence":0.99}"#).is_none(), "动作白名单外拒绝");
        assert!(dup_judge_parse(r#"{"action":"keep_newer"}"#).is_none(), "缺 confidence 拒绝");
        assert!(dup_judge_parse("完全不是 JSON").is_none());
    }
}

// ═══ ：审阅标记可复报 + 恢复结晶清历史票 ═══
#[cfg(test)]
mod r16_5_flag_reopen_tests {
    use super::*;

    fn fx() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE flags(id TEXT PRIMARY KEY, kind TEXT, mem_ids TEXT, reason TEXT,
               status TEXT, created_at TEXT, expires_at TEXT, deferred_until TEXT DEFAULT '');
             CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT DEFAULT '', content TEXT DEFAULT '',
               type TEXT DEFAULT 'fact', importance REAL DEFAULT 0.5, labels TEXT DEFAULT '',
               source_ref TEXT DEFAULT '', created_at TEXT DEFAULT '2026-10-01T00:00:00+00:00',
               status TEXT DEFAULT 'active', owner TEXT DEFAULT 'shared',
               claim_status TEXT DEFAULT 'asserted', source_grounding TEXT DEFAULT '',
               space_id TEXT DEFAULT 'default',
               rev INTEGER DEFAULT 1, supersedes TEXT DEFAULT '', is_latest INTEGER DEFAULT 1,
               relation TEXT DEFAULT '', updated_at TEXT DEFAULT '');
             CREATE TABLE links(src TEXT, dst TEXT, relation TEXT, status TEXT DEFAULT 'active');
             CREATE TABLE crystals(id TEXT PRIMARY KEY, title TEXT DEFAULT '',
               mem_ids TEXT DEFAULT '[]', archived INTEGER DEFAULT 0);").unwrap();
        c
    }

    #[test]
    fn r16_5_stale_crystal_reopens_when_resolved_and_still_stale() {
        let c = fx();
        for id in ["s1", "s2", "s3"] {
            c.execute("INSERT INTO memories(id,title,status,is_latest) VALUES(?,?,'superseded',0)",
                [id, id]).unwrap();
        }
        c.execute("INSERT INTO crystals(id,title,mem_ids,archived) VALUES('cry_1','测试结晶','[\"s1\",\"s2\",\"s3\"]',0)", []).unwrap();
        // 首次检出 stale=1
        let r1 = review_detect_core(&c).unwrap();
        assert_eq!(r1["stale"], serde_json::json!(1));
        let fid = evt_id("stale", "cry_1");
        // 模拟 archive_crystal 关闭后再恢复结晶（archived=0），且成员仍过时
        let deferred_future = (chrono::Utc::now() + chrono::Duration::days(14))
            .format("%Y-%m-%d")
            .to_string();
        c.execute("UPDATE flags SET status='resolved', reason=reason||'（裁决：archive_crystal @ 2026-12-06）', deferred_until=? WHERE id=?", [&deferred_future, &fid]).unwrap();
        let r2 = review_detect_core(&c).unwrap();
        assert_eq!(r2["stale"], serde_json::json!(1), "已归档关闭后复原若仍过时须重开: {r2}");
        let (st, def): (String, String) = c.query_row(
            "SELECT status, deferred_until FROM flags WHERE id=?", [&fid],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(st, "open");
        assert_eq!(def, "", "重开须清 deferred_until");

        // 再次运行（已 open）：幂等不重复计数
        let r3 = review_detect_core(&c).unwrap();
        assert_eq!(r3["stale"], serde_json::json!(0));

        // 成员全部健康后手工 resolve，下次重跑不得重开
        c.execute("UPDATE memories SET status='active', is_latest=1", []).unwrap();
        c.execute("UPDATE flags SET status='resolved' WHERE id=?", [&fid]).unwrap();
        let r4 = review_detect_core(&c).unwrap();
        assert_eq!(r4["stale"], serde_json::json!(0));
        let st4: String = c.query_row("SELECT status FROM flags WHERE id=?", [&fid], |r| r.get(0)).unwrap();
        assert_eq!(st4, "resolved");
    }

    #[test]
    fn r16_5_respects_exemptions_ignored_and_expiry_no_reopen_loop() {
        let c = fx();
        c.execute("INSERT INTO memories(id,title,status,is_latest) VALUES('ca','甲','active',1),('cb','乙','active',1)", []).unwrap();
        c.execute("INSERT INTO links VALUES('ca','cb','contradicts','active')", []).unwrap();
        let key = "ca|cb";
        let fid = evt_id("contradiction", key);

        // 1) ignored 终态不重开
        let future_exp = (chrono::Utc::now() + chrono::Duration::days(30))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        c.execute("INSERT INTO flags(id,kind,mem_ids,reason,status,created_at,expires_at) VALUES(?,'contradiction','[\"ca\",\"cb\"]','手工忽略','ignored','2026-10-01T00:00:00Z',?)", [&fid, &future_exp]).unwrap();
        assert_eq!(review_detect_core(&c).unwrap()["contradiction"], serde_json::json!(0));

        // 2) keep_both 人工豁免不重开
        c.execute("UPDATE flags SET status='resolved', reason='矛盾对（裁决：keep_both @ 2026-12-01）' WHERE id=?", [&fid]).unwrap();
        assert_eq!(review_detect_core(&c).unwrap()["contradiction"], serde_json::json!(0));

        // 3) no_change 人工豁免不重开
        c.execute("UPDATE flags SET status='resolved', reason='矛盾对（裁决：no_change @ 2026-12-01）' WHERE id=?", [&fid]).unwrap();
        assert_eq!(review_detect_core(&c).unwrap()["contradiction"], serde_json::json!(0));

        // 4) 到期自动关闭（step 0 同轮刚到期）：不得在同一轮被 step 1 立即反弹重开
        c.execute("UPDATE flags SET status='open', reason='矛盾对', expires_at='2020-01-01T00:00:00Z' WHERE id=?", [&fid]).unwrap();
        let r_exp = review_detect_core(&c).unwrap();
        assert_eq!(r_exp["expired_auto_closed"], serde_json::json!(1));
        assert_eq!(r_exp["contradiction"], serde_json::json!(0), "同轮过期不得立刻反弹重开");
        let st: String = c.query_row("SELECT status FROM flags WHERE id=?", [&fid], |r| r.get(0)).unwrap();
        assert_eq!(st, "resolved");

        // 5) 非豁免（如 keep_newer 关闭后被弃记忆被重新激活）：须重开
        c.execute("UPDATE flags SET status='resolved', reason='矛盾对（裁决：keep_newer @ 2026-12-01）' WHERE id=?", [&fid]).unwrap();
        assert_eq!(review_detect_core(&c).unwrap()["contradiction"], serde_json::json!(1));
    }

    #[test]
    fn r16_5_provenance_reopens_and_crystal_restore_clears_stale_flag() {
        let c = fx();
        c.execute("INSERT INTO memories(id,title,type,source_ref,claim_status,source_grounding,status,is_latest) VALUES('mp1','事实1','fact','doc:a','asserted','','active',1)", []).unwrap();
        assert_eq!(review_detect_core(&c).unwrap()["provenance"], serde_json::json!(1));
        let pfid = evt_id("provenance", "mp1");
        c.execute("UPDATE flags SET status='resolved', reason=reason||'（裁决：mark_asserted @ 2026-12-01）' WHERE id=?", [&pfid]).unwrap();
        assert_eq!(review_detect_core(&c).unwrap()["provenance"], serde_json::json!(1), "依据仍缺时 mark_asserted 关闭后须复报");

        // crystal_restore_clear_stale_flag 只清指定结晶 stale 票
        let sf1 = evt_id("stale", "cry_a");
        let sf2 = evt_id("stale", "cry_b");
        c.execute("INSERT INTO flags(id,kind,mem_ids,reason,status,created_at,expires_at) VALUES(?,'stale','[\"cry_a\"]','r','resolved','','')", [&sf1]).unwrap();
        c.execute("INSERT INTO flags(id,kind,mem_ids,reason,status,created_at,expires_at) VALUES(?,'stale','[\"cry_b\"]','r','resolved','','')", [&sf2]).unwrap();
        assert_eq!(crystal_restore_clear_stale_flag(&c, "cry_a"), 1);
        let left: i64 = c.query_row("SELECT COUNT(*) FROM flags WHERE id IN (?,?)", [&sf1, &sf2], |r| r.get(0)).unwrap();
        assert_eq!(left, 1);
        assert!(c.query_row("SELECT status FROM flags WHERE id=?", [&sf2], |r| r.get::<_, String>(0)).is_ok());
    }
}

// ═══ duplicate 中心簇聚合与两段式批量裁决 ═══

/// 从 duplicate 标记 reason 提取相似度数值（如 `"疑似重复（相似度 0.91）…"` → `Some(0.91)`）
pub(crate) fn parse_dup_sim(reason: &str) -> Option<f64> {
    let idx = reason.find("相似度")?;
    let rest = reason[idx + "相似度".len()..].trim_start();
    let num: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    if num.is_empty() {
        return None;
    }
    let v = num.parse::<f64>().ok()?;
    (0.0..=1.0).contains(&v).then_some(v)
}

#[derive(Clone)]
struct DupEdge {
    id: String,
    a: String,
    b: String,
    mem_ids: Vec<String>,
    reason: String,
    created_at: String,
}

/// 将 open 且未处于 defer 隐藏期的 duplicate 标记按连通分量聚合成中心簇。
/// `scope`: 非 `None` 时复用 `flag_in_space_scope` 做空间可达性过滤；
/// `min_flags`: 仅返回至少包含 `min_flags` 条标记的簇（至少为 1）。
pub(crate) fn duplicate_clusters_on(
    conn: &Connection,
    scope: Option<&[String]>,
    min_flags: usize,
) -> serde_json::Value {
    let min_flags = min_flags.max(1);
    let mut stmt = match conn.prepare(
        "SELECT COALESCE(id,''), COALESCE(mem_ids,'[]'), COALESCE(reason,''), COALESCE(created_at,'') \
         FROM flags \
         WHERE kind='duplicate' AND status='open' \
           AND (COALESCE(deferred_until,'')='' OR datetime(deferred_until)<=datetime('now')) \
         ORDER BY created_at DESC, id ASC",
    ) {
        Ok(s) => s,
        Err(_) => {
            return serde_json::json!({
                "clusters": [],
                "cluster_count": 0,
                "clustered_flags": 0,
                "total_duplicate_flags": 0,
            });
        }
    };

    let rows: Vec<(String, String, String, String)> = match stmt.query_map([], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
    }) {
        Ok(it) => it.flatten().collect(),
        Err(_) => vec![],
    };

    let mut total_open_duplicate_flags = 0usize;
    let mut edges: Vec<DupEdge> = Vec::new();
    let mut adj: std::collections::BTreeMap<String, std::collections::BTreeSet<String>> =
        std::collections::BTreeMap::new();

    for (fid, raw_mids, reason, created_at) in rows {
        if let Some(allowed) = scope {
            if !crate::flag_in_space_scope(conn, &raw_mids, allowed) {
                continue;
            }
        }
        total_open_duplicate_flags += 1;
        let mids: Vec<String> = serde_json::from_str(&raw_mids).unwrap_or_default();
        if mids.len() < 2 {
            continue;
        }
        let a = mids[0].clone();
        let b = mids[1].clone();
        if a.is_empty() || b.is_empty() {
            continue;
        }
        adj.entry(a.clone()).or_default().insert(b.clone());
        adj.entry(b.clone()).or_default().insert(a.clone());
        edges.push(DupEdge {
            id: fid,
            a,
            b,
            mem_ids: mids,
            reason,
            created_at,
        });
    }

    let mut visited: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let nodes: Vec<String> = adj.keys().cloned().collect();
    struct ClusterBuilt {
        flag_count: usize,
        member_count: usize,
        hub_id: String,
        val: serde_json::Value,
    }
    let mut built: Vec<ClusterBuilt> = Vec::new();

    for start in nodes {
        if visited.contains(&start) {
            continue;
        }
        let mut comp: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        let mut queue: std::collections::VecDeque<String> = std::collections::VecDeque::new();
        visited.insert(start.clone());
        queue.push_back(start);
        while let Some(cur) = queue.pop_front() {
            comp.insert(cur.clone());
            if let Some(nbs) = adj.get(&cur) {
                for nb in nbs {
                    if visited.insert(nb.clone()) {
                        queue.push_back(nb.clone());
                    }
                }
            }
        }

        let cedges: Vec<&DupEdge> = edges
            .iter()
            .filter(|e| comp.contains(&e.a) && comp.contains(&e.b))
            .collect();
        if cedges.len() < min_flags {
            continue;
        }

        let mut flag_ids: Vec<String> = cedges.iter().map(|e| e.id.clone()).collect();
        flag_ids.sort();
        let cluster_id = format!(
            "dup_c_{:012x}",
            fnv1a64(&flag_ids.join(",")) & 0x0000_ffff_ffff_ffff
        );

        let mut deg: std::collections::BTreeMap<String, usize> =
            comp.iter().map(|m| (m.clone(), 0usize)).collect();
        let mut sims: Vec<f64> = Vec::new();
        for e in &cedges {
            *deg.entry(e.a.clone()).or_default() += 1;
            if e.b != e.a {
                *deg.entry(e.b.clone()).or_default() += 1;
            }
            if let Some(s) = parse_dup_sim(&e.reason) {
                sims.push(s);
            }
        }

        let (hub_id, hub_degree) = deg
            .iter()
            .max_by(|(id1, d1), (id2, d2)| d1.cmp(d2).then_with(|| id2.cmp(id1)))
            .map(|(id, d)| (id.clone(), *d))
            .unwrap_or_default();

        let sim_min = sims.iter().copied().reduce(f64::min);
        let sim_max = sims.iter().copied().reduce(f64::max);

        let mut ordered_members: Vec<(String, usize)> = deg.into_iter().collect();
        ordered_members.sort_by(|(id1, d1), (id2, d2)| d2.cmp(d1).then_with(|| id1.cmp(id2)));

        let members_json: Vec<serde_json::Value> = ordered_members
            .iter()
            .map(|(mid, d)| {
                let (title, created, content, status): (String, String, String, String) = conn
                    .query_row(
                        "SELECT COALESCE(title,''), COALESCE(created_at,''), COALESCE(content,''), COALESCE(status,'') \
                         FROM memories WHERE id=?",
                        [mid],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .unwrap_or_default();
                serde_json::json!({
                    "id": mid,
                    "title": title,
                    "date": created.chars().take(10).collect::<String>(),
                    "snippet": content.chars().take(100).collect::<String>(),
                    "degree": d,
                    "is_hub": mid == &hub_id,
                    "status": status,
                })
            })
            .collect();

        let hub_title = members_json
            .iter()
            .find(|m| m["id"].as_str() == Some(&hub_id))
            .and_then(|m| m["title"].as_str())
            .unwrap_or("")
            .to_string();

        let flags_json: Vec<serde_json::Value> = cedges
            .iter()
            .map(|e| {
                serde_json::json!({
                    "id": e.id,
                    "mem_ids": e.mem_ids,
                    "reason": e.reason,
                    "created_at": e.created_at,
                })
            })
            .collect();

        let rationale = if (flag_ids.len() >= 3 && ordered_members.len() >= 4)
            || sim_max.is_some_and(|s| s <= 0.925)
        {
            format!(
                "{} 条重复标记围绕中心记忆关联成簇（中心度数 {hub_degree}）；多为同域相近主题链式误连，推荐整簇「确认并存」（零改数据且不再重报）",
                flag_ids.len()
            )
        } else {
            format!(
                "{} 条重复标记共同指向同一中心记忆（共 {} 条记忆）；可整簇「确认并存」（安全保留），或确认「保留中心记忆」将其余条目转为历史版本",
                flag_ids.len(),
                ordered_members.len()
            )
        };

        let val = serde_json::json!({
            "cluster_id": cluster_id,
            "flag_count": flag_ids.len(),
            "member_count": ordered_members.len(),
            "hub_id": hub_id,
            "hub_title": hub_title,
            "hub_degree": hub_degree,
            "sim_min": sim_min,
            "sim_max": sim_max,
            "flag_ids": flag_ids,
            "members": members_json,
            "flags": flags_json,
            "recommended": "keep_both",
            "actions": ["keep_both", "keep_hub", "defer"],
            "rationale": rationale,
        });

        built.push(ClusterBuilt {
            flag_count: cedges.len(),
            member_count: ordered_members.len(),
            hub_id,
            val,
        });
    }

    built.sort_by(|a, b| {
        b.flag_count
            .cmp(&a.flag_count)
            .then_with(|| b.member_count.cmp(&a.member_count))
            .then_with(|| a.hub_id.cmp(&b.hub_id))
    });

    let clustered_flags: usize = built.iter().map(|c| c.flag_count).sum();
    let clusters: Vec<serde_json::Value> = built.into_iter().map(|c| c.val).collect();
    serde_json::json!({
        "clusters": clusters,
        "cluster_count": clusters.len(),
        "clustered_flags": clustered_flags,
        "total_duplicate_flags": total_open_duplicate_flags,
    })
}

fn cluster_state_fp(
    conn: &Connection,
    sorted_flag_ids: &[String],
    member_ids: &[String],
) -> String {
    let fpart: Vec<String> = sorted_flag_ids
        .iter()
        .map(|fid| {
            let (st, mids): (String, String) = conn
                .query_row(
                    "SELECT COALESCE(status,''), COALESCE(mem_ids,'') FROM flags WHERE id=?",
                    [fid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap_or_default();
            format!("{fid}:{st}:{mids}")
        })
        .collect();
    let mpart: Vec<String> = member_ids
        .iter()
        .map(|mid| {
            let (st, il, sup): (String, String, String) = conn
                .query_row(
                    "SELECT COALESCE(status,''), COALESCE(CAST(is_latest AS TEXT),''), COALESCE(supersedes,'') \
                     FROM memories WHERE id=?",
                    [mid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap_or_default();
            format!("{mid}:{st}:{il}:{sup}")
        })
        .collect();
    format!("f=[{}]||m=[{}]", fpart.join(","), mpart.join(","))
}

fn cluster_plan_id(sorted_flag_ids: &[String], action: &str, hub_id: &str, fp: &str) -> String {
    let day = chrono::Utc::now().format("%Y-%m-%d").to_string();
    format!(
        "cplan-{:016x}",
        fnv1a64(&format!(
            "{}|{}|{}|{}|{}",
            sorted_flag_ids.join(","),
            action,
            hub_id,
            day,
            fp
        ))
    )
}

/// 原子批量裁决 duplicate 中心簇。
/// `keep_both` / `no_change` / `keep_hub`：两段式（空 `confirm_plan_id` 返回预览票 `cplan-*`，
/// 带票匹配时于 `BEGIN IMMEDIATE` 事务内一次性提交）。
/// `defer`：单段式延期 1..=90 天，与单条 `defer` 同口径。
pub(crate) fn adjudicate_duplicate_cluster(
    conn: &Connection,
    flag_ids: &[String],
    action: &str,
    hub_id: &str,
    confirm_plan_id: &str,
    defer_days: i64,
) -> Result<serde_json::Value, String> {
    if !matches!(action, "keep_both" | "no_change" | "keep_hub" | "defer") {
        return Err(format!("不支持的簇批量动作: {action}"));
    }
    let mut fset: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for raw in flag_ids {
        let s = raw.trim();
        if !s.is_empty() {
            fset.insert(s.to_string());
        }
    }
    if fset.is_empty() {
        return Err("缺少待处理标记 flag_ids".into());
    }
    if fset.len() > 200 {
        return Err("单次簇批量裁决最多 200 条标记".into());
    }
    let sorted_fids: Vec<String> = fset.into_iter().collect();

    let mut mset: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for fid in &sorted_fids {
        let row: Option<(String, String, String)> = conn
            .query_row(
                "SELECT COALESCE(kind,''), COALESCE(status,''), COALESCE(mem_ids,'[]') FROM flags WHERE id=?",
                [fid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .ok();
        let Some((kind, status, raw_mids)) = row else {
            return Err(format!("标记 {fid} 不存在、非 duplicate 或已关闭，请刷新列表"));
        };
        if kind != "duplicate" || status != "open" {
            return Err(format!("标记 {fid} 不存在、非 duplicate 或已关闭，请刷新列表"));
        }
        for mid in serde_json::from_str::<Vec<String>>(&raw_mids).unwrap_or_default() {
            if !mid.is_empty() {
                mset.insert(mid);
            }
        }
    }
    let member_ids: Vec<String> = mset.into_iter().collect();

    if action == "defer" {
        let days = defer_days.clamp(1, 90);
        let until = (chrono::Utc::now() + chrono::Duration::days(days))
            .format("%Y-%m-%dT%H:%M:%S+00:00")
            .to_string();
        conn.execute_batch("BEGIN IMMEDIATE")
            .map_err(|e| format!("事务开启失败: {e}"))?;
        let defer_res = (|| -> Result<(), String> {
            for fid in &sorted_fids {
                let n = conn
                    .execute(
                        "UPDATE flags SET expires_at=?, deferred_until=? WHERE id=? AND kind='duplicate' AND status='open'",
                        rusqlite::params![until, until, fid],
                    )
                    .map_err(|e| e.to_string())?;
                if n != 1 {
                    return Err(format!("标记 {fid} 已被并发关闭，请刷新列表"));
                }
            }
            conn.execute(
                "INSERT INTO audit_log(ts,user,action,target_id,details) VALUES(datetime('now'),'review/cluster','cluster.defer',?,?)",
                rusqlite::params![
                    &sorted_fids[0],
                    serde_json::json!({"flag_ids": sorted_fids, "defer_days": days, "defer_until": until}).to_string()
                ],
            )
            .inspect_err(|e| log_event("warn", "db-write", &format!("audit_log: {e}"))).ok();
            Ok(())
        })();
        match defer_res {
            Ok(()) => {
                conn.execute_batch("COMMIT")
                    .map_err(|e| format!("事务提交失败: {e}"))?;
            }
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK");
                return Err(e);
            }
        }
        return Ok(serde_json::json!({
            "ok": true,
            "phase": "applied",
            "action": "defer",
            "deferred_flags": sorted_fids.len(),
            "defer_until": until,
            "effect": format!("已整簇延期 {} 条标记 {days} 天（至 {}）——期间不再列入待处理", sorted_fids.len(), &until[..10]),
        }));
    }

    let mut drop_ids: Vec<String> = Vec::new();
    let mut hub_title = String::new();
    if action == "keep_hub" {
        if hub_id.is_empty() || !member_ids.iter().any(|m| m == hub_id) {
            return Err("keep_hub 须指定簇内存在的中心记忆 hub_id".into());
        }
        let hub_row: Option<(String, String)> = conn
            .query_row(
                "SELECT COALESCE(status,''), COALESCE(title,'') FROM memories WHERE id=?",
                [hub_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok();
        let Some((hst, htitle)) = hub_row else {
            return Err(format!("中心记忆 {hub_id} 不存在或非现行状态"));
        };
        if hst != "active" {
            return Err(format!("中心记忆 {hub_id} 不存在或非现行状态"));
        }
        hub_title = htitle;
        for mid in &member_ids {
            if mid == hub_id {
                continue;
            }
            let st: String = conn
                .query_row(
                    "SELECT COALESCE(status,'') FROM memories WHERE id=?",
                    [mid],
                    |r| r.get(0),
                )
                .unwrap_or_default();
            if st == "active" {
                drop_ids.push(mid.clone());
            }
        }
        if drop_ids.is_empty() {
            return Err("簇内除中心记忆外无其他现行记忆可替代".into());
        }
    }

    let fp = cluster_state_fp(conn, &sorted_fids, &member_ids);
    let plan_id = cluster_plan_id(&sorted_fids, action, hub_id, &fp);
    if !confirm_plan_id.is_empty() && confirm_plan_id != plan_id {
        return Err(format!(
            "簇批量裁决票已失效（簇内标记或记忆状态已变化或跨日），请重新预览核对——新票 {plan_id}"
        ));
    }

    let mut changes: Vec<String> = Vec::new();
    if action == "keep_hub" {
        changes.push(format!("保留中心记忆「{hub_title}」（{hub_id}）为现行"));
        for mid in drop_ids.iter().take(15) {
            let t = mem_title(conn, mid);
            changes.push(format!(
                "记忆「{t}」（{mid}）→ status=superseded、is_latest=0、supersedes={hub_id}"
            ));
        }
        if drop_ids.len() > 15 {
            changes.push(format!("… 其余 {} 条记忆同上", drop_ids.len() - 15));
        }
        changes.push(format!(
            "批量关闭 {} 条 duplicate 标记 → resolved（裁决留痕）",
            sorted_fids.len()
        ));
    } else {
        changes.push(format!(
            "数据零修改（簇内 {} 条记忆全部保持现行）",
            member_ids.len()
        ));
        changes.push(format!(
            "批量关闭 {} 条 duplicate 标记 → resolved（裁决留痕，后续健康检查不再重报）",
            sorted_fids.len()
        ));
    }

    if confirm_plan_id.is_empty() {
        return Ok(serde_json::json!({
            "ok": true,
            "phase": "preview",
            "plan_id": plan_id,
            "action": action,
            "hub_id": hub_id,
            "flag_count": sorted_fids.len(),
            "member_count": member_ids.len(),
            "superseded_count": drop_ids.len(),
            "flag_ids": sorted_fids,
            "changes": changes,
            "hint": "确认无误后带 confirm_plan_id 重发应用；plan 当日有效，簇内任一标记或记忆变动后自动失效（409）",
        }));
    }

    let suffix = format!(
        "（簇批量裁决：{action} @ {}）",
        chrono::Utc::now().format("%Y-%m-%d")
    );
    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(|e| format!("事务开启失败: {e}"))?;
    let apply_res = (|| -> Result<(), String> {
        if action == "keep_hub" {
            let hst: String = conn
                .query_row(
                    "SELECT COALESCE(status,'') FROM memories WHERE id=?",
                    [hub_id],
                    |r| r.get(0),
                )
                .unwrap_or_default();
            if hst != "active" {
                return Err(format!("中心记忆 {hub_id} 状态已变动，请重新预览"));
            }
            for mid in &drop_ids {
                let n = conn
                    .execute(
                        "UPDATE memories SET status='superseded', is_latest=0, supersedes=?, relation='replaces' \
                         WHERE id=? AND status='active'",
                        rusqlite::params![hub_id, mid],
                    )
                    .map_err(|e| e.to_string())?;
                if n != 1 {
                    return Err(format!("记忆 {mid} 状态已并发变动，请重新预览"));
                }
            }
        }
        for fid in &sorted_fids {
            let n = conn
                .execute(
                    "UPDATE flags SET status='resolved', reason=reason||? \
                     WHERE id=? AND kind='duplicate' AND status='open'",
                    rusqlite::params![suffix, fid],
                )
                .map_err(|e| e.to_string())?;
            if n != 1 {
                return Err(format!("标记 {fid} 已被并发关闭，请刷新列表"));
            }
        }
        let target_id = if !hub_id.is_empty() { hub_id } else { &sorted_fids[0] };
        conn.execute(
            "INSERT INTO audit_log(ts,user,action,target_id,details) VALUES(datetime('now'),'review/cluster',?,?,?)",
            rusqlite::params![
                format!("cluster.{action}"),
                target_id,
                serde_json::json!({
                    "flag_ids": sorted_fids,
                    "member_ids": member_ids,
                    "superseded": drop_ids,
                    "action": action,
                })
                .to_string()
            ],
        )
        .inspect_err(|e| log_event("warn", "db-write", &format!("audit_log: {e}"))).ok();
        Ok(())
    })();

    match apply_res {
        Ok(()) => {
            conn.execute_batch("COMMIT")
                .map_err(|e| format!("事务提交失败: {e}"))?;
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(e);
        }
    }

    if action == "keep_hub" && !drop_ids.is_empty() {
        match Connection::open(kernel_db()) {
            Ok(kc) => {
                for mid in &drop_ids {
                    if let Err(e) = kc.execute("UPDATE memories SET status='superseded' WHERE id=?", [mid]) {
                        log_event(
                            "warn",
                            "mirror",
                            &format!("簇裁决 superseded 镜像同步失败({mid}): {e}"),
                        );
                    }
                }
            }
            Err(e) => {
                log_event(
                    "warn",
                    "mirror",
                    &format!("簇裁决 superseded 打开 kernel.db 失败（待 refresh 兜底）: {e}"),
                );
            }
        }
    }

    let effect = if action == "keep_hub" {
        format!(
            "已整簇裁决：保留中心记忆「{hub_title}」，{} 条关联记忆标 superseded，关闭 {} 条重复标记",
            drop_ids.len(),
            sorted_fids.len()
        )
    } else {
        format!(
            "已整簇确认并存：{} 条记忆保持现行（数据零修改），批量关闭 {} 条重复标记",
            member_ids.len(),
            sorted_fids.len()
        )
    };

    Ok(serde_json::json!({
        "ok": true,
        "phase": "applied",
        "plan_id": plan_id,
        "action": action,
        "resolved_flags": sorted_fids.len(),
        "superseded_memories": drop_ids.len(),
        "effect": effect,
    }))
}

#[cfg(test)]
mod duplicate_cluster_tests {
    use super::*;

    fn fx() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE memories(
               id TEXT PRIMARY KEY, title TEXT DEFAULT '', content TEXT DEFAULT '',
               type TEXT DEFAULT 'fact', importance REAL DEFAULT 0.5, labels TEXT DEFAULT '',
               source_ref TEXT DEFAULT '', created_at TEXT DEFAULT '2026-11-01T00:00:00+00:00',
               status TEXT DEFAULT 'active', owner TEXT DEFAULT 'shared',
               claim_status TEXT DEFAULT 'asserted', source_grounding TEXT DEFAULT '',
               space_id TEXT DEFAULT 'default', rev INTEGER DEFAULT 1,
               supersedes TEXT DEFAULT '', is_latest INTEGER DEFAULT 1,
               relation TEXT DEFAULT '', updated_at TEXT DEFAULT '');
             CREATE TABLE flags(
               id TEXT PRIMARY KEY, kind TEXT, mem_ids TEXT, reason TEXT,
               status TEXT DEFAULT 'open', created_at TEXT, expires_at TEXT DEFAULT '',
               deferred_until TEXT DEFAULT '');
             CREATE TABLE audit_log(
               ts TEXT, user TEXT, action TEXT, target_id TEXT, details TEXT);",
        )
        .unwrap();
        c
    }

    fn seed_mem(c: &Connection, id: &str, title: &str, space: &str) {
        c.execute(
            "INSERT INTO memories(id,title,content,space_id) VALUES(?,?,?,?)",
            rusqlite::params![id, title, format!("{title} 正文内容"), space],
        )
        .unwrap();
    }

    fn seed_dup(c: &Connection, fid: &str, a: &str, b: &str, sim: f64) {
        let pair = if a < b {
            serde_json::json!([a, b])
        } else {
            serde_json::json!([b, a])
        };
        let future_exp = (chrono::Utc::now() + chrono::Duration::days(30)).to_rfc3339();
        c.execute(
            "INSERT INTO flags(id,kind,mem_ids,reason,status,created_at,expires_at) \
             VALUES(?,'duplicate',?,?, 'open', '2026-12-01T00:00:00+00:00', ?)",
            rusqlite::params![
                fid,
                pair.to_string(),
                format!("疑似重复（相似度 {sim:.2}）——请人工确认后合并/替代"),
                future_exp
            ],
        )
        .unwrap();
    }

    #[test]
    fn parse_dup_sim_extracts_valid_scores() {
        assert_eq!(parse_dup_sim("疑似重复（相似度 0.91）——请人工确认"), Some(0.91));
        assert_eq!(parse_dup_sim("相似度0.90"), Some(0.90));
        assert_eq!(parse_dup_sim("无数字"), None);
    }

    #[test]
    fn duplicate_clusters_on_groups_connected_components_and_picks_hub() {
        let c = fx();
        for (id, t) in [("m1", "主题1"), ("m2", "主题2"), ("m3", "主题3"), ("m4", "主题4"),
                        ("s1", "孤对1"), ("s2", "孤对2")] {
            seed_mem(&c, id, t, "default");
        }
        // 星型/链型簇：m1 度数=3 为中心
        seed_dup(&c, "f1", "m1", "m2", 0.91);
        seed_dup(&c, "f2", "m1", "m3", 0.90);
        seed_dup(&c, "f3", "m1", "m4", 0.92);
        // 单独成对：min_flags=2 时不应成簇
        seed_dup(&c, "f4", "s1", "s2", 0.95);
        // resolved / deferred / non-duplicate 不得计入
        c.execute(
            "INSERT INTO flags(id,kind,mem_ids,reason,status,created_at,deferred_until) VALUES \
             ('f_res','duplicate','[\"m2\",\"m3\"]','相似度 0.91','resolved','2026-12-01T00:00:00+00:00',''), \
             ('f_def','duplicate','[\"m2\",\"m4\"]','相似度 0.91','open','2026-12-01T00:00:00+00:00','2099-01-01T00:00:00+00:00'), \
             ('f_con','contradiction','[\"m1\",\"s1\"]','矛盾','open','2026-12-01T00:00:00+00:00','')",
            [],
        ).unwrap();

        let v = duplicate_clusters_on(&c, None, 2);
        assert_eq!(v["cluster_count"], serde_json::json!(1));
        assert_eq!(v["clustered_flags"], serde_json::json!(3));
        assert_eq!(v["total_duplicate_flags"], serde_json::json!(4));
        let cl = &v["clusters"][0];
        assert_eq!(cl["hub_id"], serde_json::json!("m1"));
        assert_eq!(cl["hub_degree"], serde_json::json!(3));
        assert_eq!(cl["flag_count"], serde_json::json!(3));
        assert_eq!(cl["member_count"], serde_json::json!(4));
        assert_eq!(cl["sim_min"], serde_json::json!(0.90));
        assert_eq!(cl["sim_max"], serde_json::json!(0.92));
        assert_eq!(cl["recommended"], serde_json::json!("keep_both"));
    }

    #[test]
    fn duplicate_clusters_on_respects_space_scope() {
        let c = fx();
        seed_mem(&c, "a1", "A1", "alpha");
        seed_mem(&c, "a2", "A2", "alpha");
        seed_mem(&c, "a3", "A3", "alpha");
        seed_mem(&c, "b1", "B1", "beta");
        seed_dup(&c, "fa1", "a1", "a2", 0.91);
        seed_dup(&c, "fa2", "a1", "a3", 0.91);
        seed_dup(&c, "fx1", "a1", "b1", 0.91);

        let scope = vec!["alpha".to_string()];
        let v = duplicate_clusters_on(&c, Some(&scope), 2);
        assert_eq!(v["cluster_count"], serde_json::json!(1));
        assert_eq!(v["clustered_flags"], serde_json::json!(2), "跨空间 b1 标记须被隐藏: {v}");
        assert_eq!(v["total_duplicate_flags"], serde_json::json!(2));
    }

    #[test]
    fn adjudicate_cluster_keep_both_and_stale_ticket_guard() {
        let c = fx();
        for id in ["m1", "m2", "m3"] {
            seed_mem(&c, id, id, "default");
        }
        seed_dup(&c, "f1", "m1", "m2", 0.91);
        seed_dup(&c, "f2", "m1", "m3", 0.90);

        let fids = vec!["f1".to_string(), "f2".to_string()];
        let pv = adjudicate_duplicate_cluster(&c, &fids, "keep_both", "m1", "", 7).unwrap();
        assert_eq!(pv["phase"], serde_json::json!("preview"));
        let pid = pv["plan_id"].as_str().unwrap().to_string();
        assert!(pid.starts_with("cplan-"));

        // 预览阶段零写库
        let open_n: i64 = c.query_row("SELECT COUNT(*) FROM flags WHERE status='open'", [], |r| r.get(0)).unwrap();
        assert_eq!(open_n, 2);

        // 带错票应被拒绝（状态指纹门禁）
        let bad = adjudicate_duplicate_cluster(&c, &fids, "keep_both", "m1", "cplan-wrong", 7);
        assert!(bad.is_err());

        // 若中途成员状态被旁路更改，旧票失效
        c.execute("UPDATE memories SET status='archived' WHERE id='m3'", []).unwrap();
        let stale = adjudicate_duplicate_cluster(&c, &fids, "keep_both", "m1", &pid, 7);
        assert!(stale.is_err(), "状态变动后旧票须失效");
        c.execute("UPDATE memories SET status='active' WHERE id='m3'", []).unwrap();

        // 恢复原状态后旧票重新生效并一次性应用
        let ap = adjudicate_duplicate_cluster(&c, &fids, "keep_both", "m1", &pid, 7).unwrap();
        assert_eq!(ap["phase"], serde_json::json!("applied"));
        assert_eq!(ap["resolved_flags"], serde_json::json!(2));
        assert_eq!(ap["superseded_memories"], serde_json::json!(0));

        // 验证 health_pair_adjudicated 拦截后续重报，且记忆保持 active
        assert!(crate::memhealth::health_pair_adjudicated(&c, r#"["m1","m2"]"#));
        assert!(crate::memhealth::health_pair_adjudicated(&c, r#"["m1","m3"]"#));
        let active_n: i64 = c.query_row("SELECT COUNT(*) FROM memories WHERE status='active'", [], |r| r.get(0)).unwrap();
        assert_eq!(active_n, 3);
    }

    #[test]
    fn adjudicate_cluster_keep_hub_supersedes_others_and_defer_hides_cluster() {
        let _lock = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_dc_kh_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        let prev_st = std::env::var_os("ST_HOME");
        let prev_home = std::env::var_os("HOME");
        std::env::set_var("ST_HOME", &dir);
        std::env::set_var("HOME", &dir);
        Connection::open(dir.join("kernel.db"))
            .unwrap()
            .execute_batch("CREATE TABLE memories(id TEXT PRIMARY KEY, status TEXT DEFAULT 'active'); INSERT INTO memories(id) VALUES('m1'),('m2'),('m3');")
            .unwrap();

        let c = fx();
        for id in ["m1", "m2", "m3", "d1", "d2", "d3"] {
            seed_mem(&c, id, id, "default");
        }
        seed_dup(&c, "f1", "m1", "m2", 0.93);
        seed_dup(&c, "f2", "m1", "m3", 0.94);
        seed_dup(&c, "fd1", "d1", "d2", 0.91);
        seed_dup(&c, "fd2", "d1", "d3", 0.91);

        // 非簇内 hub 被拒
        let fids = vec!["f1".to_string(), "f2".to_string()];
        let bad_hub = adjudicate_duplicate_cluster(&c, &fids, "keep_hub", "d1", "", 7);
        assert!(bad_hub.is_err());

        // keep_hub 预览 → 应用
        let pv = adjudicate_duplicate_cluster(&c, &fids, "keep_hub", "m1", "", 7).unwrap();
        let pid = pv["plan_id"].as_str().unwrap().to_string();
        let ap = adjudicate_duplicate_cluster(&c, &fids, "keep_hub", "m1", &pid, 7).unwrap();
        assert_eq!(ap["superseded_memories"], serde_json::json!(2));

        let m1_st: String = c.query_row("SELECT status FROM memories WHERE id='m1'", [], |r| r.get(0)).unwrap();
        let m2_st: (String, i64, String) = c.query_row("SELECT status, is_latest, supersedes FROM memories WHERE id='m2'", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!(m1_st, "active");
        assert_eq!(m2_st, ("superseded".into(), 0, "m1".into()));

        // defer 簇隐藏
        let dfids = vec!["fd1".to_string(), "fd2".to_string()];
        let def = adjudicate_duplicate_cluster(&c, &dfids, "defer", "d1", "", 7).unwrap();
        assert_eq!(def["deferred_flags"], serde_json::json!(2));
        let clusters_after = duplicate_clusters_on(&c, None, 2);
        assert_eq!(clusters_after["cluster_count"], serde_json::json!(0), "{clusters_after}");

        match prev_st { Some(v) => std::env::set_var("ST_HOME", v), None => std::env::remove_var("ST_HOME") }
        match prev_home { Some(v) => std::env::set_var("HOME", v), None => std::env::remove_var("HOME") }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// ═══ 变更到影响面 impact_scan ═══
// 安全红线：diff 正文只作锚点抽取的输入，绝不落库/写日志/进审计——落库的只有记忆 id、
// 工单号与抽出的锚点标识符。路由（lib.rs）与 MCP 工具表（mcp_tools.rs）由维护者接线。

/// T1 停用词表：Java / Spring / 测试框架常见类型与方法名（形态上像锚点但无区分度）
const IMPACT_STOPWORDS: &[&str] = &[
    "String", "Integer", "Long", "Boolean", "Double", "Object", "List", "Map", "Set",
    "ArrayList", "HashMap", "HashSet", "Date", "Optional", "Stream", "BigDecimal", "Objects",
    "Arrays", "Collections", "StringUtils", "CollectionUtils", "LoggerFactory", "Logger",
    "System", "Math", "Thread", "Exception", "RuntimeException", "IllegalArgumentException",
    "IllegalStateException", "NullPointerException", "StringBuilder", "Iterator", "Iterable",
    "ChronoUnit", "LocalDateTime", "LocalDate", "LocalTime", "Duration", "Instant",
    "SimpleDateFormat", "JSONObject", "JSONArray", "Override", "Deprecated", "SuppressWarnings",
    "RequestParam", "ResponseBody", "PostMapping", "GetMapping", "Transactional", "Resource",
    "Value", "Qualifier", "Autowired", "Bean", "Configuration", "Scheduled", "Test", "BeforeEach",
    "AfterEach", "Assert", "Mock", "InjectMocks", "assertNotNull", "assertTrue", "assertFalse",
    "assertEquals", "toString", "asList", "getValue", "setValue", "getName", "setName",
    "getLogger", "format", "valueOf", "append", "build", "collect", "toList", "stream", "filter",
    "forEach", "isPresent", "orElse", "getOrDefault", "getString", "getObject", "getBoolean",
    "getIntValue", "getLongValue", "println", "printStackTrace",
];

/// 变更影响扫描补充：JDK / 常见库的调用名——形态上是方法调用
///（首小写、中间有大写、后跟括号），但对本项目无区分度，不当锚点。
const IMPACT_JDK_CALL_NOISE: &[&str] = &[
    "withHour", "withMinute", "withSecond", "withNano", "withDayOfMonth", "withDayOfYear",
    "withMonthValue", "withYear", "plusDays", "plusHours", "plusMinutes", "plusMonths",
    "plusSeconds", "plusWeeks", "plusYears", "minusDays", "minusHours", "minusMinutes",
    "minusMonths", "minusSeconds", "minusWeeks", "minusYears", "toLocalDate", "toLocalDateTime",
    "toLocalTime", "atStartOfDay", "atZone", "atOffset", "ofPattern", "systemDefault",
    "currentTimeMillis", "getProperty", "parseInt", "parseLong", "parseDouble", "parseBoolean",
    "substring", "toLowerCase", "toUpperCase", "replaceAll", "replaceFirst", "getStackTrace",
    "getMessage", "getLocalizedMessage", "getSimpleName", "getSuperclass", "isAssignableFrom",
    "formatDateTime", "parseDateTime", "orElseThrow", "orElseGet", "isNotEmpty", "isNotBlank",
    "isBlank", "isEmptyOrNull", "toJSONString", "parseObject", "parseArray", "getOrDefault",
];

/// 变更影响扫描：代码锚点抽取（纯函数）。ASCII 标识符里只收三类——
/// 类名（首字母大写、大写 ≥2、长 ≥5）、方法名（首字母小写且中间有大写、长 ≥8，
/// 且必须是调用点——token 之后紧跟括号；局部变量与方法名拼写上分不开，靠这一点区分）、
/// 表/索引/常量名（下划线 ≥2 且长 ≥10）。全小写词、纯数字、≥7 位十六进制（提交号）、
/// 工单号、停用词一律不收。按出现顺序去重（不分大小写），上限 40。
/// `ticket` 只用于排除自身与落票标签，不当锚点（「token 含 ticket 子串则排除」仅在
/// ticket 字符数 ≥ 4 时做——很短的 ticket 会把锚点清空）。
/// 代码锚点抽取：先丢掉以 `import ` / `package ` 开头的行（去掉行首 +/- 与空白后
/// 判断），import 语句里的类名不算本次变更的锚点。
pub(crate) fn extract_impact_anchors(diff_text: &str, ticket: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let ticket_lc = ticket.trim().to_lowercase();
    let skip_ticket_sub = ticket_lc.chars().count() >= 4;
    let body = drop_import_package_lines(diff_text);
    for (tok, call_site) in ascii_ident_tokens(&body) {
        if out.len() >= 40 { break; }
        let lower = tok.to_lowercase();
        if skip_ticket_sub && (lower == ticket_lc || lower.contains(&ticket_lc)) { continue; }
        if IMPACT_STOPWORDS.contains(&tok.as_str())
            || (call_site && IMPACT_JDK_CALL_NOISE.contains(&tok.as_str())) { continue; }
        if !is_impact_anchor(&tok, call_site) { continue; }
        if !seen.insert(lower) { continue; }
        out.push(tok);
    }
    out
}

/// 去掉 import / package 行（行首的 diff 标记 +/- 与空白剥掉后判断）。
fn drop_import_package_lines(text: &str) -> String {
    let keep: Vec<&str> = text.lines().filter(|l| {
        let t = l.trim_start().trim_start_matches(['+', '-']);
        let t = t.trim_start();
        !(t.starts_with("import ") || t.starts_with("package "))
    }).collect();
    keep.join("\n")
}

/// ASCII 标识符 token 扫描：`[A-Za-z_][A-Za-z0-9_]*`，附带「是否调用点」
/// （token 之后跳过空白紧跟 `(`）。
fn ascii_ident_tokens(text: &str) -> Vec<(String, bool)> {
    let b = text.as_bytes();
    let start_ok = |c: u8| c.is_ascii_alphabetic() || c == b'_';
    let cont_ok = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < b.len() {
        if !start_ok(b[i]) { i += 1; continue; }
        let s = i;
        while i < b.len() && cont_ok(b[i]) { i += 1; }
        let mut j = i;
        while j < b.len() && (b[j] == b' ' || b[j] == b'\t') { j += 1; }
        out.push((text[s..i].to_string(), j < b.len() && b[j] == b'('));
    }
    out
}

fn is_commit_sha_or_digits(tok: &str) -> bool {
    let d = tok.trim_start_matches('_');
    if d.is_empty() { return true; }
    if d.chars().all(|c| c.is_ascii_digit()) { return true; }
    d.len() >= 7 && d.chars().all(|c| c.is_ascii_hexdigit())
}

fn is_impact_anchor(tok: &str, call_site: bool) -> bool {
    let len = tok.len();
    if len < 5 || is_commit_sha_or_digits(tok) { return false; }
    let upper = tok.chars().filter(|c| c.is_ascii_uppercase()).count();
    let underscores = tok.chars().filter(|c| *c == '_').count();
    // 表 / 索引 / 常量名
    if underscores >= 2 && len >= 10 { return true; }
    // 全大写蛇形常量（MAX_RETRY 等）不是类名
    if underscores > 0 { return false; }
    if tok.chars().any(|c| c.is_ascii_digit()) && !tok.chars().any(|c| c.is_ascii_lowercase()) {
        return false;  // 形如 ABC123 的常量缩写不当类名
    }
    // 增强项：不含小写字母的全大写词不是类名——BEGIN、COMMIT、SELECT 这类 SQL 关键词
    // 原先满足「首字母大写且大写字母 ≥ 2」被当成类名，Rust / SQL 较多的 diff 里它们占满
    // 40 个名额，真正改动的类名一个排不进。类名（PascalCase）必含小写字母。
    if !tok.chars().any(|c| c.is_ascii_lowercase()) { return false; }
    let first_upper = tok.chars().next().map_or(false, |c| c.is_ascii_uppercase());
    // 类名：PascalCase（首字母大写）。收口补充：原规则只看大写字母个数，两个驼峰的
    // 局部变量（windowEndExclusive）会被当成类名——类名首字母必大写。
    if first_upper && upper >= 2 { return true; }
    // 方法名：首字母小写、中间有大写、长 ≥8，且在 diff 里是调用点（后跟括号）。
    // 局部变量（windowStart、scopeEnum）拼写上与方法名无法区分，靠括号区分。
    call_site && !first_upper && upper >= 1 && len >= 8
}

/// 变更影响扫描：单次挂票上限
const IMPACT_MAX_NEW_FLAGS: usize = 30;
/// 变更影响扫描：规则路最多列出条数
const IMPACT_MAX_RULES: usize = 20;

/// 变更影响扫描核心（接收 `&Connection`）。
/// 记忆路：active、现行版（is_latest 文本安全比较）、除 preference/plan 外的全部类型
/// （黑名单，避免白名单漏掉 note/learning/event 等类型），按授权空间
/// 精确匹配过滤（：不区分大小写的 lower 比较会让 "DEFAULT" 越界命中 default）；
/// 命中 = `instr(lower(title||' '||content), lower(锚点)) > 0`；按命中锚点数降序、创建时间降序，截 limit。
/// 规则路：guidance_rules 生效规则同法匹配，只列出不挂票。scope=Some 时只收
/// `scope='space'` 且 space_id 在授权集内的规则，global/owner 层省略（，与
/// rules_api I1 身份口径一致），响应顶层带 `rules_note`；scope=None 全层、零变化。
/// `open=true` 时对每条命中记忆建 `kind='impact'` 票（`upsert_detect_flag`，30 天到期），
/// 单次最多新开 30 张。同一记忆 + 同一工单的票已 resolved / ignored 视为人工处置
/// 终态，重扫不重开。
/// 匹配实现：逐锚点一次 SQL 查询（`instr`+`lower`），结果在 Rust 里聚合。
pub(crate) fn impact_scan_core(m: &Connection, anchors: &[String], ticket: &str,
    scope: Option<&[String]>, open: bool, limit: usize) -> serde_json::Value {
    let limit = if limit == 0 { 20 } else { limit.clamp(1, 100) };
    let ticket = ticket.trim();
    let scoped = scope.is_some();
    let scope_v: Option<Vec<String>> = scope.map(|s| {
        let mut v: Vec<String> = s.to_vec();
        v.sort(); v.dedup(); v
    });

    // ── 记忆路 ──
    let mut hits: std::collections::BTreeMap<String,
        (String, String, String, String, String, String, Vec<String>)> = Default::default();
    for a in anchors {
        let a_lc = a.to_lowercase();
        if a_lc.is_empty() { continue; }
        let mut sql = String::from(
            "SELECT id, COALESCE(title,''), COALESCE(type,''), COALESCE(created_at,''), \
                    COALESCE(claim_status,''), COALESCE(space_id,'default') FROM memories \
             WHERE status='active' AND CAST(COALESCE(is_latest,1) AS TEXT)='1' \
               AND COALESCE(type,'') NOT IN ('preference','plan') \
               AND instr(lower(COALESCE(title,'')||' '||COALESCE(content,'')), ?1)>0");
        let mut params: Vec<rusqlite::types::Value> = vec![rusqlite::types::Value::Text(a_lc)];
        if let Some(sc) = &scope_v {
            if sc.is_empty() { continue; }
            let ph: Vec<String> = (2..=sc.len() + 1).map(|i| format!("?{i}")).collect();
            sql.push_str(&format!(" AND COALESCE(space_id,'default') IN ({})", ph.join(",")));
            params.extend(sc.iter().map(|x| rusqlite::types::Value::Text(x.clone())));
        }
        let rows: Vec<(String, String, String, String, String, String)> = m.prepare(&sql)
            .and_then(|mut st| {
                let p = rusqlite::params_from_iter(params.iter());
                st.query_map(p, |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))
                    .map(|it| it.filter_map(row_ok).collect())
            })
            .unwrap_or_default();
        for (id, title, ty, created, claim, space) in rows {
            let e = hits.entry(id).or_insert_with(|| (title, ty, created, claim, space, String::new(), Vec::new()));
            e.6.push(a.clone());
        }
    }
    let mut rows: Vec<(String, (String, String, String, String, String, String, Vec<String>))> =
        hits.into_iter().collect();
    rows.sort_by(|a, b| {
        b.1 .6.len().cmp(&a.1 .6.len())
            .then_with(|| b.1 .2.cmp(&a.1 .2))
            .then_with(|| a.0.cmp(&b.0))
    });

    // ── 规则路 ──
    let mut rule_hits: std::collections::BTreeMap<String, (String, String, Vec<String>)> = Default::default();
    for a in anchors {
        let a_lc = a.to_lowercase();
        let mut sql = String::from(
            "SELECT id, COALESCE(title,''), COALESCE(scope,''), COALESCE(space_id,'') FROM guidance_rules \
             WHERE status='active' AND instr(lower(COALESCE(title,'')||' '||COALESCE(content,'')), ?1)>0");
        let mut params: Vec<rusqlite::types::Value> = vec![rusqlite::types::Value::Text(a_lc)];
        if let Some(sc) = &scope_v {
            let ph: Vec<String> = (2..=sc.len() + 1).map(|i| format!("?{i}")).collect();
            sql.push_str(&format!(
                " AND scope='space' AND space_id IN ({})", ph.join(",")));
            params.extend(sc.iter().map(|x| rusqlite::types::Value::Text(x.clone())));
        }
        let rows: Vec<(String, String, String, String)> = m.prepare(&sql)
            .and_then(|mut st| {
                let p = rusqlite::params_from_iter(params.iter());
                st.query_map(p, |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                    .map(|it| it.filter_map(row_ok).collect())
            })
            .unwrap_or_default();
        for (id, title, sc, _space) in rows {
            rule_hits.entry(id).or_insert_with(|| (title, sc, Vec::new())).2.push(a.clone());
        }
    }
    let mut rule_rows: Vec<(String, (String, String, Vec<String>))> = rule_hits.into_iter().collect();
    rule_rows.sort_by(|a, b| b.1 .2.len().cmp(&a.1 .2.len()).then_with(|| a.0.cmp(&b.0)));
    rule_rows.truncate(IMPACT_MAX_RULES);

    // ── 挂票（仅 open）──
    let now = now_utc();
    let mut opened = 0usize;
    if open {
        let exp = (chrono::Utc::now() + chrono::Duration::days(30)).to_rfc3339();
        for (mid, (_, _, _, _, _, _, hit)) in &rows {
            if opened >= IMPACT_MAX_NEW_FLAGS { break; }
            let anchor_s = hit.join(",");
            let payload = if ticket.is_empty() { format!("{mid}|{anchor_s}") } else { format!("{mid}|{ticket}") };
            let label = if ticket.is_empty() { "未带工单的变更" } else { ticket };
            let reason = format!(
                "可能受变更影响（{label}）：本次变更涉及 {anchor_s}。请复核该记忆是否仍成立——\
                 仍成立则 resolve；已不成立则改写或归档。");
            let fid = evt_id("impact", &payload);
            // 人工处置（resolved / ignored）过的同记忆同工单票视为终态，不重开
            let st: String = m.query_row("SELECT COALESCE(status,'') FROM flags WHERE id=?1", [&fid],
                |r| r.get(0)).unwrap_or_default();
            if st == "resolved" || st == "ignored" { continue; }
            if upsert_detect_flag(m, &fid, "impact", &serde_json::json!([mid]).to_string(),
                &reason, &now, &exp) {
                opened += 1;
            }
        }
    }

    let memories: Vec<serde_json::Value> = rows.iter().take(limit).map(|(id, (title, ty, created, claim, space, _, hit))| {
        serde_json::json!({"id": id, "title": title, "type": ty,
            "date": created.chars().take(10).collect::<String>(),
            "claim_status": claim, "space": space, "anchors": hit})
    }).collect();
    let rules: Vec<serde_json::Value> = rule_rows.iter()
        .map(|(id, (title, sc, hit))| serde_json::json!({"id": id, "title": title, "scope": sc, "anchors": hit}))
        .collect();
    let mut v = serde_json::json!({"ok": true, "anchors": anchors, "memories": memories, "rules": rules,
        "flags_opened": opened, "dry_run": !open, "ticket": ticket});
    if scoped {
        if let Some(o) = v.as_object_mut() {
            o.insert("rules_note".into(), serde_json::json!(crate::rules_api::RULES_IDENTITY_NOTE));
        }
    }
    v
}

/// 显式 anchors 的单条清洗——trim；丢弃空项、含空白的项、短于 2 字符、超过
/// 80 字符的项。不经 is_impact_anchor（调用方显式给出的短表名要保留）。
fn impact_anchor_item(x: &str) -> Option<String> {
    let t = x.trim();
    let n = t.chars().count();
    if n < 2 || n > 80 || t.split_whitespace().count() != 1 { return None; }
    Some(t.to_string())
}

/// 显式 anchors 归一——数组或单个字符串（按 逗号/中文逗号/顿号/分号/空白
/// 拆分），按小写去重保序，上限 40。`anchors` 缺省/空数组 → None（走自动抽取）；
/// 给了但无有效项 → Some(Vec:new)。
fn normalize_impact_anchors(v: Option<&serde_json::Value>) -> Option<Vec<String>> {
    let raw: Vec<String> = match v {
        None => return None,
        Some(serde_json::Value::Array(a)) =>
            a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect(),
        Some(serde_json::Value::String(s)) =>
            s.split(|ch: char| [',', '，', '、', ';', '；'].contains(&ch) || ch.is_whitespace())
                .map(str::to_string).collect(),
        Some(_) => return None,
    };
    if raw.is_empty() { return None; }
    let mut seen: std::collections::HashSet<String> = Default::default();
    let out: Vec<String> = raw.iter().filter_map(|x| impact_anchor_item(x))
        .filter(|x| seen.insert(x.to_lowercase()))
        .take(40).collect();
    Some(out)
}

/// 工单号归一——trim、连续空白压成一个空格、按字符数截到 64。
fn normalize_impact_ticket(t: &str) -> String {
    t.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(64).collect()
}

/// `POST /api/v2/impact/scan` 路由入口。
/// 入参 `diff_text` / `ticket`（trim、空白压缩、截 64 字符）/ `anchors`（数组或单个
/// 字符串；非空时优先于自动抽取，清洗规则见 `normalize_impact_anchors`）/ `open`
/// （缺省 false）/ `limit`（缺省 20）。授权集取 `write_scope_spaces`（None = root/本机
/// 全权）。身份作用域下规则路仅授权空间 space 层（见 `impact_scan_core`）。
/// 审计只在落票数 > 0 时记一行，details 仅计数与工单号，不含 diff 正文。
pub(crate) async fn impact_scan_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    axum::Json(p): axum::Json<serde_json::Value>) -> axum::Json<serde_json::Value> {
    let s = |k: &str| p.get(k).and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let diff_text = s("diff_text");
    let ticket = normalize_impact_ticket(&s("ticket"));
    let explicit = normalize_impact_anchors(p.get("anchors"));
    if let Some(a) = &explicit {
        if a.is_empty() {
            return axum::Json(serde_json::json!(
                {"error": "显式 anchors 无有效项（须为类名/方法名/表名等代码标识符）"}));
        }
    }
    let mut anchors: Vec<String> = explicit.unwrap_or_default();
    if anchors.is_empty() {
        anchors = extract_impact_anchors(&diff_text, &ticket);
    }
    if anchors.is_empty() {
        return axum::Json(serde_json::json!(
            {"error": "未能从输入抽出代码锚点（传 diff_text/ticket 或显式 anchors）"}));
    }
    let open = p.get("open").and_then(|v| v.as_bool()).unwrap_or(false);
    let limit = match p.get("limit").and_then(|v| v.as_u64()) {
        Some(n) if n > 0 => (n as usize).clamp(1, 100),
        _ => 20,
    };
    let scope = write_scope_spaces(&headers, &uri, &p);
    // 同步 SQLite 调用（打开连接 / 扫描 / 写审计）整体移出 async handler。
    // 闭包只带工单号与抽出的锚点标识符，不带 diff 正文。
    let res = tokio::task::spawn_blocking(move || -> Result<(serde_json::Value, usize), String> {
        let conn = Connection::open(data_file("memory.db")).map_err(|e| e.to_string())?;
        let _ = conn.execute_batch("PRAGMA busy_timeout=8000;");
        let v = impact_scan_core(&conn, &anchors, &ticket, scope.as_deref(), open, limit);
        let opened = v["flags_opened"].as_u64().unwrap_or(0) as usize;
        if opened > 0 {
            audit("impact.scan", "", &serde_json::json!(
                {"ticket": ticket, "flags_opened": opened, "anchors": anchors.len()}).to_string());
        }
        Ok((v, opened))
    }).await;
    match res {
        Ok(Ok((v, _))) => axum::Json(v),
        Ok(Err(e)) => axum::Json(serde_json::json!({"error": e})),
        Err(e) => axum::Json(serde_json::json!({"error": e.to_string()})),
    }
}

// 安全红线：diff 正文只作锚点抽取的输入，绝不落库/写日志/进审计——落库的只有记忆 id、
// 工单号与抽出的锚点标识符。路由（lib.rs）与 MCP 工具表（mcp_tools.rs）由维护者接线。
#[cfg(test)]
mod impact_scan_tests {
    use super::*;

    fn fx() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE memories(
               id TEXT PRIMARY KEY, title TEXT DEFAULT '', content TEXT DEFAULT '',
               type TEXT DEFAULT 'fact', source_ref TEXT DEFAULT '',
               created_at TEXT DEFAULT '', status TEXT DEFAULT 'active',
               claim_status TEXT DEFAULT 'asserted', space_id TEXT DEFAULT 'default',
               valid_to TEXT DEFAULT '', is_latest TEXT DEFAULT '1');
             CREATE TABLE flags(
               id TEXT PRIMARY KEY, kind TEXT, mem_ids TEXT, reason TEXT,
               status TEXT DEFAULT 'open', created_at TEXT, expires_at TEXT DEFAULT '',
               deferred_until TEXT DEFAULT '');
             CREATE TABLE guidance_rules(
               id TEXT PRIMARY KEY, scope TEXT NOT NULL, space_id TEXT NOT NULL DEFAULT '',
               kind TEXT NOT NULL DEFAULT 'manual', title TEXT NOT NULL DEFAULT '',
               content TEXT NOT NULL, status TEXT NOT NULL DEFAULT 'candidate',
               confidence REAL NOT NULL DEFAULT 0, evidence TEXT NOT NULL DEFAULT '[]',
               created_by TEXT NOT NULL DEFAULT '', created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
             CREATE TABLE audit_log(
               id INTEGER PRIMARY KEY AUTOINCREMENT, ts TEXT, user TEXT, action TEXT, target_id TEXT, details TEXT);",
        )
        .unwrap();
        c
    }

    fn seed(c: &Connection, id: &str, r#type: &str, status: &str, latest: &str, space: &str,
            created: &str, body: &str) {
        c.execute(
            "INSERT INTO memories(id,title,content,type,status,is_latest,space_id,created_at) \
             VALUES(?,?,?,?,?,?,?,?)",
            rusqlite::params![id, id, body, r#type, status, latest, space, created],
        ).unwrap();
    }

    fn flag_count(c: &Connection) -> i64 {
        c.query_row("SELECT COUNT(*) FROM flags", [], |r| r.get(0)).unwrap()
    }

    const DIFF: &str = &"\
diff --git a/src/MetricsSyncServiceImpl.java b/src/MetricsSyncServiceImpl.java
-index a1b2c3d4e..abcdef901234 1000001
+ public void saveMetricSnapshot(IndexRepo dao) {
+   String s = \"x\"; Integer n = 1;
+   sql = \"select * from t_demo_event_record where idx_demo_period_item = MAX_RETRY_COUNT\";
+   logger.getLogger(); return;
+   int status = 0; return value; \
";

    #[test]
    fn t1_extract_anchors_collects_three_kinds_in_order_dedup() {
        let a = extract_impact_anchors(DIFF, "1000001");
        assert_eq!(a[0], "MetricsSyncServiceImpl");
        assert!(a.contains(&"saveMetricSnapshot".to_string()), "{a:?}");
        assert!(a.contains(&"IndexRepo".to_string()), "{a:?}");
        assert!(a.contains(&"t_demo_event_record".to_string()), "{a:?}");
        assert!(a.contains(&"idx_demo_period_item".to_string()), "{a:?}");
        assert!(a.contains(&"MAX_RETRY_COUNT".to_string()), "{a:?}");
        // 去重保序
        let mut seen = std::collections::HashSet::new();
        assert!(a.iter().all(|x| seen.insert(x.clone())), "{a:?}");
    }

    #[test]
    fn t1_extract_anchors_rejects_noise() {
        let a = extract_impact_anchors(DIFF, "1000001");
        for bad in ["diff", "git", "src", "index", "public", "void", "return", "int",
                    "String", "Integer", "getLogger", "value", "java", "a1b2c3d4e", "abcdef901234",
                    "1000001", "sql", "select", "from", "where", "logger"] {
            assert!(!a.contains(&bad.to_string()), "不应收录 {bad}: {a:?}");
        }
        // 停用词表：即便满足形态（assertEquals 首小写中间大写长 13；StringBuilder 类形态；
        // SimpleDateFormat；Override 等）
        let s = extract_impact_anchors("assertEquals StringBuilder SimpleDateFormat LocalDateTime \
            JSONObject Transactional assertNotNull printStackTrace \
            sample_key示例配置内容写到缓存文件里去了", "T-9");
        assert!(s.is_empty(), "{s:?}");
        // 工单号不当锚点
        assert!(extract_impact_anchors("TICKET_1000001_ABCDE 1000001", "TICKET_1000001_ABCDE")
            .iter().all(|x| !x.contains("TICKET_1000001_ABCDE")));
        assert!(extract_impact_anchors("TICKET_1000001_ABCDE", "TICKET_1000001_ABCDE").is_empty());
        assert!(extract_impact_anchors("", "").is_empty());
    }

    #[test]
    fn t1_extract_anchors_caps_at_40() {
        let text: String = (0..80).map(|i| format!("ClassNumber{i:03}Name ")).collect();
        let a = extract_impact_anchors(&text, "");
        assert_eq!(a.len(), 40);
        assert_eq!(a[0], "ClassNumber000Name");
        assert_eq!(a[39], "ClassNumber039Name");
    }

    /// 增强项：全大写的 SQL 关键词不是类名，不得占掉锚点名额。
    #[test]
    fn l3_extract_anchors_rejects_all_caps_words() {
        let d = "+ let tx = conn.unchecked_transaction()?;\n\
                + tx.execute_batch(\"BEGIN IMMEDIATE; SELECT COUNT(*) FROM memories WHERE status='active'; \
                   UPDATE memories SET rev=rev+1; COMMIT;\")?;\n\
                + tx.execute(\"ROLLBACK\", [])?;\n\
                + update_memory_meta_on(kernel, mem_db_path, &batch, reason)?;\n";
        let a = extract_impact_anchors(d, "");
        for bad in ["BEGIN", "IMMEDIATE", "SELECT", "COUNT", "WHERE", "UPDATE", "COMMIT", "ROLLBACK"] {
            assert!(!a.contains(&bad.to_string()), "全大写关键词不应收录 {bad}: {a:?}");
        }
        for good in ["update_memory_meta_on", "mem_db_path"] {
            assert!(a.contains(&good.to_string()), "应收录 {good}: {a:?}");
        }
        // 名额不再被关键词挤占：前面塞满全大写的词，排在最后的类名仍能进
        let mut crowd = String::new();
        for i in 0..60u8 {
            let w = format!("QWERT{}{}", (b'A' + i / 26) as char, (b'A' + i % 26) as char);
            crowd.push_str(&format!("+ {w} SOMETHING ELSEWHERE;\n"));
        }
        crowd.push_str("+ let x = RealServiceHandler::new();\n");
        let a = extract_impact_anchors(&crowd, "");
        assert!(a.contains(&"RealServiceHandler".to_string()), "{a:?}");
        assert!(a.iter().all(|x| x.chars().any(|c| c.is_ascii_lowercase())),
            "收录的类名都应含小写字母: {a:?}");
    }

    /// 收口补充（沙箱端到端，样本副本上同一提交挂了 13 张真相关的
    /// 只有约 3 条）：方法名锚点必须是调用点（后跟括号）——局部变量 windowStart /
    /// scopeEnum 拼写上与方法名分不开；两个驼峰的局部变量（windowEndExclusive）不是
    /// 类名（类名首字母必大写）；JDK 常用调用（plusDays / withHour…）虽是调用点也不收。
    #[test]
    fn t1_method_anchor_requires_call_site_and_skips_jdk_calls() {
        let d = "+ LocalDateTime windowEndExclusive = windowStart.plusDays(1);\n\
                + windowEndExclusive = windowStart.withHour(0).withMinute(0);\n\
                + windowEndExclusiveStr = sdf.format(windowEndExclusive);\n\
                + loadSummaryMap(scopeEnum, windowStartStr, windowEndExclusiveStr);\n\
                + countActiveItems(t_demo_item_record, IndexRepo);\n";
        let a = extract_impact_anchors(d, "");
        for good in ["loadSummaryMap", "countActiveItems", "t_demo_item_record",
                     "IndexRepo"] {
            assert!(a.contains(&good.to_string()), "应收录 {good}: {a:?}");
        }
        for bad in ["windowStart", "windowEndExclusive", "windowEndExclusiveStr", "scopeEnum",
                    "windowStartStr", "plusDays", "withHour", "withMinute"] {
            assert!(!a.contains(&bad.to_string()), "不应收录 {bad}: {a:?}");
        }
    }

    #[test]
    fn t1_dry_run_lists_hits_with_anchors_and_zero_flags() {
        let c = fx();
        seed(&c, "m_two", "fact", "active", "1", "default", "2026-01-01T00:00:00+00:00",
             "IndexRepo 与 t_demo_event_record 的用法");
        seed(&c, "m_one", "lesson", "active", "1", "default", "2026-06-01T00:00:00+00:00",
             "saveMetricSnapshot 注意 IndexRepo");
        seed(&c, "m_miss", "fact", "active", "1", "default", "2026-07-01T00:00:00+00:00", "无关");
        let anchors = extract_impact_anchors(DIFF, "1000001");
        let v = impact_scan_core(&c, &anchors, "1000001", None, false, 20);
        assert_eq!(v["ok"], serde_json::json!(true));
        assert_eq!(v["dry_run"], serde_json::json!(true));
        assert_eq!(v["ticket"], serde_json::json!("1000001"));
        assert_eq!(v["flags_opened"], serde_json::json!(0));
        assert_eq!(v["memories"].as_array().unwrap().len(), 2, "{v}");
        // 同为 2 个锚点：按创建时间降序（m_one 2026-06 新于 m_two 2026-01）
        assert_eq!(v["memories"][0]["id"], serde_json::json!("m_one"), "{v}");
        assert_eq!(v["memories"][0]["anchors"], serde_json::json!(["saveMetricSnapshot", "IndexRepo"]));
        assert_eq!(v["memories"][0]["date"], serde_json::json!("2026-06-01"));
        assert_eq!(v["memories"][0]["claim_status"], serde_json::json!("asserted"));
        assert_eq!(v["memories"][0]["space"], serde_json::json!("default"));
        assert_eq!(v["memories"][0]["type"], serde_json::json!("lesson"));
        assert_eq!(v["memories"][1]["id"], serde_json::json!("m_two"));
        assert_eq!(v["memories"][1]["anchors"], serde_json::json!(["IndexRepo", "t_demo_event_record"]));
        assert_eq!(v["memories"][1]["date"], serde_json::json!("2026-01-01"));
        assert_eq!(flag_count(&c), 0);
        // limit 生效
        let v1 = impact_scan_core(&c, &anchors, "1000001", None, false, 1);
        assert_eq!(v1["memories"].as_array().unwrap().len(), 1);
        // 同锚点数按创建时间降序
        seed(&c, "m_new", "fact", "active", "1", "default", "2026-08-01T00:00:00+00:00", "IndexRepo 与 saveMetricSnapshot");
        let v2 = impact_scan_core(&c, &anchors, "1000001", None, false, 20);
        assert_eq!(v2["memories"][0]["id"], serde_json::json!("m_new"), "{v2}");
    }

    #[test]
    fn t1_open_creates_impact_flags_idempotent_and_reason() {
        let c = fx();
        seed(&c, "m1", "fact", "active", "1", "default", "2026-01-01T00:00:00+00:00", "IndexRepo 用法");
        seed(&c, "m2", "decision", "active", "1", "default", "2026-02-01T00:00:00+00:00", "MAX_RETRY_COUNT");
        let anchors = extract_impact_anchors(DIFF, "1000001");
        let v = impact_scan_core(&c, &anchors, "1000001", None, true, 20);
        assert_eq!(v["dry_run"], serde_json::json!(false));
        assert_eq!(v["flags_opened"], serde_json::json!(2), "{v}");
        assert_eq!(flag_count(&c), 2);
        let (kind, mem_ids, status, reason, exp): (String, String, String, String, String) =
            c.query_row("SELECT kind,mem_ids,status,reason,expires_at FROM flags WHERE id=?1",
                [evt_id("impact", "m1|1000001")], |r|
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).unwrap();
        assert_eq!(kind, "impact");
        assert_eq!(mem_ids, "[\"m1\"]");
        assert_eq!(status, "open");
        assert_eq!(reason, "可能受变更影响（1000001）：本次变更涉及 IndexRepo。请复核该记忆是否仍成立——仍成立则 resolve；已不成立则改写或归档。");
        let exp_ts = chrono::DateTime::parse_from_rfc3339(&exp).unwrap();
        let days = (exp_ts.with_timezone(&chrono::Utc) - chrono::Utc::now()).num_minutes() as f64 / 1440.0;
        assert!((29.9..30.1).contains(&days), "到期应为现在+30天: {exp}");
        // 重跑幂等
        let again = impact_scan_core(&c, &anchors, "1000001", None, true, 20);
        assert_eq!(again["flags_opened"], serde_json::json!(0));
        assert_eq!(flag_count(&c), 2);
        // 无工单：票 id 用锚点 payload，同样幂等
        let v0 = impact_scan_core(&c, &anchors, "", None, true, 20);
        assert_eq!(v0["flags_opened"], serde_json::json!(2));
        let r0: String = c.query_row("SELECT reason FROM flags WHERE id=?1",
            [evt_id("impact", "m2|MAX_RETRY_COUNT")], |r| r.get(0)).unwrap();
        assert_eq!(r0, "可能受变更影响（未带工单的变更）：本次变更涉及 MAX_RETRY_COUNT。请复核该记忆是否仍成立——仍成立则 resolve；已不成立则改写或归档。");
        assert_eq!(impact_scan_core(&c, &anchors, "", None, true, 20)["flags_opened"], serde_json::json!(0));
        assert_eq!(flag_count(&c), 4);
    }

    #[test]
    fn t1_open_caps_at_30_new_flags() {
        let c = fx();
        for i in 0..35 {
            seed(&c, &format!("m{i:02}"), "fact", "active", "1", "default",
                 "2026-01-01T00:00:00+00:00", &format!("IndexRepo 第{i:02}条"));
        }
        let anchors = extract_impact_anchors("IndexRepo", "");
        let v = impact_scan_core(&c, &anchors, "", None, true, 100);
        assert_eq!(v["memories"].as_array().unwrap().len(), 35);
        assert_eq!(v["flags_opened"], serde_json::json!(30), "{v}");
        assert_eq!(flag_count(&c), 30);
        // 下次只补剩余 5 张
        let v2 = impact_scan_core(&c, &anchors, "", None, true, 100);
        assert_eq!(v2["flags_opened"], serde_json::json!(5));
        assert_eq!(flag_count(&c), 35);
    }

    #[test]
    fn t1_scope_filters_memories_and_rules() {
        let c = fx();
        seed(&c, "d1", "fact", "active", "1", "default", "2026-01-01T00:00:00+00:00", "IndexRepo");
        seed(&c, "a1", "fact", "active", "1", "alpha", "2026-01-01T00:00:00+00:00", "IndexRepo");
        seed(&c, "n1", "fact", "active", "1", "", "2026-01-01T00:00:00+00:00", "IndexRepo");
        // space_id 为 NULL 的无主记忆按 default 归属
        c.execute("UPDATE memories SET space_id=NULL WHERE id='n1'", []).unwrap();
        for (id, sc, sp, st) in [("rg", "global", "", "active"), ("ro", "owner", "", "active"),
                                 ("rd", "space", "default", "active"), ("ra", "space", "alpha", "active"),
                                 ("rc", "space", "default", "candidate")] {
            c.execute("INSERT INTO guidance_rules(id,scope,space_id,title,content,status,created_at,updated_at) \
                       VALUES(?,?,?,?,?,?,?,?)",
                rusqlite::params![id, sc, sp, id, "IndexRepo 规则", st, "2026-01-01", "2026-01-01"]).unwrap();
        }
        let anchors = extract_impact_anchors("IndexRepo", "");
        let sc = vec!["default".to_string()];
        let v = impact_scan_core(&c, &anchors, "9", Some(&sc), true, 20);
        let ids: Vec<&str> = v["memories"].as_array().unwrap().iter().map(|x| x["id"].as_str().unwrap()).collect();
        assert_eq!(ids, vec!["d1", "n1"], "{v}");
        let rids: Vec<&str> = v["rules"].as_array().unwrap().iter().map(|x| x["id"].as_str().unwrap()).collect();
        assert_eq!(rids, vec!["rd"], "身份下只收授权空间 space 层规则: {v}");
        assert!(v["rules_note"].as_str().map_or(false, |n| !n.is_empty()), "rules_note 须非空: {v}");
        assert_eq!(v["rules_note"], serde_json::json!(crate::rules_api::RULES_IDENTITY_NOTE));
        // 空间比较精确匹配，不区分大小写会越界
        let up = vec!["DEFAULT".to_string()];
        let vu = impact_scan_core(&c, &anchors, "9", Some(&up), false, 20);
        assert_eq!(vu["memories"].as_array().unwrap().len(), 0, "DEFAULT 不得命中 default: {vu}");
        assert_eq!(vu["rules"].as_array().unwrap().len(), 0, "{vu}");
        assert_eq!(v["rules"][0]["anchors"], serde_json::json!(["IndexRepo"]));
        assert_eq!(v["flags_opened"], serde_json::json!(2));
        let kinds: i64 = c.query_row("SELECT COUNT(*) FROM flags WHERE mem_ids LIKE '%a1%'", [], |r| r.get(0)).unwrap();
        assert_eq!(kinds, 0, "其他空间不挂票");
        // 规则不挂票
        let n: i64 = c.query_row("SELECT COUNT(*) FROM flags", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 2);
        // None 不限
        let all = impact_scan_core(&c, &anchors, "9", None, false, 20);
        assert_eq!(all["memories"].as_array().unwrap().len(), 3);
        assert_eq!(all["rules"].as_array().unwrap().len(), 4);
        assert!(all.get("rules_note").is_none(), "scope=None 不得加 rules_note: {all}");
        // 命中锚点数相同按 id 升序（规则排序规范未定，此处只锁定确定性）
    }

    #[test]
    fn t1_type_and_status_filters() {
        let c = fx();
        seed(&c, "pref", "preference", "active", "1", "default", "2026-01-01T00:00:00+00:00", "IndexRepo");
        seed(&c, "plan", "plan", "active", "1", "default", "2026-01-01T00:00:00+00:00", "IndexRepo");
        seed(&c, "sup", "fact", "superseded", "1", "default", "2026-01-01T00:00:00+00:00", "IndexRepo");
        seed(&c, "old", "fact", "active", "0", "default", "2026-01-01T00:00:00+00:00", "IndexRepo");
        seed(&c, "ctx", "context", "active", "1", "default", "2026-01-01T00:00:00+00:00", "IndexRepo");
        let anchors = extract_impact_anchors("IndexRepo", "");
        seed(&c, "note", "note", "active", "1", "default", "2026-01-01T00:00:00+00:00", "IndexRepo");
        seed(&c, "learn", "learning", "active", "1", "default", "2026-01-01T00:00:00+00:00", "IndexRepo");
        c.execute("INSERT INTO memories(id,title,content,type,status,is_latest,space_id,created_at) \
                   VALUES('emptytype','IndexRepo','','','active','1','default','2026-01-01T00:00:00+00:00')", []).unwrap();
        let v = impact_scan_core(&c, &anchors, "", None, false, 20);
        assert_eq!(v["memories"].as_array().unwrap().len(), 4, "{v}");
        let ids: Vec<&str> = v["memories"].as_array().unwrap().iter().map(|x| x["id"].as_str().unwrap()).collect();
        for want in ["ctx", "note", "learn", "emptytype"] {
            assert!(ids.contains(&want), "类型 {want} 须出现在结果: {v}");
        }
        for bad in ["pref", "plan", "sup", "old"] {
            assert!(!ids.contains(&bad), "{bad} 不应出现: {v}");
        }
        // 缺规则表静默降级
        c.execute_batch("DROP TABLE guidance_rules").unwrap();
        let v2 = impact_scan_core(&c, &anchors, "", None, false, 20);
        assert_eq!(v2["ok"], serde_json::json!(true));
        assert_eq!(v2["rules"], serde_json::json!([]));
    }

    /// 人工 resolve 后同一工单重扫不重开；换工单另开一张（不同 id）
    #[test]
    fn impact_r2_resolved_flag_not_reopened_same_ticket() {
        let c = fx();
        seed(&c, "m1", "fact", "active", "1", "default", "2026-01-01T00:00:00+00:00", "IndexRepo 用法");
        let anchors = extract_impact_anchors("IndexRepo", "");
        let v = impact_scan_core(&c, &anchors, "1000001", None, true, 20);
        assert_eq!(v["flags_opened"], serde_json::json!(1), "{v}");
        let fid = evt_id("impact", "m1|1000001");
        c.execute("UPDATE flags SET status='resolved' WHERE id=?1", [&fid]).unwrap();
        let again = impact_scan_core(&c, &anchors, "1000001", None, true, 20);
        assert_eq!(again["flags_opened"], serde_json::json!(0), "{again}");
        let st: String = c.query_row("SELECT status FROM flags WHERE id=?1", [&fid], |r| r.get(0)).unwrap();
        assert_eq!(st, "resolved", "人工处置的票不得被重扫重开");
        assert_eq!(flag_count(&c), 1);
        // ignored 同为终态
        c.execute("UPDATE flags SET status='ignored' WHERE id=?1", [&fid]).unwrap();
        assert_eq!(impact_scan_core(&c, &anchors, "1000001", None, true, 20)["flags_opened"], serde_json::json!(0));
        // 换工单：另开一张，id 不同，原票状态不变
        let other = impact_scan_core(&c, &anchors, "1000002", None, true, 20);
        assert_eq!(other["flags_opened"], serde_json::json!(1), "{other}");
        assert_eq!(flag_count(&c), 2);
        let st: String = c.query_row("SELECT status FROM flags WHERE id=?1", [&fid], |r| r.get(0)).unwrap();
        assert_eq!(st, "ignored");
        let n: i64 = c.query_row("SELECT COUNT(*) FROM flags WHERE id=?1",
            [evt_id("impact", "m1|1000002")], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
        assert_ne!(evt_id("impact", "m1|1000002"), fid);
    }

    /// import / package 行里的类名不算锚点
    #[test]
    fn impact_r6_import_package_lines_are_skipped() {
        let d = "+import com.example.demo.MetricsSyncServiceImpl;\n\
                 + package com.example.demo.taskmodule;\n\
                 -   import static com.example.demo.GlobalConstantHolder.X;\n\
                 + IndexRepo dao = null; saveMetricSnapshot(dao);\n";
        let a = extract_impact_anchors(d, "");
        assert!(!a.contains(&"MetricsSyncServiceImpl".to_string()), "{a:?}");
        assert!(!a.contains(&"taskmodule".to_string()), "{a:?}");
        assert!(!a.contains(&"GlobalConstantHolder".to_string()), "{a:?}");
        for good in ["IndexRepo", "saveMetricSnapshot"] {
            assert!(a.contains(&good.to_string()), "应收录 {good}: {a:?}");
        }
        // 既有 diff 夹具（无 import 行）不受影响
        assert!(extract_impact_anchors(DIFF, "1000001").contains(&"MetricsSyncServiceImpl".to_string()));
    }

    /// 很短的 ticket 不触发「含 ticket 子串则排除」，不清空锚点
    #[test]
    fn impact_r4b_short_ticket_keeps_anchors() {
        let a = extract_impact_anchors("IndexRepo saveMetricSnapshot(dao)", "a");
        assert!(a.contains(&"saveMetricSnapshot".to_string()), "{a:?}");
        // ≥ 4 字符仍排除（ticket "Repo" 是 IndexRepo 的子串）
        let b = extract_impact_anchors("IndexRepo saveMetricSnapshot(dao)", "Repo");
        assert!(!b.contains(&"IndexRepo".to_string()), "{b:?}");
    }

    #[test]
    fn impact_r4a_explicit_anchors_string_form_and_cleanup() {
        let j = |v: serde_json::Value| normalize_impact_anchors(Some(&v));
        // 字符串形态：逗号 / 中文逗号 / 顿号 / 分号 / 空白 混合 + trim
        let a = j(serde_json::json!(" IndexRepo，saveMetricSnapshot、t_demo;MAX_RETRY_COUNT\nIndexRepo ")).unwrap();
        assert_eq!(a, vec!["IndexRepo", "saveMetricSnapshot", "t_demo", "MAX_RETRY_COUNT"]);
        // 短表名（2 字符）保留；单字符、含空白项、超 80 字符、纯空白丢弃
        let b = j(serde_json::json!(["t", "uc", " Index Repo ", "  ", "x".repeat(81), "x".repeat(80)])).unwrap();
        assert_eq!(b, vec!["uc".to_string(), "x".repeat(80)]);
        // 按小写去重保序
        let c = j(serde_json::json!(["indexrepo", "IndexRepo", "INDEXREPO", "saveMetricSnapshot"])).unwrap();
        assert_eq!(c, vec!["indexrepo", "saveMetricSnapshot"]);
        // 上限 40
        let items: Vec<String> = (0..60).map(|i| format!("T{i:03}COL")).collect();
        assert_eq!(j(serde_json::json!(items)).unwrap().len(), 40);
        // 全部被丢弃 → Some(空)；缺省 / 空数组 → None（走自动抽取）
        assert_eq!(j(serde_json::json!(" , 、;  ")), Some(Vec::new()));
        assert_eq!(j(serde_json::json!([])), None);
        assert_eq!(normalize_impact_anchors(None), None);
        // 工单号：trim、空白压缩、截 64 字符
        assert_eq!(normalize_impact_ticket("  1000001 \n\t 修复  "), "1000001 修复");
        let long = "工".repeat(80);
        assert_eq!(normalize_impact_ticket(&long).chars().count(), 64);
        assert_eq!(normalize_impact_ticket(""), "");
    }

    #[test]
    fn t1_review_detect_closes_expired_impact_flag() {
        let c = fx();
        c.execute_batch(
            "INSERT INTO flags(id,kind,mem_ids,reason,status,created_at,expires_at) VALUES \
             ('f_imp','impact','[\"m1\"]','可能受变更影响（1）','open','2026-01-01T00:00:00+00:00','2026-01-31T00:00:00+00:00'), \
             ('f_live','impact','[\"m2\"]','可能受变更影响（2）','open','2026-12-12T00:00:00+00:00','2099-01-01T00:00:00+00:00');",
        ).unwrap();
        let v = review_detect_core(&c).unwrap();
        assert_eq!(v["expired_auto_closed"], serde_json::json!(1), "{v}");
        let (st, reason): (String, String) = c.query_row(
            "SELECT status, reason FROM flags WHERE id='f_imp'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(st, "resolved");
        assert!(reason.ends_with("（到期自动无变化）"), "{reason}");
        let live: String = c.query_row("SELECT status FROM flags WHERE id='f_live'", [], |r| r.get(0)).unwrap();
        assert_eq!(live, "open");
    }
}

// ══════════════════════ 增强项：通用元数据修改函数（票包 ）══════════════════════
// P3 存量回填与以后一切元数据改动的基础：挂载真相源、两库加 outbox 加账本单事务；
// 条件更新（现值≠旧值即跳过）与条件回滚（现值≠当时写入值即跳过）都不盖期间的改动。
// 参照写法 memhealth:compact_memories_core（生产从未运行，F22），故并发与回滚全在测试里走。
// 已知边界（conn.rs forget_restore 头注同款）：两库均为 WAL，跨 ATTACH 事务对「语句失败
// 回滚」有效，对「进程崩溃」不保证崩溃原子性——崩溃后半成品靠 refresh_kernel 对账补齐。

/// 单个待改字段：old=调用方读到的旧值（None 与空串等价，见 meta_value_eq），new=要写的新值。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MetaField {
    pub name: &'static str,
    pub old: Option<String>,
    pub new: String,
}

/// 允许修改的字段白名单（列名只从这里取，调用方给的其它名字一律拒绝，不进 SQL 文本）。
pub(crate) const META_FIELDS: [&str; 4] = ["type", "labels", "importance", "source_grounding"];
/// 只允许回滚、不开放修改的列：别的写面入的账（ 批量确认的 claim_status）。
/// 回滚按 old_value 复原；meta_update 的入参校验仍只认 META_FIELDS。
pub(crate) const META_ROLLBACK_ONLY_FIELDS: [&str; 1] = ["claim_status"];
/// 单批上限（短事务，规范定值）。
pub(crate) const META_BATCH_MAX: usize = 50;

/// 旧值比较纯函数：None 与空串视为相等；其余按字符串比较。
pub(crate) fn meta_value_eq(a: Option<&str>, b: Option<&str>) -> bool {
    fn norm(v: Option<&str>) -> &str {
        match v { None => "", Some(s) => s.trim() }
    }
    norm(a) == norm(b)
}

/// 新值校验纯函数：importance 必须解析成 0 到 1 之间的数字；type 与 labels trim 后不能为空
/// （source_grounding 允许清空）。
pub(crate) fn meta_new_value_check(field: &str, new: &str) -> Result<(), String> {
    if field == "importance" {
        return match new.trim().parse::<f64>() {
            Ok(v) if v.is_finite() && (0.0..=1.0).contains(&v) => Ok(()),
            _ => Err(format!("importance 新值必须是 0 到 1 之间的数字: {new:?}")),
        };
    }
    if (field == "type" || field == "labels") && new.trim().is_empty() {
        return Err(format!("{field} 新值不能为空"));
    }
    Ok(())
}

/// 入参校验纯函数：空批、超上限、未知字段名（含 SQL 注入形态）、空字段清单、新值非法一律 Err。
pub(crate) fn meta_batch_check(batch: &[(String, Vec<MetaField>)]) -> Result<(), String> {
    if batch.is_empty() {
        return Err("批次为空".into());
    }
    if batch.len() > META_BATCH_MAX {
        return Err(format!("单批最多 {} 条，本次 {} 条", META_BATCH_MAX, batch.len()));
    }
    for (id, fields) in batch {
        if id.trim().is_empty() {
            return Err("记忆 id 为空".into());
        }
        if fields.is_empty() {
            return Err(format!("记忆 {id} 没有要改的字段"));
        }
        for f in fields {
            if !META_FIELDS.contains(&f.name) {
                return Err(format!("不允许修改的字段: {}", f.name));
            }
            meta_new_value_check(f.name, &f.new).map_err(|e| format!("记忆 {id}: {e}"))?;
            // importance 的旧值为空就没法条件回滚（空值不写 NULL，见 meta_write）→ 拒绝入账
            if f.name == "importance" && f.old.as_deref().map(str::trim).unwrap_or("").is_empty() {
                return Err(format!("记忆 {id}: importance 必须带非空旧值"));
            }
        }
    }
    Ok(())
}

// 加锁等待口径（让步次数, 每次 busy_timeout 毫秒）。生产固定 (4, 8000)；测试用 thread_local
// 覆盖以便快速走完「让步耗尽」路径，不影响并行跑的其它测试。
#[cfg(test)]
thread_local! {
    static META_TEST_WAIT: std::cell::Cell<(u32, u64)> = const { std::cell::Cell::new((4, 8000)) };
}
fn meta_wait_cfg() -> (u32, u64) {
    #[cfg(test)]
    { META_TEST_WAIT.with(|c| c.get()) }
    #[cfg(not(test))]
    { (4, 8000) }
}

/// 事务内通用骨架：存下调用方的 busy_timeout → 设等待 → ATTACH 真相源 → BEGIN IMMEDIATE → body →
/// COMMIT → DETACH → 恢复 busy_timeout。body 出错 ROLLBACK；COMMIT 失败尽力 ROLLBACK；
/// DETACH 失败不吞——凡连接可能停在半开状态，错误信息都写明「必须丢弃」。
fn with_detail_tx<T>(kernel: &mut Connection, mem_db_path: &str,
                     body: impl for<'a> FnOnce(&'a Connection) -> Result<T, String>) -> Result<T, String> {
    let (attempts, wait_ms) = meta_wait_cfg();
    let old_bt: i64 = kernel.query_row("PRAGMA busy_timeout", [], |r| r.get(0)).unwrap_or(0);
    let restore = |kernel: &Connection| {
        let _ = kernel.execute_batch(&format!("PRAGMA busy_timeout={old_bt};"));
    };
    if let Err(e) = kernel.execute_batch(&format!("PRAGMA busy_timeout={wait_ms};")) {
        restore(kernel);
        return Err(format!("busy_timeout 设置失败: {e}"));
    }
    if let Err(e) = kernel.execute("ATTACH DATABASE ? AS detail", [mem_db_path]) {
        restore(kernel);
        return Err(format!("挂载真相源失败: {e}"));
    }
    let out = meta_tx_body(kernel, attempts, body);
    let detached = kernel.execute_batch("DETACH DATABASE detail");
    restore(kernel);
    match (out, detached) {
        (Ok(v), Ok(())) => Ok(v),
        (Ok(_), Err(e)) => Err(format!(
            "事务已提交，但 DETACH 真相源失败: {e}；该连接状态不干净，必须丢弃，不得复用")),
        (Err(e), Ok(())) => Err(e),
        (Err(e), Err(d)) => Err(format!("{e}；且 DETACH 真相源失败: {d}；该连接状态不干净，必须丢弃，不得复用")),
    }
}

/// 事务体：BEGIN IMMEDIATE（busy 时让步重试，共 attempts 次）→ body → COMMIT；body 出错 ROLLBACK。
/// COMMIT 失败时 SQLite 通常已自动回滚，这里仍补一次 ROLLBACK 兜底；补失败则要求丢弃连接。
fn meta_tx_body<T>(kernel: &mut Connection, attempts: u32,
                   body: impl for<'a> FnOnce(&'a Connection) -> Result<T, String>) -> Result<T, String> {
    let is_busy = |r: &rusqlite::Result<()>| {
        r.as_ref().err().map(|e| e.to_string()).is_some_and(|m| m.contains("busy") || m.contains("locked"))
    };
    let mut begun = kernel.execute_batch("BEGIN IMMEDIATE");
    let mut tries = 1u32;
    while is_busy(&begun) && tries < attempts {
        std::thread::sleep(std::time::Duration::from_millis(50));
        begun = kernel.execute_batch("BEGIN IMMEDIATE");
        tries += 1;
    }
    begun.map_err(|e| format!(
        "事务开启失败: {e}（写锁争用，已让步重试 {tries} 次仍未拿到；本批未做任何修改）"))?;
    let out = body(kernel);
    match &out {
        Ok(_) => {
            if let Err(e) = kernel.execute_batch("COMMIT") {
                // 提交失败后按 is_autocommit 如实区分：已被 SQLite 自动回滚（连接回到自动提交）就
                // 直接报干净；事务还开着才补 ROLLBACK 并要求丢弃。
                if kernel.is_autocommit() {
                    return Err(meta_commit_fail_msg(&e.to_string(), false, Ok(())));
                }
                let rb = kernel.execute_batch("ROLLBACK");
                return Err(meta_commit_fail_msg(&e.to_string(), true, rb.map_err(|r| r.to_string())));
            }
        }
        Err(_) => {
            if let Err(r) = kernel.execute_batch("ROLLBACK") {
                return Err(format!("{}；且 ROLLBACK 失败: {r}；该连接状态不干净，必须丢弃，不得复用",
                    out.as_ref().err().cloned().unwrap_or_default()));
            }
        }
    }
    out
}

/// COMMIT 失败的错误信息（纯函数）。still_in_txn=提交失败后事务是否还开着：还开着 → 记下补的
/// ROLLBACK 的结果并要求丢弃连接；已被 SQLite 自动回滚 → 如实报「未提交、连接干净」。
fn meta_commit_fail_msg(err: &str, still_in_txn: bool, rollback: Result<(), String>) -> String {
    let mut msg = format!("事务提交失败: {err}");
    if !still_in_txn {
        return msg + "；事务未提交，连接干净";
    }
    match rollback {
        Ok(()) => msg.push_str("；已补 ROLLBACK"),
        Err(r) => msg.push_str(&format!("；且 ROLLBACK 失败: {r}")),
    }
    msg + "；该连接状态不干净，必须丢弃，不得复用"
}

/// 镜像 memories 是否有该列（旧夹具/旧库缺列则该字段镜像跳过，不报错）。
fn meta_mirror_has_col(tx: &Connection, col: &str) -> bool {
    tx.query_row("SELECT COUNT(*) FROM pragma_table_info('memories') WHERE name=?", [col],
        |r| r.get::<_, i64>(0)).unwrap_or(0) > 0
}

/// 读真相源某字段现值的文本形（列缺失视同空值——不因旧库缺列让整批失败）。
fn meta_current(tx: &Connection, id: &str, field: &str) -> Result<Option<String>, String> {
    let has: i64 = tx.query_row("SELECT COUNT(*) FROM pragma_table_info('memories','detail') WHERE name=?", [field],
        |r| r.get(0)).unwrap_or(0);
    if has == 0 {
        return Ok(None);
    }
    let sql: String = ["SELECT COALESCE(CAST(", field, " AS TEXT),'') FROM detail.memories WHERE id=?"].concat();
    let mut st = tx.prepare(&sql).map_err(|e| e.to_string())?;
    let mut rows = st.query([id]).map_err(|e| e.to_string())?;
    Ok(match rows.next().map_err(|e| e.to_string())? {
        Some(r) => { let v: String = r.get(0).map_err(|e| e.to_string())?; if v.is_empty() { None } else { Some(v) } }
        None => return Err(format!("记忆 {id} 不存在")),
    })
}

/// 读真相源某字段的原始值（保留数值类型，供镜像同步用）。行不存在 → Err；列缺失 → Null。
fn meta_current_val(tx: &Connection, id: &str, field: &str) -> Result<rusqlite::types::Value, String> {
    let has: i64 = tx.query_row("SELECT COUNT(*) FROM pragma_table_info('memories','detail') WHERE name=?", [field],
        |r| r.get(0)).unwrap_or(0);
    if has == 0 {
        return Ok(rusqlite::types::Value::Null);
    }
    let sql: String = ["SELECT ", field, " FROM detail.memories WHERE id=?"].concat();
    let mut st = tx.prepare(&sql).map_err(|e| e.to_string())?;
    let mut rows = st.query([id]).map_err(|e| e.to_string())?;
    match rows.next().map_err(|e| e.to_string())? {
        Some(r) => r.get(0).map_err(|e| e.to_string()),
        None => Err(format!("记忆 {id} 不存在")),
    }
}

/// 字段值 → 事件里的 importance 数字（对端按 as_f64.unwrap_or(0.5) 取）。
fn meta_imp_num(v: &rusqlite::types::Value) -> f64 {
    use rusqlite::types::Value;
    match v {
        Value::Real(x) => *x,
        Value::Integer(i) => *i as f64,
        Value::Text(s) => s.trim().parse::<f64>().unwrap_or(0.5),
        _ => 0.5,
    }
}

/// 现值与期望值是否相等：importance 按数值比较（库里 CAST 出来是 1.0/0.0，调用方可能写 "1"/"0"/"1e-1"），
/// 任一侧解析不成数字时退回文本比较；其余字段走 meta_value_eq（None 与空串等价）。
fn meta_field_eq(field: &str, cur: Option<&str>, expect: Option<&str>) -> bool {
    if field == "importance" {
        let num = |v: Option<&str>| v.and_then(|s| s.trim().parse::<f64>().ok()).filter(|x| x.is_finite());
        if let (Some(x), Some(y)) = (num(cur), num(expect)) {
            return (x - y).abs() < 1e-9;
        }
    }
    meta_value_eq(cur, expect)
}

/// 文本字段新值 trim 后落库。
fn meta_norm_new(_field: &str, new: &str) -> String {
    new.trim().to_string()
}

/// 写入值：importance 解析成数字落 REAL 列；文本字段空值一律写 ''（绝不写 NULL——refresh_kernel
/// 对真相源是非 Option 读取，任一列为 NULL 整行被丢）。
fn meta_to_value(field: &str, val: Option<&str>) -> rusqlite::types::Value {
    let s = val.unwrap_or("").trim().to_string();
    if field == "importance" {
        if let Ok(x) = s.parse::<f64>() {
            if x.is_finite() { return rusqlite::types::Value::Real(x); }
        }
    }
    rusqlite::types::Value::Text(s)
}

/// 真相源落一个字段（白名单列名，见 meta_batch_check）。
fn meta_write(tx: &Connection, id: &str, field: &str, val: Option<&str>) -> Result<(), String> {
    let sql: String = ["UPDATE detail.memories SET ", field, "=? WHERE id=?"].concat();
    tx.execute(&sql, rusqlite::params![meta_to_value(field, val), id])
        .map_err(|e| format!("真相源写入失败: {e}"))?;
    Ok(())
}

/// 真相源里这条记忆的状态；缺 status 列（极旧库）视同 active。
fn meta_status(tx: &Connection, id: &str) -> Result<String, String> {
    let has: i64 = tx.query_row("SELECT COUNT(*) FROM pragma_table_info('memories','detail') WHERE name='status'",
        [], |r| r.get(0)).unwrap_or(0);
    if has == 0 {
        return Ok("active".into());
    }
    let v: Option<String> = tx.query_row("SELECT status FROM detail.memories WHERE id=?", [id], |r| r.get(0))
        .map_err(|_| format!("记忆 {id} 不存在"))?;
    Ok(v.unwrap_or_default())
}

/// 真相源里这条记忆还在不在。
fn meta_exists(tx: &Connection, id: &str) -> bool {
    tx.query_row("SELECT COUNT(*) FROM detail.memories WHERE id=?", [id], |r| r.get::<_, i64>(0))
        .unwrap_or(0) > 0
}

/// 事件的空间：取真相源 memories.space_id；该库缺列时退回镜像行，再退回 default
/// （空间列不在白名单内，不会被本函数改）。
fn meta_space(tx: &Connection, id: &str) -> String {
    let has = |db: &str| -> bool {
        tx.query_row("SELECT COUNT(*) FROM pragma_table_info('memories',?) WHERE name='space_id'", [db],
            |r| r.get::<_, i64>(0)).unwrap_or(0) > 0
    };
    if has("detail") {
        if let Ok(s) = tx.query_row("SELECT space_id FROM detail.memories WHERE id=?", [id], |r| r.get::<_, String>(0)) {
            if !s.is_empty() { return s; }
        }
    }
    if has("main") {
        if let Ok(s) = tx.query_row("SELECT space_id FROM memories WHERE id=?", [id], |r| r.get::<_, String>(0)) {
            if !s.is_empty() { return s; }
        }
    }
    "default".to_string()
}

/// 镜像同步：同名列照改（镜像缺的列跳过，值取真相源原始类型）、rev 加一、发 outbox 事件。
/// 事件行：op=upsert（同步对端只对 upsert/delete 落库，其它 op 不写库却回 accepted；行形态照
/// agent.rs remember 的 upsert + rules_api:fs_write_memory_in 的前后 rev），payload 是整条口径且
/// importance 发数字（对端 as_f64.unwrap_or(0.5)，发字符串会被清成 0.5）。
/// 镜像缺 rev 列或缺行 → 返回 false（调用方计数并打 warn，待 refresh_kernel 对账）。
/// 只改镜像没有的列（如 source_grounding）时也递增 rev 并发事件——账面与事件取整条。
fn meta_mirror_sync(tx: &Connection, id: &str, fields: &[&str], batch_tag: &str) -> Result<bool, String> {
    if !meta_mirror_has_col(tx, "rev") {
        return Ok(false);
    }
    let rev: Option<i64> = tx.query_row("SELECT rev FROM memories WHERE id=?", [id], |r| r.get(0)).ok();
    let Some(rev) = rev else { return Ok(false) };
    let cols: Vec<&str> = fields.iter().copied().filter(|c| meta_mirror_has_col(tx, c)).collect();
    if !cols.is_empty() {
        let mut vals: Vec<rusqlite::types::Value> = cols.iter()
            .map(|c| meta_current_val(tx, id, c).map(|v| match v { rusqlite::types::Value::Null => rusqlite::types::Value::Text(String::new()), other => other }))
            .collect::<Result<_, String>>()?;
        vals.push(rusqlite::types::Value::Text(id.to_string()));
        let sql = format!("UPDATE memories SET {} WHERE id=?", cols.iter().map(|c| format!("{c}=?")).collect::<Vec<_>>().join(","));
        let mut st = tx.prepare(&sql).map_err(|e| e.to_string())?;
        st.execute(rusqlite::params_from_iter(vals.iter())).map_err(|e| format!("镜像写入失败: {e}"))?;
    }
    tx.execute("UPDATE memories SET rev=rev+1 WHERE id=?", [id])
        .map_err(|e| format!("镜像 rev 递增失败: {e}"))?;
    // payload 与 fs_write_memory_in 同口径：对端 apply 按整条 upsert 取 title/content/type/
    // importance/labels，只发改动字段会把未改字段清空。
    let (title, content, mtype, labels): (String, String, String, String) = tx.query_row(
        "SELECT COALESCE(title,''),COALESCE(content,''),COALESCE(type,'fact'),COALESCE(labels,'')
                FROM detail.memories WHERE id=?",
        [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).map_err(|e| e.to_string())?;
    // 现出处单独读：列不存在或读不出按空串（对端按「没带」保留原值）
    let grounding: String = tx.query_row(
        "SELECT COALESCE(source_grounding,'') FROM detail.memories WHERE id=?", [id], |r| r.get(0))
        .ok().unwrap_or_default();
    let imp = meta_imp_num(&meta_current_val(tx, id, "importance")?);
    let space = meta_space(tx, id);
    // EXP payload 带上出处—— / T7 写的出处要随同步带到对端，
    // 否则对端夜里会给「事实型、来源非空、缺出处」的记忆挂溯源缺口票
    tx.execute(
        "INSERT OR IGNORE INTO outbox(event_id,space_id,object_type,object_id,op,base_revision,revision,payload,created_at)
         VALUES(?,?,'memory',?,'upsert',?,?,?,?)",
        rusqlite::params![format!("mem-meta:{batch_tag}:{}", uuid_v4()), space, id, rev, rev + 1,
            serde_json::json!({"title": title, "content": content, "type": mtype,
                                 "importance": imp, "labels": labels,
                                 "source_grounding": grounding}).to_string(), now_utc()])
        .map_err(|e| format!("outbox 入队失败（与本批一同回滚）: {e}"))?;
    Ok(true)
}

/// 修改流水表的列定义（增强项 / T9 共用）：T3 经 ATTACH 写 detail. 一侧，T9 直接写真相源连接。
pub(crate) const META_LEDGER_COLUMNS: &str = "id TEXT PRIMARY KEY, mem_id TEXT, field TEXT, old_value TEXT, new_value TEXT, \
    reason TEXT, batch_id TEXT, ts TEXT, rolled_back_at TEXT DEFAULT ''";

/// 通用元数据修改：一批记忆（≤ META_BATCH_MAX 条）改 type/labels/importance/source_grounding。
/// 每条：现值与调用方给的旧值不等 → 跳过（skipped_changed，不盖期间的改动）；相等 → 改真相源、
/// 同步镜像（rev+1）、写账本行（旧值全量留：取库里真实被替换的值，空值记 ''）、发 outbox upsert 事件。
/// 任一步出错整批回滚。账本建在真相源：memory_meta_ledger。审计一行（只有计数与原因）。
/// skipped_inactive：真相源 status 不是 active 的条数（整条跳过：不改、不记账、不发事件）。
/// mirror_skipped：真相源已改但镜像缺行/缺 rev 列、没同步也没发事件的条数（待 refresh_kernel 对账）。
pub(crate) fn update_memory_meta_on(kernel: &mut Connection, mem_db_path: &str,
    batch: &[(String, Vec<MetaField>)], reason: &str) -> Result<serde_json::Value, String> {
    meta_batch_check(batch)?;
    let batch_id = format!("mm_{}", &uuid_v4()[..12]);
    let (mut updated, mut skipped_changed, mut ledger_rows, mut mirror_skipped, mut skipped_inactive) =
        (0usize, 0usize, 0usize, 0usize, 0usize);
    let n = batch.len();
    with_detail_tx(kernel, mem_db_path, |tx| {
        tx.execute_batch(&format!("CREATE TABLE IF NOT EXISTS detail.memory_meta_ledger({META_LEDGER_COLUMNS})"))
            .map_err(|e| format!("账本建表失败: {e}"))?;
        let ts = now_utc();
        for (id, fields) in batch {
            // 非 active（superseded/archived/…）整条跳过：不改、不记账、不发事件——同步对端对 upsert
            // 一律按 active 重建，给被取代的记忆发事件会让它在对端复活
            if meta_status(tx, id)? != "active" {
                skipped_inactive += 1;
                continue;
            }
            // 先整体判定：任一字段现值≠旧值 → 整条跳过（同一条的字段要么全改要么全不改）
            let mut stale = false;
            for f in fields {
                if !meta_field_eq(f.name, meta_current(tx, id, f.name)?.as_deref(), f.old.as_deref()) {
                    stale = true;
                }
            }
            if stale {
                skipped_changed += 1;
                continue;
            }
            for f in fields {
                // 旧值取库里真实被替换的值（空即 ''），新值取落库后的规范文本——回滚比较与账本对得上
                let old_text = meta_current(tx, id, f.name)?.unwrap_or_default();
                let new_norm = meta_norm_new(f.name, &f.new);
                meta_write(tx, id, f.name, Some(new_norm.as_str()))?;
                let new_text = meta_current(tx, id, f.name)?.unwrap_or_default();
                tx.execute(
                    "INSERT INTO detail.memory_meta_ledger(id,mem_id,field,old_value,new_value,reason,batch_id,ts)
                     VALUES(?,?,?,?,?,?,?,?)",
                    rusqlite::params![format!("{batch_id}:{id}:{}", f.name), id, f.name,
                        old_text, new_text, reason, batch_id, ts])
                    .map_err(|e| format!("账本写入失败: {e}"))?;
                ledger_rows += 1;
            }
            let cols: Vec<&str> = fields.iter().map(|f| f.name).collect();
            if !meta_mirror_sync(tx, id, &cols, "up")? {
                mirror_skipped += 1;
                log_event("warn", "mirror", &format!(
                    "memory_meta 批 {batch_id}：记忆 {id} 在内核镜像缺行或缺 rev 列，本次未同步镜像、未发同步事件（待 refresh_kernel 对账）"));
            }
            updated += 1;
        }
        tx.execute(
            "INSERT INTO detail.audit_log(ts,user,action,target_id,details) VALUES(?,?,?,?,?)",
            rusqlite::params![ts, "memory_meta", "update", batch_id,
                serde_json::json!({"total": n, "updated": updated, "skipped_changed": skipped_changed,
                    "skipped_inactive": skipped_inactive, "mirror_skipped": mirror_skipped,
                    "reason": reason}).to_string()])
            .map_err(|e| format!("审计写入失败: {e}"))?;
        Ok(())
    })?;
    Ok(serde_json::json!({"ok": true, "updated": updated, "skipped_changed": skipped_changed,
        "skipped_inactive": skipped_inactive, "mirror_skipped": mirror_skipped,
        "ledger_rows": ledger_rows, "batch_id": batch_id}))
}

/// 条件回滚一个批：该批账本行里现值仍等于当时写入的新值才改回旧值（镜像同步、rev+1、outbox），
/// 否则跳过（skipped_changed）；回滚成功的行记 rolled_back_at。一个个事务。
/// missing：记忆行已被删除、无可恢复的行（账本行同样记 rolled_back_at，不再反复出现）。
/// 与更新路径同口径：status 不是 active 的记忆整条跳过，每条记忆计入 skipped_inactive（按记忆数，
/// 不按账本行数）。文本字段的旧值为空时写回 ''，不写 NULL。
pub(crate) fn rollback_memory_meta_on(kernel: &mut Connection, mem_db_path: &str,
    batch_id: &str) -> Result<serde_json::Value, String> {
    if batch_id.trim().is_empty() {
        return Err("batch_id 为空".into());
    }
    let (mut rolled_back, mut skipped_changed, mut missing, mut mirror_skipped, mut skipped_inactive) =
        (0usize, 0usize, 0usize, 0usize, 0usize);
    with_detail_tx(kernel, mem_db_path, |tx| {
        let has: i64 = tx.query_row(
            "SELECT COUNT(*) FROM detail.sqlite_master WHERE type='table' AND name='memory_meta_ledger'", [], |r| r.get(0))
            .map_err(|e| e.to_string())?;
        if has == 0 {
            return Err(format!("批次 {batch_id} 不存在（账本未建）"));
        }
        let mut st = tx.prepare(
            "SELECT id,mem_id,field,old_value,new_value FROM detail.memory_meta_ledger
             WHERE batch_id=? AND rolled_back_at='' ORDER BY id").map_err(|e| e.to_string())?;
        let got = st.query_map([batch_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?,
            r.get::<_, String>(2)?, r.get::<_, Option<String>>(3)?, r.get::<_, String>(4)?)))
            .map_err(|e| e.to_string())?.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())?;
        drop(st);
        if got.is_empty() {
            return Err(format!("批次 {batch_id} 不存在或已全部回滚"));
        }
        let ts = now_utc();
        // 先查白名单，再碰任何现值（账本行被篡改时不拿它的字段名去拼 SQL）
        for (lid, _, field, _, _) in &got {
            if !META_FIELDS.contains(&field.as_str()) && !META_ROLLBACK_ONLY_FIELDS.contains(&field.as_str()) {
                return Err(format!("账本行 {lid} 字段不在白名单: {field}"));
            }
        }
        let mut by_mem: std::collections::BTreeMap<String, Vec<&str>> = std::collections::BTreeMap::new();
        // 与更新路径同口径：记忆在更新之后被取代/归档的整条跳过（不改、账本行不动、不发事件——
        // 同步对端对 upsert 一律按 active 重建）。按记忆只查一次状态，每条记忆计一次。
        let mut inactive: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
        for (lid, mid, field, old, new) in &got {
            let off = *inactive.entry(mid.clone()).or_insert_with(|| {
                meta_exists(tx, mid) && meta_status(tx, mid).unwrap_or("active".into()) != "active"
            });
            if off {
                continue;
            }
            if !meta_exists(tx, mid) {
                tx.execute("UPDATE detail.memory_meta_ledger SET rolled_back_at=? WHERE id=?",
                    rusqlite::params![ts, lid]).map_err(|e| format!("账本回滚标记失败: {e}"))?;
                missing += 1;
                log_event("warn", "memory_meta", &format!(
                    "回滚批 {batch_id}：记忆 {mid} 已不存在，字段 {field} 无可恢复，账本行 {lid} 记已处理"));
                continue;
            }
            if !meta_field_eq(field, meta_current(tx, mid, field)?.as_deref(), Some(new.as_str())) {
                skipped_changed += 1;
                continue;
            }
            let old_text = old.as_deref().unwrap_or("");
            if field == "importance" && old_text.trim().parse::<f64>().map(|v| v.is_finite()).unwrap_or(false) == false {
                // 入口已拒绝空旧值的 importance 入账；只有历史脏行会走到这里——不猜旧值，不回写
                skipped_changed += 1;
                log_event("warn", "memory_meta", &format!(
                    "回滚批 {batch_id}：账本行 {lid} 的 importance 旧值无法解析（{old_text:?}），未回写"));
                continue;
            }
            meta_write(tx, mid, field, Some(old_text))?;
            tx.execute("UPDATE detail.memory_meta_ledger SET rolled_back_at=? WHERE id=?",
                rusqlite::params![ts, lid]).map_err(|e| format!("账本回滚标记失败: {e}"))?;
            by_mem.entry(mid.clone()).or_default().push(field.as_str());
            rolled_back += 1;
        }
        skipped_inactive = inactive.values().filter(|v| **v).count();
        for (mid, cols) in &by_mem {
            if !meta_mirror_sync(tx, mid, cols, "rb")? {
                mirror_skipped += 1;
                log_event("warn", "mirror", &format!(
                    "memory_meta 回滚批 {batch_id}：记忆 {mid} 在内核镜像缺行或缺 rev 列，本次未同步镜像、未发同步事件"));
            }
        }
        tx.execute(
            "INSERT INTO detail.audit_log(ts,user,action,target_id,details) VALUES(?,?,?,?,?)",
            rusqlite::params![ts, "memory_meta", "rollback", batch_id,
                serde_json::json!({"total": got.len(), "rolled_back": rolled_back,
                    "skipped_changed": skipped_changed, "skipped_inactive": skipped_inactive,
                    "missing": missing, "mirror_skipped": mirror_skipped}).to_string()])
            .map_err(|e| format!("审计写入失败: {e}"))?;
        Ok(())
    })?;
    Ok(serde_json::json!({"ok": true, "rolled_back": rolled_back, "skipped_changed": skipped_changed,
        "skipped_inactive": skipped_inactive, "missing": missing, "mirror_skipped": mirror_skipped,
        "batch_id": batch_id}))
}

#[cfg(test)]
mod exp_t3_meta_tests {
    use super::*;
    use rusqlite::Connection;

    /// 临时双库夹具（全路径入参，不碰 ST_HOME）：memory.db 真相源（含 audit_log）+ kernel.db 镜像/outbox。
    /// 贴合生产：audit_log 只在真相源 memory.db，内核库 kernel.db 没有这张表（conn.rs:1834）。
    /// 两库都开 WAL——与生产一致（conn.rs init 各 PRAGMA journal_mode=WAL）。
    struct Fx {
        dir: std::path::PathBuf,
        mp: String,
        mem: Connection,
        kernel: Connection,
    }
    impl Fx {
        fn new(tag: &str) -> Fx {
            let dir = std::env::temp_dir().join(format!("st_exp_t3_{tag}_{}", &uuid_v4()[..8]));
            std::fs::create_dir_all(&dir).unwrap();
            let mem = Connection::open(dir.join("memory.db")).unwrap();
            mem.execute_batch("PRAGMA journal_mode=WAL;
                CREATE TABLE memories(
                  id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT, importance REAL,
                  labels TEXT, source_ref TEXT, created_at TEXT, status TEXT, owner TEXT,
                  last_confirmed TEXT, claim_status TEXT, importance_cap REAL, relation TEXT,
                  is_latest INTEGER, valid_from TEXT, valid_to TEXT, cognitive_type TEXT,
                  follow_up_at TEXT, supersedes TEXT, space_id TEXT, source_grounding TEXT);").unwrap();
            let kernel = Connection::open(dir.join("kernel.db")).unwrap();
            kernel.execute_batch("PRAGMA journal_mode=WAL;
                CREATE TABLE memories(
                  id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT, importance REAL,
                  labels TEXT, source_ref TEXT, status TEXT, vector BLOB, origin TEXT,
                  space_id TEXT, rev INTEGER);
                CREATE TABLE outbox(event_id TEXT PRIMARY KEY, space_id TEXT, object_type TEXT,
                  object_id TEXT, op TEXT, base_revision INTEGER, revision INTEGER,
                  payload TEXT, created_at TEXT);").unwrap();
            mem.execute_batch("CREATE TABLE audit_log(ts TEXT, user TEXT, action TEXT, target_id TEXT, details TEXT);").unwrap();
            // 本线程的 log_event 落临时目录（函数内 mirror 缺行会打 warn），绝不写生产日志
            crate::log::log_path_override_set(Some(dir.join("kernel.log").to_str().unwrap().to_string()));
            let mp = dir.join("memory.db").to_str().unwrap().to_string();
            Fx { dir, mp, mem, kernel }
        }
        /// 两库同值落位一条活跃记忆（镜像 rev=3，无 source_grounding 列——真实镜像就没有该列）。
        fn seed(&self, id: &str, mtype: &str, imp: f64, labels: &str, grounding: &str) {
            self.mem.execute("INSERT INTO memories(id,title,content,type,importance,labels,created_at,status,space_id,source_grounding)
                VALUES(?1,?1,'正文',?2,?3,?4,'2026-01-01','active','default',?5)",
                rusqlite::params![id, mtype, imp, labels, grounding]).unwrap();
            self.kernel.execute("INSERT INTO memories(id,title,content,type,importance,labels,status,vector,origin,space_id,rev)
                VALUES(?1,?1,'正文',?2,?3,?4,'active',X'0102','desktop','default',3)",
                rusqlite::params![id, mtype, imp, labels]).unwrap();
        }
        /// (type, importance 文本, labels, source_grounding)
        /// 非 Option 读取（与 refresh_kernel 同款：任一列为 NULL 整行取不出 → 这里直接 panic 暴露）
        fn mem_vals(&self, id: &str) -> (String, String, String, String) {
            self.mem.query_row("SELECT type,CAST(importance AS TEXT),labels,source_grounding FROM memories WHERE id=?",
                [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap()
        }
        /// refresh_kernel 的读法原样（ingest.rs refresh：id,title,content,type,importance,labels,status）
        fn refresh_readable(&self, id: &str) -> bool {
            self.mem.query_row("SELECT id,title,content,type,importance,labels,status FROM memories WHERE id=?", [id],
                |r| Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?, r.get::<_,String>(2)?, r.get::<_,String>(3)?,
                    r.get::<_,f64>(4)?, r.get::<_,String>(5)?, r.get::<_,String>(6)?))).is_ok()
        }
        fn typeof_col(&self, id: &str, col: &str) -> String {
            self.mem.query_row(&format!("SELECT typeof({col}) FROM memories WHERE id=?"), [id], |r| r.get(0)).unwrap()
        }
        fn log_text(&self) -> String {
            crate::log::log_flush_wait(3000);
            std::fs::read_to_string(self.dir.join("kernel.log")).unwrap_or_default()
        }
        fn busy_timeout(&self) -> i64 {
            self.kernel.query_row("PRAGMA busy_timeout", [], |r| r.get(0)).unwrap()
        }
        fn clean(&self) -> bool {
            let n: i64 = self.kernel.query_row("SELECT COUNT(*) FROM pragma_database_list", [], |r| r.get(0)).unwrap();
            self.kernel.is_autocommit() && n == 1
        }
        /// (type, importance 文本, labels, rev)
        fn kernel_vals(&self, id: &str) -> (String, String, String, i64) {
            self.kernel.query_row("SELECT type,CAST(importance AS TEXT),labels,rev FROM memories WHERE id=?",
                [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap()
        }
        fn kcount(&self, sql: &str) -> i64 { self.kernel.query_row(sql, [], |r| r.get(0)).unwrap() }
        /// 内核库里有没有某张表
        fn kernel_has_table(&self, t: &str) -> bool {
            self.kernel.query_row("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?", [t],
                |r| r.get::<_, i64>(0)).unwrap() > 0
        }
        /// 审计行（按 action），来自真相源 detail.audit_log
        fn audit_rows(&self, action: &str) -> Vec<(String, String, String, String, String)> {
            let mut st = self.mem.prepare("SELECT ts,user,action,target_id,details FROM audit_log WHERE action=? ORDER BY rowid").unwrap();
            st.query_map([action], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
                .unwrap().collect::<Result<_, _>>().unwrap()
        }
        /// 账本行数（账本表还没建 → 0）
        fn ledger(&self, tail: &str) -> i64 {
            self.mem.query_row(&format!("SELECT COUNT(*) FROM memory_meta_ledger {tail}"), [], |r| r.get(0))
                .unwrap_or(0)
        }
        fn drop_tables(&self) {
            let _ = self.mem.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
            let _ = self.kernel.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
        }
    }
    impl Drop for Fx {
        fn drop(&mut self) {
            self.drop_tables();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
    fn f(name: &'static str, old: &str, new: &str) -> MetaField {
        MetaField { name, old: Some(old.to_string()), new: new.to_string() }
    }
    fn batch(ids: &[&str], fields: Vec<MetaField>) -> Vec<(String, Vec<MetaField>)> {
        ids.iter().map(|i| (i.to_string(), fields.clone())).collect()
    }

    #[test]
    fn t3_pure_value_eq_treats_none_and_empty_as_equal() {
        assert!(meta_value_eq(None, None));
        assert!(meta_value_eq(None, Some("")));
        assert!(meta_value_eq(Some(""), None));
        assert!(!meta_value_eq(None, Some("fact")));
        assert!(!meta_value_eq(Some("0.5"), Some("0.6")));
        assert!(meta_value_eq(Some("lesson"), Some("lesson")));
    }

    #[test]
    fn t3_pure_batch_check_rejects_bad_input() {
        assert!(meta_batch_check(&batch(&["m1"], vec![f("type", "fact", "lesson")])).is_ok());
        // 超过 50 条
        let ids: Vec<String> = (0..51).map(|i| format!("m{i}")).collect();
        let big: Vec<(String, Vec<MetaField>)> = ids.iter()
            .map(|i| (i.clone(), vec![f("type", "fact", "lesson")])).collect();
        let e = meta_batch_check(&big).unwrap_err();
        assert!(e.contains("50") && e.contains("51"), "{e}");
        let ok: Vec<(String, Vec<MetaField>)> = ids[..50].iter()
            .map(|i| (i.clone(), vec![f("type", "fact", "lesson")])).collect();
        assert!(meta_batch_check(&ok).is_ok());
        // 非法字段名与 SQL 注入形态：都走不进 SQL 文本
        for bad in ["status", "rev", "id", "Type", "", "type=rev+1 WHERE 1=1 --", "type\"; DROP TABLE memories; --"] {
            let e = meta_batch_check(&batch(&["m1"], vec![MetaField { name: bad, old: None, new: "x".into() }]))
                .unwrap_err();
            assert!(e.contains("不允许修改的字段"), "{bad}: {e}");
        }
        // 空批、空字段清单、空 id
        assert!(meta_batch_check(&[]).is_err());
        assert!(meta_batch_check(&[("m1".into(), vec![])]).is_err());
        assert!(meta_batch_check(&[("  ".into(), vec![f("type", "a", "b")])]).is_err());
    }

    #[test]
    fn t3_update_changes_both_dbs_rev_ledger_outbox_audit() {
        let mut fx = Fx::new("upd");
        fx.seed("m1", "fact", 0.5, "会话来源", "");
        fx.seed("m2", "fact", 0.4, "来源提炼", "旧证据");
        let b = vec![
            ("m1".into(), vec![f("type", "fact", "lesson"), f("labels", "会话来源", "来源提炼"),
                               MetaField { name: "importance", old: Some("0.5".into()), new: "0.8".into() }]),
            ("m2".into(), vec![MetaField { name: "source_grounding", old: Some("旧证据".into()), new: "新证据".into() }]),
        ];
        let r = update_memory_meta_on(&mut fx.kernel, &fx.mp, &b, "T3 测试：存量回填").unwrap();
        assert_eq!(r["ok"], serde_json::json!(true));
        assert_eq!(r["updated"], serde_json::json!(2));
        assert_eq!(r["skipped_changed"], serde_json::json!(0));
        assert_eq!(r["ledger_rows"], serde_json::json!(4));
        let bid = r["batch_id"].as_str().unwrap().to_string();
        assert!(bid.starts_with("mm_") && !bid.contains(':'), "{bid}");
        // 两库都变；镜像没有 source_grounding 列 → 只改真相源；rev 各加一
        assert_eq!(fx.mem_vals("m1"), ("lesson".into(), "0.8".into(), "来源提炼".into(), "".into()));
        assert_eq!(fx.kernel_vals("m1"), ("lesson".into(), "0.8".into(), "来源提炼".into(), 4));
        assert_eq!(fx.mem_vals("m2"), ("fact".into(), "0.4".into(), "来源提炼".into(), "新证据".into()));
        assert_eq!(fx.kernel_vals("m2"), ("fact".into(), "0.4".into(), "来源提炼".into(), 4));
        // 未动的列不动
        assert_eq!(fx.kcount("SELECT COUNT(*) FROM memories WHERE vector=X'0102' AND status='active'"), 2);
        // 账本：旧值全量留、带批次与原因、未回滚
        let rows: Vec<(String, String, Option<String>, String, String, String, String)> = {
            let mut st = fx.mem.prepare("SELECT mem_id,field,old_value,new_value,reason,batch_id,rolled_back_at
                FROM memory_meta_ledger ORDER BY id").unwrap();
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))
                .unwrap().collect::<Result<_, _>>().unwrap()
        };
        let got: Vec<(String, String, Option<String>, String)> = rows.iter()
            .map(|(m, fld, o, n, ..)| (m.clone(), fld.clone(), o.clone(), n.clone())).collect();
        assert_eq!(got, vec![
            ("m1".into(), "importance".into(), Some("0.5".into()), "0.8".into()),
            ("m1".into(), "labels".into(), Some("会话来源".into()), "来源提炼".into()),
            ("m1".into(), "type".into(), Some("fact".into()), "lesson".into()),
            ("m2".into(), "source_grounding".into(), Some("旧证据".into()), "新证据".into()),
        ]);
        assert!(rows.iter().all(|r| r.4 == "T3 测试：存量回填" && r.5 == bid && r.6.is_empty()));
        // outbox：每条记忆一个 update 事件，base/revision 取 rev 前后值，payload 是整条口径
        let evs: Vec<(String, String, i64, i64, String)> = {
            let mut st = fx.kernel.prepare("SELECT object_id,op,base_revision,revision,payload FROM outbox ORDER BY object_id").unwrap();
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
                .unwrap().collect::<Result<_, _>>().unwrap()
        };
        assert_eq!(evs.len(), 2);
        assert_eq!((evs[0].0.as_str(), evs[0].1.as_str(), evs[0].2, evs[0].3), ("m1", "upsert", 3, 4));
        assert_eq!((evs[1].0.as_str(), evs[1].1.as_str(), evs[1].2, evs[1].3), ("m2", "upsert", 3, 4));
        // 同步对端只对 upsert/delete 落库（api_sync apply）：op 必须是二者之一
        for ev in &evs { assert!(ev.1 == "upsert" || ev.1 == "delete", "对端不认的 op: {}", ev.1); }
        let pj: serde_json::Value = serde_json::from_str(&evs[0].4).unwrap();
        // EXP 事件带上出处
        assert_eq!(pj, serde_json::json!({"title": "m1", "content": "正文", "type": "lesson",
            "importance": 0.8, "labels": "来源提炼", "source_grounding": ""}));
        // 对端按 as_f64.unwrap_or(0.5) 取重要性：必须是数字，否则被清成 0.5
        let imp = serde_json::from_str::<serde_json::Value>(&evs[0].4).unwrap()["importance"].clone();
        assert_eq!(imp.as_f64(), Some(0.8), "{imp}");
        let imp2 = serde_json::from_str::<serde_json::Value>(&evs[1].4).unwrap()["importance"].clone();
        assert_eq!(imp2.as_f64(), Some(0.4), "{imp2}");
        // 审计一行：只有计数与原因，不带记忆正文
        // 审计一行落在真相源 detail.audit_log（内核库没有这张表）：只有计数与原因，不带记忆正文
        assert!(!fx.kernel_has_table("audit_log"), "内核库不应有 audit_log");
        let audit = fx.audit_rows("update");
        assert_eq!(audit.len(), 1);
        let (user, action, details) = (audit[0].1.clone(), audit[0].2.clone(), audit[0].4.clone());
        assert_eq!(audit[0].3, bid, "审计 target_id=批次号");
        assert!(!audit[0].0.is_empty(), "审计要带时间戳");
        assert_eq!((user.as_str(), action.as_str()), ("memory_meta", "update"));
        let dj: serde_json::Value = serde_json::from_str(&details).unwrap();
        assert_eq!(dj, serde_json::json!({"total": 2, "updated": 2, "skipped_changed": 0, "skipped_inactive": 0, "mirror_skipped": 0,
            "reason": "T3 测试：存量回填"}));
        assert!(!details.contains("正文"));
        // DETACH 已做：连接上只剩主库
        let n: i64 = fx.kernel.query_row("SELECT COUNT(*) FROM pragma_database_list", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn t3_update_skips_record_changed_elsewhere_and_mirrors_nothing_for_it() {
        let mut fx = Fx::new("skip");
        fx.seed("m1", "fact", 0.5, "a", "");
        fx.seed("m2", "fact", 0.5, "a", "");
        // 调用方读到 m2 旧值之后，老化降权改了 m2 的 importance
        fx.mem.execute("UPDATE memories SET importance=0.3 WHERE id='m2'", []).unwrap();
        let b = batch(&["m1", "m2"], vec![f("type", "fact", "decision"),
            MetaField { name: "importance", old: Some("0.5".into()), new: "0.9".into() }]);
        let r = update_memory_meta_on(&mut fx.kernel, &fx.mp, &b, "r").unwrap();
        assert_eq!((r["updated"].as_u64(), r["skipped_changed"].as_u64(), r["ledger_rows"].as_u64()), (Some(1), Some(1), Some(2)));
        // m2 整条不动（type 也没改）：期间改动没被盖，镜像、rev、账本、outbox 都没有它的痕迹
        assert_eq!(fx.mem_vals("m2"), ("fact".into(), "0.3".into(), "a".into(), "".into()));
        assert_eq!(fx.kernel_vals("m2"), ("fact".into(), "0.5".into(), "a".into(), 3));
        assert_eq!(fx.ledger("WHERE mem_id='m2'"), 0);
        assert_eq!(fx.kcount("SELECT COUNT(*) FROM outbox WHERE object_id='m2'"), 0);
        assert_eq!(fx.mem_vals("m1"), ("decision".into(), "0.9".into(), "a".into(), "".into()));
        // 旧值 None 与库里空串等价：不算「被改过」
        let b = batch(&["m1"], vec![MetaField { name: "source_grounding", old: None, new: "g".into() }]);
        let r = update_memory_meta_on(&mut fx.kernel, &fx.mp, &b, "r").unwrap();
        assert_eq!(r["updated"], serde_json::json!(1));
        assert_eq!(fx.mem_vals("m1").3, "g");
    }

    #[test]
    fn t3_update_rejects_bad_input_without_touching_either_db() {
        let mut fx = Fx::new("reject");
        fx.seed("m1", "fact", 0.5, "a", "");
        let ids: Vec<String> = (0..51).map(|i| format!("m{i}")).collect();
        let big: Vec<(String, Vec<MetaField>)> = ids.iter()
            .map(|i| (i.clone(), vec![f("type", "fact", "lesson")])).collect();
        let e = update_memory_meta_on(&mut fx.kernel, &fx.mp, &big, "r").unwrap_err();
        assert!(e.contains("50"), "{e}");
        let inj = batch(&["m1"], vec![MetaField { name: "type=1,status='archived' --", old: Some("fact".into()), new: "x".into() }]);
        let e = update_memory_meta_on(&mut fx.kernel, &fx.mp, &inj, "r").unwrap_err();
        assert!(e.contains("不允许修改的字段"), "{e}");
        let e = update_memory_meta_on(&mut fx.kernel, &fx.mp, &[], "r").unwrap_err();
        assert!(e.contains("批次为空"), "{e}");
        let e = update_memory_meta_on(&mut fx.kernel, &fx.mp,
            &batch(&["m1"], vec![MetaField { name: "importance", old: Some("0.5".into()), new: "1.5".into() }]), "r").unwrap_err();
        assert!(e.contains("importance"), "{e}");
        let e = update_memory_meta_on(&mut fx.kernel, &fx.mp,
            &batch(&["m1"], vec![MetaField { name: "type", old: Some("fact".into()), new: "  ".into() }]), "r").unwrap_err();
        assert!(e.contains("type"), "{e}");
        assert_eq!(fx.mem_vals("m1"), ("fact".into(), "0.5".into(), "a".into(), "".into()));
        assert_eq!(fx.kernel_vals("m1"), ("fact".into(), "0.5".into(), "a".into(), 3));
        assert_eq!(fx.ledger(""), 0);
        assert_eq!(fx.kcount("SELECT COUNT(*) FROM outbox"), 0);
        // 不存在的记忆：整批回滚
        let e = update_memory_meta_on(&mut fx.kernel, &fx.mp,
            &batch(&["m1", "ghost"], vec![f("type", "fact", "lesson")]), "r").unwrap_err();
        assert!(e.contains("ghost"), "{e}");
        assert_eq!(fx.mem_vals("m1").0, "fact");
        assert_eq!(fx.kernel_vals("m1").0, "fact");
    }

    #[test]
    fn t3_update_midway_error_rolls_back_whole_batch_and_detaches() {
        let mut fx = Fx::new("atomic");
        fx.seed("m1", "fact", 0.5, "a", "");
        fx.seed("m2", "fact", 0.5, "a", "");
        // 第二条写真相源时炸（模拟约束/触发器失败）——第一条已改过镜像与 outbox
        fx.mem.execute_batch("CREATE TRIGGER t3_boom BEFORE UPDATE OF type ON memories
            WHEN NEW.id='m2' BEGIN SELECT RAISE(ABORT,'t3 注入失败'); END;").unwrap();
        let b = batch(&["m1", "m2"], vec![f("type", "fact", "lesson")]);
        let e = update_memory_meta_on(&mut fx.kernel, &fx.mp, &b, "r").unwrap_err();
        assert!(e.contains("t3 注入失败"), "{e}");
        // 两库、账本、outbox、审计全部回到原样
        assert_eq!(fx.mem_vals("m1"), ("fact".into(), "0.5".into(), "a".into(), "".into()));
        assert_eq!(fx.kernel_vals("m1"), ("fact".into(), "0.5".into(), "a".into(), 3));
        assert_eq!(fx.mem_vals("m2"), ("fact".into(), "0.5".into(), "a".into(), "".into()));
        assert_eq!(fx.kernel_vals("m2"), ("fact".into(), "0.5".into(), "a".into(), 3));
        assert_eq!(fx.ledger(""), 0);
        assert_eq!(fx.kcount("SELECT COUNT(*) FROM outbox"), 0);
        assert_eq!(fx.audit_rows("update").len(), 0);
        let n: i64 = fx.kernel.query_row("SELECT COUNT(*) FROM pragma_database_list", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
        // 同一连接可继续用：去掉触发器后重跑成功
        fx.mem.execute_batch("DROP TRIGGER t3_boom").unwrap();
        let r = update_memory_meta_on(&mut fx.kernel, &fx.mp, &b, "r").unwrap();
        assert_eq!(r["updated"], serde_json::json!(2));
    }

    #[test]
    fn t3_rollback_restores_old_values_and_marks_ledger() {
        let mut fx = Fx::new("rb");
        fx.seed("m1", "fact", 0.5, "a", "");
        let b = batch(&["m1"], vec![f("type", "fact", "lesson"), f("labels", "a", "b"),
            MetaField { name: "source_grounding", old: None, new: "g".into() }]);
        let r = update_memory_meta_on(&mut fx.kernel, &fx.mp, &b, "回填").unwrap();
        let bid = r["batch_id"].as_str().unwrap().to_string();
        let out0 = fx.kcount("SELECT COUNT(*) FROM outbox");
        let r = rollback_memory_meta_on(&mut fx.kernel, &fx.mp, &bid).unwrap();
        assert_eq!(r["ok"], serde_json::json!(true));
        assert_eq!(r["rolled_back"], serde_json::json!(3));
        assert_eq!(r["skipped_changed"], serde_json::json!(0));
        assert_eq!(r["batch_id"], serde_json::json!(bid));
        // 旧值回来（空串/NULL 口径照旧值）、镜像同步、rev 再加一
        assert_eq!(fx.mem_vals("m1"), ("fact".into(), "0.5".into(), "a".into(), "".into()));
        assert_eq!(fx.kernel_vals("m1"), ("fact".into(), "0.5".into(), "a".into(), 5));
        // 账本行仍在并记了回滚时间；新增一个 update 事件
        let marked: i64 = fx.mem.query_row("SELECT COUNT(*) FROM memory_meta_ledger WHERE batch_id=? AND rolled_back_at!=''",
            [&bid], |r| r.get(0)).unwrap();
        let total: i64 = fx.mem.query_row("SELECT COUNT(*) FROM memory_meta_ledger WHERE batch_id=?", [&bid], |r| r.get(0)).unwrap();
        assert_eq!((marked, total), (3, 3));
        assert_eq!(fx.kcount("SELECT COUNT(*) FROM outbox"), out0 + 1);
        let (op, base, rev): (String, i64, i64) = fx.kernel.query_row(
            "SELECT op,base_revision,revision FROM outbox ORDER BY rowid DESC LIMIT 1", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!((op.as_str(), base, rev), ("upsert", 4, 5));
        // 已全部回滚的批再回滚 → Err，不重复改
        assert!(rollback_memory_meta_on(&mut fx.kernel, &fx.mp, &bid).is_err());
        assert_eq!(fx.kernel_vals("m1").3, 5);
        assert!(rollback_memory_meta_on(&mut fx.kernel, &fx.mp, "mm_nope").is_err());
        assert!(rollback_memory_meta_on(&mut fx.kernel, &fx.mp, "  ").is_err());
    }

    #[test]
    fn t3_rollback_skips_fields_changed_since_the_batch() {
        let mut fx = Fx::new("rbskip");
        fx.seed("m1", "fact", 0.5, "a", "");
        fx.seed("m2", "fact", 0.5, "a", "");
        let b = batch(&["m1", "m2"], vec![f("type", "fact", "lesson"), f("labels", "a", "b")]);
        let r = update_memory_meta_on(&mut fx.kernel, &fx.mp, &b, "回填").unwrap();
        let bid = r["batch_id"].as_str().unwrap().to_string();
        // 期间：m2 整条被人改走；m1 的 labels 又被人工换过（type 没动）
        fx.mem.execute("UPDATE memories SET type='decision',labels='人工' WHERE id='m2'", []).unwrap();
        fx.mem.execute("UPDATE memories SET labels='人工2' WHERE id='m1'", []).unwrap();
        let r = rollback_memory_meta_on(&mut fx.kernel, &fx.mp, &bid).unwrap();
        assert_eq!((r["rolled_back"].as_u64(), r["skipped_changed"].as_u64()), (Some(1), Some(3)));
        // m1：type 回到 fact，labels 保留人工值；m2：原样
        assert_eq!(fx.mem_vals("m1"), ("fact".into(), "0.5".into(), "人工2".into(), "".into()));
        assert_eq!(fx.mem_vals("m2"), ("decision".into(), "0.5".into(), "人工".into(), "".into()));
        assert_eq!(fx.kernel_vals("m2"), ("lesson".into(), "0.5".into(), "b".into(), 4));
        // 镜像 payload 的 labels 取真相源现值（人工2），不会把旧值带进镜像
        let pj: String = fx.kernel.query_row("SELECT payload FROM outbox WHERE object_id='m1' ORDER BY rowid DESC LIMIT 1",
            [], |r| r.get(0)).unwrap();
        assert_eq!(pj, serde_json::json!({"title": "m1", "content": "正文", "type": "fact",
            "importance": 0.5, "labels": "人工2", "source_grounding": ""}).to_string());
        // 只回滚成功的行记 rolled_back_at
        let marked: i64 = fx.mem.query_row("SELECT COUNT(*) FROM memory_meta_ledger WHERE batch_id=? AND rolled_back_at!=''",
            [&bid], |r| r.get(0)).unwrap();
        assert_eq!(marked, 1);
    }

    #[test]
    fn t3_no_audit_table_in_kernel_update_and_rollback_both_succeed() {
        // 默认部署形态：内核库 kernel.db 只有 memories/outbox，audit_log 在真相源 memory.db。
        // 审计若写错库会 no such table → 整批回滚（T3 首版缺陷，本测试钉住）。
        let mut fx = Fx::new("noaudit");
        fx.seed("m1", "fact", 0.5, "a", "");
        fx.seed("m2", "fact", 0.5, "a", "");
        assert!(!fx.kernel_has_table("audit_log"));
        let b = batch(&["m1", "m2"], vec![f("type", "fact", "lesson")]);
        let r = update_memory_meta_on(&mut fx.kernel, &fx.mp, &b, "钉住审计库别").unwrap();
        let bid = r["batch_id"].as_str().unwrap().to_string();
        assert_eq!(r["updated"], serde_json::json!(2));
        let r = rollback_memory_meta_on(&mut fx.kernel, &fx.mp, &bid).unwrap();
        assert_eq!(r["rolled_back"], serde_json::json!(2));
        // 两库数据与审计行都落在该落的地方
        assert_eq!(fx.mem_vals("m1").0, "fact");
        assert_eq!(fx.kernel_vals("m1").0, "fact");
        assert_eq!(fx.kernel_vals("m2").3, 5);
        assert!(!fx.kernel_has_table("audit_log"), "不得在内核库顺手建 audit_log");
        let ups = fx.audit_rows("update");
        let rbs = fx.audit_rows("rollback");
        assert_eq!((ups.len(), rbs.len()), (1, 1));
        assert_eq!((ups[0].3.as_str(), rbs[0].3.as_str()), (bid.as_str(), bid.as_str()));
        assert_eq!(rbs[0].1, "memory_meta");
        let dj: serde_json::Value = serde_json::from_str(&rbs[0].4).unwrap();
        assert_eq!(dj, serde_json::json!({"total": 2, "rolled_back": 2, "skipped_changed": 0, "skipped_inactive": 0, "missing": 0, "mirror_skipped": 0}));
        // 内核库里只有镜像与 outbox 两张表
        let mut st = fx.kernel.prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name").unwrap();
        let names: Vec<String> = st.query_map([], |r| r.get(0)).unwrap().collect::<Result<_, _>>().unwrap();
        assert_eq!(names, vec!["memories".to_string(), "outbox".to_string()]);
    }

    #[test]
    fn t3_audit_goes_to_truth_source_even_if_kernel_has_same_named_table() {
        // 不带库名的 INSERT INTO audit_log 在 SQLite 里先找 main（内核库）再找挂载库：内核库若恰有
        // 同名表，审计行会静默落错库。本测试钉住两处审计必须显式写 detail.audit_log。
        let mut fx = Fx::new("audit2");
        fx.kernel.execute_batch("CREATE TABLE audit_log(ts TEXT, user TEXT, action TEXT, target_id TEXT, details TEXT);").unwrap();
        fx.seed("m1", "fact", 0.5, "a", "");
        let b = batch(&["m1"], vec![f("labels", "a", "b")]);
        let r = update_memory_meta_on(&mut fx.kernel, &fx.mp, &b, "审计落库").unwrap();
        let bid = r["batch_id"].as_str().unwrap().to_string();
        rollback_memory_meta_on(&mut fx.kernel, &fx.mp, &bid).unwrap();
        let k: i64 = fx.kernel.query_row("SELECT COUNT(*) FROM audit_log", [], |r| r.get(0)).unwrap();
        assert_eq!(k, 0, "审计行不得落进内核库的同名表");
        assert_eq!(fx.audit_rows("update").len(), 1);
        assert_eq!(fx.audit_rows("rollback").len(), 1);
        assert_eq!(fx.mem_vals("m1").2, "a");
        assert_eq!(fx.kernel_vals("m1").2, "a");
    }

    #[test]
    fn t3_pure_batch_check_rejects_bad_new_values() {
        let nf = |name: &'static str, new: &'static str| MetaField { name, old: Some("x".into()), new: new.into() };
        let check = |fs: Vec<MetaField>| meta_batch_check(&[("m1".into(), fs)]);
        // importance：必须是 0 到 1 之间的数字
        for ok in ["0", "1", "0.7", " 0.85 ", "1e-1"] {
            assert!(check(vec![nf("importance", ok)]).is_ok(), "{ok} 应放行");
        }
        for bad in ["1.01", "-0.1", "abc", "", "  ", "NaN", "inf", "0.5;--", "五十"] {
            let e = check(vec![nf("importance", bad)]).unwrap_err();
            assert!(e.contains("importance"), "{bad}: {e}");
        }
        // type 与 labels：trim 后不能为空
        for fld in ["type", "labels"] {
            for bad in ["", "  ", "\t\n"] {
                let e = check(vec![nf(fld, bad)]).unwrap_err();
                assert!(e.contains(fld), "{fld} {bad:?}: {e}");
            }
            assert!(check(vec![nf(fld, " 有内容 ") ]).is_ok());
        }
        // source_grounding 允许清空（人工裁决前可抹掉旧证据）
        assert!(check(vec![nf("source_grounding", "")]).is_ok());
        // 多字段里有一个坏值 → 整批拒绝
        let e = check(vec![nf("type", "lesson"), nf("importance", "2")]).unwrap_err();
        assert!(e.contains("importance"), "{e}");
    }

    #[test]
    fn t3_outbox_space_taken_from_truth_source_with_fallbacks() {
        let mut fx = Fx::new("space");
        // 真相源带空间 → 事件用真相源的空间
        fx.mem.execute("INSERT INTO memories(id,title,content,type,importance,labels,status,space_id)
            VALUES('s1','t','c','fact',0.5,'a','active','ws_truth')", []).unwrap();
        fx.kernel.execute("INSERT INTO memories(id,title,content,type,importance,labels,status,space_id,rev)
            VALUES('s1','t','c','fact',0.5,'a','active','ws_mirror',1)", []).unwrap();
        let r = update_memory_meta_on(&mut fx.kernel, &fx.mp,
            &batch(&["s1"], vec![f("labels", "a", "b")]), "r").unwrap();
        let bid = r["batch_id"].as_str().unwrap().to_string();
        let sp: String = fx.kernel.query_row("SELECT space_id FROM outbox WHERE object_id='s1'", [], |r| r.get(0)).unwrap();
        assert_eq!(sp, "ws_truth");
        // 真相源库缺 space_id 列（旧库）→ 退回镜像行的空间；不因缺列让整批失败
        let dir = std::env::temp_dir().join(format!("st_exp_t3_nospace_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        let mem = Connection::open(dir.join("memory.db")).unwrap();
        mem.execute_batch("CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
            importance REAL, labels TEXT);
            CREATE TABLE audit_log(ts TEXT, user TEXT, action TEXT, target_id TEXT, details TEXT);
            INSERT INTO memories VALUES('s1','t','c','fact',0.5,'a');").unwrap();
        let mp = dir.join("memory.db").to_str().unwrap().to_string();
        let r = update_memory_meta_on(&mut fx.kernel, &mp, &batch(&["s1"], vec![f("labels", "a", "c")]), "r").unwrap();
        assert_eq!(r["updated"], serde_json::json!(1));
        let bid2 = r["batch_id"].as_str().unwrap().to_string();
        let (sp, base, rev): (String, i64, i64) = fx.kernel.query_row(
            "SELECT space_id,base_revision,revision FROM outbox WHERE object_id='s1' ORDER BY rowid DESC LIMIT 1",
            [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        // 镜像 s1 种入 rev=1，第一次更新已加到 2，这次是 2 → 3
        assert_eq!((sp.as_str(), base, rev), ("ws_mirror", 2, 3));
        assert!(rollback_memory_meta_on(&mut fx.kernel, &mp, &bid).is_err(), "旧批不在新库里");
        let rb = rollback_memory_meta_on(&mut fx.kernel, &mp, &bid2).unwrap();
        assert_eq!(rb["rolled_back"], serde_json::json!(1));
        let lb: String = mem.query_row("SELECT labels FROM memories WHERE id='s1'", [], |r| r.get(0)).unwrap();
        assert_eq!(lb, "a");
        drop(mem);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 独占真相源写锁 held_ms 毫秒的写者（另一线程到点释放）。返回持锁连接所在线程的句柄。
    fn hold_truth_lock(mp: &str, held_ms: u64) -> std::thread::JoinHandle<()> {
        let c = Connection::open(mp).unwrap();
        c.execute_batch("PRAGMA busy_timeout=8000; BEGIN IMMEDIATE;").unwrap();
        let mp = mp.to_string();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(held_ms));
            let _ = c.execute_batch("COMMIT");
            drop(c);
            let _ = mp;
        })
    }

    #[test]
    fn t3_rollback_restores_empty_string_never_null_for_text_fields() {
        // 高-2：旧值为空（''）的 type/labels → 更新 → 回滚后必须仍是 ''。写成 NULL 会让
        // refresh_kernel（非 Option 读取）整行丢弃，记忆从检索面消失。
        let mut fx = Fx::new("emptyold");
        fx.seed("m1", "", 0.5, "", "");
        fx.mem.execute("UPDATE memories SET source_grounding=NULL, labels='' WHERE id='m1'", []).unwrap();
        assert!(fx.refresh_readable("m1"));
        let b = vec![("m1".into(), vec![
            MetaField { name: "type", old: None, new: " lesson ".into() },
            MetaField { name: "labels", old: Some("".into()), new: "标签".into() },
            MetaField { name: "source_grounding", old: None, new: "证据".into() }])];
        let r = update_memory_meta_on(&mut fx.kernel, &fx.mp, &b, "空旧值").unwrap();
        assert_eq!(r["updated"], serde_json::json!(1));
        let bid = r["batch_id"].as_str().unwrap().to_string();
        // 账本如实记空串，不是 NULL
        let olds: Vec<Option<String>> = {
            let mut st = fx.mem.prepare("SELECT old_value FROM memory_meta_ledger ORDER BY field").unwrap();
            st.query_map([], |r| r.get(0)).unwrap().collect::<Result<_, _>>().unwrap()
        };
        assert_eq!(olds, vec![Some("".to_string()), Some("".to_string()), Some("".to_string())]);
        let r = rollback_memory_meta_on(&mut fx.kernel, &fx.mp, &bid).unwrap();
        assert_eq!(r["rolled_back"], serde_json::json!(3), "{r}");
        // 非 Option 读取取得出来，且三列都是 ''（text）而不是 NULL
        assert!(fx.refresh_readable("m1"), "回滚后 refresh_kernel 读不出这一行（有列成了 NULL）");
        assert_eq!(fx.mem_vals("m1"), ("".into(), "0.5".into(), "".into(), "".into()));
        for c in ["type", "labels", "source_grounding"] {
            assert_eq!(fx.typeof_col("m1", c), "text", "{c}");
        }
        assert_eq!(fx.kernel_vals("m1"), ("".into(), "0.5".into(), "".into(), 5));
    }

    #[test]
    fn t3_importance_compared_numerically_and_rolls_back() {
        // 中-4：库里 CAST 出来是 1.0/0.0/0.1，调用方给 "1"/"0"/"1e-1" 也必须判成「没被改过」
        let mut fx = Fx::new("impnum");
        fx.seed("a", "fact", 1.0, "l", "");
        fx.seed("b", "fact", 0.0, "l", "");
        fx.seed("c", "fact", 0.1, "l", "");
        let imp = |id: &str, old: &str, new: &str| (id.to_string(), vec![MetaField { name: "importance", old: Some(old.into()), new: new.into() }]);
        let b = vec![imp("a", "1", "0"), imp("b", "0", "1e-1"), imp("c", "1e-1", "1")];
        let r = update_memory_meta_on(&mut fx.kernel, &fx.mp, &b, "数值比较").unwrap();
        assert_eq!((r["updated"].as_u64(), r["skipped_changed"].as_u64()), (Some(3), Some(0)), "{r}");
        let bid = r["batch_id"].as_str().unwrap().to_string();
        // 落库是数值；镜像与事件一致
        for (id, want) in [("a", 0.0), ("b", 0.1), ("c", 1.0)] {
            let v: f64 = fx.mem.query_row("SELECT importance FROM memories WHERE id=?", [id], |r| r.get(0)).unwrap();
            assert!((v - want).abs() < 1e-12, "{id}: {v}");
            let (_, ki, _, _) = fx.kernel_vals(id);
            assert!((ki.parse::<f64>().unwrap_or(-1.0) - v).abs() < 1e-12, "{id}: {ki}");
            let pj: String = fx.kernel.query_row("SELECT payload FROM outbox WHERE object_id=?", [id], |r| r.get(0)).unwrap();
            let pj: serde_json::Value = serde_json::from_str(&pj).unwrap();
            assert_eq!(pj["importance"].as_f64(), Some(v), "{id}: {pj}");
        }
        // 账本旧值是库里真实被替换的值，新值是落库后的规范文本
        let rows: Vec<(String, String, String)> = {
            let mut st = fx.mem.prepare("SELECT mem_id,old_value,new_value FROM memory_meta_ledger ORDER BY mem_id").unwrap();
            st.query_map([], |r| Ok((r.get(0)?, r.get::<_,String>(1)?, r.get::<_,String>(2)?))).unwrap()
                .collect::<Result<_, _>>().unwrap()
        };
        assert_eq!(rows, vec![("a".into(), "1.0".into(), "0.0".into()), ("b".into(), "0.0".into(), "0.1".into()), ("c".into(), "0.1".into(), "1.0".into())]);
        // 回滚：按数值比较，全部回得去
        let r = rollback_memory_meta_on(&mut fx.kernel, &fx.mp, &bid).unwrap();
        assert_eq!((r["rolled_back"].as_u64(), r["skipped_changed"].as_u64()), (Some(3), Some(0)), "{r}");
        for (id, want) in [("a", 1.0), ("b", 0.0), ("c", 0.1)] {
            let v: f64 = fx.mem.query_row("SELECT importance FROM memories WHERE id=?", [id], |r| r.get(0)).unwrap();
            assert!((v - want).abs() < 1e-12, "{id}: {v}");
        }
    }

    #[test]
    fn t3_update_rejects_empty_importance_old_value() {
        let e = meta_batch_check(&[("m1".into(), vec![MetaField { name: "importance", old: None, new: "0.7".into() }])]).unwrap_err();
        assert!(e.contains("importance"), "{e}");
        let e = meta_batch_check(&[("m1".into(), vec![MetaField { name: "importance", old: Some("  ".into()), new: "0.7".into() }])]).unwrap_err();
        assert!(e.contains("importance"), "{e}");
        let mut fx = Fx::new("impold");
        fx.seed("m1", "fact", 0.5, "a", "");
        let e = update_memory_meta_on(&mut fx.kernel, &fx.mp,
            &[("m1".into(), vec![MetaField { name: "importance", old: None, new: "0.7".into() }])], "r").unwrap_err();
        assert!(e.contains("importance"), "{e}");
        assert_eq!(fx.mem_vals("m1").1, "0.5");
        assert_eq!(fx.ledger(""), 0);
    }

    #[test]
    fn t3_mirror_missing_row_is_counted_and_logged() {
        // 低-5：镜像缺行 → 真相源照改，但要有 mirror_skipped 计数与 warn，不能静默
        let mut fx = Fx::new("nomirror");
        fx.seed("m1", "fact", 0.5, "a", "");
        fx.seed("m2", "fact", 0.5, "a", "");
        fx.kernel.execute("DELETE FROM memories WHERE id='m2'", []).unwrap();
        let r = update_memory_meta_on(&mut fx.kernel, &fx.mp, &batch(&["m1", "m2"], vec![f("type", "fact", "lesson")]), "r").unwrap();
        assert_eq!((r["updated"].as_u64(), r["mirror_skipped"].as_u64()), (Some(2), Some(1)), "{r}");
        let bid = r["batch_id"].as_str().unwrap().to_string();
        assert_eq!(fx.kcount("SELECT COUNT(*) FROM outbox"), 1, "缺行的镜像不发事件");
        assert_eq!(fx.mem_vals("m2").0, "lesson");
        let log = fx.log_text();
        assert!(log.contains("m2") && log.contains("mirror") && log.contains("warn"), "缺 warn: {log}");
        let r = rollback_memory_meta_on(&mut fx.kernel, &fx.mp, &bid).unwrap();
        assert_eq!((r["rolled_back"].as_u64(), r["mirror_skipped"].as_u64()), (Some(2), Some(1)), "{r}");
        assert_eq!(fx.mem_vals("m2").0, "fact");
    }

    #[test]
    fn t3_text_new_values_are_trimmed() {
        let mut fx = Fx::new("trim");
        fx.seed("m1", "fact", 0.5, "a", "");
        let b = batch(&["m1"], vec![MetaField { name: "type", old: Some("fact".into()), new: " lesson ".into() },
            MetaField { name: "labels", old: Some("a".into()), new: "\t标签\n".into() },
            MetaField { name: "source_grounding", old: None, new: " 证据 ".into() }]);
        update_memory_meta_on(&mut fx.kernel, &fx.mp, &b, "r").unwrap();
        assert_eq!(fx.mem_vals("m1"), ("lesson".into(), "0.5".into(), "标签".into(), "证据".into()));
        assert_eq!(fx.kernel_vals("m1"), ("lesson".into(), "0.5".into(), "标签".into(), 4));
        let news: Vec<String> = {
            let mut st = fx.mem.prepare("SELECT new_value FROM memory_meta_ledger ORDER BY field").unwrap();
            st.query_map([], |r| r.get(0)).unwrap().collect::<Result<_, _>>().unwrap()
        };
        assert_eq!(news, vec!["标签", "证据", "lesson"]);
    }

    #[test]
    fn t3_rollback_continues_when_a_memory_row_is_gone() {
        // 低-7：批里一条记忆已被删除，其余行照常回滚，不整批报错
        let mut fx = Fx::new("gone");
        fx.seed("m1", "fact", 0.5, "a", "");
        fx.seed("m2", "fact", 0.5, "a", "");
        let r = update_memory_meta_on(&mut fx.kernel, &fx.mp, &batch(&["m1", "m2"], vec![f("type", "fact", "lesson")]), "r").unwrap();
        let bid = r["batch_id"].as_str().unwrap().to_string();
        fx.mem.execute("DELETE FROM memories WHERE id='m2'", []).unwrap();
        let r = rollback_memory_meta_on(&mut fx.kernel, &fx.mp, &bid).unwrap();
        assert_eq!((r["rolled_back"].as_u64(), r["missing"].as_u64(), r["skipped_changed"].as_u64()), (Some(1), Some(1), Some(0)), "{r}");
        assert_eq!(fx.mem_vals("m1").0, "fact");
        assert_eq!(fx.kernel_vals("m1").0, "fact");
        // 已删记忆的账本行也记了回滚时间（已处理，不反复出现）；镜像残留行不动
        let open: i64 = fx.mem.query_row("SELECT COUNT(*) FROM memory_meta_ledger WHERE batch_id=? AND rolled_back_at=''", [&bid], |r| r.get(0)).unwrap();
        assert_eq!(open, 0);
        assert_eq!(fx.kernel_vals("m2").0, "lesson");
        // 再回滚一次 → 报「已全部回滚」
        assert!(rollback_memory_meta_on(&mut fx.kernel, &fx.mp, &bid).is_err());
    }

    #[test]
    fn t3_rollback_rejects_non_whitelisted_ledger_field_before_reading_it() {
        // 低-9：账本行字段不在白名单 → 先于任何读取报错（不是 no such column 之类的半截错误）
        let mut fx = Fx::new("tamper");
        fx.seed("a0", "fact", 0.5, "a", "");
        fx.seed("m1", "fact", 0.5, "a", "");
        let r = update_memory_meta_on(&mut fx.kernel, &fx.mp, &batch(&["a0", "m1"], vec![f("type", "fact", "lesson")]), "r").unwrap();
        let bid = r["batch_id"].as_str().unwrap().to_string();
        fx.mem.execute("INSERT INTO memory_meta_ledger(id,mem_id,field,old_value,new_value,reason,batch_id,ts)
            VALUES(?1,'a0','no_such_col','x','y','t',?1,'')", [&bid]).unwrap();
        let e = rollback_memory_meta_on(&mut fx.kernel, &fx.mp, &bid).unwrap_err();
        assert!(e.contains("不在白名单") && e.contains("no_such_col"), "{e}");
        // 整批回滚：m1 也没被改
        assert_eq!(fx.mem_vals("m1").0, "lesson");
        assert!(fx.clean());
    }

    /// 别的写面入账的 claim_status 行可按批回滚（old_value 复原）；它仍不在可修改白名单里；
    /// last_confirmed 之类没入账的列照旧拒。
    #[test]
    fn t3_rollback_accepts_claim_status_but_update_does_not() {
        let mut fx = Fx::new("t9rb");
        fx.seed("m1", "fact", 0.5, "a", "");
        fx.mem.execute_batch("UPDATE memories SET claim_status='unverified' WHERE id='m1';
            CREATE TABLE IF NOT EXISTS memory_meta_ledger(
              id TEXT PRIMARY KEY, mem_id TEXT, field TEXT, old_value TEXT, new_value TEXT,
              reason TEXT, batch_id TEXT, ts TEXT, rolled_back_at TEXT DEFAULT '');
            INSERT INTO memory_meta_ledger VALUES
              ('mm_t900000000:m1:claim_status','m1','claim_status','unverified','asserted','t','mm_t900000000','','');
            UPDATE memories SET claim_status='asserted' WHERE id='m1';").unwrap();
        let r = rollback_memory_meta_on(&mut fx.kernel, &fx.mp, "mm_t900000000").unwrap();
        assert_eq!(r["rolled_back"], serde_json::json!(1), "{r}");
        let cs: String = fx.mem.query_row("SELECT claim_status FROM memories WHERE id='m1'", [], |x| x.get(0)).unwrap();
        assert_eq!(cs, "unverified");
        // 可修改白名单不含 claim_status：meta_update 入参仍拒
        let e = meta_batch_check(&batch(&["m1"], vec![MetaField {
            name: "claim_status", old: Some("unverified".into()), new: "asserted".into() }])).unwrap_err();
        assert!(e.contains("不允许修改的字段"), "{e}");
        // 没入白名单的列照旧整批拒
        fx.mem.execute_batch("UPDATE memories SET claim_status='asserted' WHERE id='m1';
            INSERT INTO memory_meta_ledger VALUES
              ('mm_t900000001:m1:last_confirmed','m1','last_confirmed','','t','t','mm_t900000001','','');").unwrap();
        let e = rollback_memory_meta_on(&mut fx.kernel, &fx.mp, "mm_t900000001").unwrap_err();
        assert!(e.contains("不在白名单") && e.contains("last_confirmed"), "{e}");
        assert!(fx.clean());
    }

    #[test]
    fn t3_busy_timeout_setting_of_caller_connection_is_restored() {
        // 低-8：进事务前读出旧值，结束（成功或失败）后恢复
        let mut fx = Fx::new("bt");
        fx.kernel.execute_batch("PRAGMA busy_timeout=1234;").unwrap();
        fx.seed("m1", "fact", 0.5, "a", "");
        update_memory_meta_on(&mut fx.kernel, &fx.mp, &batch(&["m1"], vec![f("type", "fact", "lesson")]), "r").unwrap();
        assert_eq!(fx.busy_timeout(), 1234);
        let bid: String = fx.mem.query_row("SELECT batch_id FROM memory_meta_ledger", [], |r| r.get(0)).unwrap();
        rollback_memory_meta_on(&mut fx.kernel, &fx.mp, &bid).unwrap();
        assert_eq!(fx.busy_timeout(), 1234);
        // 失败路径同样恢复，连接干净
        let e = update_memory_meta_on(&mut fx.kernel, &fx.mp, &batch(&["ghost"], vec![f("type", "fact", "lesson")]), "r").unwrap_err();
        assert!(!e.is_empty());
        assert_eq!(fx.busy_timeout(), 1234);
        assert!(fx.clean());
        let e = rollback_memory_meta_on(&mut fx.kernel, &fx.mp, "mm_nope").unwrap_err();
        assert!(!e.is_empty());
        assert_eq!(fx.busy_timeout(), 1234);
        assert!(fx.clean());
        // 调用方没动过设置（驱动默认值）→ 结束后仍是原值
        let mut fx2 = Fx::new("bt0");
        let before = fx2.busy_timeout();
        assert!(before > 0 && before != 8000, "默认值应非 0 且不等于函数内的等待值: {before}");
        fx2.seed("m1", "fact", 0.5, "a", "");
        update_memory_meta_on(&mut fx2.kernel, &fx2.mp, &batch(&["m1"], vec![f("type", "fact", "lesson")]), "r").unwrap();
        assert_eq!(fx2.busy_timeout(), before);
    }

    #[test]
    fn t3_pure_commit_fail_msg_distinguishes_clean_from_dirty() {
        // 已被 SQLite 自动回滚：如实报干净，不要求丢弃
        let m = meta_commit_fail_msg("FOREIGN KEY constraint failed", false, Ok(()));
        assert!(m.contains("提交失败") && m.contains("未提交") && m.contains("连接干净"), "{m}");
        assert!(!m.contains("丢弃"), "{m}");
        // 事务还开着、补的 ROLLBACK 成功
        let m = meta_commit_fail_msg("database is locked", true, Ok(()));
        assert!(m.contains("提交失败") && m.contains("已补 ROLLBACK") && m.contains("丢弃"), "{m}");
        assert!(!m.contains("连接干净"), "{m}");
        // 事务还开着、补的 ROLLBACK 也失败
        let m = meta_commit_fail_msg("database is locked", true, Err("boom".into()));
        assert!(m.contains("ROLLBACK 失败") && m.contains("boom") && m.contains("丢弃"), "{m}");
    }

    #[test]
    fn t3_commit_failure_with_open_transaction_rolls_back_and_demands_discard() {
        // 实测：延迟外键让 COMMIT 失败后，SQLite 只回滚了这条语句，事务仍然开着
        // （is_autocommit==false）——这正是需要补 ROLLBACK 的那一支。
        let mut fx = Fx::new("commitfail");
        fx.kernel.execute_batch("PRAGMA foreign_keys=ON;
            CREATE TABLE t3_p(id INTEGER PRIMARY KEY);
            CREATE TABLE t3_c(pid INTEGER REFERENCES t3_p(id) DEFERRABLE INITIALLY DEFERRED);").unwrap();
        fx.seed("m1", "fact", 0.5, "a", "");
        let r = meta_tx_body(&mut fx.kernel, 4, |tx| {
            tx.execute("INSERT INTO t3_c(pid) VALUES(99)", []).map_err(|e| e.to_string())?;
            tx.execute("UPDATE memories SET type='x' WHERE id='m1'", []).map_err(|e| e.to_string())?;
            Ok(())
        });
        let e = r.unwrap_err();
        assert!(e.contains("提交失败") && e.contains("已补 ROLLBACK") && e.contains("丢弃"), "{e}");
        assert!(fx.kernel.is_autocommit(), "补的 ROLLBACK 没生效，连接仍停在事务里");
        let n: i64 = fx.kernel.query_row("SELECT COUNT(*) FROM t3_c", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
        assert_eq!(fx.kernel_vals("m1").0, "fact");
    }

    #[test]
    fn t3_commit_failure_blocked_by_reader_reports_actual_connection_state() {
        // 回滚日志模式下，读者占着共享锁时 COMMIT 拿不到排他锁。无论 SQLite 这时是自动回滚还是
        // 留着事务，错误信息都必须与连接的真实状态一致。
        let mut fx = Fx::new("commitbusy");
        fx.kernel.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA busy_timeout=150;").unwrap();
        fx.seed("m1", "fact", 0.5, "a", "");
        let reader = Connection::open(fx.dir.join("kernel.db")).unwrap();
        reader.execute_batch("BEGIN;").unwrap();
        let _: i64 = reader.query_row("SELECT COUNT(*) FROM memories", [], |r| r.get(0)).unwrap();
        let r = meta_tx_body(&mut fx.kernel, 4, |tx| {
            tx.execute("UPDATE memories SET type='x' WHERE id='m1'", []).map_err(|e| e.to_string())?;
            Ok(())
        });
        let _ = reader.execute_batch("ROLLBACK");
        drop(reader);
        let e = r.unwrap_err();
        assert!(e.contains("提交失败") && (e.contains("locked") || e.contains("busy")), "前提不成立（COMMIT 没因锁失败）: {e}");
        if e.contains("连接干净") {
            assert!(!e.contains("丢弃"), "{e}");
        } else {
            assert!(e.contains("丢弃") && e.contains("ROLLBACK"), "{e}");
        }
        assert!(fx.kernel.is_autocommit(), "连接停在事务里: {e}");
        assert_eq!(fx.kernel_vals("m1").0, "fact", "未提交的写入不应可见");
    }

    #[test]
    fn t3_attach_failure_leaves_caller_connection_untouched() {
        // 中-3 的能测部分：入口失败（挂载名已被占用）→ 明确 Err、不吞；busy_timeout 恢复；
        // 事务没开过、连接干净。DETACH 自身失败这一支没有可控的注入手段，未直接覆盖。
        let mut fx = Fx::new("attachfail");
        fx.seed("m1", "fact", 0.5, "a", "");
        fx.kernel.execute_batch("PRAGMA busy_timeout=4321;").unwrap();
        fx.kernel.execute("ATTACH DATABASE ? AS detail", rusqlite::params![fx.mp]).unwrap();
        let e = with_detail_tx(&mut fx.kernel, &fx.mp, |_| Ok(())).unwrap_err();
        assert!(e.contains("挂载真相源失败"), "{e}");
        assert!(fx.kernel.is_autocommit());
        assert_eq!(fx.busy_timeout(), 4321);
        let n: i64 = fx.kernel.query_row("SELECT COUNT(*) FROM pragma_database_list", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 2, "别人挂的 detail 不替别人拆");
        fx.kernel.execute_batch("DETACH DATABASE detail").unwrap();
        // 之后正常调用一切照旧
        update_memory_meta_on(&mut fx.kernel, &fx.mp, &batch(&["m1"], vec![f("type", "fact", "lesson")]), "r").unwrap();
        assert_eq!(fx.busy_timeout(), 4321);
        assert!(fx.clean());
    }

    #[test]
    fn t3_waits_for_writer_holding_the_truth_source_lock() {
        // 低-10：证明争用确实发生——另一连接对真相源持 BEGIN IMMEDIATE 400ms，本函数等它释放后成功
        let mut fx = Fx::new("waitlock");
        fx.seed("m1", "fact", 0.5, "a", "");
        let h = hold_truth_lock(&fx.mp, 400);
        let t0 = std::time::Instant::now();
        let r = update_memory_meta_on(&mut fx.kernel, &fx.mp, &batch(&["m1"], vec![f("type", "fact", "lesson")]), "r").unwrap();
        let waited = t0.elapsed();
        h.join().unwrap();
        assert!(waited >= std::time::Duration::from_millis(300), "没有等待: {waited:?}");
        assert_eq!(r["updated"], serde_json::json!(1));
        assert_eq!(fx.kernel_vals("m1").0, "lesson");
        assert!(fx.clean());
    }

    #[test]
    fn t3_gives_up_with_clear_error_when_lock_is_never_released() {
        // 低-10：让步重试耗尽 → 明确错误；两库零修改；连接干净；busy_timeout 恢复
        let mut fx = Fx::new("neverlock");
        fx.seed("m1", "fact", 0.5, "a", "");
        fx.kernel.execute_batch("PRAGMA busy_timeout=777;").unwrap();
        let h = hold_truth_lock(&fx.mp, 1500);
        // 测试专用：把等待缩到 2 次 × 100ms（thread_local，不影响并行跑的其它测试）
        META_TEST_WAIT.with(|c| c.set((2, 100)));
        let e = update_memory_meta_on(&mut fx.kernel, &fx.mp, &batch(&["m1"], vec![f("type", "fact", "lesson")]), "r").unwrap_err();
        META_TEST_WAIT.with(|c| c.set((4, 8000)));
        assert!(e.contains("让步") && (e.contains("locked") || e.contains("busy")) && e.contains("未做任何修改"), "{e}");
        assert!(e.contains("2"), "{e}");
        h.join().unwrap();
        assert_eq!(fx.mem_vals("m1").0, "fact");
        assert_eq!(fx.kernel_vals("m1").0, "fact");
        assert_eq!(fx.ledger(""), 0);
        assert_eq!(fx.kcount("SELECT COUNT(*) FROM outbox"), 0);
        assert!(fx.clean());
        assert_eq!(fx.busy_timeout(), 777);
    }

    #[test]
    fn t3_update_skips_inactive_memories_without_ledger_or_event() {
        // 中-1：对端 apply 对 upsert 一律按 active 重建——给 superseded/archived 的记忆发事件
        // 会让被取代的笔记在对端复活。非 active 的行整条跳过。
        let mut fx = Fx::new("inactive");
        fx.seed("live", "fact", 0.5, "a", "");
        fx.seed("sup", "fact", 0.5, "a", "");
        fx.seed("arc", "fact", 0.5, "a", "");
        for (id, st) in [("sup", "superseded"), ("arc", "archived")] {
            fx.mem.execute("UPDATE memories SET status=?1, is_latest=0 WHERE id=?2", rusqlite::params![st, id]).unwrap();
            fx.kernel.execute("UPDATE memories SET status=?1 WHERE id=?2", rusqlite::params![st, id]).unwrap();
        }
        let r = update_memory_meta_on(&mut fx.kernel, &fx.mp,
            &batch(&["live", "sup", "arc"], vec![f("type", "fact", "lesson")]), "回填").unwrap();
        assert_eq!((r["updated"].as_u64(), r["skipped_inactive"].as_u64(), r["skipped_changed"].as_u64()),
            (Some(1), Some(2), Some(0)), "{r}");
        for id in ["sup", "arc"] {
            assert_eq!(fx.mem_vals(id).0, "fact", "{id}");
            assert_eq!(fx.kernel_vals(id).0, "fact", "{id}");
            assert_eq!(fx.kernel_vals(id).3, 3, "{id}：rev 不动");
            assert_eq!(fx.ledger(&format!("WHERE mem_id='{id}'")), 0, "{id}");
            assert_eq!(fx.kcount(&format!("SELECT COUNT(*) FROM outbox WHERE object_id='{id}'")), 0, "{id}");
            let st: String = fx.mem.query_row("SELECT status FROM memories WHERE id=?", [id], |r| r.get(0)).unwrap();
            assert_eq!(st, if id == "sup" { "superseded" } else { "archived" });
        }
        assert_eq!(fx.mem_vals("live").0, "lesson");
        let dj: serde_json::Value = serde_json::from_str(&fx.audit_rows("update")[0].4).unwrap();
        assert_eq!(dj["skipped_inactive"], serde_json::json!(2));
        assert_eq!(dj["updated"], serde_json::json!(1));
        // 同一批的非 active 计数在返回值里始终存在（全 active 时为 0）
        let r = update_memory_meta_on(&mut fx.kernel, &fx.mp, &batch(&["live"], vec![f("type", "lesson", "fact")]), "r").unwrap();
        assert_eq!((r["skipped_inactive"].as_u64(), r["updated"].as_u64()), (Some(0), Some(1)), "{r}");
    }

    #[test]
    fn t3_rollback_skips_memories_that_became_inactive_after_the_batch() {
        // 复核补漏：更新之后记忆被取代/归档，回滚不得把它改回旧值并发 upsert（对端会按活跃重建）
        let mut fx = Fx::new("rbinactive");
        fx.seed("m1", "fact", 0.5, "a", "");
        fx.seed("m2", "fact", 0.5, "a", "");
        let r = update_memory_meta_on(&mut fx.kernel, &fx.mp,
            &batch(&["m1", "m2"], vec![f("type", "fact", "lesson"), f("labels", "a", "b")]), "回填").unwrap();
        let bid = r["batch_id"].as_str().unwrap().to_string();
        let out0 = fx.kcount("SELECT COUNT(*) FROM outbox");
        // 期间 m2 被取代：字段仍等于当时写入值（lesson/b），正是「看起来可以回滚」的形态
        fx.mem.execute("UPDATE memories SET status='superseded',is_latest=0 WHERE id='m2'", []).unwrap();
        fx.kernel.execute("UPDATE memories SET status='superseded' WHERE id='m2'", []).unwrap();
        let r = rollback_memory_meta_on(&mut fx.kernel, &fx.mp, &bid).unwrap();
        assert_eq!((r["rolled_back"].as_u64(), r["skipped_inactive"].as_u64(), r["skipped_changed"].as_u64()),
            (Some(2), Some(1), Some(0)), "{r}");
        // m2 两库都没被改回、rev 不动、没有新事件、账本行仍未回滚
        assert_eq!(fx.mem_vals("m2"), ("lesson".into(), "0.5".into(), "b".into(), "".into()));
        assert_eq!(fx.kernel_vals("m2"), ("lesson".into(), "0.5".into(), "b".into(), 4));
        let st: String = fx.kernel.query_row("SELECT status FROM memories WHERE id='m2'", [], |r| r.get(0)).unwrap();
        assert_eq!(st, "superseded");
        assert_eq!(fx.kcount("SELECT COUNT(*) FROM outbox WHERE object_id='m2'"), 1);
        assert_eq!(fx.kcount("SELECT COUNT(*) FROM outbox"), out0 + 1, "只有 m1 发了回滚事件");
        assert_eq!(fx.ledger("WHERE mem_id='m2' AND rolled_back_at=''"), 2);
        // 同批仍 active 的 m1 照常回滚
        assert_eq!(fx.mem_vals("m1"), ("fact".into(), "0.5".into(), "a".into(), "".into()));
        assert_eq!(fx.kernel_vals("m1"), ("fact".into(), "0.5".into(), "a".into(), 5));
        let dj: serde_json::Value = serde_json::from_str(&fx.audit_rows("rollback")[0].4).unwrap();
        assert_eq!((dj["rolled_back"].as_u64(), dj["skipped_inactive"].as_u64()), (Some(2), Some(1)));
    }

    #[test]
    fn t3_concurrent_writers_no_panic_and_dbs_stay_consistent() {
        let mut fx = Fx::new("conc");
        let n = 24usize;
        let ids: Vec<String> = (0..n).map(|i| format!("m{i:02}")).collect();
        for id in &ids { fx.seed(id, "fact", 0.5, "a", ""); }
        let mem_path = fx.mp.clone();
        // 模拟夜链：4 个写者各自开连接，持续改同一批行的 labels/importance（各写各的值）
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut handles = vec![];
        for w in 0..4u32 {
            let (p, ids, stop) = (mem_path.clone(), ids.clone(), stop.clone());
            handles.push(std::thread::spawn(move || {
                let c = Connection::open(&p).unwrap();
                c.execute_batch("PRAGMA busy_timeout=8000;").unwrap();
                let mut ok = 0u32;
                let mut busy = 0u32;
                let mut errs: Vec<String> = vec![];
                let mut round = 0u32;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let id = &ids[((w as usize) * 7 + round as usize) % ids.len()];
                    let sql = if round % 2 == 0 {
                        format!("UPDATE memories SET labels='w{w}r{round}' WHERE id=?1")
                    } else {
                        format!("UPDATE memories SET importance={} WHERE id=?1", 0.1 + (round % 80) as f64 / 100.0)
                    };
                    match c.execute(&sql, [id]) {
                        Ok(_) => ok += 1,
                        Err(e) if e.to_string().contains("busy") || e.to_string().contains("locked") => {
                        busy += 1;
                        if errs.len() < 5 { errs.push(format!("{e}")); }
                    },
                        Err(e) => panic!("夜链写者意外失败: {e}"),
                    }
                    round += 1;
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                (ok, busy, errs)
            }));
        }
        // 主线程：与写者并发跑 ROUNDS 批，批间隔 10ms（每批都只改 type——写者不碰 type，
        // 批内旧值取批前读到的现值），总窗口 ≥ 200ms，让写者真的在本函数跑的时候写
        const ROUNDS: u32 = 20;
        let mut total_updated = 0u64;
        let mut last_batch = String::new();
        for k in 0..ROUNDS {
            let mut b = vec![];
            for id in &ids {
                let cur: String = fx.mem.query_row("SELECT type FROM memories WHERE id=?", [id], |r| r.get(0)).unwrap();
                b.push((id.clone(), vec![f("type", &cur, if k % 2 == 0 { "lesson" } else { "procedure" })]));
            }
            let r = update_memory_meta_on(&mut fx.kernel, &fx.mp, &b, "并发测试").unwrap();
            assert_eq!(r["skipped_changed"], serde_json::json!(0), "{r}");
            assert_eq!(r["updated"], serde_json::json!(n));
            total_updated += r["updated"].as_u64().unwrap();
            last_batch = r["batch_id"].as_str().unwrap().to_string();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let mut wrote = 0u32;
        for h in handles {
            let (ok, busy, errs) = h.join().unwrap();
            wrote += ok;
            assert_eq!(busy, 0, "写者不应撞 busy（双方都设了 busy_timeout）: {errs:?}");
        }
        assert!(wrote > 0, "写者应真的写过");
        assert_eq!(total_updated as usize, n * ROUNDS as usize);
        // 终态：两库 type 一致、rev 恰好加了 6、账本与 outbox 行数对得上
        for id in &ids {
            let (mt, _, _, _) = fx.mem_vals(id);
            let (kt, _, _, rev) = fx.kernel_vals(id);
            assert_eq!(mt, "procedure", "{id}");
            assert_eq!(kt, "procedure", "{id}");
            assert_eq!(rev, 3 + ROUNDS as i64, "{id}");
        }
        assert_eq!(fx.ledger(&format!("WHERE mem_id IN ({})",
            ids.iter().map(|i| format!("'{i}'")).collect::<Vec<_>>().join(","))), (n * ROUNDS as usize) as i64);
        assert_eq!(fx.kcount("SELECT COUNT(*) FROM outbox WHERE op='upsert'"), (n * ROUNDS as usize) as i64);
        // 最后一批条件回滚，同样与夜链并发不 panic
        // 期间夜链改过 labels/importance，但 type 没人碰 → 最后一批 type 全部可回滚
        let r = rollback_memory_meta_on(&mut fx.kernel, &fx.mp, &last_batch).unwrap();
        assert_eq!(r["rolled_back"], serde_json::json!(n), "{r}");
        assert_eq!(r["skipped_changed"], serde_json::json!(0), "{r}");
        for id in &ids {
            assert_eq!(fx.mem_vals(id).0, "lesson", "{id}");
            assert_eq!(fx.kernel_vals(id).0, "lesson", "{id}");
            assert_eq!(fx.kernel_vals(id).3, 3 + ROUNDS as i64 + 1, "{id}");
        }
    }

    // ── 增强项（收窄版，）：存量回填类型 ──
    fn note(fx: &Fx, id: &str, mtype: &str, sref: &str, status: &str) {
        fx.mem.execute("INSERT INTO memories(id,title,content,type,importance,labels,created_at,status,space_id,source_ref,source_grounding)
            VALUES(?1,?1,'正文',?2,0.5,'来源提炼','2026-01-01',?3,'default',?4,'')",
            rusqlite::params![id, mtype, status, sref]).unwrap();
    }

    #[test]
    fn exp_t7_parse_backfill_body_defaults_clamps_and_rejects() {
        let (apply, limit, after, reason) = parse_backfill_body(&serde_json::json!({})).unwrap();
        assert_eq!((apply, limit, after.as_str(), reason.as_str()),
            (false, BACKFILL_DEFAULT_LIMIT, "", "api:backfill_types"), "缺省：干跑、200 条");
        let (apply, limit, _, _) = parse_backfill_body(&serde_json::json!({"apply": true, "limit": 5000})).unwrap();
        assert_eq!((apply, limit), (true, BACKFILL_MAX_LIMIT), "超上限钳到硬上限");
        for bad in [serde_json::json!({"limit": 0}), serde_json::json!({"limit": -3}),
                    serde_json::json!({"limit": "200"}), serde_json::json!({"limit": 1.5}),
                    serde_json::json!({"after": "a".repeat(200)})] {
            assert!(parse_backfill_body(&bad).is_err(), "应拒绝: {bad}");
        }
    }

    /// 只扫活跃的提炼笔记：已带类型、非活跃、非提炼来源的都不进；按 id 升序，游标续扫，上限生效。
    #[test]
    fn exp_t7_backfill_load_scope_cursor_and_limit() {
        let fx = Fx::new("t7load");
        note(&fx, "m03", "note", "lib-distill:c.md", "active");
        note(&fx, "m01", "note", "lib-distill:a.md", "active");
        note(&fx, "m02", "note", "lib-distill:b.md", "superseded");
        note(&fx, "m04", "fact", "lib-distill:d.md", "active");
        note(&fx, "m05", "note", "", "active");               // 代理随手记的，不是提炼来的
        note(&fx, "m06", "note", "human:manual", "active");
        let ids = |after: &str| backfill_load(&fx.mem, after, 100).unwrap()
            .into_iter().map(|r| r.0).collect::<Vec<_>>();
        assert_eq!(ids(""), vec!["m01", "m03"], "只要活跃的提炼笔记，按 id 升序");
        assert_eq!(ids("m01"), vec!["m03"], "游标续扫");
        assert_eq!(backfill_load(&fx.mem, "", 1).unwrap().len(), 1, "上限生效");
        let first = backfill_load(&fx.mem, "", 100).unwrap().remove(0);
        assert_eq!((first.3.as_str(), first.4.as_str()), ("lib-distill:a.md", ""), "(来源, 现出处)带回");
    }

    #[test]
    fn exp_t7_backfill_plan_keeps_only_confident() {
        let rows: Vec<BackfillRow> = ["a", "b", "c", "d"].iter().map(|id|
            (id.to_string(), "标题".into(), "正文".into(), format!("lib-distill:{id}.md"), String::new())).collect();
        let it = |id: &str, raw: &str, c: f32| crate::api_mem::ClassifyItem {
            id: id.into(), raw_type: raw.into(), confidence: c, failed: false, module: String::new() };
        let items = vec![it("a", "fact", 0.95), it("b", "lesson", 0.80), it("c", "note", 0.99),
                         it("zz", "fact", 0.99)];
        let plan = backfill_plan(&rows, &items);
        assert_eq!(plan.iter().map(|p| (p.0.as_str(), p.1, p.2)).collect::<Vec<_>>(), vec![("a", "fact", 0.95)],
            "不到门槛、闭集外、不在本批的都不进计划");
        assert!(backfill_plan(&rows, &[]).is_empty());
    }

    /// 经 T3 落库：类型与出处改了、镜像同步、有账本、能按批回滚；出处已有内容的不被覆盖。
    #[test]
    fn exp_t7_backfill_apply_is_ledgered_reversible_and_keeps_existing_grounding() {
        let mut fx = Fx::new("t7apply");
        for id in ["b1", "b2", "b3"] {
            let grounding = if id == "b3" { "多源印证自动晋升（既有）" } else { "" };
            fx.mem.execute("INSERT INTO memories(id,title,content,type,importance,labels,created_at,status,space_id,source_ref,source_grounding)
                VALUES(?1,?1,'正文','note',0.5,'来源提炼','2026-01-01','active','default',?2,?3)",
                rusqlite::params![id, format!("lib-distill:{id}.md"), grounding]).unwrap();
            fx.kernel.execute("INSERT INTO memories(id,title,content,type,importance,labels,status,origin,space_id,rev)
                VALUES(?1,?1,'正文','note',0.5,'来源提炼','active','agent','default',1)", [id]).unwrap();
        }
        let plan: Vec<BackfillPlanRow> = vec![
            ("b1".into(), "fact", 0.95, "lib-distill:b1.md".into(), "".into()),
            ("b2".into(), "lesson", 0.92, "lib-distill:b2.md".into(), "".into()),
            ("b3".into(), "fact", 0.97, "lib-distill:b3.md".into(), "多源印证自动晋升（既有）".into()),
        ];
        let meta = backfill_apply(&mut fx.kernel, &fx.mp, &plan, "exp 测试：存量回填").unwrap();
        assert_eq!((meta["updated"].as_u64(), meta["skipped_changed"].as_u64()), (Some(3), Some(0)), "{meta}");
        let ids = meta["batch_ids"].as_array().unwrap();
        assert_eq!(ids.len(), 1, "3 条在一个账本批里");
        let batch_id = ids[0].as_str().unwrap().to_string();
        assert_eq!(fx.mem_vals("b1"), ("fact".into(), "0.5".into(), "来源提炼".into(),
            backfill_grounding("lib-distill:b1.md", 0.95)), "类型与出处都写了");
        assert_eq!(fx.mem_vals("b2").0, "lesson");
        assert_eq!(fx.mem_vals("b3"), ("fact".into(), "0.5".into(), "来源提炼".into(), "多源印证自动晋升（既有）".into()),
            "出处已有印证记录：只改类型，不覆盖出处");
        for (id, t) in [("b1", "fact"), ("b2", "lesson"), ("b3", "fact")] {
            let kt: String = fx.kernel.query_row("SELECT type FROM memories WHERE id=?", [id], |r| r.get(0)).unwrap();
            assert_eq!(kt, t, "镜像类型同步：{id}");
            assert!(fx.refresh_readable(id), "对账与溯源缺口检测的读法仍取得到整行：{id}");
        }
        let ledger: i64 = fx.mem.query_row("SELECT COUNT(*) FROM memory_meta_ledger WHERE batch_id=?",
            [&batch_id], |r| r.get(0)).unwrap();
        assert_eq!(ledger, 5, "账本行：3 条类型 + 2 条出处");
        let events: i64 = fx.kernel.query_row("SELECT COUNT(*) FROM outbox WHERE op='upsert'", [], |r| r.get(0)).unwrap();
        assert_eq!(events, 3, "每条发一个 upsert 同步事件");
        let back = rollback_memory_meta_on(&mut fx.kernel, &fx.mp, &batch_id).unwrap();
        assert_eq!(back["rolled_back"].as_u64(), Some(5), "按账本行计：3 条类型 + 2 条出处: {back}");
        assert_eq!(fx.mem_vals("b1"), ("note".into(), "0.5".into(), "来源提炼".into(), String::new()),
            "回滚后类型与出处都还原，空值是空串不是 NULL");
        assert!(backfill_apply(&mut fx.kernel, &fx.mp, &[], "x").is_err(), "空计划拒绝");
    }

    /// 分批落库中途失败：错误里带回已提交的批号，已提交的那批可按批号回滚，没提交的原样未动。
    #[test]
    fn exp_t7_backfill_apply_failure_reports_committed_batches() {
        let mut fx = Fx::new("t7fail");
        let mut plan = Vec::new();
        for i in 0..(META_BATCH_MAX + 10) {
            let id = format!("f{i:03}");
            fx.mem.execute("INSERT INTO memories(id,title,content,type,importance,labels,created_at,status,space_id,source_ref,source_grounding)
                VALUES(?1,?1,'正文','note',0.5,'来源提炼','2026-01-01','active','default',?2,'')",
                rusqlite::params![id, format!("lib-distill:{id}.md")]).unwrap();
            fx.kernel.execute("INSERT INTO memories(id,title,content,type,importance,labels,status,origin,space_id,rev)
                VALUES(?1,?1,'正文','note',0.5,'来源提炼','active','agent','default',1)", [&id]).unwrap();
            plan.push((id, "fact", 0.93, format!("lib-distill:{i:03}.md"), String::new()));
        }
        BACKFILL_FAIL_AT_TEST.with(|c| c.set(Some(1)));
        let err = backfill_apply(&mut fx.kernel, &fx.mp, &plan, "exp 测试：中途失败").unwrap_err();
        BACKFILL_FAIL_AT_TEST.with(|c| c.set(None));
        assert!(err.contains("此前已提交 1 个批") && err.contains("mm_"), "{err}");
        let batch_id = err.split("mm_").nth(1).unwrap().split(['"', ')']).next().unwrap();
        let batch_id = format!("mm_{batch_id}");
        let typed: i64 = fx.mem.query_row("SELECT COUNT(*) FROM memories WHERE type='fact'", [], |x| x.get(0)).unwrap();
        assert_eq!(typed, META_BATCH_MAX as i64, "第一批已提交、第二批没有");
        let back = rollback_memory_meta_on(&mut fx.kernel, &fx.mp, &batch_id).unwrap();
        assert_eq!(back["rolled_back"].as_u64(), Some(2 * META_BATCH_MAX as u64),
            "带回的批号能回滚（按账本行计：每条改了类型与出处两行）: {back}");
    }

    /// 超过单批上限的计划自动分批。
    #[test]
    fn exp_t7_backfill_apply_splits_batches() {
        let mut fx = Fx::new("t7split");
        let mut plan = Vec::new();
        for i in 0..(META_BATCH_MAX + 7) {
            let id = format!("s{i:03}");
            fx.mem.execute("INSERT INTO memories(id,title,content,type,importance,labels,created_at,status,space_id,source_ref,source_grounding)
                VALUES(?1,?1,'正文','note',0.5,'来源提炼','2026-01-01','active','default',?2,'')",
                rusqlite::params![id, format!("lib-distill:{id}.md")]).unwrap();
            fx.kernel.execute("INSERT INTO memories(id,title,content,type,importance,labels,status,origin,space_id,rev)
                VALUES(?1,?1,'正文','note',0.5,'来源提炼','active','agent','default',1)", [&id]).unwrap();
            plan.push((id.clone(), "fact", 0.93, format!("lib-distill:{id}.md"), String::new()));
        }
        let meta = backfill_apply(&mut fx.kernel, &fx.mp, &plan, "exp 测试：分批").unwrap();
        assert_eq!(meta["batch_ids"].as_array().unwrap().len(), 2, "{meta}");
        assert_eq!(meta["updated"].as_u64(), Some((META_BATCH_MAX + 7) as u64));
    }
}

// ═══ 增强项（收窄版，）：规则法模块归属的测试 ═══
#[cfg(test)]
mod exp_t7_module_tests {
    use super::*;
    use crate::memhealth::{build_module_catalog, module_anchor_tokens, module_catalog_from_json,
        module_catalog_to_json, module_decide, ModuleCatalog};
    use rusqlite::Connection;

    fn cat() -> ModuleCatalog {
        let names: &[(&str, &[&str])] = &[
            ("TaskSubmitService", &["svc-a"]), ("ScoreCalcService", &["svc-a", "svc-b"]),
            ("QuotaStoreService", &["svc-b"]), ("SharedThingWorker", &["svc-b", "svc-c"]),
            ("SharedDateUtil", &["lib-common"]),
        ];
        ModuleCatalog {
            cls_mods: names.iter().map(|(k, v)| (k.to_string(),
                v.iter().map(|m| m.to_string()).collect::<std::collections::BTreeSet<_>>())).collect(),
            is_service: [("svc-a", true), ("svc-b", true), ("svc-c", true), ("lib-common", false)]
                .into_iter().map(|(k, b)| (k.to_string(), b)).collect(),
            classes_total: 5,
            libs: 1,
        }
    }

    #[test]
    fn exp_t7_anchor_token_shape_matches_p0_rule() {
        let text = "调用 ScoreCalcService 与 QuotaStoreService；QRCode HTTP StringBuilder IndexRepo \
                    TASK_NO x_score SomeClassNameX AlphaOmega42 两个驼峰 taskSubmitService windowEndExclusive v2TaskService 3TaskEntry";
        assert_eq!(module_anchor_tokens(text),
            vec!["ScoreCalcService", "QuotaStoreService", "IndexRepo", "AlphaOmega42"],
            "PascalCase 整词才算；缩写、下划线常量、小写开头（哪怕中间有大写）、前面紧邻数字、结尾单大写、停用词都不算");
        assert_eq!(module_anchor_tokens("IndexRepo IndexRepo"), vec!["IndexRepo"], "去重保序");
    }

    #[test]
    fn exp_t7_decide_four_outcomes() {
        let c = cat();
        let d = module_decide("TaskSubmitService 处理任务", &c);
        assert_eq!((d.module.as_deref(), d.reason, d.anchor.as_deref(), d.unique_anchors),
            (Some("svc-a"), "ok", Some("TaskSubmitService"), 1));
        // 只在共享库里的类不算证据
        let d = module_decide("SharedDateUtil 做了格式化", &c);
        assert_eq!((d.module.is_none(), d.reason), (true, "no_unique_anchor"));
        assert_eq!(module_decide("随便写写，没有任何类名", &c).reason, "no_unique_anchor");
        // 两个唯一锚点指向不同模块
        let d = module_decide("TaskSubmitService 调 QuotaStoreService", &c);
        assert_eq!((d.module.is_none(), d.reason), (true, "unique_conflict"));
        // 歧义锚点的候选集含该模块 → 不否决
        let d = module_decide("QuotaStoreService 与 ScoreCalcService", &c);
        assert_eq!((d.module.as_deref(), d.reason), (Some("svc-b"), "ok"));
        // 歧义锚点的候选集不含唯一候选 → 否决
        let d = module_decide("TaskSubmitService 与 SharedThingWorker", &c);
        assert_eq!((d.module.is_none(), d.reason), (true, "ambiguous_veto"));
    }

    /// 搭一棵临时代码树：两个服务模块（一个靠启动注解、一个靠 web.xml）、一个共享库。
    fn tree(tag: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("st_exp_t7_tree_{tag}_{}", &uuid_v4()[..8]));
        let w = |rel: &str, body: &str| {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        };
        w("svc-alpha/src/main/java/com/x/AlphaApplication.java", "@SpringBootApplication class A {}");
        w("svc-alpha/src/main/java/com/x/TaskEntry.java", "class TaskEntry {}");
        w("svc-alpha/src/main/java/com/x/Foo$Bar.java", "class Bar {}");
        w("svc-alpha/src/test/java/com/x/TaskEntryTest.java", "class T {}");
        w("svc-alpha/target/generated/Junk.java", "class Junk {}");
        w("svc-alpha/src/main/webapp/other.txt", "x");
        w("svc-beta/src/main/webapp/WEB-INF/web.xml", "<web-app/>");
        w("svc-beta/src/main/java/com/y/TaskEntry.java", "class TaskEntry {}");
        w("svc-beta/src/main/java/com/y/QuotaStoreService.java", "class QuotaStoreService {}");
        w("lib-common/src/main/java/com/z/HelperOnly.java", "class HelperOnly {}");
        w("docs/NotMain.java", "class NotMain {}");
        root
    }

    #[test]
    fn exp_t7_build_catalog_services_libs_and_unique_names() {
        let root = tree("cat");
        let c = build_module_catalog(&root).unwrap();
        assert_eq!(c.is_service.get("svc-alpha"), Some(&true), "启动注解判为服务模块");
        assert_eq!(c.is_service.get("svc-beta"), Some(&true), "web.xml 判为服务模块");
        assert_eq!(c.is_service.get("lib-common"), Some(&false), "共享库不是服务模块");
        let mods = |n: &str| c.cls_mods.get(n).map(|s| s.iter().cloned().collect::<Vec<_>>());
        assert_eq!(mods("TaskEntry"), Some(vec!["svc-alpha".to_string(), "svc-beta".to_string()]), "同名类落在两个模块");
        assert_eq!(mods("Foo"), Some(vec!["svc-alpha".to_string()]), "内部类按外层类名算");
        assert_eq!(mods("HelperOnly"), Some(vec!["lib-common".to_string()]));
        for absent in ["Junk", "TaskEntryTest", "NotMain", "Bar"] {
            assert!(!c.cls_mods.contains_key(absent), "{absent} 不该进目录");
        }
        assert!(build_module_catalog(&root.join("nope")).is_err(), "目录不存在 → Err");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 仓库根目录自己就是模块时，模块名取根目录名。
    #[test]
    fn exp_t7_build_catalog_single_module_repo() {
        let root = std::env::temp_dir().join(format!("st_exp_t7_single_{}", &uuid_v4()[..8]));
        let f = root.join("src/main/java/App.java");
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(&f, "class App extends SpringBootServletInitializer {}").unwrap();
        let c = build_module_catalog(&root).unwrap();
        let module = root.file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(c.cls_mods.get("App"), Some(&[module.clone()].into_iter().collect()));
        assert_eq!(c.is_service.get(&module), Some(&true), "继承 ServletInitializer 也判为服务模块");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 空目录、识别不出服务模块的目录都报错——不会拿空目录去清旁表；根目录自己就是模块时靠 web.xml 也能判出来。
    #[test]
    fn exp_t7_build_catalog_rejects_empty_or_service_less_trees() {
        let mk = |tag: &str| {
            let d = std::env::temp_dir().join(format!("st_exp_t7_{tag}_{}", &uuid_v4()[..8]));
            std::fs::create_dir_all(&d).unwrap();
            d
        };
        let w = |root: &std::path::Path, rel: &str, body: &str| {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        };
        let empty = mk("empty");
        std::fs::write(empty.join("pom.xml"), "<project/>").unwrap();
        let e = build_module_catalog(&empty).unwrap_err();
        assert!(e.contains("没有找到 src/main/java"), "{e}");
        w(&empty, "lib-only/src/main/java/com/z/Helper.java", "class Helper {}");
        let e = build_module_catalog(&empty).unwrap_err();
        assert!(e.contains("没有识别出服务模块"), "{e}");
        // 根目录自己就是模块：web.xml 在根下的 src/main/webapp（原实现拼错路径，永远判成共享库）
        let single = mk("single");
        w(&single, "src/main/webapp/WEB-INF/web.xml", "<web-app/>");
        w(&single, "src/main/java/App.java", "class App {}");
        let c = build_module_catalog(&single).unwrap();
        let module = single.file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(c.is_service.get(&module), Some(&true), "靠 web.xml 判为服务模块");
        let services = c.is_service.values().filter(|s| **s).count();
        assert_eq!((services, c.classes_total, c.libs), (1, 1, 0));
        // 叫 .java 的目录不是文件，不进目录
        std::fs::create_dir_all(single.join("src/main/java/com/y/Fake.java")).unwrap();
        let c = build_module_catalog(&single).unwrap();
        assert!(!c.cls_mods.contains_key("Fake"), "目录不是类文件: {:?}", c.cls_mods.keys().collect::<Vec<_>>());
        // 遍历条目数触顶：报错，而不是落一份残缺的目录（补审低-4）
        let e = crate::memhealth::build_module_catalog_with(&single, 3).unwrap_err();
        assert!(e.contains("代码树太大"), "{e}");
        let _ = std::fs::remove_dir_all(&empty);
        let _ = std::fs::remove_dir_all(&single);
    }

    #[test]
    fn exp_t7_catalog_json_round_trip() {
        let c = cat();
        let js = module_catalog_to_json(&c);
        let back = module_catalog_from_json(&js).unwrap();
        for text in ["TaskSubmitService 处理任务", "SharedDateUtil 做了格式化", "TaskSubmitService 与 SharedThingWorker"] {
            assert_eq!(module_decide(text, &back), module_decide(text, &c), "落库还原后判定不变：{text}");
        }
        assert!(!module_catalog_to_json(&c).to_string().contains("lib-common"), "共享库不进落库的目录");
        // 规模统计随目录落库：重跑时不会因为只存了服务模块一侧而报小
        assert_eq!((back.classes_total, back.libs), (5, 1));
        assert!(module_catalog_to_json(&c).to_string().contains("\"classes_total\":5"), "{}", module_catalog_to_json(&c));
        assert!(module_catalog_from_json(&serde_json::json!({"x": 1})).is_none());
    }

    #[test]
    fn exp_t7_parse_module_body() {
        assert_eq!(parse_module_body(&serde_json::json!({})).unwrap(), (None, false));
        assert_eq!(parse_module_body(&serde_json::json!({"root": "  /repo ", "apply": true})).unwrap(),
            (Some("/repo".to_string()), true));
        assert_eq!(parse_module_body(&serde_json::json!({"root": "  "})).unwrap(), (None, false), "空白 root 当没给");
        assert!(parse_module_body(&serde_json::json!({"root": 42})).is_err());
        assert!(parse_module_body(&serde_json::json!({"root": "a".repeat(2000)})).is_err());
    }

    /// 归属主体：干跑零写入；apply 整体替换旁表并存目录；之后不带 root 用存着的目录再跑。
    #[test]
    fn exp_t7_module_attribute_run_dry_then_apply_then_reuse() {
        let dir = std::env::temp_dir().join(format!("st_exp_t7_run_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        let mp = dir.join("memory.db");
        let mem = Connection::open(&mp).unwrap();
        mem.execute_batch("CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, status TEXT);").unwrap();
        let seed = |id: &str, content: &str, status: &str| {
            mem.execute("INSERT INTO memories(id,title,content,status) VALUES(?1,?1,?2,?3)",
                rusqlite::params![id, content, status]).unwrap();
        };
        seed("k1", "QuotaStoreService 负责配额", "active");
        seed("k2", "TaskEntry 是入口", "active");       // 同名类在两个模块 → no_unique_anchor
        seed("k3", "HelperOnly 工具类", "active");       // 只在共享库 → no_unique_anchor
        seed("k4", "QuotaStoreService 的另一条", "superseded");   // 非活跃不扫
        drop(mem);
        let root = tree("run");
        let mut kc = Connection::open_in_memory().unwrap();
        let e = module_attribute_run(&mut kc, mp.to_str().unwrap(), None, false).unwrap_err();
        assert!(e.contains("库里没有模块目录"), "{e}");
        assert!(module_attribute_run(&mut kc, mp.to_str().unwrap(), Some("/no/such/dir"), true).is_err());
        let dry = module_attribute_run(&mut kc, mp.to_str().unwrap(), Some(root.to_str().unwrap()), false).unwrap();
        assert_eq!((dry["apply"].as_bool(), dry["scanned"].as_u64(), dry["assigned"].as_u64(),
                    dry["catalog_rebuilt"].as_bool()), (Some(false), Some(3), Some(1), Some(true)), "{dry}");
        assert_eq!(dry["reasons"]["no_unique_anchor"], serde_json::json!(2));
        assert_eq!(dry["top_modules"], serde_json::json!([["svc-beta", 1]]), "各模块条数，降序");
        let rows = |kc: &Connection, sql: &str| kc.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
        let exists = |kc: &Connection, t: &str| kc.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?", [t], |r| r.get::<_, i64>(0)).unwrap() > 0;
        assert!(!exists(&kc, "memory_modules") && !exists(&kc, "module_catalog"),
            "干跑连表都不建（建表要拿写锁；第二批沙箱第一轮实测内核启动后会锁冲突）");
        let run = module_attribute_run(&mut kc, mp.to_str().unwrap(), Some(root.to_str().unwrap()), true).unwrap();
        assert_eq!((run["apply"].as_bool(), run["assigned"].as_u64(), run["table_rows"].as_u64()),
            (Some(true), Some(1), Some(1)), "{run}");
        let (mid, module, anchor): (String, String, String) = kc.query_row(
            "SELECT mem_id, module, anchor FROM memory_modules", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!((mid.as_str(), module.as_str(), anchor.as_str()), ("k1", "svc-beta", "QuotaStoreService"));
        assert_eq!(rows(&kc, "SELECT COUNT(*) FROM module_catalog"), 1, "目录落库");
        // 不带 root：用存着的目录；整体替换——k1 不再活跃后旁表里没有它
        mem_execute(&mp, "UPDATE memories SET status='archived' WHERE id='k1'");
        let again = module_attribute_run(&mut kc, mp.to_str().unwrap(), None, true).unwrap();
        assert_eq!((again["catalog_rebuilt"].as_bool(), again["scanned"].as_u64(), again["assigned"].as_u64()),
            (Some(false), Some(2), Some(0)), "{again}");
        assert_eq!(rows(&kc, "SELECT COUNT(*) FROM memory_modules"), 0, "整体替换，不残留旧归属");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 写锁被别的连接占着：让步重试直到拿到；一直占着则报清楚的错，且不留半截数据。
    #[test]
    fn exp_t7_module_write_retries_on_busy_then_fails_cleanly() {
        let dir = std::env::temp_dir().join(format!("st_exp_t7_busy_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        crate::log::log_path_override_set(Some(dir.join("kernel.log").to_str().unwrap().to_string()));
        let db = dir.join("kernel.db");
        Connection::open(&db).unwrap().execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        MODULE_WRITE_WAIT_TEST.with(|c| c.set(Some((10, 40))));
        let mut kc = Connection::open(&db).unwrap();
        kc.execute_batch("PRAGMA busy_timeout=40;").unwrap();
        let write = |tx: &Connection| {
            tx.execute("DELETE FROM memory_modules", [])?;
            for (id, module, anchor) in [("m1", "svc-a", "TaskEntry"), ("m2", "svc-a", "QuotaStoreService")] {
                tx.execute("INSERT INTO memory_modules(mem_id,module,anchor,updated_at) VALUES(?,?,?,'t')",
                    rusqlite::params![id, module, anchor])?;
            }
            Ok(())
        };
        // 另一个连接占着写锁 300 毫秒：先等它确实占上了，再让被测方去写
        let h2 = Connection::open(&db).unwrap();
        let holder = std::thread::spawn(move || {
            let tx = h2.unchecked_transaction().unwrap();
            tx.execute_batch(MODULE_TABLES_DDL).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(300));
            tx.commit().unwrap();
        });
        let probe = Connection::open(&db).unwrap();
        probe.execute_batch("PRAGMA busy_timeout=20;").unwrap();
        for _ in 0..100 {
            if probe.execute_batch("BEGIN IMMEDIATE; ROLLBACK;").is_err() { break; }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let r = module_write_with_retry(&mut kc, write);
        holder.join().unwrap();
        assert!(r.is_ok(), "占锁的连接 300 毫秒后放开，让步重试应当成功: {r:?}");
        let n: i64 = kc.query_row("SELECT COUNT(*) FROM memory_modules", [], |x| x.get(0)).unwrap();
        assert_eq!(n, 2, "重试成功后数据完整落库");
        crate::log::log_flush_wait(2000);
        let log = std::fs::read_to_string(dir.join("kernel.log")).unwrap_or_default();
        assert!(log.contains("模块归属写内核库让步重试"), "应当走过让步重试这条路径: {log}");
        // 一直占着：报错说明是让步耗尽；放开之后库里还是上一步的两行（失败的那次整体回滚）
        MODULE_WRITE_WAIT_TEST.with(|c| c.set(Some((3, 30))));
        let holder2 = Connection::open(&db).unwrap();
        holder2.execute_batch("BEGIN IMMEDIATE;").unwrap();
        let r = module_write_with_retry(&mut kc, write);
        holder2.execute_batch("ROLLBACK;").unwrap();
        let e = r.unwrap_err();
        assert!(e.contains("长事务占用") && e.contains("让步 3 次"), "{e}");
        let n: i64 = kc.query_row("SELECT COUNT(*) FROM memory_modules", [], |x| x.get(0)).unwrap();
        assert_eq!(n, 2, "让步耗尽的那次不留半截数据");
        // 非锁类错误不重试，原样报出
        let r = module_write_with_retry(&mut kc, |_tx| Err(rusqlite::Error::InvalidQuery));
        assert!(r.unwrap_err().contains("写内核库失败"), "非锁类错误不走让步口径");
        MODULE_WRITE_WAIT_TEST.with(|c| c.set(None));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 两条新路由不得对身份密钥开放（名单按精确路径列；处理函数另有一道 403）。
    #[test]
    fn exp_t7_routes_not_in_identity_whitelist() {
        use axum::http::Method;
        for path in ["/api/v2/memories/backfill_types", "/api/v2/modules/attribute"] {
            assert!(!crate::auth::identity_api_allowed(&Method::POST, path), "{path} 不得对身份密钥开放");
        }
    }

    fn mem_execute(mp: &std::path::Path, sql: &str) {
        Connection::open(mp).unwrap().execute_batch(sql).unwrap();
    }
}

// ════════════════════ 增强项：存量同来源合并（票包 ）═════════════════════
// 已有的同来源重复笔记合并：每簇留一条（正文最长，并列取创建最早），其余按 写法可恢复地标记
// 被取代（真相源 status/is_latest/supersedes/relation + 镜像 status），账本记全量旧值，条件回滚。
// 不递增 rev、不发 outbox，与既有 keep_newer 写法保持一致。路由（lib.rs）由维护者接线。

/// 存量合并会动的四个字段（列名只从这里取，不进调用方给的文本）。
pub(crate) const STOCK_FIELDS: [&str; 4] = ["status", "is_latest", "supersedes", "relation"];
/// merge_dups 接口阈值与条数的钳制范围。下限 0.94：更低阈值易产生误报；
/// 上限 50 簇：一次跨两库的写事务不能拖太长。
pub(crate) const STOCK_THRESHOLD_RANGE: (f64, f64) = (0.94, 1.0);
pub(crate) const STOCK_LIMIT_MAX: usize = 50;
pub(crate) const STOCK_LIMIT_DEFAULT: usize = 50;
/// 接口缺省阈值（与入库判重 DISTILL_DUP_DROP 同值；P0 定标后一并改成定标值）。
pub(crate) const STOCK_DEFAULT_THRESHOLD: f64 = 0.97;

/// 分簇结果：簇清单 + 供调用方核对覆盖面的两个计数。
#[derive(Debug, Default)]
pub(crate) struct StockClusters {
    pub clusters: Vec<Vec<String>>,
    /// 真相源里符合条件（活跃笔记、lib-distill 来源、在授权空间内）的笔记总数
    pub notes_total: usize,
    /// 其中在镜像里取到向量的条数
    pub with_vector: usize,
}

struct StockNote {
    id: String,
    title: String,
    vec: Vec<f32>,
}

/// 单位向量对是否 ≥ 阈值：按欧氏距离平方判（归一化后 |a-b|² = 2-2cos），每 64 维查一次
/// 上界 2-2·threshold——不相似的对在前几十维就退出，省掉整条点积。
fn stock_pair_dup(a: &[f32], b: &[f32], threshold: f64) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let max_d2 = (2.0 - 2.0 * threshold) as f32;
    let mut d2 = 0f32;
    for (i, (x, y)) in a.iter().zip(b).enumerate() {
        let d = x - y;
        d2 += d * d;
        if i % 64 == 63 && d2 > max_d2 {
            return false;
        }
    }
    d2 <= max_d2
}

/// 存量同来源重复分簇（只读）：真相源 status='active' 且 type='note' 且 source_ref 以
/// lib-distill: 开头的笔记，向量取内核库镜像；按来源键（memhealth:lib_distill_source_key，
/// 键为空不参与）分组，组内余弦 ≥ threshold **且不命中系列守卫**才连边，并查集成簇，
/// ≥ 2 条才算簇，按簇大小降序截 limit（簇数上限）。
/// scope=Some(授权空间集) 时只收 COALESCE(space_id,'default') 在集合内的笔记。
/// 一次加载、组内两两比的朴素实现；全量八千多条里最大的组约五千条（约 1250 万对）。
/// 真相源查询失败直接报错，不吞成零簇。
pub(crate) fn stock_dup_clusters_on(kernel: &Connection, mc: &Connection, threshold: f64, limit: usize,
                                    scope: Option<&[String]>) -> Result<StockClusters, String> {
    let mut out = StockClusters::default();
    let mut sql = "SELECT id,source_ref,COALESCE(title,'') FROM memories WHERE status='active' AND type='note' \
                   AND source_ref LIKE 'lib-distill:%'".to_string();
    let mut params: Vec<rusqlite::types::Value> = vec![];
    if let Some(allowed) = scope {
        if allowed.is_empty() {
            return Ok(out);
        }
        sql.push_str(" AND COALESCE(space_id,'default') IN (");
        sql.push_str(&vec!["?"; allowed.len()].join(","));
        sql.push(')');
        params.extend(allowed.iter().map(|s| rusqlite::types::Value::Text(s.clone())));
    }
    let ids: Vec<(String, String, String)> = {
        let mut st = mc.prepare(&sql).map_err(|e| format!("笔记查询失败: {e}"))?;
        let rows = st.query_map(rusqlite::params_from_iter(params.iter()), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(|e| format!("笔记查询失败: {e}"))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(|e| format!("笔记查询失败: {e}"))?
    };
    out.notes_total = ids.len();
    if ids.is_empty() {
        return Ok(out);
    }
    // 向量一次加载并归一化（镜像没有向量或零模的笔记不参与）
    let mut vecs: std::collections::HashMap<String, Vec<f32>> = std::collections::HashMap::with_capacity(ids.len());
    {
        let mut st = kernel.prepare("SELECT id,vector FROM memories WHERE vector IS NOT NULL AND length(vector)>=4")
            .map_err(|e| format!("镜像向量查询失败: {e}"))?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?)))
            .map_err(|e| format!("镜像向量查询失败: {e}"))?;
        for row in rows {
            let (id, blob) = row.map_err(|e| format!("镜像向量查询失败: {e}"))?;
            let v = crate::obs::blob_to_vec(&blob);
            let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            if norm.is_finite() && norm > 1e-6 {
                vecs.insert(id, v.into_iter().map(|x| x / norm).collect());
            }
        }
    }
    out.with_vector = ids.iter().filter(|(id, _, _)| vecs.contains_key(id)).count();
    if ids.len() < 2 {
        return Ok(out);
    }
    let mut groups: std::collections::HashMap<String, Vec<StockNote>> = std::collections::HashMap::new();
    for (id, src, title) in ids {
        let Some(key) = crate::memhealth::lib_distill_source_key(&src) else { continue };
        if let Some(v) = vecs.remove(&id) {
            groups.entry(key).or_default().push(StockNote { id, title, vec: v });
        }
    }
    fn find(p: &mut [usize], i: usize) -> usize {
        let mut x = i;
        while p[x] != x { x = p[x]; }
        let mut y = i;
        while p[y] != y { let n = p[y]; p[y] = x; y = n; }
        x
    }
    let mut sized: Vec<(usize, Vec<String>)> = vec![];
    for (_, notes) in groups {
        let n = notes.len();
        if n < 2 {
            continue;
        }
        let mut parent: Vec<usize> = (0..n).collect();
        for i in 0..n {
            for j in i + 1..n {
                if stock_pair_dup(&notes[i].vec, &notes[j].vec, threshold)
                    && stock_series_guard(&notes[i].title, &notes[j].title).is_none()
                {
                    let (ri, rj) = (find(&mut parent, i), find(&mut parent, j));
                    if ri != rj { parent[ri] = rj; }
                }
            }
        }
        let mut comps: std::collections::HashMap<usize, Vec<String>> = std::collections::HashMap::new();
        for (i, note) in notes.iter().enumerate() {
            comps.entry(find(&mut parent, i)).or_default().push(note.id.clone());
        }
        for (_, mut c) in comps {
            if c.len() >= 2 {
                c.sort();
                sized.push((c.len(), c));
            }
        }
    }
    sized.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1[0].cmp(&b.1[0])));
    out.clusters = sized.into_iter().take(limit).map(|(_, c)| c).collect();
    Ok(out)
}

/// 系列守卫（标题先剥门控前缀）：同栏目不同期不算重复，不连边。
fn stock_series_guard(title_a: &str, title_b: &str) -> Option<&'static str> {
    crate::memhealth::health_series_guard(crate::agent::distill_strip_gate_prefix(title_a), crate::agent::distill_strip_gate_prefix(title_b))
}

/// 一条待取代的笔记（真相源读到的现状）。
#[derive(Debug, Clone)]
struct StockItem {
    id: String,
    src: String,
    title: String,
}

/// 一簇的落位：保留者、待取代的成员、星形复核移出簇的成员（留在原地，不取代，也不另行成簇）。
#[derive(Debug, Clone)]
struct StockClusterPlan {
    keep: StockItem,
    rest: Vec<StockItem>,
    dropped: Vec<String>,
}

type StockPlan = Vec<StockClusterPlan>;

/// 人工确认优先的保留者排序键：corroborated 与 asserted 排在其余（unverified、空）之前。
fn stock_claim_rank(claim: &str) -> u8 {
    if claim == "corroborated" || claim == "asserted" { 0 } else { 1 }
}

/// 取镜像里该条的归一化向量（无向量或零模 → None）。
fn stock_mirror_vec(tx: &Connection, id: &str) -> Option<Vec<f32>> {
    let blob: Option<Vec<u8>> = tx.query_row("SELECT vector FROM memories WHERE id=?", [id], |r| r.get(0)).ok()?;
    let v = crate::obs::blob_to_vec(blob.as_deref()?);
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm.is_finite() && norm > 1e-6 { Some(v.into_iter().map(|x| x / norm).collect()) } else { None }
}

/// 读真相源该条当前的标题（星形复核在事务内重读，不用计划阶段存的值）。
fn stock_title(tx: &Connection, id: &str) -> Result<String, String> {
    let t: Option<String> = tx.query_row("SELECT title FROM detail.memories WHERE id=?", [id], |r| r.get(0))
        .map_err(|e| format!("读取记忆 {id} 的标题失败: {e}"))?;
    Ok(t.unwrap_or_default())
}

/// 星形复核：并查集是单链成簇，边各自达标就连通，A–C 从未被判过，一条不带期号的笔记
/// 还能当桥绕过系列守卫。故选定保留者后，每个其它成员都必须与**保留者**之间「余弦 ≥ 阈值且未命中
/// 系列守卫」才算重复；不达标的移出簇（留在原地，不取代，也不另行成簇）。
fn stock_member_dup_of_keeper(tx: &Connection, keep: &(String, String), keeper_vec: &Option<Vec<f32>>,
                              member: &(String, String), threshold: f64) -> bool {
    let Some(kv) = keeper_vec else { return false };
    stock_mirror_vec(tx, &member.0).is_some_and(|mv| stock_pair_dup(kv, &mv, threshold))
        && stock_series_guard(&keep.1, &member.1).is_none()
}

/// 读各簇成员在真相源的现状，定出保留者：先按 claim_status（corroborated/asserted 优先），
/// 再按正文长度，再按创建时间，最后 id；随后对保留者做星形复核。真相源里查无此条或已不活跃的
/// 成员不计（计入 skipped）；复核后不足两条的簇整簇丢弃。
/// 返回 (计划, 计划阶段跳过的条数, 复核移出的条数)。
fn stock_plan(tx: &Connection, clusters: &[Vec<String>], threshold: f64) -> Result<(StockPlan, usize, usize), String> {
    let mut plan: StockPlan = vec![];
    let (mut skipped, mut dropped) = (0usize, 0usize);
    for cluster in clusters {
        // (claim 排序, 正文长度, 创建时间, 成员)
        let mut items: Vec<(u8, usize, String, StockItem)> = vec![];
        for id in cluster {
            let row = tx.query_row(
                "SELECT COALESCE(content,''),COALESCE(created_at,''),status,COALESCE(source_ref,''),COALESCE(claim_status,''),COALESCE(title,'') \
                 FROM detail.memories WHERE id=?",
                [id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, String>(5)?)));
            let row = match row {
                Ok(v) => v,
                Err(rusqlite::Error::QueryReturnedNoRows) => { skipped += 1; continue; }
                Err(e) => return Err(format!("读取记忆 {id} 失败: {e}")),
            };
            if row.2 != "active" {
                skipped += 1;
                continue;
            }
            items.push((stock_claim_rank(&row.4), row.0.chars().count(), row.1,
                StockItem { id: id.clone(), src: row.3, title: row.5 }));
        }
        if items.len() < 2 {
            skipped += items.len();
            continue;
        }
        items.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.2.cmp(&b.2)).then_with(|| a.3.id.cmp(&b.3.id)));
        let keep = items[0].3.clone();
        let kvec = stock_mirror_vec(tx, &keep.id);
        let mut rest: Vec<StockItem> = vec![];
        let mut gone: Vec<String> = vec![];
        for it in &items[1..] {
            if stock_member_dup_of_keeper(tx, &(keep.id.clone(), keep.title.clone()), &kvec,
                                          &(it.3.id.clone(), it.3.title.clone()), threshold) {
                rest.push(it.3.clone());
            } else {
                dropped += 1;
                gone.push(it.3.id.clone());
            }
        }
        if rest.is_empty() {
            continue;  // 复核后只剩保留者：不算簇（移出的成员留在原地）
        }
        gone.sort();
        plan.push(StockClusterPlan { keep, rest, dropped: gone });
    }
    Ok((plan, skipped, dropped))
}

/// 干跑只读：挂载真相源读现状、定保留者，不开写事务。
fn stock_plan_dry(kernel: &mut Connection, mem_db_path: &str, clusters: &[Vec<String>], threshold: f64)
    -> Result<(StockPlan, usize, usize), String> {
    kernel.execute_batch("PRAGMA busy_timeout=8000;").map_err(|e| format!("busy_timeout 设置失败: {e}"))?;
    kernel.execute("ATTACH DATABASE ? AS detail", [mem_db_path]).map_err(|e| format!("挂载真相源失败: {e}"))?;
    let out = stock_plan(&*kernel, clusters, threshold);
    let _ = kernel.execute_batch("DETACH DATABASE detail");
    out
}

/// 读真相源 STOCK_FIELDS 某列的原始现值。外层 None=真相源缺该列（不记、不改）；内层 None=该列为
/// NULL（整数列 is_latest 的账本如实记 NULL，回滚写回 NULL）；文本列由调用方按空串处理——
/// refresh_kernel 对账按非 Option 读列，任一文本列为 NULL 整行被丢，故文本空值一律记 ''、写回 ''。
fn stock_current(tx: &Connection, id: &str, field: &str) -> Result<Option<Option<String>>, String> {
    let has: i64 = tx.query_row("SELECT COUNT(*) FROM pragma_table_info('memories','detail') WHERE name=?", [field],
        |r| r.get(0)).map_err(|e| e.to_string())?;
    if has == 0 {
        return Ok(None);
    }
    let sql: String = ["SELECT CAST(", field, " AS TEXT) FROM detail.memories WHERE id=?"].concat();
    let v: Option<String> = tx.query_row(&sql, [id], |r| r.get(0))
        .map_err(|e| format!("读取记忆 {id} 的 {field} 失败: {e}"))?;
    Ok(Some(v))
}

/// 真相源里该条笔记是否仍存在（回滚时已被彻底删除的按无可恢复处理）。
fn stock_exists(tx: &Connection, id: &str) -> Result<bool, String> {
    let n: i64 = tx.query_row("SELECT COUNT(*) FROM detail.memories WHERE id=?", [id], |r| r.get(0))
        .map_err(|e| format!("查询记忆 {id} 失败: {e}"))?;
    Ok(n > 0)
}

/// 镜像 status 落一个值（镜像缺 status 列则跳过；缺行则 0 行）。
fn stock_mirror_status(tx: &Connection, id: &str, status: &str) -> Result<(), String> {
    if !meta_mirror_has_col(tx, "status") {
        return Ok(());
    }
    tx.execute("UPDATE memories SET status=? WHERE id=?", [status, id]).map_err(|e| format!("镜像写入失败: {e}"))?;
    Ok(())
}

/// apply 事务体的计数。
#[derive(Debug, Default, PartialEq)]
struct StockCounts {
    superseded: usize,
    ledger_rows: usize,
    files_ledgered: usize,
    /// 事务内复查发现已不活跃的被取代者
    skipped_inactive: usize,
    /// 事务内复查发现已不活跃的保留者（整簇跳过，按簇内其余条数计）
    skipped_keeper_inactive: usize,
    /// 事务内重做星形复核发现与保留者不再达标的成员（跳过，不取代）
    skipped_unverified: usize,
}

/// apply 的事务体（调用方已在 with_detail_tx 内）：逐簇先复查保留者仍活跃，否则整簇跳过；
/// 其余成员逐条重做星形复核（向量取镜像现值、标题取真相源现值），不达标的跳过并计数；
/// 达标的按 写法标记被取代并记账本；最后给「不再有活跃提炼记忆」的来源落提炼账本行。
fn stock_apply_body(tx: &Connection, plan: &StockPlan, batch_id: &str, reason: &str, threshold: f64) -> Result<StockCounts, String> {
    let mut c = StockCounts::default();
    let ts = now_utc();
    let mut files: Vec<(String, String)> = vec![];  // (来源串原值, 文件名)
    for cluster in plan {
        let keep = &cluster.keep;
        // 保留者在事务内复查：计划到 BEGIN IMMEDIATE 之间被归档或被另一次合并取代 → 整簇跳过
        // 查无此行（期间被彻底删除）与不活跃同样处理：整簇跳过
        if !stock_exists(tx, &keep.id)? || stock_current(tx, &keep.id, "status")?.flatten().as_deref() != Some("active") {
            c.skipped_keeper_inactive += cluster.rest.len();
            continue;
        }
        // 事务内再做一次星形复核：计划之后镜像向量或标题若变了，成员与保留者的关系要重验
        let kvec = stock_mirror_vec(tx, &keep.id);
        let ktitle = stock_title(tx, &keep.id)?;
        for it in &cluster.rest {
            // 事务内复查：期间已不活跃的跳过
            let mut touched = false;
            if stock_current(tx, &it.id, "status")?.flatten().as_deref() != Some("active") {
                c.skipped_inactive += 1;
                continue;
            }
            let mtitle = stock_title(tx, &it.id)?;
            if !stock_member_dup_of_keeper(tx, &(keep.id.clone(), ktitle.clone()), &kvec,
                                           &(it.id.clone(), mtitle), threshold) {
                c.skipped_unverified += 1;
                continue;
            }
            for field in STOCK_FIELDS {
                let new = match field {
                    "status" => "superseded",
                    "is_latest" => "0",
                    "supersedes" => keep.id.as_str(),
                    _ => "replaces",
                };
                let cur = stock_current(tx, &it.id, field)?;
                let Some(cur) = cur else { continue };  // 旧库缺该列：不记、不改
                // 文本列：NULL 当空串（账本记 ''、回滚写回 ''）；整数列 is_latest：如实记 NULL
                let old: Option<String> = if field == "is_latest" { cur } else { Some(cur.unwrap_or_default()) };
                if old.as_deref().unwrap_or("") == new {
                    continue;
                }
                meta_write(tx, &it.id, field, Some(new))?;
                tx.execute(
                    "INSERT INTO detail.memory_meta_ledger(id,mem_id,field,old_value,new_value,reason,batch_id,ts)
                     VALUES(?,?,?,?,?,?,?,?)",
                    rusqlite::params![format!("{batch_id}:{}:{}", it.id, field), it.id, field,
                        old, new, reason, batch_id, ts])
                    .map_err(|e| format!("账本写入失败: {e}"))?;
                c.ledger_rows += 1;
                touched = true;
            }
            if !touched {
                continue;  // 四个字段本就都是目标值：不算一次取代，镜像与提炼账本都不动
            }
            stock_mirror_status(tx, &it.id, "superseded")?;
            c.superseded += 1;
            match it.src.strip_prefix("lib-distill:") {
                Some(f) if !f.trim().is_empty() => files.push((it.src.clone(), f.trim().to_string())),
                _ => {}
            }
        }
    }
    // 提炼账本：该来源不再有活跃提炼记忆才落行（同一事务，计数已含上面的取代）
    if !files.is_empty() {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS distill_ledger(
               file TEXT PRIMARY KEY, sig TEXT NOT NULL DEFAULT '',
               fails INTEGER NOT NULL DEFAULT 0, retry_after TEXT NOT NULL DEFAULT '',
               tried_at TEXT NOT NULL DEFAULT '')").map_err(|e| format!("提炼账本建表失败: {e}"))?;
        let mut seen = std::collections::BTreeSet::new();
        for (src, file) in &files {
            if !seen.insert(file.clone()) { continue; }
            let left: i64 = tx.query_row(
                "SELECT COUNT(*) FROM detail.memories WHERE source_ref=? AND status='active'",
                [src], |r| r.get(0)).map_err(|e| format!("提炼笔记计数失败: {e}"))?;
            if left > 0 { continue; }
            let sig = crate::agent::distill_file_sig(tx, file);
            tx.execute(
                "INSERT OR REPLACE INTO distill_ledger(file,sig,fails,retry_after,tried_at) VALUES(?,?,0,'',?)",
                rusqlite::params![file, sig, ts]).map_err(|e| format!("提炼账本写入失败: {e}"))?;
            c.files_ledgered += 1;
        }
    }
    Ok(c)
}

/// 存量同来源合并：干跑只返回计划；apply 时每簇留一条（先人工确认、再正文最长、再创建最早），
/// 其余按 G6 的写法标记被取代——真相源 status='superseded',is_latest=0,supersedes=保留者,
/// relation='replaces'，镜像只改 status。每个被改的字段在真相源 memory_meta_ledger 记一行
/// （旧值全量留，batch_id 前缀 sm_）。同一事务里：某文件的提炼笔记全部被取代、不再有活跃提炼
/// 记忆 → 给该文件写 distill_ledger 行（sig 取当前值），否则该文件会被重新提炼一遍。
/// 不递增 rev、不发 outbox。审计一行（只有计数）。
pub(crate) fn merge_stock_dups_on(kernel: &mut Connection, mem_db_path: &str, clusters: &[Vec<String>],
                                  apply: bool, reason: &str) -> Result<serde_json::Value, String> {
    merge_stock_dups_th(kernel, mem_db_path, clusters, apply, reason, STOCK_DEFAULT_THRESHOLD)
}

/// merge_stock_dups_on 的带阈值形态：星形复核按这个阈值判「与保留者是否重复」。
pub(crate) fn merge_stock_dups_th(kernel: &mut Connection, mem_db_path: &str, clusters: &[Vec<String>],
                                  apply: bool, reason: &str, threshold: f64) -> Result<serde_json::Value, String> {
    let (plan, skipped, dropped) = stock_plan_dry(kernel, mem_db_path, clusters, threshold)?;
    let planned: Vec<&StockItem> = plan.iter().flat_map(|c| c.rest.iter()).collect();
    // 每簇带上被移出成员的 id（dropped），干跑时能看出哪些被留下
    let plan_json: Vec<serde_json::Value> = plan.iter()
        .map(|c| serde_json::json!({"keep": c.keep.id,
            "supersede": c.rest.iter().map(|i| i.id.clone()).collect::<Vec<_>>(),
            "dropped": c.dropped}))
        .collect();
    let keep_json = plan.first().map(|c| serde_json::json!(c.keep.id)).unwrap_or(serde_json::Value::Null);
    if !apply || plan.is_empty() {
        return Ok(serde_json::json!({"ok": true, "apply": apply, "clusters": plan.len(),
            "superseded": if apply { 0 } else { planned.len() }, "skipped_inactive": skipped,
            "skipped_keeper_inactive": 0, "dropped_unverified": dropped, "skipped_unverified": 0,
            "ledger_rows": 0, "files_ledgered": 0,
            "batch_id": serde_json::Value::Null, "keep": keep_json, "plan": plan_json}));
    }
    let batch_id = format!("sm_{}", &uuid_v4()[..12]);
    let cluster_count = plan.len();
    let counts = with_detail_tx(kernel, mem_db_path, |tx| {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS detail.memory_meta_ledger(
               id TEXT PRIMARY KEY, mem_id TEXT, field TEXT, old_value TEXT, new_value TEXT,
               reason TEXT, batch_id TEXT, ts TEXT, rolled_back_at TEXT DEFAULT '');")
            .map_err(|e| format!("账本建表失败: {e}"))?;
        let c = stock_apply_body(tx, &plan, &batch_id, reason, threshold)?;
        let ts = now_utc();
        tx.execute(
            "INSERT INTO detail.audit_log(ts,user,action,target_id,details) VALUES(?,?,?,?,?)",
            rusqlite::params![ts, "stock_merge", "apply", batch_id,
                serde_json::json!({"clusters": cluster_count, "superseded": c.superseded,
                    "skipped_inactive": skipped + c.skipped_inactive, "skipped_keeper_inactive": c.skipped_keeper_inactive,
                    "dropped_unverified": dropped, "skipped_unverified": c.skipped_unverified,
                    "ledger_rows": c.ledger_rows, "files_ledgered": c.files_ledgered, "reason": reason}).to_string()])
            .map_err(|e| format!("审计写入失败: {e}"))?;
        Ok(c)
    })?;
    Ok(serde_json::json!({"ok": true, "apply": true, "clusters": cluster_count, "superseded": counts.superseded,
        "skipped_inactive": skipped + counts.skipped_inactive, "skipped_keeper_inactive": counts.skipped_keeper_inactive,
        "dropped_unverified": dropped, "skipped_unverified": counts.skipped_unverified,
        "ledger_rows": counts.ledger_rows, "files_ledgered": counts.files_ledgered,
        "batch_id": batch_id, "keep": keep_json, "plan": plan_json}))
}

/// 读该批未回滚的账本行。
type StockLedgerRow = (String, String, String, Option<String>, String);

fn stock_ledger_rows(tx: &Connection, batch_id: &str) -> Result<Vec<StockLedgerRow>, String> {
    let mut st = tx.prepare(
        "SELECT id,mem_id,field,old_value,new_value FROM detail.memory_meta_ledger
         WHERE batch_id=? AND rolled_back_at='' ORDER BY id").map_err(|e| e.to_string())?;
    let got = st.query_map([batch_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?,
        r.get::<_, String>(2)?, r.get::<_, Option<String>>(3)?, r.get::<_, String>(4)?)))
        .map_err(|e| e.to_string())?.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())?;
    drop(st);
    if got.is_empty() {
        return Err(format!("批次 {batch_id} 不存在或已全部回滚"));
    }
    Ok(got)
}

/// 存量合并批的条件回滚：该批账本行里现值仍等于当时写入的新值才改回旧值（status 行回滚时镜像
/// 同步改回），否则跳过；回滚成功的行记 rolled_back_at。一个个事务。只认字段在 STOCK_FIELDS
/// 内的账本行（T3 的 rollback_memory_meta_on 白名单不含 status，故另写）。
/// status 行不满足条件（期间被人工改过）→ 整条笔记跳过，镜像不动；
/// 笔记已被彻底删除 → 该笔记的账本行标记后继续，不整批报错（计入 skipped_deleted）；
/// 文本列旧值空的写回 ''；整数列 is_latest 旧值为 NULL 的写回 NULL。
/// 提炼账本行不动：回滚后笔记复原、文件内容未变，账本行照旧挡住重选（笔记已在，不必重炼）。
pub(crate) fn rollback_stock_merge_on(kernel: &mut Connection, mem_db_path: &str, batch_id: &str)
    -> Result<serde_json::Value, String> {
    let batch_id = batch_id.trim().to_string();
    if batch_id.is_empty() {
        return Err("batch_id 为空".into());
    }
    let (mut rolled_back, mut skipped_changed, mut skipped_deleted) = (0usize, 0usize, 0usize);
    with_detail_tx(kernel, mem_db_path, |tx| {
        let has: i64 = tx.query_row(
            "SELECT COUNT(*) FROM detail.sqlite_master WHERE type='table' AND name='memory_meta_ledger'", [],
            |r| r.get(0)).map_err(|e| e.to_string())?;
        if has == 0 {
            return Err(format!("批次 {batch_id} 不存在（账本未建）"));
        }
        let got = stock_ledger_rows(tx, &batch_id)?;
        let ts = now_utc();
        // 第一遍：定出 status 行已不满足条件的笔记（整条跳过、镜像不动）
        let mut status_blocked: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for (_, mid, field, _, new) in &got {
            if field == "status" && stock_exists(tx, mid)?
                && stock_current(tx, mid, "status")?.flatten().as_deref() != Some(new.as_str()) {
                status_blocked.insert(mid.clone());
            }
        }
        let mut restored: Vec<(String, String)> = vec![];  // (mem_id, 旧 status)
        for (lid, mid, field, old, new) in &got {
            if !STOCK_FIELDS.contains(&field.as_str()) {
                return Err(format!("批次 {batch_id} 不是存量合并批（账本行 {lid} 字段 {field}）"));
            }
            if !stock_exists(tx, mid)? {
                skipped_deleted += 1;
            } else if status_blocked.contains(mid) {
                skipped_changed += 1;
                continue;
            } else {
                let cur = stock_current(tx, mid, field)?;
                if cur.flatten().as_deref() != Some(new.as_str()) {
                    skipped_changed += 1;
                    continue;
                }
                // 自己绑定值，不经 T3 的 meta_write（它把任何 None 都转成 ''，会让整数列存进文本 ''）：
                // 文本列空旧值写回 ''；整数列 is_latest 旧值 NULL 写回真正的 NULL
                let write_back: rusqlite::types::Value = if field == "is_latest" {
                    match old { None => rusqlite::types::Value::Null, Some(v) => rusqlite::types::Value::Text(v.clone()) }
                } else {
                    rusqlite::types::Value::Text(old.clone().unwrap_or_default())
                };
                tx.execute(&["UPDATE detail.memories SET ", field, "=? WHERE id=?"].concat(), rusqlite::params![write_back, mid])
                    .map_err(|e| format!("真相源回滚写入失败: {e}"))?;
                if field == "status" {
                    restored.push((mid.clone(), old.clone().unwrap_or_default()));
                }
                rolled_back += 1;
            }
            tx.execute("UPDATE detail.memory_meta_ledger SET rolled_back_at=? WHERE id=?",
                rusqlite::params![ts, lid]).map_err(|e| format!("账本回滚标记失败: {e}"))?;
        }
        for (mid, old_status) in &restored {
            stock_mirror_status(tx, mid, old_status)?;
        }
        tx.execute(
            "INSERT INTO detail.audit_log(ts,user,action,target_id,details) VALUES(?,?,?,?,?)",
            rusqlite::params![ts, "stock_merge", "rollback", batch_id,
                serde_json::json!({"total": got.len(), "rolled_back": rolled_back,
                    "skipped_changed": skipped_changed, "skipped_deleted": skipped_deleted}).to_string()])
            .map_err(|e| format!("审计写入失败: {e}"))?;
        Ok(())
    })?;
    Ok(serde_json::json!({"ok": true, "rolled_back": rolled_back, "skipped_changed": skipped_changed,
        "skipped_deleted": skipped_deleted, "batch_id": batch_id}))
}

/// 接口核心：分簇 + 合并一步到位（内核库连接与真相源路径都是入参，可测）。
/// 响应带 notes_total / with_vector（符合条件与取到向量的笔记数），便于核对覆盖面。
pub(crate) fn merge_stock_dups_run(kernel: &mut Connection, mem_db_path: &str, apply: bool, threshold: f64,
                                   limit: usize, scope: Option<&[String]>, reason: &str) -> Result<serde_json::Value, String> {
    let mc = Connection::open(mem_db_path).map_err(|e| format!("打开真相源失败: {e}"))?;
    let _ = mc.execute_batch("PRAGMA busy_timeout=8000;");
    let found = stock_dup_clusters_on(kernel, &mc, threshold, limit, scope)?;
    drop(mc);
    let mut v = merge_stock_dups_th(kernel, mem_db_path, &found.clusters, apply, reason, threshold)?;
    v["notes_total"] = serde_json::json!(found.notes_total);
    v["with_vector"] = serde_json::json!(found.with_vector);
    Ok(v)
}

/// 解析 merge_dups 请求体（纯函数）：apply 缺省 false（干跑），threshold 缺省 0.97 并钳到 0.94–1.0，
/// limit（簇数上限）缺省 50 并钳到 1–50；类型不对返回可读错误。
pub(crate) fn parse_merge_dups_body(p: &serde_json::Value) -> Result<(bool, f64, usize), String> {
    let apply = match p.get("apply") {
        None => false,
        Some(v) => v.as_bool().ok_or("apply 须为布尔")?,
    };
    let threshold = match p.get("threshold") {
        None => STOCK_DEFAULT_THRESHOLD,
        Some(v) => v.as_f64().filter(|t| t.is_finite()).ok_or("threshold 须为数字")?
            .clamp(STOCK_THRESHOLD_RANGE.0, STOCK_THRESHOLD_RANGE.1),
    };
    let limit = match p.get("limit") {
        None => STOCK_LIMIT_DEFAULT,
        Some(v) => v.as_u64().ok_or("limit 须为非负整数")?
            .clamp(1, STOCK_LIMIT_MAX as u64) as usize,
    };
    Ok((apply, threshold, limit))
}

/// 解析回滚请求体（纯函数）：batch_id 必须是非空字符串（去首尾空白）。
pub(crate) fn parse_batch_id(p: &serde_json::Value) -> Result<String, String> {
    p.get("batch_id").and_then(|v| v.as_str()).map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "batch_id 须为非空字符串".to_string())
}

/// 解析 meta_update 请求体（纯函数）：{batch:[{id,fields:[{name,old,new}]}],reason} →
/// update_memory_meta_on 的入参形态；字段名不在白名单、缺新值、空批、超上限一律 Err（按 400 处理）。
pub(crate) fn parse_meta_update_body(p: &serde_json::Value) -> Result<(Vec<(String, Vec<MetaField>)>, String), String> {
    let items = p.get("batch").and_then(|v| v.as_array()).ok_or("batch 须为数组")?;
    let reason = match p.get("reason").and_then(|v| v.as_str()).map(|s| s.trim().to_string()) {
        Some(r) if !r.is_empty() => r,
        _ => "api:meta_update".to_string(),
    };
    let mut batch: Vec<(String, Vec<MetaField>)> = vec![];
    for it in items {
        let id = it.get("id").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        let fields_json = it.get("fields").and_then(|v| v.as_array())
            .ok_or_else(|| format!("记忆 {id} 的 fields 须为数组"))?;
        let mut fields: Vec<MetaField> = vec![];
        for f in fields_json {
            let raw = f.get("name").and_then(|v| v.as_str()).ok_or_else(|| format!("记忆 {id} 的字段缺 name"))?;
            let name = META_FIELDS.iter().find(|m| **m == raw).copied()
                .ok_or_else(|| format!("不允许修改的字段: {raw}"))?;
            let old = match f.get("old") {
                None | Some(serde_json::Value::Null) => None,
                Some(serde_json::Value::String(s)) => Some(s.clone()),
                Some(v) => Some(v.to_string()),
            };
            let new = match f.get("new") {
                Some(serde_json::Value::String(s)) => s.clone(),
                Some(v) => v.to_string(),
                None => return Err(format!("记忆 {id} 字段 {name} 缺新值 new")),
            };
            fields.push(MetaField { name, old, new });
        }
        batch.push((id, fields));
    }
    meta_batch_check(&batch)?;
    Ok((batch, reason))
}

/// 接口应答映射：Ok → 200；Err → 409（可读错误）。
pub(crate) fn t5_respond(r: Result<serde_json::Value, String>) -> axum::response::Response {
    use axum::response::IntoResponse;
    match r {
        Ok(v) => (axum::http::StatusCode::OK, axum::Json(v)).into_response(),
        Err(e) => (axum::http::StatusCode::CONFLICT,
            axum::Json(serde_json::json!({"ok": false, "error": e}))).into_response(),
    }
}

/// 入参不合法 → 400（可读错误）。
pub(crate) fn t5_bad(msg: String) -> axum::response::Response {
    use axum::response::IntoResponse;
    (axum::http::StatusCode::BAD_REQUEST, axum::Json(serde_json::json!({"ok": false, "error": msg}))).into_response()
}

/// 身份密钥请求 → 403：T5 的四条接口是全局写面（存量合并无空间维度、元数据修改不带空间校验），
/// 只对本机与 root 开放。路由白名单默认已拒（identity_api_allowed 不含这四条），这里是双保险。
pub(crate) fn t5_forbidden() -> axum::response::Response {
    use axum::response::IntoResponse;
    (axum::http::StatusCode::FORBIDDEN,
        axum::Json(serde_json::json!({"ok": false, "error": "该接口不对身份密钥开放（仅本机与 root）"}))).into_response()
}

/// 同步 SQLite 调用（开连接 / 分簇 / 写两库）整体放 spawn_blocking，照 impact_scan_api。
fn t5_blocking(run: impl FnOnce(&mut Connection, &str) -> Result<serde_json::Value, String> + Send + 'static)
    -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<serde_json::Value, String>> + Send>> {
    Box::pin(async move {
        match tokio::task::spawn_blocking(move || {
            let mut kc = Connection::open(kernel_db()).map_err(|e| format!("打开内核库失败: {e}"))?;
            let _ = kc.execute_batch("PRAGMA busy_timeout=8000;");
            run(&mut kc, &data_file("memory.db"))
        }).await {
            Ok(r) => r,
            Err(e) => Err(format!("后台任务失败: {e}")),
        }
    })
}

/// POST /api/v2/memories/merge_dups（维护者）：body {apply, threshold, limit, reason}，
/// 缺省干跑；threshold 钳 0.94–1.0，limit（簇数）钳 1–50。入参不合法 400，身份密钥 403，其余 409。
/// scope_spaces（dispatch 注入形态）照 write_scope_spaces 的非身份分支生效。审计写在事务里。
pub(crate) async fn merge_dups_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    axum::Json(p): axum::Json<serde_json::Value>) -> axum::response::Response {
    if identity_principal_of(&headers, &uri).is_some() {
        return t5_forbidden();
    }
    let (apply, threshold, limit) = match parse_merge_dups_body(&p) {
        Ok(v) => v,
        Err(e) => return t5_bad(e),
    };
    let reason = p.get("reason").and_then(|v| v.as_str()).map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty()).unwrap_or_else(|| "api:merge_dups".to_string());
    let scope = write_scope_spaces(&headers, &uri, &p);
    t5_respond(t5_blocking(move |kc, mp| merge_stock_dups_run(kc, mp, apply, threshold, limit, scope.as_deref(), &reason)).await)
}

/// POST /api/v2/memories/merge_dups_rollback（维护者）：body {batch_id}。
pub(crate) async fn merge_dups_rollback_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    axum::Json(p): axum::Json<serde_json::Value>) -> axum::response::Response {
    if identity_principal_of(&headers, &uri).is_some() {
        return t5_forbidden();
    }
    let batch_id = match parse_batch_id(&p) {
        Ok(v) => v,
        Err(e) => return t5_bad(e),
    };
    t5_respond(t5_blocking(move |kc, mp| rollback_stock_merge_on(kc, mp, &batch_id)).await)
}

/// POST /api/v2/memories/meta_update（维护者）：转调 update_memory_meta_on，原样返回。
/// 不进身份密钥白名单（只对本机与 root 开放）；审计由 T3 的函数自己写。
pub(crate) async fn meta_update_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    axum::Json(p): axum::Json<serde_json::Value>) -> axum::response::Response {
    if identity_principal_of(&headers, &uri).is_some() {
        return t5_forbidden();
    }
    let (batch, reason) = match parse_meta_update_body(&p) {
        Ok(v) => v,
        Err(e) => return t5_bad(e),
    };
    t5_respond(t5_blocking(move |kc, mp| update_memory_meta_on(kc, mp, &batch, &reason)).await)
}

/// POST /api/v2/memories/meta_rollback（维护者）：转调 rollback_memory_meta_on，原样返回。
pub(crate) async fn meta_rollback_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    axum::Json(p): axum::Json<serde_json::Value>) -> axum::response::Response {
    if identity_principal_of(&headers, &uri).is_some() {
        return t5_forbidden();
    }
    let batch_id = match parse_batch_id(&p) {
        Ok(v) => v,
        Err(e) => return t5_bad(e),
    };
    t5_respond(t5_blocking(move |kc, mp| rollback_memory_meta_on(kc, mp, &batch_id)).await)
}

// ═══ 增强项（收窄版，）：存量回填类型 + 规则法模块归属 ═══
// 都不是常驻任务，是按需触发的写面：缺省干跑、只对本机与 root 开放、不进身份密钥白名单。
// 回填只改「置信度 ≥ 0.9 且在七类内」的活跃提炼笔记；新来的笔记由 T6 在提炼出口定型，
// 所以回填分几次调完即止（按 next_after 续扫）。改动经 T3 的函数落库：带条件、有账本、可按批回滚。

/// 每次请求扫的笔记数（缺省 / 硬上限）。一批 25 条一次模型调用，500 条 = 20 次。
pub(crate) const BACKFILL_DEFAULT_LIMIT: usize = 200;
pub(crate) const BACKFILL_MAX_LIMIT: usize = 500;

/// 只读打开真相源（扫描用，不占写锁）
fn detail_ro(mp: &str) -> Result<Connection, String> {
    Connection::open_with_flags(mp, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("打开真相源失败: {e}"))
}

/// 回填接口入参：(apply, limit, after, reason)
pub(crate) fn parse_backfill_body(p: &serde_json::Value) -> Result<(bool, usize, String, String), String> {
    let apply = p.get("apply").and_then(|v| v.as_bool()).unwrap_or(false);
    let limit = match p.get("limit") {
        None | Some(serde_json::Value::Null) => BACKFILL_DEFAULT_LIMIT,
        Some(v) => match v.as_u64() {
            Some(n) if n > 0 => n as usize,
            _ => return Err("limit 必须是正整数".into()),
        },
    };
    let after = p.get("after").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    if after.len() > 128 { return Err("after 过长".into()); }
    let reason = p.get("reason").and_then(|v| v.as_str()).map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty()).unwrap_or_else(|| "api:backfill_types".to_string());
    Ok((apply, limit.min(BACKFILL_MAX_LIMIT), after, reason))
}

/// 待回填的一行：(id, 标题, 正文, 来源, 现出处)
pub(crate) type BackfillRow = (String, String, String, String, String);

/// 扫一批待回填的笔记：活跃的提炼笔记（来源 lib-distill:），id 大于游标，升序。
/// 只收提炼笔记——演练参考集就是这一类，98% 那个数只对它成立。
pub(crate) fn backfill_load(detail: &Connection, after: &str, limit: usize) -> Result<Vec<BackfillRow>, String> {
    let mut st = detail.prepare(
        "SELECT id, COALESCE(title,''), COALESCE(content,''), COALESCE(source_ref,''), COALESCE(source_grounding,'')
         FROM memories WHERE status='active' AND type='note' AND source_ref LIKE 'lib-distill:%' AND id>?1
         ORDER BY id LIMIT ?2").map_err(|e| format!("读取待回填笔记失败: {e}"))?;
    let rows = st.query_map(rusqlite::params![after, limit as i64], |r|
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
        .map_err(|e| format!("读取待回填笔记失败: {e}"))?
        .collect::<Result<Vec<_>, _>>().map_err(|e| format!("读取待回填笔记失败: {e}"))?;
    Ok(rows)
}

/// 回填计划的一行：(id, 类型, 置信度, 来源, 现出处)。只留 confident_type 认可的。
pub(crate) type BackfillPlanRow = (String, &'static str, f32, String, String);

pub(crate) fn backfill_plan(rows: &[BackfillRow], items: &[crate::api_mem::ClassifyItem]) -> Vec<BackfillPlanRow> {
    rows.iter().filter_map(|r| {
        let it = items.iter().find(|it| it.id == r.0)?;
        let (t, c) = crate::api_mem::confident_type(it)?;
        Some((r.0.clone(), t, c, r.3.clone(), r.4.clone()))
    }).collect()
}

/// 回填时写的出处（溯源缺口检测盯「事实型、来源非空、缺出处」的现行记忆）
pub(crate) fn backfill_grounding(sref: &str, conf: f32) -> String {
    format!("存量回填分类（置信度 {conf:.2}；{sref}）")
}

/// 分批落库中途失败的错误文案：此前已提交的批号必须带回——每 50 条一个事务、
/// 各自一个批号，而回填是按批号回滚的，只回一个笼统的错误等于让操作者无从回滚。
fn backfill_err(e: String, batch_ids: &[serde_json::Value]) -> String {
    if batch_ids.is_empty() {
        e
    } else {
        format!("{e}；本请求此前已提交 {} 个批，可按批号用 meta_rollback 回滚：{batch_ids:?}", batch_ids.len())
    }
}

#[cfg(test)]
thread_local! {
    /// 测试注入：第几批提交之后失败（从 1 数）；生产没有这个开关
    static BACKFILL_FAIL_AT_TEST: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// 按计划经 T3 改类型；出处只在现为空时才写（已印证的笔记出处里是印证记录，不覆盖）。
/// 每 META_BATCH_MAX 条一个账本批，批号随结果返回（可按批回滚）；中途失败见 backfill_err。
pub(crate) fn backfill_apply(kernel: &mut Connection, mp: &str, plan: &[BackfillPlanRow], reason: &str)
    -> Result<serde_json::Value, String> {
    if plan.is_empty() { return Err("回填计划为空".into()); }
    let (mut batch_ids, mut updated, mut skipped_changed, mut skipped_inactive, mut mirror_skipped) =
        (Vec::<serde_json::Value>::new(), 0u64, 0u64, 0u64, 0u64);
    for chunk in plan.chunks(META_BATCH_MAX) {
        let batch: Vec<(String, Vec<MetaField>)> = chunk.iter().map(|(id, t, c, sref, grounding)| {
            let mut fields = vec![MetaField { name: "type", old: Some("note".into()), new: (*t).to_string() }];
            if grounding.trim().is_empty() {
                fields.push(MetaField { name: "source_grounding", old: Some(grounding.clone()),
                    new: backfill_grounding(sref, *c) });
            }
            (id.clone(), fields)
        }).collect();
        let r = update_memory_meta_on(kernel, mp, &batch, reason)
            .map_err(|e| backfill_err(e, &batch_ids))?;
        batch_ids.push(r["batch_id"].clone());
        #[cfg(test)]
        if BACKFILL_FAIL_AT_TEST.with(|c| c.get()) == Some(batch_ids.len()) {
            return Err(backfill_err(format!("（测试注入）第 {} 批落库失败", batch_ids.len() + 1), &batch_ids));
        }
        for (k, acc) in [("updated", &mut updated), ("skipped_changed", &mut skipped_changed),
                         ("skipped_inactive", &mut skipped_inactive), ("mirror_skipped", &mut mirror_skipped)] {
            *acc += r[k].as_u64().unwrap_or(0);
        }
    }
    Ok(serde_json::json!({"ok": true, "batch_ids": batch_ids, "updated": updated,
        "skipped_changed": skipped_changed, "skipped_inactive": skipped_inactive, "mirror_skipped": mirror_skipped}))
}

/// 存量回填主体：扫一批 → 分类 → 出计划；apply=true 才经 T3 落库。
pub(crate) fn backfill_types_run(kernel: &mut Connection, mp: &str, apply: bool, limit: usize, after: &str, reason: &str)
    -> Result<serde_json::Value, String> {
    let rows = { let detail = detail_ro(mp)?; backfill_load(&detail, after, limit)? };
    let next_after = rows.last().map(|r| r.0.clone()).unwrap_or_else(|| after.to_string());
    let notes: Vec<(String, String, String)> = rows.iter()
        .map(|r| crate::api_mem::classify_note_input(&r.0, &r.1, &r.2)).collect();
    let out = crate::api_mem::classify_notes_with(&notes, &[], crate::api_mem::classify_llm_call);
    let plan = backfill_plan(&rows, &out.items);
    let mut by_type: std::collections::BTreeMap<&str, usize> = Default::default();
    for (_, t, ..) in &plan { *by_type.entry(t).or_default() += 1; }
    let items: Vec<serde_json::Value> = plan.iter().take(BACKFILL_MAX_LIMIT).map(|(id, t, c, ..)| serde_json::json!({
        "id": id, "type": t, "confidence": c})).collect();
    let mut v = serde_json::json!({"ok": true, "apply": apply, "scanned": rows.len(), "limit": limit,
        "more": rows.len() == limit, "next_after": next_after,
        "batches": out.batches, "failed_batches": out.failed_batches,
        "typed": plan.len(), "by_type": by_type, "items": items});
    if apply && !plan.is_empty() {
        v["meta"] = backfill_apply(kernel, mp, &plan, reason)?;
    }
    Ok(v)
}

/// POST /api/v2/memories/backfill_types（维护者）：
/// body {apply?: false, limit?: 200, after?: 游标, reason?}。缺省干跑：只返回计划，不写库。
pub(crate) async fn backfill_types_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    axum::Json(p): axum::Json<serde_json::Value>) -> axum::response::Response {
    if identity_principal_of(&headers, &uri).is_some() {
        return t5_forbidden();
    }
    let (apply, limit, after, reason) = match parse_backfill_body(&p) {
        Ok(v) => v,
        Err(e) => return t5_bad(e),
    };
    t5_respond(t5_blocking(move |kc, mp| backfill_types_run(kc, mp, apply, limit, &after, &reason)).await)
}

// ── 规则法模块归属 ──

/// 旁表与目录表都在内核库（可由代码树重建的派生数据）；检索不读。
const MODULE_TABLES_DDL: &str = "CREATE TABLE IF NOT EXISTS module_catalog(
           id INTEGER PRIMARY KEY CHECK(id=1), root TEXT NOT NULL, built_at TEXT NOT NULL, catalog TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS memory_modules(
           mem_id TEXT PRIMARY KEY, module TEXT NOT NULL, anchor TEXT NOT NULL, updated_at TEXT NOT NULL);";

/// 写锁让步次数与每次让步后等待的毫秒数。内核库上有启动初期的长写事务与夜间链（端到端验证发现的：
/// 启动后约 10 秒内拿不到写锁），连接上的忙等待只有 8 秒；这里拿不到就回滚、让步后再试。
const MODULE_WRITE_ATTEMPTS: usize = 6;
const MODULE_WRITE_WAIT_MS: u64 = 3000;
#[cfg(test)]
thread_local! {
    /// 测试覆盖（让步次数, 等待毫秒），不影响并行跑的其它测试；生产恒为上面两个常量
    static MODULE_WRITE_WAIT_TEST: std::cell::Cell<Option<(usize, u64)>> = const { std::cell::Cell::new(None) };
}
fn module_write_wait() -> (usize, u64) {
    #[cfg(test)]
    if let Some(v) = MODULE_WRITE_WAIT_TEST.with(|c| c.get()) { return v; }
    (MODULE_WRITE_ATTEMPTS, MODULE_WRITE_WAIT_MS)
}

fn is_busy_error(msg: &str) -> bool {
    let m = msg.to_lowercase();
    m.contains("locked") || m.contains("busy")
}

/// 在一个事务里「建表 + 写入」。建表放在事务的第一条：直接带忙等待去拿写锁，不在事务里先读再写
///（那会落进「读后想写、期间别人写过」的快照冲突，忙等待不生效）。拿不到写锁就整体回滚、
/// 稍候重试，最多 MODULE_WRITE_ATTEMPTS 次；仍不行才报错。干跑不调用这个函数。
fn module_write_with_retry(kernel: &mut Connection,
    mut write: impl FnMut(&Connection) -> rusqlite::Result<()>) -> Result<(), String> {
    let (attempts, wait_ms) = module_write_wait();
    let mut last = String::new();
    for attempt in 1..=attempts {
        let r: Result<(), String> = match kernel.unchecked_transaction() {
            Ok(tx) => tx.execute_batch(MODULE_TABLES_DDL)
                .and_then(|_| write(&tx))
                .and_then(|_| tx.commit())
                .map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        };
        match r {
            Ok(()) => return Ok(()),
            Err(e) => {
                last = e;
                if !is_busy_error(&last) || attempt == attempts { break; }
                log_event("warn", "modules", &format!("模块归属写内核库让步重试 {attempt}/{attempts}：{last}"));
                std::thread::sleep(std::time::Duration::from_millis(wait_ms));
            }
        }
    }
    if is_busy_error(&last) {
        Err(format!("内核库被长事务占用，让步 {attempts} 次仍拿不到写锁，请稍后重试：{last}"))
    } else {
        Err(format!("写内核库失败: {last}"))
    }
}

/// 模块归属接口入参：(root, apply)。root 给了就重建目录；不给就用库里存的那份。
pub(crate) fn parse_module_body(p: &serde_json::Value) -> Result<(Option<String>, bool), String> {
    let apply = p.get("apply").and_then(|v| v.as_bool()).unwrap_or(false);
    let root = match p.get("root") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(s)) => {
            let s = s.trim();
            if s.is_empty() { None }
            else if s.len() > 1024 { return Err("root 过长".into()); }
            else { Some(s.to_string()) }
        }
        Some(_) => return Err("root 必须是字符串（代码树路径）".into()),
    };
    Ok((root, apply))
}

/// 对全部活跃记忆做归属。缺省干跑（只算不写）；apply=true 整体替换旁表，重建过的话目录一并落库。
pub(crate) fn module_attribute_run(kernel: &mut Connection, mp: &str, root: Option<&str>, apply: bool)
    -> Result<serde_json::Value, String> {
    let (cat, root_used, rebuilt) = match root {
        Some(r) => (crate::memhealth::build_module_catalog(std::path::Path::new(r))?, r.to_string(), true),
        None => {
            let stored: Option<(String, String)> = kernel.query_row(
                "SELECT root, catalog FROM module_catalog WHERE id=1", [],
                |r| Ok((r.get(0)?, r.get(1)?))).ok();
            let Some((root, js)) = stored else {
                return Err("库里没有模块目录：先带 root（代码树路径）调一次".into());
            };
            let v: serde_json::Value = serde_json::from_str(&js).map_err(|e| format!("模块目录解析失败: {e}"))?;
            (crate::memhealth::module_catalog_from_json(&v).ok_or("模块目录内容不对")?, root, false)
        }
    };
    let rows: Vec<(String, String, String)> = {
        let detail = detail_ro(mp)?;
        let mut st = detail.prepare("SELECT id, COALESCE(title,''), COALESCE(content,'') FROM memories WHERE status='active'")
            .map_err(|e| format!("读取活跃记忆失败: {e}"))?;
        let got = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(|e| format!("读取活跃记忆失败: {e}"))?
            .collect::<Result<Vec<_>, _>>().map_err(|e| format!("读取活跃记忆失败: {e}"))?;
        got
    };
    let mut assigned: Vec<(String, String, String)> = Vec::new();
    let mut reasons: std::collections::BTreeMap<&'static str, usize> = Default::default();
    for (id, title, content) in &rows {
        let d = crate::memhealth::module_decide(&format!("{title} {content}"), &cat);
        *reasons.entry(d.reason).or_default() += 1;
        if let (Some(module), Some(anchor)) = (d.module, d.anchor) {
            assigned.push((id.clone(), module, anchor));
        }
    }
    let mut by_module: std::collections::BTreeMap<String, usize> = Default::default();
    for (_, module, _) in &assigned { *by_module.entry(module.clone()).or_default() += 1; }
    let mut top: Vec<(String, usize)> = by_module.into_iter().collect();
    top.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    top.truncate(20);
    let services = cat.is_service.values().filter(|s| **s).count();
    let anchors = cat.cls_mods.values()
        .filter(|mods| mods.iter().filter(|m| cat.is_service.get(*m) == Some(&true)).count() == 1).count();
    // 规模用建目录时记下的数（落库的目录只存服务模块一侧，按现存内容数会偏小）
    let classes_total = cat.classes_total.max(cat.cls_mods.len());
    let libs = if cat.libs > 0 { cat.libs } else { cat.is_service.len().saturating_sub(services) };
    let mut v = serde_json::json!({"ok": true, "apply": apply, "root": root_used, "catalog_rebuilt": rebuilt,
        "services": services, "libs": libs, "classes": classes_total,
        "unique_anchors": anchors, "scanned": rows.len(), "assigned": assigned.len(),
        "coverage": if rows.is_empty() { 0.0 } else { assigned.len() as f64 / rows.len() as f64 },
        "reasons": reasons, "top_modules": top});
    if !apply { return Ok(v); }
    let n_rows = assigned.len();
    module_write_with_retry(kernel, |tx| {
        tx.execute("DELETE FROM memory_modules", [])?;
        let ts = now_utc();
        for (id, module, anchor) in &assigned {
            tx.execute("INSERT INTO memory_modules(mem_id, module, anchor, updated_at) VALUES(?,?,?,?)",
                rusqlite::params![id, module, anchor, ts])?;
        }
        if rebuilt {
            tx.execute("INSERT OR REPLACE INTO module_catalog(id, root, built_at, catalog) VALUES(1,?,?,?)",
                rusqlite::params![root_used, ts, crate::memhealth::module_catalog_to_json(&cat).to_string()])?;
        }
        Ok(())
    })?;
    v["table_rows"] = serde_json::json!(n_rows);
    Ok(v)
}

/// POST /api/v2/modules/attribute（维护者）：body {root?: 代码树路径, apply?: false}。
pub(crate) async fn module_attribute_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    axum::Json(p): axum::Json<serde_json::Value>) -> axum::response::Response {
    if identity_principal_of(&headers, &uri).is_some() {
        return t5_forbidden();
    }
    let (root, apply) = match parse_module_body(&p) {
        Ok(v) => v,
        Err(e) => return t5_bad(e),
    };
    t5_respond(t5_blocking(move |kc, mp| module_attribute_run(kc, mp, root.as_deref(), apply)).await)
}

#[cfg(test)]
mod exp_t5_stock_merge_tests {
    use super::*;
    use rusqlite::Connection;

    /// 临时双库夹具（全路径入参，不碰 ST_HOME）：memory.db 真相源 + kernel.db 镜像/outbox/chunks。
    struct Fx {
        dir: std::path::PathBuf,
        mp: String,
        mem: Connection,
        kernel: Connection,
    }
    impl Fx {
        fn new(tag: &str) -> Fx {
            let dir = std::env::temp_dir().join(format!("st_exp_t5_{tag}_{}", &uuid_v4()[..8]));
            std::fs::create_dir_all(&dir).unwrap();
            let mem = Connection::open(dir.join("memory.db")).unwrap();
            mem.execute_batch("PRAGMA journal_mode=WAL;
                CREATE TABLE memories(
                  id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT, importance REAL,
                  labels TEXT, source_ref TEXT, created_at TEXT, status TEXT, owner TEXT,
                  last_confirmed TEXT, claim_status TEXT, importance_cap REAL, relation TEXT,
                  is_latest INTEGER, valid_from TEXT, valid_to TEXT, cognitive_type TEXT,
                  follow_up_at TEXT, supersedes TEXT, space_id TEXT, source_grounding TEXT);
                CREATE TABLE audit_log(ts TEXT, user TEXT, action TEXT, target_id TEXT, details TEXT);").unwrap();
            let kernel = Connection::open(dir.join("kernel.db")).unwrap();
            kernel.execute_batch("PRAGMA journal_mode=WAL;
                CREATE TABLE memories(
                  id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT, importance REAL,
                  labels TEXT, source_ref TEXT, status TEXT, vector BLOB, origin TEXT,
                  space_id TEXT, rev INTEGER);
                CREATE TABLE outbox(event_id TEXT PRIMARY KEY, space_id TEXT, object_type TEXT,
                  object_id TEXT, op TEXT, base_revision INTEGER, revision INTEGER,
                  payload TEXT, created_at TEXT);
                CREATE TABLE chunks(file TEXT, section TEXT, type TEXT, date TEXT, text TEXT);
                INSERT INTO chunks(file,section,type,date,text) VALUES('2026-12-08-session-b','s','note','2026-12-01','块');").unwrap();
            let mp = dir.join("memory.db").to_str().unwrap().to_string();
            Fx { dir, mp, mem, kernel }
        }
        /// 落位一条活跃笔记（真相源 is_latest=1、claim_status=unverified；镜像带向量 rev=3；标题=id）。
        fn seed(&self, id: &str, src: &str, content: &str, created: &str, vec: Option<Vec<f32>>) {
            self.seed_full(id, id, src, content, created, vec, "default", "unverified", Some(1));
        }
        fn seed_title(&self, id: &str, title: &str, src: &str, vec: Option<Vec<f32>>) {
            self.seed_full(id, title, src, "正文", "2026-12-01", vec, "default", "unverified", Some(1));
        }
        fn seed_sp(&self, id: &str, src: &str, content: &str, created: &str, vec: Option<Vec<f32>>, space: &str) {
            self.seed_full(id, id, src, content, created, vec, space, "unverified", Some(1));
        }
        #[allow(clippy::too_many_arguments)]
        fn seed_full(&self, id: &str, title: &str, src: &str, content: &str, created: &str, vec: Option<Vec<f32>>,
                     space: &str, claim: &str, is_latest: Option<i64>) {
            let claim: Option<&str> = if claim.is_empty() { None } else { Some(claim) };
            self.mem.execute("INSERT INTO memories(id,title,content,type,importance,labels,source_ref,created_at,status,is_latest,relation,supersedes,space_id,claim_status)
                VALUES(?1,?6,?2,'note',0.5,'来源提炼',?3,?4,'active',?7,'','',?5,?8)",
                rusqlite::params![id, content, src, created, space, title, is_latest, claim]).unwrap();
            let blob: Option<Vec<u8>> = vec.map(|v| v.iter().flat_map(|x| x.to_le_bytes()).collect());
            self.kernel.execute("INSERT INTO memories(id,title,content,type,importance,labels,status,vector,origin,space_id,rev)
                VALUES(?1,?2,?3,'note',0.5,'来源提炼','active',?4,'desktop',?5,3)",
                rusqlite::params![id, title, content, blob, space]).unwrap();
        }
        /// (真相源 status, is_latest, supersedes, relation, 镜像 status)
        fn st(&self, id: &str) -> (String, String, String, String, String) {
            let m = self.mem.query_row("SELECT status,COALESCE(CAST(is_latest AS TEXT),'NULL'),COALESCE(supersedes,'NULL'),COALESCE(relation,'NULL') FROM memories WHERE id=?",
                [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap();
            let k = self.kernel.query_row("SELECT COALESCE(status,'') FROM memories WHERE id=?", [id], |r| r.get(0)).unwrap_or_default();
            (m.0, m.1, m.2, m.3, k)
        }
        fn active(&self, id: &str) -> bool {
            self.st(id) == ("active".into(), "1".into(), "".into(), "".into(), "active".into())
        }
        fn count(&self, conn: &Connection, sql: &str) -> i64 {
            conn.query_row(sql, [], |r| r.get(0)).unwrap_or(-1)
        }
        fn clusters(&self, threshold: f64, limit: usize, scope: Option<&[String]>) -> StockClusters {
            stock_dup_clusters_on(&self.kernel, &self.mem, threshold, limit, scope).unwrap()
        }
    }
    impl Drop for Fx {
        fn drop(&mut self) {
            let _ = self.mem.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
            let _ = self.kernel.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn dim(mut v: Vec<f32>) -> Vec<f32> { v.resize(8, 0.0); v }
    fn va() -> Vec<f32> { dim(vec![1.0]) }
    fn vb() -> Vec<f32> { dim(vec![1.0, 0.12]) }   // 与 va 余弦 0.993
    fn vc() -> Vec<f32> { dim(vec![0.0, 1.0, 0.3]) } // 与 va 余弦 0，与 vb 余弦 0.11
    fn vd() -> Vec<f32> { dim(vec![0.0, 1.0, 0.25]) } // 与 vc 余弦 0.9989
    fn ve() -> Vec<f32> { dim(vec![1.0, 0.26]) }   // 与 va 余弦 0.968（不达标），与 vb 余弦 0.991（达标）
    const SESS: &str = "lib-distill:2026-12-08-session-";
    const COMMIT: &str = "lib-distill:2026-12-08-gitlog-";
    fn sorted(got: Vec<Vec<String>>) -> Vec<Vec<String>> {
        let mut got: Vec<Vec<String>> = got.into_iter().map(|mut c| { c.sort(); c }).collect();
        got.sort();
        got
    }

    #[test]
    fn t5_cluster_same_kind_above_threshold_cross_kind_and_single_excluded() {
        let fx = Fx::new("cl");
        fx.seed("n_a", &format!("{SESS}a"), "甲", "2026-12-01", Some(va()));
        fx.seed("n_b", &format!("{SESS}b"), "乙", "2026-12-02", Some(vb()));
        fx.seed("n_c", &format!("{COMMIT}c"), "丙", "2026-12-01", Some(vc()));   // 与 n_e 向量全同但类别不同
        fx.seed("n_d", &format!("{COMMIT}d"), "丁", "2026-12-02", Some(vd()));
        fx.seed("n_e", &format!("{SESS}e"), "戊", "2026-12-03", Some(vc()));     // 同类别但不相似
        fx.seed("n_f", "lib-distill:x.md", "己", "2026-12-01", Some(va()));       // other 类按文件级成键
        fx.seed("n_g", "lib-distill:y.md", "庚", "2026-12-01", Some(va()));
        fx.seed("n_h", "lib-distill:", "辛", "2026-12-01", Some(va()));          // 键为空不参与
        fx.seed("n_i", &format!("{SESS}i"), "壬", "2026-12-01", None);           // 无向量不参与
        let got = fx.clusters(0.97, 200, None);
        assert_eq!(sorted(got.clusters), vec![vec!["n_a", "n_b"], vec!["n_c", "n_d"]]);
        // 响应带笔记总数与有向量的条数
        assert_eq!((got.notes_total, got.with_vector), (9usize, 8usize));
        // 阈值抬到 0.995：n_a/n_b（0.993）不再成簇，n_c/n_d（0.9989）仍是
        let got = fx.clusters(0.995, 200, None);
        assert_eq!(sorted(got.clusters), vec![vec!["n_c", "n_d"]]);
        assert!(fx.clusters(1.01, 200, None).clusters.is_empty());
    }

    #[test]
    fn t5_cluster_scope_limit_and_order() {
        let fx = Fx::new("sc");
        fx.seed_sp("s1", &format!("{SESS}1"), "1", "2026-12-01", Some(va()), "alpha");
        fx.seed_sp("s2", &format!("{SESS}2"), "2", "2026-12-01", Some(va()), "alpha");
        fx.seed_sp("s3", &format!("{SESS}3"), "3", "2026-12-01", Some(va()), "beta");
        fx.seed_sp("s4", &format!("{SESS}4"), "4", "2026-12-01", Some(va()), "beta");
        fx.seed("s5", &format!("{SESS}5"), "5", "2026-12-01", Some(vc()));
        fx.seed("s6", &format!("{SESS}6"), "6", "2026-12-01", Some(vd()));
        // 未授权空间（null → default）的 s5/s6 不收
        let got = fx.clusters(0.97, 200, Some(&["beta".to_string()]));
        assert_eq!((got.clusters, got.notes_total, got.with_vector), (vec![vec!["s3".to_string(), "s4".to_string()]], 2usize, 2usize));
        // 空授权集：零簇、不报错
        let got = fx.clusters(0.97, 200, Some(&[]));
        assert_eq!((got.clusters.len(), got.notes_total), (0usize, 0usize));
        // 全量：两簇大小并列，limit=1 只留一簇
        assert_eq!(fx.clusters(0.97, 200, None).clusters.len(), 2);
        assert_eq!(fx.clusters(0.97, 1, None).clusters.len(), 1);
    }

    #[test]
    fn t5_cluster_query_failure_is_an_error() {
        let fx = Fx::new("qf");
        fx.seed("n1", &format!("{SESS}1"), "1", "2026-12-01", Some(va()));
        fx.mem.execute("DROP TABLE memories", []).unwrap();
        let err = stock_dup_clusters_on(&fx.kernel, &fx.mem, 0.97, 50, None).unwrap_err();
        assert!(err.contains("笔记查询失败"), "{err}");
    }

    /// 恰等于阈值算命中；差一点不算。
    #[test]
    fn t5_cluster_threshold_boundary_exact() {
        let fx = Fx::new("bd");
        fx.seed("n1", &format!("{SESS}1"), "1", "2026-12-01", Some(va()));
        fx.seed("n2", &format!("{SESS}2"), "2", "2026-12-01", Some(va()));
        fx.seed("n3", &format!("{SESS}3"), "3", "2026-12-01", Some(vb()));
        assert_eq!(fx.clusters(1.0, 50, None).clusters, vec![vec!["n1", "n2"]]);
        // n1/n2 全同（余弦恰为 1）在 0.995 仍成簇；n3（0.993）不在簇内
        let got = fx.clusters(0.995, 50, None).clusters;
        assert_eq!(got, vec![vec!["n1".to_string(), "n2".to_string()]]);
    }

    /// 同来源、余弦为 1，但标题是同栏目不同期（入库标题带门控前缀）→ 系列守卫拦下，不成簇。
    #[test]
    fn t5_cluster_series_guard_blocks_same_column_different_period() {
        let fx = Fx::new("sg");
        fx.seed_title("n1", "★ 2024-09绘图笔记", &format!("{SESS}1"), Some(va()));
        fx.seed_title("n2", "★ 2025-09绘图与配色", &format!("{SESS}2"), Some(va()));
        fx.seed_title("n3", "· 2024-09绘图笔记", &format!("{SESS}3"), Some(va()));
        // n2（2025-09）被守卫拦下，不与任何一条成簇；n1/n3 剥前缀后标题全等，是同一条的重复，照常成簇
        assert_eq!(fx.clusters(0.97, 50, None).clusters, vec![vec!["n1".to_string(), "n3".to_string()]]);
        assert_eq!(fx.clusters(1.0, 50, None).clusters, vec![vec!["n1".to_string(), "n3".to_string()]]);
        // 对照：不带期号的普通重复照常成簇
        fx.seed_title("n4", "★ 索引判定口径", &format!("{SESS}4"), Some(vb()));
        fx.seed_title("n5", "· 索引判定口径", &format!("{SESS}5"), Some(vb()));
        let got = fx.clusters(1.0, 50, None).clusters;
        assert_eq!(got.len(), 2);
        assert!(got.contains(&vec!["n4".to_string(), "n5".to_string()]), "{got:?}");
        assert!(!got.iter().flatten().any(|id| id == "n2"));
    }

    /// 星形复核：A–B、B–C 各自达标而 A–C 不达标（单链成簇），保留者 A；只有与 A 达标的 B 被取代，
    /// C 留在原地，不取代也不另行成簇。
    #[test]
    fn t5_star_recheck_drops_member_not_close_to_keeper() {
        let fx = Fx::new("star");
        fx.seed("n_a", &format!("{SESS}a"), "正文最长的保留者", "2026-12-01", Some(va()));
        fx.seed("n_b", &format!("{SESS}b"), "短", "2026-12-02", Some(vb()));
        fx.seed("n_c", &format!("{SESS}c"), "短", "2026-12-03", Some(ve()));
        assert_eq!(fx.clusters(0.97, 50, None).clusters, vec![vec!["n_a".to_string(), "n_b".to_string(), "n_c".to_string()]], "前提：单链成簇");
        let mut k = Connection::open(fx.dir.join("kernel.db")).unwrap();
        let dry = merge_stock_dups_run(&mut k, &fx.mp, false, 0.97, 50, None, "r").unwrap();
        assert_eq!(dry["plan"][0]["dropped"], serde_json::json!(["n_c"]), "干跑计划里列出被移出的成员");
        assert_eq!(dry["plan"][0]["supersede"], serde_json::json!(["n_b"]));
        assert!(fx.active("n_b"), "干跑零写入");
        let mut k = Connection::open(fx.dir.join("kernel.db")).unwrap();
        let v = merge_stock_dups_run(&mut k, &fx.mp, true, 0.97, 50, None, "r").unwrap();
        assert_eq!((v["superseded"].as_u64(), v["dropped_unverified"].as_u64(), &v["plan"][0]["supersede"]),
            (Some(1), Some(1), &serde_json::json!(["n_b"])), "{v}");
        // 低-3：计划里列出被移出簇的成员 id（apply 与干跑都带）
        assert_eq!(v["plan"][0]["dropped"], serde_json::json!(["n_c"]));
        assert!(fx.active("n_a") && fx.active("n_c"), "保留者与不达标成员都不动");
        assert_eq!(fx.st("n_b").0, "superseded");
        assert_eq!(fx.count(&fx.mem, "SELECT COUNT(*) FROM memory_meta_ledger"), 4);
    }

    /// 低-2：星形复核在事务内再做一次——计划之后成员的镜像向量变了（不再与保留者达标），
    /// 事务体内跳过该成员并计数，不取代。
    #[test]
    fn t5_star_recheck_repeated_inside_tx() {
        let fx = Fx::new("txre");
        fx.seed("n_a", &format!("{SESS}a"), "正文最长的保留者", "2026-12-01", Some(va()));
        fx.seed("n_b", &format!("{SESS}b"), "短", "2026-12-02", Some(vb()));
        let mut k = Connection::open(fx.dir.join("kernel.db")).unwrap();
        let (plan, _, dropped) = stock_plan_dry(&mut k, &fx.mp, &[vec!["n_a".into(), "n_b".into()]], 0.97).unwrap();
        assert_eq!((plan[0].rest.len(), dropped), (1, 0), "前提：计划里 n_b 待取代");
        // 计划之后、事务之前：n_b 的镜像向量被改走
        let far: Vec<u8> = vc().iter().flat_map(|x| x.to_le_bytes()).collect();
        fx.kernel.execute("UPDATE memories SET vector=? WHERE id='n_b'", [&far]).unwrap();
        let c = with_detail_tx(&mut k, &fx.mp, |tx| stock_apply_body(tx, &plan, "sm_test", "r", 0.97)).unwrap();
        assert_eq!((c.superseded, c.ledger_rows, c.skipped_unverified), (0, 0, 1));
        assert!(fx.active("n_b") && fx.active("n_a"));
        assert_eq!(fx.count(&fx.mem, "SELECT COUNT(*) FROM sqlite_master WHERE name='memory_meta_ledger'"), 0);
        // 标题变了（改成同栏目不同期）同样在事务内被拦下
        fx.kernel.execute("UPDATE memories SET vector=(SELECT vector FROM memories WHERE id='n_a') WHERE id='n_b'", []).unwrap();
        let (plan, _, _) = stock_plan_dry(&mut k, &fx.mp, &[vec!["n_a".into(), "n_b".into()]], 0.97).unwrap();
        assert_eq!(plan[0].rest.len(), 1);
        fx.mem.execute("UPDATE memories SET title=? WHERE id='n_b'", ["★ 2025-09绘图与配色"]).unwrap();
        fx.kernel.execute("UPDATE memories SET title=? WHERE id='n_b'", ["★ 2025-09绘图与配色"]).unwrap();
        fx.mem.execute("UPDATE memories SET title=? WHERE id='n_a'", ["★ 2024-09绘图笔记"]).unwrap();
        let c = with_detail_tx(&mut k, &fx.mp, |tx| stock_apply_body(tx, &plan, "sm_test", "r", 0.97)).unwrap();
        assert_eq!(c.skipped_unverified, 1);
        assert!(fx.active("n_b"));
    }

    /// 星形复核：一条不带期号的笔记作桥，把两条不同期的系列笔记连进同一簇（边各自过守卫）；
    /// 保留者是其中一条系列笔记，另一条与保留者命中系列守卫 → 不被取代。
    #[test]
    fn t5_star_recheck_bridge_cannot_merge_series_notes() {
        let fx = Fx::new("bridge");
        fx.seed_full("s1", "★ 2024-09绘图笔记", &format!("{SESS}1"), "正文最长的系列笔记", "2026-12-01", Some(va()), "default", "unverified", Some(1));
        fx.seed_title("p", "索引判定口径", &format!("{SESS}2"), Some(vb()));
        fx.seed_title("s2", "★ 2025-09绘图与配色", &format!("{SESS}3"), Some(va()));
        // 前提：三条经桥连成一簇（边各自都过余弦与守卫）
        assert_eq!(fx.clusters(0.97, 50, None).clusters.len(), 1);
        let mut k = Connection::open(fx.dir.join("kernel.db")).unwrap();
        let v = merge_stock_dups_run(&mut k, &fx.mp, true, 0.97, 50, None, "r").unwrap();
        assert_eq!((v["keep"].as_str(), v["superseded"].as_u64(), v["dropped_unverified"].as_u64()), (Some("s1"), Some(1), Some(1)), "{v}");
        assert!(fx.active("s1") && fx.active("s2"), "系列笔记不被取代");
        assert_eq!(fx.st("p").0, "superseded", "桥本身与保留者是干净重复");
    }

    /// 保留者在计划与事务之间被彻底删除 → 整簇跳过并计数，不留半成品、不整批报错。
    #[test]
    fn t5_merge_keeper_deleted_in_tx_skips_whole_cluster() {
        let fx = Fx::new("kd");
        fx.seed("n1", &format!("{SESS}1"), "正文最长的那一条", "2026-12-01", Some(va()));
        fx.seed("n2", &format!("{SESS}2"), "短", "2026-12-02", Some(vb()));
        let mut k = Connection::open(fx.dir.join("kernel.db")).unwrap();
        let (plan, _, _) = stock_plan_dry(&mut k, &fx.mp, &[vec!["n1".into(), "n2".into()]], 0.97).unwrap();
        assert_eq!(plan[0].keep.id, "n1");
        fx.mem.execute("DELETE FROM memories WHERE id='n1'", []).unwrap();
        let c = with_detail_tx(&mut k, &fx.mp, |tx| stock_apply_body(tx, &plan, "sm_test", "r", 0.97)).unwrap();
        assert_eq!((c.superseded, c.ledger_rows, c.skipped_keeper_inactive), (0, 0, 1));
        assert!(fx.active("n2"));
        assert_eq!(fx.count(&fx.mem, "SELECT COUNT(*) FROM sqlite_master WHERE name='memory_meta_ledger'"), 0);
    }

    /// 符合条件的笔记不足两条时没有簇，但有向量的条数照实计。
    #[test]
    fn t5_cluster_single_note_counts_vector() {
        let fx = Fx::new("one");
        fx.seed("n1", &format!("{SESS}1"), "1", "2026-12-01", Some(va()));
        let got = fx.clusters(0.97, 50, None);
        assert!(got.clusters.is_empty());
        assert_eq!((got.notes_total, got.with_vector), (1usize, 1usize));
        let mut k = Connection::open(fx.dir.join("kernel.db")).unwrap();
        let v = merge_stock_dups_run(&mut k, &fx.mp, true, 0.97, 50, None, "r").unwrap();
        assert_eq!((v["notes_total"].as_u64(), v["with_vector"].as_u64(), v["superseded"].as_u64()), (Some(1), Some(1), Some(0)), "{v}");
    }

    #[test]
    fn t5_merge_dry_run_zero_writes() {
        let fx = Fx::new("dry");
        fx.seed("n1", &format!("{SESS}1"), "正文最长的那一条", "2026-12-02", Some(va()));
        fx.seed("n2", &format!("{SESS}2"), "短", "2026-12-01", Some(vb()));
        let mut k = Connection::open(fx.dir.join("kernel.db")).unwrap();
        let v = merge_stock_dups_on(&mut k, &fx.mp, &[vec!["n1".into(), "n2".into()]], false, "干跑").unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["apply"], false);
        assert_eq!(v["plan"][0]["keep"], "n1");
        assert_eq!(v["plan"][0]["supersede"], serde_json::json!(["n2"]));
        assert!(v["batch_id"].is_null());
        assert!(fx.active("n1") && fx.active("n2"));
        assert_eq!(fx.count(&fx.mem, "SELECT COUNT(*) FROM sqlite_master WHERE name='memory_meta_ledger'"), 0);
        assert_eq!(fx.count(&fx.mem, "SELECT COUNT(*) FROM audit_log"), 0);
        assert_eq!(fx.count(&fx.kernel, "SELECT COUNT(*) FROM sqlite_master WHERE name='distill_ledger'"), 0);
        assert_eq!(fx.count(&fx.kernel, "SELECT COUNT(*) FROM outbox"), 0);
    }

    #[test]
    fn t5_merge_apply_marks_superseded_both_dbs_ledger_and_distill_ledger() {
        let fx = Fx::new("ap");
        // 三条成簇；n2 独占文件 b，n1/n3 同文件 a（保留者 n1 仍活跃，a 不落提炼账本）
        fx.seed("n1", &format!("{SESS}a"), "正文最长的那一条", "2026-12-03", Some(va()));
        fx.seed("n2", "lib-distill:2026-12-08-session-b", "短乙", "2026-12-01", Some(vb()));
        fx.seed("n3", &format!("{SESS}a"), "短丙", "2026-12-02", Some(vb()));
        let clusters = vec![vec!["n1".to_string(), "n2".to_string(), "n3".to_string()]];
        let mut k = Connection::open(fx.dir.join("kernel.db")).unwrap();
        let v = merge_stock_dups_on(&mut k, &fx.mp, &clusters, true, "存量合并演练").unwrap();
        let bid = v["batch_id"].as_str().unwrap().to_string();
        assert!(bid.starts_with("sm_"), "{bid}");
        assert_eq!((v["superseded"].as_u64(), v["ledger_rows"].as_u64(), v["files_ledgered"].as_u64(),
                    v["skipped_keeper_inactive"].as_u64()), (Some(2), Some(8), Some(1), Some(0)), "{v}");
        assert!(fx.active("n1"), "保留者不变");
        for id in ["n2", "n3"] {
            assert_eq!(fx.st(id), ("superseded".into(), "0".into(), "n1".into(), "replaces".into(), "superseded".into()), "{id}");
            assert_eq!(fx.count(&fx.kernel, &format!("SELECT rev FROM memories WHERE id='{id}'")), 3, "不递增 rev");
        }
        // 账本：每个被改字段一行，旧值全量留
        let rows: Vec<(String, String, Option<String>, String)> = {
            let mut st = fx.mem.prepare("SELECT mem_id,field,old_value,new_value FROM memory_meta_ledger WHERE batch_id=? ORDER BY mem_id,rowid").unwrap();
            st.query_map([&bid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap().collect::<Result<_, _>>().unwrap()
        };
        assert_eq!(rows.len(), 8);
        assert!(rows.contains(&("n2".into(), "status".to_string(), Some("active".into()), "superseded".into())));
        assert!(rows.contains(&("n2".into(), "is_latest".to_string(), Some("1".into()), "0".into())));
        // 原本为空的文本列如实记 ''（不滤成 NULL）
        assert!(rows.contains(&("n2".into(), "supersedes".to_string(), Some("".into()), "n1".into())));
        assert!(rows.contains(&("n2".into(), "relation".to_string(), Some("".into()), "replaces".into())));
        assert_eq!(fx.count(&fx.mem, "SELECT COUNT(*) FROM memory_meta_ledger WHERE reason='存量合并演练'"), 8);
        // 提炼账本：b 的提炼笔记全部被取代 → 落行（sig 取当前值）；a 仍有活跃笔记 → 不落
        let (file, sig, fails): (String, String, i64) = fx.kernel.query_row(
            "SELECT file,sig,fails FROM distill_ledger WHERE file='2026-12-08-session-b'", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!((file.as_str(), sig.as_str(), fails), ("2026-12-08-session-b", "1:1:1", 0));
        assert_eq!(fx.count(&fx.kernel, "SELECT COUNT(*) FROM distill_ledger"), 1);
        // 不发 outbox；审计一行（只有计数）
        assert_eq!(fx.count(&fx.kernel, "SELECT COUNT(*) FROM outbox"), 0);
        let d: String = fx.mem.query_row("SELECT details FROM audit_log WHERE action='apply' AND user='stock_merge' AND target_id=?", [&bid], |r| r.get(0)).unwrap();
        let d: serde_json::Value = serde_json::from_str(&d).unwrap();
        assert_eq!((d["clusters"].as_u64(), d["superseded"].as_u64(), d["files_ledgered"].as_u64()), (Some(1), Some(2), Some(1)));
        assert_eq!(fx.count(&fx.mem, "SELECT COUNT(*) FROM audit_log"), 1);
    }

    #[test]
    fn t5_merge_keeper_is_longest_then_earliest_and_skips_inactive() {
        let fx = Fx::new("kp");
        fx.seed("n1", &format!("{SESS}1"), "四字正文", "2026-12-05", Some(vb()));
        fx.seed("n2", &format!("{SESS}2"), "短", "2026-12-01", Some(vb()));
        fx.seed("n3", &format!("{SESS}3"), "四字正文", "2026-12-03", Some(va()));  // 与 n1 等长但更早 → 留 n3
        fx.seed("n4", &format!("{SESS}4"), "很长很长很长的正文", "2026-12-01", Some(vb()));
        fx.mem.execute("UPDATE memories SET status='archived' WHERE id='n4'", []).unwrap();
        let clusters = vec![vec!["n1".to_string(), "n2".to_string(), "n3".to_string(), "n4".to_string()]];
        let mut k = Connection::open(fx.dir.join("kernel.db")).unwrap();
        let v = merge_stock_dups_on(&mut k, &fx.mp, &clusters, true, "r").unwrap();
        assert_eq!((v["keep"].as_str(), v["superseded"].as_u64(), v["skipped_inactive"].as_u64()),
            (Some("n3"), Some(2), Some(1)), "{v}");
        assert!(fx.active("n3"));
        assert_eq!(fx.st("n1").0, "superseded");
        assert_eq!(fx.st("n1").2, "n3");
        assert_eq!(fx.st("n4").0, "archived", "非活跃的不动");
        assert_eq!(fx.st("n4").4, "active", "非活跃的镜像也不动");
        // 空簇清单 apply：不建账本、不写审计
        let v = merge_stock_dups_on(&mut k, &fx.mp, &[], true, "r").unwrap();
        assert_eq!(v["superseded"], 0);
        assert_eq!(fx.count(&fx.mem, "SELECT COUNT(*) FROM sqlite_master WHERE name='memory_meta_ledger'"), 1);
        assert_eq!(fx.count(&fx.mem, "SELECT COUNT(*) FROM audit_log"), 1);
    }

    /// 人工确认过的笔记不会被一条更长的未确认笔记取代：先看 claim_status，再看正文长度。
    #[test]
    fn t5_merge_keeper_prefers_confirmed_claim_over_length() {
        let fx = Fx::new("kc");
        fx.seed_full("n1", "n1", &format!("{SESS}1"), "很长很长很长很长的未确认正文", "2026-12-01", Some(va()), "default", "unverified", Some(1));
        fx.seed_full("n2", "n2", &format!("{SESS}2"), "短的已确认", "2026-12-05", Some(vb()), "default", "asserted", Some(1));
        fx.seed_full("n3", "n3", &format!("{SESS}3"), "次长的已印证正文", "2026-12-03", Some(vb()), "default", "corroborated", Some(1));
        fx.seed_full("n4", "n4", &format!("{SESS}4"), "很长很长很长很长的无状态正文", "2026-12-02", Some(vb()), "default", "", Some(1));
        let clusters = vec![vec!["n1".to_string(), "n2".to_string(), "n3".to_string(), "n4".to_string()]];
        let mut k = Connection::open(fx.dir.join("kernel.db")).unwrap();
        // 已确认的两条里留正文长的 n3；n2 虽然也人工确认，但按口径仍会被取代（只看长度与时间）
        let v = merge_stock_dups_on(&mut k, &fx.mp, &clusters, true, "r").unwrap();
        assert_eq!(v["keep"], "n3", "{v}");
        for id in ["n1", "n2", "n4"] {
            assert_eq!(fx.st(id).0, "superseded", "{id}");
        }
        assert!(fx.active("n3"));
    }

    /// 保留者在计划与事务之间失效（被归档）→ 事务内复查，整簇跳过并计数。
    #[test]
    fn t5_merge_keeper_inactive_in_tx_skips_whole_cluster() {
        let fx = Fx::new("ki");
        fx.seed("n1", &format!("{SESS}1"), "正文最长的那一条", "2026-12-01", Some(va()));
        fx.seed("n2", &format!("{SESS}2"), "短", "2026-12-02", Some(vb()));
        fx.seed("n3", &format!("{SESS}3"), "短丙", "2026-12-03", Some(vb()));
        let mut k = Connection::open(fx.dir.join("kernel.db")).unwrap();
        let (plan, _, _) = stock_plan_dry(&mut k, &fx.mp, &[vec!["n1".into(), "n2".into(), "n3".into()]], 0.97).unwrap();
        assert_eq!(plan[0].keep.id, "n1");
        // 计划之后、事务之前：保留者被归档
        fx.mem.execute("UPDATE memories SET status='archived' WHERE id='n1'", []).unwrap();
        let c = with_detail_tx(&mut k, &fx.mp, |tx| stock_apply_body(tx, &plan, "sm_test", "r", 0.97)).unwrap();
        assert_eq!((c.superseded, c.ledger_rows, c.files_ledgered, c.skipped_inactive, c.skipped_keeper_inactive),
            (0, 0, 0, 0, 2));
        assert_eq!(fx.st("n1").0, "archived");
        assert!(fx.active("n2") && fx.active("n3"), "整簇不动");
        assert_eq!(fx.count(&fx.mem, "SELECT COUNT(*) FROM sqlite_master WHERE name='memory_meta_ledger'"), 0);
        assert_eq!(fx.count(&fx.kernel, "SELECT COUNT(*) FROM sqlite_master WHERE name='distill_ledger'"), 0);
    }

    #[test]
    fn t5_rollback_restores_both_dbs_and_is_conditional() {
        let fx = Fx::new("rb");
        fx.seed("n1", &format!("{SESS}1"), "正文最长的那一条", "2026-12-02", Some(va()));
        fx.seed("n2", &format!("{SESS}2"), "短", "2026-12-01", Some(vb()));
        fx.seed("n3", &format!("{SESS}3"), "短丙", "2026-12-03", Some(vb()));
        let clusters = vec![vec!["n1".to_string(), "n2".to_string(), "n3".to_string()]];
        let mut k = Connection::open(fx.dir.join("kernel.db")).unwrap();
        let bid = merge_stock_dups_on(&mut k, &fx.mp, &clusters, true, "r").unwrap()["batch_id"]
            .as_str().unwrap().to_string();
        assert!(!fx.active("n2") && !fx.active("n3"));
        // 期间 n2 的 status 被别处改走：整条笔记跳过（4 行都不回滚），镜像也不动
        fx.mem.execute("UPDATE memories SET status='archived' WHERE id='n2'", []).unwrap();
        let v = rollback_stock_merge_on(&mut k, &fx.mp, &bid).unwrap();
        assert_eq!((v["rolled_back"].as_u64(), v["skipped_changed"].as_u64(), v["skipped_deleted"].as_u64()),
            (Some(4), Some(4), Some(0)), "{v}");
        assert!(fx.active("n3"), "n3 两库复原");
        assert_eq!(fx.st("n2"), ("archived".into(), "0".into(), "n1".into(), "replaces".into(), "superseded".into()));
        assert_eq!(fx.count(&fx.mem, "SELECT COUNT(*) FROM memory_meta_ledger WHERE rolled_back_at=''"), 4);
        assert!(fx.active("n1"));
        // 再回滚一次：n2 的行仍未回滚，现值依旧不等 → 全部跳过
        let v = rollback_stock_merge_on(&mut k, &fx.mp, &bid).unwrap();
        assert_eq!((v["rolled_back"].as_u64(), v["skipped_changed"].as_u64()), (Some(0), Some(4)));
        assert_eq!(fx.count(&fx.mem, "SELECT COUNT(*) FROM audit_log WHERE action='rollback'"), 2);
        // 提炼账本行不动
        assert_eq!(fx.count(&fx.kernel, "SELECT COUNT(*) FROM distill_ledger"), 2);
    }

    /// 回滚不写 NULL 到文本列；整数列 is_latest 原值为 NULL 时如实记 NULL、回滚写回 NULL。
    #[test]
    fn t5_rollback_restores_empty_as_empty_and_null_is_latest_as_null() {
        let fx = Fx::new("rn");
        fx.seed("n1", &format!("{SESS}1"), "正文最长的那一条", "2026-12-02", Some(va()));
        fx.seed_full("n2", "n2", &format!("{SESS}2"), "短", "2026-12-01", Some(vb()), "default", "unverified", None);
        let clusters = vec![vec!["n1".to_string(), "n2".to_string()]];
        let mut k = Connection::open(fx.dir.join("kernel.db")).unwrap();
        let bid = merge_stock_dups_on(&mut k, &fx.mp, &clusters, true, "r").unwrap()["batch_id"]
            .as_str().unwrap().to_string();
        let old: Option<String> = fx.mem.query_row("SELECT old_value FROM memory_meta_ledger WHERE batch_id=? AND mem_id='n2' AND field='is_latest'",
            [&bid], |r| r.get(0)).unwrap();
        assert_eq!(old, None, "账本如实区分原值是 NULL");
        assert_eq!(fx.st("n2").1, "0");
        let v = rollback_stock_merge_on(&mut k, &fx.mp, &bid).unwrap();
        assert_eq!(v["rolled_back"], 4, "{v}");
        assert_eq!(fx.st("n2"), ("active".into(), "NULL".into(), "".into(), "".into(), "active".into()));
        let nulls: i64 = fx.count(&fx.mem, "SELECT (supersedes IS NULL)+(relation IS NULL) FROM memories WHERE id='n2'");
        assert_eq!(nulls, 0, "文本列回滚写回空串而非 NULL");
    }

    /// 回滚遇到已被彻底删除的笔记：不整批报错，该笔记的账本行标记后继续，其余照常回滚。
    #[test]
    fn t5_rollback_tolerates_deleted_note() {
        let fx = Fx::new("rd");
        fx.seed("n1", &format!("{SESS}1"), "正文最长的那一条", "2026-12-03", Some(va()));
        fx.seed("n2", &format!("{SESS}2"), "短", "2026-12-01", Some(vb()));
        fx.seed("n3", &format!("{SESS}3"), "短丙", "2026-12-02", Some(vb()));
        let clusters = vec![vec!["n1".to_string(), "n2".to_string(), "n3".to_string()]];
        let mut k = Connection::open(fx.dir.join("kernel.db")).unwrap();
        let bid = merge_stock_dups_on(&mut k, &fx.mp, &clusters, true, "r").unwrap()["batch_id"]
            .as_str().unwrap().to_string();
        fx.mem.execute("DELETE FROM memories WHERE id='n3'", []).unwrap();
        let v = rollback_stock_merge_on(&mut k, &fx.mp, &bid).unwrap();
        assert_eq!((v["rolled_back"].as_u64(), v["skipped_deleted"].as_u64()), (Some(4), Some(4)), "{v}");
        assert!(fx.active("n2"));
        assert_eq!(fx.count(&fx.mem, "SELECT COUNT(*) FROM memory_meta_ledger WHERE rolled_back_at=''"), 0);
        let mirror: String = fx.kernel.query_row("SELECT status FROM memories WHERE id='n3'", [], |r| r.get(0)).unwrap();
        assert_eq!(mirror, "superseded", "已删除的笔记镜像不动");
    }

    #[test]
    fn t5_rollback_bad_input() {
        let fx = Fx::new("rbi");
        let mut k = Connection::open(fx.dir.join("kernel.db")).unwrap();
        assert!(rollback_stock_merge_on(&mut k, &fx.mp, "  ").is_err());
        assert!(rollback_stock_merge_on(&mut k, &fx.mp, "sm_nope").is_err());
        assert_eq!(fx.count(&fx.mem, "SELECT COUNT(*) FROM audit_log"), 0);
    }

    /// 接口核心端到端：分簇 → 合并；授权集只收授权空间；limit 按簇数生效。
    #[test]
    fn t5_run_end_to_end_scope_and_limit() {
        let fx = Fx::new("run");
        fx.seed_sp("a1", &format!("{SESS}a1"), "甲一一", "2026-12-01", Some(va()), "alpha");
        fx.seed_sp("a2", &format!("{SESS}a2"), "甲", "2026-12-02", Some(va()), "alpha");
        fx.seed_sp("a3", &format!("{SESS}a3"), "乙", "2026-12-01", Some(vc()), "alpha");
        fx.seed_sp("a4", &format!("{SESS}a4"), "乙", "2026-12-02", Some(vd()), "alpha");
        fx.seed("b1", &format!("{COMMIT}b1"), "丙", "2026-12-01", Some(va()));  // 另一种来源类别，自成一簇
        fx.seed("b2", &format!("{COMMIT}b2"), "丙", "2026-12-02", Some(va()));
        let mut k = Connection::open(fx.dir.join("kernel.db")).unwrap();
        // 只授权 alpha、只要 1 簇：beta 的重复不碰，alpha 只落一簇
        let v = merge_stock_dups_run(&mut k, &fx.mp, true, 0.97, 1, Some(&["alpha".to_string()]), "r").unwrap();
        assert_eq!((v["clusters"].as_u64(), v["superseded"].as_u64(), v["notes_total"].as_u64(), v["with_vector"].as_u64(),
                    v["files_ledgered"].as_u64()), (Some(1), Some(1), Some(4), Some(4), Some(1)), "{v}");
        assert!(fx.active("a1"));
        assert_eq!(fx.st("a2").0, "superseded");
        assert!(fx.active("a3") && fx.active("a4") && fx.active("b1") && fx.active("b2"));
        // 干跑：零写入
        let v = merge_stock_dups_run(&mut k, &fx.mp, false, 0.97, 50, None, "r").unwrap();
        assert_eq!((v["clusters"].as_u64(), v["superseded"].as_u64(), v["notes_total"].as_u64()), (Some(2), Some(2), Some(5)), "{v}");  // a2 已被上一轮取代，不再计入
        assert!(fx.active("b1") && fx.active("b2"));
        assert_eq!(fx.count(&fx.mem, "SELECT COUNT(*) FROM audit_log"), 1);
        // 全量 apply：余下两簇都落
        let v = merge_stock_dups_run(&mut k, &fx.mp, true, 0.97, 50, None, "r").unwrap();
        assert_eq!((v["clusters"].as_u64(), v["superseded"].as_u64()), (Some(2), Some(2)), "{v}");
        assert_eq!(fx.st("b2").0, "superseded");  // 等长取创建最早：留 b1
        assert_eq!(fx.st("a4").0, "superseded");  // a3 更长，留 a3
    }

    #[test]
    fn t5_pure_parse_bodies() {
        // merge_dups：缺省干跑；threshold 钳 0.94–1.0；limit 钳 1–50
        assert_eq!(parse_merge_dups_body(&serde_json::json!({})).unwrap(), (false, 0.97, 50));
        assert_eq!(parse_merge_dups_body(&serde_json::json!({"apply": true, "threshold": 0.5, "limit": 9999})).unwrap(), (true, 0.94, 50));
        assert_eq!(parse_merge_dups_body(&serde_json::json!({"threshold": 2, "limit": 0})).unwrap(), (false, 1.0, 1));
        assert_eq!(parse_merge_dups_body(&serde_json::json!({"threshold": 0.95})).unwrap().1, 0.95);
        for bad in [serde_json::json!({"apply": "yes"}), serde_json::json!({"threshold": "x"}),
                    serde_json::json!({"limit": -1}), serde_json::json!({"limit": 1.5})] {
            assert!(parse_merge_dups_body(&bad).is_err(), "{bad}");
        }
        // 回滚：batch_id 必须是非空字符串
        assert_eq!(parse_batch_id(&serde_json::json!({"batch_id": " sm_abc "})).unwrap(), "sm_abc");
        assert!(parse_batch_id(&serde_json::json!({})).is_err());
        assert!(parse_batch_id(&serde_json::json!({"batch_id": 123})).is_err());
        // meta_update：转成 update_memory_meta_on 的入参形态
        let body = serde_json::json!({"batch": [{"id": "m1", "fields": [{"name": "type", "old": "note", "new": "fact"}]},
            {"id": "m2", "fields": [{"name": "importance", "old": "0.5", "new": "0.7"}]}]});
        let (batch, reason) = parse_meta_update_body(&body).unwrap();
        assert_eq!(reason, "api:meta_update");
        assert_eq!(batch.len(), 2);
        assert_eq!(batch[0].0, "m1");
        assert_eq!(batch[0].1, vec![MetaField { name: "type", old: Some("note".into()), new: "fact".into() }]);
        assert_eq!(batch[1].1[0].old, Some("0.5".into()));
        // T3 第二轮返修起：importance 的旧值为空一律拒绝（回滚不能把空值写回数值列）
        assert!(parse_meta_update_body(&serde_json::json!({"batch": [{"id": "m2", "fields": [
            {"name": "importance", "old": null, "new": "0.7"}]}]})).is_err(), "importance 旧值为空被拒");
        assert_eq!(parse_meta_update_body(&serde_json::json!({"batch": [{"id": "m1", "fields": [{"name": "type", "new": "fact"}]}], "reason": " 人工改类型 "})).unwrap().1, "人工改类型");
        assert!(parse_meta_update_body(&serde_json::json!({"batch": []})).is_err(), "空批拒绝");
        for bad in [serde_json::json!({}), serde_json::json!({"batch": "x"}),
                    serde_json::json!({"batch": [{"id": "m1", "fields": [{"name": "status", "new": "x"}]}]}),
                    serde_json::json!({"batch": [{"id": "m1", "fields": [{"name": "type", "old": "a"}]}]}),
                    serde_json::json!({"batch": [{"id": "m1", "fields": []}]}),
                    serde_json::json!({"batch": [{"id": "", "fields": [{"name": "type", "new": "fact"}]}]}),
                    serde_json::json!({"batch": [{"id": "m1", "fields": [{"name": "type", "new": ""}]}]})] {
            assert!(parse_meta_update_body(&bad).is_err(), "{bad}");
        }
        let mut many = serde_json::json!({"batch": []});
        for i in 0..51 {
            many["batch"].as_array_mut().unwrap().push(serde_json::json!({"id": format!("m{i}"), "fields": [{"name": "type", "new": "fact"}]}));
        }
        assert!(parse_meta_update_body(&many).is_err());
    }

    #[test]
    fn t5_pure_respond_maps_ok_err_bad_and_forbidden() {
        let ok = t5_respond(Ok(serde_json::json!({"ok": true})));
        assert_eq!(ok.status(), axum::http::StatusCode::OK);
        let err = t5_respond(Err("挂载真相源失败".to_string()));
        assert_eq!(err.status(), axum::http::StatusCode::CONFLICT);
        assert_eq!(t5_bad("apply 须为布尔".to_string()).status(), axum::http::StatusCode::BAD_REQUEST);
        let forbid = t5_forbidden();
        assert_eq!(forbid.status(), axum::http::StatusCode::FORBIDDEN);
    }

    /// 四条路由都不进身份密钥白名单（auth:identity_api_allowed）。
    #[test]
    fn t5_routes_not_in_identity_whitelist() {
        use axum::http::Method;
        for path in ["/api/v2/memories/merge_dups", "/api/v2/memories/merge_dups_rollback",
                     "/api/v2/memories/meta_update", "/api/v2/memories/meta_rollback"] {
            assert!(!crate::auth::identity_api_allowed(&Method::POST, path), "{path} 不得对身份密钥开放");
        }
    }

    /// 合成估时：5000 条同来源 1024 维随机向量 + 其中 100 条两两近重复（贴合演练参考集的规模）。
    #[test]
    fn t5_cluster_synthetic_timing() {
        let fx = Fx::new("perf");
        let mut rng: u64 = 0x9E3779B97F4A7C15;
        let mut rand = move || { rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17; ((rng >> 11) as f64 / (1u64 << 53) as f64) as f32 - 0.5 };
        let n = 5000;
        for i in 0..n {
            let v: Vec<f32> = (0..1024).map(|_| rand()).collect();
            let src = if i < 100 { format!("{SESS}dup{}", i / 2) } else { format!("{SESS}r{i}") };
            fx.seed(&format!("p{i}"), &src, "x", "2026-12-01", Some(v));
        }
        // 前 100 条两两近重复
        let mut st = fx.kernel.prepare("SELECT vector FROM memories WHERE id=?").unwrap();
        let base: Vec<Vec<f32>> = (0..50).map(|i| {
            let b: Vec<u8> = st.query_row([format!("p{i}")], |r| r.get(0)).unwrap();
            crate::obs::blob_to_vec(&b)
        }).collect();
        for i in 0..50 {
            let v: Vec<f32> = base[i].iter().map(|x| x + 0.01).collect();
            let blob: Vec<u8> = v.iter().flat_map(|x| x.to_le_bytes()).collect();
            fx.kernel.execute("UPDATE memories SET vector=? WHERE id=?", rusqlite::params![blob, format!("p{}", i + 50)]).unwrap();
        }
        let t = std::time::Instant::now();
        let got = fx.clusters(0.97, 50, None);
        let ms = t.elapsed().as_millis();
        let notes: usize = got.clusters.iter().map(|c| c.len()).sum();
        eprintln!("T5 分簇合成耗时：{n} 条（{} 对）→ {ms} ms，簇 {} 个（limit 50）", n * (n - 1) / 2, got.clusters.len());
        assert_eq!((got.clusters.len(), notes), (50, 100));
        assert!(ms < 60_000, "耗时 {ms} ms");
    }
}

#[cfg(test)]
mod e3_scope_and_trust_tests {
    use super::*;

    fn lock() -> std::sync::MutexGuard<'static, ()> {
        crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn days_ago(n: i64) -> String {
        (chrono::Utc::now() - chrono::Duration::days(n)).to_rfc3339()
    }

    fn setup_mem_db(with_scope: bool) -> Connection {
        let dir = std::env::temp_dir().join(format!("st_e3_{}", &crate::uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        let c = Connection::open(dir.join("memory.db")).unwrap();
        let scope_ddl = if with_scope { ", scope TEXT NOT NULL DEFAULT ''" } else { "" };
        c.execute_batch(&format!(
            "CREATE TABLE flags(id TEXT PRIMARY KEY, kind TEXT, mem_ids TEXT, reason TEXT,
               status TEXT, created_at TEXT, expires_at TEXT, deferred_until TEXT DEFAULT '');
             CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT DEFAULT '', content TEXT DEFAULT '',
               type TEXT DEFAULT 'fact', importance REAL DEFAULT 0.5, labels TEXT DEFAULT '',
               source_ref TEXT DEFAULT '', created_at TEXT DEFAULT '', status TEXT DEFAULT 'active',
               owner TEXT DEFAULT 'shared', claim_status TEXT DEFAULT 'asserted',
               source_grounding TEXT DEFAULT '', space_id TEXT DEFAULT 'default',
               rev INTEGER DEFAULT 1, supersedes TEXT DEFAULT '', is_latest INTEGER DEFAULT 1,
               relation TEXT DEFAULT '', updated_at TEXT DEFAULT ''{scope_ddl});
             CREATE TABLE links(src TEXT, dst TEXT, relation TEXT, status TEXT DEFAULT 'active');
             CREATE TABLE crystals(id TEXT PRIMARY KEY, title TEXT DEFAULT '', mem_ids TEXT DEFAULT '[]', archived INTEGER DEFAULT 0);
             CREATE TABLE audit_log(ts TEXT, user TEXT, action TEXT, target_id TEXT, details TEXT);"
        )).unwrap();
        c
    }

    #[test]
    fn scope_normalization_and_disjoint_rules() {
        assert_eq!(normalize_scope("  CoDe\n "), "code");
        assert_eq!(normalize_scope(""), "");
        assert!(!scopes_disjoint("", "code"), "global(空) 与 scoped 仍判潜在冲突");
        assert!(!scopes_disjoint("chat", "CHAT"), "同 scope 不相交为 false");
        assert!(scopes_disjoint("chat", "code"), "不同显式 scope 允许并存");
    }

    #[test]
    fn restricted_source_classification() {
        for s in [
            "https://example.com/post",
            "HTTP://x.test/a",
            "web:news/1",
            "url:https://a.b",
            "import:clipping.md",
            "external:doc",
            "external/feed.json",
            "nmem://legacy/01",
            "lib-distill:https://remote.example/a.md",
        ] {
            assert!(is_restricted_source(s), "应识别受限来源: {s}");
        }
        for s in [
            "",
            "session:codex:abc",
            "corpus/inbox/2026-12-17-codex-session-a.md#message-1",
            "lib-distill:notes/redis.md",
            "agent-run:r1",
        ] {
            assert!(!is_restricted_source(s), "不应误判标准/本地来源: {s}");
        }
    }

    #[test]
    fn contradiction_detection_respects_scope_and_tolerates_legacy_schema() {
        let _g = lock();
        let c = setup_mem_db(true);
        c.execute("INSERT INTO memories(id,title,type,scope) VALUES('p1','偏好简短','preference','chat')", []).unwrap();
        c.execute("INSERT INTO memories(id,title,type,scope) VALUES('p2','偏好详细','preference','code')", []).unwrap();
        c.execute("INSERT INTO links(src,dst,relation,status) VALUES('p1','p2','contradicts','active')", []).unwrap();

        let res1 = review_detect_core(&c).unwrap();
        assert_eq!(res1["contradiction"], 0, "chat 与 code 作用域不相交，不生成矛盾票");

        c.execute("INSERT INTO memories(id,title,type,scope) VALUES('p3','偏好纯文本','preference','code')", []).unwrap();
        c.execute("INSERT INTO links(src,dst,relation,status) VALUES('p2','p3','contradicts','active')", []).unwrap();
        let res2 = review_detect_core(&c).unwrap();
        assert_eq!(res2["contradiction"], 1, "同 scope=code 的矛盾对必须照常入旗");

        c.execute("INSERT INTO memories(id,title,type,scope) VALUES('p4','全局默认详细','preference','')", []).unwrap();
        c.execute("INSERT INTO links(src,dst,relation,status) VALUES('p1','p4','challenges','active')", []).unwrap();
        let res3 = review_detect_core(&c).unwrap();
        assert_eq!(res3["contradiction"], 1, "global(空) 与 scoped 之间的冲突仍须入旗");

        // 精简夹具缺 scope 列时不报错、按全局检测
        let legacy = setup_mem_db(false);
        legacy.execute("INSERT INTO memories(id,title,type) VALUES('l1','甲','preference')", []).unwrap();
        legacy.execute("INSERT INTO memories(id,title,type) VALUES('l2','乙','preference')", []).unwrap();
        legacy.execute("INSERT INTO links(src,dst,relation,status) VALUES('l1','l2','contradicts','active')", []).unwrap();
        let res4 = review_detect_core(&legacy).unwrap();
        assert_eq!(res4["contradiction"], 1);
    }

    #[test]
    fn review_auto_protects_asserted_preference_and_decision() {
        let _g = lock();
        let c = setup_mem_db(true);
        let old = days_ago(20);
        let flag_old = days_ago(10);
        c.execute(
            "INSERT INTO memories(id,title,type,claim_status,source_ref,created_at,status) VALUES
             ('pref_a','回答要精简','preference','asserted','','2026-10-01T00:00:00Z','active'),
             ('dec_a','主库走 PostgreSQL','decision','asserted','','2026-10-02T00:00:00Z','active'),
             ('fact_u','临时事实','fact','unverified','https://ext.example/a',?,'active'),
             ('ext_pref','外网偏好覆盖','preference','unverified','https://ext.example/p','2026-12-01T00:00:00Z','active')",
            [&old],
        ).unwrap();
        c.execute(
            "INSERT INTO flags(id,kind,mem_ids,reason,status,created_at,expires_at) VALUES
             ('f_pref','feedback_conflict','[\"pref_a\"]','自动反馈冲突','open',?,''),
             ('f_dec','outdated','[\"dec_a\"]','连续无用','open',?,''),
             ('f_fact','feedback_conflict','[\"fact_u\"]','普通事实无用','open',?, '')",
            [&flag_old, &flag_old, &flag_old],
        ).unwrap();

        let r = review_auto_run(false, false).unwrap();
        let acted = r["acted"].as_array().unwrap();
        assert_eq!(acted.len(), 1, "仅普通未证实 fact 允许自动 mark_outdated: {r}");
        assert_eq!(acted[0]["flag"], "f_fact");

        let skipped = r["skipped"].as_array().unwrap();
        assert_eq!(skipped.len(), 2, "asserted preference/decision 均被防覆盖守卫拦截: {r}");
        assert!(skipped.iter().all(|s| s["why"] == "protected_asserted_guard"));

        let st_pref: String = c.query_row("SELECT status FROM memories WHERE id='pref_a'", [], |r| r.get(0)).unwrap();
        let st_dec: String = c.query_row("SELECT status FROM memories WHERE id='dec_a'", [], |r| r.get(0)).unwrap();
        let fl_pref: String = c.query_row("SELECT status FROM flags WHERE id='f_pref'", [], |r| r.get(0)).unwrap();
        assert_eq!((st_pref.as_str(), st_dec.as_str(), fl_pref.as_str()), ("active", "active", "open"));

        // duplicate keep_newer：外链/unverified 新记忆不可自动覆盖 asserted preference
        let dup_guard = review_auto_protected_guard(&c, "keep_newer", &["pref_a".into(), "ext_pref".into()]);
        assert!(dup_guard.is_some(), "外部/unverified 竞品不得自动覆盖 asserted preference");
        // 普通 fact 之间允许
        let fact_guard = review_auto_protected_guard(&c, "keep_newer", &["fact_u".into(), "ext_pref".into()]);
        assert!(fact_guard.is_none());
    }
}
