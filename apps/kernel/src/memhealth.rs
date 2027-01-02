//! 结构拆分（大文件治理）：自 queue.rs 按域迁出——纯结构搬移零行为变化
//!
use crate::*;
// M1告警清理：queue:* 直连 glob 判 unused——同名项均经根部
// crate:* glob 解析，直连行冗余删除（kg_conn 为本文件 866 行自有定义）。
use rusqlite::Connection;
/// follow_up 到期 → 联想上下文 + LLM 跟进草稿入 pending（人工审）→ 成功清 follow_up_at+审计。
/// LLM 失败不清 follow_up_at（下轮重试）；单轮上限 5 条控配额。
pub(crate) fn due_followups_native() -> Result<serde_json::Value, String> {
    let mconn = Connection::open(data_file("memory.db")).map_err(|e| e.to_string())?;
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    // 每轮条数三层可配（ST_FOLLOWUP_PER_ROUND > config followup_per_round > 5）——
    // /E2 并行票跨文件缺口，收口补齐（agent.rs per_round_config 复用）
    let followup_cap = crate::agent::per_round_config("ST_FOLLOWUP_PER_ROUND", "followup_per_round", 5);
    let due: Vec<(String, String, String)> = mconn.prepare(
            "SELECT id, COALESCE(title,''), COALESCE(content,'') FROM memories \
             WHERE status='active' AND follow_up_at!='' AND follow_up_at<=? ORDER BY follow_up_at LIMIT ?")
        .and_then(|mut st| st.query_map(rusqlite::params![today, followup_cap as i64], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        }).map(|it| it.filter_map(row_ok).collect()))
        .map_err(|e| e.to_string())?;
    if due.is_empty() { return Ok(serde_json::json!({"due": 0, "drafted": 0})); }
    let kconn = Connection::open(&kernel_db()).map_err(|e| e.to_string())?;
    ensure_pending(&kconn);
    // T1 方向统一：latest 按写路径方向（被弃行→保留行）建。due 集已滤 status='active'——
    // 正常被弃行不入 due；active 行 latest≠自身仅剩存量 new→old 编码（本行被更新的现行版取代），
    // evolved=true 时提示「以最新版为准」方向正确。
    let latest = load_latest_map(&mconn);
    let now = chrono::Utc::now().to_rfc3339();
    let mut drafted = 0usize;
    let mut failed = 0usize;
    for (id, title, content) in &due {
        // 跟进上下文：联想四源 + 演化状态
        let related = related_for_memory(&mconn, &kconn, id);
        let rel_txt = if related.is_empty() { "无关联记忆".to_string() } else {
            related.iter()
                .map(|r| format!("- [{}] {}：{}", r["relation"].as_str().unwrap_or(""),
                    r["title"].as_str().unwrap_or(""), r["reason"].as_str().unwrap_or("")))
                .collect::<Vec<_>>().join("\n")
        };
        let evolved = latest.get(id).map(|l| l != id).unwrap_or(false);
        // max_tokens 给足——截断的 JSON 无闭合括号必解析失败（教训：300 token 装不下中文小结）
        let prompt = crate::prompts::prompt_for_space(
            &crate::prompts::followup_draft_sys(title),
            Some(&mconn),
            None,
        );
        let user = format!("原记忆：{}\n关联记忆：\n{rel_txt}{}", head_chars(content, 300),
            if evolved { "\n注意：该记忆已有更新版本，跟进时应以最新版为准。".to_string() } else { String::new() });
        let Some(jv) = llm_chat_json(&prompt, &user, 800) else {
            failed += 1;
            continue; // LLM 不可用：不清 follow_up_at，下轮重试
        };
        let Some(draft) = jv["draft"].as_str().map(String::from) else {
            failed += 1;
            continue;
        };
        let pid = format!("fu_{}", &uuid_v4()[..10]);
        let ptitle = format!("跟进草稿：{title}");
        if let Err(e) = kconn.execute(
            "INSERT OR REPLACE INTO pending(id,title,content,type,importance,confidence,source_ref,created_at) \
             VALUES(?,?,?,?,?,?,?,?)",
            rusqlite::params![pid, ptitle, draft, "followup", 0.5, 0.4, id, now]) {
            log_event("warn", "queue", &format!("followup pending 写入失败 {e}"));
            failed += 1;
            continue;
        }
        // 成功才清 follow_up_at + 审计
        let _ = mconn.execute("UPDATE memories SET follow_up_at='' WHERE id=?", [id]);
        let _ = mconn.execute(
            "INSERT INTO audit_log(ts,user,action,target_id,details) VALUES(?,'queue','followup_drafted',?,?)",
            rusqlite::params![now, pid, format!("草稿来源记忆 {id}")]);
        drafted += 1;
    }
    Ok(serde_json::json!({"due": due.len(), "drafted": drafted, "failed": failed}))
}

pub(crate) fn memory_aging_native() -> Result<serde_json::Value, String> {
    let mut conn = Connection::open(data_file("memory.db")).map_err(|e| e.to_string())?;
    memory_aging_on(&mut conn)
}

/// aging 每轮上限缺省（防存量爆炸——见 memory_aging_on 文档）
const AGING_PER_ROUND_DEFAULT: usize = 20;

/// aging 每轮上限三层配置——ST_AGING_PER_ROUND > config aging_per_round > 默认 20。
/// 0/非法值逐层回落（与 agent.rs agent_run_cap 同款小函数；跨票不共享文件，各自内联）
fn aging_per_round() -> usize {
    if let Ok(v) = std::env::var("ST_AGING_PER_ROUND") {
        if let Ok(n) = v.trim().parse::<usize>() { if n > 0 { return n; } }
    }
    read_config()["aging_per_round"].as_u64().filter(|v| *v > 0)
        .map_or(AGING_PER_ROUND_DEFAULT, |v| v as usize)
}

/// 限制每轮处理数量，避免积压恢复时产生突发请求。
pub(crate) fn memory_aging_on(conn: &mut Connection) -> Result<serde_json::Value, String> {
    conn.execute_batch("PRAGMA busy_timeout=8000;
        CREATE TABLE IF NOT EXISTS flags(id TEXT PRIMARY KEY,kind TEXT,mem_ids TEXT,reason TEXT,
        status TEXT DEFAULT 'open',created_at TEXT,expires_at TEXT,deferred_until TEXT DEFAULT '');
        CREATE TABLE IF NOT EXISTS audit_log(ts TEXT,user TEXT,action TEXT,target_id TEXT,details TEXT);").map_err(|e| e.to_string())?;
    let now = chrono::Utc::now();
    let rows: Vec<(String,f64,String)> = {
        let mut stmt = conn.prepare("SELECT id,importance,created_at FROM memories
            WHERE status='active' AND claim_status='unverified'").map_err(|e| e.to_string())?;
        let values = stmt.query_map([], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)))
            .map_err(|e| e.to_string())?.flatten().collect();
        values
    };
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    let expired = tx.execute(
        "UPDATE flags SET status='expired' WHERE status='open' AND expires_at IS NOT NULL AND expires_at!=''
         AND datetime(expires_at)<datetime(?)", [now.to_rfc3339()]).map_err(|e| e.to_string())?;
    let mut aged = 0;
    let per_round = aging_per_round();  // 0.6.154：三层配置（env > config > 默认）
    for (mid, _importance, created) in rows {
        if aged >= per_round { break; }
        let created_utc = chrono::DateTime::parse_from_rfc3339(&created).ok()
            .map(|v| v.with_timezone(&chrono::Utc)).or_else(|| {
                chrono::NaiveDateTime::parse_from_str(&created, "%Y-%m-%dT%H:%M:%S")
                    .ok().map(|v| v.and_utc())
            });
        let Some(created_utc) = created_utc else { continue };
        let days = now.signed_duration_since(created_utc).num_days();
        if days < 14 { continue; }
        let mem_ids = serde_json::json!([mid]).to_string();
        // 去重看任意状态——原只查 open，flag 到期被置 expired 后同一
        // 记忆下一轮重建 flag 并再次 importance×0.7，形成无审计的指数降权（人工 resolved
        // 处置过的同样不得再自动降权重报）
        let exists: i64 = tx.query_row(
            "SELECT COUNT(*) FROM flags WHERE kind='unverified' AND mem_ids=?",
            [&mem_ids], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
        if exists > 0 { continue; }
        tx.execute("UPDATE memories SET importance=importance*0.7 WHERE id=?", [&mid]).map_err(|e| e.to_string())?;
        // 降权必须留审计（原静默改数据）
        // 5 列 4 占位符—— 写入的审计行永远 InvalidParameterCount
        // 被 .ok 静默吞（生产 audit_log 零 unverified_penalty 行观测表明）；修占位符+失败留痕
        if let Err(e) = tx.execute("INSERT INTO audit_log(ts,user,action,target_id,details) VALUES(?,?,?,?,?)",
            rusqlite::params![now.to_rfc3339(), "memory_aging", "unverified_penalty",
                &mid, format!("断言 {days} 天未验证，importance×0.7")]) {
            log_event("warn", "db-write", &format!("unverified 降权审计写入失败: {e}"));
        }
        tx.execute("INSERT INTO flags(id,kind,mem_ids,reason,status,created_at,expires_at)
            VALUES(?,'unverified',?,?,'open',?,?)", rusqlite::params![format!("f_{}",&uuid_v4()[..10]),mem_ids,
            format!("断言 {days} 天未验证，重要性已降权"),now.to_rfc3339(),(now+chrono::Duration::days(30)).to_rfc3339()])
            .map_err(|e| e.to_string())?;
        aged += 1;
    }
    tx.commit().map_err(|e| e.to_string())?;
    // 收尾跑有效期到期检测；失败只告警，不影响老化返回
    let (expired_checked, expired_opened) = validity_expire_detect_core(conn).unwrap_or_else(|e| {
        log_event("warn", "db-read", &format!("validity expire detect: {e}"));
        (0, 0)
    });
    Ok(serde_json::json!({"aged":aged,"expired_flags":expired,
        "expired_checked":expired_checked,"expired_opened":expired_opened}))
}

/// 有效期到期检测 → `(检查数, 新开票数)`。
/// 候选 = active、现行（is_latest）、valid_to 非空且早于现在 的记忆。每条一张确定性
/// `expired` 已有 open/ignored 跳过；resolved 且票创建时间不早于 valid_to 跳过
/// （到期后人工已复核）；其余经 upsert_detect_flag 新建/重开（expires_at 空 = 等人处理）。
/// 比较用 `validity_cmp_ts` 归一到秒级时间戳——纯日期形态的 valid_to
/// 只有 10 字符，原 `get(..19)` 得不到值、比较恒 false（已 resolve 的票被重开）；但不能
/// 只按日比较（沙箱端到端第五轮抓到）：同一天内续期会被误判成「已复核」而不再重开。
/// flags 表缺失或任一查询失败 → `Ok((0, 0))`（既有夹具可能没有这张表/这列）。
pub(crate) fn validity_expire_detect_core(conn: &Connection) -> Result<(usize, usize), String> {
    let rows: Vec<(String, String, String)> = conn.prepare(
        "SELECT id, COALESCE(title,''), COALESCE(valid_to,'') FROM memories
         WHERE status='active' AND CAST(COALESCE(is_latest,1) AS TEXT)='1'
           AND COALESCE(valid_to,'')!='' AND datetime(valid_to) < datetime('now')")
        .and_then(|mut st| st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map(|it| it.filter_map(row_ok).collect()))
        .unwrap_or_default();
    let now = chrono::Utc::now().to_rfc3339();
    let mut opened = 0usize;
    for (id, title, valid_to) in &rows {
        let fid = crate::adjudicate::evt_id("expired", id);
        let existing: Option<(String, String)> = conn.query_row(
            "SELECT COALESCE(status,''), COALESCE(created_at,'') FROM flags WHERE id=?1",
            [&fid], |r| Ok((r.get(0)?, r.get(1)?))).ok();
        if let Some((st, created)) = existing {
            if st == "open" || st == "ignored" { continue; }
            if st == "resolved" && !created.is_empty() && !valid_to.is_empty()
                && validity_cmp_ts(&created) >= validity_cmp_ts(valid_to) {
                continue;
            }
        }
        let day: String = valid_to.chars().take(10).collect();
        let reason = format!("有效期已过：「{title}」有效期至 {day}。请复核：仍成立则 resolve（视为已复核）；不再成立则改写或归档；仍需限定时效可用 /api/v2/memories/validity 续期。");
        if crate::adjudicate::upsert_detect_flag(conn, &fid, "expired",
            &serde_json::json!([id]).to_string(), &reason, &now, "") {
            opened += 1;
        }
    }
    Ok((rows.len(), opened))
}

/// 比较用时间戳——取前 19 字符（`YYYY-MM-DDTHH:MM:SS`，flags 的创建时间与
/// 归一后的 valid_to 都是 UTC、同格式，按字符串比较即按时间比较）。纯日期 `YYYY-MM-DD`
/// （10 字符）不是时间戳，补成当日开始 `:00:00`——与候选查询同口径：SQLite 的
/// `datetime('YYYY-MM-DD')` 本就按当天 00:00 起算已过期。经接口写入的有效期恒为完整
/// 时间戳（normalize_valid_until 已把「某日」折成当日 23:59:59），语义不受影响。
/// 其余过短形态原样返回（空串由调用方先行排除）。
fn validity_cmp_ts(s: &str) -> String {
    let b = s.as_bytes();
    if b.len() >= 19 { return s.chars().take(19).collect(); }
    if b.len() == 10 && b[4] == b'-' && b[7] == b'-' { return format!("{s}T00:00:00"); }
    s.to_string()
}

// ═══ ：aging 每轮上限三层配置（ST_AGING_PER_ROUND > config aging_per_round > 默认 20）═══
#[cfg(test)]
mod t154_aging_per_round_tests {
    use super::*;

    /// env=2 时 3 条超期只处理 2 条（剩 1 条留待下轮）。memory_aging_on 入参制（conn 直传）
    /// 无 data_file 依赖；env set/remove 全程持 ST_HOME_TEST_LOCK 防并行测试 env 串扰，
    /// remove_var 放断言前防 panic 泄漏。flags/audit_log 由函数自建（CREATE IF NOT EXISTS）。
    #[test]
    fn env_cap_two_of_three_expired() {
        let _lock = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT,
               importance REAL DEFAULT 0.5, created_at TEXT, status TEXT DEFAULT 'active',
               claim_status TEXT DEFAULT 'asserted');").unwrap();
        let old = (chrono::Utc::now() - chrono::Duration::days(30)).to_rfc3339();
        for i in 0..3 {
            c.execute(
                "INSERT INTO memories(id,title,content,created_at,status,claim_status) \
                 VALUES(?,?,?,?,'active','unverified')",
                rusqlite::params![format!("a{i}"), format!("标题{i}"), format!("正文{i}"), old]).unwrap();
        }
        std::env::set_var("ST_AGING_PER_ROUND", "2");
        let r = memory_aging_on(&mut c).unwrap();
        std::env::remove_var("ST_AGING_PER_ROUND");
        assert_eq!(r["aged"], serde_json::json!(2), "env=2 时 3 条超期只处理 2 条: {r}");
        let (downgraded, untouched): (i64, i64) = c.query_row(
            "SELECT COUNT(*) FILTER (WHERE importance < 0.5), COUNT(*) FILTER (WHERE importance >= 0.5) \
             FROM memories", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((downgraded, untouched), (2, 1), "恰降权 2 条，剩 1 条留待下轮");
    }
}

// ═══ ：记忆健康巡检 ═══
/// 五族维护，"自动低风险、审阅高风险"：
/// ① 跨语言标签整合（自动）② 弱类型推断（自动·保守）③ 低风险旧事实归档（自动·保守）
/// ④ 重复候选（审阅→flags）⑤ 新鲜度复核（审阅→flags，衔接 失效流）。幂等：flags 按 (kind,mem_ids) 去重。
pub(crate) const LABEL_ALIASES: &[(&str, &str)] = &[
    ("learned", "学习"), ("work", "工作"), ("decision", "决策"), ("lesson", "教训"),
    ("meeting", "会议"), ("rule", "规则"), ("plan", "计划"), ("review", "评审"),
    ("memory", "记忆"), ("milestone", "里程碑"),
];

pub(crate) fn health_norm_labels(raw: &str) -> Option<String> {
    let toks: Vec<String> = raw.split(',').map(|t| t.trim().to_lowercase())
        .map(|t| LABEL_ALIASES.iter().find(|(en, _)| *en == t).map(|(_, zh)| zh.to_string()).unwrap_or(t))
        .collect();
    let mut out: Vec<String> = vec![];
    for t in toks { if !t.is_empty() && !out.contains(&t) { out.push(t); } }
    if out.join(",") == raw { return None; }  // 无变化
    Some(out.join(","))
}

/// 弱类型推断：type 空/note 且 labels 恰含一个已知类型词 → 补 type；多类型词不动（留人工）
pub(crate) fn health_weak_type(kind: &str, labels: &str) -> Option<&'static str> {
    if !kind.is_empty() && kind != "note" { return None; }
    let toks: Vec<&str> = labels.split(',').map(str::trim).filter(|t| !t.is_empty()).collect();
    let hits: Vec<&str> = toks.iter().filter_map(|t| {
        const TYPES: &[&str] = &["decision", "preference", "plan", "procedure", "lesson", "rule", "fact", "event", "context"];
        TYPES.iter().find(|ty| **ty == *t).copied()
    }).collect();
    if hits.len() == 1 { Some(hits[0]) } else { None }
}

/// 核心逻辑（可测）：conn=memory.db；vectors=kernel.db 活跃向量（id→vec）
pub(crate) fn memory_health_on(conn: &mut Connection, vectors: &std::collections::HashMap<String, Vec<f32>>)
    -> Result<serde_json::Value, String> {
    conn.execute_batch("PRAGMA busy_timeout=8000;
        CREATE TABLE IF NOT EXISTS flags(id TEXT PRIMARY KEY,kind TEXT,mem_ids TEXT,reason TEXT,
        status TEXT DEFAULT 'open',created_at TEXT,expires_at TEXT);
        CREATE TABLE IF NOT EXISTS audit_log(id INTEGER PRIMARY KEY AUTOINCREMENT,
           ts TEXT, user TEXT, action TEXT, target_id TEXT, details TEXT);").map_err(|e| e.to_string())?;
    let now = chrono::Utc::now();
    let now_s = now.to_rfc3339();
    let audit = |conn: &Connection, action: &str, target: &str, details: String| {
        let _ = conn.execute("INSERT INTO audit_log(ts,user,action,target_id,details) VALUES(?, 'app', ?, ?, ?)",
            rusqlite::params![now_s, action, target, details]);
    };
    let rows: Vec<(String, String, String, f64, String, String, String)> = {
        let mut st = conn.prepare("SELECT id,COALESCE(labels,''),COALESCE(type,''),importance,
            COALESCE(created_at,''),COALESCE(claim_status,''),COALESCE(space_id,'default')
            FROM memories WHERE status='active'").map_err(|e| e.to_string())?;
        let values = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))
            .map_err(|e| e.to_string())?.flatten().collect();
        values
    };
    let age_days = |created: &str| -> i64 {
        chrono::DateTime::parse_from_rfc3339(created).ok()
            .map(|v| now.signed_duration_since(v.with_timezone(&chrono::Utc)).num_days())
            .or_else(|| chrono::NaiveDateTime::parse_from_str(created, "%Y-%m-%dT%H:%M:%S")
                .ok().map(|v| now.signed_duration_since(v.and_utc()).num_days()))
            .unwrap_or(0)
    };
    let mut labels_normalized = 0i64;
    let mut weak_typed = 0i64;
    let mut archived = 0i64;
    let mut weak_report: Vec<String> = vec![];
    let mut archived_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (mid, labels, kind, importance, created, claim, space) in &rows {
        // ① 标签跨语对齐（策展精确对，自动）
        if let Some(nl) = health_norm_labels(labels) {
            let n = conn.execute("UPDATE memories SET labels=? WHERE id=?", rusqlite::params![nl, mid])
                .map_err(|e| e.to_string())?;
            if n > 0 { labels_normalized += n as i64; audit(conn, "health.labels", mid, format!("{labels} → {nl}")); }
        }
        // ② 弱类型推断（唯一类型词才动）
        if let Some(t) = health_weak_type(kind, labels) {
            let n = conn.execute("UPDATE memories SET type=? WHERE id=?", rusqlite::params![t, mid])
                .map_err(|e| e.to_string())?;
            if n > 0 { weak_typed += n as i64; audit(conn, "health.weak_type", mid, format!("{kind:?} → {t}")); }
        } else if kind.is_empty() {
            weak_report.push(mid.clone());
        }
        // ③ 低风险旧事实自动归档：未验证+低价值+老化+非保护类型
        if claim == "unverified" && *importance < 0.25 && age_days(created) > 270
            && !PROTECTED_MEMORY_TYPES.contains(&kind.as_str())
            && health_no_open_flag(conn, "archive", mid) {
            let n = conn.execute("UPDATE memories SET status='archived' WHERE id=? AND status='active'",
                [mid]).map_err(|e| e.to_string())?;
            if n > 0 { archived += n as i64; audit(conn, "health.archive", mid,
                format!("低风险旧事实自动归档（importance={importance:.2} age>270d unverified 未保护）——status 可翻回恢复")); archived_ids.insert(mid.clone()); }
        }
        let _ = space;
    }
    // ④ 重复候选（审阅）：同空间+余弦>0.90 → flags kind='duplicate'（人工经审阅/待处理页处置）
    // 入旗前过系列守卫（周期性合集/同前缀系列/同编号体系）——命中跳过并 audit 留痕。
    let mut dup_candidates = 0i64;
    let mut dup_series_skipped = 0i64;
    let scopes: std::collections::HashMap<String, String> = if conn.prepare("SELECT scope FROM memories WHERE 1=0").is_ok() {
        conn.prepare("SELECT id, COALESCE(scope,'') FROM memories WHERE status='active' AND COALESCE(scope,'')!=''")
            .and_then(|mut st| st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .map(|it| it.filter_map(row_ok).collect()))
            .unwrap_or_default()
    } else {
        std::collections::HashMap::new()
    };
    'outer: for i in 0..rows.len() {
        let (id_a, _, _, _, _, _, space_a) = &rows[i];
        if archived_ids.contains(id_a) { continue; }
        let Some(va) = vectors.get(id_a) else { continue };
        for j in i + 1..rows.len() {
            let (id_b, _, _, _, _, _, space_b) = &rows[j];
            if archived_ids.contains(id_b) || space_a != space_b { continue; }
            let Some(vb) = vectors.get(id_b) else { continue };
            let sim = cosine(va, vb);
            if sim > 0.90 {
                if let (Some(sa), Some(sb)) = (scopes.get(id_a), scopes.get(id_b)) {
                    if crate::adjudicate::scopes_disjoint(sa, sb) { continue; }
                }
                let pair = serde_json::json!(if id_a < id_b { (id_a, id_b) } else { (id_b, id_a) }).to_string();
                // open/adjudicated 检查前置——已积压（待裁）或已裁决的
                // 对本就不入旗，不能在守卫段重复留痕（否则每日链对同一批系列对天天写 audit，
                // 年积 ~3.6 万行噪声淹没审计面）。
                if health_open_flag_exists(conn, "duplicate", &pair) || health_pair_adjudicated(conn, &pair) { continue; }
                // 系列守卫（入旗前过滤）：按标题排除周期、前缀和编号三类系列
                // （同一栏目不同期的内容可能高度相似）。命中 → 不入旗，但必须 audit 留痕
                // （防「静默不抓」无感知），dup_series_skipped 计数随返回值可观测。
                // 留痕每对一次性去重（seen 查询）——「首跳留痕可回捞」语义不变，
                // 计数只计本轮新跳过。
                let (title_a, title_b) = health_pair_titles(conn, id_a, id_b);
                if let Some(rule) = health_series_guard(&title_a, &title_b) {
                    let seen: bool = conn.query_row(
                        "SELECT 1 FROM audit_log WHERE action='health.series_guard' AND target_id=? LIMIT 1",
                        [&pair], |_| Ok(true)).unwrap_or(false);
                    if !seen {
                        dup_series_skipped += 1;
                        audit(conn, "health.series_guard", &pair, format!(
                            "系列守卫命中（{rule}）——疑同栏目不同期，不入旗；sim={sim:.2} a「{title_a}」b「{title_b}」"));
                    }
                    continue;
                }
                if health_push_flag(conn, "duplicate", &pair,
                    &format!("疑似重复（相似度 {sim:.2}）——请人工确认后合并/替代")) { dup_candidates += 1; }
                if dup_candidates >= 10 { break 'outer; }  // 每轮限 10，防审阅刷屏
            }
        }
    }
    // ⑤ 新鲜度复核（审阅）：高价值已验证断言 180 天未复核 → flags（衔接 失效流）
    let mut freshness_flags = 0i64;
    for (mid, _, kind, importance, created, claim, _) in &rows {
        if freshness_flags >= 10 { break; }
        if archived_ids.contains(mid) { continue; }
        if *importance < 0.6 || claim != "asserted" || age_days(created) < 180 { continue; }
        if PROTECTED_MEMORY_TYPES.contains(&kind.as_str()) { continue; }  // 保护类型走既有 30 天标记
        let ids = serde_json::json!([mid]).to_string();
        // expired 终态同等纳入去重（到期关闭过的不重报）
        if health_flag_seen(conn, "freshness", &ids) { continue; }
        if health_push_flag(conn, "freshness", &ids,
            "180 天未复核的高价值事实——确认仍适用，或走图谱/记忆失效（R13-1）") { freshness_flags += 1; }
    }
    Ok(serde_json::json!({
        "labels_normalized": labels_normalized, "weak_typed": weak_typed,
        "weak_unresolved": weak_report.len(), "archived": archived,
        "dup_candidates": dup_candidates, "dup_series_skipped": dup_series_skipped,
        "freshness_flags": freshness_flags,
    }))
}

// 不同期的同一栏目可能高度相似。按标题识别系列，避免将每期内容列为重复。
// 规范化后标题全等时仍做重复检测。跳过的记录保留审计与计数，便于复查跨期转载。

/// 系列守卫入口：返回 Some(规则名) 表示该对疑「同栏目不同期」，不入旗。
pub(crate) fn health_series_guard(title_a: &str, title_b: &str) -> Option<&'static str> {
    let na = series_norm(title_a);
    let nb = series_norm(title_b);
    if na == nb { return None; }  // 让路阀：标题全等是 D1 合并信号，不是系列
    guard_periodic(&na, &nb).or_else(|| guard_prefix(&na, &nb)).or_else(|| guard_numbered(&na, &nb))
}

/// 归一化（Unicode 感知轻量版，不引新依赖）：去全部空白 + ASCII 小写 + 全角数字→半角。
/// CJK 期号词（月/周/期/卷/部…）与 YYYY-MM-DD 交由各子规则的 pattern 显式识别。
fn series_norm(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace())
        .map(|c| match c {
            '０'..='９' => char::from_u32(c as u32 - 0xFF10 + 0x30).unwrap_or(c),
            c if c.is_ascii_uppercase() => c.to_ascii_lowercase(),
            _ => c,
        }).collect()
}

/// (a) 周期性合集：双方标题都含日期 token（`20\d{2}[-/年.]\d{1,2}月?`）且日期值不同，
/// 且二者之一——(i) 双方标题都以日期开头（「2024-09绘图笔记 ↔ 2025-09绘图与配色」）；
/// (ii) 去日期/期号词缀后弱同形（一方包含另一方或 bigram Jaccard ≥0.20，
/// 如「2026-05配色指南 ↔ 图形绘制与配色指南2026-02」）。
fn guard_periodic(na: &str, nb: &str) -> Option<&'static str> {
    let da = series_dates(na);
    let db = series_dates(nb);
    if da.is_empty() || db.is_empty() || da == db { return None; }  // 需双方含日期且日期值不同
    if series_starts_with_date(na) && series_starts_with_date(nb) { return Some("周期性合集"); }
    let ra = series_strip_issue(na);
    let rb = series_strip_issue(nb);
    if ra.is_empty() || rb.is_empty() { return None; }  // 纯日期残留不靠弱同形判
    if ra.contains(&rb) || rb.contains(&ra) || series_bigram_jaccard(&ra, &rb) >= 0.20 {
        return Some("周期性合集");
    }
    None
}

/// (b) 同前缀系列：双方标题在相同位置出现同一分隔符（：｜—-）且分隔符前公共前缀 ≥10 字
/// （「demo-app 绘图教程：索引构建异常… ↔ …：索引管线3.0…」——同合集不同主题）。
/// 扫描全部分隔符出现位取「同位同符」命中（首分隔符可能是标题内连字符，如 demo-app 的 -，
/// 它在两侧同位但前缀仅 4 字不构成命中——判定继续看下一个分隔符「：」）。
/// 注：不要求差异段含期号/日期模式——示例对「索引管线3.0/并发控制」的差异段并无期号结构，
/// 故按同一规则判为系列。
fn guard_prefix(na: &str, nb: &str) -> Option<&'static str> {
    const SEPS: &[char] = &['：', ':', '｜', '—', '-'];
    let seps = |s: &str| -> Vec<(usize, char)> {
        s.char_indices().filter(|(_, c)| SEPS.contains(c)).collect()
    };
    let (sa, sb) = (seps(na), seps(nb));
    for (ia, ca) in &sa {
        if !sb.contains(&(*ia, *ca)) { continue; }  // 同一位置、同一分隔符
        if na[..*ia].chars().count() < 10 { continue; }  // 分隔符前 ≥10 字
        if na[..*ia] != nb[..*ia] { continue; }  // 且为公共前缀（逐字符相等）
        return Some("同前缀系列");
    }
    None
}

/// (c) 同编号体系不同实例：双方标题共享同一中文实体词（≥2 字）且各自跟随不同数字
/// （「示例教程阶段1和阶段2 ↔ 示例教程阶段3补充」——演进叙事的不同节点）。
/// 实体词取数字紧邻的 CJK 连串末 2 字（「示例教程阶段1」→ 实体「阶段」）。
fn guard_numbered(na: &str, nb: &str) -> Option<&'static str> {
    fn tokens(s: &str) -> Vec<(&str, u64)> {
        series_num_token_re().captures_iter(s).filter_map(|c| {
            let ent = c.get(1)?.as_str();
            let num = c.get(2)?.as_str().parse::<u64>().ok()?;
            Some((ent.get(ent.len().saturating_sub(6)..).unwrap_or(ent), num))  // 末 2 个 CJK = 6 字节
        }).collect()
    }
    let ta = tokens(na);
    let tb = tokens(nb);
    for (ea, na_) in &ta {
        for (eb, nb_) in &tb {
            if ea == eb && na_ != nb_ { return Some("同编号体系"); }
        }
    }
    None
}

// ── 系列守卫 pattern 工具（regex 已是依赖，OnceLock 惰性编译——llm.rs 同款惯例）──

/// 日期 token：`20\d{2}[-/年.]\d{1,2}月?`，捕获 (年,月) 供「日期值不同」比较。
fn series_date_re() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"20(\d{2})[-/年.](\d{1,2})月?").unwrap())
}
/// 守卫 (a)(ii) 剥离用：日期（含可选 日/号 后缀）+ 第N期式期号词缀（期卷部章回）。
fn series_strip_re() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(
        r"20\d{2}[-/年.]\d{1,2}月?(?:[-/.]\d{1,2}[日号]?)?|第\d+[期卷部章回]|\d+[期卷部章回]").unwrap())
}
/// 守卫 (c) 用：CJK 连串（≥2 字）紧跟数字串。
fn series_num_token_re() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"([\p{Han}]{2,})(\d+)").unwrap())
}

/// 日期值集合：("2026-7","2026年07月") 同值——按 (年,月) 数值归一。
fn series_dates(s: &str) -> Vec<(i32, i32)> {
    let mut v: Vec<(i32, i32)> = series_date_re().captures_iter(s).filter_map(|c| {
        let y = format!("20{}", c.get(1)?.as_str()).parse::<i32>().ok()?;
        let m = c.get(2)?.as_str().parse::<i32>().ok()?;
        Some((y, m))
    }).collect();
    v.sort();
    v.dedup();
    v
}
fn series_starts_with_date(s: &str) -> bool {
    series_date_re().find(s).is_some_and(|m| m.start() == 0)
}
/// 去日期 + 期号词缀（守卫 (a)(ii) 弱同形判定的剩余段）。
fn series_strip_issue(s: &str) -> String { series_strip_re().replace_all(s, "").to_string() }
/// 字符 bigram Jaccard；空串集 → 0.0。
fn series_bigram_jaccard(a: &str, b: &str) -> f64 {
    let grams = |s: &str| -> std::collections::HashSet<String> {
        s.chars().collect::<Vec<_>>().windows(2).map(|w| w.iter().collect()).collect()
    };
    let (ga, gb) = (grams(a), grams(b));
    if ga.is_empty() || gb.is_empty() { return 0.0; }
    let inter = ga.intersection(&gb).count();
    let union = ga.union(&gb).count();
    if union == 0 { 0.0 } else { inter as f64 / union as f64 }
}

/// 候选对的标题（守卫只用词面，缺失/查失败回退空串——空标题不命中任何子规则，等同守卫让路）。
pub(crate) fn health_pair_titles(conn: &Connection, a: &str, b: &str) -> (String, String) {
    let one = |id: &str| -> String {
        conn.query_row("SELECT COALESCE(title,'') FROM memories WHERE id=?", [id], |r| r.get::<_, String>(0))
            .inspect_err(qr_noise).unwrap_or_default()
    };
    (one(a), one(b))
}

pub(crate) fn health_open_flag_exists(conn: &Connection, kind: &str, mem_ids: &str) -> bool {
    conn.query_row("SELECT COUNT(*) FROM flags WHERE kind=? AND status='open' AND mem_ids=?",
        [kind, mem_ids], |r| r.get::<_, i64>(0)).inspect_err(qr_noise).unwrap_or(0) > 0
}
/// M4.1：该记忆对已有人工裁决留痕（resolved）——零修改裁决（keep_both/归档）下轮不再重报，防死循环刷屏。
/// expired 终态同等纳入——到期关闭的对不再重报（否则 expired 与 resolved
/// 行为分叉：一个永报一个永静，用户视角不可预期）。
pub(crate) fn health_pair_adjudicated(conn: &Connection, mem_ids: &str) -> bool {
    conn.query_row("SELECT COUNT(*) FROM flags WHERE kind='duplicate' AND status IN ('resolved','expired') AND mem_ids=?",
        [mem_ids], |r| r.get::<_, i64>(0)).inspect_err(qr_noise).unwrap_or(0) > 0
}
pub(crate) fn health_no_open_flag(conn: &Connection, kind: &str, mid: &str) -> bool {
    !health_open_flag_exists(conn, kind, &serde_json::json!([mid]).to_string())
}
/// 任意状态见过即不再重报（open 在报/resolved 人工处置/expired 到期关闭）
pub(crate) fn health_flag_seen(conn: &Connection, kind: &str, mem_ids: &str) -> bool {
    conn.query_row("SELECT COUNT(*) FROM flags WHERE kind=? AND mem_ids=?",
        rusqlite::params![kind, mem_ids], |r| r.get::<_, i64>(0))
        .inspect_err(qr_noise).unwrap_or(0) > 0
}
pub(crate) fn health_push_flag(conn: &Connection, kind: &str, mem_ids: &str, reason: &str) -> bool {
    conn.execute("INSERT INTO flags(id,kind,mem_ids,reason,status,created_at,expires_at)
        VALUES(?,?,?,?, 'open', ?, ?)",
        rusqlite::params![format!("f_{}", &uuid_v4()[..10]), kind, mem_ids, reason,
            now_utc(), (chrono::Utc::now() + chrono::Duration::days(30)).to_rfc3339()]).is_ok()
}

/// Extract a similarity score in `[0.0, 1.0]` from a duplicate flag's `reason` string.
fn extract_sim_from_reason(reason: &str) -> Option<f64> {
    let mut start: Option<usize> = None;
    for (idx, ch) in reason.char_indices() {
        if ch.is_ascii_digit() || ch == '.' {
            if start.is_none() {
                start = Some(idx);
            }
        } else if let Some(s) = start.take() {
            let token = &reason[s..idx];
            if token.contains('.') && !token.starts_with('.') && !token.ends_with('.') {
                if let Ok(v) = token.parse::<f64>() {
                    if (0.0..=1.0).contains(&v) {
                        return Some(v);
                    }
                }
            }
        }
    }
    if let Some(s) = start {
        let token = &reason[s..];
        if token.contains('.') && !token.starts_with('.') && !token.ends_with('.') {
            if let Ok(v) = token.parse::<f64>() {
                if (0.0..=1.0).contains(&v) {
                    return Some(v);
                }
            }
        }
    }
    None
}

/// Derive a stable `reason_code` and structured `reason_params` for a flag (`I2.1`).
///
/// Works for both new English and legacy Chinese `reason` strings so existing
/// `flags` rows in `memory.db` can be rendered in the user's UI locale.
pub(crate) fn derive_flag_reason_code(kind: &str, reason: &str) -> (&'static str, serde_json::Value) {
    match kind {
        "duplicate" => {
            let params = match extract_sim_from_reason(reason) {
                Some(sim) => serde_json::json!({ "sim": sim }),
                None => serde_json::json!({}),
            };
            ("near_duplicate", params)
        }
        "contradiction" => ("contradiction", serde_json::json!({})),
        "expired" => ("expired", serde_json::json!({})),
        "unverified" => ("unverified", serde_json::json!({})),
        "entity_canon" => ("entity_canon", serde_json::json!({})),
        "impact" => ("impact", serde_json::json!({})),
        _ => ("generic", serde_json::json!({})),
    }
}

/// （多源印证独立来源归一）：剥离单一管线/载体前缀，使同一底层文件/会话经不同路径
///（如 `lib-distill:foo.md` 与 `corpus:foo.md`）写入时不充当两个独立来源。
pub(crate) fn source_independence_key(source_ref: &str) -> Option<String> {
    const PREFIXES: &[&str] = &[
        "lib-distill:",
        "distill:",
        "extract:",
        "agent-run:",
        "session:",
        "corpus:",
        "doc:",
        "file:",
        "git:",
        "nmem:",
        "thread:",
        "url:",
    ];
    let s = source_ref.trim();
    if s.is_empty() {
        return None;
    }
    let lower = s.to_ascii_lowercase();
    let stripped = PREFIXES
        .iter()
        .find_map(|p| lower.starts_with(p).then(|| s[p.len()..].trim()))
        .unwrap_or(s);
    if stripped.is_empty() {
        None
    } else {
        Some(stripped.to_string())
    }
}

struct ActiveClaimRow {
    id: String,
    title: String,
    claim_status: String,
    source_ref: String,
    space_id: String,
}

/// 增强项：来源类别（纯函数，全库唯一定义；印证口径与提炼出口去重共用）。
/// `lib-distill:<文件名>`：按 `-` 切段；以日期开头（前三段是年、月、日）时去掉这三段；
/// 在余下前三段里按序找第一个认识的标识——`session` → session、`gitlog` → commit、
/// `codereview` → review、`crystal` → crystal、`lib-manual` 或首段为 `lib` → lib；
/// 都不认识 → `other`。（实测：评审报告的标识是 `codereview`；结晶文件名形如
/// `…-shutong-crystal-…`，日期后第一段是 `shutong`，要看前三段才找得到 `crystal`。）
/// 其它前缀：`ref:` + `source_independence_key` 的归一结果（不同的引用仍是不同来源）。
/// 空串 → 空串。
pub(crate) fn source_kind_of(source_ref: &str) -> String {
    let s = source_ref.trim();
    if s.is_empty() {
        return String::new();
    }
    if s.to_ascii_lowercase().starts_with("lib-distill:") {
        let name = s[12..].trim();
        if name.is_empty() {
            return String::new();
        }
        return lib_distill_name_kind(name).to_string();
    }
    source_independence_key(s).map(|k| format!("ref:{k}")).unwrap_or_default()
}

/// lib-distill 文件名 → 类别名（五类之一或 `other`）；调用方保证文件名非空。
fn lib_distill_name_kind(name: &str) -> &'static str {
    let name = name.strip_suffix(".md").unwrap_or(name);
    let segs: Vec<&str> = name.split('-').collect();
    let digits = |seg: &str, len: usize| seg.len() == len && seg.bytes().all(|b| b.is_ascii_digit());
    let start = if segs.len() >= 3 && digits(segs[0], 4) && digits(segs[1], 2) && digits(segs[2], 2) {
        3
    } else {
        0
    };
    for i in start..segs.len().min(start + 3) {
        let seg = segs[i];
        match seg {
            "session" => return "session",
            "gitlog" => return "commit",
            "codereview" => return "review",
            "crystal" => return "crystal",
            "lib" if i == start || segs.get(i + 1) == Some(&"manual") => return "lib",
            _ => {}
        }
    }
    "other"
}

/// 增强项：lib-distill 来源的「有效来源键」——五类（session/commit/review/crystal/lib）是
/// 一种来源，返回 `kind:<类别>`（同类之间不算独立来源，止住会话快照之间的假印证 F10）；
/// `other` 不是一种来源而是各不相同的文档，退回文件级：返回裸文件名（= 既有
/// `source_independence_key` 的归一结果，与 `corpus:`/`doc:` 等前缀的同一底层文件仍归一键）。
/// 非 lib-distill 来源或文件名为空 → None（调用方回落旧逻辑）。
pub(crate) fn lib_distill_source_key(source_ref: &str) -> Option<String> {
    let s = source_ref.trim();
    if !s.to_ascii_lowercase().starts_with("lib-distill:") {
        return None;
    }
    let name = s[12..].trim();
    if name.is_empty() {
        return None;
    }
    match lib_distill_name_kind(name) {
        "other" => Some(name.to_string()),
        kind => Some(format!("kind:{kind}")),
    }
}

fn effective_source_key(row: &ActiveClaimRow) -> Option<String> {
    lib_distill_source_key(&row.source_ref)
        .or_else(|| source_independence_key(&row.source_ref))
        .or_else(|| (row.claim_status == "asserted").then(|| format!("human:{}", row.id)))
}

/// 多源印证晋升：满足 ≥2 个独立来源印证且无未决冲突的 `unverified` 活跃记忆，
/// 晋升为 `corroborated`（永不自动晋升 `asserted`——`asserted` 仍只属人），并豁免 14 天
/// 自动降权与 270 天自动归档，同时关闭其 open `unverified` 标记并写 `audit_log`。
pub(crate) fn corroborate_unverified_on(
    conn: &mut Connection,
    vectors: &std::collections::HashMap<String, Vec<f32>>,
) -> Result<serde_json::Value, String> {
    conn.execute_batch(
        "PRAGMA busy_timeout=8000;
         CREATE TABLE IF NOT EXISTS flags(id TEXT PRIMARY KEY,kind TEXT,mem_ids TEXT,reason TEXT,
         status TEXT DEFAULT 'open',created_at TEXT,expires_at TEXT,deferred_until TEXT DEFAULT '');
         CREATE TABLE IF NOT EXISTS audit_log(ts TEXT,user TEXT,action TEXT,target_id TEXT,details TEXT);",
    )
    .map_err(|e| e.to_string())?;

    let has_grounding: bool = conn
        .prepare("PRAGMA table_info(memories)")
        .and_then(|mut st| {
            st.query_map([], |r| r.get::<_, String>(1))
                .map(|it| it.flatten().any(|c| c == "source_grounding"))
        })
        .unwrap_or(false);

    let rows: Vec<ActiveClaimRow> = {
        let mut st = conn
            .prepare(
                "SELECT id, COALESCE(title,''), COALESCE(claim_status,''), \
                 COALESCE(source_ref,''), COALESCE(space_id,'default') \
                 FROM memories WHERE status='active' ORDER BY created_at ASC, id ASC",
            )
            .map_err(|e| e.to_string())?;
        let vals = st
            .query_map([], |r| {
                Ok(ActiveClaimRow {
                    id: r.get(0)?,
                    title: r.get(1)?,
                    claim_status: r.get(2)?,
                    source_ref: r.get(3)?,
                    space_id: r.get(4)?,
                })
            })
            .map_err(|e| e.to_string())?
            .flatten()
            .collect();
        vals
    };

    let idx_by_id: std::collections::HashMap<&str, usize> = rows
        .iter()
        .enumerate()
        .map(|(i, r)| (r.id.as_str(), i))
        .collect();

    let mut conflicted: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut support_links: std::collections::HashMap<String, Vec<(String, String)>> =
        std::collections::HashMap::new();

    if let Ok(mut st) = conn.prepare(
        "SELECT COALESCE(src,''), COALESCE(dst,''), LOWER(COALESCE(relation,'')) \
         FROM links WHERE COALESCE(status,'active') != 'inactive' \
         ORDER BY src ASC, dst ASC, relation ASC",
    ) {
        if let Ok(it) = st.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        }) {
            for (src, dst, rel) in it.flatten() {
                if src.is_empty() || dst.is_empty() || src == dst {
                    continue;
                }
                if rel == "challenges" || rel == "contradicts" {
                    conflicted.insert(src);
                    conflicted.insert(dst);
                } else if rel == "confirms" || rel == "supports" {
                    support_links
                        .entry(src.clone())
                        .or_default()
                        .push((dst.clone(), rel.clone()));
                    support_links.entry(dst).or_default().push((src, rel));
                }
            }
        }
    }

    if let Ok(mut st) = conn.prepare(
        "SELECT COALESCE(mem_ids,'[]') FROM flags \
         WHERE status='open' AND kind IN ('contradiction','feedback_conflict','outdated')",
    ) {
        if let Ok(it) = st.query_map([], |r| r.get::<_, String>(0)) {
            for raw in it.flatten() {
                for mid in serde_json::from_str::<Vec<String>>(&raw).unwrap_or_default() {
                    if !mid.is_empty() {
                        conflicted.insert(mid);
                    }
                }
            }
        }
    }

    struct Promo {
        mid: String,
        via: String,
        partner: String,
        src_a: String,
        src_b: String,
        sim: Option<f64>,
    }

    let per_round = aging_per_round();
    let mut promos: Vec<Promo> = Vec::new();
    // 有效来源键按 id 预算一次（原在路径 A/B 里对每个组合重算，平方量级）
    let src_keys: std::collections::HashMap<&str, Option<String>> = rows
        .iter()
        .map(|r| (r.id.as_str(), effective_source_key(r)))
        .collect();

    for m in &rows {
        if promos.len() >= per_round {
            break;
        }
        if m.claim_status != "unverified" || conflicted.contains(&m.id) {
            continue;
        }
        // 增强项：本条来源同样走有效来源键（lib-distill 五类按类别级，见 effective_source_key）
        let m_src = src_keys.get(m.id.as_str()).cloned().flatten();
        let mut chosen: Option<Promo> = None;

        // 路径 A：显式支持/印证图谱边（confirms / supports）
        if let Some(nbs) = support_links.get(&m.id) {
            for (oid, rel) in nbs {
                if oid == &m.id || conflicted.contains(oid) {
                    continue;
                }
                let Some(&oi) = idx_by_id.get(oid.as_str()) else {
                    continue;
                };
                let o = &rows[oi];
                let o_src = src_keys.get(o.id.as_str()).cloned().flatten();
                if o.claim_status == "asserted" {
                    let src_a = m_src.clone().unwrap_or_else(|| format!("unv:{}", m.id));
                    let src_b = o_src.unwrap_or_else(|| format!("human:{}", o.id));
                    if src_a != src_b {
                        chosen = Some(Promo {
                            mid: m.id.clone(),
                            via: format!("link:{rel}"),
                            partner: o.id.clone(),
                            src_a,
                            src_b,
                            sim: None,
                        });
                        break;
                    }
                } else if let (Some(sa), Some(sb)) = (&m_src, &o_src) {
                    if sa != sb {
                        chosen = Some(Promo {
                            mid: m.id.clone(),
                            via: format!("link:{rel}"),
                            partner: o.id.clone(),
                            src_a: sa.clone(),
                            src_b: sb.clone(),
                            sim: None,
                        });
                        break;
                    }
                }
            }
        }

        // 路径 B：同空间高阈值（cosine >= 0.94）跨独立来源向量印证（避开系列条目）
        if chosen.is_none() {
            if let (Some(src_a), Some(vm)) = (&m_src, vectors.get(&m.id)) {
                let mut best: Option<(f64, &ActiveClaimRow, String)> = None;
                for o in &rows {
                    if o.id == m.id || o.space_id != m.space_id || conflicted.contains(&o.id) {
                        continue;
                    }
                    let Some(src_b) = src_keys.get(o.id.as_str()).cloned().flatten() else {
                        continue;
                    };
                    if &src_b == src_a {
                        continue;
                    }
                    let Some(vo) = vectors.get(&o.id) else {
                        continue;
                    };
                    let sim = cosine(vm, vo) as f64;
                    if sim < 0.94 {
                        continue;
                    }
                    if health_series_guard(&m.title, &o.title).is_some() {
                        continue;
                    }
                    let replace = match &best {
                        None => true,
                        Some((bsim, bo, _)) => sim > *bsim || (sim == *bsim && o.id < bo.id),
                    };
                    if replace {
                        best = Some((sim, o, src_b));
                    }
                }
                if let Some((sim, o, src_b)) = best {
                    chosen = Some(Promo {
                        mid: m.id.clone(),
                        via: format!("vec:{sim:.2}"),
                        partner: o.id.clone(),
                        src_a: src_a.clone(),
                        src_b,
                        sim: Some(sim),
                    });
                }
            }
        }

        if let Some(p) = chosen {
            promos.push(p);
        }
    }

    if promos.is_empty() {
        return Ok(serde_json::json!({
            "corroborated": 0,
            "corroborated_flags_cleared": 0,
        }));
    }

    let now = chrono::Utc::now();
    let day = now.format("%Y-%m-%d").to_string();
    let now_iso = now.to_rfc3339();
    let flag_suffix = format!("（多源印证自动豁免：corroborated @ {day}）");

    let mut promoted = 0usize;
    let mut flags_cleared = 0usize;
    let has_corr_count = conn.prepare("SELECT corroborated_count FROM memories WHERE 1=0").is_ok();
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    for p in &promos {
        let grounding = format!(
            "多源印证自动晋升（{} ← {}，来源 {} + {}）",
            p.via, p.partner, p.src_a, p.src_b
        );
        let n = if has_grounding {
            tx.execute(
                "UPDATE memories SET claim_status='corroborated', \
                 source_grounding=CASE WHEN COALESCE(source_grounding,'')='' THEN ?1 ELSE source_grounding END \
                 WHERE id=?2 AND status='active' AND claim_status='unverified'",
                rusqlite::params![grounding, &p.mid],
            )
            .map_err(|e| e.to_string())?
        } else {
            tx.execute(
                "UPDATE memories SET claim_status='corroborated' \
                 WHERE id=?1 AND status='active' AND claim_status='unverified'",
                [&p.mid],
            )
            .map_err(|e| e.to_string())?
        };
        if n > 0 && has_corr_count {
            let _ = tx.execute(
                "UPDATE memories SET corroborated_count = COALESCE(corroborated_count,0) + 1 WHERE id=?1",
                [&p.mid],
            );
        }
        if n == 0 {
            continue;
        }
        promoted += n;

        let mem_ids_json = serde_json::json!([&p.mid]).to_string();
        let cleared = tx
            .execute(
                "UPDATE flags SET status='resolved', reason=COALESCE(reason,'')||?1 \
                 WHERE kind='unverified' AND status='open' AND mem_ids=?2",
                rusqlite::params![&flag_suffix, &mem_ids_json],
            )
            .map_err(|e| e.to_string())?;
        flags_cleared += cleared;

        if let Err(e) = tx.execute(
            "INSERT INTO audit_log(ts,user,action,target_id,details) VALUES(?,'memory_health','health.corroborated',?,?)",
            rusqlite::params![
                &now_iso,
                &p.mid,
                serde_json::json!({
                    "via": p.via,
                    "partner": p.partner,
                    "sources": [&p.src_a, &p.src_b],
                    "sim": p.sim,
                })
                .to_string()
            ],
        ) {
            log_event("warn", "db-write", &format!("corroborated 审计写入失败: {e}"));
        }
    }
    tx.commit().map_err(|e| e.to_string())?;

    Ok(serde_json::json!({
        "corroborated": promoted,
        "corroborated_flags_cleared": flags_cleared,
    }))
}

pub(crate) fn compute_task_metrics(kconn: &Connection) -> serde_json::Value {
    let has_qlog = kconn
        .query_row("SELECT 1 FROM sqlite_master WHERE type='table' AND name='query_log' LIMIT 1", [], |_| Ok(true))
        .unwrap_or(false);
    if !has_qlog {
        return serde_json::json!({
            "total_queries": 0,
            "repeated_query_clusters": 0,
            "drilldown_ratio": 0.0,
        });
    }
    let has_col = |col: &str| -> bool {
        kconn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('query_log') WHERE name=?1",
                [col],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
            > 0
    };
    let total_queries: i64 = kconn
        .query_row("SELECT COUNT(*) FROM query_log", [], |r| r.get(0))
        .unwrap_or(0);
    let repeated_query_clusters: i64 = if has_col("query") {
        kconn
            .query_row(
                "SELECT COUNT(*) FROM (SELECT LOWER(TRIM(COALESCE(query,''))) AS q FROM query_log WHERE TRIM(COALESCE(query,''))!='' GROUP BY q HAVING COUNT(*) >= 3)",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0)
    } else {
        0
    };
    let drilldown_queries: i64 = if has_col("kind") {
        kconn
            .query_row(
                "SELECT COUNT(*) FROM query_log WHERE LOWER(COALESCE(kind,'')) IN ('recall_evidence','context_pack','wiki_read','graph','deep','evidence','detail')",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0)
    } else {
        0
    };
    let drilldown_ratio = if total_queries > 0 {
        ((drilldown_queries as f64 / total_queries as f64) * 1000.0).round() / 1000.0
    } else {
        0.0
    };
    serde_json::json!({
        "total_queries": total_queries,
        "repeated_query_clusters": repeated_query_clusters,
        "drilldown_ratio": drilldown_ratio,
    })
}

pub(crate) fn memory_health_native() -> Result<serde_json::Value, String> {
    let mut conn = Connection::open(data_file("memory.db")).map_err(|e| e.to_string())?;
    // 活跃记忆向量一次载入（kernel.db 为检索真相源）
    let mut vectors = std::collections::HashMap::new();
    if let Ok(kc) = Connection::open(kernel_db()) {
        if let Ok(mut st) = kc.prepare("SELECT id,vector FROM memories WHERE status='active' AND vector IS NOT NULL") {
            if let Ok(rows) = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))) {
                for (id, blob) in rows.filter_map(row_ok) { vectors.insert(id, blob_to_vec(&blob)); }
            }
        }
    }
    // 先于 memory_aging_on 执行多源印证晋升，使已获 ≥2 独立来源印证的记忆
    // 直接脱离 unverified，免受 14 天自动降权
    let corr = corroborate_unverified_on(&mut conn, &vectors)
        .ok()
        .and_then(|v| v.as_object().cloned());
    let mut out = memory_health_on(&mut conn, &vectors)?;
    // 第⑥族：unverified 降权（原独立 kind 于 迁移中失传；
    // 每轮 20 条上限消化 214 条存量，数日收敛）
    if let Some(obj) = out.as_object_mut() {
        if let Some(c) = corr {
            for (k, v) in c { obj.entry(k).or_insert(v); }
        }
        if let Some(a) = memory_aging_on(&mut conn).ok().and_then(|v| v.as_object().cloned()) {
            for (k, v) in a { obj.entry(k).or_insert(v); }
        }
    }
    Ok(out)
}

/// 影子对账日报：聚合 shadow_hnsw.jsonl 增量行（按上次 consumed_lines 续读），
/// 追加 data/shadow_daily.jsonl；保留以兼容历史 jobs 排水与只读历史聚合。
pub(crate) fn shadow_report_native() -> Result<serde_json::Value, String> {
    let raw = std::fs::read_to_string(data_file("shadow_hnsw.jsonl")).unwrap_or_default();
    let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
    // 上次已消费行数
    let hist = std::fs::read_to_string(data_file("shadow_daily.jsonl")).unwrap_or_default();
    let mut consumed = 0usize;
    for l in hist.lines().filter(|l| !l.trim().is_empty()) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(l) {
            if let Some(n) = v["consumed_lines"].as_u64() { consumed = n as usize; }
        }
    }
    let fresh: Vec<serde_json::Value> = lines.iter().skip(consumed)
        .filter_map(|l| serde_json::from_str(l).ok()).collect();
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let mut overlaps: Vec<f64> = fresh.iter()
        .filter_map(|d| d["k"].as_f64().filter(|k| *k > 0.0)
            .and_then(|k| d["overlap"].as_f64().map(|o| o / k))).collect();
    overlaps.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let mut sms: Vec<f64> = fresh.iter().filter_map(|d| d["shadow_ms"].as_f64()).collect();
    sms.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let pct = |v: &[f64], q: f64| v.get(((v.len() as f64 * q) as usize).saturating_sub(1).min(v.len().saturating_sub(1)))
        .copied().unwrap_or(0.0);
    let build_ms: f64 = fresh.iter().filter_map(|d| d["build_ms"].as_f64()).fold(0.0, f64::max);
    let rec = serde_json::json!({
        "date": today, "samples": fresh.len(), "consumed_lines": lines.len(),
        "overlap_mean": (overlaps.iter().sum::<f64>() / fresh.len().max(1) as f64 * 1000.0).round() / 1000.0,
        "overlap_p50": pct(&overlaps, 0.5), "overlap_min": overlaps.first().copied().unwrap_or(0.0),
        "shadow_ms_p50": pct(&sms, 0.5), "shadow_ms_p95": pct(&sms, 0.95),
        "max_build_ms": build_ms,
    });
    // 同日幂等：去掉旧当日行再追加
    let kept: Vec<&str> = hist.lines().filter(|l| {
        serde_json::from_str::<serde_json::Value>(l).ok()
            .and_then(|v| v["date"].as_str().map(|d| d != today)).unwrap_or(true)
    }).collect();
    let mut out = kept.join("\n");
    if !out.is_empty() { out.push('\n'); }
    out.push_str(&rec.to_string());
    out.push('\n');
    std::fs::write(data_file("shadow_daily.jsonl"), out).map_err(|e| e.to_string())?;
    Ok(rec)
}

pub(crate) fn sleep_maintenance_native() -> Result<serde_json::Value, String> {
    let mut conn = Connection::open(data_file("memory.db")).map_err(|e| e.to_string())?;
    conn.execute_batch("PRAGMA busy_timeout=8000;").map_err(|e| e.to_string())?;
    // 归档表建表 + space_id/origin 补列（幂等迁移收口到 helper）
    ensure_archive_space_cols(&conn);
    let cutoff = (chrono::Utc::now()-chrono::Duration::days(30)).to_rfc3339();
    let mut plan: Vec<(String,String)> = {
        let mut st = conn.prepare("SELECT id,printf('低重要性(%.2f)且超30天',importance) FROM memories
            WHERE status='active' AND importance<0.2 AND datetime(created_at)<datetime(?)")
            .map_err(|e| e.to_string())?;
        let values = st.query_map([cutoff], |r| Ok((r.get(0)?,r.get(1)?)))
            .map_err(|e| e.to_string())?.flatten().collect();
        values
    };
    if let Ok(mut st) = conn.prepare("SELECT mem_ids,reason FROM flags WHERE kind='contradiction' AND status='open'") {
        let flags: Vec<(String,String)> = st.query_map([], |r| Ok((r.get(0)?,r.get(1)?)))
            .map_err(|e| e.to_string())?.flatten().collect();
        for (ids, reason) in flags {
            for id in serde_json::from_str::<Vec<String>>(&ids).unwrap_or_default() {
                plan.push((id,format!("矛盾未解决: {}",reason.chars().take(30).collect::<String>())));
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    plan.retain(|(id,_)| seen.insert(id.clone()));
    let protected: Vec<String> = plan.iter().filter_map(|(id,_)| {
        let kind: String = conn.query_row("SELECT type FROM memories WHERE id=? AND status='active'",[id],|r|r.get(0)).inspect_err(qr_noise).ok()?;
        PROTECTED_MEMORY_TYPES.contains(&kind.as_str()).then_some(id.clone())
    }).collect();
    plan.retain(|(id,_)| !protected.contains(id));
    // 镜像 origin 在归档 INSERT 前取好（真相源无 origin 列，唯一出处是 kernel.db
    // 镜像行；镜像无此行视为 python 导入）。kconn 复用：读 origin + 归档态同步。
    let kconn = Connection::open(kernel_db()).ok();
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    let now = now_utc();
    let mut archived = 0;
    for (id, reason) in &plan {
        let origin: Option<String> = kconn.as_ref().and_then(|kc| {
            kc.query_row("SELECT origin FROM memories WHERE id=?", [id], |r| r.get(0)).ok()
        });
        // 归档行携带真实 space_id（真相源同库直取）与 origin，恢复时原样还原归属
        let n = tx.execute("INSERT OR IGNORE INTO memory_archive(id,title,content,type,importance,labels,source_ref,created_at,archived_at,archive_reason,space_id,origin)
            SELECT id,title,content,type,importance,labels,source_ref,created_at,?,?,space_id,COALESCE(?,'python') FROM memories WHERE id=? AND status='active'",
            rusqlite::params![now,reason,origin,id]).map_err(|e| e.to_string())?;
        if n>0 { tx.execute("DELETE FROM memories WHERE id=?",[id]).map_err(|e|e.to_string())?; archived+=1;
            // 审计 ：镜像同步归档（与 forget_stale 同口径）
            if let Some(kc) = &kconn {
                let _ = kc.execute("UPDATE memories SET status='archived' WHERE id=?", [id]);
            } }
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(serde_json::json!({"plan_count":plan.len(),"archived":archived,"protected_skipped":protected}))
}

pub(crate) fn compact_memories_native() -> Result<serde_json::Value, String> {
    let enabled = read_config()["intelligence"]["memory_compaction"].as_bool().unwrap_or(false);
    if !enabled { return Ok(serde_json::json!({"skipped":"memory_compaction disabled"})); }
    compact_memories_core(
        // 生产 LLM 合并（提示词原样，保持原有行为）
        |source| {
            let sys = crate::prompts::prompt_for_space(crate::prompts::MEMORY_COMPACT_SYS, None, None);
            llm_chat(&sys, source, 300)
        },
        // 生产嵌入：gguf 存在性闸 + 共享嵌入器批量（注入式拆分先例 reprocess_file_with：
        // 生产走共享 Embedder，测试注假向量免真模型依赖）
        |texts| {
            if !Path::new(&gguf_path()).exists() {
                return Err("记忆压缩需要本地嵌入模型，请先下载索引模型".into());
            }
            let mut guard = shared_embedder().lock().map_err(|_| "嵌入器锁异常".to_string())?;
            // 坏 gguf → Err 上抛（core 半成功语义：嵌入不可用整趟 Err
            // 中止，原 load panic）；shared 保持 None 下次重试
            if guard.is_none() { *guard = Some(Embedder::load()?); }
            Ok(guard.as_mut().unwrap().embed(texts))
        },
    )
}

/// 压缩核心（可测注入版，先例 reprocess_file_with）：merge=组内 LLM 合并（None=该组
/// 放弃，静默降级契约）；embed=批量嵌入（Err=嵌入不可用，整趟 Err 上抛——注意仍晚于
/// 「proposals 为空」短路，与旧实现的 gguf 闸位次一致）。生产由 compact_memories_native
/// 注入真实现；测试注假合并/假向量免真 LLM/真模型依赖。
/// 写路径契约：≥3 条同空间 cosine>0.75 的旧低价值
/// 候选（active+importance<0.5+超30天+kernel 有 active 向量）为一组；组内旧记忆双库置
/// status='compacted'（kernel 侧 rev+1，行保留不删）；新合并记忆 mem_<uuid12> 双库
/// active 落位（labels='compacted'、type='fact'、importance=0.6、origin='desktop'、
/// source_ref=组员 id JSON、space 继承）+ outbox upsert 事件；kernel 连接 ATTACH
/// detail 单事务，任一步失败整体回滚。
fn compact_memories_core<M, E>(merge: M, embed: E) -> Result<serde_json::Value, String>
where M: Fn(&str) -> Option<String>, E: Fn(&[String]) -> Result<Vec<Vec<f32>>, String> {
    let detail = Connection::open(data_file("memory.db")).map_err(|e| e.to_string())?;
    let cutoff = (chrono::Utc::now()-chrono::Duration::days(30)).to_rfc3339();
    let candidates: Vec<(String,String,String)> = {
        let mut st = detail.prepare("SELECT id,content,space_id FROM memories WHERE status='active'
            AND importance<0.5 AND datetime(created_at)<datetime(?) ORDER BY id").map_err(|e|e.to_string())?;
        let values = st.query_map([cutoff],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))
            .map_err(|e|e.to_string())?.flatten().collect(); values
    };
    drop(detail);
    if candidates.len()<3 { return Ok(serde_json::json!({"skipped":format!("insufficient candidates ({} < 3)",candidates.len())})); }
    let kernel = Connection::open(kernel_db()).map_err(|e|e.to_string())?;
    let mut rows: Vec<(String,String,String,Vec<f32>)> = vec![];
    for (id,content,space) in candidates {
        if let Ok(blob) = kernel.query_row("SELECT vector FROM memories WHERE id=? AND status='active'",[&id],|r|r.get::<_,Vec<u8>>(0)) {
            rows.push((id,content,space,blob_to_vec(&blob)));
        }
    }
    if rows.len()<3 { return Ok(serde_json::json!({"skipped":format!("insufficient indexed candidates ({} < 3)",rows.len())})); }
    let mut used=std::collections::HashSet::new();
    let mut proposals: Vec<(Vec<String>,String,String)> = vec![];
    for i in 0..rows.len() {
        if used.contains(&i) { continue; }
        let mut group=vec![i];
        for j in i+1..rows.len() {
            if !used.contains(&j) && rows[i].2==rows[j].2 && cosine(&rows[i].3,&rows[j].3)>0.75 { group.push(j); }
        }
        if group.len()<3 { continue; }
        for idx in &group { used.insert(*idx); }
        let source=group.iter().map(|idx|format!("- {}",rows[*idx].1.chars().take(100).collect::<String>())).collect::<Vec<_>>().join("\n");
        if let Some(merged)=merge(&source) {
            if !merged.trim().is_empty() { proposals.push((group.iter().map(|idx|rows[*idx].0.clone()).collect(),merged,rows[i].2.clone())); }
        }
    }
    if proposals.is_empty() { return Ok(serde_json::json!({"candidates":rows.len(),"merged":0,"groups":0})); }
    // 批量嵌入（注入）：proposals 正文收集后一次 embed（每文本独立 context，与逐条逐位
    // 一致；zip 保序 → prepared 次序与旧逐条循环完全一致，落库/outbox 顺序不变）
    let texts: Vec<String> = proposals.iter().map(|(_,text,_)| text.clone()).collect();
    let vecs = embed(&texts)?;
    let mut prepared: Vec<(String,Vec<String>,String,String,Vec<u8>)> = vec![];
    for ((ids,text,space),v) in proposals.into_iter().zip(vecs) {
        prepared.push((format!("mem_{}",&uuid_v4()[..12]),ids,text,space,vec_to_blob(&v)));
    }
    let mut kernel=kernel;
    kernel.execute("ATTACH DATABASE ? AS detail",[data_file("memory.db")]).map_err(|e|e.to_string())?;
    let tx=kernel.transaction().map_err(|e|e.to_string())?;
    let mut merged=0;
    for (id,ids,text,space,vector) in &prepared {
        let title=format!("[压缩合并×{}]",ids.len());
        let source_ref=serde_json::to_string(ids).unwrap_or_default();
        tx.execute("INSERT INTO memories(id,title,content,type,importance,labels,source_ref,status,vector,origin,space_id,rev)
            VALUES(?,?,?,'fact',0.6,'compacted',?,'active',?,'desktop',?,1)",rusqlite::params![id,title,text,source_ref,vector,space]).map_err(|e|e.to_string())?;
        tx.execute("INSERT INTO detail.memories(id,title,content,type,importance,labels,source_ref,created_at,status,owner,last_confirmed,claim_status,importance_cap,relation,is_latest,valid_from,valid_to,cognitive_type,follow_up_at,supersedes,space_id)
            VALUES(?,?,?,'fact',0.6,'compacted',?,?,'active','shared',?,'asserted',1.0,'',1,'','','semantic','','',?)",
            rusqlite::params![id,title,text,source_ref,now_utc(),now_utc(),space]).map_err(|e|e.to_string())?;
        for old in ids {
            tx.execute("UPDATE memories SET status='compacted',rev=rev+1 WHERE id=?",[old]).map_err(|e|e.to_string())?;
            tx.execute("UPDATE detail.memories SET status='compacted' WHERE id=?",[old]).map_err(|e|e.to_string())?;
        }
        tx.execute("INSERT INTO outbox(event_id,space_id,object_type,object_id,op,base_revision,revision,payload,created_at)
            VALUES(?,?,'memory',?,'upsert',0,1,?,?)",rusqlite::params![format!("compact:{}",uuid_v4()),space,id,
            serde_json::json!({"title":title,"content":text,"type":"fact","importance":0.6}).to_string(),now_utc()]).map_err(|e|e.to_string())?;
        merged+=ids.len();
    }
    tx.commit().map_err(|e|e.to_string())?;
    Ok(serde_json::json!({"candidates":rows.len(),"merged":merged,"groups":prepared.len()}))
}

// 图谱与知识任务 Rust 原生（旧版实现 / 旧版实现 / 旧版实现 / wiki.top_entities 对拍迁移）----------
// v8 单库化：kg_* 与 community_summaries 归一落 kernel.db（entities.db 由启动迁移并入并改名），
// crystals/links 落 memory.db，Wiki 页落 data/wiki；kg 表变更后仍 bump kg_meta.graph_version
// （旧读侧进程契约已终止，字段保留仅作写侧缓存失效）。

/// 任务直跑结果 → JSON（错误不吞，对拍可诊断）
pub(crate) fn task_result_json(r: Result<serde_json::Value, String>) -> serde_json::Value {
    r.map_err(|e| serde_json::json!({"error": e})).unwrap_or_else(|v| v)
}

/// corpus/inbox（旧版实现 INBOX 同源：data 根的兄弟目录）
pub(crate) fn corpus_inbox_dir() -> std::path::PathBuf {
    std::path::PathBuf::from(data_root()).parent()
        .map(|p| p.join("corpus/inbox")).unwrap_or_else(|| "corpus/inbox".into())
}

/// 内容指纹——sha256 前 16 位十六进制（c: 前缀标记新口径，与旧 mtime:len 账本可判别）。
/// 触碰 mtime/重导不再误判变更（重导不触发全量重嵌重抽）。
/// mtime+size 短路缓存——语料 mb 级整读+哈希在首扫/全量刷新/账本对账路径重复付费，
/// 键=(path, mtime_nanos, len) 命中即免读免哈希。语义红线：mtime+size 均不变 ⇒ 内容哈希
/// 必相同才可复用（c: 口径不破坏）；元数据读不到（不存在/权限/时钟早于 epoch）一律不碰
/// 缓存直走重算。上限 4096，超限整体 clear（对齐 auth_fail_limiter 的清扫风格，防无界增长）。
/// #1（实际环境 观测表明）：Windows 文件 mtime 粒度受系统时钟节拍限制——
/// 同一节拍内多次写盘 mtime 相同，同长度不同内容（"正文内容 v1"→"v2"，均 15B）键不变
/// 命中旧指纹，红线
/// 「mtime+size 不变 ⇒ 内容不变」在 Windows 不成立。处置：Windows 关闭短路缓存
/// （始终读盘计算，正确性优先，代价仅重复哈希性能；见下 file_content_sig 的平台
/// 分支）；Unix mtime 纳秒级红线成立，缓存保留（macOS 零回归）。
pub(crate) const SIG_CACHE_CAP: usize = 4096;

pub(crate) fn sig_cache() -> &'static std::sync::Mutex<std::collections::HashMap<(String, u128, u64), String>> {
    static T: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<(String, u128, u64), String>>> =
        std::sync::OnceLock::new();
    T.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

pub(crate) fn file_content_sig(p: &std::path::Path) -> Option<String> {
    use sha2::{Digest, Sha256};
    #[cfg(unix)]
    let key = std::fs::metadata(p).ok().and_then(|md| {
        let ns = md.modified().ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|t| t.as_nanos())?;
        Some((p.to_string_lossy().into_owned(), ns, md.len()))
    });
    // #1：Windows mtime 节拍粒度内同长度重写不可分辨（见上方函数级注释），
    // 短路缓存不可用——key 恒 None=不查不插，始终读盘计算（等价于缓存未启用）
    #[cfg(not(unix))]
    let key: Option<(String, u128, u64)> = None;
    if let Some(k) = &key {
        if let Some(sig) = sig_cache().lock().unwrap_or_else(|e| e.into_inner()).get(k) {
            return Some(sig.clone());
        }
    }
    let bytes = std::fs::read(p).ok()?;
    let mut d = Sha256::new();
    d.update(&bytes);
    let hex: String = d.finalize().iter().map(|b| format!("{b:02x}")).collect();
    let sig = format!("c:{}", &hex[..16]);
    if let Some(k) = key {
        let mut m = sig_cache().lock().unwrap_or_else(|e| e.into_inner());
        if m.len() >= SIG_CACHE_CAP { m.clear(); }   // 超限整体清（对齐 auth_fail_limiter 清扫风格）
        m.insert(k, sig.clone());
    }
    Some(sig)
}

/// 旧口径指纹（mtime_nanos:len）——仅用于存量账本回退比对（升级首扫零重嵌迁移）
pub(crate) fn file_legacy_sig(p: &std::path::Path) -> Option<String> {
    let md = std::fs::metadata(p).ok()?;
    let ns = md.modified().ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|t| t.as_nanos()).unwrap_or(0);
    Some(format!("{ns}:{}", md.len()))
}

/// 账本指纹一致性（ingest_ledger/kg_ledger 共用）——新口径命中即未变；
/// 未命中但存量旧账与旧口径命中，视为未变（真内容未动，只待补账升新口径）。
/// 返回 None=文件不存在（orphan 口径，与未变/已变区分）。
pub(crate) fn ledger_sig_state(p: &std::path::Path, ledger_sig: &str) -> Option<bool> {
    let cur = file_content_sig(p)?;
    if cur == ledger_sig { return Some(true); }
    Some(file_legacy_sig(p).as_deref() == Some(ledger_sig))
}

/// kg 表并集 schema（v8 单库化）：真相源富列（aliases/sources/first_seen/updated_at/pagerank、
/// confidence/src_file）与 kernel 侧专属列（vector/archived/merged_into/space_id、created_by/updated_by）
/// 合一。CREATE TABLE IF NOT EXISTS 幂等——存量窄表不受影响，缺列由迁移的逐列探测补齐。
pub(crate) fn kg_init_schema(conn: &Connection) -> Result<(), String> {
    conn.execute_batch("PRAGMA busy_timeout=10000;
        CREATE TABLE IF NOT EXISTS kg_entities(
            name TEXT PRIMARY KEY, type TEXT DEFAULT '', desc TEXT DEFAULT '',
            aliases TEXT DEFAULT '[]', sources TEXT DEFAULT '[]',
            first_seen TEXT DEFAULT '', updated_at TEXT DEFAULT '',
            pagerank REAL DEFAULT 0, vector BLOB,
            archived INTEGER NOT NULL DEFAULT 0, merged_into TEXT NOT NULL DEFAULT '',
            space_id TEXT NOT NULL DEFAULT 'default');
        CREATE TABLE IF NOT EXISTS kg_relations(
            a TEXT, b TEXT, type TEXT DEFAULT '', desc TEXT DEFAULT '',
            source TEXT, weight REAL DEFAULT 1, confidence REAL DEFAULT 1,
            src_file TEXT DEFAULT '', invalid_at TEXT NOT NULL DEFAULT '',
            created_by TEXT NOT NULL DEFAULT '', updated_by TEXT NOT NULL DEFAULT '',
            PRIMARY KEY(a, b, type, source));
        CREATE TABLE IF NOT EXISTS kg_ledger(
            file TEXT PRIMARY KEY, sig TEXT, status TEXT DEFAULT 'done',
            n_ent INTEGER DEFAULT 0, n_rel INTEGER DEFAULT 0, updated_at TEXT);
        CREATE TABLE IF NOT EXISTS kg_failed(
            file TEXT PRIMARY KEY, error TEXT, n_retries INTEGER DEFAULT 0, last_at TEXT);
        CREATE TABLE IF NOT EXISTS kg_meta(key TEXT PRIMARY KEY, value TEXT);"
    ).map_err(|e| e.to_string())
}

/// 事实时效层：kg_relations 失效不删（invalid_at 空=有效；双时间图谱语义的边级子集）。
/// 读写两侧都先 ensure——存量库 ALTER 兼容。
pub(crate) fn kg_ensure_invalid_at(conn: &Connection) {
    let has: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('kg_relations') WHERE name='invalid_at'",
        [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    if has == 0 {
        conn.execute_batch(
            "ALTER TABLE kg_relations ADD COLUMN invalid_at TEXT NOT NULL DEFAULT '';").ok();
    }
}

/// v8 列探测+补列（v6 口径守卫惯例）：缺列才 ALTER，全守卫幂等。table/col/decl 均为内部常量。
pub(crate) fn kg_ensure_column(conn: &Connection, table: &str, col: &str, decl: &str) -> Result<(), String> {
    let has: i64 = conn.query_row(
        &format!("SELECT COUNT(*) FROM main.pragma_table_info('{table}') WHERE name='{col}'"),
        [], |r| r.get(0)).inspect_err(qr_noise).map_err(|e| e.to_string())?;
    if has == 0 {
        conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {decl};"))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// v8 并集 schema 兜底：fresh install 由 init_empty_storage 内联窄 DDL 先建 kg 表（且 v4 迁移的
/// 无条件 ALTER 依赖窄表），此处逐列补齐并集列；存量库缺列才 ALTER，幂等。表本体由 kg_init_schema 建。
pub(crate) fn kg_ensure_union_schema(conn: &Connection) -> Result<(), String> {
    kg_init_schema(conn)?;
    for (col, decl) in [
        ("aliases", "aliases TEXT DEFAULT '[]'"),
        ("sources", "sources TEXT DEFAULT '[]'"),
        ("first_seen", "first_seen TEXT DEFAULT ''"),
        ("updated_at", "updated_at TEXT DEFAULT ''"),
        ("pagerank", "pagerank REAL DEFAULT 0"),
        ("vector", "vector BLOB"),
        ("archived", "archived INTEGER NOT NULL DEFAULT 0"),
        ("merged_into", "merged_into TEXT NOT NULL DEFAULT ''"),
        ("space_id", "space_id TEXT NOT NULL DEFAULT 'default'"),
    ] { kg_ensure_column(conn, "kg_entities", col, decl)?; }
    for (col, decl) in [
        ("confidence", "confidence REAL DEFAULT 1"),
        ("src_file", "src_file TEXT DEFAULT ''"),
        ("desc", "desc TEXT DEFAULT ''"),
        ("invalid_at", "invalid_at TEXT NOT NULL DEFAULT ''"),
        ("valid_from", "valid_from TEXT NOT NULL DEFAULT ''"),
        ("invalidated_by", "invalidated_by TEXT NOT NULL DEFAULT ''"),
        ("created_by", "created_by TEXT NOT NULL DEFAULT ''"),
        ("updated_by", "updated_by TEXT NOT NULL DEFAULT ''"),
    ] { kg_ensure_column(conn, "kg_relations", col, decl)?; }
    Ok(())
}

/// 列交集整表搬运（先例 backup.rs restore）：只认本地 schema 已有的列名，绝不执行来源侧标识符。
/// replace=true 用 INSERT OR REPLACE（账本/元数据重跑幂等），false 用 INSERT OR IGNORE（协作列保留主库值）。
pub(crate) fn kg_copy_intersect(tx: &rusqlite::Transaction, table: &str, replace: bool) -> Result<usize, String> {
    let cols = |schema: &str| -> Result<Vec<String>, String> {
        let mut st = tx.prepare(&format!("PRAGMA {schema}.table_info({table})")).map_err(|e| e.to_string())?;
        let rows = st.query_map([], |r| r.get::<_, String>(1)).map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
    };
    let src = cols("kg_src")?;
    let dst = cols("main")?;
    if src.is_empty() || dst.is_empty() { return Ok(0); }
    let names = dst.iter().filter(|s| src.contains(s))
        .map(|s| format!("\"{}\"", s.replace('"', "\"\""))).collect::<Vec<_>>().join(",");
    if names.is_empty() { return Ok(0); }
    let verb = if replace { "INSERT OR REPLACE INTO" } else { "INSERT OR IGNORE INTO" };
    tx.execute(&format!("{verb} main.{table}({names}) SELECT {names} FROM kg_src.{table}"), [])
        .map_err(|e| format!("{table} 搬运回滚: {e}"))
}

/// v8 图谱库归一：entities.db（真相源，富列）并入 kernel.db（镜像，含向量/协作/空间列）。
/// 行集两边一致（kg_entities/kg_relations 按 name 对齐），合并 = 并集 schema + 富列回填；
/// 单事务全守卫幂等（缺列探测/INSERT OR IGNORE/REPLACE），可重跑收敛。
/// 路径/连接入参版可测（免 ST_HOME 竞态，同 settings_restore_file 惯例）；ATTACH 在 commit
/// 并入后显式 DETACH 再归档改名（ #2：Windows 禁止改名有打开句柄的文件，原「ATTACH
/// 后不 DETACH 由调用方 Drop 收尾」在 Windows 上致归档必败），调用方 Drop 收尾语义不变。
/// 返回 Ok(true)=已合并（源库改名归档）；Ok(false)=源不存在（fresh install 无可迁）。
pub(crate) fn kg_merge_entities_into_kernel(kernel: &Connection, entities_path: &str) -> Result<bool, String> {
    if !Path::new(entities_path).exists() { return Ok(false); }
    // 迁移前快照主库（一次性；先例 backup_create_api 的 VACUUM INTO，路径为内部派生常量）
    let kdb: String = kernel.query_row(
        "SELECT file FROM pragma_database_list WHERE name='main'", [], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    let snap = format!("{kdb}.pre-kg-merge-v8.snap");
    if !Path::new(&snap).exists() {
        // 先写 .tmp 再 rename 成正名：VACUUM 中途失败（磁盘满）留下的半成品会被
        // 下次重跑误当有效快照跳过——tmp 不是守卫认的名字，天然防毒化。
        // tmp 唯一名防互踩；固定名残骸只可能来自旧版本，顺手清一份
        let tmp = unique_tmp_name(&snap);
        let _ = std::fs::remove_file(format!("{snap}.tmp"));
        let tmpq = tmp.replace('\'', "''");
        kernel.execute(&format!("VACUUM INTO '{tmpq}'"), []).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &snap).map_err(|e| e.to_string())?;
    }
    // 只读挂源库（先例 backup.rs restore 的 file:...?mode=ro），ATTACH 后立刻开事务压锁窗口
    kernel.execute("ATTACH DATABASE ? AS kg_src",
        [format!("file:{entities_path}?mode=ro")]).map_err(|e| e.to_string())?;
    let tx = rusqlite::Transaction::new_unchecked(kernel, rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    // ① kg_entities：真相源 5 富列补列（v6 口径守卫）→ 补插主库缺的名字（vector 留 NULL 由 refresh 回填）
    // → 按 name 回填富列（COALESCE 保主库值：源 NULL 不覆盖；镜像专属列 vector/archived 等不触碰）
    for (col, decl) in [
        ("aliases", "aliases TEXT DEFAULT '[]'"),
        ("sources", "sources TEXT DEFAULT '[]'"),
        ("first_seen", "first_seen TEXT DEFAULT ''"),
        ("updated_at", "updated_at TEXT DEFAULT ''"),
        ("pagerank", "pagerank REAL DEFAULT 0"),
    ] { kg_ensure_column(&tx, "kg_entities", col, decl)?; }
    kg_copy_intersect(&tx, "kg_entities", false)?;
    tx.execute(
        "UPDATE main.kg_entities AS t SET
            aliases=COALESCE(s.aliases,t.aliases), sources=COALESCE(s.sources,t.sources),
            first_seen=COALESCE(s.first_seen,t.first_seen), updated_at=COALESCE(s.updated_at,t.updated_at),
            pagerank=COALESCE(s.pagerank,t.pagerank)
         FROM kg_src.kg_entities AS s WHERE s.name=t.name", []).map_err(|e| e.to_string())?;
    // ② kg_relations：confidence/src_file 补列 + 补插缺边 + 回填（desc/invalid_at/created_by/updated_by 保留主库值）
    for (col, decl) in [
        ("confidence", "confidence REAL DEFAULT 1"),
        ("src_file", "src_file TEXT DEFAULT ''"),
    ] { kg_ensure_column(&tx, "kg_relations", col, decl)?; }
    kg_copy_intersect(&tx, "kg_relations", false)?;
    tx.execute(
        "UPDATE main.kg_relations AS t SET
            confidence=COALESCE(s.confidence,t.confidence), src_file=COALESCE(s.src_file,t.src_file)
         FROM kg_src.kg_relations AS s
         WHERE s.a=t.a AND s.b=t.b AND s.type=t.type AND s.source=t.source",
        []).map_err(|e| e.to_string())?;
    // ③ 账本/元数据：主库建表（DDL 与 kg_init_schema 一致）+ 全量 INSERT OR REPLACE（重跑幂等）
    // ④ 失败死信/社区摘要：建表 + 列交集搬运（当前 0 行，防生产非 0）
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS kg_ledger(
            file TEXT PRIMARY KEY, sig TEXT, status TEXT DEFAULT 'done',
            n_ent INTEGER DEFAULT 0, n_rel INTEGER DEFAULT 0, updated_at TEXT);
         INSERT OR REPLACE INTO kg_ledger(file,sig,status,n_ent,n_rel,updated_at)
            SELECT file,sig,status,n_ent,n_rel,updated_at FROM kg_src.kg_ledger;
         CREATE TABLE IF NOT EXISTS kg_meta(key TEXT PRIMARY KEY, value TEXT);
         INSERT OR REPLACE INTO kg_meta(key,value) SELECT key,value FROM kg_src.kg_meta;
         CREATE TABLE IF NOT EXISTS kg_failed(
            file TEXT PRIMARY KEY, error TEXT, n_retries INTEGER DEFAULT 0, last_at TEXT);
         CREATE TABLE IF NOT EXISTS community_summaries(
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            community_key TEXT UNIQUE, summary TEXT, hub_entities TEXT, created_at TEXT);"
    ).map_err(|e| e.to_string())?;
    kg_copy_intersect(&tx, "kg_failed", false)?;
    kg_copy_intersect(&tx, "community_summaries", false)?;
    // ⑤ 旧代共现派生表：主库行更新（行数更多），只补缺的名字，绝不 DELETE/UPDATE 主库行
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS entities(name TEXT PRIMARY KEY, count INTEGER);
         CREATE TABLE IF NOT EXISTS cooccur(a TEXT, b TEXT, n INTEGER, PRIMARY KEY(a,b));"
    ).map_err(|e| e.to_string())?;
    kg_copy_intersect(&tx, "entities", false)?;
    kg_copy_intersect(&tx, "cooccur", false)?;
    // 版本号不在本函数写（LR 批 R 修正）：原事务尾无条件置
    // user_version = 8 是版本 12↔8 隔次启动摆动的根因——entities.db 归档改名持续
    // 失败的库上（本函数自预期的重试态，conn.rs 每次启动无条件重跑 merge），每次
    // 都把已过 v12 的库打回 8，v12 populate 回放复活、回滚语义被静默破坏。
    // conn.rs v8 迁移块已有 sver<8 门控写（F 修2 v6/v7/v10 同族「只升不降」），
    // 且覆盖面是本函数写入路径的超集（Ok(true)/Ok(false) 全覆盖、同样只在 merge
    // 成功后执行）；commit 与该门控写之间的崩溃窗口由幂等重试设计自愈（改名未
    // 发生 → 源仍在 → 下次启动重跑 merge 再补写版本号）。版本号统一收口迁移链。
    tx.commit().map_err(|e| e.to_string())?;
    // #2（实际环境 os error 32「另一个程序正在使用此文件」）：ATTACH 的 kg_src 在
    // 连接存活期持有 entities.db 打开句柄——Windows 不允许对有打开句柄的文件改名，
    // 归档 rename 必败（数据已并入但源不改名，每次启动重试同一失败）。commit 后数据
    // 已并入、kg_src 使命结束，显式 DETACH 释放句柄再改名。Unix 无此句柄限制（原名
    // 下 rename 本就成功），先 DETACH 再 rename 行为等价、零变化。DETACH 失败仅告警：
    // 此时 Windows 上 rename 会照旧失败并走「下次启动重试」自愈路径（幂等设计不变）。
    if let Err(e) = kernel.execute("DETACH DATABASE kg_src", []) {
        eprintln!("[migrate] kg_src DETACH 失败（数据已并入，归档改名可能重试）: {e}");
    }
    // 数据已并入：源库改名归档（幂等主守卫——重跑/历史半迁态据此判定收敛）。失败仅告警，下次启动重试。
    let stamp = chrono::Local::now().format("%Y%m%d");
    if let Err(e) = std::fs::rename(entities_path, format!("{entities_path}.merged-v8-{stamp}")) {
        eprintln!("[migrate] entities.db 改名归档失败（数据已并入，下次启动重试）: {e}");
    }
    // mode=ro 读取 WAL 库时 SQLite 仍会建 -shm/-wal 旁车（演练实测残留）——连带清理，改名才算收尾干净
    for sidecar in ["-shm", "-wal"] {
        let _ = std::fs::remove_file(format!("{entities_path}{sidecar}"));
    }
    Ok(true)
}

/// 二批·as-of 时间旅行：时区安全解析（'YYYY-MM-DD' 视作当日 00:00 UTC）。
/// created_at/invalid_at 可能带 +08:00 或 +00:00，字符串直比会错，必须解析成 instant 后比。
pub(crate) fn asof_instant(at: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    let t = at.trim();
    let canon = if t.len() == 10 { format!("{t}T00:00:00Z") } else { t.to_string() };
    chrono::DateTime::parse_from_rfc3339(&canon).ok().map(|d| d.with_timezone(&chrono::Utc))
}
pub(crate) fn ts_instant(s: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    if s.is_empty() { return None; }
    if let Ok(d) = chrono::DateTime::parse_from_rfc3339(s) { return Some(d.with_timezone(&chrono::Utc)); }
    // 兼容无 T 无时区的写入口径（Shutong 约定按 UTC）：'YYYY-MM-DD HH:MM:SS'（/ 期存量）
    chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").ok()
        .map(|n| chrono::DateTime::from_naive_utc_and_offset(n, chrono::Utc))
}
/// 失效/到期标记在 at 时点是否仍有效：空=一直有效；非空须严格晚于 at。
pub(crate) fn still_valid_at(mark: &str, at: chrono::DateTime<chrono::Utc>) -> bool {
    ts_instant(mark).map(|m| m > at).unwrap_or(true)
}
/// 生效标记在 at 时点是否已生效：空=一直在；非空须 <= at。
pub(crate) fn already_born_at(mark: &str, at: chrono::DateTime<chrono::Utc>) -> bool {
    ts_instant(mark).map(|m| m <= at).unwrap_or(true)
}

/// 记忆 as-of 行（链回放纯函数入参——双连接/路径入参可测纪律）
#[derive(Clone)]
pub(crate) struct MemAsOfRow {
    pub(crate) id: String, pub(crate) title: String, pub(crate) content: String,
    pub(crate) created_at: String, pub(crate) valid_from: String, pub(crate) valid_to: String,
    pub(crate) supersedes: String, pub(crate) labels: String,
    /// 身份空间过滤（root 场景空串照旧全量）
    #[allow(dead_code)]
    pub(crate) space_id: String,
}
/// 替代方向校验（as-of 回放读法）：as-of 把 supersedes 读作「载体=取代者、目标=被取代者」
/// （new→old），指针有效当且仅当载体真的比目标更晚创建。T1 已定案写路径方向为
/// 「被弃行.supersedes=保留行」（old→new，被弃行不一定比保留行旧——keep_older）：
/// 两类编码并存时本校验兜底——写路径向指针（载体更旧）按无效作废，保留行绝不被吞；
/// 互指脏数据（两向各一条，生产存量 1 对）只有 new→old 那条生效，链上两行不被同时吞掉。
pub(crate) fn supersedes_forwards(rows: &[MemAsOfRow], s: &MemAsOfRow) -> bool {
    match rows.iter().find(|t| t.id == s.supersedes) {
        Some(t) => match (ts_instant(&s.created_at), ts_instant(&t.created_at)) {
            (Some(a), Some(b)) => a > b,
            _ => true, // 时间不可比：保守按真替代处理
        },
        None => true, // 指向不存在的行：仍按替代计（防幽灵复活）
    }
}
/// supersedes 链回放：返回 at 时点的「现行版本」集合，附 later=当时之后才生效的替代者。
/// 规则：created_at<=at 且 valid 窗口覆盖 at 且未被「at 前已生效的新版」supersede。
pub(crate) fn mem_asof_replay(rows: &[MemAsOfRow], at: chrono::DateTime<chrono::Utc>)
    -> Vec<(MemAsOfRow, Option<(String, String)>)> {
    let replaced: std::collections::HashSet<&str> = rows.iter()
        .filter(|r| already_born_at(&r.created_at, at))
        .filter(|r| !r.supersedes.is_empty() && supersedes_forwards(rows, r))
        .map(|r| r.supersedes.as_str())
        .collect();
    let mut out = vec![];
    for r in rows {
        if !already_born_at(&r.created_at, at) { continue; }
        if !already_born_at(&r.valid_from, at) { continue; }
        if !still_valid_at(&r.valid_to, at) { continue; }
        if replaced.contains(r.id.as_str()) { continue; }
        // later：存在指向本行的有效替代版且其 created_at 在 at 之后（当时还不知道）
        let later = rows.iter()
            .filter(|s| s.supersedes == r.id && supersedes_forwards(rows, s)
                && !already_born_at(&s.created_at, at))
            .min_by_key(|s| s.created_at.clone())
            .map(|s| (s.id.clone(), s.title.clone()));
        out.push((r.clone(), later));
    }
    out
}

/// 二批：演化建议（adjudication_plans）并入统一审阅流——pending 且未过期者入 feed。
/// action→中文；dismissed/applied/expired 不列。conn 入参可测纪律。
pub(crate) fn review_plan_items(conn: &Connection, now: &str) -> Vec<serde_json::Value> {
    const ACTION_ZH: [(&str, &str); 5] = [
        ("keep_memory", "保留一条（吸收合并）"),
        ("keep_both_linked", "双留并互链"),
        ("supersede", "甲替代乙（版本链）"),
        ("merge", "合并为一条"),
        ("mark_unrelated", "标记无关"),
    ];
    let mut out = vec![];
    if let Ok(mut st) = conn.prepare(
        "SELECT plan_id, mem_a, mem_b, action, COALESCE(note,''), created_at, COALESCE(expires_at,'') \
         FROM adjudication_plans WHERE status='pending' ORDER BY created_at DESC LIMIT 20") {
        let rows: Vec<_> = st.query_map([], |r| Ok((
            r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?,
            r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, String>(5)?,
            r.get::<_, String>(6)?,
        ))).map(|it| it.filter_map(row_ok).collect()).unwrap_or_default();
        for (plan_id, mem_a, mem_b, action, note, created_at, expires_at) in rows {
            // expires_at 同为 +00:00 RFC3339 直比（apply 侧同口径）；空=不过期
            if !expires_at.is_empty() && expires_at.as_str() < now { continue; }
            // action 可能是复合值（如 keep_memory:mem_xxx），前缀匹配取中文
            let zh = ACTION_ZH.iter().find(|(k, _)| action.starts_with(*k)).map(|(_, v)| *v).unwrap_or("演化建议");
            out.push(serde_json::json!({"kind": "plan", "id": plan_id,
                "title": format!("演化建议 · {zh}"),
                "detail": if note.is_empty() { format!("{mem_a} ⇄ {mem_b}") }
                    else { format!("{note}（{mem_a} ⇄ {mem_b}）") },
                "created_at": created_at, "expires_at": expires_at,
                "uri": format!("mem://plan/{plan_id}"),
                "actions": ["apply", "dismiss"]}));
        }
    }
    out
}

/// 二批：learned 自动提议（insights 联动）——启发式小步版：矛盾/同构/重复洞察 → learned 候选。
/// 红线：证据必须反查到真实 active 记忆 id 才提议（evidence 文本按 '|' 切片、'：' 前是标题 LIKE 匹配），
/// 查不到一律跳过不造；≤3 条/次；同标题任意状态去重；提议只进 candidate，人工确认链不变。
pub(crate) fn rule_propose_from_insights(conn: &Connection) -> serde_json::Value {
    guidance_ensure(conn);
    let conf = |kind: &str| if kind == "矛盾" { 0.6 } else if kind == "同构" { 0.45 } else { 0.4 };
    let mut proposed: Vec<serde_json::Value> = vec![];
    let (mut scanned, mut skipped_dup, mut skipped_ev) = (0i64, 0i64, 0i64);
    let rows: Vec<(String, String)> = conn.prepare(
        "SELECT content, created_at FROM insights ORDER BY created_at DESC LIMIT 20")
        .and_then(|mut st| st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map(|it| it.filter_map(row_ok).collect()))
        .unwrap_or_default();
    for (content, created_at) in rows {
        if proposed.len() >= 3 { break; }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&content) else { continue };
        let (Some(kind), Some(insight)) = (v["kind"].as_str(), v["insight"].as_str()) else { continue };
        if !["矛盾", "同构", "重复"].contains(&kind) || insight.trim().is_empty() { continue; }
        scanned += 1;
        let title: String = insight.chars().take(40).collect();
        let dup: i64 = conn.query_row(
            "SELECT COUNT(*) FROM guidance_rules WHERE title=?", [&title],
            |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
        if dup > 0 { skipped_dup += 1; continue; }
        let ev_text = v["evidence"].as_str().unwrap_or_default();
        let mut ids: Vec<String> = vec![];
        for frag in ev_text.split('|') {
            let t = frag.split('：').next().unwrap_or("").trim();
            if t.chars().count() < 4 { continue; }
            let like = format!("%{}%", t.chars().take(20).collect::<String>());
            if let Ok(id) = conn.query_row(
                "SELECT id FROM memories WHERE status='active' AND title LIKE ?1 LIMIT 1",
                [&like], |r| r.get::<_, String>(0)) {
                if !ids.contains(&id) { ids.push(id); }
            }
            if ids.len() >= 3 { break; }
        }
        if ids.is_empty() { skipped_ev += 1; continue; }
        let day: String = created_at.chars().take(10).collect();
        let full = format!("{insight}\n\n（源自 {day} 洞察 · 证据原文：{}）",
            ev_text.chars().take(200).collect::<String>());
        if let Ok(r) = rules_add_on(conn, &serde_json::json!({
            "scope": "global", "kind": "learned", "title": title,
            "content": full, "evidence": ids, "confidence": conf(kind) }), "insight-agent") {
            proposed.push(serde_json::json!({"title": title, "rule": r, "evidence": ids}));
        }
    }
    serde_json::json!({"proposed": proposed.len(), "details": proposed, "scanned": scanned,
        "skipped_duplicate": skipped_dup, "skipped_no_evidence": skipped_ev})
}

pub(crate) fn kg_conn() -> Result<Connection, String> {
    // v8 单库化：图谱真相源已由启动迁移并入 kernel.db（entities.db 改名归档），kg_* 读写全走主库；
    // 幂等 DDL 打到主库，开销与原 entities.db 直开同量级。
    let c = Connection::open(kernel_db()).map_err(|e| e.to_string())?;
    // K-中3：补 busy_timeout——
    // kg_conn 内跑 DDL 写，与在途写并发时 SQLITE_BUSY 直接失败
    let _ = c.execute_batch("PRAGMA busy_timeout=8000;");
    kg_init_schema(&c)?;
    kg_ensure_invalid_at(&c);
    Ok(c)
}

/// 旧版实现 _norm_name 直译：去空白、去首尾标点、截 64 字符
pub(crate) fn kg_norm_name(name: &str) -> String {
    let squashed: String = name.chars().filter(|c| !c.is_whitespace()).collect();
    squashed.trim_matches(|c| "：:，,。.;；".contains(c)).chars().take(64).collect()
}

pub(crate) fn kg_src_priority(src: &str) -> i64 {
    match src { "nmem" => 4, "lightrag" => 3, "self" => 2, "cooccur" => 1, _ => 0 }
}

/// 旧版实现 upsert_entity 直译：源优先级合并（高优先级覆盖类型/描述，低优先级只在空时补）。
/// src_file 刻意不落（L23，评审 核实）：src_file 是 kg_relations 专属列，
/// kg_entities 并集 schema 无此列（见 kg_init_schema）且全仓无实体级 src_file 读方——
/// 参数保留只为 旧版实现 直译签名与调用点形态对齐，实体侧不记源文件。
pub(crate) fn kg_upsert_entity(conn: &Connection, name: &str, etype: &str, desc: &str,
                    source: &str, aliases: &[String], src_file: &str) -> Option<String> {
    let _ = src_file; // 语义见上：kg_relations 专属列，实体侧无处可落，显式丢弃
    let n = kg_norm_name(name);
    if n.chars().count() < 2 || n.chars().all(|c| c.is_ascii_digit()) { return None; }
    let now = now_utc();
    let row: Option<(String, String, String, String)> = conn.query_row(
        "SELECT type,desc,aliases,sources FROM kg_entities WHERE name=?", [&n],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).inspect_err(qr_noise).ok();
    let trunc = |s: &str, cap: usize| -> String { s.chars().take(cap).collect() };
    match row {
        None => {
            conn.execute("INSERT INTO kg_entities(name,type,desc,aliases,sources,first_seen,updated_at)
                VALUES(?,?,?,?,?,?,?)", rusqlite::params![n, trunc(etype,24), trunc(desc,2000),
                serde_json::to_string(aliases).unwrap_or_else(|_| "[]".into()),
                serde_json::to_string(&[source]).unwrap_or_else(|_| "[]".into()), now, now]).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
            Some(n)
        }
        Some((old_type, old_desc, old_aliases, old_sources)) => {
            let mut srcs: Vec<String> = serde_json::from_str(&old_sources).unwrap_or_default();
            if !srcs.iter().any(|s| s == source) { srcs.push(source.to_string()); }
            let cur_top = srcs.iter().filter(|s| s.as_str() != source)
                .map(|s| kg_src_priority(s)).max().unwrap_or(0);
            let new_top = kg_src_priority(source);
            let (etype2, desc2) = if new_top >= cur_top {
                (if trunc(etype,24).is_empty() { old_type.clone() } else { trunc(etype,24) },
                 if trunc(desc,2000).is_empty() { old_desc.clone() } else { trunc(desc,2000) })
            } else {
                (if old_type.is_empty() { trunc(etype,24) } else { old_type },
                 if old_desc.is_empty() { trunc(desc,2000) } else { old_desc.clone() })
            };
            let mut al: std::collections::BTreeSet<String> =
                serde_json::from_str(&old_aliases).unwrap_or_default();
            al.extend(aliases.iter().cloned());
            // desc 变更 → vector 置空交 refresh 重嵌：单库后无镜像同步段兜底，
            // 不置空会让实体永久顶着旧 desc 的向量
            let reembed = desc2 != old_desc;
            conn.execute(
                if reembed {
                    "UPDATE kg_entities SET type=?,desc=?,aliases=?,sources=?,updated_at=?,vector=NULL WHERE name=?"
                } else {
                    "UPDATE kg_entities SET type=?,desc=?,aliases=?,sources=?,updated_at=? WHERE name=?"
                },
                rusqlite::params![etype2, desc2, serde_json::to_string(&al.into_iter().collect::<Vec<_>>()).unwrap_or_else(|_| "[]".into()),
                serde_json::to_string(&srcs).unwrap_or_else(|_| "[]".into()), now, n]).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
            // 就地 UPDATE 不改 kg_stamp（COUNT/MAX(rowid) 盲区，见 kg_stamp 注）——
            // type/vector（reembed 置 NULL）变更均经本分支，故一律标脏下轮重灌；
            // INSERT 分支（新增/换 rowid）改戳自然失效，无须标。
            kg_resident_mark_reload();
            Some(n)
        }
    }
}

/// 旧版实现 upsert_relation 直译
#[allow(clippy::too_many_arguments)]
pub(crate) fn kg_upsert_relation(conn: &Connection, a: &str, b: &str, rtype: &str, desc: &str,
                      source: &str, weight: f64, confidence: f64, src_file: &str) {
    if a.is_empty() || b.is_empty() || a == b { return; }
    let rt: String = rtype.trim().to_lowercase().chars().take(32).collect();
    let d: String = desc.chars().take(500).collect();
    let sf: String = src_file.chars().take(120).collect();
    let has_valid_from: bool = conn
        .query_row("SELECT COUNT(*) FROM pragma_table_info('kg_relations') WHERE name='valid_from'", [], |r| r.get::<_, i64>(0))
        .unwrap_or(0) > 0;
    // ON CONFLICT 而非 REPLACE：语料重抽证实边存在 ≠ 业务上重新生效，invalid_at / valid_from 不被清
    if has_valid_from {
        conn.execute(
            "INSERT INTO kg_relations(a,b,type,desc,source,weight,confidence,src_file,valid_from)
             VALUES(?,?,?,?,?,?,?,?,?)
             ON CONFLICT(a,b,type,source) DO UPDATE SET
               desc=excluded.desc, weight=excluded.weight,
               confidence=excluded.confidence, src_file=excluded.src_file",
            rusqlite::params![a, b, rt, d, source, weight, confidence, sf, now_utc()],
        ).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
    } else {
        conn.execute(
            "INSERT INTO kg_relations(a,b,type,desc,source,weight,confidence,src_file)
             VALUES(?,?,?,?,?,?,?,?)
             ON CONFLICT(a,b,type,source) DO UPDATE SET
               desc=excluded.desc, weight=excluded.weight,
               confidence=excluded.confidence, src_file=excluded.src_file",
            rusqlite::params![a, b, rt, d, source, weight, confidence, sf],
        ).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
    }
}

/// v8 单库化：kg_relations 归一为 kernel.db 单表，失效一条 UPDATE 同时写 invalid_at+updated_by（协作留痕）。
/// 提为常量供单测共用同一字符串，防 schema 漂移再遗漏项（09-12 验收抓到的坑）。
pub(crate) const KG_INVALIDATE_SQL: &str =
    "UPDATE kg_relations SET invalid_at=?, updated_by=? WHERE a=? AND b=? AND type=? AND invalid_at=''";

/// 二批：边按 as-of 时点三分桶（纯函数可测；kg_invalidate 已单库单写，见上）。
/// still_valid=invalid_at 空或晚于 at（当时有效且未变/当时有效后来才失效——后者算「当时有效」）
/// 返回 (当时有效, 后来才失效) 两个桶；already_invalid（invalid_at<=at）不算当时有效不返回。
pub(crate) fn edges_asof_buckets(rows: &[(String, String, String, String)], at: chrono::DateTime<chrono::Utc>)
    -> (Vec<(String, String, String, String)>, Vec<(String, String, String, String)>) {
    let parse = |ts: &str| -> Option<chrono::DateTime<chrono::Utc>> {
        chrono::DateTime::parse_from_rfc3339(ts).ok().map(|t| t.with_timezone(&chrono::Utc))
            .or_else(|| chrono::NaiveDateTime::parse_from_str(ts, "%Y-%m-%d %H:%M:%S").ok().map(|n| n.and_utc()))
            .or_else(|| chrono::NaiveDate::parse_from_str(ts, "%Y-%m-%d").ok()
                .and_then(|d| d.and_hms_opt(0, 0, 0)).map(|n| n.and_utc()))
    };
    let mut valid = vec![];
    let mut later_invalid = vec![];
    for (a, b, t, inv) in rows {
        if inv.is_empty() { valid.push((a.clone(), b.clone(), t.clone(), inv.clone())); continue; }
        match parse(inv) {
            Some(ts) if ts > at => later_invalid.push((a.clone(), b.clone(), t.clone(), inv.clone())),
            Some(_) => {} // 当时已失效
            None => valid.push((a.clone(), b.clone(), t.clone(), inv.clone())), // 解析失败保守按有效
        }
    }
    (valid, later_invalid)
}

/// 失效一条事实边（v8 单库化：单库单表一条 UPDATE 同时写 invalid_at+updated_by；审计入 memory.db）。
/// 按 (a,b,type) 失效全部 source 变体；已失效幂等；bump graph_version（读侧缓存失效）。
pub(crate) fn kg_invalidate(a: &str, b: &str, rtype: &str, reason: &str, actor: &str) -> serde_json::Value {
    let Ok(conn) = kg_conn() else { return serde_json::json!({"error": "图谱库不可用"}); };
    let n = conn.execute(KG_INVALIDATE_SQL,
        rusqlite::params![now_utc(), actor, a, b, rtype]).map_err(|e| {
            log_event("warn", "kg-invalidate", &format!("UPDATE 失败: {e}")); e }).unwrap_or(0);
    if n > 0 {
        if !reason.trim().is_empty() {
            let has_ib: bool = conn
                .query_row("SELECT COUNT(*) FROM pragma_table_info('kg_relations') WHERE name='invalidated_by'", [], |r| r.get::<_, i64>(0))
                .unwrap_or(0) > 0;
            if has_ib {
                let _ = conn.execute(
                    "UPDATE kg_relations SET invalidated_by=?1 WHERE a=?2 AND b=?3 AND type=?4 AND invalidated_by=''",
                    rusqlite::params![reason.trim(), a, b, rtype],
                );
            }
        }
        conn.execute("INSERT OR REPLACE INTO kg_meta(key,value) VALUES('graph_version',?)",
            [uuid_v4()]).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
        let mc = mem_db();
        let _ = mc.execute(
            "INSERT INTO audit_log(ts,user,action,target_id,details) VALUES(datetime('now'),?,?,?,?)",
            rusqlite::params![actor, "kg.invalidate", format!("{a} -{rtype}- {b}"),
                serde_json::json!({"reason": reason, "n_sources": n}).to_string()]);
    }
    serde_json::json!({"ok": true, "invalidated": n})
}

/// kg_ledger 指纹与 ingest_ledger 同步切内容口径（sha256 前 16 位）——
/// 触碰 mtime/重导不再触发全量重抽；存量 mtime_ns:size 旧账由 kg_extract_pending 回退比对迁移
pub(crate) fn kg_file_sig(path: &std::path::Path) -> Option<String> {
    file_content_sig(path)
}

pub(crate) const KG_EXTRACT_SYS: &str = crate::prompts::KG_EXTRACT_SYS;

fn kg_system_prompt(extra: &str) -> String {
    let mut prompt = KG_EXTRACT_SYS.to_owned();
    for name in extra.split(',').map(str::trim) {
        if (1..=32).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_uppercase() || b == b'_') {
            prompt.push_str(&format!(" Optional entity type: {name}."));
        }
    }
    prompt
}

/// Build KG extraction system prompt constrained by `ontology.json` entity_types & relation keys.
pub(crate) fn kg_system_prompt_with_ontology(extra: &str, onto: &serde_json::Value) -> String {
    let mut prompt = kg_system_prompt(extra);
    let etypes: Vec<&str> = onto["entity_types"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str())
        .collect();
    if !etypes.is_empty() {
        prompt.push_str(&format!(" Prefer ontology entity types: [{}].", etypes.join("/")));
    }
    let rels: Vec<&str> = onto["relations"]
        .as_object()
        .map(|m| m.keys().map(String::as_str).collect())
        .unwrap_or_default();
    if !rels.is_empty() {
        prompt.push_str(&format!(" Prefer ontology relations: [{}].", rels.join("/")));
    }
    crate::prompts::prompt_for_space(&prompt, None, None)
}

#[test]
fn graph_prompt_extensions_are_optional() {
    assert_eq!(kg_system_prompt(" ,invalid,type!"), KG_EXTRACT_SYS);
    assert!(kg_system_prompt(" NOTE,DATA_SET ").ends_with(" Optional entity type: NOTE. Optional entity type: DATA_SET."));
    let onto = serde_json::json!({
        "entity_types": ["SERVICE", "RULE"],
        "relations": {"DEPENDS_ON": {}, "GUARDS": {}}
    });
    let p = kg_system_prompt_with_ontology("", &onto);
    assert!(p.contains("SERVICE/RULE"));
    assert!(p.contains("DEPENDS_ON"));
}

pub(crate) fn kg_extract_user(seg: &str) -> String {
    format!("文本：\n{seg}\n\n返回 JSON：{{\"entities\":[{{\"name\":\"...\",\"type\":\"...\",\"desc\":\"15字内\"}}],\
        \"relations\":[{{\"a\":\"实体名\",\"b\":\"实体名\",\"type\":\"关系词\",\"desc\":\"15字内\"}}]}}\
        实体最多12个，关系最多10条；无价值返回空数组。")
}

/// 首轮关闭思考，为结构化输出预留预算。
pub(crate) const KG_EXTRACT_MAX_TOKENS: i64 = 3000;

/// 重试时思考与 JSON 共享输出预算，需要更高的上限。
pub(crate) const KG_RESCUE_MAX_TOKENS: i64 = 12000;

/// 旧版实现 _chat_extract 直译：先整串 json.loads（防 chat_json 抢救命中内层数组丢 relations），失败再降级。
/// 改走 llm_chat_as_reason（原因穿透变体，purpose 仍 kernel_sync 入账口径
/// 不变）——首次 Err（闸拒/无供应商=NotSent；发出但失败=AttemptFailed）直接短路返回，不再做
/// llm_chat_json 第二次尝试：预算拒绝时第二次必拒，避免重复记录失败
///（log 本身留在 llm 层留痕，观感收敛靠此处短路，每文件 1 次）。旧「有响应但解析失败 → JSON
/// 抢救重试」路径原样保留。Ok(Null)=两轮都拿不到合法 JSON（调用方按该段未命中计）。
/// 首次调用关闭思考，仅在收到不可解析的输出时重试。
pub(crate) fn kg_chat_extract(seg: &str) -> Result<serde_json::Value, LlmSendError> {
    kg_chat_extract_with(seg,
        |sys, user, max_tokens| crate::llm::llm_chat_as_reason_think(sys, user, max_tokens, "kernel_sync", Some(false)),
        |sys, user, max_tokens| crate::agent::llm_chat_json_as(sys, user, max_tokens, "kernel_sync"))
}

/// kg_chat_extract 的注入版（两个调用点作闭包入参，单测免真模型/网络）：
/// first =（system, user, max_tokens）→ 文本或发送错误；rescue =（system, user, max_tokens）→ 宽松解析的 JSON。
fn kg_chat_extract_with<F, G>(seg: &str, first: F, rescue: G) -> Result<serde_json::Value, LlmSendError>
where F: Fn(&str, &str, i64) -> Result<String, LlmSendError>,
      G: Fn(&str, &str, i64) -> Option<serde_json::Value> {
    let onto = crate::kg::load_ontology();
    let sys = crate::prompts::prompt_for_space(
        &kg_system_prompt_with_ontology(&std::env::var("ST_KG_EXTRA_TYPES").unwrap_or_default(), &onto),
        None,
        None,
    );
    let instruction = format!("{sys}\n只输出 JSON，不要输出任何其他文字、注释或代码块标记。");
    let out = first(&instruction, &kg_extract_user(seg), KG_EXTRACT_MAX_TOKENS)?;
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(out.trim()) {
        if v.is_object() { return Ok(v); }
    }
    // 抢救调用带思考、上限 12000，单次最贵约 1.2 万 tokens——留痕便于对账抢救频率
    log_event("info", "kg", "图谱抽取首发未出合法 JSON，转抢救调用（带思考）");
    Ok(rescue(&sys, &kg_extract_user(seg), KG_RESCUE_MAX_TOKENS).unwrap_or(serde_json::Value::Null))
}

/// 供应商级不可用原因前缀——kg_extract_segments 的 Err
/// 以此开头时 kg_extract_pending 整轮中止且不落死信（区别于「该文件抽取失败」：供应商
/// 不可用重试无意义，旧实现照样 n_retries+1，三轮后队首文件全成死信——的
/// 766 条死信即此病灶）。
pub(crate) const KG_LLM_UNAVAILABLE_PREFIX: &str = "LLM 不可用：";

/// 有界轮软时限（秒）——limit.is_some 时启用。2400s < 队列 graph_index 硬超时
/// 3600s（queue_job_timeout_secs），给死信桥/落账/canon 尾步留余量：撞硬超时即标 failed
/// 且永不重试（ 病灶），软时限提前收尾则次日夜链照常续跑。
pub(crate) const KG_SOFT_DEADLINE_SECS: u64 = 2400;

/// 修：软时限随队列硬超时推导——默认硬超时 3600s → 2400s（与原定值一致）；
/// ST_QUEUE_TIMEOUT_SECS 全局覆盖小于默认值时按 2/3 收缩（否则软时限大于硬超时、静默失效，
/// 直接撞硬超时被标 failed 且永不重试）。下限 60s：极小超时值（仅测试会配）下不把有界轮
/// 变成零处理。纯函数供单测。
pub(crate) fn kg_soft_deadline_secs(hard: u64) -> u64 {
    KG_SOFT_DEADLINE_SECS.min(hard / 3 * 2).max(60)
}

/// 修：段间软时限命中标记——软时限原只在文件边界判断，单文件最坏
/// 3 段 × 供应商数 × 240s（两供应商 1440s）可超出软时限余量。到点后不再开新段，
/// 本文件不落任何账（半成品不记 done、不计失败），调用方按 truncated 收尾、次轮重来。
pub(crate) const KG_SOFT_DEADLINE_MARK: &str = "软时限到点：";

/// 文件级 Err 的整轮处置分类（纯函数）——Provider=供应商级整轮中止（原因透传）；
/// SoftDeadline=段间软时限到点，本文件不落账提前收尾；Continue=普通「该文件抽取失败」入死信。
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum KgFileErrAction { Provider(String), SoftDeadline, Continue }

pub(crate) fn kg_file_err_action(e: &str) -> KgFileErrAction {
    if e.starts_with(KG_LLM_UNAVAILABLE_PREFIX) { return KgFileErrAction::Provider(e.to_string()); }
    if e.starts_with(KG_SOFT_DEADLINE_MARK) { return KgFileErrAction::SoftDeadline; }
    KgFileErrAction::Continue
}

/// T3 纯函数映射（免环境单测）：LlmSendError → 供应商级不可用原因。
/// Some = 整轮中止（带 KG_LLM_UNAVAILABLE_PREFIX，不落死信）；None = 普通「发出但失败」，
/// 按该段未命中继续（保底文案仍「全段无响应」）。"auth" 短码由 （llm.rs HTTP 401/403
/// 细分）产生，此处以字符串字面量模式消费，编译不依赖 T1 落地顺序。
pub(crate) fn kg_llm_unavailable(e: LlmSendError) -> Option<String> {
    match e {
        LlmSendError::NotSent(reason) => Some(format!("{KG_LLM_UNAVAILABLE_PREFIX}{reason}")),
        LlmSendError::AttemptFailedWhy("auth") => Some(format!(
            "{KG_LLM_UNAVAILABLE_PREFIX}模型鉴权失败（HTTP 401/403），请检查模型 API Key")),
        LlmSendError::AttemptFailedWhy("send") => Some(format!(
            "{KG_LLM_UNAVAILABLE_PREFIX}模型服务不可达（网络错误）")),
        // AttemptFailed / 其余短码（timeout/http_status/parse/empty_content）：
        // 发出但该次未成，保持 语义按段未命中继续
        _ => None,
    }
}

/// 单文件抽取的纯解析结果（LLM 调用在事务外）
#[derive(Debug)]
pub(crate) struct KgFileOut {
    entities: Vec<(String, String, String)>,
    relations: Vec<(String, String, String, String)>,
}

/// Automatically invalidate active conflicting edges (never physically deleting history rows).
/// For functional relations (`belongs_to`, `owned_by`, `deployed_on`, `uses_version`, `status_is`),
/// any other active edge with the same `(a, rtype)` pointing to a different `b' != b` is stamped with
/// `invalid_at` and `invalidated_by`. For `replaces`/`supersedes`, active prior `a->b` edges of other
/// types are marked invalidated.
pub(crate) fn kg_auto_invalidate_conflicting_edges(
    conn: &Connection,
    a: &str,
    b: &str,
    new_rtype: &str,
    actor: &str,
) -> usize {
    let rt = new_rtype.trim().to_lowercase();
    if a.is_empty() || b.is_empty() || rt.is_empty() {
        return 0;
    }
    let cols: std::collections::HashSet<String> = conn
        .prepare("PRAGMA table_info(kg_relations)")
        .and_then(|mut st| {
            st.query_map([], |r| r.get::<_, String>(1))
                .map(|it| it.filter_map(row_ok).collect())
        })
        .unwrap_or_default();
    if !cols.contains("invalid_at") {
        return 0;
    }
    let has_ib = cols.contains("invalidated_by");
    let has_ub = cols.contains("updated_by");
    let marker = format!("superseded_by:{a}->{b}:{rt}");
    let now = now_utc();

    const FUNCTIONAL_RELS: &[&str] = &[
        "belongs_to", "owned_by", "deployed_on", "uses_version", "status_is",
    ];
    let has_ent_space: bool = conn
        .prepare("SELECT space_id FROM kg_entities WHERE 1=0")
        .is_ok();
    let space_filter = if has_ent_space {
        " AND COALESCE((SELECT e.space_id FROM kg_entities e WHERE e.name=kg_relations.a LIMIT 1),'default') = \
          COALESCE((SELECT e.space_id FROM kg_entities e WHERE e.name=?6 LIMIT 1),'default')"
    } else {
        ""
    };
    let mut set_parts = vec!["invalid_at=?1"];
    let mut params: Vec<&dyn rusqlite::ToSql> = vec![&now];
    if has_ib {
        set_parts.push("invalidated_by=?2");
        params.push(&marker);
    }
    if has_ub {
        let idx = params.len() + 1;
        set_parts.push(match idx {
            2 => "updated_by=?2",
            _ => "updated_by=?3",
        });
        params.push(&actor);
    }
    let a_idx = params.len() + 1;
    let b_idx = params.len() + 2;
    let rt_idx = params.len() + 3;
    let mut invalidated = 0usize;
    if FUNCTIONAL_RELS.contains(&rt.as_str()) {
        params.push(&a);
        params.push(&b);
        params.push(&rt);
        let sf = if has_ent_space {
            format!(
                " AND COALESCE((SELECT e.space_id FROM kg_entities e WHERE e.name=kg_relations.a LIMIT 1),'default') = \
                  COALESCE((SELECT e.space_id FROM kg_entities e WHERE e.name=?{a_idx} LIMIT 1),'default')"
            )
        } else {
            let _ = space_filter;
            String::new()
        };
        let sql = format!(
            "UPDATE kg_relations SET {} WHERE a=?{a_idx} AND type=?{rt_idx} AND b!=?{b_idx} AND COALESCE(invalid_at,'')=''{sf}",
            set_parts.join(", ")
        );
        if let Ok(n) = conn.execute(&sql, params.as_slice()) {
            invalidated += n;
        }
    } else if matches!(rt.as_str(), "replaces" | "supersedes") {
        params.push(&a);
        params.push(&b);
        let sql = format!(
            "UPDATE kg_relations SET {} WHERE a=?{a_idx} AND b=?{b_idx} AND type NOT IN ('replaces','supersedes') AND COALESCE(invalid_at,'')=''",
            set_parts.join(", ")
        );
        if let Ok(n) = conn.execute(&sql, params.as_slice()) {
            invalidated += n;
        }
    }
    invalidated
}

/// 旧版实现 extract_file：分段（≤3 段×8000 字符）→ LLM 抽取 → 归一实体/关系收集。
/// 正文 <80 字符返回空结果（仍记 ledger done）。失败返回 Err（调用方入死信）。
/// 无 deadline 包装（既有测试用；生产走 kg_extract_segments_until，故仅测试构建）
#[cfg(test)]
pub(crate) fn kg_extract_segments(path: &std::path::Path) -> Result<KgFileOut, String> {
    kg_extract_segments_until(path, None)
}

/// Prepare bounded KG extraction segments from raw file text, compacting bulky tool logs
/// in-memory before slicing into <=3 segments of 8000 chars.
pub(crate) fn kg_prepare_extract_segments(raw_file_text: &str) -> Vec<String> {
    let (_, body) = parse_frontmatter(raw_file_text);
    let body = body.trim();
    if body.chars().count() < 80 {
        return vec![];
    }
    let compacted = crate::session_index::offload_bulky_text_for_llm(body, 1);
    let chars: Vec<char> = compacted.chars().collect();
    let total = chars.len().min(8000 * 3);
    (0..total)
        .step_by(8000)
        .map(|i| chars[i..(i + 8000).min(total)].iter().collect())
        .collect()
}

/// 段间软时限版：deadline=Some 时每段开跑前判断，到点返回带
/// KG_SOFT_DEADLINE_MARK 前缀的 Err（调用方据此 truncated 收尾、本文件不落账）；None 行为不变。
pub(crate) fn kg_extract_segments_until(path: &std::path::Path,
    deadline: Option<std::time::Instant>) -> Result<KgFileOut, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("读取失败: {e}"))?;
    let segs = kg_prepare_extract_segments(&text);
    if segs.is_empty() {
        return Ok(KgFileOut { entities: vec![], relations: vec![] });
    }
    let onto = crate::kg::load_ontology();
    let known_entity_types: std::collections::HashSet<String> = onto["entity_types"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| {
            v.as_str()
                .or_else(|| v["name"].as_str())
                .map(|s| s.trim().to_lowercase())
                .filter(|s| !s.is_empty())
        })
        .collect();
    let mut entities: Vec<(String, String, String)> = vec![];
    let mut relations: Vec<(String, String, String, String)> = vec![];
    let mut llm_ok = 0usize;
    let seg_total = segs.len();
    for (i, seg) in segs.iter().enumerate() {
        // 修：段间也判软时限——已过点的段不再开跑（本文件结果整体作废，由调用方收尾）
        if let Some(d) = deadline {
            if std::time::Instant::now() >= d {
                return Err(format!("{KG_SOFT_DEADLINE_MARK}第 {} 段开跑前到点（共 {seg_total} 段），本文件未落账", i + 1));
            }
        }
        // 区分拒绝原因并按模型提供方细分：
        // NotSent（预算/无供应商等，请求未出网）与 auth/send（鉴权被拒/网络不可达）均为
        // 供应商级失败——带 KG_LLM_UNAVAILABLE_PREFIX 前缀穿透并短路整文件，调用方据此
        // 整轮中止且不落死信（映射纯函数 kg_llm_unavailable 单测钉口径）；其余
        // AttemptFailed*（timeout/http_status/parse/empty_content 等，发出但该次未成）
        // 保持按该段未命中继续，保底文案仍「全段无响应」。
        let out = match kg_chat_extract(&seg) {
            Ok(v) => v,
            Err(e) => match kg_llm_unavailable(e) {
                Some(reason) => return Err(reason),
                None => continue,
            },
        };
        if !out.is_object() { continue; }
        llm_ok += 1;
        for e in out["entities"].as_array().unwrap_or(&vec![]) {
            let name = e["name"].as_str().unwrap_or("");
            if name.is_empty() { continue; }
            let raw_et = e["type"].as_str().unwrap_or("").trim().to_lowercase();
            let etype = if !raw_et.is_empty()
                && (known_entity_types.is_empty() || known_entity_types.contains(&raw_et))
            {
                raw_et
            } else {
                String::new()
            };
            let edesc: String = e["desc"].as_str().unwrap_or("").trim().chars().take(240).collect();
            kg_upsert_entity_typed_staged(&mut entities, name, &etype, &edesc);
        }
        for r in out["relations"].as_array().unwrap_or(&vec![]) {
            let (a_raw, b_raw) = (r["a"].as_str().unwrap_or(""), r["b"].as_str().unwrap_or(""));
            if a_raw.is_empty() || b_raw.is_empty() { continue; }
            let (a, b) = (kg_norm_name(a_raw), kg_norm_name(b_raw));
            if a.is_empty() || b.is_empty() || a == b { continue; }
            let rtype = crate::kg::canonicalize_relation_type(&onto, r["type"].as_str().unwrap_or(""));
            let rdesc: String = r["desc"].as_str().unwrap_or("").trim().chars().take(300).collect();
            // 端点可能来自其他段落/文件：不存在则由统一落库阶段极简补齐
            relations.push((a, b, rtype, rdesc));
        }
    }
    // 不做静默降级（ 红线）：正文达标但 LLM 全段无响应 → Err 走死信重试，
    // 绝不产出空实体假 done（09-11 断档期曾批量产生 n_ent=0 的假账）。
    if seg_total > 0 && llm_ok == 0 {
        return Err("LLM 抽取不可用（全段无响应）".into());
    }
    Ok(KgFileOut { entities, relations })
}

/// 收集去重后的归一实体名（含类型/描述，落库统一在事务内做）
pub(crate) fn kg_upsert_entity_typed_staged(
    entities: &mut Vec<(String, String, String)>,
    name: &str,
    etype: &str,
    desc: &str,
) -> Option<String> {
    let n = kg_norm_name(name);
    if n.chars().count() < 2 || n.chars().all(|c| c.is_ascii_digit()) { return None; }
    if let Some(existing) = entities.iter_mut().find(|(en, _, _)| en == &n) {
        if existing.1.is_empty() && !etype.is_empty() {
            existing.1 = etype.to_string();
        }
        if existing.2.is_empty() && !desc.is_empty() {
            existing.2 = desc.to_string();
        }
    } else {
        entities.push((n.clone(), etype.to_string(), desc.to_string()));
    }
    Some(n)
}

/// 旧版实现 extract_pending 直译：跑所有账外/失败未超限文件，幂等可中断。
/// 每文件单事务（kg 写 + ledger + 死信清除一起提交，不留半成品）；死信满 3 → memory.db flags 待审。
/// N2 增量接缝（尾步）：本轮回灌的新实体（first_seen>=run_start）过一遍 LLM 语义归一
/// （~9K tokens/日量级，；门控/记账/回滚见 canon.rs N2 段）。
/// 有界轮（limit.is_some）自动启用软时限
/// KG_SOFT_DEADLINE_SECS；CLI 手动路径（bootstrap.rs kg-retry，(None, --reset)）保持
/// 无界、无软时限，行为不变。签名与既有返回键不变，新键只增（limit/truncated/aborted）。
pub(crate) fn kg_extract_pending(limit: Option<usize>, reset: bool) -> serde_json::Value {
    kg_extract_pending_with(limit, reset, limit.map(|_| KG_SOFT_DEADLINE_SECS))
}

/// T3 注入版（source_distill_batch_with 同款手法）：soft_secs 仅供测试注入（Some(0) 即
/// 触发截断路径），生产一律经 kg_extract_pending 包装。
pub(crate) fn kg_extract_pending_with(limit: Option<usize>, reset: bool, soft_secs: Option<u64>) -> serde_json::Value {
    let run_start = now_utc(); // N2：增量归一只取本轮新实体的下界（抽取链早于文件环）
    let t0 = std::time::Instant::now(); // T3：软时限计时起点
    let mut conn = match kg_conn() { Ok(c) => c, Err(e) => return serde_json::json!({"error": e}) };
    if reset {
        let _ = conn.execute("UPDATE kg_failed SET n_retries=0", []);
        let _ = conn.execute("UPDATE kg_ledger SET status='failed' WHERE status!='done'", []);
    }
    let files: Vec<std::path::PathBuf> = match std::fs::read_dir(corpus_inbox_dir()) {
        Ok(rd) => rd.flatten().map(|e| e.path()).collect(),
        Err(_) => vec![],
    };
    // rglob("*.md")：仅扫顶层 + 一层子目录（inbox 现状为平铺，保守覆盖）
    let mut all: Vec<std::path::PathBuf> = files.iter().filter(|p|
        p.extension().map(|x| x == "md").unwrap_or(false)).cloned().collect();
    for p in files {
        if let Ok(rd) = std::fs::read_dir(&p) {
            for e in rd.flatten() {
                let c = e.path();
                if c.extension().map(|x| x == "md").unwrap_or(false) { all.push(c); }
            }
        }
    }
    // 优先处理非会话文件，避免长时间积压。
    all.sort_by(|a, b| kg_is_session_path(a).cmp(&kg_is_session_path(b)).then_with(|| a.cmp(b)));
    all.dedup();
    let (mut done, mut failed) = (0i64, 0i64);
    let mut changed = false;
    let mut truncated = false;              // T3：因上限或软时限提前收尾
    let mut aborted: Option<String> = None; // T3：供应商级失败整轮中止原因
    // 修：同一软时限下传到段间（单文件最坏耗时超出余量时不再开新段）
    let deadline = soft_secs.map(|ss| t0 + std::time::Duration::from_secs(ss));
    for f in all {
        // T3 软时限：循环顶部判断，到点不再开新文件（给死信桥/落账/canon 尾步留余量，
        // 避免撞队列 3600s 硬超时被标 failed 且永不重试—— 病灶）
        if let Some(ss) = soft_secs {
            if t0.elapsed() >= std::time::Duration::from_secs(ss) { truncated = true; break; }
        }
        let name = f.file_name().map(|x| x.to_string_lossy().to_string()).unwrap_or_default();
        let sig = kg_file_sig(&f).unwrap_or_default();
        let row: Option<(String, String)> = conn.query_row(
            "SELECT sig,status FROM kg_ledger WHERE file=?", [&name], |r| Ok((r.get(0)?, r.get(1)?))).inspect_err(qr_noise).ok();
        if let Some((old_sig, status)) = &row {
            // 内容口径命中即跳过；存量旧账（mtime_ns:size）与旧口径命中=内容未动，
            // 只补账升新口径零重抽迁移，状态良好（done/imported）则继续跳过
            let unchanged = old_sig == &sig
                || file_legacy_sig(&f).as_deref() == Some(old_sig.as_str());
            if unchanged && old_sig != &sig {
                let _ = conn.execute("UPDATE kg_ledger SET sig=? WHERE file=?",
                    rusqlite::params![&sig, &name]).inspect_err(|e| log_event("warn", "db-write", &e.to_string()));
            }
            if unchanged && (status == "done" || status == "imported_lightrag") { continue; }
        }
        let retries: i64 = conn.query_row(
            "SELECT COALESCE(n_retries,0) FROM kg_failed WHERE file=?", [&name],
            |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
        if retries >= 3 { continue; }   // 死信封顶，留给 flags/人工
        let outcome = kg_extract_segments_until(&f, deadline);
        // 供应商级失败在开事务之前整轮中止——不写 kg_failed、不写 kg_ledger、failed
        // 不自增（文件保持原状态，模型恢复后次日照常重试；旧实现照样 n_retries+1，三轮后
        // 队首文件全成死信）；段间软时限到点同样不落账提前收尾（分类纯函数 kg_file_err_action）
        if let Err(e) = &outcome {
            match kg_file_err_action(e) {
                KgFileErrAction::Provider(reason) => { aborted = Some(reason); break; }
                KgFileErrAction::SoftDeadline => { truncated = true; break; }
                KgFileErrAction::Continue => {}
            }
        }
        let outcome_ok = outcome.is_ok();
        // 引入的致命漏 commit：tx 在闭包尾 drop 会回滚，所有抽取写入静默丢失
        // （09-12 试抽发现：done 计数正常但 ledger 无变化）。显式 commit 修复。
        let tx_res = conn.transaction().and_then(|tx| {
            let writes = match outcome {
                Ok(out) => {
                    let onto = crate::kg::load_ontology();
                    let type_map: std::collections::HashMap<&str, &str> = out
                        .entities
                        .iter()
                        .map(|(en, et, _)| (en.as_str(), et.as_str()))
                        .collect();
                    for (en, etype, edesc) in &out.entities {
                        kg_upsert_entity(&tx, en, etype, edesc, "self", &[], &name);
                    }
                    for (a, b, rtype, rdesc) in &out.relations {
                        let _ = kg_upsert_entity(&tx, a, "", "", "self", &[], &name);
                        let _ = kg_upsert_entity(&tx, b, "", "", "self", &[], &name);
                        if !rtype.is_empty() {
                            let at = type_map.get(a.as_str()).copied().unwrap_or("");
                            let bt = type_map.get(b.as_str()).copied().unwrap_or("");
                            for issue in crate::kg::validate_relation_typed(&onto, rtype, a, at, b, bt) {
                                if issue["code"] == "allow-mismatch" {
                                    log_event(
                                        "warn",
                                        "kg-ontology",
                                        &format!("{name}: {}", issue["msg"].as_str().unwrap_or("")),
                                    );
                                }
                            }
                            let _ = kg_auto_invalidate_conflicting_edges(&tx, a, b, rtype, &name);
                        }
                        kg_upsert_relation(&tx, a, b, rtype, rdesc, "self", 1.0, 1.0, &name);
                    }
                    let n_rel = out.relations.len() as i64;
                    let n_ent = out.entities.len() as i64;
                    tx.execute("INSERT OR REPLACE INTO kg_ledger(file,sig,status,n_ent,n_rel,updated_at)
                        VALUES(?,?, 'done',?,?,?)", rusqlite::params![name, sig, n_ent, n_rel, now_utc()])?;
                    tx.execute("DELETE FROM kg_failed WHERE file=?", [&name])?;
                    Ok::<(), rusqlite::Error>(())
                }
                Err(e) => {
                    let msg: String = e.chars().take(300).collect();
                    tx.execute("INSERT OR REPLACE INTO kg_failed(file,error,n_retries,last_at)
                        VALUES(?,?,COALESCE((SELECT n_retries FROM kg_failed WHERE file=?),0)+1,?)",
                        rusqlite::params![name, msg, name, now_utc()])?;
                    tx.execute("INSERT OR REPLACE INTO kg_ledger(file,sig,status,n_ent,n_rel,updated_at)
                        VALUES(?,?, 'failed',0,0,?)", rusqlite::params![name, sig, now_utc()])?;
                    Ok(())
                }
            };
            writes.and_then(|_| tx.commit())
        });
        match tx_res {
            Ok(()) if outcome_ok => { done += 1; changed = true; }
            Ok(()) => { failed += 1; changed = true; }
            Err(e) => { failed += 1; log_event("warn", "kg", &format!("事务失败 {name}: {e}")); }
        }
        if let Some(cap) = limit { if (done + failed) as usize >= cap { truncated = true; break; } }
    }
    // 死信满 3 → memory.db flags 待审（沿旧版死信模式）。
    // v8 修复存量 bug：kg_failed 在图谱库（现为 kernel.db 主库），曾在 memory.db 连接（mc）上
    // prepare 必失败被 if let Ok 吞掉——死信→flags 链路静默失效；查询改在 kg 连接上做，mc 只写 flags。
    let dead: Vec<(String, String)> = match conn.prepare("SELECT file,error FROM kg_failed WHERE n_retries>=3") {
        Ok(mut st) => st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map(|it| it.filter_map(row_ok).collect()).unwrap_or_default(),
        // msg_type 教训：降级路径必须留痕，不再静默吞错
        Err(e) => { eprintln!("[kg] 死信桥查询失败（flags 不会生成）: {e}"); vec![] }
    };
    // 审计 C-：写侧与查询侧同款留痕——open 失败/逐条 insert 失败不再静默
    //
    let mut wrote = 0usize;
    if !dead.is_empty() {
        match Connection::open(data_file("memory.db")) {
            Ok(mc) => {
                // 原 INSERT OR REPLACE INTO flags VALUES(?,…,?) 7 值对
                // 8 列表（flags 含 deferred_until，memory_aging_on/conn.rs 建表均有）必失败且
                // 被 .is_ok 吞 → kg 死信桥静默失效。改点名式 INSERT（列名显式列出，
                // memory_aging_on 同款写法；对 7 列旧表/8 列新表均兼容），失败 log_event 留痕。
                let _ = mc.execute_batch("CREATE TABLE IF NOT EXISTS flags(id TEXT PRIMARY KEY,kind TEXT,
                    mem_ids TEXT,reason TEXT,status TEXT DEFAULT 'open',created_at TEXT,expires_at TEXT,
                    deferred_until TEXT DEFAULT '')");
                for (file, err) in &dead {
                    let reason: String = format!("自研图谱抽取 3 次失败：{}", &err.chars().take(150).collect::<String>());
                    match mc.execute(
                        "INSERT OR REPLACE INTO flags(id,kind,mem_ids,reason,status,created_at,expires_at) VALUES(?,?,?,?,?,?,?)",
                        rusqlite::params![format!("kgf_{}", &file.chars().take(40).collect::<String>()),
                            "kg_dead_letter", serde_json::to_string(&[&file]).unwrap_or_default(),
                            reason, "open", now_utc(), Option::<String>::None]) {
                        Ok(_) => wrote += 1,
                        Err(e) => log_event("warn", "db-write",
                            &format!("kg 死信 flag 写入失败（{file}，下次抽取重试时再入）: {e}")),
                    }
                }
            }
            Err(e) => eprintln!("[kg] 死信桥写侧 memory.db 打开失败（{} 条死信未入 flags）: {e}", dead.len()),
        }
        if wrote < dead.len() {
            eprintln!("[kg] 死信桥 flags 写入 {}/{} 条（其余失败，下次抽取重试时再入）", wrote, dead.len());
        }
    }
    if changed {
        let _ = conn.execute("INSERT OR REPLACE INTO kg_meta(key,value) VALUES('graph_version',?)",
            [uuid_v4()]);
    }
    // N2增量归一尾步：本轮新实体（first_seen>=run_start）单批送
    // LLM 归一（高置信直写 entity_canon source='llm'，低置信入 flags 人工审）。门控
    // 默认 OFF（F 修1，R 评审#1）：ST_CANON_LLM_INCR=1 / config
    // canon_llm_incremental=true 才开（env 优先）——增量通道与全量批量同属 已确认
    // 后动作。任何失败在尾步内部留痕跳过（未记 seen 下轮自愈），绝不影响抽取主链的
    // 返回口径。
    // 供应商级中止时跳过 canon 尾步——增量归一同走 LLM，供应商不可用时再调用
    // 必然同样失败（白打且刷 warn）；置 skipped=llm_unavailable 与门控 OFF 的
    // {"skipped":"off"} 同形可辨。
    let canon_incr = match &aborted {
        Some(_) => {
            // 修：中止前已完成的文件其新实体本轮不做增量归一——增量口径按
            // first_seen>=本轮 run_start 取数，之后不再补归一；留痕不静默（全量批量跑可覆盖）
            if done > 0 {
                log_event("warn", "kg", &format!(
                    "图谱抽取供应商级中止：本轮 {done} 个文件的新实体未做增量归一（增量门控开着时需全量批量补归一）"));
            }
            serde_json::json!({"skipped": "llm_unavailable"})
        }
        None => crate::canon::canon_llm_incremental_tail(&conn, &run_start),
    };
    let mut out = serde_json::json!({"done": done, "failed": failed, "canon": canon_incr});
    // T3 只增键：limit（有界轮回显）/ truncated（本轮因上限或软时限收尾时为 true——
    // 仅表示「不是自然跑完」，不代表仍有积压；积压量以 kg_ledger 对收件箱的差值为准）/
    // aborted（仅供应商级中止时带，queue.rs quality_gate 消费落 degraded）
    if let Some(cap) = limit { out["limit"] = serde_json::json!(cap); }
    if truncated { out["truncated"] = serde_json::json!(true); }
    if let Some(reason) = &aborted { out["aborted"] = serde_json::json!(reason); }
    out
}

/// 会话语料文件判定（文件名含 -session-，如 -session-x-a1b2.md）——
/// 抽取排序非会话优先，高价值语料（codereview/lib/shutong）不被数千会话文件堵在队尾。
pub(crate) fn kg_is_session_path(p: &std::path::Path) -> bool {
    p.file_name().map(|x| x.to_string_lossy().contains("-session-")).unwrap_or(false)
}

/// 队列任务体：graph_index / kg_retry 共用（kg_retry 不重置死信计数，对齐 retry_failed(reset=False)）
/// T3 有界轮：per_round 三层配置（ST_KG_PER_ROUND > config kg_per_round > 默认 20，复用
/// agent.rs per_round_config 只读）——无界轮积压越大越容易撞 3600s 硬超时、超时后标
/// failed 且永不重试（ 病灶）；软时限随队列硬超时推导（
/// kg_soft_deadline_secs，默认 3600s → 2400s；全局覆盖变小时按比例收缩）。
/// 返回 JSON 追加 limit/truncated 键（任务页可对本轮是否提前收尾）。
pub(crate) fn kg_index_native() -> Result<serde_json::Value, String> {
    let per_round = crate::agent::per_round_config("ST_KG_PER_ROUND", "kg_per_round", 20);
    let soft = kg_soft_deadline_secs(crate::queue::queue_job_timeout_secs("graph_index"));
    let mut out = kg_extract_pending_with(Some(per_round), false, Some(soft));
    if let Some(e) = out.get("error").and_then(|e| e.as_str()) { return Err(e.to_string()); }
    if out.get("truncated").is_none() { out["truncated"] = serde_json::json!(false); }
    Ok(out)
}

/// intelligence 开关读取（含总闸，沿旧实现语义）
pub(crate) fn intel_enabled(key: &str) -> bool {
    let cfg = read_config();
    let intel = &cfg["intelligence"];
    if key != "background_intelligence" && !intel["background_intelligence"].as_bool().unwrap_or(true) {
        return false;
    }
    intel[key].as_bool().unwrap_or(false)
}

/// bg_features.community_summaries 直译：前 5 簇 AI 摘要，community_key 幂等。
/// 社区检测为 Rust 标签传播跑 entities.db 共现图（与 wiki_topics 同款已记录偏差：不移植 Louvain）。
pub(crate) fn community_summaries_native() -> Result<serde_json::Value, String> {
    if !intel_enabled("community_ai_summaries") {
        return Ok(serde_json::json!({"skipped": "community_ai_summaries disabled"}));
    }
    let conn = kg_conn()?;
    conn.execute_batch("CREATE TABLE IF NOT EXISTS community_summaries(
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        community_key TEXT UNIQUE, summary TEXT, hub_entities TEXT, created_at TEXT)")
        .map_err(|e| e.to_string())?;
    let communities = detect_communities_in(&conn);
    let mut created = 0;
    let now = now_utc();
    for comm in communities.iter().take(5) {
        let hubs: Vec<String> = comm["hubs"].as_array().map(|a|
            a.iter().filter_map(|h| h.as_str().map(String::from)).collect()).unwrap_or_default();
        if hubs.is_empty() { continue; }
        let mut key_hubs = hubs.iter().take(3).cloned().collect::<Vec<_>>();
        key_hubs.sort();
        let key = key_hubs.join("|");
        let exists: i64 = conn.query_row(
            "SELECT COUNT(*) FROM community_summaries WHERE community_key=?", [&key],
            |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
        if exists > 0 { continue; }
        // 收集该簇的记忆（memory.db active，hub 命中标题或正文前 200 字）
        let mut listing = format!("主题簇核心实体: {} ({}个实体)\n相关记忆:\n",
            hubs.iter().take(5).cloned().collect::<Vec<_>>().join(", "), comm["size"]);
        if let Ok(mc) = Connection::open(data_file("memory.db")) {
            let rows: Vec<(String, String)> = mc.prepare(
                "SELECT title,content FROM memories WHERE status='active' LIMIT 30")
                .and_then(|mut st| st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                    .map(|it| it.filter_map(row_ok).collect())).unwrap_or_default();
            let mut matched = 0;
            for (title, content) in rows {
                if matched >= 5 { break; }
                let head: String = content.chars().take(200).collect();
                if hubs.iter().take(3).any(|h| title.contains(h.as_str()) || head.contains(h.as_str())) {
                    listing.push_str(&format!("- {title}: {}\n", &content.chars().take(100).collect::<String>()));
                    matched += 1;
                }
            }
            listing = format!("主题簇核心实体: {} ({}个实体)\n相关记忆 {matched} 条:\n{}",
                hubs.iter().take(5).cloned().collect::<Vec<_>>().join(", "), comm["size"], listing.trim_end_matches('\n'));
        }
        let topic_sys = crate::prompts::prompt_for_space(crate::prompts::TOPIC_SUMMARY_SYS, None, None);
        let summary = llm_chat(&topic_sys, &listing, 1000);
        if let Some(s) = summary {
            if !s.trim().is_empty() {
                conn.execute("INSERT OR REPLACE INTO community_summaries(community_key,summary,hub_entities,created_at)
                    VALUES(?,?,?,?)", rusqlite::params![key, s,
                    serde_json::to_string(&hubs.iter().take(5).cloned().collect::<Vec<_>>()).unwrap_or_default(), now])
                    .map_err(|e| e.to_string())?;
                created += 1;
            }
        }
    }
    Ok(serde_json::json!({"communities": communities.len(), "summaries_created": created}))
}

/// 旧版实现 top_entities 直译：高频实体候选（过滤 SHA/工单/短名）
pub(crate) fn wiki_top_entities(conn: &Connection, n: usize) -> Vec<(String, i64)> {
    let rows: Vec<(String, i64)> = conn.prepare(
        "SELECT name,count FROM entities ORDER BY count DESC LIMIT ?")
        .and_then(|mut st| st.query_map([(n as i64) * 4], |r| Ok((r.get(0)?, r.get(1)?)))
            .map(|it| it.filter_map(row_ok).collect())).unwrap_or_default();
    let sha_re = regex::Regex::new(r"^[0-9a-f]{7,8}$").unwrap();
    let mut out = vec![];
    for (name, cnt) in rows {
        if sha_re.is_match(&name) || name.starts_with("工单") || name.chars().count() < 2 { continue; }
        out.push((name, cnt));
        if out.len() >= n { break; }
    }
    out
}

/// wiki_batch / wiki_regen 队列任务体：top 实体批量生成 Wiki（缓存命中即过）
pub(crate) fn wiki_batch_native() -> Result<serde_json::Value, String> {
    // v8 单库化：读主库 kg_entities（原直开 entities.db）
    let conn = kg_conn()?;
    let top = wiki_top_entities(&conn, 15);
    let (mut ok, mut fail, mut fallback) = (0i64, 0i64, 0i64);
    let mut names = vec![];
    for (name, _cnt) in &top {
        names.push(name.clone());
        let r = wiki_generate(name, false);
        if r.get("error").is_some() { fail += 1; }
        else if r.get("fallback").is_some() { fallback += 1; }
        else { ok += 1; }
    }
    Ok(serde_json::json!({"entities": names, "ok": ok, "fallback": fallback, "fail": fail}))
}

/// 旧版实现 find_clusters 直译参数。链式聚类（0.60 连边）自 增强项 起不再用于结晶任务，
/// 见文末「结晶按中心点分桶」一节；这里留任务入口的门槛与价值闸。
pub(crate) const CRYSTAL_MIN_CLUSTER: usize = 3;
pub(crate) const CRYSTAL_VALUE_GATE: i64 = 6;

/// 限制链式聚类产生的大簇，避免把弱关联的主题合并。
pub(crate) const CRYSTAL_SAME_TOPIC: f32 = 0.80;
pub(crate) const CRYSTAL_CLUSTER_COVERED: f32 = 0.50;
pub(crate) const CRYSTAL_UPDATE_NEW: f32 = 0.10;

/// 结晶对新簇的处置判定。
#[derive(Debug, PartialEq)]
pub(crate) enum CrystalDecision {
    /// 这一簇已有在册结晶、且新增不足 → 不动
    Covered,
    /// 这一簇还没有在册结晶 → 新建
    New,
    /// 原地更新 target（保留 id 与创建时间），不新增
    Update { target: String },
}

/// 新簇 vs 现有活跃结晶：按双向成员重叠判定新建 / 不动 / 原地更新。
/// `active` = (结晶 id, 成员 id)。已归档结晶不参与——它们的成员不算已收录（归档后
/// 才会自然重结晶），也不会被选为更新对象。
pub(crate) fn crystal_decide(cluster: &[String], active: &[(String, Vec<String>)]) -> CrystalDecision {
    use std::collections::HashSet;
    let c: HashSet<&String> = cluster.iter().collect();
    if c.is_empty() { return CrystalDecision::Covered; }
    // 整簇成员都已被活跃结晶收录 → 不重复总结（沿用原「已覆盖即跳过」语义，只是不再算归档结晶）
    let union: HashSet<&String> = active.iter().flat_map(|(_, m)| m.iter()).collect();
    if c.iter().all(|id| union.contains(*id)) { return CrystalDecision::Covered; }
    // 候选 = 双向都成立的结晶；取「收录了最多簇成员」的那颗（并列取 id 序，保证每晚结果确定）
    let mut same: Vec<(&String, usize, usize)> = active.iter()
        .filter(|(_, m)| !m.is_empty())
        .filter_map(|(cid, m)| {
            let inside = m.iter().filter(|id| c.contains(*id)).count();
            ((inside as f32 >= CRYSTAL_SAME_TOPIC * m.len() as f32)
                && (inside as f32 > CRYSTAL_CLUSTER_COVERED * c.len() as f32))  // 严格过半：恰好一半=簇长大了
                .then_some((cid, inside, m.len()))
        })
        .collect();
    same.sort_by(|a, b| (b.1, a.0).cmp(&(a.1, b.0)));
    match same.first().copied() {
        None => CrystalDecision::New,
        Some((target, inside, _)) => {
            let fresh = c.len() - inside;
            if (fresh as f32) < CRYSTAL_UPDATE_NEW * c.len() as f32 { CrystalDecision::Covered }
            else { CrystalDecision::Update { target: (*target).clone() } }
        }
    }
}

/// 结晶落库的结果。
#[derive(Debug, PartialEq)]
pub(crate) enum CrystalPersist {
    New { id: String },
    /// members = 更新后的全部成员；dropped = 删掉的旧语料文件数；chunk_fail = 检索块删除失败数
    Updated { id: String, members: Vec<String>, dropped: usize, chunk_fail: usize },
}

/// 反哺语料的文件名：日期 + 标题前 24 字 + 结晶 id 后 4 位。带 id 后缀是为了标题开头
/// 相同的结晶（如多颗「核心服务链路…」）同夜不写到同一个文件互相覆盖。
pub(crate) fn crystal_corpus_name(date: &str, title: &str, cid: &str) -> String {
    let slug: String = title.chars().map(|c| {
        if c.is_alphanumeric() || c == '-' || ('\u{4e00}'..='\u{9fff}').contains(&c) { c } else { '_' }
    }).take(24).collect();
    let slug = if slug.trim_matches('_').is_empty() { "crystal".to_string() } else { slug };
    let tail: String = cid.chars().rev().take(4).collect::<Vec<_>>().into_iter().rev().collect();
    format!("{date}-shutong-crystal-{slug}_{tail}.md")
}

/// 结晶落库（新建或原地更新），把「判定之后」的全部落库动作收在一处，便于不依赖模型测试：
/// 1) memory.db 单事务：结晶表 + links（+ 更新时的审计）——任一步失败整体回滚，旧结晶原样；
/// 2) 提交之后才清理被更新结晶的旧语料：先删文件再删其检索块（顺序反过来的话，块删了
/// 文件还在，下一轮 ingest 会把旧文件重新灌回来）；清理失败只记日志并计数回传，
/// 不回滚已提交的数据；
/// 3) 写新的反哺语料文件（type: crystal，随下轮 ingest 进入检索）：更新场景先落到
/// 不以 .md 结尾的临时名，清理完旧语料再改成正式名——直接写正式名会被清理一起删掉
/// （origin 与旧文件相同），而先删旧再写新的话，写失败（磁盘满）结晶文字就不在检索里了。
/// 更新时成员以本次为准（增强项 起不再取并集），保留 id 与创建时间，旧正文进 audit_log 留痕。
pub(crate) fn crystal_persist(
    mem: &Connection, kconn: Option<&Connection>, inbox: &Path, decision: &CrystalDecision,
    ids: &[String], title: &str, content: &str, score: i64, now: &str, date: &str,
) -> Result<CrystalPersist, String> {
    use rusqlite::OptionalExtension;
    let target = match decision {
        CrystalDecision::New => None,
        CrystalDecision::Covered => return Err("Covered 不该落库".into()),
        CrystalDecision::Update { target } => Some(target.as_str()),
    };
    // 先取旧正文（更新后就没了）；「查不到行」与「查询出错」分开报。
    // 成员替换、不取并集：按桶归属后成员是确定的，已经不在桶里的旧成员（被取代、改了内容）
    // 不该继续挂在结晶上——否则成员只增不减，结晶侧的「八成在新桶里」迟早不成立，同一桶出第二颗。
    let mut previous = serde_json::Map::new();
    let members: Vec<String> = ids.to_vec();
    if let Some(t) = target {
        let old: Option<(String, String, String)> = mem.prepare(
            "SELECT COALESCE(mem_ids,'[]'),COALESCE(title,''),COALESCE(content,'') FROM crystals WHERE id=?")
            .and_then(|mut st| st.query_row([t], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional())
            .map_err(|e| e.to_string())?;
        let (mj, ot, oc) = old.ok_or_else(|| format!("结晶 {t} 不存在"))?;
        let old_members: Vec<String> = serde_json::from_str(&mj).unwrap_or_default();
        let mut removed: Vec<String> = old_members.iter().filter(|m| !ids.contains(m)).cloned().collect();
        previous.insert("members_before".into(), serde_json::json!(old_members.len()));
        // 被移出的成员留痕（结构边已删，事后要靠这条还原）；最多记 200 个
        let removed_total = removed.len();
        removed.truncate(200);
        previous.insert("members_removed".into(), serde_json::json!({"count": removed_total, "ids": removed}));
        previous.insert("title".into(), serde_json::json!(ot));
        previous.insert("content".into(), serde_json::json!(oc));
    }
    let tx = mem.unchecked_transaction().map_err(|e| e.to_string())?;
    let id = match target {
        None => {
            let cid = format!("cry_{}", &uuid_v4()[..10]);
            tx.execute(
                "INSERT OR REPLACE INTO crystals(id,title,content,mem_ids,score,created_at,updated_at,archived) VALUES(?,?,?,?,?,?,?,0)",
                rusqlite::params![cid, title, content, serde_json::json!(ids).to_string(), score, now, now])
                .map_err(|e| e.to_string())?;
            cid
        }
        Some(t) => {
            tx.execute("UPDATE crystals SET title=?,content=?,mem_ids=?,score=?,updated_at=? WHERE id=?",
                rusqlite::params![title, content, serde_json::json!(members).to_string(), score, now, t])
                .map_err(|e| e.to_string())?;
            // 结构边按新成员重写（下面统一补）；旧成员的边先清掉
            tx.execute("DELETE FROM links WHERE dst=? AND relation='crystallized_from'", [t])
                .map_err(|e| e.to_string())?;
            tx.execute("INSERT INTO audit_log(ts,user,action,target_id,details) VALUES(?,'crystal_evolve','update',?,?)",
                rusqlite::params![now, t, serde_json::json!({"new_members": ids.len(),
                    "previous": previous}).to_string()])
                .map_err(|e| e.to_string())?;
            t.to_string()
        }
    };
    // links 幂等：更新场景下上面的 DELETE 已清掉旧边，这里按新成员重写
    for mid in ids {
        tx.execute("INSERT OR REPLACE INTO links(src,dst,relation,created_at) VALUES(?,?,?,?)",
            rusqlite::params![mid, id, "crystallized_from", now]).map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    // 以下为提交后的动作，失败不回滚 ——
    let corpus_path = inbox.join(crystal_corpus_name(date, title, &id));
    let body = format!(
        "---\nsource: shutong\ntype: crystal\ndate: {date}\nconfidential: internal\norigin: \"crystal:{id}\"\n---\n\n# {title}\n\n{content}\n");
    // 反哺 L0：写 corpus（type: crystal），随下轮 ingest 进入检索
    let write = |p: &Path| std::fs::write(p, &body).inspect_err(|e| {
        log_event("warn", "crystal", &format!("结晶语料文件写入失败 {}: {e}", p.display()));
    });
    let Some(t) = target else {
        let _ = write(&corpus_path);
        return Ok(CrystalPersist::New { id });
    };
    // 更新：新文件先落到临时名，旧语料清理完再改成正式名——新文件写不成（如磁盘满）
    // 就不删旧的，保证这颗结晶的文字始终在检索里有一份。
    // 临时名不以 .md 结尾，下面的清理扫描不会碰到它。
    let tmp = inbox.join(format!("{}.tmp", corpus_path.file_name().unwrap_or_default().to_string_lossy()));
    if write(&tmp).is_err() {
        return Ok(CrystalPersist::Updated { id, members, dropped: 0, chunk_fail: 0 });
    }
    // 旧语料：frontmatter 的 origin 指向本结晶的文件。先删文件再删其检索块——顺序反过来
    // （块删了文件还在）下一轮 ingest 会把旧文件重新灌回来。
    let mark = format!("origin: \"crystal:{t}\"");
    let (mut dropped, mut chunk_fail) = (0usize, 0usize);
    if let Ok(rd) = std::fs::read_dir(inbox) {
        for p in rd.flatten().map(|e| e.path()) {
            let name = p.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
            if !name.ends_with(".md") { continue; }
            // 只读文件头：frontmatter 在最前面，没必要整篇读入
            let mut buf = Vec::new();
            let head = std::fs::File::open(&p).and_then(|f| {
                use std::io::Read;
                f.take(1024).read_to_end(&mut buf)
            }).map(|_| String::from_utf8_lossy(&buf).to_string()).unwrap_or_default();
            if !head.contains(&mark) { continue; }
            if let Err(e) = std::fs::remove_file(&p) {
                log_event("warn", "crystal", &format!("结晶演进：旧语料文件删除失败 {name}: {e}"));
                continue;
            }
            dropped += 1;
            match kconn {
                Some(k) => if let Err(e) = k.execute("DELETE FROM chunks WHERE file=?", [&name]) {
                    chunk_fail += 1;
                    log_event("warn", "crystal", &format!("结晶演进：旧语料检索块删除失败 {name}: {e}"));
                },
                None => chunk_fail += 1,
            }
        }
    }
    if let Err(e) = std::fs::rename(&tmp, &corpus_path) {
        log_event("warn", "crystal", &format!("结晶语料文件改名失败 {}: {e}", corpus_path.display()));
    }
    Ok(CrystalPersist::Updated { id, members, dropped, chunk_fail })
}

// ═══ 增强项（收窄版，）：规则法模块归属——类名唯一锚点 ═══
// 规则照搬 P0 的度量脚本 旧版实现（140 条盲标样本：准确率 90%、全量覆盖 18%）。
// 带模块清单的语义归属量过（准确率 50.5%），不做。
// 目录：代码树里 src/main/java 下的 Java 类，顶层目录算一个模块；类简单名 → 出现它的顶层目录集合。
// 归属：记忆里出现的类名锚点，只落在一个服务模块的才算证据；证据都指向同一个模块才归属；
// 落在多个服务模块的歧义锚点只能用来排除。常用框架类、工具类不参与（停用词表）。
// 结果放旁表 memory_modules，检索不读它。

/// 模块目录：类简单名 → 出现它的顶层目录；哪些顶层目录是服务模块
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct ModuleCatalog {
    pub cls_mods: std::collections::BTreeMap<String, std::collections::BTreeSet<String>>,
    pub is_service: std::collections::BTreeMap<String, bool>,
    /// 目录规模（类总数、共享库个数）：落库的目录只存服务模块一侧，重跑时靠这两个数报规模
    pub classes_total: usize,
    pub libs: usize,
}


/// 不作锚点的常用类与框架名（P0 停用词表原样搬运，空白分隔）
const MODULE_ANCHOR_STOP: &str = "\
String Integer Long Boolean Double Object List Map Set ArrayList HashMap HashSet Date Optional Stream \
BigDecimal Objects Arrays Collections StringUtils CollectionUtils LoggerFactory Logger System Math Thread \
Exception RuntimeException IllegalArgumentException IllegalStateException NullPointerException StringBuilder Iterator \
Iterable ChronoUnit LocalDateTime LocalDate LocalTime Duration Instant SimpleDateFormat JSONObject JSONArray \
Override Deprecated SuppressWarnings RequestParam ResponseBody PostMapping GetMapping Transactional Resource Value \
Qualifier Autowired Bean Configuration Scheduled Test BeforeEach AfterEach Assert Mock InjectMocks assertNotNull \
assertTrue assertFalse assertEquals toString asList getValue setValue getName setName getLogger format valueOf \
append build collect toList stream filter forEach isPresent orElse getOrDefault getString getObject getBoolean \
getIntValue getLongValue println printStackTrace ResponseEntity HttpServletRequest HttpServletResponse HttpServlet \
RestTemplate ThreadPoolExecutor Executors CompletableFuture Runnable Callable FunctionalInterface Component \
Service Repository Controller Mapper Select Insert Update Delete Param ResultMap Results ParamType ResultType \
BaseTypeHandler Interceptor Filter WebMvcConfigurer HandlerInterceptor Retryable Async AsyncConfigurer \
EnableScheduling EnableFeignClients FeignClient EnableDiscoveryClient EnableTransactionManagement \
EnableConfigurationProperties ConditionalOnProperty Profile Primary Lazy Ordered Order Import Resource \
PropertySource Value";

fn module_anchor_stopped(tok: &str) -> bool {
    MODULE_ANCHOR_STOP.split_whitespace().any(|w| w == tok)
}

/// 遍历的条目数与深度上限：防指错的目录（挂载点、超大目录）把请求拖死
const MODULE_WALK_BUDGET: usize = 400_000;
const MODULE_WALK_DEPTH: usize = 48;
/// 判服务模块时单个文件最多读这么多字节
const MODULE_SNIFF_BYTES: u64 = 4_000_000;

/// 递归收集 Java 文件；跳过版本库、构建产物、依赖目录与符号链接（与 P0 脚本同一份跳过清单：
/// 只跳 .git / target / node_modules——多跳会把叫这个名字的顶层模块静默丢掉，）。
/// 只收普通文件：同名管道文件会让读操作卡住。条目数或深度触到上限时把 truncated 置真——
/// 静默截断会让 apply 落一份残缺的目录（补审低-4）。
fn collect_java_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>,
    budget: &mut usize, depth: usize, truncated: &mut bool) {
    if *budget == 0 || depth > MODULE_WALK_DEPTH {
        *truncated = true;
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut paths: Vec<_> = rd.filter_map(|e| e.ok()).map(|e| e.path()).collect();
    paths.sort();
    for p in paths {
        if *budget == 0 {
            *truncated = true;
            return;
        }
        *budget -= 1;
        let Ok(md) = p.symlink_metadata() else { continue };
        if md.file_type().is_symlink() { continue; }
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if md.is_dir() {
            if matches!(name, ".git" | "target" | "node_modules") { continue; }
            collect_java_files(&p, out, budget, depth + 1, truncated);
        } else if md.is_file() && name.ends_with(".java") {
            out.push(p);
        }
    }
}

fn path_has_src_main_java(rel: &std::path::Path) -> bool {
    let comps: Vec<&str> = rel.iter().map(|c| c.to_str().unwrap_or("")).collect();
    comps.windows(3).any(|w| w == ["src", "main", "java"])
}

/// 从代码树建模块目录。服务模块的判据：有 src/main/webapp/WEB-INF/web.xml，或任一主代码文件
/// 带 SpringBoot 启动注解 / 继承 SpringBootServletInitializer。
/// 目录不存在、找不到 src/main/java 下的 Java 类、识别不出服务模块 → Err（
/// 空目录若照常 apply 会把整张旁表清空）。
pub(crate) fn build_module_catalog(root: &std::path::Path) -> Result<ModuleCatalog, String> {
    build_module_catalog_with(root, MODULE_WALK_BUDGET)
}

/// 同上，条目数上限由调用方给（测试用小上限验证「触顶报错而不是静默截断」）
pub(crate) fn build_module_catalog_with(root: &std::path::Path, walk_budget: usize) -> Result<ModuleCatalog, String> {
    if !root.is_dir() {
        return Err(format!("代码树不是目录: {}", root.display()));
    }
    let mut files = Vec::new();
    let mut budget = walk_budget;
    let mut truncated = false;
    collect_java_files(root, &mut files, &mut budget, 0, &mut truncated);
    if truncated {
        return Err(format!("代码树太大：遍历的条目数超过上限 {walk_budget} 或目录层级超过 {MODULE_WALK_DEPTH}，请指到更具体的目录: {}",
            root.display()));
    }
    // 仓库根目录自己就是一个模块时（src 直接在根下），模块名取根目录名、模块目录就是根
    let root_name = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut cat = ModuleCatalog::default();
    let mut main_files: Vec<(String, std::path::PathBuf, std::path::PathBuf)> = Vec::new(); // (模块, 模块目录, 文件)
    for p in files {
        let Ok(rel) = p.strip_prefix(root) else { continue };
        if !path_has_src_main_java(rel) { continue; }
        let (module, module_dir) = match rel.components().next() {
            Some(c) if c.as_os_str() != "src" => {
                let m = c.as_os_str().to_string_lossy().into_owned();
                (m.clone(), root.join(&m))
            }
            _ => (root_name.clone(), root.to_path_buf()),
        };
        let simple = p.file_stem().and_then(|s| s.to_str()).unwrap_or("")
            .split('$').next().unwrap_or("").to_string();
        if simple.is_empty() { continue; }
        cat.cls_mods.entry(simple).or_default().insert(module.clone());
        cat.is_service.entry(module.clone()).or_insert(false);
        main_files.push((module, module_dir, p));
    }
    if cat.cls_mods.is_empty() {
        return Err(format!("代码树里没有找到 src/main/java 下的 Java 类: {}（只认 Java 类文件）", root.display()));
    }
    for (module, module_dir, p) in &main_files {
        if cat.is_service.get(module) == Some(&true) { continue; }
        let webxml = ["src", "main", "webapp", "WEB-INF", "web.xml"].iter()
            .fold(module_dir.clone(), |acc, seg| acc.join(seg));
        if webxml.exists() {
            cat.is_service.insert(module.clone(), true);
            continue;
        }
        // 先看大小再读；只读普通文件
        let Ok(md) = std::fs::metadata(p) else { continue };
        if !md.is_file() || md.len() > MODULE_SNIFF_BYTES { continue; }
        let Ok(bytes) = std::fs::read(p) else { continue };
        let text = String::from_utf8_lossy(&bytes);
        if text.contains("SpringBootApplication") || text.contains("SpringBootServletInitializer") {
            cat.is_service.insert(module.clone(), true);
        }
    }
    cat.classes_total = cat.cls_mods.len();
    cat.libs = cat.is_service.values().filter(|s| !**s).count();
    if cat.libs == cat.is_service.len() {
        return Err(format!("代码树里没有识别出服务模块（判据：src/main/webapp/WEB-INF/web.xml 或 SpringBoot 启动注解）: {}",
            root.display()));
    }
    Ok(cat)
}

/// P0 的类名锚点形态：首字母大写、至少两段、每段「大写开头 + 至少一个小写字母或数字」、总长 ≥ 5、
/// 大写字母 ≥ 2、不在停用词表（等价于正则 [A-Z][a-z0-9]+(?:[A-Z][a-z0-9]+)+）
fn is_pascal_anchor(tok: &str) -> bool {
    // 首字母必须大写：taskSubmitService 这类小写开头、中间带大写的词不是类名锚点
    if tok.len() < 5 || !tok.starts_with(|c: char| c.is_ascii_uppercase()) || module_anchor_stopped(tok) { return false; }
    let mut segs = 0usize;
    let mut upper = 0usize;
    let mut seg_has_lower = false;
    for (idx, c) in tok.char_indices() {
        if c.is_ascii_uppercase() {
            if idx > 0 && !seg_has_lower { return false; }
            segs += 1;
            upper += 1;
            seg_has_lower = false;
        } else if c.is_ascii_lowercase() || c.is_ascii_digit() {
            seg_has_lower = true;
        } else {
            return false;
        }
    }
    segs >= 2 && seg_has_lower && upper >= 2
}

/// 文本里的类名锚点（ASCII 标识符整词匹配，去重保序）
pub(crate) fn module_anchor_tokens(text: &str) -> Vec<String> {
    let b = text.as_bytes();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < b.len() {
        if !(b[i].is_ascii_alphabetic() || b[i] == b'_') { i += 1; continue; }
        let s = i;
        // 前一个字节是数字时这不是整词（3TaskEntry 里的 TaskEntry）：P0 的正则有前置环视，不收（补审低-3）
        if s > 0 && b[s - 1].is_ascii_digit() {
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') { i += 1; }
            continue;
        }
        while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') { i += 1; }
        let tok = &text[s..i];
        if is_pascal_anchor(tok) && !out.iter().any(|x| x == tok) {
            out.push(tok.to_string());
        }
    }
    out
}

/// 归属结论。reason：ok / no_unique_anchor（没有任何只落在一个服务模块的锚点）/
/// unique_conflict（证据指向多个模块）/ ambiguous_veto（歧义锚点排除了唯一候选）
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ModuleDecision {
    pub module: Option<String>,
    pub reason: &'static str,
    /// 定归属时依据的第一个锚点
    pub anchor: Option<String>,
    pub unique_anchors: usize,
}

pub(crate) fn module_decide(text: &str, cat: &ModuleCatalog) -> ModuleDecision {
    let mut uniq: Vec<(String, String)> = Vec::new();
    let mut ambig: Vec<Vec<String>> = Vec::new();
    for a in module_anchor_tokens(text) {
        let Some(mods) = cat.cls_mods.get(&a) else { continue };
        let sv: Vec<String> = mods.iter()
            .filter(|m| cat.is_service.get(*m).copied().unwrap_or(false)).cloned().collect();
        if sv.is_empty() {
            // 只在共享库里：不算证据
        } else if sv.len() == 1 {
            if !uniq.iter().any(|(x, _)| x == &a) { uniq.push((a, sv[0].clone())); }
        } else {
            ambig.push(sv);
        }
    }
    if uniq.is_empty() {
        return ModuleDecision { module: None, reason: "no_unique_anchor", anchor: None, unique_anchors: 0 };
    }
    let mut cands: Vec<&String> = uniq.iter().map(|(_, m)| m).collect();
    cands.sort();
    cands.dedup();
    if cands.len() > 1 {
        return ModuleDecision { module: None, reason: "unique_conflict", anchor: None, unique_anchors: uniq.len() };
    }
    let module = (*cands[0]).clone();
    // 歧义锚点只能用来排除：它的候选集不含该模块 → 冲突
    if ambig.iter().any(|s| !s.contains(&module)) {
        return ModuleDecision { module: None, reason: "ambiguous_veto", anchor: None, unique_anchors: uniq.len() };
    }
    ModuleDecision { module: Some(module), reason: "ok", anchor: Some(uniq[0].0.clone()), unique_anchors: uniq.len() }
}

/// 目录落库用的 JSON（只存服务模块的类名映射与共享库名，体积小）
pub(crate) fn module_catalog_to_json(cat: &ModuleCatalog) -> serde_json::Value {
    let classes: std::collections::BTreeMap<&String, Vec<&String>> = cat.cls_mods.iter()
        .map(|(k, v)| {
            // 只留服务模块——共享库不参与归属（module_decide 里本来就滤掉）
            let sv: Vec<&String> = v.iter()
                .filter(|m| cat.is_service.get(*m).copied().unwrap_or(false)).collect();
            (k, sv)
        })
        .filter(|(_, v)| !v.is_empty())
        .collect();
    let services: Vec<&String> = cat.is_service.iter().filter(|(_, s)| **s).map(|(m, _)| m).collect();
    serde_json::json!({"classes": classes, "services": services,
        "classes_total": cat.classes_total, "libs": cat.libs})
}

/// 从落库的 JSON 还原目录（共享库一侧不再需要）
pub(crate) fn module_catalog_from_json(v: &serde_json::Value) -> Option<ModuleCatalog> {
    let mut cat = ModuleCatalog::default();
    let classes = v.get("classes")?.as_object()?;
    for (name, mods) in classes {
        let set = mods.as_array()?.iter()
            .filter_map(|m| m.as_str().map(String::from)).collect::<std::collections::BTreeSet<_>>();
        cat.cls_mods.insert(name.clone(), set);
    }
    for m in v.get("services")?.as_array()?.iter().filter_map(|m| m.as_str()) {
        cat.is_service.insert(m.to_string(), true);
    }
    // 规模统计（旧版目录没有这两个键时退回按现存内容数）
    cat.classes_total = v.get("classes_total").and_then(|x| x.as_u64()).map(|n| n as usize)
        .unwrap_or(cat.cls_mods.len());
    cat.libs = v.get("libs").and_then(|x| x.as_u64()).map(|n| n as usize).unwrap_or(0);
    Some(cat)
}

/// 结晶演进：判定与落库。
#[cfg(test)]
mod t219_crystal_evolve_tests {
    use super::*;

    fn ids(prefix: &str, n: usize) -> Vec<String> { (0..n).map(|i| format!("{prefix}{i}")).collect() }
    fn active(cid: &str, m: Vec<String>) -> (String, Vec<String>) { (cid.to_string(), m) }

    #[test]
    fn cluster_with_an_existing_crystal_updates_it_in_place() {
        // 结晶 a 12 条全在新簇 20 条里（结晶侧 100%、簇侧 60%）→ 原地更新，不新增
        let cluster = ids("c", 20);
        let a = ids("c", 12);
        assert_eq!(crystal_decide(&cluster, &[active("a", a)]),
            CrystalDecision::Update { target: "a".into() });
    }

    #[test]
    fn update_needs_ten_percent_new_members() {
        let old = ids("c", 10);
        let mut cluster = old.clone();
        cluster.extend(ids("n", 1));                          // 新增 1/11 ≈ 9% < 10% → 不动
        assert_eq!(crystal_decide(&cluster, &[active("a", old.clone())]), CrystalDecision::Covered);
        cluster.push("n1".to_string());                      // 新增 2/12 ≈ 17% → 更新
        assert_eq!(crystal_decide(&cluster, &[active("a", old)]),
            CrystalDecision::Update { target: "a".into() });
    }

    #[test]
    fn crystal_mostly_outside_cluster_is_not_its_crystal() {
        // 结晶 10 条只有 7 条在新簇里（70% < 80%）→ 不是这一簇的结晶
        let old = ids("o", 10);
        let cluster: Vec<String> = (0..7).map(|i| format!("o{i}")).chain(ids("n", 3)).collect();
        assert_eq!(crystal_decide(&cluster, &[active("a", old)]), CrystalDecision::New);
    }

    /// 反例：聚类把绝大多数记忆连成一簇，大结晶的成员全在里面。
    /// 单向按「结晶成员在簇里」判会把主题各异的十几颗当成同一主题——簇侧覆盖必须也成立。
    #[test]
    fn giant_cluster_does_not_swallow_small_crystals() {
        // 簇 1000 条；大结晶 800 条（簇侧 80% ✓）、小主题结晶 20 条（簇侧 2% ✗，尽管结晶侧 100%）
        let cluster = ids("c", 1000);
        let big = ids("c", 800);
        let small = ids("c", 20);
        let r = crystal_decide(&cluster, &[active("small", small), active("big", big)]);
        assert_eq!(r, CrystalDecision::Update { target: "big".into() }, "只更新大结晶，小结晶不动也不并入");
        // 小主题自己的簇（4 条 + 1 条新增）：小结晶双向成立 → 原地更新；大结晶簇侧不成立
        let topic: Vec<String> = ids("t", 4).into_iter().chain(["t-new".to_string()]).collect();
        let r = crystal_decide(&topic, &[active("small", ids("t", 4)), active("big", ids("c", 800))]);
        assert_eq!(r, CrystalDecision::Update { target: "small".into() });
    }

    #[test]
    fn cluster_fully_covered_is_covered_even_when_split_across_crystals() {
        // 簇 10 条被两颗各收 5 条：整簇已全部收录 → 不动，不重复总结
        let cluster = ids("c", 10);
        let first: Vec<String> = cluster[..5].to_vec();
        let second: Vec<String> = cluster[5..].to_vec();
        assert_eq!(crystal_decide(&cluster, &[active("x", first.clone()), active("y", second)]),
            CrystalDecision::Covered);
        assert_eq!(crystal_decide(&cluster, &[active("x", first)]), CrystalDecision::New,
            "只收录一半 → 簇长大了，新建");
    }

    #[test]
    fn no_active_or_empty_inputs() {
        let cluster = ids("c", 5);
        assert_eq!(crystal_decide(&cluster, &[]), CrystalDecision::New, "无活跃结晶（或只有归档的）→ 新建");
        assert_eq!(crystal_decide(&cluster, &[active("empty", vec![])]), CrystalDecision::New,
            "空成员结晶不参与（防除零）");
        assert_eq!(crystal_decide(&[], &[active("a", cluster.clone())]), CrystalDecision::Covered, "空簇不动");
    }

    #[test]
    fn tie_picks_stable_id() {
        let cluster = ids("c", 20);
        assert_eq!(
            crystal_decide(&cluster, &[active("z", ids("c", 11)), active("b", ids("c", 11))]),
            CrystalDecision::Update { target: "b".into() }, "并列取 id 序，保证每晚结果确定");
    }

    fn fx() -> (Connection, Connection, std::path::PathBuf) {
        let m = Connection::open_in_memory().unwrap();
        m.execute_batch(
            "CREATE TABLE crystals(id TEXT PRIMARY KEY, title TEXT, content TEXT, mem_ids TEXT,
               score INTEGER, created_at TEXT, updated_at TEXT, archived INTEGER DEFAULT 0);
             CREATE TABLE audit_log(ts TEXT, user TEXT, action TEXT, target_id TEXT, details TEXT);
             CREATE TABLE links(src TEXT, dst TEXT, relation TEXT, created_at TEXT, PRIMARY KEY(src,dst,relation));
             INSERT INTO crystals VALUES('t','旧题','旧正文甲','[\"a\",\"b\"]',7,'2026-10-01T00:00:00Z','2026-10-01T00:00:00Z',0);
             INSERT INTO crystals VALUES('m1','被并','旧正文乙','[\"b\",\"c\"]',7,'2026-10-02T00:00:00Z','2026-10-02T00:00:00Z',0);
             INSERT INTO crystals VALUES('keep','无关','无关正文','[\"z\"]',7,'2026-10-03T00:00:00Z','2026-10-03T00:00:00Z',0);").unwrap();
        let k = Connection::open_in_memory().unwrap();
        k.execute_batch(
            "CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, text TEXT);
             INSERT INTO chunks(file,text) VALUES('2026-10-01-shutong-crystal-x.md','旧');").unwrap();
        let dir = std::env::temp_dir().join(format!("st_t219_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        let front = |cid: &str| format!("---\nsource: shutong\norigin: \"crystal:{cid}\"\n---\n\n# t\n\n正文\n");
        std::fs::write(dir.join("2026-10-01-shutong-crystal-x.md"), front("t")).unwrap();
        std::fs::write(dir.join("2026-10-02-shutong-crystal-y.md"), front("m1")).unwrap();
        std::fs::write(dir.join("2026-10-03-shutong-crystal-keep.md"), front("keep")).unwrap();
        std::fs::write(dir.join("2026-10-04-session-other.md"), "no origin here").unwrap();
        // 落库失败分支会写告警日志：钉到临时文件，否则日志落生产目录被 隔离守卫拦下
        crate::log::log_path_override_set(
            Some(std::env::temp_dir().join("st_t219_test.log").to_str().unwrap().to_string()));
        (m, k, dir)
    }

    fn files(dir: &std::path::Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir).unwrap().flatten()
            .map(|e| e.file_name().to_string_lossy().to_string()).collect();
        v.sort(); v
    }
    fn row(c: &Connection, id: &str) -> (String, String, String, i64, String) {
        c.query_row("SELECT title,content,mem_ids,archived,updated_at FROM crystals WHERE id=?", [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).unwrap()
    }
    fn upd(t: &str) -> CrystalDecision { CrystalDecision::Update { target: t.to_string() } }

    /// 更新的全部落库动作：
    /// 结晶表换成新正文与本次成员（不取并集）、成员边重写、审计留旧正文、旧语料文件与检索块删除、新语料文件写入。
    #[test]
    fn update_persists_everything_and_counts_as_update_only() {
        let (m, k, dir) = fx();
        let r = crystal_persist(&m, Some(&k), &dir, &upd("t"),
            &["c".to_string(), "d".to_string(), "e".to_string()], "新题", "新正文", 8,
            "2026-12-14T00:00:00Z", "2026-12-14").unwrap();
        assert!(matches!(&r, CrystalPersist::Updated { id, dropped: 1, chunk_fail: 0, members }
            if id == "t" && members == &["c", "d", "e"]), "{r:?}");
        assert!(!matches!(r, CrystalPersist::New { .. }), "更新不能被当成新建");
        let (title, content, mj, arch, updated_at) = row(&m, "t");
        assert_eq!((title.as_str(), content.as_str(), arch), ("新题", "新正文", 0));
        assert_eq!(mj, r#"["c","d","e"]"#, "成员以本次归属为准，不在桶里的旧成员不再保留");
        assert_eq!(updated_at, "2026-12-14T00:00:00Z");
        assert_eq!(row(&m, "m1"), ("被并".into(), "旧正文乙".into(), r#"["b","c"]"#.into(), 0, "2026-10-02T00:00:00Z".into()), "其他结晶原样不动");
        assert_eq!(row(&m, "keep").0, "无关");
        let created: String = m.query_row("SELECT created_at FROM crystals WHERE id='t'", [], |r| r.get(0)).unwrap();
        assert!(created.starts_with("2026-10-01"), "保留原创建时间: {created}");
        let links: i64 = m.query_row("SELECT COUNT(*) FROM links WHERE dst='t' AND relation='crystallized_from'", [], |r| r.get(0)).unwrap();
        assert_eq!(links, 3, "本次簇成员各补一条结构边");
        let (user, action, target, details): (String, String, String, String) = m.query_row(
            "SELECT user,action,target_id,details FROM audit_log", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap();
        let d: serde_json::Value = serde_json::from_str(&details).unwrap();
        assert_eq!((user.as_str(), action.as_str(), target.as_str()), ("crystal_evolve", "update", "t"));
        assert_eq!(d["previous"], serde_json::json!({"title": "旧题", "content": "旧正文甲", "members_before": 2,
            "members_removed": {"count": 2, "ids": ["a", "b"]}}), "旧正文、旧成员数与被移出的成员进审计留痕");
        assert_eq!(d["new_members"], 3);
        let left = files(&dir);
        assert_eq!(left.len(), 4, "删 1 个旧语料文件、新增 1 个新文件、不留临时文件: {left:?}");
        assert!(!left.contains(&"2026-10-01-shutong-crystal-x.md".to_string()), "旧语料文件已删");
        assert!(left.contains(&"2026-12-14-shutong-crystal-新题_t.md".to_string()), "新语料文件按「日期-标题-id后4位」落 inbox: {left:?}");
        let body = std::fs::read_to_string(dir.join("2026-12-14-shutong-crystal-新题_t.md")).unwrap();
        assert!(body.contains("origin: \"crystal:t\"") && body.contains("新正文"), "{body}");
        assert!(left.contains(&"2026-10-02-shutong-crystal-y.md".to_string()) && left.contains(&"2026-10-04-session-other.md".to_string()), "别人的文件不碰");
        let chunks: i64 = k.query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0)).unwrap();
        assert_eq!(chunks, 0, "旧语料的检索块一并删除");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 1 的回归：落库中途失败必须整体回滚——旧结晶、旧语料、旧检索块都原样，
    /// 不能出现「结晶表还是旧的、语料却已删」的半成品。
    #[test]
    fn update_rolls_back_everything_when_a_write_fails() {
        let (m, k, dir) = fx();
        m.execute_batch("DROP TABLE links; CREATE TABLE links(src TEXT);").unwrap();  // 缺列 → 写边必失败
        let err = crystal_persist(&m, Some(&k), &dir, &upd("t"), &["c".to_string()], "新题", "新正文", 8,
            "2026-12-14T00:00:00Z", "2026-12-14").unwrap_err();
        assert!(err.contains("links"), "{err}");
        assert_eq!(row(&m, "t").1, "旧正文甲", "结晶表回滚到旧正文");
        assert_eq!(row(&m, "t").4, "2026-10-01T00:00:00Z", "updated_at 未动");
        let audit: i64 = m.query_row("SELECT COUNT(*) FROM audit_log", [], |r| r.get(0)).unwrap();
        assert_eq!(audit, 0, "无审计残留");
        assert_eq!(files(&dir).len(), 4, "提交前失败 → 不删任何语料文件、不写新文件");
        let chunks: i64 = k.query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0)).unwrap();
        assert_eq!(chunks, 1, "检索块未动");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn update_missing_target_touches_nothing() {
        let (m, k, dir) = fx();
        let err = crystal_persist(&m, Some(&k), &dir, &upd("nope"), &["a".to_string()], "t", "c", 8, "now", "2026-12-14").unwrap_err();
        assert!(err.contains("不存在"), "{err}");
        assert_eq!(files(&dir).len(), 4, "目标不存在时不删任何文件");
        assert_eq!(row(&m, "t").1, "旧正文甲");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 提交后的清理失败不回滚、不吞：检索块删不掉要计数回传（调用方写日志）。
    #[test]
    fn chunk_delete_failure_is_counted_not_swallowed() {
        let (m, k, dir) = fx();
        k.execute_batch("DROP TABLE chunks;").unwrap();           // 检索块删除必失败
        let r = crystal_persist(&m, Some(&k), &dir, &upd("t"), &["c".to_string()], "新题", "新正文", 8,
            "2026-12-14T00:00:00Z", "2026-12-14").unwrap();
        assert!(matches!(&r, CrystalPersist::Updated { dropped: 1, chunk_fail: 1, .. }), "{r:?}");
        assert_eq!(row(&m, "t").1, "新正文", "已提交的数据不回滚");
        let r = crystal_persist(&m, None, &dir, &upd("t"), &["c".to_string()], "新题", "新正文2", 8,
            "2026-12-14T00:01:00Z", "2026-12-14").unwrap();
        assert!(matches!(&r, CrystalPersist::Updated { chunk_fail: 1, .. }), "没有内核库连接同样计数: {r:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn new_crystal_inserts_row_links_and_corpus_file() {
        let (m, k, dir) = fx();
        let ids = vec!["n1".to_string(), "n2".to_string(), "n3".to_string()];
        let r = crystal_persist(&m, Some(&k), &dir, &CrystalDecision::New, &ids, "全新主题", "全新正文", 7,
            "2026-12-14T00:00:00Z", "2026-12-14").unwrap();
        let CrystalPersist::New { id } = &r else { panic!("{r:?}") };
        assert!(id.starts_with("cry_") && id.len() == 14, "{id}");
        let (title, content, mj, arch, _) = row(&m, id);
        assert_eq!((title.as_str(), content.as_str(), arch), ("全新主题", "全新正文", 0));
        assert_eq!(mj, r#"["n1","n2","n3"]"#);
        assert_eq!(row(&m, "t").1, "旧正文甲", "不动既有结晶");
        let audit: i64 = m.query_row("SELECT COUNT(*) FROM audit_log", [], |r| r.get(0)).unwrap();
        assert_eq!(audit, 0, "新建不写演进审计");
        let links: i64 = m.query_row("SELECT COUNT(*) FROM links WHERE dst=?", [id], |r| r.get(0)).unwrap();
        assert_eq!(links, 3);
        assert!(files(&dir).iter().any(|f| f.starts_with("2026-12-14-shutong-crystal-全新主题_")), "写新语料文件");
        let chunks: i64 = k.query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0)).unwrap();
        assert_eq!(chunks, 1, "新建不碰别人的检索块");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 新文件写不成（这里让 inbox 路径不是目录）→ 不删旧语料，返回 dropped=0。
    #[test]
    fn update_keeps_old_corpus_when_new_file_cannot_be_written() {
        let (m, k, dir) = fx();
        let not_a_dir = dir.join("inbox-is-a-file");
        std::fs::write(&not_a_dir, "x").unwrap();
        let r = crystal_persist(&m, Some(&k), &not_a_dir, &upd("t"), &["c".to_string()], "新题", "新正文", 8,
            "2026-12-14T00:00:00Z", "2026-12-14").unwrap();
        assert!(matches!(&r, CrystalPersist::Updated { dropped: 0, chunk_fail: 0, .. }), "{r:?}");
        assert!(dir.join("2026-10-01-shutong-crystal-x.md").exists(), "旧语料文件还在（目录里另有本测试放的占位文件）");
        assert_eq!(row(&m, "t").1, "新正文", "结晶表已提交，不回滚");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn covered_cannot_be_persisted() {
        let (m, k, dir) = fx();
        assert!(crystal_persist(&m, Some(&k), &dir, &CrystalDecision::Covered, &["a".to_string()], "t", "c", 8, "now", "d").is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 原有问题：标题前 24 字相同的结晶同夜写到同一个文件互相覆盖。
    #[test]
    fn corpus_name_distinguishes_same_prefix_titles() {
        let a = crystal_corpus_name("2026-12-14", "核心服务链路：全链路演进与工程治理规律", "cry_1111aaaa");
        let b = crystal_corpus_name("2026-12-14", "核心服务链路：模块接入与任务调度的演进规律", "cry_2222bbbb");
        assert_ne!(a, b, "标题前缀相同、id 不同 → 文件名不同");
        assert!(a.ends_with("核心服务链路_全链路演进与工程治理规律_aaaa.md"), "{a}");
        assert_eq!(crystal_corpus_name("2026-12-14", "？？？", "cry_3333cccc"), "2026-12-14-shutong-crystal-crystal_cccc.md");
    }
}

/// 旧版实现 run 直译：聚类→查重→综合→落库→反哺 corpus。
/// 结晶演进：同一簇只保留一颗在册结晶，后续原地更新，不再逐颗追加。
/// 嵌入为 memory.db 活跃记忆现算（不依赖 kernel 向量同步）。
pub(crate) fn crystal_native() -> Result<serde_json::Value, String> {
    if !intel_on("crystallization") {
        return Ok(serde_json::json!({"skipped": "crystallization disabled"}));
    }
    let mem = Connection::open(data_file("memory.db")).map_err(|e| e.to_string())?;
    let rows = crystal_rows(&mem)?;
    if rows.len() < CRYSTAL_MIN_CLUSTER {
        return Ok(serde_json::json!({"clusters": 0, "made": 0, "updated": 0, "dropped_low_value": 0,
            "unchanged": 0, "unfinished": 0, "input": rows.len()}));
    }
    // 中心点只由重建接口拟合；没有中心点的夜晚不出结晶（改前在这里现聚类，99% 连成一簇）
    let cents = crystal_buckets_load(&mem)?;
    if cents.is_empty() {
        return Ok(serde_json::json!({"skipped": "尚无分桶中心", "input": rows.len(),
            "note": "先调 POST /api/v2/crystals/buckets/rebuild 拟合分桶"}));
    }
    // 软时限按任务的硬超时算，嵌入的时间也算在里面
    let t0 = std::time::Instant::now();
    let (vecs, fresh) = crystal_vectors(&mem, &rows)?;
    if fresh > 0 {
        log_event("warn", "crystal", &format!("结晶：{fresh} 条记忆在镜像库里没有向量，本次现嵌"));
    }
    let dim = vectors_dim(&vecs)?;
    if cents.iter().any(|c| c.len() != dim) {
        return Err("分桶中心的维度与嵌入维度不一致，请重新拟合分桶".into());
    }
    let soft = kg_soft_deadline_secs(crate::queue::queue_job_timeout_secs("crystal")).saturating_sub(t0.elapsed().as_secs());
    crystal_run_timed(&mem, &rows, &vecs, &cents, soft)
}

/// crystal 单轮 token 上限（env > config > 默认 100k；0=不设限）
fn crystal_run_tokens_cap() -> i64 {
    if let Ok(v) = std::env::var("ST_CRYSTAL_RUN_TOKENS") {
        if let Ok(n) = v.trim().parse::<i64>() { return n; }
    }
    read_config()["crystal_run_tokens"].as_i64().unwrap_or(100_000)
}

// 每条记忆只分配给余弦距离最近的中心。

/// 拟合时的目标桶大小（条）
pub(crate) const CRYSTAL_BUCKET_TARGET: usize = 90;
/// 单桶上限（条）：拟合时超过就二分；夜间喂给模型的清单最多带这么多条成员
pub(crate) const CRYSTAL_BUCKET_MAX: usize = 150;
/// 结晶正文上限（字）。原 300 字，近 12 天里 6 天输出顶到 3000 的上限。
pub(crate) const CRYSTAL_CONTENT_CHARS: usize = 600;
/// 结晶单次调用的输出 token 上限（原 3000）
pub(crate) const CRYSTAL_MAX_TOKENS: i64 = 4000;
/// 低分桶的重试间隔（天）：打分不过关的桶隔这么久再试，免得每晚白烧、还挤占排在后面的桶。
/// 打分带随机性，隔太久等于把边缘桶判了死刑；头几晚看 made 与 dropped_low_value 的比例再调。
const CRYSTAL_LOW_VALUE_BACKOFF_DAYS: i64 = 3;
const CRYSTAL_K_MIN: usize = 10;
const CRYSTAL_K_MAX: usize = 160;
const CRYSTAL_KMEANS_ITERS: usize = 25;
const CRYSTAL_KMEANS_SEED: u64 = 0x9E37_79B9_7F4A_7C15;

/// 结晶的输入行：(id, 标题, 正文, 创建时间, 类型)
type CrystalRow = (String, String, String, String, String);

/// 分桶中心表（真相库）：seq 即桶号；members 是拟合时的成员数，只用于报数
pub(crate) const CRYSTAL_BUCKETS_DDL: &str = "CREATE TABLE IF NOT EXISTS crystal_buckets(
    seq INTEGER PRIMARY KEY, dim INTEGER NOT NULL, centroid BLOB NOT NULL, members INTEGER NOT NULL, created_at TEXT NOT NULL)";

/// 上一代中心的留底表：重新拟合时把被换掉的那一代整体挪进来，只留一代
pub(crate) const CRYSTAL_BUCKETS_PREV_DDL: &str = "CREATE TABLE IF NOT EXISTS crystal_buckets_prev(
    seq INTEGER PRIMARY KEY, dim INTEGER NOT NULL, centroid BLOB NOT NULL, members INTEGER NOT NULL,
    created_at TEXT NOT NULL, retired_at TEXT NOT NULL)";

/// 结晶的输入：已归类（类型不是 note）的活跃记忆。未归类笔记不进结晶。
fn crystal_rows(mem: &Connection) -> Result<Vec<CrystalRow>, String> {
    Ok(mem.prepare(
        "SELECT id,title,content,COALESCE(created_at,''),COALESCE(type,'') FROM memories \
         WHERE status='active' AND COALESCE(type,'')<>'note' ORDER BY id")
        .map_err(|e| e.to_string())?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
        .map_err(|e| e.to_string())?.flatten().collect())
}

/// 结晶输入的向量（已归一化，rows 行序即 vecs 下标序）：直接取镜像库里现成的——写入时就是用
/// 同一个嵌入器对正文嵌的，与现嵌逐位一致；镜像里缺的才现嵌（走让出锁的批量入口）。
/// 改前每次把全部输入重新嵌一遍：约 5 千条要十来分钟，重建接口要等，夜间任务的软时限
/// 也被它占掉一半。
/// 把已有的向量按行清单排成有序输出（全部归一化）：表里没有或为空的留空，交给调用方现嵌。
/// 单独成纯函数是因为行序错位这类错误不会报错、只会悄悄分错桶。
fn align_vectors(rows: &[CrystalRow], have: &mut std::collections::HashMap<String, Vec<f32>>) -> Vec<Vec<f32>> {
    rows.iter().map(|r| {
        let mut v = have.remove(&r.0).unwrap_or_default();
        normalize(&mut v);
        v
    }).collect()
}

/// 全部向量非空且维度一致时返回维度。缺向量的行夜间会悄悄归进 0 号桶、重建时会把空中心
/// 存进表，所以在这里就报错。
fn vectors_dim(vecs: &[Vec<f32>]) -> Result<usize, String> {
    let dim = vecs.first().map(|v| v.len()).unwrap_or(0);
    if vecs.iter().any(|v| v.is_empty()) {
        return Err("有记忆没有向量（镜像里缺、现嵌也没出），请先重建索引".into());
    }
    if vecs.iter().any(|v| v.len() != dim) {
        return Err("记忆向量的维度不一致，请先重建索引".into());
    }
    Ok(dim)
}

/// 结晶输入的向量（已归一化，rows 行序即 vecs 下标序）：直接取镜像库里现成的——写入时就是用
/// 同一个嵌入器对正文嵌的，与现嵌逐位一致；镜像里缺的才现嵌（走让出锁的批量入口）。
/// 改前每次把全部输入重新嵌一遍：约 5 千条要十来分钟，重建接口要等，夜间任务的软时限
/// 也被它占掉一半。返回 (向量, 现嵌的条数)——镜像库打不开时会整批现嵌，这个数让人看得见。
fn crystal_vectors(mem: &Connection, rows: &[CrystalRow]) -> Result<(Vec<Vec<f32>>, usize), String> {
    let _ = mem;
    if rows.is_empty() { return Ok((vec![], 0)); }
    let mut have: std::collections::HashMap<String, Vec<f32>> = Default::default();
    if let Ok(k) = Connection::open_with_flags(kernel_db(), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY) {
        if let Ok(mut st) = k.prepare("SELECT id, vector FROM memories \
            WHERE status='active' AND COALESCE(type,'')<>'note' AND typeof(vector)='blob'") {
            if let Ok(list) = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))) {
                for (id, blob) in list.flatten() { have.insert(id, crate::obs::blob_to_vec(&blob)); }
            }
        }
    }
    let mut out = align_vectors(rows, &mut have);
    let missing: Vec<usize> = (0..rows.len()).filter(|i| out[*i].is_empty()).collect();
    let fresh = missing.len();
    if !missing.is_empty() {
        if !Path::new(&gguf_path()).exists() {
            return Err("知识结晶需要本地嵌入模型，请先下载索引模型".into());
        }
        let texts: Vec<String> = missing.iter().map(|&i| rows[i].2.clone()).collect();
        // 坏 gguf → Err 上抛（队列侧按任务失败落账可重试）
        for (i, v) in missing.into_iter().zip(crate::obs::embed_batch_shared(&texts)?) {
            let mut v = v;
            normalize(&mut v);
            out[i] = v;
        }
    }
    vectors_dim(&out)?;
    Ok((out, fresh))
}

fn crystal_input(mem: &Connection) -> Result<(Vec<CrystalRow>, Vec<Vec<f32>>, usize), String> {
    let rows = crystal_rows(mem)?;
    let (vecs, fresh) = crystal_vectors(mem, &rows)?;
    Ok((rows, vecs, fresh))
}

/// 定长的伪随机数（线性同余）：拟合结果只取决于输入，不依赖系统随机源
struct DetRng(u64);
impl DetRng {
    fn next_u32(&mut self) -> u32 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 33) as u32
    }
    fn below(&mut self, n: usize) -> usize { self.next_u32() as usize % n.max(1) }
}

fn dot(a: &[f32], b: &[f32]) -> f32 { a.iter().zip(b).map(|(x, y)| x * y).sum() }

/// 就地归一化；零向量原样返回
fn normalize(v: &mut [f32]) {
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if n > 0.0 { for x in v.iter_mut() { *x /= n; } }
}

/// 离 v 最近的中心：(下标, 余弦)。cents 须非空。
fn nearest(v: &[f32], cents: &[Vec<f32>]) -> (usize, f32) {
    let mut best = (0usize, f32::MIN);
    for (i, c) in cents.iter().enumerate() {
        let s = dot(v, c);
        if s > best.1 { best = (i, s); }
    }
    best
}

/// 球面 k-means：按余弦最近的中心归桶，中心取桶内均值再归一化。输入向量须已归一化。
/// 取心用 k-means++；空桶换成离现有中心最远的点，桶数不塌缩。返回（归属, 中心）。
fn spherical_kmeans(vecs: &[Vec<f32>], k: usize, iters: usize, seed: u64) -> (Vec<usize>, Vec<Vec<f32>>) {
    let n = vecs.len();
    let k = k.clamp(1, n.max(1));
    let dim = vecs.first().map(|v| v.len()).unwrap_or(0);
    let mut rng = DetRng(seed);
    let mut cents = vec![vecs[rng.below(n)].clone()];
    let mut gap: Vec<f32> = vecs.iter().map(|v| (1.0 - dot(v, &cents[0])).max(0.0)).collect();
    while cents.len() < k {
        let total: f32 = gap.iter().sum();
        let pick = if total <= f32::EPSILON { rng.below(n) } else {
            let mut r = rng.next_u32() as f32 / u32::MAX as f32 * total;
            let mut idx = n - 1;
            for (i, g) in gap.iter().enumerate() { r -= *g; if r <= 0.0 { idx = i; break; } }
            idx
        };
        let chosen = vecs[pick].clone();
        cents.push(chosen.clone());
        for (i, v) in vecs.iter().enumerate() {
            gap[i] = gap[i].min((1.0 - dot(v, &chosen)).max(0.0));
        }
    }
    let mut labels = vec![usize::MAX; n];
    for _ in 0..iters {
        let mut changed = false;
        for (i, v) in vecs.iter().enumerate() {
            let b = nearest(v, &cents).0;
            if labels[i] != b { labels[i] = b; changed = true; }
        }
        let mut sums = vec![vec![0.0f32; dim]; k];
        let mut cnt = vec![0usize; k];
        for (i, v) in vecs.iter().enumerate() {
            let b = labels[i];
            cnt[b] += 1;
            for (s, x) in sums[b].iter_mut().zip(v) { *s += x; }
        }
        for b in 0..k {
            if cnt[b] == 0 {
                // 空桶：换成离现有中心最远的点
                cents[b] = vecs[farthest_from_centers(vecs, &cents)].clone();
            } else {
                normalize(&mut sums[b]);
                cents[b] = sums[b].clone();
            }
        }
        if !changed { break; }
    }
    (labels, cents)
}

/// 离现有中心最远的点（按「到最近中心的余弦」取最小）。vecs 须非空。
fn farthest_from_centers(vecs: &[Vec<f32>], cents: &[Vec<f32>]) -> usize {
    (0..vecs.len()).min_by(|&a, &c| {
        nearest(&vecs[a], cents).1.partial_cmp(&nearest(&vecs[c], cents).1).unwrap()
    }).unwrap_or(0)
}

/// 一组向量的单位均值；均值是零向量（成员两两抵消）时取第一个成员
fn unit_mean<'a>(vecs: impl Iterator<Item = &'a Vec<f32>>) -> Vec<f32> {
    let mut it = vecs;
    let Some(first) = it.next() else { return vec![] };
    let mut acc = first.clone();
    let mut n = 1usize;
    for v in it {
        for (a, x) in acc.iter_mut().zip(v) { *a += x; }
        n += 1;
    }
    for a in acc.iter_mut() { *a /= n as f32; }
    if acc.iter().all(|a| *a == 0.0) { return first.clone(); }
    normalize(&mut acc);
    acc
}

/// 超过上限的桶用 2-means 递归二分，直到不超过上限；切不开（一边为空）就整段保留。
/// 返回切好的成员段（各段合起来就是原成员，不丢不重）。
fn split_members(vecs: &[Vec<f32>], members: &[usize], seed: u64) -> Vec<Vec<usize>> {
    if members.len() <= CRYSTAL_BUCKET_MAX || members.len() < 2 { return vec![members.to_vec()]; }
    let sub: Vec<Vec<f32>> = members.iter().map(|&i| vecs[i].clone()).collect();
    let (lab, _) = spherical_kmeans(&sub, 2, CRYSTAL_KMEANS_ITERS, seed);
    let (mut a, mut b) = (Vec::new(), Vec::new());
    for (j, &m) in members.iter().enumerate() { if lab[j] == 0 { a.push(m) } else { b.push(m) } }
    if a.is_empty() || b.is_empty() { return vec![members.to_vec()]; }
    // 两半各自再切；种子逐层不同，结果只取决于输入
    let mut out = split_members(vecs, &a, seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xA5A5_A5A5_A5A5_A5A5);
    out.extend(split_members(vecs, &b, seed.rotate_left(17) ^ 0x5A5A_5A5A_5A5A_5A5A));
    out
}

/// 拟合分桶：先按目标大小定桶数做一次 k-means，再把超过上限的桶二分。
/// 返回各桶中心（单位向量），桶号即下标；结果只取决于输入。输入向量须已归一化。
pub(crate) fn crystal_fit_buckets(vecs: &[Vec<f32>]) -> Vec<Vec<f32>> {
    let n = vecs.len();
    if n == 0 { return vec![]; }
    let want = (n + CRYSTAL_BUCKET_TARGET - 1) / CRYSTAL_BUCKET_TARGET;
    let k = want.clamp(CRYSTAL_K_MIN.min(n), CRYSTAL_K_MAX);
    let (labels, cents) = spherical_kmeans(vecs, k, CRYSTAL_KMEANS_ITERS, CRYSTAL_KMEANS_SEED);
    let mut groups: Vec<Vec<usize>> = vec![Vec::new(); cents.len()];
    for (i, b) in labels.iter().enumerate() { groups[*b].push(i); }
    let mut out = Vec::new();
    for (b, members) in groups.iter().enumerate() {
        if members.is_empty() { continue; }
        for part in split_members(vecs, members, CRYSTAL_KMEANS_SEED ^ ((b as u64).wrapping_mul(0x0123_4567_89AB))) {
            out.push(unit_mean(part.iter().map(|&i| &vecs[i])));
        }
    }
    out
}

/// 归属：每条向量归余弦最近的中心（没有中心时返回空）
pub(crate) fn crystal_assign(vecs: &[Vec<f32>], cents: &[Vec<f32>]) -> Vec<usize> {
    if cents.is_empty() { return vec![]; }
    vecs.iter().map(|v| nearest(v, cents).0).collect()
}

/// 按桶号归拢成员下标（空桶保留为空，下标即桶号）
fn bucket_groups(labels: &[usize], buckets: usize) -> Vec<Vec<usize>> {
    let mut groups: Vec<Vec<usize>> = vec![Vec::new(); buckets];
    for (i, b) in labels.iter().enumerate() { if *b < buckets { groups[*b].push(i); } }
    groups
}

fn crystal_buckets_load(mem: &Connection) -> Result<Vec<Vec<f32>>, String> {
    let exists: i64 = mem.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='crystal_buckets'", [], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    if exists == 0 { return Ok(vec![]); }
    let blobs: Vec<Vec<u8>> = mem.prepare("SELECT centroid FROM crystal_buckets ORDER BY seq")
        .map_err(|e| e.to_string())?
        .query_map([], |r| r.get::<_, Vec<u8>>(0))
        .map_err(|e| e.to_string())?.collect::<Result<_, _>>().map_err(|e| e.to_string())?;
    Ok(blobs.iter().map(|b| crate::obs::blob_to_vec(b)).collect())
}

/// 当前这代中心的落库时间（取最早一条）：空表或没有表时为 None。审计、低分记录、
/// 「哪些结晶出自分桶之后」都靠它区分代际。
fn crystal_bucket_gen(mem: &Connection) -> Option<String> {
    let gen: Option<String> = mem.query_row("SELECT min(created_at) FROM crystal_buckets", [], |r| r.get(0))
        .ok().flatten();
    gen.filter(|s| !s.is_empty())
}

/// 中心整体替换（一个事务）：被换掉的那一代先挪进留底表（只留一代）
fn crystal_buckets_save(mem: &Connection, cents: &[Vec<f32>], members: &[usize]) -> Result<(), String> {
    mem.execute_batch(CRYSTAL_BUCKETS_DDL).map_err(|e| e.to_string())?;
    mem.execute_batch(CRYSTAL_BUCKETS_PREV_DDL).map_err(|e| e.to_string())?;
    // 代际要严格递增：同一秒内拟合两次也得分得开（低分记录、留底、「哪些结晶出自分桶之后」都靠它）
    let now = match crystal_bucket_gen(mem).and_then(|g| chrono::DateTime::parse_from_rfc3339(&g).ok()) {
        Some(prev) => {
            let floor = prev + chrono::Duration::seconds(1);
            let now = chrono::Utc::now();
            if now < floor { floor.format("%Y-%m-%dT%H:%M:%S+00:00").to_string() } else { now_utc() }
        }
        None => now_utc(),
    };
    let tx = mem.unchecked_transaction().map_err(|e| e.to_string())?;
    tx.execute("DELETE FROM crystal_buckets_prev", []).map_err(|e| e.to_string())?;
    tx.execute("INSERT INTO crystal_buckets_prev(seq,dim,centroid,members,created_at,retired_at) \
        SELECT seq,dim,centroid,members,created_at,?1 FROM crystal_buckets", [&now]).map_err(|e| e.to_string())?;
    tx.execute("DELETE FROM crystal_buckets", []).map_err(|e| e.to_string())?;
    {
        let mut st = tx.prepare("INSERT INTO crystal_buckets(seq,dim,centroid,members,created_at) VALUES(?1,?2,?3,?4,?5)")
            .map_err(|e| e.to_string())?;
        for (i, c) in cents.iter().enumerate() {
            st.execute(rusqlite::params![(i + 1) as i64, c.len() as i64, crate::obs::vec_to_blob(c),
                members.get(i).copied().unwrap_or(0) as i64, now]).map_err(|e| e.to_string())?;
        }
    }
    tx.commit().map_err(|e| e.to_string())
}

/// T8 自己的审计行（真相库 audit_log）：结晶表没有空间维度，这些动作都是全库级的
fn t8_audit(mem: &Connection, action: &str, target_id: &str, details: serde_json::Value) -> Result<(), String> {
    mem.execute("INSERT INTO audit_log(ts,user,action,target_id,details) VALUES(?1,'crystal_t8',?2,?3,?4)",
        rusqlite::params![now_utc(), action, target_id, details.to_string()]).map(|_| ()).map_err(|e| e.to_string())
}

/// 按桶出的结晶：建于当前这代中心落库之后、未归档的结晶。还没有中心时为空。
fn bucket_born_crystals(mem: &Connection) -> Result<Vec<String>, String> {
    let Some(gen) = crystal_bucket_gen(mem) else { return Ok(vec![]) };
    Ok(mem.prepare("SELECT id FROM crystals WHERE COALESCE(archived,0)=0 AND COALESCE(created_at,'')>=?1 ORDER BY id")
        .map_err(|e| e.to_string())?
        .query_map([&gen], |r| r.get::<_, String>(0))
        .map_err(|e| e.to_string())?.flatten().collect())
}

/// 旧结晶：建于当前这代中心落库之前、未归档的结晶，按 id 序。主人 12-14 定的口径是新分桶
/// 上线时归档现有结晶，不看成员多少。分桶之后出的结晶不算旧结晶——否则事后再调一次归档
/// 接口会把新结晶归掉。还没有中心时（切换前的预览）在册的全算。
fn legacy_crystals(mem: &Connection) -> Result<Vec<(String, String, usize)>, String> {
    let gen = crystal_bucket_gen(mem);
    let rows = mem.prepare("SELECT id, COALESCE(title,''), COALESCE(mem_ids,'[]'), COALESCE(created_at,'') \
        FROM crystals WHERE COALESCE(archived,0)=0 ORDER BY id")
        .map_err(|e| e.to_string())?
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?)))
        .map_err(|e| e.to_string())?.flatten().collect::<Vec<_>>();
    Ok(rows.into_iter().filter(|(_, _, _, created)| gen.as_ref().map(|g| created < g).unwrap_or(true))
        .map(|(id, title, mj, _)| {
            let n = serde_json::from_str::<Vec<String>>(&mj).map(|v| v.len()).unwrap_or(0);
            (id, title, n)
        }).collect())
}

/// 语料目录里出自这些结晶的文件：读文件头的 origin 标记。返回 结晶 id → [文件名]。
fn corpus_files_of(dir: &Path, ids: &[String]) -> std::collections::BTreeMap<String, Vec<String>> {
    let mut out: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    let Ok(rd) = std::fs::read_dir(dir) else { return out };
    for p in rd.flatten().map(|e| e.path()) {
        let name = p.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        if !name.ends_with(".md") { continue; }
        // 只读文件头：frontmatter 在最前面
        let head = std::fs::File::open(&p).and_then(|f| {
            use std::io::Read;
            let mut buf = Vec::new();
            f.take(1024).read_to_end(&mut buf).map(|_| buf)
        }).map(|buf| String::from_utf8_lossy(&buf).to_string()).unwrap_or_default();
        for id in ids {
            if head.contains(&format!("origin: \"crystal:{id}\"")) { out.entry(id.clone()).or_default().push(name.clone()); }
        }
    }
    out
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir).map(|rd| rd.flatten()
        .map(|e| e.file_name().to_string_lossy().to_string()).collect()).unwrap_or_default();
    v.sort(); v
}

/// 归档一批结晶。一个事务里标 archived=1 并写审计流水（记下结晶与文件清单，供恢复）；
/// 提交后把语料文件移到 corpus/archive/crystals-<标签>-<时间>/（不删）并删其检索块——
/// 先移文件后删块，顺序同结晶演进，文件没移走就不删块（块删了文件还在，下轮 ingest 会把
/// 旧文件重新灌回来）。`tag` 进批号：切换时的归档是 legacy，重新拟合前的是 rebuild。
/// Crystal members are no longer boosted in retrieval (see `related::fold_dedupe`), so
/// archiving only deals with the crystals and their corpus.
fn archive_crystals_on(mem: &Connection, ids: &[String], tag: &str) -> Result<serde_json::Value, String> {
    if ids.is_empty() {
        return Ok(serde_json::json!({"archived": 0, "batch": "", "files": 0, "moved": 0, "move_failed": 0,
            "chunk_failed": 0, "chunks_deleted": 0}));
    }
    let inbox = corpus_inbox_dir();
    let archive_root = inbox.parent().map(|p| p.join("archive")).unwrap_or_else(|| std::path::PathBuf::from("corpus/archive"));
    // Open the retrieval DB first. Archiving without being able to drop chunks would flag
    // crystals as archived while their corpus stays untouched, and the caller would not see
    // why. If the DB cannot be opened, fail before anything is changed.
    let kconn = kg_conn().map_err(|e| format!(
        "retrieval DB unavailable, nothing archived (crystals and corpus untouched): {e}"))?;
    let files = corpus_files_of(&inbox, ids);
    let all_files: Vec<String> = files.values().flatten().cloned().collect();
    let now = now_utc();
    let batch = format!("crystals-{tag}-{}", chrono::Utc::now().format("%Y%m%d-%H%M%S"));
    let tx = mem.unchecked_transaction().map_err(|e| e.to_string())?;
    let mut archived = 0usize;
    for id in ids {
        archived += tx.execute("UPDATE crystals SET archived=1, updated_at=?1 WHERE id=?2 AND COALESCE(archived,0)=0",
            rusqlite::params![now, id]).map_err(|e| e.to_string())?;
    }
    tx.execute("INSERT INTO audit_log(ts,user,action,target_id,details) VALUES(?1,'crystal_t8','crystal_legacy_archive',?2,?3)",
        rusqlite::params![now, batch, serde_json::json!({"ids": ids, "files": all_files, "tag": tag}).to_string()])
        .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    // 提交后的动作，失败只计数不回滚 ——
    let (moved, move_fail, chunk_fail, chunks) =
        move_out_and_drop_chunks(&kconn, &inbox, &archive_root, &batch, &all_files);
    Ok(serde_json::json!({"archived": archived, "batch": batch, "files": all_files.len(),
        "moved": moved, "move_failed": move_fail, "chunk_failed": chunk_fail, "chunks_deleted": chunks}))
}

/// Post-commit step shared by archiving and sweeping: move the corpus files to
/// `corpus/archive/<batch>/` and, for each moved file, drop its chunks and its ingest-ledger
/// row. The order matches crystal evolution: a file that fails to move keeps its chunks,
/// otherwise the next ingest would re-import it. The caller opens the retrieval connection
/// before changing anything; moving files while chunks cannot be dropped would leave chunks
/// without a source file and no entry point to clean them up later.
/// The ledger row goes too: the ledger recognises files by content hash, so a file moved back
/// into the inbox would be skipped by the next ingest and never re-chunked.
/// Returns (moved, move_failed, index_failed, chunks_deleted).
fn move_out_and_drop_chunks(kconn: &Connection, inbox: &Path, archive_root: &Path, batch: &str,
    files: &[String]) -> (usize, usize, usize, usize) {
    let dir = archive_root.join(batch);
    let (mut moved, mut move_fail, mut index_fail, mut chunks) = (0usize, 0usize, 0usize, 0usize);
    let mut failed: Vec<&str> = Vec::new();
    if std::fs::create_dir_all(&dir).is_err() {
        move_fail = files.len();
    } else {
        for name in files {
            if std::fs::rename(inbox.join(name), dir.join(name)).is_err() { move_fail += 1; continue; }
            moved += 1;
            let clean = match kconn.execute("DELETE FROM chunks WHERE file=?1", [name]) {
                Ok(n) => { chunks += n; drop_ingest_ledger(kconn, name) }
                Err(_) => false,
            };
            if !clean { index_fail += 1; failed.push(name); }
        }
    }
    // Log the names of moved files whose index could not be cleaned: fixing them later is a
    // manual job that needs the audit batch id and this list.
    if !failed.is_empty() {
        log_event("warn", "crystal", &format!(
            "corpus moved but index not cleaned ({index_fail} files, batch {batch}): {}", failed.join(", ")));
    }
    (moved, move_fail, index_fail, chunks)
}

/// Crystal ids of the latest archive record that has not been fully restored, i.e. the one
/// `restore` acts on. Empty when there is none.
fn restorable_ids(mem: &Connection) -> Result<std::collections::HashSet<String>, String> {
    let details: Vec<String> = mem.prepare(
        "SELECT details FROM audit_log WHERE action='crystal_legacy_archive' ORDER BY rowid DESC")
        .map_err(|e| e.to_string())?
        .query_map([], |r| r.get::<_, String>(0)).map_err(|e| e.to_string())?.flatten().collect();
    let Some(d) = details.into_iter().find(|d| {
        serde_json::from_str::<serde_json::Value>(d).ok().is_some_and(|v| v["restored_at"].is_null())
    }) else { return Ok(Default::default()) };
    let v: serde_json::Value = serde_json::from_str(&d).map_err(|e| e.to_string())?;
    Ok(serde_json::from_str::<Vec<String>>(v["ids"].to_string().as_str()).unwrap_or_default().into_iter().collect())
}

/// Drop the ingest-ledger row of one file. A database without that table (test fixtures) does
/// not count as a failure.
fn drop_ingest_ledger(k: &Connection, name: &str) -> bool {
    k.execute("DELETE FROM ingest_ledger WHERE file=?1", [name]).map(|_| true)
        .unwrap_or_else(|e| e.to_string().contains("no such table"))
}

/// 拟合分桶的核心（输入已嵌入）：算桶、出统计；apply=true 时把中心整体替换落库
/// （上一代留底、写审计）。已有按桶出的结晶时，重新拟合会让它们对不上新桶：不带
/// archive_existing 就拒绝（ok:false），带了就先把这些结晶一并归档（可恢复）。
fn crystal_rebuild_core(mem: &Connection, rows: &[CrystalRow], vecs: &[Vec<f32>], apply: bool, archive_existing: bool,
    fresh: usize) -> Result<serde_json::Value, String> {
    let cents = crystal_fit_buckets(vecs);
    let labels = crystal_assign(vecs, &cents);
    let mut sizes = vec![0usize; cents.len()];
    for b in &labels { sizes[*b] += 1; }
    let groups = bucket_groups(&labels, cents.len());
    let previous = crystal_buckets_load(mem)?.len();
    let mut archived = serde_json::json!({"archived": 0});
    if apply {
        let born = bucket_born_crystals(mem)?;
        if !born.is_empty() && !archive_existing {
            return Ok(serde_json::json!({"ok": false, "error": format!(
                "已有 {} 颗按桶出的结晶，重新拟合后它们会对不上新桶。确定要换一代分桶，请带 archive_existing=true，把它们一并归档（可恢复）",
                born.len())}));
        }
        if !born.is_empty() { archived = archive_crystals_on(mem, &born, "rebuild")?; }
        // 归档、换中心、写审计是三段：后两段失败时结晶已经归档了，错误里要带批号（可按它恢复）
        let tail = |e: String| if born.is_empty() { e } else {
            format!("{e}；已归档 {} 颗按桶出的结晶（批号 {}），可调 legacy restore 恢复后再试", born.len(),
                archived["batch"].as_str().unwrap_or(""))
        };
        crystal_buckets_save(mem, &cents, &sizes).map_err(tail)?;
        t8_audit(mem, "crystal_bucket_rebuild", "", serde_json::json!({"from": previous, "to": cents.len(),
            "input": rows.len(), "archived": born.len()})).map_err(tail)?;
    }
    let mut sorted: Vec<usize> = sizes.iter().copied().filter(|s| *s > 0).collect();
    sorted.sort_unstable();
    let samples: Vec<Vec<String>> = groups.iter()
        .map(|g| g.iter().take(3).map(|&i| rows[i].1.chars().take(40).collect()).collect())
        .collect();
    Ok(serde_json::json!({"ok": true, "apply": apply, "input": rows.len(), "buckets": groups.len(),
        "size_min": sorted.first().copied().unwrap_or(0),
        "size_median": sorted.get(sorted.len() / 2).copied().unwrap_or(0),
        "size_max": sorted.last().copied().unwrap_or(0),
        "over_max": sorted.iter().filter(|s| **s > CRYSTAL_BUCKET_MAX).count(),
        "previous_buckets": previous, "archived_existing": archived["archived"], "embedded": fresh, "samples": samples}))
}

/// 拟合分桶（接口入口）：apply=false 只算不写。输入与夜间任务同源（已归类的活跃记忆、
/// 同一嵌入器），所以预览见到的就是任务会用的桶。
pub(crate) fn crystal_bucket_rebuild(apply: bool, archive_existing: bool) -> Result<serde_json::Value, String> {
    let mem = Connection::open(data_file("memory.db")).map_err(|e| e.to_string())?;
    mem.execute_batch("PRAGMA busy_timeout=8000;").map_err(|e| e.to_string())?;
    let (rows, vecs, fresh) = crystal_input(&mem)?;
    if fresh > 0 {
        log_event("warn", "crystal", &format!("分桶：{fresh} 条记忆在镜像库里没有向量，本次现嵌（镜像库打不开时会整批现嵌）"));
    }
    crystal_rebuild_core(&mem, &rows, &vecs, apply, archive_existing, fresh)
}

// 模型调用出口。测试里可整体替换（设了桩就以桩的返回为准，含失败）。
#[cfg(test)]
thread_local! {
    static CRYSTAL_LLM_TEST_HOOK: std::cell::RefCell<
        Option<Box<dyn FnMut(&str, &str) -> Option<serde_json::Value>>>> = std::cell::RefCell::new(None);
}

fn crystal_llm(system: &str, user: &str) -> Option<serde_json::Value> {
    #[cfg(test)]
    {
        // 外层 None＝没设桩；设了桩就以桩的返回为准（含失败）
        let hit: Option<Option<serde_json::Value>> = CRYSTAL_LLM_TEST_HOOK
            .with(|h| h.borrow_mut().as_mut().map(|f| f(system, user)));
        if let Some(v) = hit { return v; }
    }
    crate::agent::llm_chat_json_as(system, user, CRYSTAL_MAX_TOKENS, "crystal")
}

/// 低分桶的记录键："<这代中心的落库时间>|<桶号>"。换了代际之后旧记录不再生效。
fn bucket_key(gen: &str, b: usize) -> String { format!("{gen}|{b}") }

/// 这个桶最近一周内是不是打过不够格的分（审计流水当存储；没有表或查不动按「没有」处理）
fn low_value_recent(mem: &Connection, key: &str, now: &str) -> bool {
    let cutoff = chrono::DateTime::parse_from_rfc3339(now).ok()
        .map(|t| (t - chrono::Duration::days(CRYSTAL_LOW_VALUE_BACKOFF_DAYS)).to_rfc3339().replace("Z", "+00:00"))
        .unwrap_or_else(|| now.to_string());
    let n: i64 = mem.query_row(
        "SELECT count(*) FROM audit_log WHERE action='crystal_bucket_low_value' AND target_id=?1 AND ts>=?2",
        rusqlite::params![key, cutoff], |r| r.get(0)).unwrap_or(0);
    n > 0
}

fn row_ids(members: &[usize], rows: &[CrystalRow]) -> Vec<String> {
    members.iter().map(|&i| rows[i].0.clone()).collect()
}

/// 结晶任务的核心（输入已嵌入）：软时限取任务硬超时的三分之二（同图谱、提炼的先例）。
fn crystal_run_core(mem: &Connection, rows: &[CrystalRow], vecs: &[Vec<f32>], cents: &[Vec<f32>]) -> Result<serde_json::Value, String> {
    let soft = kg_soft_deadline_secs(crate::queue::queue_job_timeout_secs("crystal"));
    crystal_run_timed(mem, rows, vecs, cents, soft)
}

/// `soft_secs` 是本轮还剩的秒数，u64:MAX 表示不限。到点或额度到顶都不再开新的模型调用：
/// 剩下的桶里还需要出结晶的记未完成、已覆盖的记未变，任务正常返回。改前唯一的刹车是单轮
/// token 上限，额度够的时候会一路跑到 30 分钟硬超时——任务标失败、泄漏的线程继续调模型，
/// 未完成计数整份丢失。
fn crystal_run_timed(mem: &Connection, rows: &[CrystalRow], vecs: &[Vec<f32>], cents: &[Vec<f32>], soft_secs: u64)
    -> Result<serde_json::Value, String> {
    let t0 = std::time::Instant::now();
    let gen = crystal_bucket_gen(mem).unwrap_or_default();
    let now = now_utc();
    let groups = bucket_groups(&crystal_assign(vecs, cents), cents.len());
    // 结晶演进：只看活跃结晶（已归档的不算已收录，归档后才会自然重结晶）
    let mut active: Vec<(String, Vec<String>)> = vec![];
    if let Ok(mut st) = mem.prepare("SELECT id, COALESCE(mem_ids,'[]') FROM crystals WHERE COALESCE(archived,0)=0") {
        if let Ok(list) = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) {
            for (cid, mj) in list.flatten() {
                active.push((cid, serde_json::from_str::<Vec<String>>(&mj).unwrap_or_default()));
            }
        }
    }
    let (mut made, mut updated, mut dropped, mut reused, mut unfinished, mut pending) = (0i64, 0i64, 0i64, 0i64, 0i64, 0i64);
    let (mut small, mut backed_off, mut oversize) = (0i64, 0i64, 0i64);
    // crystal 单轮 token 上限——快照差值逐桶检查
    let run_cap = crystal_run_tokens_cap();
    let snap0 = crate::queue::llm_usage_snapshot();
    let (mut budget_stop, mut time_stop) = (false, false);
    // 内核库只在真的要更新时才打开（清理旧语料的检索块要用）
    let mut kconn: Option<Connection> = None;
    let inbox = corpus_inbox_dir();
    for (b, members) in groups.iter().enumerate() {
        if members.is_empty() { continue; }
        // 不足三条的桶不出结晶（质量门也这么要求），否则调一次模型、落一颗、当晚任务记降级
        if members.len() < CRYSTAL_MIN_CLUSTER { small += 1; continue; }
        let used = crate::queue::llm_usage_snapshot().1 - snap0.1;
        if (run_cap > 0 && used >= run_cap) || t0.elapsed().as_secs() >= soft_secs {
            budget_stop = run_cap > 0 && used >= run_cap;
            time_stop = !budget_stop;
            // 剩下的桶（含本桶）：已覆盖的记未变，其余记「没轮到」。「不是一晚出齐」是正常节奏，
            // 不算未完成——否则补齐期任务夜夜被标降级，真失败反而看不出来。未完成只留真失败
            //（调用失败、空正文、落库失败）。
            for rest in groups[b..].iter().filter(|g| !g.is_empty()) {
                if rest.len() < CRYSTAL_MIN_CLUSTER { small += 1; }
                else if crystal_decide(&row_ids(rest, rows), &active) == CrystalDecision::Covered { reused += 1; }
                else { pending += 1; }
            }
            break;
        }
        let ids = row_ids(members, rows);
        let decision = crystal_decide(&ids, &active);
        if decision == CrystalDecision::Covered { reused += 1; continue; }
        if low_value_recent(mem, &bucket_key(&gen, b), &now) { backed_off += 1; continue; }
        if members.len() > CRYSTAL_BUCKET_MAX { oversize += 1; }
        // 清单最多带上限条数的成员（归属不变，只是喂给模型的输入有顶）；多了的桶记在 oversize 里
        let listing: String = members.iter().take(CRYSTAL_BUCKET_MAX).map(|&i| {
            let r = &rows[i];
            format!("[{}] ({}，{}) {}：{}", r.0, r.4,
                &r.3.get(..10).map(|s| s.to_string()).unwrap_or_default(),
                &r.1.chars().take(60).collect::<String>(), &r.2.chars().take(200).collect::<String>())
        }).collect::<Vec<_>>().join("\n");
        let crystal_sys = crate::prompts::prompt_for_space(
            &crate::prompts::crystal_synth_sys(CRYSTAL_CONTENT_CHARS),
            Some(mem),
            None,
        );
        let art = crystal_llm(&crystal_sys, &listing);
        let Some(art) = art else {
            // 调用失败（多为额度闸拒绝）：记未完成，次夜重试。改前只是跳过，整轮照记完成
            unfinished += 1;
            log_event("warn", "crystal", &format!("结晶：第 {} 个桶模型调用失败，记未完成", b + 1));
            continue;
        };
        let content = art["content"].as_str().unwrap_or("").trim().to_string();
        if content.is_empty() { unfinished += 1; continue; }
        let score = art["value_score"].as_i64()
            .or_else(|| art["value_score"].as_str().and_then(|s| s.parse().ok())).unwrap_or(0);
        // 更新场景：重新生成的结果不合格就原样保留旧结晶，绝不用空内容或低分稿覆盖
        if score < CRYSTAL_VALUE_GATE {
            dropped += 1;
            // 记一笔，一周内不再试这个桶（否则几十个桶里排在前面的小几个低分桶就能吃掉整轮额度）
            let _ = t8_audit(mem, "crystal_bucket_low_value", &bucket_key(&gen, b),
                serde_json::json!({"score": score, "members": members.len()}));
            continue;
        }
        let title: String = art["title"].as_str().unwrap_or("").chars().take(60).collect();
        let is_update = matches!(decision, CrystalDecision::Update { .. });
        if is_update && kconn.is_none() {
            match kg_conn() {
                Ok(k) => kconn = Some(k),
                Err(e) => {
                    log_event("warn", "crystal", &format!("结晶演进：内核库打不开，本轮保留旧结晶: {e}"));
                    unfinished += 1;
                    continue;
                }
            }
        }
        let date = chrono::Utc::now().format("%Y-%m-%d").to_string();
        match crystal_persist(mem, kconn.as_ref(), &inbox, &decision, &ids, &title, &content, score, &now, &date) {
            Ok(CrystalPersist::New { .. }) => made += 1,
            Ok(CrystalPersist::Updated { id, members: m, dropped: d, chunk_fail }) => {
                updated += 1;
                log_event("info", "crystal", &format!(
                    "结晶演进：原地更新「{title}」（成员 {}，本次归属 {}，删旧语料 {d} 个，检索块删除失败 {chunk_fail}）",
                    m.len(), ids.len()));
                // 同一夜后面的桶要按更新后的成员判断
                if let Some(a) = active.iter_mut().find(|(cid, _)| *cid == id) { a.1 = m; }
            }
            // 新建失败沿用原口径：整轮报错；更新失败则旧结晶原样（事务已回滚），跳过这一桶
            Err(e) if is_update => {
                log_event("warn", "crystal", &format!("结晶演进落库失败: {e}"));
                unfinished += 1;
            }
            Err(e) => return Err(e),
        }
    }
    let buckets = groups.iter().filter(|g| !g.is_empty()).count();
    let note = if budget_stop { "单轮 token 上限已到，剩余桶下轮续拉" }
        else if time_stop { "本轮时限到，剩余桶次夜续出" } else { "" };
    Ok(serde_json::json!({"clusters": buckets, "input": rows.len(), "made": made, "updated": updated,
        "dropped_low_value": dropped, "low_value_backoff": backed_off, "unchanged": reused, "unfinished": unfinished,
        "pending": pending, "too_small": small, "oversize": oversize, "budget_stop": budget_stop, "time_stop": time_stop,
        "note": note}))
}

/// 归档旧结晶（apply）、按最近一次归档记录恢复（restore）、清扫已归档结晶的语料
/// （sweep_archived）。三者都缺省只清点不写。
/// 旧结晶＝分桶落库之前建的在册结晶。恢复按审计流水反向执行；语料没全部移回时不算
/// 恢复完，可以再调一次接着移。恢复不碰归档之后新出的结晶——归档回来的旧结晶会把所有桶
/// 判成已覆盖，所以恢复只在还没出新结晶时有意义。
/// Sweep = corpus files of archived crystals (from any batch) that are still in the inbox:
/// move them to the archive directory and drop their chunks; crystal flags are untouched.
/// The sweep writes its own audit action (`crystal_corpus_sweep`) so that `restore`, which
/// un-archives the crystals of the latest unrestored `crystal_legacy_archive` record, can
/// never bring those crystals back. There is no unsweep endpoint: to get files back, move
/// them from `corpus/archive/crystals-sweep-<time>/` into the inbox; their ledger rows are
/// gone, so the next ingest re-chunks them.
/// Crystals of the latest unrestored archive record are skipped: files that failed to move
/// when that batch was archived are still in the inbox and belong to a restore, not to a
/// sweep. Preview and run both report them as `skipped`.
pub(crate) fn crystal_legacy_archive(apply: bool, restore: bool, sweep: bool) -> Result<serde_json::Value, String> {
    let mem = Connection::open(data_file("memory.db")).map_err(|e| e.to_string())?;
    mem.execute_batch("PRAGMA busy_timeout=8000;").map_err(|e| e.to_string())?;
    let inbox = corpus_inbox_dir();
    let archive_root = inbox.parent().map(|p| p.join("archive")).unwrap_or_else(|| std::path::PathBuf::from("corpus/archive"));
    let now = now_utc();
    if restore && sweep { return Err("restore and sweep_archived cannot be combined".into()); }
    if sweep {
        let ids: Vec<String> = mem.prepare("SELECT id FROM crystals WHERE COALESCE(archived,0)=1 ORDER BY id")
            .map_err(|e| e.to_string())?
            .query_map([], |r| r.get::<_, String>(0)).map_err(|e| e.to_string())?.flatten().collect();
        let mut files = corpus_files_of(&inbox, &ids);
        let restorable = restorable_ids(&mem)?;
        let skipped = files.iter().filter(|(id, _)| restorable.contains(*id)).count();
        files.retain(|id, _| !restorable.contains(id));
        let all_files: Vec<String> = files.values().flatten().cloned().collect();
        if !apply {
            return Ok(serde_json::json!({"ok": true, "apply": false, "sweep_archived": true,
                "crystals": files.len(), "files": all_files.len(), "skipped": skipped,
                "items": files.iter().map(|(id, fs)| serde_json::json!({"id": id, "files": fs.len()})).collect::<Vec<_>>(),
                "note": "dry run: apply=true moves the files to corpus/archive and drops their chunks; crystal flags stay untouched"}));
        }
        if all_files.is_empty() {
            return Ok(serde_json::json!({"ok": true, "apply": true, "sweep_archived": true, "crystals": 0, "files": 0,
                "skipped": skipped, "batch": "", "moved": 0, "move_failed": 0, "chunk_failed": 0, "chunks_deleted": 0}));
        }
        // Open the retrieval DB before writing any audit row: an audit row without a batch
        // directory would be misleading.
        let kconn = kg_conn().map_err(|e| format!(
            "retrieval DB unavailable, nothing swept (files and chunks untouched): {e}"))?;
        // Audit first, then move: if the run dies halfway, the batch id finds what was moved.
        let batch = format!("crystals-sweep-{}", chrono::Utc::now().format("%Y%m%d-%H%M%S"));
        t8_audit(&mem, "crystal_corpus_sweep", &batch, serde_json::json!({"ids": files.keys().collect::<Vec<_>>(),
            "files": all_files}))?;
        let (moved, move_fail, chunk_fail, chunks) =
            move_out_and_drop_chunks(&kconn, &inbox, &archive_root, &batch, &all_files);
        return Ok(serde_json::json!({"ok": true, "apply": true, "sweep_archived": true, "crystals": files.len(),
            "files": all_files.len(), "skipped": skipped, "batch": batch, "moved": moved, "move_failed": move_fail,
            "chunk_failed": chunk_fail, "chunks_deleted": chunks}));
    }
    if restore {
        // 最近一次还没恢复完的归档记录。按 rowid 取：真相库这张表的建表语句有带 id 列和不带的两种，
        // rowid 两种结构下都成立
        let logs: Vec<(i64, String, String)> = mem.prepare(
            "SELECT rowid, target_id, details FROM audit_log WHERE action='crystal_legacy_archive' ORDER BY rowid DESC")
            .map_err(|e| e.to_string())?
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))
            .map_err(|e| e.to_string())?.flatten().collect();
        let last = logs.into_iter().find(|(_, _, d)| {
            serde_json::from_str::<serde_json::Value>(d).ok().is_some_and(|v| v["restored_at"].is_null())
        });
        let Some((row_id, batch, details)) = last else {
            return Ok(serde_json::json!({"ok": false, "error": "没有可恢复的归档记录（都恢复完了，或者还没归档过）"}));
        };
        let mut v: serde_json::Value = serde_json::from_str(&details).map_err(|e| e.to_string())?;
        let ids: Vec<String> = serde_json::from_str(v["ids"].to_string().as_str()).unwrap_or_default();
        let files: Vec<String> = serde_json::from_str(v["files"].to_string().as_str()).unwrap_or_default();
        let tx = mem.unchecked_transaction().map_err(|e| e.to_string())?;
        let mut restored = 0usize;
        for id in &ids {
            restored += tx.execute("UPDATE crystals SET archived=0, updated_at=?1 WHERE id=?2 AND COALESCE(archived,0)=1",
                rusqlite::params![now, id]).map_err(|e| e.to_string())?;
        }
        tx.commit().map_err(|e| e.to_string())?;
        // 文件移回（下轮 ingest 重新切块）。上次已经移回的不算失败；两边都不在的算丢失——
        // 再调也找不回来，不能让它卡住「恢复完」的判定。没全部移回就不标记恢复完，可以再调接着移
        let dir = archive_root.join(&batch);
        // Also drop the ingest-ledger row of every file that is back in the inbox. Batches
        // archived before this step existed deleted the chunks but kept the row, so an
        // unchanged content hash made the next ingest skip the file: the crystals came back,
        // their corpus did not.
        let kconn = kg_conn().ok();
        let (mut back, mut fail, mut lost, mut ledger_fail) = (0usize, 0usize, 0usize, 0usize);
        for name in &files {
            let (src, dst) = (dir.join(name), inbox.join(name));
            if !dst.is_file() {
                if !src.exists() { lost += 1; continue; }
                if std::fs::rename(&src, &dst).is_err() { fail += 1; continue; }
            }
            back += 1;
            match &kconn {
                Some(k) => if !drop_ingest_ledger(k, name) { ledger_fail += 1; },
                None => ledger_fail += 1,
            }
        }
        // A restore with leftover ledger rows is not complete: once the record is marked
        // restored it cannot be found again and the corpus would never return to retrieval.
        // Leaving it unmarked lets the next restore call finish the cleanup.
        if ledger_fail > 0 {
            log_event("warn", "crystal", &format!(
                "crystal restore: ingest-ledger rows of {ledger_fail} files not removed (batch {batch}); call restore again to retry"));
        }
        if fail == 0 && ledger_fail == 0 {
            v["restored_at"] = serde_json::json!(now);
            mem.execute("UPDATE audit_log SET details=?1 WHERE rowid=?2", rusqlite::params![v.to_string(), row_id])
                .map_err(|e| e.to_string())?;
        }
        // 重复调用（接着移文件）不重复写恢复核计
        if restored > 0 || back > 0 {
            t8_audit(&mem, "crystal_legacy_restore", &batch, serde_json::json!({"crystals": restored,
                "files_moved_back": back, "files_lost": lost}))?;
        }
        return Ok(serde_json::json!({"ok": true, "restore": true, "restored": restored,
            "complete": fail == 0 && ledger_fail == 0, "files_moved_back": back, "move_failed": fail,
            "files_lost": lost, "ledger_failed": ledger_fail, "batch": batch}));
    }
    let legacy = legacy_crystals(&mem)?;
    let ids: Vec<String> = legacy.iter().map(|c| c.0.clone()).collect();
    if !apply {
        let files = corpus_files_of(&inbox, &ids).values().map(Vec::len).sum::<usize>();
        return Ok(serde_json::json!({"ok": true, "apply": false, "crystals": legacy.len(), "files": files,
            "items": legacy.iter().map(|(id, title, n)| serde_json::json!({"id": id, "title": title, "members": n})).collect::<Vec<_>>(),
            "note": "apply=true 才归档；归档后调 restore=true 可按记录恢复"}));
    }
    let a = archive_crystals_on(&mem, &ids, "legacy")?;
    Ok(serde_json::json!({"ok": true, "apply": true, "crystals": legacy.len(), "archived": a["archived"],
        "batch": a["batch"], "files": a["files"], "moved": a["moved"], "move_failed": a["move_failed"],
        "chunk_failed": a["chunk_failed"], "chunks_deleted": a["chunks_deleted"]}))
}

// 导入导出链 Rust 原生 ----------
// 写入边界同 /03：直连 data/ 运行库。refresh 不再走旧导出中转
// 中转，改为 SQL 直读 memory.db/entities.db；chunks 以 corpus/inbox 为真相源自建
// （旧镜像与 Rust 嵌入同为 Qwen3-Embedding-0.6B gguf，同向量空间）。

/// 旧版 CLI 解析（队列执行器最小 PATH；沿既有回退序）
pub(crate) const NMEM_NON_WORK: &[&str] = &["drawio", "Nowledge", "nowledge", "ZCode", "zcode",
    "OpenClaw", "openclaw", "Browser Use", "MCP 配置"];
pub(crate) const NMEM_WORK_MARK: &[&str] = &[
    "svc", "webhook", "deploy", "gateway", "cache", "retry", "API",
    "staging", "schema", "migration", "incident", "architecture", "匹配",
    "索引", "工单", "DDL", "评审", "复盘", "throttle", "circuit",
    "breaker", "shard", "replication", "隔离", "熔断", "限流", "发布", "回归",
];

/// is_work 直译：强工作标记命中即真；非工作主题命中即假；无标记保守不导
pub(crate) fn nmem_is_work(title: &str, labels: &str, content: &str) -> bool {
    let text = format!("{title} {labels} {content}");
    if NMEM_WORK_MARK.iter().any(|k| text.contains(k)) { return true; }
    if labels.split(',').any(|l| l.trim() == "工作") { return true; }
    if NMEM_NON_WORK.iter().any(|k| text.contains(k)) { return false; }
    false
}

/// classify 直译
#[allow(dead_code)] // 仅供测试或独立二进制使用。
pub(crate) fn nmem_classify(labels: &str, text: &str) -> &'static str {
    let lab: Vec<&str> = labels.split(',').map(|x| x.trim()).collect();
    if lab.contains(&"周萃取") { return "weekly"; }
    if lab.contains(&"业务规则") || lab.contains(&"rule") { return "rule"; }
    if text.contains("评审") { return "review"; }
    if text.contains("复盘") || text.contains("事故") { return "retro"; }
    "rule"
}

/// 旧版导入脚本直译（队列任务体）：全量 list → 工作过滤 → origin 幂等写 inbox
/// 旧版导出脚本直译（队列任务体）：Library 文档源 → inbox（html 不导）
/// 导出导入器核心（路径注入可测）：manifest 校验 → Memory.jsonl（active+is_latest+工作过滤+
/// origin 幂等）→ inbox md；Source.jsonl + sources/{id} 原文 md → inbox（Library 语料）。
/// 取代旧版内置自动同步（用户决策：同步应为用户主动的导入动作，
/// 且旧系统有官方数据迁移导出，直接吃导出文件，不再依赖旧版 CLI 拉取）。
/// opts.include_personal 越过工作白名单（个人项写 confidential:
/// personal，缺省 false 维持 09-26 口径）；importance/event 时间/结晶标记 bake 进
/// 保留较长会话和消息，按字符截断。
pub(crate) struct NmemImportOpts { pub include_personal: bool }
impl Default for NmemImportOpts { fn default() -> Self { Self { include_personal: false } } }

pub(crate) fn nmem_export_import(export_dir: &Path, inbox_dir: &Path, opts: &NmemImportOpts)
    -> Result<serde_json::Value, String> {
    let manifest: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(export_dir.join("manifest.json"))
            .map_err(|e| format!("缺 manifest.json（不是 nmem 导出目录？）: {e}"))?)
        .map_err(|e| format!("manifest 解析失败: {e}"))?;
    if manifest["format"].as_str() != Some("nowledge-mem-export") {
        return Err(format!("format={} 不是 nowledge-mem-export",
            manifest["format"].as_str().unwrap_or("?")));
    }
    let re_mem = regex::Regex::new(r"(?m)^origin:\s*nmem://memory/(\S+)").unwrap();
    let re_lib = regex::Regex::new(r"(?m)^origin:\s*nmem://library/(\S+)").unwrap();
    let mut have_mem: std::collections::HashSet<String> = Default::default();
    let mut have_lib: std::collections::HashSet<String> = Default::default();
    if let Ok(rd) = std::fs::read_dir(inbox_dir) {
        for e in rd.flatten() {
            let Ok(text) = std::fs::read_to_string(e.path()) else { continue };
            let head: String = text.chars().take(600).collect();
            if let Some(c) = re_mem.captures(&head) { have_mem.insert(c[1].to_string()); }
            if let Some(c) = re_lib.captures(&head) { have_lib.insert(c[1].to_string()); }
        }
    }
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let (mut mem_w, mut mem_skip, mut mem_filter) = (0i64, 0i64, 0i64);
    let mem_line = std::fs::read_to_string(export_dir.join("nodes/Memory.jsonl"))
        .map_err(|e| format!("缺 nodes/Memory.jsonl: {e}"))?;
    for line in mem_line.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(m) = serde_json::from_str::<serde_json::Value>(line) else { mem_skip += 1; continue };
        let mid = m["id"].as_str().unwrap_or("").to_string();
        if mid.is_empty() || have_mem.contains(&mid) { mem_skip += 1; continue; }
        // 只取现行版（演化链历史不进语料）
        let is_latest = matches!(m["is_latest"].as_str(), Some("True") | Some("true"))
            || m["is_latest"].as_bool() == Some(true);
        let active = m["lifecycle_state"].as_str() == Some("active");
        if !is_latest || !active { mem_skip += 1; continue; }
        let title = m["title"].as_str().unwrap_or("");
        let content = m["content"].as_str().unwrap_or("");
        // 个人项=工作白名单外记忆。缺省维持 09-26 口径（不导）；include_personal
        // 时写入但标 confidential: personal（机密级与工作语料区分，检索面可按级过滤）。
        let is_work = nmem_is_work(title, m["labels"].as_str().unwrap_or(""), content);
        if !is_work && !opts.include_personal { mem_filter += 1; continue; }
        let confidential = if is_work { "internal" } else { "personal" };
        let date = m["created_at"].as_str().unwrap_or("").get(..10)
            .filter(|s| !s.is_empty()).map(|s| s.to_string()).unwrap_or_else(|| today.clone());
        let unit = m["unit_type"].as_str().unwrap_or("fact");
        const TYPES: &[&str] = &["fact", "decision", "lesson", "preference", "plan",
            "procedure", "learning", "context", "event"];
        let typ = if TYPES.contains(&unit) { unit } else { "fact" };
        // id 消毒（导出数据混有语义 id，防 ../ 穿越与非法字符）+ fnv 后缀防消毒后撞名
        let safe: String = mid.chars()
            .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_').take(64).collect();
        if safe.is_empty() { mem_skip += 1; continue; }
        let name = format!("{date}-nmem-{typ}-{safe}-{:08x}.md", fnv1a64(&mid));
        // 保真：importance/event 时间/结晶标记 bake 进 frontmatter（旧版元数据
        // 此前全丢）。缺省值（0.5/无事件）不写行，保持旧文件形态兼容；数值兼容字符串
        // 形态（导出数字字段混有字符串）。
        let mut fm = format!("---\nsource: nmem\ntype: {typ}\ndate: {date}\nconfidential: {confidential}\norigin: nmem://memory/{mid}\n");
        let imp = m["importance"].as_f64()
            .or_else(|| m["importance"].as_str().and_then(|s| s.parse::<f64>().ok()));
        if let Some(imp) = imp { if (imp - 0.5).abs() > 1e-9 { fm.push_str(&format!("importance: {imp}\n")); } }
        if let Some(es) = m["event_start"].as_str().filter(|s| !s.is_empty()) {
            fm.push_str(&format!("event_start: {es}\n")); }
        if let Some(ee) = m["event_end"].as_str().filter(|s| !s.is_empty()) {
            fm.push_str(&format!("event_end: {ee}\n")); }
        let is_cry = m["is_crystal"].as_bool().unwrap_or(false)
            || matches!(m["is_crystal"].as_str(), Some("True") | Some("true"));
        if is_cry {
            fm.push_str(&format!("crystal: {}\n",
                m["crystal_title"].as_str().filter(|s| !s.is_empty()).unwrap_or("true"))); }
        let text = format!("{fm}---\n\n# {}\n\n{}\n",
            if title.is_empty() { "(无标题)" } else { title }, content);
        std::fs::write(inbox_dir.join(&name), text)
            .map_err(|e| format!("写入 {name}: {e}"))?;
        mem_w += 1;
    }
    let (mut src_w, mut src_skip) = (0i64, 0i64);
    if let Ok(src_line) = std::fs::read_to_string(export_dir.join("nodes/Source.jsonl")) {
        let strip_fm = regex::Regex::new(r"(?s)\A---\n.*?\n---\n").unwrap();
        let slug = |t: &str| -> String {
            t.chars().map(|c| if c.is_alphanumeric() || c == '-' || ('\u{4e00}'..='\u{9fff}').contains(&c) { c } else { '-' })
                .take(40).collect::<String>().trim_matches('-').to_string()
        };
        for line in src_line.lines().filter(|l| !l.trim().is_empty()) {
            let Ok(sr) = serde_json::from_str::<serde_json::Value>(line) else { src_skip += 1; continue };
            let sid = sr["id"].as_str().unwrap_or("").to_string();
            if sid.is_empty() || have_lib.contains(&sid) { src_skip += 1; continue; }
            let name = sr["original_name"].as_str().or(Some(sid.as_str())).unwrap_or("").to_string();
            let lower = name.to_lowercase();
            if lower.ends_with(".html") || lower.ends_with(".htm") { src_skip += 1; continue; }
            if sr["lifecycle_state"].as_str() != Some("active") { src_skip += 1; continue; }
            // 原文在 sources/{id}/*.md（导出内嵌，不回源）；多 md 按名序取首个保证确定性
            let mut md_paths: Vec<std::path::PathBuf> = std::fs::read_dir(export_dir.join("sources").join(&sid))
                .map(|rd| rd.flatten().map(|e| e.path())
                    .filter(|p| p.extension().map(|x| x == "md").unwrap_or(false)).collect())
                .unwrap_or_default();
            md_paths.sort();
            let content = md_paths.first().and_then(|p| std::fs::read_to_string(p).ok());
            let Some(content) = content else { src_skip += 1; continue };
            let content = strip_fm.replace(&content, "").trim().to_string();
            if content.is_empty() { src_skip += 1; continue; }
            let date = sr["created_at"].as_str().unwrap_or("").get(..10)
                .filter(|s| !s.is_empty()).map(|s| s.to_string()).unwrap_or_else(|| today.clone());
            let safe_sid: String = sid.chars()
                .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_').take(64).collect();
            if safe_sid.is_empty() { src_skip += 1; continue; }
            let out = inbox_dir.join(format!("{date}-lib-{safe_sid}-{:08x}-{}.md",
                fnv1a64(&sid), slug(&name)));
            let text = format!("---\nsource: nmem-library\ntype: lib\ndate: {date}\nconfidential: internal\norigin: nmem://library/{sid}\ntitle: {name}\n---\n\n{content}\n");
            std::fs::write(&out, text).map_err(|e| format!("写入 {}: {e}", out.display()))?;
            src_w += 1;
        }
    }
    // threads 会话迁移——导出含 nodes/Thread.jsonl（元数据）与
    // content_store/thread_messages.jsonl（消息正文，thread_id+order_index）。
    // 每会话转写为 inbox 的 *-session-*.md（会话 tab 同口径），origin: nmem://thread/ 幂等去重；
    // 会话是原始档案不做工作白名单过滤（与 Shutong 自身会话采集口径一致）。
    let (mut th_w, mut th_skip) = (0i64, 0i64);
    if let Ok(th_line) = std::fs::read_to_string(export_dir.join("nodes/Thread.jsonl")) {
        let re_thr = regex::Regex::new(r"(?m)^origin:\s*nmem://thread/(\S+)").unwrap();
        let mut have_thr: std::collections::HashSet<String> = Default::default();
        if let Ok(rd) = std::fs::read_dir(inbox_dir) {
            for e in rd.flatten() {
                let Ok(text) = std::fs::read_to_string(e.path()) else { continue };
                let head: String = text.chars().take(600).collect();
                if let Some(c) = re_thr.captures(&head) { have_thr.insert(c[1].to_string()); }
            }
        }
        // 消息正文按 thread_id 聚合（order_index 排序）
        let mut msgs: std::collections::HashMap<String, Vec<(i64, String, String)>> = Default::default();
        if let Ok(m_line) = std::fs::read_to_string(export_dir.join("content_store/thread_messages.jsonl")) {
            for line in m_line.lines().filter(|l| !l.trim().is_empty()) {
                let Ok(m) = serde_json::from_str::<serde_json::Value>(line) else { continue };
                let (Some(tid), Some(role), Some(content)) = (
                    m["thread_id"].as_str(), m["role"].as_str(), m["content"].as_str()) else { continue };
                msgs.entry(tid.to_string()).or_default()
                    .push((m["order_index"].as_i64().unwrap_or(0), role.to_string(), content.to_string()));
            }
        }
        for line in th_line.lines().filter(|l| !l.trim().is_empty()) {
            let Ok(t) = serde_json::from_str::<serde_json::Value>(line) else { th_skip += 1; continue };
            let tid = t["thread_id"].as_str().unwrap_or("").to_string();
            if tid.is_empty() || have_thr.contains(&tid) { th_skip += 1; continue }
            let title = t["title"].as_str().unwrap_or("(无标题)");
            let summary = t["summary"].as_str().unwrap_or("");
            let src = t["source"].as_str().unwrap_or("nmem");
            let date = t["created_at"].as_str().unwrap_or("").get(..10)
                .filter(|s| !s.is_empty()).map(|s| s.to_string()).unwrap_or_else(|| today.clone());
            let mut body = format!("# {title}\n\n> {summary}\n\n");
            if let Some(list) = msgs.get(&tid) {
                let mut sorted = list.clone();
                sorted.sort_by_key(|(o, _, _)| *o);
                // 限制每个会话的消息数和每条消息的字符数。
                for (i, (_, role, content)) in sorted.iter().take(2000).enumerate() {
                    let c: String = content.chars().take(8000).collect();
                    body.push_str(&format!("**[{}] {}**\n\n{}\n\n", i + 1, role, c));
                }
            }
            let safe: String = tid.chars()
                .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_').take(64).collect();
            if safe.is_empty() { th_skip += 1; continue }
            let name = format!("{date}-session-nmem-{safe}-{:08x}.md", fnv1a64(&tid));
            let text = format!("---\nsource: session_nmem\ntype: session\ndate: {date}\nconfidential: internal\norigin: nmem://thread/{tid}\ntitle: {title}\ntool_src: {src}\n---\n\n{body}");
            std::fs::write(inbox_dir.join(&name), text)
                .map_err(|e| format!("写入 {name}: {e}"))?;
            th_w += 1;
        }
    }
    Ok(serde_json::json!({"ok": true,
        "memories": {"written": mem_w, "skipped": mem_skip, "filtered": mem_filter},
        "sources": {"written": src_w, "skipped": src_skip},
        "threads": {"written": th_w, "skipped": th_skip}}))
}

/// T15-E：记忆本体入 memories 表（memory.db 真相源，L1 结构层）+
/// 记忆间结构边。零嵌入（真相源无向量列；L0 检索面由 corpus chunks 既有承担）。
/// 行：Memory.jsonl 全版本（含演化史）——latest+active → status='active'/is_latest=1；
/// 其余 → status='superseded'/is_latest=0（演化链可见，检索面 status 过滤不干扰）。
/// id：nmem-{safe(mid)[:24]}-{fnv8} 稳定唯一；幂等键=该 id（INSERT OR IGNORE 计数）。
/// EVOLVES(start=旧→end=新) → 被弃行 supersedes=保留行 id（T1 方向 old.supersedes=new）；
/// content_relation 留演化链结构通道消费，不重复进 links。
/// MEMORY_RELATES_TO/SYNTHESIZED_FROM → links（relation 原值：same_topic/enriches/
/// depends_on 等与既有词表同构；indexed_by 等 5 个长尾原样保留——links 已有
/// crystallized_by 自由 relation 先例）。
/// 工作白名单外（个人项）→ space_id='personal'（空间行随迁幂等建立），与 M2a 的
/// confidential: personal 语料口径成对。
/// 不迁留档：COMPACTS_TO(Thread→)/REVISED_AS(Source→)/SOURCED_FROM(→Source)/
/// MENTIONS(→Entity)——端点非记忆行，无承接面（决策 E，docs/PLAN 详案）。
pub(crate) fn nmem_memtable_import_on(conn: &Connection, export_dir: &Path) -> serde_json::Value {
    // schema 守卫：真相源表族未初始化（裸连接/测试未建表）时显式报错，不逐行静默失败
    let has: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('memories','links','spaces')",
        [], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
    if has < 3 { return serde_json::json!({"error": "memories/links/spaces 表不全（memory schema 未初始化）"}); }
    let (mut w, mut skip) = (0i64, 0i64);
    let line = match std::fs::read_to_string(export_dir.join("nodes/Memory.jsonl")) {
        Ok(t) => t, _ => return serde_json::json!({"rows_written": 0, "error": "缺 nodes/Memory.jsonl"}),
    };
    // personal 空间幂等建立（名称唯一约束；id 固定语义串便于辨识）
    conn.execute("INSERT OR IGNORE INTO spaces(id,name,created_at) VALUES('personal','个人','nmem-migration')", [])
        .inspect_err(qr_noise).ok();
    let mut nid2sid: std::collections::HashMap<String, String> = Default::default();
    const TYPES: &[&str] = &["fact", "decision", "lesson", "preference", "plan",
        "procedure", "learning", "context", "event"];
    for l in line.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(m) = serde_json::from_str::<serde_json::Value>(l) else { skip += 1; continue };
        let mid = m["id"].as_str().unwrap_or("").to_string();
        if mid.is_empty() { skip += 1; continue }
        let safe: String = mid.chars()
            .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_').take(24).collect();
        if safe.is_empty() { skip += 1; continue }
        let sid = format!("nmem-{safe}-{:08x}", fnv1a64(&mid));
        nid2sid.insert(mid, sid.clone());
        let latest = matches!(m["is_latest"].as_str(), Some("True") | Some("true"))
            || m["is_latest"].as_bool() == Some(true);
        let active = m["lifecycle_state"].as_str() == Some("active");
        let (status, is_latest) = if latest && active { ("active", 1) } else { ("superseded", 0) };
        let title = m["title"].as_str().unwrap_or("").to_string();
        let content = m["content"].as_str().unwrap_or("").to_string();
        let imp = m["importance"].as_f64()
            .or_else(|| m["importance"].as_str().and_then(|s| s.parse::<f64>().ok()))
            .unwrap_or(0.5).clamp(0.0, 1.0);
        let unit = m["unit_type"].as_str().unwrap_or("fact");
        let typ = if TYPES.contains(&unit) { unit } else { "fact" };
        let date = m["created_at"].as_str().unwrap_or("").get(..19).unwrap_or("").to_string();
        let personal = !nmem_is_work(&title, m["labels"].as_str().unwrap_or(""), &content);
        let space = if personal { "personal" } else { "default" };
        let n = conn.execute(
            "INSERT OR IGNORE INTO memories(id,title,content,type,importance,labels,created_at,status,supersedes,is_latest,space_id,claim_status)
             VALUES(?,?,?,?,?,?,?,?,'' ,?,?, 'asserted')",
            rusqlite::params![sid, title, content, typ, imp,
                m["labels"].as_str().unwrap_or(""), date, status, is_latest, space])
            .inspect_err(qr_noise).unwrap_or(0);
        if n > 0 { w += 1 } else { skip += 1 }
    }
    // EVOLVES：被弃行 supersedes=保留行（端点双在表才回填——防悬空指针，T1 教训）
    let (mut sup_set, mut sup_skip) = (0i64, 0i64);
    if let Ok(t) = std::fs::read_to_string(export_dir.join("relationships/EVOLVES.jsonl")) {
        for l in t.lines().filter(|l| !l.trim().is_empty()) {
            let Ok(e) = serde_json::from_str::<serde_json::Value>(l) else { continue };
            let (Some(a), Some(b)) = (e["start_id"].as_str(), e["end_id"].as_str()) else { continue };
            let (Some(sa), Some(sb)) = (nid2sid.get(a), nid2sid.get(b)) else { sup_skip += 1; continue };
            let n = conn.execute("UPDATE memories SET supersedes=? WHERE id=? AND supersedes=''",
                rusqlite::params![sb, sa]).inspect_err(qr_noise).unwrap_or(0);
            if n > 0 { sup_set += 1 } else { sup_skip += 1 }
        }
    }
    // MEMORY_RELATES_TO + SYNTHESIZED_FROM → links（INSERT OR IGNORE 天然幂等）
    let (mut lw, mut lskip) = (0i64, 0i64);
    for rel_file in ["relationships/MEMORY_RELATES_TO.jsonl", "relationships/SYNTHESIZED_FROM.jsonl"] {
        let rel_name = if rel_file.contains("SYNTHESIZED") { "synthesized_from" } else { "" };
        let Ok(t) = std::fs::read_to_string(export_dir.join(rel_file)) else { continue };
        for l in t.lines().filter(|l| !l.trim().is_empty()) {
            let Ok(e) = serde_json::from_str::<serde_json::Value>(l) else { continue };
            let (Some(a), Some(b)) = (e["start_id"].as_str(), e["end_id"].as_str()) else { continue };
            let (Some(sa), Some(sb)) = (nid2sid.get(a), nid2sid.get(b)) else { lskip += 1; continue };
            let relation = if rel_name.is_empty() {
                e["properties"]["relation_type"].as_str().unwrap_or("related").to_string()
            } else { rel_name.to_string() };
            let conf = e["properties"]["confidence"].as_f64().unwrap_or(1.0).clamp(0.0, 1.0);
            let n = conn.execute(
                "INSERT OR IGNORE INTO links(src,dst,relation,created_at,confidence,status) VALUES(?,?,?,'nmem-migration',?,'active')",
                rusqlite::params![sa, sb, relation, conf]).inspect_err(qr_noise).unwrap_or(0);
            if n > 0 { lw += 1 } else { lskip += 1 }
        }
    }
    serde_json::json!({"rows_written": w, "rows_skipped": skip,
        "supersedes_set": sup_set, "supersedes_skipped": sup_skip,
        "links_written": lw, "links_skipped": lskip})
}

pub(crate) fn nmem_memtable_import(export_dir: &Path) -> Result<serde_json::Value, String> {
    Ok(nmem_memtable_import_on(&mem_db(), export_dir))
}

/// 旧版 settings/rules.json → guidance_rules（scope=global、
/// kind=manual 即建即生效——旧版 owner 规则系人工策展）。幂等键=标题全等（旧版规则
/// 标题为长 slug 全局唯一）。核心注入 conn 可测；包装层开 mem_db 读导出文件。
pub(crate) fn nmem_rules_import_on(conn: &Connection, rules: &serde_json::Value, actor: &str)
    -> serde_json::Value {
    crate::rules_api::guidance_ensure(conn);
    let (mut w, mut skip) = (0i64, 0i64);
    for r in rules["rules"].as_array().unwrap_or(&vec![]) {
        let title = r["title"].as_str().unwrap_or("").trim();
        let body = r["body"].as_str().unwrap_or("").trim();
        if title.is_empty() || body.is_empty() { skip += 1; continue }
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM guidance_rules WHERE title=?",
            [title], |x| x.get(0)).inspect_err(qr_noise).unwrap_or(0);
        if n > 0 { skip += 1; continue }
        let now = now_utc();
        let ok = conn.execute(
            "INSERT INTO guidance_rules(id,scope,space_id,kind,title,content,status,confidence,evidence,created_by,created_at,updated_at)
             VALUES(?,?,?,?,?,?,?,?,?,?,?,?)",
            rusqlite::params![uuid_v4(), "global", "", "manual", title, body, "active",
                0.8, "[]", actor, now, now]).is_ok();
        if ok { w += 1 } else { skip += 1 }
    }
    serde_json::json!({"written": w, "skipped": skip})
}

pub(crate) fn nmem_rules_import(export_dir: &Path) -> Result<serde_json::Value, String> {
    let p = export_dir.join("settings/rules.json");
    if !p.exists() { return Ok(serde_json::json!({"written": 0, "skipped": 0, "note": "无 settings/rules.json"})); }
    let t = std::fs::read_to_string(&p).map_err(|e| format!("读 rules.json: {e}"))?;
    let v: serde_json::Value = serde_json::from_str(&t).map_err(|e| format!("rules.json 解析: {e}"))?;
    let r = nmem_rules_import_on(&mem_db(), &v, "nmem-import");
    // 宿主 AGENTS.md 规则块同步是生产副作用（解析 data_root），留在包装层——
    // 核心注入 conn 保持纯逻辑可测（G6 守卫：测试不触生产目录）。
    if r["written"].as_i64().unwrap_or(0) > 0 { crate::rules_api::rules_sync_hosts(); }
    Ok(r)
}

/// zip 包自动解包（旧版 export 默认产物）；目录则直用。rules 通道（settings/rules.json
/// → guidance_rules）随导出目录一并执行。
pub(crate) fn nmem_import_path(path: &str, opts: &NmemImportOpts) -> Result<serde_json::Value, String> {
    let p = std::path::PathBuf::from(path);
    if !p.exists() { return Err(format!("路径不存在: {path}")); }
    let tmp_dir: Option<std::path::PathBuf>; // zip 解包临时目录（目录形态为 None）
    let root = if p.extension().map(|x| x == "zip").unwrap_or(false) {
        let tmp = std::env::temp_dir().join(format!("st-nmem-import-{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
        tmp_dir = Some(tmp.clone());
        let root = (|| -> Result<std::path::PathBuf, String> {
            let f = std::fs::File::open(&p).map_err(|e| e.to_string())?;
            let mut za = zip::ZipArchive::new(f).map_err(|e| format!("zip 打开失败: {e}"))?;
            za.extract(&tmp).map_err(|e| format!("zip 解包失败: {e}"))?;
            // 兼容 zip 内单层包装目录（根可能直接是 manifest 或含一层目录）
            if tmp.join("manifest.json").exists() { return Ok(tmp.clone()); }
            let mut dirs: Vec<std::path::PathBuf> = std::fs::read_dir(&tmp).map_err(|e| e.to_string())?
                .flatten().filter(|e| e.path().is_dir()).map(|e| e.path()).collect();
            dirs.sort();
            dirs.iter().find(|d| d.join("manifest.json").exists()).cloned()
                .ok_or_else(|| "zip 内未见 manifest.json——请确认是 nmem 导出包".into())
        })();
        match root { Ok(r) => r, Err(e) => { let _ = std::fs::remove_dir_all(&tmp); return Err(e); } }
    } else if p.is_dir() { tmp_dir = None; p.clone() } else {
        return Err("路径须为 nmem 导出目录或 .zip".into());
    };
    let mut v = nmem_export_import(&root, &corpus_inbox_dir(), opts)?;
    v["rules"] = nmem_rules_import(&root)?;
    // T15-E：记忆本体+结构边（memories 表 supersedes/links）随导入自动执行（幂等）
    v["memtable"] = nmem_memtable_import(&root)?;
    if let Some(t) = tmp_dir { let _ = std::fs::remove_dir_all(&t); }
    Ok(v)
}

/// inbox md 清单（顶层+一层子目录，与 kg 管线同口径）
pub(crate) fn inbox_md_files() -> Vec<std::path::PathBuf> { inbox_md_files_in(&corpus_inbox_dir()) }

pub(crate) fn inbox_md_files_in(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut top: Vec<std::path::PathBuf> = match std::fs::read_dir(root) {
        Ok(rd) => rd.flatten().map(|e| e.path()).collect(),
        Err(_) => vec![],
    };
    let mut all: Vec<std::path::PathBuf> = top.iter().filter(|p|
        p.extension().map(|x| x == "md").unwrap_or(false) && p.is_file()).cloned().collect();
    for p in top.drain(..) {
        if p.is_dir() {
            if let Ok(rd) = std::fs::read_dir(&p) {
                for e in rd.flatten() {
                    let c = e.path();
                    if c.extension().map(|x| x == "md").unwrap_or(false) { all.push(c); }
                }
            }
        }
    }
    all.sort();
    all.dedup();
    all
}

/// 语料入库（ingest/import_inbox 队列任务体）。
/// 收养策略：文件已有 origin='python' 块且账外 → 只补账不重嵌（LanceDB 镜像与自建块同向量空间）；
/// 新文件/变更文件 → 该文件旧块全删重切（origin='desktop'），无重复无半成品（每文件单事务）。
/// 大导入分批进度可视化——每 10 文件向 jobs.progress 刷「已处理 N/M · 新嵌 C 块 · 当前文件」。
///jid=0 时（CLI 直调）跳过进度；进度更新失败静默（不阻断导入）。
pub(crate) fn ingest_progress_flush(jid: i64, done: usize, total: usize, chunks: i64, current: &str) {
    if jid <= 0 { return; }
    let Ok(q) = Connection::open(kernel_db()) else { return };
    let _ = q.execute("UPDATE jobs SET progress=? WHERE id=?", rusqlite::params![
        format!("导入中 {done}/{total} 文件 · 新嵌 {chunks} 块 · {current}"), jid])
        .inspect_err(|e| log_event("warn", "db-write", &e.to_string()));
}

pub(crate) fn ingest_inbox_native() -> Result<serde_json::Value, String> {
    ingest_inbox_native_jid(0)
}

/// 换血重写循环——同文件同文本只入一份（ seen_text 先例，
/// CLI ingest / reprocess 通道同款口径）。会话 md 是追加式快照，同一条消息可重复出现
/// 几十遍；内容变更后 sig 过期走本通道全量重灌时若无去重， 已治理的同文件重复
/// 块会回潮。从 ingest_inbox_native_jid 抽出可测
/// （自备事务由调用方开/提交，本函数只写不提交）；返回去重后实际落库块数。
fn chunks_rewrite_dedup(tx: &rusqlite::Transaction, name: &str, dtype: &str, date: &str,
    occurred: (&str, &str), space: &str, pieces: Vec<(String, String)>, vecs: Vec<Vec<f32>>) -> Result<i64, String> {
    let (os, oe) = occurred;
    let mut n = 0i64;
    let mut seen_text: std::collections::HashSet<String> = std::collections::HashSet::new();
    for ((section, seg), v) in pieces.into_iter().zip(vecs) {
        if !seen_text.insert(seg.clone()) { continue; }
        tx.execute("INSERT INTO chunks(file,section,type,date,occurred_start,occurred_end,text,vector,vector_i8,origin,space_id) VALUES(?,?,?,?,?,?,?,?,?, 'desktop', ?)",
            rusqlite::params![name, section, dtype, date, occ_opt(os), occ_opt(oe),
                seg, vec_to_blob(&v), vec_to_i8_blob_prefix(&v, MRL_DIM), space]).map_err(|e| e.to_string())?;
        n += 1;
    }
    Ok(n)
}

pub(crate) fn ingest_inbox_native_jid(jid: i64) -> Result<serde_json::Value, String> {
    let mut conn = Connection::open(&kernel_db()).map_err(|e| e.to_string())?;
    conn.execute_batch(
        // 随迁 space_id 列对齐 conn.rs v5 生产 DDL——
        // 下方换血 DELETE 带 space_id 谓词，自举窄表缺列会在全新库上 no such column。
        "CREATE TABLE IF NOT EXISTS chunks(
           id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT,
           text TEXT, vector BLOB, vector_i8 BLOB, origin TEXT NOT NULL DEFAULT 'python',
           space_id TEXT NOT NULL DEFAULT 'default');
         CREATE TABLE IF NOT EXISTS ingest_ledger(
           file TEXT PRIMARY KEY, sig TEXT, updated_at TEXT);").map_err(|e| e.to_string())?;
    chunks_ensure_occurred_columns(&conn); // H6：自举建表随迁 occurred 双列+部分索引（幂等）
    conn.execute_batch("CREATE TABLE IF NOT EXISTS ingest_errors(\
           file TEXT PRIMARY KEY, error TEXT NOT NULL, ts TEXT NOT NULL);").map_err(|e| e.to_string())?;
    // 零产出审计表（CLI/队列直跑不经 main 初始化，随自举建表）
    conn.execute_batch("CREATE TABLE IF NOT EXISTS ingest_anomalies(\
           id INTEGER PRIMARY KEY AUTOINCREMENT, time TEXT, source TEXT, path TEXT,\
           reason TEXT, stage TEXT, resolved_at TEXT NOT NULL DEFAULT '');").map_err(|e| e.to_string())?;
    let (mut ingested, mut adopted, mut chunks, mut failed) = (0i64, 0i64, 0i64, 0i64);
    let mut emb: Option<Embedder> = None;
    let files = inbox_md_files();
    let total_files = files.len();
    for (fi, f) in files.into_iter().enumerate() {
        let name = f.file_name().map(|x| x.to_string_lossy().to_string()).unwrap_or_default();
        if jid > 0 && fi % 10 == 0 {
            ingest_progress_flush(jid, fi, total_files, chunks, &name);
        }
        let Ok(md) = std::fs::metadata(&f) else { continue };
        // sig 从 mtime:len 改内容 sha256 前 16 位——触碰 mtime/重导不再触发全量重嵌重抽
        let sig = file_content_sig(&f).or_else(|| file_legacy_sig(&f)).unwrap_or_default();
        // S1-A 空文件守卫：0 字节源几乎必然是意外截断，换血会把旧索引清空
        // （09-15 观测表明r12batch4tes 空文件被「合法空内容」吃掉 4 块索引）——跳过并示警
        if md.len() == 0 {
            let _ = conn.execute(
                "INSERT OR REPLACE INTO ingest_errors VALUES(?,?,datetime('now'))",
                rusqlite::params![name, "源文件 0 字节（疑似意外截断），已跳过不换血"])
                .inspect_err(|er| log_event("warn", "db-write", &er.to_string()));
            log_event("warn", "ingest", &format!("{name}: 0 字节，跳过（防索引清空）"));
            continue;
        }
        let known: Option<String> = conn.query_row(
            "SELECT sig FROM ingest_ledger WHERE file=?", [&name], |r| r.get(0)).inspect_err(qr_noise).ok();
        if known.as_deref() == Some(sig.as_str()) { continue; }
        // 存量迁移：旧账（mtime:len）与旧口径命中=内容未动，只补账升新口径，
        // 零重嵌跨过格式切换（升级首扫不再全量重嵌）
        if let Some(old_sig) = known.as_deref() {
            if file_legacy_sig(&f).as_deref() == Some(old_sig) {
                conn.execute("INSERT OR REPLACE INTO ingest_ledger VALUES(?,?,datetime('now'))",
                    rusqlite::params![name, sig]).map_err(|e| e.to_string())?;
                continue;
            }
        }
        // 收养：账外但已有 python 镜像块 → 信任现块只补账（零重嵌）
        let py: i64 = conn.query_row(
            "SELECT COUNT(*) FROM chunks WHERE file=? AND (origin IS NULL OR origin='python')",
            [&name], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(0);
        if py > 0 && known.is_none() {
            conn.execute("INSERT OR REPLACE INTO ingest_ledger VALUES(?,?,datetime('now'))",
                rusqlite::params![name, sig]).map_err(|e| e.to_string())?;
            adopted += 1;
            continue;
        }
        // S1-A：单文件失败只记 ingest_errors 继续跑其余文件（此前一个坏文件
        // 会 ? 穿透炸掉整个 ingest job，字母序其后的文件全部得不到处理）
        let md_len = md.len(); // H4：零产出断言取样（源字节数，闭包外取）
        let outcome = (|| -> Result<i64, String> {
            let text = std::fs::read_to_string(&f).map_err(|e| format!("读取失败: {e}"))?;
            let (meta, body) = parse_frontmatter(&text);
            let dtype = meta.get("type").cloned().unwrap_or_else(|| detect_type(&name));
            let doc_space = crate::ingest::ingest_doc_space(&meta);
            // H6 双时间轴：文档级有效时间提取一次（frontmatter date > 正文落款；补录文书
            // 的正文事件日期由此生效），全 chunk 继承；提取不到留 NULL 不猜
            let (h6_os, h6_oe) = extract_occurred_from_doc(&meta, &body);
            // 坏 date 根因第三站点收口：文件名片段任何分支不再进 date 列，
            // 兜底链=frontmatter > 文件名 ISO 前缀 > occurred > 空串（与 ingest.rs 两通道同口径）
            let date = crate::ingest::ingest_doc_date(&name, &meta, &h6_os, &h6_oe);
            let anchored = anchor_body(&body, &date);
            let pieces = chunk_markdown(&anchored, &name, &dtype);
            let piece_n = pieces.len(); // H4：零产出断言取样（into_iter 消费前）
            // 坏 gguf → 单文件 Err 记 ingest_errors 继续其余文件
            //（S1-A 单文件失败不炸整 job 口径；原 load panic 整个 ingest 中断）
            if emb.is_none() { emb = Some(Embedder::load()?); }
            // 嵌入输入带面包屑前缀（W1 口径补齐接缝；text 列仍存
            // chunks_rewrite_dedup 写入的原文本 seg，显示/原文检索不受污染）
            let texts = embed_input_with_breadcrumb(&name, &pieces);
            let vecs = emb.as_mut().unwrap().embed(&texts);
            let tx = conn.transaction().map_err(|e| e.to_string())?;
            // + ：按文档 frontmatter space（缺省 default）换血——
            // 既保身份同名块共存隔离，又防非 default 空间文档被 03:07 夜间扫描拖回 default。
            tx.execute("DELETE FROM chunks WHERE file=? AND space_id=?",
                rusqlite::params![name, doc_space]).map_err(|e| e.to_string())?;
            // 换血重写走同文本去重（chunks_rewrite_dedup，见其头注）
            let n = chunks_rewrite_dedup(&tx, &name, &dtype, &date, (&h6_os, &h6_oe), &doc_space, pieces, vecs)?;
            tx.execute("INSERT OR REPLACE INTO ingest_ledger VALUES(?,?,datetime('now'))",
                rusqlite::params![name, sig]).map_err(|e| e.to_string())?;
            tx.commit().map_err(|e| e.to_string())?;
            resident_notify_file(&conn, &name); // T2.3/F2：常驻快照后台重装通知（提交后；立即返回）
            // 零产出断言——可见正文非空却产出零块=解析/分块/写库吞文（「存进去了但查不到」
            // 的静默失败形态），告警+审计；纯 frontmatter/纯标题文件本就无可索引正文，合法零不告警
            if n == 0 {
                if let Some(stage) = ingest_zero_stage(md_len, &anchored, piece_n) {
                    ingest_anomaly_record(&conn, "queue", &name,
                        &format!("原文 {} 字节（可见正文非空）但产出 0 块", md_len), stage);
                }
            }
            Ok(n)
        })();
        match outcome {
            Ok(n) => {
                let _ = conn.execute("DELETE FROM ingest_errors WHERE file=?", [&name]);
                ingested += 1;
                chunks += n;
            }
            Err(e) => {
                failed += 1;
                let _ = conn.execute(
                    "INSERT OR REPLACE INTO ingest_errors VALUES(?,?,datetime('now'))",
                    rusqlite::params![name, e]).inspect_err(|er| log_event("warn", "db-write", &er.to_string()));
                log_event("warn", "ingest", &format!("{name}: {e}（旧索引块保留）"));
            }
        }
    }
    Ok(serde_json::json!({"ingested": ingested, "adopted": adopted, "chunks": chunks, "failed": failed}))
}

// ── 评审 补测：M2 queue 通道同文本去重 + compact 写路径（盲区补测）。
// 手法同 h4_ingest_anomaly_tests：ST_HOME_TEST_LOCK 整测持锁钉临时目录（ 评审 #1
// 惯例，防并行 env 竞态）；compact 走注入式 core（先例 reprocess_file_with）注假合并/
// 假向量，免真 LLM/真模型依赖；断言按实现真实契约写（双库状态迁移/保留/出账语义）。──
#[cfg(test)]
pub(crate) mod t13_compact_and_m2_dedup_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// ST_HOME=$tmp 夹具：memory.db（真相源，全列入参列）+ kernel.db（memories/outbox）。
    /// 整测持 ST_HOME_TEST_LOCK（h4 惯例）；G3 线程级日志 override 防 log_event 落生产。
    fn compact_fixture(tag: &str) -> (std::sync::MutexGuard<'static, ()>, Connection, Connection, std::path::PathBuf) {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = std::env::temp_dir().join(format!("st_t13_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("ST_HOME", home.to_str().unwrap());
        crate::log::log_path_override_set(
            Some(home.join("logs/kernel.log").to_str().unwrap().to_string()));
        let mem = Connection::open(home.join("memory.db")).unwrap();
        mem.execute_batch("CREATE TABLE memories(
            id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT, importance REAL,
            labels TEXT, source_ref TEXT, created_at TEXT, status TEXT, owner TEXT,
            last_confirmed TEXT, claim_status TEXT, importance_cap REAL, relation TEXT,
            is_latest INTEGER, valid_from TEXT, valid_to TEXT, cognitive_type TEXT,
            follow_up_at TEXT, supersedes TEXT, space_id TEXT)").unwrap();
        let kernel = Connection::open(home.join("kernel.db")).unwrap();
        kernel.execute_batch("CREATE TABLE memories(
            id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT, importance REAL,
            labels TEXT, source_ref TEXT, status TEXT, vector BLOB, origin TEXT,
            space_id TEXT, rev INTEGER);
            CREATE TABLE outbox(event_id TEXT PRIMARY KEY, space_id TEXT, object_type TEXT,
            object_id TEXT, op TEXT, base_revision INTEGER, revision INTEGER, payload TEXT, created_at TEXT)").unwrap();
        (lock, mem, kernel, home)
    }

    /// 真相源候选行：active+importance<0.5+created_at 老（超 30 天口径窗）。
    /// recent=true 时 created_at 取昨天（须被时间闸排除）。
    fn seed_old_memory(mem: &Connection, id: &str, space: &str, importance: f64, recent: bool) {
        let created = if recent {
            (chrono::Utc::now() - chrono::Duration::days(1)).to_rfc3339()
        } else {
            "2026-01-01T00:00:00+00:00".to_string()
        };
        mem.execute("INSERT INTO memories(id,title,content,type,importance,labels,created_at,status,space_id)
            VALUES(?1,?1,?1,'fact',?2,'旧',?3,'active',?4)",
            rusqlite::params![id, importance, created, space]).unwrap();
    }

    /// kernel 镜像行：active + 归一化假向量 blob（cosine 同向量=1.0、正交=0.0）。
    fn seed_kernel_row(kernel: &Connection, id: &str, space: &str, vec: &[f32]) {
        kernel.execute("INSERT INTO memories(id,title,content,importance,labels,status,vector,origin,space_id,rev)
            VALUES(?1,?1,?1,0.3,'','active',?2,'python',?3,1)",
            rusqlite::params![id, vec_to_blob(vec), space]).unwrap();
    }

    const V_A: &[f32] = &[1.0, 0.0]; // 组内同向量（cosine=1.0）；正交向量按行内联给

    /// queue 通道换血重写同文本去重——重复块只入一份、首次出现者保留。
    /// （不依赖 ST_HOME：chunks_rewrite_dedup 纯入参事务，无 data_file 解析。）
    #[test]
    fn m2_queue_rewrite_dedup_keeps_one_copy_per_identical_text() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE chunks(
            id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT,
            occurred_start TEXT, occurred_end TEXT, text TEXT, vector BLOB, vector_i8 BLOB,
            origin TEXT NOT NULL DEFAULT 'python', space_id TEXT NOT NULL DEFAULT 'default')").unwrap();
        // 追加式快照形态：同一条消息文本重复出现（A×3 + B + C），section 各不相同
        let pieces = vec![
            ("第一节".to_string(), "重复消息甲".to_string()),
            ("第二节".to_string(), "重复消息甲".to_string()),
            ("第三节".to_string(), "唯一消息乙".to_string()),
            ("第四节".to_string(), "重复消息甲".to_string()),
            ("第五节".to_string(), "唯一消息丙".to_string()),
        ];
        let vecs: Vec<Vec<f32>> = pieces.iter().map(|_| vec![1.0, 0.0]).collect();
        let tx = conn.transaction().unwrap();
        let n = chunks_rewrite_dedup(&tx, "2026-10-11-session-x.md", "session", "2026-10-11",
            ("", ""), "sp_ws", pieces, vecs).unwrap();
        tx.commit().unwrap();
        assert_eq!(n, 3, "5 块中 2 块同文本重复，去重后只落 3 块");
        let sp_cnt: i64 = conn.query_row(
            "SELECT COUNT(*) FROM chunks WHERE space_id='sp_ws'", [], |r| r.get(0)).unwrap();
        assert_eq!(sp_cnt, 3, "chunks_rewrite_dedup 须显式写入传入 space_id");
        let (total, dup): (i64, i64) = conn.query_row(
            "SELECT COUNT(*), COUNT(*) FILTER (WHERE text='重复消息甲') FROM chunks",
            [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((total, dup), (3, 1), "同文本只入一份: total={total} dup={dup}");
        // 首次出现者保留（section=第一节），后续重复丢弃
        let sec: String = conn.query_row(
            "SELECT section FROM chunks WHERE text='重复消息甲'", [], |r| r.get(0)).unwrap();
        assert_eq!(sec, "第一节", "保留首次出现的块");
        let texts: Vec<String> = {
            let mut st = conn.prepare("SELECT text FROM chunks ORDER BY id").unwrap();
            st.query_map([], |r| r.get(0)).unwrap().flatten().collect()
        };
        assert_eq!(texts, vec!["重复消息甲", "唯一消息乙", "唯一消息丙"], "不重复文本全保留且保序");
    }

    /// 闸门：memory_compaction 关（缺省）→ 真入口 skipped，不触库。
    #[test]
    fn compact_native_disabled_gate_skips() {
        let (_g, _m, _k, _home) = compact_fixture("gate_off");
        let out = compact_memories_native().unwrap();
        assert_eq!(out["skipped"], serde_json::json!("memory_compaction disabled"), "{out}");
    }

    /// 闸门：开 + 候选不足 3 → skipped（经真入口过 config 闸，未触 LLM）。
    #[test]
    fn compact_native_enabled_insufficient_candidates_skips() {
        let (_g, mem, _k, home) = compact_fixture("gate_on");
        std::fs::write(home.join("config.json"),
            r#"{"intelligence":{"memory_compaction":true}}"#).unwrap();
        seed_old_memory(&mem, "t1", "default", 0.3, false);
        seed_old_memory(&mem, "t2", "default", 0.3, false);
        let out = compact_memories_native().unwrap();
        assert_eq!(out["skipped"], serde_json::json!("insufficient candidates (2 < 3)"), "{out}");
    }

    /// 核心契约（写路径主链）：同空间 ≥3 相似旧记忆 → 双库置 compacted（kernel rev+1、
    /// 行保留）、新合并记忆双库 active（labels/type/importance/origin/source_ref/space
    /// 继承）、outbox 记账 upsert 事件；返回口径 candidates/merged/groups。
    #[test]
    fn compact_core_merges_group_marks_old_compacted_in_both_dbs() {
        let (_g, mem, kernel, _home) = compact_fixture("happy");
        for id in ["old1", "old2", "old3"] {
            seed_old_memory(&mem, id, "sp1", 0.3, false);
            seed_kernel_row(&kernel, id, "sp1", V_A);
        }
        let out = compact_memories_core(
            |source| {
                assert!(source.contains("- "), "合并输入须为源记忆条目列表: {source}");
                Some("合并后的综合记忆正文".to_string())
            },
            |texts| Ok(texts.iter().map(|_| vec![0.5, 0.5]).collect()),
        ).unwrap();
        assert_eq!(out["candidates"], serde_json::json!(3), "{out}");
        assert_eq!(out["merged"], serde_json::json!(3), "组内 3 条旧记忆全部并组: {out}");
        assert_eq!(out["groups"], serde_json::json!(1), "{out}");
        // 旧记忆：kernel 侧 compacted + rev+1（保留行不删）；真相源侧 compacted
        let krows: Vec<(String, i64)> = {
            let mut st = kernel.prepare(
                "SELECT status, rev FROM memories WHERE id LIKE 'old%' ORDER BY id").unwrap();
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().flatten().collect()
        };
        assert_eq!(krows, vec![("compacted".to_string(), 2), ("compacted".to_string(), 2), ("compacted".to_string(), 2)],
            "kernel 侧旧记忆置 compacted 且 rev+1: {krows:?}");
        let mstat: Vec<String> = {
            let mut st = mem.prepare("SELECT status FROM memories WHERE id LIKE 'old%' ORDER BY id").unwrap();
            st.query_map([], |r| r.get(0)).unwrap().flatten().collect()
        };
        assert_eq!(mstat, vec!["compacted", "compacted", "compacted"], "真相源侧同步置 compacted");
        // 新合并记忆：双库 active，元数据按实现契约
        let (nid,): (String,) = kernel.query_row(
            "SELECT id FROM memories WHERE id LIKE 'mem_%' AND status='active'", [], |r| Ok((r.get(0)?,))).unwrap();
        let (title, content, typ, imp, labels, origin, space, sref): (String, String, String, f64, String, String, String, String) =
            kernel.query_row("SELECT title,content,type,importance,labels,origin,space_id,source_ref \
                FROM memories WHERE id=?", [&nid], |r|
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?))).unwrap();
        assert_eq!(title, "[压缩合并×3]");
        assert_eq!(content, "合并后的综合记忆正文");
        assert_eq!((typ.as_str(), labels.as_str(), origin.as_str(), space.as_str()), ("fact", "compacted", "desktop", "sp1"));
        assert!((imp - 0.6).abs() < 1e-9, "合并记忆 importance=0.6: {imp}");
        assert_eq!(sref, r#"["old1","old2","old3"]"#, "source_ref=组员 id JSON（可溯源）");
        let (m_n, m_status): (i64, String) = mem.query_row(
            "SELECT COUNT(*), MAX(status) FROM memories WHERE id=?", [&nid], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((m_n, m_status.as_str()), (1, "active"), "真相源侧同步落新记忆 active");
        // outbox 记账：memory upsert 事件指向新 id
        let (ev_object, ev_op, ev_rev): (String, String, i64) = kernel.query_row(
            "SELECT object_id, op, revision FROM outbox WHERE object_type='memory'", [], |r|
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!((ev_object.as_str(), ev_op.as_str(), ev_rev), (nid.as_str(), "upsert", 1));
    }

    /// 空间隔离 + 向量相似度契约：同向量但跨空间（2+2）不并组；同空间但两两正交
    /// （cosine=0）也不并组——均不产生提案，全部行保持 active（压缩绝不跨空间吞并/
    /// 吞并不相似记忆）。
    #[test]
    fn compact_core_space_isolation_and_dissimilar_vectors_keep_active() {
        let (_g, mem, kernel, _home) = compact_fixture("nogroup");
        // 跨空间同向量：A×2 + B×2（每组都 <3）
        seed_old_memory(&mem, "s1", "spA", 0.3, false);
        seed_old_memory(&mem, "s2", "spA", 0.3, false);
        seed_old_memory(&mem, "s3", "spB", 0.3, false);
        seed_old_memory(&mem, "s4", "spB", 0.3, false);
        for id in ["s1", "s2", "s3", "s4"] {
            seed_kernel_row(&kernel, id, if id.ends_with('3') || id.ends_with('4') { "spB" } else { "spA" }, V_A);
        }
        // 同空间互相正交：C×3（两两 cosine=0，不满足 >0.75 不成组）
        for (id, v) in [("d1", &[1.0, 0.0, 0.0][..]), ("d2", &[0.0, 1.0, 0.0][..]), ("d3", &[0.0, 0.0, 1.0][..])] {
            seed_old_memory(&mem, id, "spC", 0.3, false);
            seed_kernel_row(&kernel, id, "spC", v);
        }
        let merged_called = std::cell::Cell::new(false);
        let out = compact_memories_core(|_src| { merged_called.set(true); Some("不该被调用".into()) },
            |texts| Ok(texts.iter().map(|_| vec![1.0, 0.0]).collect())).unwrap();
        assert_eq!(out["merged"], serde_json::json!(0), "无成组即无合并: {out}");
        assert_eq!(out["groups"], serde_json::json!(0), "{out}");
        assert!(!merged_called.get(), "无组不得触发 LLM 合并（预算保护）");
        let active: i64 = kernel.query_row(
            "SELECT COUNT(*) FROM memories WHERE status='active'", [], |r| r.get(0)).unwrap();
        assert_eq!(active, 7, "不成组场景全部行保持 active");
        let compacted: i64 = kernel.query_row(
            "SELECT COUNT(*) FROM memories WHERE status='compacted'", [], |r| r.get(0)).unwrap();
        assert_eq!(compacted, 0, "不得有任何行被置 compacted");
    }

    /// LLM 静默降级契约：成组但 merge 返回 None（LLM 失败/空输出）→ 该组放弃，
    /// 全部行保持 active，不写任何 half 态。
    #[test]
    fn compact_core_llm_failure_degrades_silently_keeps_active() {
        let (_g, mem, kernel, _home) = compact_fixture("llm_none");
        for id in ["f1", "f2", "f3"] {
            seed_old_memory(&mem, id, "sp1", 0.3, false);
            seed_kernel_row(&kernel, id, "sp1", V_A);
        }
        let out = compact_memories_core(|_src| None,
            |_texts| Ok(vec![vec![1.0, 0.0]])).unwrap();
        assert_eq!(out["merged"], serde_json::json!(0), "{out}");
        let (active, compacted): (i64, i64) = kernel.query_row(
            "SELECT COUNT(*) FILTER (WHERE status='active'), COUNT(*) FILTER (WHERE status='compacted') \
             FROM memories", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((active, compacted), (3, 0), "LLM 失败组放弃，行保持 active");
    }

    /// 候选闸：importance≥0.5 与 30 天内新记忆不进候选（保护高价值/新记忆不被压缩）。
    #[test]
    fn compact_core_candidate_gates_exclude_high_importance_and_recent() {
        let (_g, mem, _kernel, _home) = compact_fixture("gates");
        seed_old_memory(&mem, "g1", "sp1", 0.3, false); // 合格
        seed_old_memory(&mem, "g2", "sp1", 0.8, false); // 高重要性 → 排除
        seed_old_memory(&mem, "g3", "sp1", 0.3, true);  // 昨天创建 → 排除
        let out = compact_memories_core(|_s| Some("x".into()), |_t| Ok(vec![])).unwrap();
        assert_eq!(out["skipped"], serde_json::json!("insufficient candidates (1 < 3)"),
            "价值/时间双闸后仅 1 条候选: {out}");
    }

    /// kg 死信桥 flags 写入——原 7 值 INSERT 对 8 列 flags 表
    /// （含 deferred_until，memory_aging_on/conn.rs 建表口径）必失败且被 .is_ok 吞，
    /// 死信永进不了审阅中心。锚：n_retries>=3 死信 → memory.db flags 落 kg_dead_letter
    /// 行；幂等重跑不重复报。
    #[test]
    fn kg_dead_letter_bridge_writes_flags_into_memory_db() {
        let _lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // ST_HOME 指到 uuid 子目录的 data/：corpus/inbox 解析为其兄弟目录（本测试独占、
        // 无 stray md 文件），抽取环确定性 no-op（共享 temp 根下的 corpus/inbox 有其他
        // 测试遗留文件会污染 done 计数）。
        let home = std::env::temp_dir().join(format!("st_t13_dlx_{}/data", &uuid_v4()[..8]));
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("ST_HOME", home.to_str().unwrap());
        crate::log::log_path_override_set(
            Some(home.join("logs/kernel.log").to_str().unwrap().to_string()));
        // kernel.db：kg schema + 一条 n_retries=3 死信（corpus/inbox 无 md 文件 → 抽取环 no-op）
        let kconn = kg_conn().expect("kg_conn");
        kconn.execute(
            "INSERT INTO kg_failed(file,error,n_retries,last_at) VALUES('dead.md','LLM 抽取不可用',3,?)",
            [now_utc()]).unwrap();
        // memory.db：flags 表为 8 列现行 schema（含 deferred_until——旧 7 值 INSERT 在此必失败）
        Connection::open(home.join("memory.db")).unwrap().execute_batch(
            "CREATE TABLE IF NOT EXISTS flags(id TEXT PRIMARY KEY,kind TEXT,mem_ids TEXT,reason TEXT,
            status TEXT DEFAULT 'open',created_at TEXT,expires_at TEXT,deferred_until TEXT DEFAULT '');").unwrap();
        let out = kg_extract_pending(None, false);
        assert_eq!(out["done"], serde_json::json!(0), "无 md 文件零抽取: {out}");
        assert_eq!(out["failed"], serde_json::json!(0), "{out}");
        let mc = Connection::open(home.join("memory.db")).unwrap();
        let (n, kind, reason, status): (i64, String, String, String) = mc.query_row(
            "SELECT COUNT(*), MAX(kind), MAX(reason), MAX(status) FROM flags WHERE id LIKE 'kgf_%'",
            [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap();
        assert_eq!(n, 1, "死信 flag 恰落一行（旧口径 0 行静默失效）");
        assert_eq!(kind, "kg_dead_letter", "kind 口径不变: {kind}");
        assert_eq!(status, "open", "open 待审: {status}");
        assert!(reason.contains("3 次失败") && reason.contains("LLM 抽取不可用"), "reason 带死信错误: {reason}");
        // 幂等：重跑 INSERT OR REPLACE 同 id 不重复报
        let _ = kg_extract_pending(None, false);
        let n2: i64 = mc.query_row(
            "SELECT COUNT(*) FROM flags WHERE id LIKE 'kgf_%'", [], |r| r.get(0)).unwrap();
        assert_eq!(n2, 1, "确定性 id 重跑不刷屏");
    }
}

// ═══ LR 批 R 修正（F 前置）：kg_merge_entities_into_kernel 版本号写入 ═══
// R 复核【F前置遗留】：本函数事务尾曾无条件置 user_version=8——在 entities.db 归档
// 改名持续失败的库上（本函数自预期的重试态：数据已并入、仅 rename 失败、conn.rs
// 每次启动无条件重跑 merge），每次启动把已过 v12 的库打回 8，版本 12↔8 隔次启动
// 摆动、v12 populate 回放复活（回滚语义被静默破坏）。收口：版本号写入统一归
// conn.rs 迁移链 sver 门（只升不降，F 修2 v6/v7/v10 同族），本函数不再写。
#[cfg(test)]
mod lr_r8_version_write_anchor_tests {
    /// 防回退静态检查（s4_topn_clamp_anchored 同型）：kg_merge_entities_into_kernel
    /// 函数体内禁止出现任何 user_version 读写 SQL——版本号归属 conn.rs 迁移链
    /// sver 门。若未来确需在函数内恢复版本语义，须连本锚与行为测试
    /// （auth.rs kg_merge_rename_fail_holds_high_user_version）一并重审，
    /// 且不得违反「版本只升不降」。
    #[test]
    fn kg_merge_fn_body_has_no_user_version_write() {
        let src = include_str!("memhealth.rs");
        let seg = src.split("pub(crate) fn kg_merge_entities_into_kernel").nth(1)
            .expect("kg_merge_entities_into_kernel 定义可定位");
        let body = &seg[..seg.find("\n}").expect("kg_merge_entities_into_kernel 函数体可定位")];
        assert!(!body.contains("PRAGMA user_version"),
            "user_version 写入属 conn.rs 迁移链 sver 门（只升不降）；本函数体内禁止出现——\
             历史上事务尾无条件置 8 曾致版本 12↔8 摆动、v12 populate 回放复活（R 复审遗留）");
    }
}

// ═══ 预算触顶死信文案穿透 ═══
// 问题定位：图谱抽取死信「LLM 抽取不可用（全段无响应）」实为当日同步云调用次数触顶
//（默认 240/日）——llm_chat_as 预算闸拒绝静默 return None，kg 层只见 None 无从区分
//「预算触顶」与「模型不可用」。本组测试钉死两端契约：预算触顶死信点名预算（含次数），
// 真·无响应（发出但失败）保留「全段无响应」原文案。
// 手法同 t13：ST_HOME_TEST_LOCK 整测持锁钉临时目录 + 日志 override 防落生产。
#[cfg(test)]
mod t_fix7_kg_budget_reason_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// ST_HOME=$tmp 夹具：云路由 llm.json + kernel.db（空 llm_usage 表）+ 日志 override。
    /// 返回 (锁, home)；预算 cap 由调用方按用例设 ST_LLM_DAILY_BUDGET。
    fn fix7_fixture(tag: &str, llm_json: &str)
        -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = std::env::temp_dir().join(format!("st_fix7kg_{tag}_{}", &crate::uuid_v4()[..8]));
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("ST_HOME", home.to_str().unwrap());
        std::fs::write(home.join("llm.json"), llm_json).unwrap();
        let k = rusqlite::Connection::open(home.join("kernel.db")).unwrap();
        k.execute_batch(
            "CREATE TABLE llm_usage(ts TEXT, tokens_in INTEGER, tokens_out INTEGER,
             source TEXT, purpose TEXT, run_id TEXT DEFAULT '', channel TEXT DEFAULT 'interactive');").unwrap();
        crate::log::log_path_override_set(
            Some(home.join("logs/kernel.log").to_str().unwrap().to_string()));
        (lock, home)
    }

    fn fix7_doc(home: &std::path::Path) -> std::path::PathBuf {
        let f = home.join("fix7_doc.md");
        // 90 字正文：过 kg_extract_segments 的 80 字门槛（<80 短文直接空结果不碰 LLM）
        std::fs::write(&f, "知识图谱抽取预算穿透验证正文。".repeat(10)).unwrap();
        f
    }

    // ── 图谱抽取修复：首发关思考 + 抢救带思考放宽上限（kg_chat_extract 注入版）──

    /// 首发返回合法 JSON 对象 → 直接采用，抢救不触发（上限 = KG_EXTRACT_MAX_TOKENS）。
    #[test]
    fn kg_first_call_valid_object_skips_rescue() {
        let rescued = std::cell::Cell::new(0);
        let out = kg_chat_extract_with("正文",
            |_: &str, _: &str, cap: i64| {
                assert_eq!(cap, KG_EXTRACT_MAX_TOKENS);
                Ok(r#"{"entities":[{"name":"书童","type":"CONCEPT"}],"relations":[]}"#.into())
            },
            |_: &str, _: &str, _: i64| { rescued.set(rescued.get() + 1); None })
            .unwrap();
        assert_eq!(out["entities"][0]["name"], "书童");
        assert_eq!(rescued.get(), 0, "首发合法不得再打抢救调用");
    }

    /// 首发有响应但整串不是 JSON / 是数组（非对象）→ 抢救调用兜底，上限放宽到
    /// KG_RESCUE_MAX_TOKENS；两轮都不行 → Null（调用方按该段未命中计，与旧行为一致）。
    #[test]
    fn kg_rescue_used_only_when_first_call_unparseable() {
        // 抢救路径写 info 日志：夹具钉临时 ST_HOME + 日志 override（防落生产日志）
        let (_g, home) = fix7_fixture("kgrescue", r#"{"route_mode":"cloud"}"#);
        for bad in ["抱歉，我无法处理。", "[{\"name\":\"内层数组\"}]"] {
            let out = kg_chat_extract_with("正文",
                |_: &str, _: &str, _: i64| Ok(bad.to_string()),
                |_: &str, _: &str, cap: i64| {
                    assert_eq!(cap, KG_RESCUE_MAX_TOKENS);
                    Some(serde_json::json!({"entities":[{"name":"抢救"}],"relations":[]}))
                })
                .unwrap();
            assert_eq!(out["entities"][0]["name"], "抢救", "首发形态: {bad}");
        }
        let out = kg_chat_extract_with("正文", |_: &str, _: &str, _: i64| Ok("不是 JSON".into()), |_: &str, _: &str, _: i64| None).unwrap();
        assert!(out.is_null());
        // 三次抢救各留痕一行（抢救最贵约 1.2 万 tokens，须可对账）；日志异步入盘，先等落盘
        crate::log::log_flush_wait(2000);
        let log = std::fs::read_to_string(home.join("logs/kernel.log")).unwrap_or_default();
        assert_eq!(log.matches("转抢救调用").count(), 3, "抢救日志行数: {log}");
    }

    /// 首发未出网即被拒（NotSent）/ 已出网失败 → 直接短路透传，不进抢救（ 口径不变）。
    #[test]
    fn kg_first_call_send_error_short_circuits() {
        let rescued = std::cell::Cell::new(0);
        let never = |_: &str, _: &str, _: i64| { rescued.set(rescued.get() + 1); None };
        let r = kg_chat_extract_with("正文", |_: &str, _: &str, _: i64| Err(LlmSendError::NotSent("预算触顶".into())), never);
        assert!(matches!(r, Err(LlmSendError::NotSent(_))), "首次 NotSent 短路: {r:?}");
        let r = kg_chat_extract_with("正文", |_: &str, _: &str, _: i64| Err(LlmSendError::AttemptFailedWhy("timeout")), never);
        assert!(matches!(r, Err(LlmSendError::AttemptFailedWhy("timeout"))), "{r:?}");
        assert_eq!(rescued.get(), 0, "发送失败不得进抢救");
    }

    /// 上限锚：首发 3000；抢救 12000，
    /// 且不超模型目录 glm-5.3 的 max_output。
    #[test]
    fn kg_caps_anchor_first_and_rescue() {
        assert_eq!(KG_EXTRACT_MAX_TOKENS, 3000);
        assert_eq!(KG_RESCUE_MAX_TOKENS, 12000);
        let max_out = crate::model_catalog::catalog_meta("glm-5.3").expect("目录前缀命中").max_output as i64;
        assert!(KG_RESCUE_MAX_TOKENS <= max_out, "抢救上限 {KG_RESCUE_MAX_TOKENS} 须在模型 max_output {max_out} 内");
    }

    /// 红测 1：预算 cap 极小（ST_LLM_DAILY_BUDGET=0）下，80+ 字文件的
    /// kg_extract_segments 死因必须点名「预算」并带次数——现状是「全段无响应」（红）。
    #[test]
    fn budget_cap_dead_letter_names_budget_with_counts() {
        let (_g, home) = fix7_fixture("cap", r#"{"route_mode":"cloud"}"#);
        std::env::set_var("ST_LLM_DAILY_BUDGET", "0"); // cap=0：0/0 即触顶
        let f = fix7_doc(&home);
        let err = match kg_extract_segments(&f) { Err(e) => e, Ok(_) => panic!("预算触顶须 Err 入死信") };
        std::env::remove_var("ST_LLM_DAILY_BUDGET");
        assert!(err.contains("预算"), "预算触顶死因须点名预算（现状文案: {err}）");
        assert!(err.contains("0/0"), "死因须带「今日 x/y 次」次数数字: {err}");
        assert!(!err.contains("全段无响应"), "预算触顶不得再吞成「全段无响应」: {err}");
    }

    /// 锚（ 另一半契约；T3 口径更新）：供应商指向本机必拒端口
    /// （请求已发起但网络不可达）属**供应商级失败**——死因为带前缀的「模型服务不可达」，
    /// 调用方整轮中止不落死信。 的本质契约不变：「发出但失败」不得被误归预算类。
    /// T3 前此形态按 send 短码「该段未命中继续」，文案「全段无响应」且照样计 n_retries——
    /// 但网络不可达对每个文件都一样，三轮后队首文件全成死信，故重新归类。
    #[test]
    fn attempted_send_failure_is_provider_level_not_budget() {
        // 独占 provider id：冷却表按 id 进程级共享，沿用 p1 会被别的测试的连败拖进冷却
        //（实得「全部冷却中」而非「网络不可达」，断言漂移）
        let (_g, home) = fix7_fixture("dead", r#"{"route_mode":"cloud","failover_enabled":true,
            "cloud_order":["fix7send"],
            "providers":{"fix7send":{"enabled":true,"base_url":"http://127.0.0.1:1","api_key":"k","model":"m"}}}"#);
        let f = fix7_doc(&home);
        let err = match kg_extract_segments(&f) { Err(e) => e, Ok(_) => panic!("全供应商不可达须 Err 入死信") };
        assert!(err.starts_with(KG_LLM_UNAVAILABLE_PREFIX), "网络不可达属供应商级，须带前缀整轮中止: {err}");
        assert!(err.contains("不可达"), "须点名网络不可达: {err}");
        assert!(!err.contains("预算"), "连接拒绝与预算无关，不得点名预算: {err}");
    }

    /// 锚（ 另一半契约，「全段无响应」原文案的承载用例）：供应商可达但回 HTTP 5xx
    /// （发出但该次失败，非供应商级）——kg_extract_segments 死因保留「全段无响应」原文案，
    /// 且不得误归预算类。T3 把 send/auth 归为供应商级后，「全段无响应」由本形态承载。
    #[test]
    fn attempted_http_failure_keeps_no_response_message() {
        // 本机假供应商：固定回 500（只收不记，请求体读净再应答，防客户端误判连接中断）
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while std::time::Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).ok();
                        let mut raw = Vec::new();
                        let mut buf = [0u8; 16384];
                        let need = loop {  // 读到请求头结束并按 content-length 读净请求体
                            match std::io::Read::read(&mut stream, &mut buf) {
                                Ok(0) | Err(_) => break None,
                                Ok(n) => {
                                    raw.extend_from_slice(&buf[..n]);
                                    if let Some(p) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                                        let head = String::from_utf8_lossy(&raw[..p]).to_lowercase();
                                        let len: usize = head.lines().find_map(|l| {
                                            l.strip_prefix("content-length:").map(|v| v.trim().parse().unwrap_or(0))
                                        }).unwrap_or(0);
                                        if raw.len() >= p + 4 + len { break Some(()); }
                                    }
                                    if raw.len() > 4 * 1024 * 1024 { break None; }
                                }
                            }
                        };
                        if need.is_none() && raw.is_empty() { continue; }
                        let body = r#"{"error":{"message":"internal boom"}}"#;
                        let resp = format!("HTTP/1.1 500 Internal Server Error\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}", body.len(), body);
                        let _ = std::io::Write::write_all(&mut stream, resp.as_bytes());
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        let (_g, home) = fix7_fixture("http", &format!(r#"{{"route_mode":"cloud","failover_enabled":true,
            "cloud_order":["fix7http"],
            "providers":{{"fix7http":{{"enabled":true,"base_url":"http://127.0.0.1:{port}","api_key":"k","model":"m"}}}}}}"#));
        let f = fix7_doc(&home);
        let err = match kg_extract_segments(&f) { Err(e) => e, Ok(_) => panic!("供应商 5xx 须 Err 入死信") };
        assert!(err.contains("全段无响应"), "发出但失败须保留原死信文案: {err}");
        assert!(!err.contains("预算"), "HTTP 失败与预算无关，不得点名预算: {err}");
        assert!(!err.starts_with(KG_LLM_UNAVAILABLE_PREFIX), "HTTP 5xx 非供应商级，不得整轮中止: {err}");
    }

    #[test]
    fn t51_kg_prepare_extract_segments_offloads_bulky_tool_logs() {
        let mut lines = vec!["Compiling shutong-kernel v0.6.238".to_string()];
        for i in 1..=130 {
            if i == 55 {
                lines.push("error[E0308]: mismatched types in memhealth.rs".to_string());
            } else {
                lines.push(format!("   info line {i}: verbose build output padding to exceed 10000 characters easily"));
            }
        }
        lines.push("exit code: 101".to_string());
        let raw = format!("---\ntype: session\n---\n\n## 🤖 Assistant\n{}\n", lines.join("\n"));
        assert!(raw.chars().count() > 8000);
        let segs = kg_prepare_extract_segments(&raw);
        assert_eq!(segs.len(), 1, "compacted log should fit in a single segment: {}", segs.len());
        assert!(segs[0].contains("[Tool output offloaded:"));
        assert!(segs[0].contains("error[E0308]"));
        assert!(segs[0].chars().count() < 1500);

        let prose = "---\ntype: doc\n---\n\n".to_string() + &"This is normal architectural prose describing the memory kernel. ".repeat(3);
        let prose_segs = kg_prepare_extract_segments(&prose);
        assert_eq!(prose_segs.len(), 1);
        assert!(!prose_segs[0].contains("[Tool output offloaded:"));
    }
}

// ═══ ：图谱抽取恢复——有界轮/高价值优先/供应商级中止 ═══
// 病灶（事实底座 /）：graph_index 只在 ingest/import_inbox 完成后被联动入队，
// 起事件不再发生即永久停摆；任务体调 kg_extract_pending(None,…) 无上限，积压越大越容易撞
// 3600s 硬超时、超时后永不重试；供应商级失败（NotSent/auth/send）照样 n_retries+1 入死信，
// 三轮后队首文件全成死信。
// 手法同 t_fix7：ST_HOME_TEST_LOCK 整测持锁钉临时目录 + 日志 override 防落生产；
// corpus/inbox 用测试独占 uuid 根（共享 temp 根下的 stray md 文件会污染 done 计数——
// t13_dlx 同款理由）。夹具文件均为短正文（<80 字门槛，kg_extract_segments 直接空结果
// 不碰 LLM），确定性免网络；供应商级中止用例才走云路由（llm.json 无启用供应商=NotSent）。
#[cfg(test)]
mod t3_kg_recover_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// ST_HOME=<root>/data，corpus/inbox=<root>/corpus/inbox（测试独占，抽取文件集确定）。
    /// llm_json 为 Some 时写入 data 根（云路由夹具）。返回 (锁 guard, inbox 目录)。
    fn t3_fixture(tag: &str, llm_json: Option<&str>)
        -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("st_t3kg_{tag}_{}", &uuid_v4()[..8]));
        let home = root.join("data");
        let inbox = root.join("corpus/inbox");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&inbox).unwrap();
        std::env::set_var("ST_HOME", home.to_str().unwrap());
        if let Some(j) = llm_json { std::fs::write(home.join("llm.json"), j).unwrap(); }
        // kernel.db：空 llm_usage 表（fix7 同款——预算闸日次查询零行，不触预算拒绝）
        let k = Connection::open(home.join("kernel.db")).unwrap();
        k.execute_batch(
            "CREATE TABLE llm_usage(ts TEXT, tokens_in INTEGER, tokens_out INTEGER,
             source TEXT, purpose TEXT, run_id TEXT DEFAULT '', channel TEXT DEFAULT 'interactive');").unwrap();
        crate::log::log_path_override_set(
            Some(home.join("logs/kernel.log").to_str().unwrap().to_string()));
        (lock, inbox)
    }

    /// 短正文（<80 字）：kg_extract_segments 直接返回空结果（不碰 LLM），走 done 落账
    fn t3_small_doc(inbox: &std::path::Path, name: &str) {
        std::fs::write(inbox.join(name), "短正文低于抽取门槛。").unwrap();
    }

    fn t3_ledger_files() -> Vec<String> {
        let c = kg_conn().unwrap();
        c.prepare("SELECT file FROM kg_ledger ORDER BY file").ok()
            .and_then(|mut st| st.query_map([], |r| r.get::<_, String>(0))
                .map(|it| it.filter_map(row_ok).collect()).ok())
            .unwrap_or_default()
    }

    fn t3_failed_count() -> i64 {
        let c = kg_conn().unwrap();
        c.query_row("SELECT COUNT(*) FROM kg_failed", [], |r| r.get(0)).unwrap_or(-1)
    }

    /// 验收①上限：3 个待抽文件、limit=2 → 本轮处理恰 2 个，第 3 个无 kg_ledger 行；
    /// 再跑一轮处理第 3 个（积压可推进——无界轮撞 3600s 超时后永不重试的根治）。
    /// truncated/limit 为 T3 追加键（只增不改），正常收满不截断时不带 truncated。
    #[test]
    fn t3_limit_caps_round_and_next_round_finishes_rest() {
        let (_g, inbox) = t3_fixture("cap", None);
        t3_small_doc(&inbox, "a.md");
        t3_small_doc(&inbox, "b.md");
        t3_small_doc(&inbox, "c.md");
        let out = kg_extract_pending(Some(2), false);
        assert_eq!(out["done"], serde_json::json!(2), "本轮恰处理 2 个: {out}");
        assert_eq!(out["failed"], serde_json::json!(0), "{out}");
        assert_eq!(out["truncated"], serde_json::json!(true), "因上限提前收尾须置 truncated: {out}");
        assert_eq!(out["limit"], serde_json::json!(2), "有界轮回显 limit: {out}");
        assert!(out.get("aborted").is_none(), "正常收尾不带 aborted: {out}");
        let files = t3_ledger_files();
        assert_eq!(files, vec!["a.md".to_string(), "b.md".to_string()],
            "第 3 个文件无 ledger 行（留给下轮）: {files:?}");
        let out2 = kg_extract_pending(Some(2), false);
        assert_eq!(out2["done"], serde_json::json!(1), "再跑一轮处理第 3 个: {out2}");
        assert!(out2.get("truncated").is_none(), "未触上限不提前收尾: {out2}");
        assert_eq!(t3_ledger_files().len(), 3, "三文件全部落账");
    }

    /// 验证非会话文件优先。
    #[test]
    fn t3_order_prefers_non_session_files() {
        let (_g, inbox) = t3_fixture("order", None);
        t3_small_doc(&inbox, "2026-01-01-session-x.md");
        t3_small_doc(&inbox, "zz-lib.md");
        let out = kg_extract_pending(Some(1), false);
        assert_eq!(out["done"], serde_json::json!(1), "{out}");
        let files = t3_ledger_files();
        assert_eq!(files, vec!["zz-lib.md".to_string()],
            "非会话文件须先处理（旧字母序 2026-… 在前）: {files:?}");
    }

    /// 验收③供应商级中止：无可用供应商（NotSent）→ 结果带 aborted（前缀穿透原因）、
    /// 队首文件无 kg_failed 行、无 kg_ledger 行、failed 不自增（旧实现写 1 行 n_retries=1，
    /// 三轮后死信）；中止时跳过 canon 尾步（增量归一同用 LLM），置 skipped=llm_unavailable。
    #[test]
    fn t3_provider_unavailable_aborts_without_dead_letter() {
        let (_g, inbox) = t3_fixture("abort", Some(r#"{"route_mode":"cloud"}"#));
        // ≥80 字正文：过抽取门槛触发 LLM 调用 → 无供应商 NotSent
        std::fs::write(inbox.join("aaa-first.md"),
            "供应商级中止验证正文内容。".repeat(10)).unwrap();
        let out = kg_extract_pending(Some(5), false);
        let aborted = out["aborted"].as_str().unwrap_or("");
        assert!(aborted.starts_with("LLM 不可用："), "aborted 须带供应商级前缀穿透: {out}");
        assert!(aborted.contains("无可用云 LLM 供应商"), "NotSent 原因须透传: {aborted}");
        assert_eq!(out["done"], serde_json::json!(0), "{out}");
        assert_eq!(out["failed"], serde_json::json!(0), "供应商级失败不计文件失败: {out}");
        assert_eq!(out["canon"], serde_json::json!({"skipped": "llm_unavailable"}),
            "中止须跳过 canon 尾步: {out}");
        assert_eq!(t3_failed_count(), 0, "不得写 kg_failed 死信（766 条死信病灶）");
        assert_eq!(t3_ledger_files().len(), 0, "不得写 kg_ledger（文件状态不变，下轮照常重试）");
    }

    /// 验收①'任务体有界：kg_index_native 默认 per_round=20（无 ST_KG_PER_ROUND env、
    /// 无 config.json 时三层配置回落默认），返回 JSON 带 limit/truncated 键。
    #[test]
    fn t3_kg_index_native_returns_bounded_result_with_limit_keys() {
        let (_g, _inbox) = t3_fixture("native", None);
        let out = kg_index_native().expect("空 inbox 亦须 Ok");
        assert_eq!(out["limit"], serde_json::json!(20), "默认 per_round=20（env/config 未配）: {out}");
        assert_eq!(out["truncated"], serde_json::json!(false), "无文件不截断: {out}");
        assert_eq!(out["done"], serde_json::json!(0), "{out}");
    }

    /// 静态检查：kg_index_native 须经 per_round_config 三层配置（ST_KG_PER_ROUND >
    /// config kg_per_round > 默认 20）且有界调用 kg_extract_pending——防回退无界轮
    /// （积压越大越容易撞 3600s 硬超时、超时后永不重试的根本原因，）。
    #[test]
    fn t3_kg_index_native_bounded_wiring_anchor() {
        let src = include_str!("memhealth.rs");
        let seg = src.split("pub(crate) fn kg_index_native").nth(1)
            .expect("kg_index_native 定义可定位");
        let body = &seg[..seg.find("\n}").expect("kg_index_native 函数体可定位")];
        assert!(body.contains("per_round_config(\"ST_KG_PER_ROUND\", \"kg_per_round\", 20)"),
            "kg_index_native 须经三层配置读每轮上限（agent.rs per_round_config 复用，只读不改）");
        assert!(body.contains("kg_extract_pending_with(Some(per_round), false, Some(soft))"),
            "任务体须有界调用抽取（禁止回退无界 None），软时限显式下传");
        assert!(body.contains("kg_soft_deadline_secs(crate::queue::queue_job_timeout_secs(\"graph_index\"))"),
            "软时限须随队列硬超时推导（全局覆盖变小时 2400s 会静默失效）");
    }

    /// 软时限推导纯函数——默认硬超时 3600 → 2400（原定值不变）；全局覆盖变小按 2/3
    /// 收缩；极小值下限 60s（不把有界轮变成零处理）；超大硬超时不放宽上限。
    #[test]
    fn t3_soft_deadline_derives_from_queue_hard_timeout() {
        assert_eq!(kg_soft_deadline_secs(3600), 2400, "默认硬超时下与原定值一致");
        assert_eq!(kg_soft_deadline_secs(600), 400, "覆盖 600s → 2/3");
        assert_eq!(kg_soft_deadline_secs(1), 60, "极小值下限 60s");
        assert_eq!(kg_soft_deadline_secs(0), 60, "0 亦不产生零时长");
        assert_eq!(kg_soft_deadline_secs(86_400), 2400, "超大硬超时不放宽上限");
    }

    /// 段间软时限——到点后不再开下一段，返回带标记的 Err；整轮处置分类为
    /// 「提前收尾、不落账」（不计失败、不是供应商级中止、普通失败仍入死信）。
    #[test]
    fn t3_soft_deadline_between_segments_aborts_file_without_ledger() {
        let (_g, inbox) = t3_fixture("segdl", None);
        let long: String = "书童是一个个人知识管理系统。".repeat(12);   // 正文远超 80 字符门槛
        std::fs::write(inbox.join("long.md"), format!("# 标题\n\n{long}")).unwrap();
        // deadline 已过 → 首段开跑前即返回带标记的 Err（零模型调用）
        let err = kg_extract_segments_until(&inbox.join("long.md"), Some(std::time::Instant::now() - std::time::Duration::from_secs(1)))
            .expect_err("到点须 Err");
        assert!(err.starts_with(KG_SOFT_DEADLINE_MARK), "Err 须带软时限标记: {err}");
        assert_eq!(kg_file_err_action(&err), KgFileErrAction::SoftDeadline, "整轮处置=提前收尾");
        // 分类互斥：供应商级前缀仍归中止；普通失败仍入死信
        assert_eq!(kg_file_err_action(&format!("{KG_LLM_UNAVAILABLE_PREFIX}模型鉴权失败")),
            KgFileErrAction::Provider(format!("{KG_LLM_UNAVAILABLE_PREFIX}模型鉴权失败")));
        assert_eq!(kg_file_err_action("LLM 抽取不可用（全段无响应）"), KgFileErrAction::Continue);
        assert_eq!(kg_file_err_action("读取失败: 权限不足"), KgFileErrAction::Continue);
        // deadline 在未来 → 不到点标记（走正常抽取：无供应商配置 → NotSent → 供应商级中止）
        let later = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let r = kg_extract_segments_until(&inbox.join("long.md"), Some(later));
        assert_ne!(r.as_ref().err().map(|e| kg_file_err_action(e)), Some(KgFileErrAction::SoftDeadline),
            "未到点不得返回软时限标记: {r:?}");
        // 无 deadline（CLI 手动路径）行为不变
        let r2 = kg_extract_segments_until(&inbox.join("long.md"), None);
        assert_ne!(r2.as_ref().err().map(|e| kg_file_err_action(e)), Some(KgFileErrAction::SoftDeadline), "{r2:?}");
    }

    /// 验收④软时限：soft_secs=Some(0)、2 个待抽文件 → 处理 0 个、truncated=true
    /// （软时限在循环顶部判断；生产值 KG_SOFT_DEADLINE_SECS=2400 < 队列 3600s 硬超时，
    /// 到点提前收尾而非撞硬超时被标 failed 永不重试）。
    #[test]
    fn t3_soft_deadline_zero_processes_nothing() {
        let (_g, inbox) = t3_fixture("soft", None);
        t3_small_doc(&inbox, "a.md");
        t3_small_doc(&inbox, "b.md");
        let out = kg_extract_pending_with(Some(10), false, Some(0));
        assert_eq!(out["done"], serde_json::json!(0), "零时长软时限不得处理任何文件: {out}");
        assert_eq!(out["failed"], serde_json::json!(0), "{out}");
        assert_eq!(out["truncated"], serde_json::json!(true), "软时限截断须置 truncated: {out}");
        assert_eq!(t3_ledger_files().len(), 0, "无文件落账: {:?}", t3_ledger_files());
        // 包装层接线：有界轮自动启用软时限（生产口径），无界轮（CLI 手动路径）不启用
        assert_eq!(KG_SOFT_DEADLINE_SECS, 2400, "软时限生产值钉 2400s（< 队列 3600s 硬超时）");
    }

    /// T3 纯函数映射（免环境单测，直接构造 LlmSendError 各变体）：NotSent/auth/send 为
    /// 供应商级（Some，前缀穿透→整轮中止不落死信）；其余「发出但失败」短码与
    /// AttemptFailed 保持 None（该段未命中继续，保底文案仍「全段无响应」）。
    #[test]
    fn t3_kg_llm_unavailable_maps_provider_level_reasons() {
        let r = kg_llm_unavailable(LlmSendError::NotSent("无可用云 LLM 供应商（llm.json 未配置或未启用）".into()))
            .expect("NotSent 须供应商级");
        assert_eq!(r, format!("{KG_LLM_UNAVAILABLE_PREFIX}无可用云 LLM 供应商（llm.json 未配置或未启用）"),
            "NotSent 原因原样前缀穿透");
        let auth = kg_llm_unavailable(LlmSendError::AttemptFailedWhy("auth")).expect("auth 须供应商级");
        assert!(auth.starts_with(KG_LLM_UNAVAILABLE_PREFIX) && auth.contains("模型鉴权失败")
            && auth.contains("API Key"), "{auth}");
        let send = kg_llm_unavailable(LlmSendError::AttemptFailedWhy("send")).expect("send 须供应商级");
        assert!(send.starts_with(KG_LLM_UNAVAILABLE_PREFIX) && send.contains("模型服务不可达"), "{send}");
        // 其余短码（发出但该次未成）与 AttemptFailed：不计供应商级，保持段未命中继续
        assert!(kg_llm_unavailable(LlmSendError::AttemptFailedWhy("http_status")).is_none());
        assert!(kg_llm_unavailable(LlmSendError::AttemptFailedWhy("timeout")).is_none());
        assert!(kg_llm_unavailable(LlmSendError::AttemptFailedWhy("parse")).is_none());
        assert!(kg_llm_unavailable(LlmSendError::AttemptFailedWhy("empty_content")).is_none());
        assert!(kg_llm_unavailable(LlmSendError::AttemptFailed).is_none());
    }
}

/// ═══ 队列 ingest 换血 DELETE 补 space 谓词 ═══
/// 静态检查（Embedder:load 硬依赖不可注入，W3 先例手法；行为级红绿在 ingest.rs
/// fix9_space_scoped_swap_tests 同型 reprocess 接缝）：ingest_inbox_native_jid 换血
/// DELETE 须带 `space_id='default'` 谓词——本通道 INSERT 不带 space_id 列恒落列缺省
/// default，各删各的（ G-15 会话路径同款）：身份上传的同名会话/文档块
///（space_id=alpha/beta）不得被周期性全量重扫连坐清空拖回 default。
#[cfg(test)]
mod fix9_queue_ingest_space_predicate_tests {
    /// concat! 分段拼接防锚自匹配（include_str! 含本测试源码，整串字面量会自计数）。
    #[test]
    fn fix9_queue_ingest_swap_delete_carries_space_predicate() {
        let src = include_str!("memhealth.rs");
        let pat = concat!("DELETE FROM chunks WHERE file=?", " AND space_id=?");
        let n = src.matches(pat).count();
        assert_eq!(n, 1, "队列 ingest 换血 DELETE 须带 space_id=? 谓词（恰一处），实见 {n}");
    }
}

/// 合成标题覆盖日期、前缀、编号，以及应继续接受重复检测的反例。
#[cfg(test)]
pub(crate) mod t14_series_guard_tests {
    use super::*;

// ── (a) 周期性合集：合成标题 → 命中 ──
    #[test]
    fn anchor_periodic_pairs_hit() {
        // 双方日期开头、日期值不同
        assert_eq!(health_series_guard("2026-07绘图笔记", "2026-01绘图笔记"), Some("周期性合集"));
    // 非双方日期开头，去日期后一方包含另一方（「配色指南」⊂「图形绘制与配色指南」）
        assert_eq!(health_series_guard("2026-05配色指南", "图形绘制与配色指南2026-02"), Some("周期性合集"));
    }

    // ── (b) 同前缀系列 → 命中 ──
    #[test]
    fn anchor_prefix_pairs_hit() {
        assert_eq!(health_series_guard("demo-app 绘图教程：索引构建异常自动降级",
            "demo-app 绘图教程：索引管线3.0与并发控制"), Some("同前缀系列"));
        assert_eq!(health_series_guard("demo-app 绘图教程：队列状态查询与超时统计修复",
            "demo-app 绘图教程：画笔宽度与颜色"), Some("同前缀系列"));
    }

    // ── (c) 同编号体系 → 命中 ──
    #[test]
    fn anchor_numbered_pairs_hit() {
        assert_eq!(health_series_guard("示例教程阶段1和阶段2", "示例教程阶段3补充"), Some("同编号体系"));
        assert_eq!(health_series_guard("示例教程阶段1和阶段2", "阶段3草图与阶段4修改"),
            Some("同编号体系"));
    }

    // ── 对照：真重复 / 非系列行 → 守卫不得命中（不误杀）──
    #[test]
    fn real_dup_controls_stand_through() {
        // 无日期 token、无公共分隔符、实体词不共享
        assert_eq!(health_series_guard("示例文档草稿已保存版本甲",
            "示例文档草稿保存版本乙"), None);
    // 双方含日期但词面重合低且无包含关系
        assert_eq!(health_series_guard("2026-05配色指南", "模块A与节点B条目2026-03"), None);
        // 阶段对但右侧无「阶段N」编号
        assert_eq!(health_series_guard("示例教程阶段1和阶段2",
            "教程2024-12：绘图阶段"), None);
        // 同日期=同期不跳（系列守卫只管「不同期」）
        assert_eq!(health_series_guard("2026-07绘图笔记", "2026-07绘图笔记修订"), None);
        // 标题（规范化后）全等 → 让路阀
        assert_eq!(health_series_guard("demo-app 绘图教程：同一标题重复保存",
            "demo-app 绘图教程：同一标题重复保存"), None);
    }

    // ── 集成：守卫在 memory_health_on ④段入旗前生效——命中跳过留痕、真重复照常入旗 ──
    fn gconn() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT DEFAULT '', content TEXT DEFAULT '',
               type TEXT DEFAULT '', importance REAL DEFAULT 0.5, labels TEXT DEFAULT '',
               source_ref TEXT DEFAULT '', created_at TEXT, status TEXT DEFAULT 'active',
               claim_status TEXT DEFAULT 'unverified', space_id TEXT DEFAULT 'default');
             CREATE TABLE flags(id TEXT PRIMARY KEY, kind TEXT, mem_ids TEXT, reason TEXT,
               status TEXT DEFAULT 'open', created_at TEXT, expires_at TEXT);
             CREATE TABLE audit_log(id INTEGER PRIMARY KEY AUTOINCREMENT, ts TEXT, user TEXT,
               action TEXT, target_id TEXT, details TEXT);").unwrap();
        c
    }
    fn gmem(c: &Connection, id: &str, title: &str, content: &str) {
        let created = (chrono::Utc::now() - chrono::Duration::days(5)).to_rfc3339();
        c.execute("INSERT INTO memories(id,title,content,importance,created_at) VALUES(?,?,?,0.5,?)",
            rusqlite::params![id, title, content, created]).unwrap();
    }
    fn same_vecs(ids: &[&str]) -> std::collections::HashMap<String, Vec<f32>> {
        ids.iter().map(|i| (i.to_string(), vec![1.0f32, 0.0])).collect()
    }
    /// 每族一个正交向量：仅族内对 cosine=1.0 成候选（跨族 0.0 不成对，隔离守卫判定面）。
    fn family_vecs(families: &[&[&str]]) -> std::collections::HashMap<String, Vec<f32>> {
        let mut m = std::collections::HashMap::new();
        for (k, fam) in families.iter().enumerate() {
            let mut v = vec![0.0f32; families.len()];
            v[k] = 1.0;
            for id in *fam { m.insert(id.to_string(), v.clone()); }
        }
        m
    }

    /// 三类系列对全部不入旗 + audit 留痕 + dup_series_skipped 计数；既有 open 旗不受影响。
    #[test]
    fn health_skips_series_pairs_with_audit_trail() {
        let mut c = gconn();
        gmem(&c, "m_a", "2026-07绘图笔记", "画一个圆");
        gmem(&c, "m_b", "2026-01绘图笔记", "画一个方块");
        gmem(&c, "m_c", "demo-app 绘图教程：索引构建异常自动降级", "索引队列链路任何构建失败出口自动触发降级");
        gmem(&c, "m_d", "demo-app 绘图教程：索引管线3.0与并发控制", "索引管线3.0并发调度与超时上限规则");
        gmem(&c, "m_e", "示例教程阶段1和阶段2", "阶段1画圆，阶段2画线");
        gmem(&c, "m_f", "示例教程阶段3补充", "阶段3增加填色步骤");
        let vs = family_vecs(&[&["m_a", "m_b"], &["m_c", "m_d"], &["m_e", "m_f"]]);
        let r = memory_health_on(&mut c, &vs).unwrap();
        assert_eq!(r["dup_candidates"], 0, "三对系列全被守卫拦下，不入旗");
        assert_eq!(r["dup_series_skipped"], 3, "守卫计数=3 对");
        let flagged: i64 = c.query_row("SELECT COUNT(*) FROM flags WHERE kind='duplicate'",
            [], |r| r.get(0)).unwrap();
        assert_eq!(flagged, 0, "零入旗");
        let (n, hits): (i64, String) = c.query_row(
            "SELECT COUNT(*), COALESCE(GROUP_CONCAT(details),'') FROM audit_log WHERE action='health.series_guard'",
            [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(n, 3, "每跳过一对 audit 留痕一条");
        for rule in ["周期性合集", "同前缀系列", "同编号体系"] {
            assert!(hits.contains(rule), "留痕须含规则名 {rule}: {hits}");
        }
        // 每日链去重校验：同库二次运行——首跳已留痕的对不再重记，计数归零
        let r2 = memory_health_on(&mut c, &vs).unwrap();
        assert_eq!(r2["dup_series_skipped"], 0, "二次运行只计新跳过（seen 去重）");
        let n2: i64 = c.query_row("SELECT COUNT(*) FROM audit_log WHERE action='health.series_guard'",
            [], |r| r.get(0)).unwrap();
        assert_eq!(n2, 3, "audit 每对恰一条，不随每日链无界增长");
    }

    /// 对照：无系列结构的内容近同对仍入旗（守卫不改变历史行为）。
    #[test]
    fn health_still_flags_true_dup_without_series_shape() {
        let mut c = gconn();
        gmem(&c, "m_t", "示例文档草稿已保存版本甲", "示例编辑器保存草稿版本甲");
        gmem(&c, "m_u", "示例文档草稿保存版本乙", "示例编辑器保存草稿版本乙");
        let vs = same_vecs(&["m_t", "m_u"]);
        let r = memory_health_on(&mut c, &vs).unwrap();
        assert_eq!(r["dup_candidates"], 1, "真重复照常入旗");
        assert_eq!(r["dup_series_skipped"], 0);
        let n: i64 = c.query_row("SELECT COUNT(*) FROM audit_log WHERE action='health.series_guard'",
            [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "无守卫留痕");
    }

    /// 边界（取舍落点）：一期之差但内容真重复——title 守卫单独成立即跳过，
    /// 漏抓风险以 audit 留痕兜底可回捞。本测试把该取舍固化为可观测行为。
    #[test]
    fn boundary_one_issue_apart_real_dup_is_skipped_documented() {
        // 取舍：词面/嵌入对「系列 vs 真重复」无判别力，
        // 内容复核无增量——title 命中即跳过；代价=同栏目同期转载型真重复漏抓。
        let mut c = gconn();
        gmem(&c, "m_x", "2026-07绘图笔记", "示例画布设置为白色背景，并用蓝色画笔绘图");
        gmem(&c, "m_y", "2026-08绘图笔记", "示例画布设置为白色背景，并用蓝色画笔绘图");
        let vs = same_vecs(&["m_x", "m_y"]);
        let r = memory_health_on(&mut c, &vs).unwrap();
        assert_eq!(r["dup_candidates"], 0, "一期之差 title 命中即跳过（口径：守卫单独成立即可）");
        assert_eq!(r["dup_series_skipped"], 1);
        let details: String = c.query_row(
            "SELECT details FROM audit_log WHERE action='health.series_guard' LIMIT 1",
            [], |r| r.get(0)).unwrap();
        assert!(details.contains("周期性合集") && details.contains("不入旗"), "漏抓可经留痕回捞: {details}");
    }

    /// 空标题（历史行为回归）：alias.rs r13_12 基线对（title 缺省 ''）不受守卫影响，照常入旗。
    #[test]
    fn empty_titles_fall_through_like_before() {
        assert_eq!(health_series_guard("", ""), None, "空标题让路（维持历史入旗行为）");
        assert_eq!(health_series_guard("", "2026-07绘图笔记"), None);
    }
}

// ═══ （多源印证 corroborated）：≥2 独立来源免除 14 天自动降权，asserted 仍只属人 ═══
#[cfg(test)]
mod corroborated_tests {
    use super::*;

    fn cconn() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE memories(
               id TEXT PRIMARY KEY, title TEXT DEFAULT '', content TEXT DEFAULT '',
               type TEXT DEFAULT 'fact', importance REAL DEFAULT 0.5, labels TEXT DEFAULT '',
               source_ref TEXT DEFAULT '', created_at TEXT, status TEXT DEFAULT 'active',
               claim_status TEXT DEFAULT 'unverified', source_grounding TEXT DEFAULT '',
               space_id TEXT DEFAULT 'default');
             CREATE TABLE links(src TEXT, dst TEXT, relation TEXT, status TEXT DEFAULT 'active');
             CREATE TABLE flags(id TEXT PRIMARY KEY, kind TEXT, mem_ids TEXT, reason TEXT,
               status TEXT DEFAULT 'open', created_at TEXT, expires_at TEXT, deferred_until TEXT DEFAULT '');
             CREATE TABLE audit_log(ts TEXT, user TEXT, action TEXT, target_id TEXT, details TEXT);",
        )
        .unwrap();
        c
    }

    fn seed_mem(
        c: &Connection,
        id: &str,
        title: &str,
        claim: &str,
        src: &str,
        space: &str,
        age_days: i64,
    ) {
        let created = (chrono::Utc::now() - chrono::Duration::days(age_days)).to_rfc3339();
        c.execute(
            "INSERT INTO memories(id,title,content,importance,source_ref,created_at,claim_status,space_id) \
             VALUES(?,?,?,0.5,?,?,?,?)",
            rusqlite::params![id, title, title, src, created, claim, space],
        )
        .unwrap();
    }

    #[test]
    fn source_independence_key_normalizes_pipeline_prefixes() {
        assert_eq!(
            source_independence_key("lib-distill:docA.md"),
            Some("docA.md".into())
        );
        assert_eq!(
            source_independence_key("corpus:docA.md"),
            Some("docA.md".into())
        );
        assert_eq!(
            source_independence_key("DOC: docA.md "),
            Some("docA.md".into())
        );
        assert_eq!(source_independence_key("git:"), None);
        assert_eq!(source_independence_key("   "), None);
    }

    #[test]
    fn corroborate_via_support_link_exempts_from_14d_aging() {
        let _lock = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut c = cconn();
        seed_mem(&c, "u1", "多源事实", "unverified", "lib-distill:docA.md", "default", 30);
        seed_mem(&c, "u2", "印证事实", "unverified", "lib-distill:docB.md", "default", 5);
        seed_mem(&c, "u_single", "单源事实", "unverified", "lib-distill:docC.md", "default", 30);
        c.execute("INSERT INTO links VALUES('u2','u1','confirms','active')", [])
            .unwrap();
        let future_exp = (chrono::Utc::now() + chrono::Duration::days(30))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        c.execute(
            "INSERT INTO flags(id,kind,mem_ids,reason,status,created_at,expires_at) \
             VALUES('fu1','unverified','[\"u1\"]','14天未验证','open','2026-11-20T00:00:00Z',?)",
            [&future_exp],
        )
        .unwrap();

        let vecs = std::collections::HashMap::new();
        let res = corroborate_unverified_on(&mut c, &vecs).unwrap();
        // u1 与 u2 互相印证，均来自独立来源 docA vs docB
        assert_eq!(res["corroborated"], serde_json::json!(2), "{res}");
        assert_eq!(res["corroborated_flags_cleared"], serde_json::json!(1));

        let (cs1, sg1): (String, String) = c
            .query_row(
                "SELECT claim_status, source_grounding FROM memories WHERE id='u1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(cs1, "corroborated", "自动晋升永不为 asserted");
        assert!(sg1.contains("多源印证自动晋升") && sg1.contains("docA.md"));
        let fst: String = c
            .query_row("SELECT status FROM flags WHERE id='fu1'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fst, "resolved");

        let aging = memory_aging_on(&mut c).unwrap();
        assert_eq!(aging["aged"], serde_json::json!(1), "仅单源 u_single 应被降权");
        let imp_u1: f64 = c
            .query_row("SELECT importance FROM memories WHERE id='u1'", [], |r| r.get(0))
            .unwrap();
        let imp_single: f64 = c
            .query_row("SELECT importance FROM memories WHERE id='u_single'", [], |r| r.get(0))
            .unwrap();
        assert!((imp_u1 - 0.5).abs() < 1e-9, "corroborated 免除 14 天降权");
        assert!((imp_single - 0.35).abs() < 1e-9, "单源 unverified 仍正常 ×0.7");
    }

    #[test]
    fn corroborate_blocks_same_source_conflict_and_series() {
        let _lock = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut c = cconn();
        // 1) 同源不同管线前缀（cosine=1.0 + supports 边均不得晋升）
        seed_mem(&c, "s1", "事实一", "unverified", "lib-distill:same.md", "sp_same", 20);
        seed_mem(&c, "s2", "事实一重述", "unverified", "corpus:same.md", "sp_same", 20);
        c.execute("INSERT INTO links VALUES('s1','s2','supports','active')", [])
            .unwrap();

        // 2) 存在矛盾/质疑冲突边，即使有独立来源 confirms 也不得晋升
        seed_mem(&c, "c1", "冲突结论", "unverified", "lib-distill:src1.md", "sp_conf", 20);
        seed_mem(&c, "c2", "独立佐证", "asserted", "git:src2", "sp_conf", 20);
        seed_mem(&c, "c3", "反证", "asserted", "git:src3", "sp_conf", 20);
        c.execute("INSERT INTO links VALUES('c2','c1','confirms','active')", [])
            .unwrap();
        c.execute("INSERT INTO links VALUES('c3','c1','challenges','active')", [])
            .unwrap();

        // 3) 周期性系列标题（2026-07绘图笔记 vs 2026-08绘图笔记）高相似度不得误印证
        seed_mem(&c, "p1", "2026-07绘图笔记", "unverified", "lib-distill:w7.md", "sp_series", 20);
        seed_mem(&c, "p2", "2026-08绘图笔记", "asserted", "lib-distill:w8.md", "sp_series", 20);

        // 4) 余弦 0.92 < 0.94 门槛不得向量晋升
        seed_mem(&c, "low1", "主题甲", "unverified", "lib-distill:l1.md", "sp_low", 20);
        seed_mem(&c, "low2", "主题乙", "asserted", "git:l2", "sp_low", 20);

        let mut vecs = std::collections::HashMap::new();
        vecs.insert("s1".into(), vec![1.0, 0.0]);
        vecs.insert("s2".into(), vec![1.0, 0.0]);
        vecs.insert("p1".into(), vec![0.0, 1.0]);
        vecs.insert("p2".into(), vec![0.0, 1.0]);
        vecs.insert("low1".into(), vec![1.0, 0.0]);
        // cos(theta) = 0.92 / sqrt(0.92^2 + 0.39^2) ≈ 0.9207 < 0.94
        vecs.insert("low2".into(), vec![0.92, 0.3919]);

        let res = corroborate_unverified_on(&mut c, &vecs).unwrap();
        assert_eq!(res["corroborated"], serde_json::json!(0), "{res}");
    }

    #[test]
    fn corroborate_via_high_cosine_vector_distinct_sources() {
        let _lock = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut c = cconn();
        seed_mem(&c, "v1", "网关配置双写原则", "unverified", "lib-distill:mod-a.md", "work", 20);
        seed_mem(&c, "v2", "网关配置双写约束", "asserted", "git:commit-99", "work", 10);
        seed_mem(&c, "vx", "跨空间近似", "unverified", "lib-distill:mod-x.md", "other", 20);

        let mut vecs = std::collections::HashMap::new();
        vecs.insert("v1".into(), vec![1.0, 0.0]);
        // cos ≈ 0.96 >= 0.94
        vecs.insert("v2".into(), vec![0.96, 0.28]);
        vecs.insert("vx".into(), vec![1.0, 0.0]);

        let res = corroborate_unverified_on(&mut c, &vecs).unwrap();
        assert_eq!(res["corroborated"], serde_json::json!(1), "仅同空间 v1 获印证: {res}");
        let cs_v1: String = c
            .query_row("SELECT claim_status FROM memories WHERE id='v1'", [], |r| r.get(0))
            .unwrap();
        let cs_vx: String = c
            .query_row("SELECT claim_status FROM memories WHERE id='vx'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cs_v1, "corroborated");
        assert_eq!(cs_vx, "unverified", "跨空间不得印证");
    }

    #[test]
    fn corroborate_respects_per_round_cap() {
        let _lock = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_corr_cap_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        struct Guard {
            dir: std::path::PathBuf,
            st: Option<std::ffi::OsString>,
            home: Option<std::ffi::OsString>,
            cap: Option<std::ffi::OsString>,
        }
        impl Drop for Guard {
            fn drop(&mut self) {
                match &self.st { Some(v) => std::env::set_var("ST_HOME", v), None => std::env::remove_var("ST_HOME") }
                match &self.home { Some(v) => std::env::set_var("HOME", v), None => std::env::remove_var("HOME") }
                match &self.cap { Some(v) => std::env::set_var("ST_AGING_PER_ROUND", v), None => std::env::remove_var("ST_AGING_PER_ROUND") }
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }
        let _g = Guard {
            dir: dir.clone(),
            st: std::env::var_os("ST_HOME"),
            home: std::env::var_os("HOME"),
            cap: std::env::var_os("ST_AGING_PER_ROUND"),
        };
        std::env::set_var("ST_HOME", &dir);
        std::env::set_var("HOME", &dir);
        std::env::set_var("ST_AGING_PER_ROUND", "1");

        let mut c = cconn();
        seed_mem(&c, "k1", "条目1", "unverified", "lib-distill:a1.md", "default", 20);
        seed_mem(&c, "k2", "条目2", "unverified", "lib-distill:a2.md", "default", 20);
        seed_mem(&c, "ka", "印证锚", "asserted", "git:anchor", "default", 10);
        c.execute("INSERT INTO links VALUES('ka','k1','confirms','active'),('ka','k2','confirms','active')", [])
            .unwrap();

        let vecs = std::collections::HashMap::new();
        let r1 = corroborate_unverified_on(&mut c, &vecs).unwrap();
        assert_eq!(r1["corroborated"], serde_json::json!(1), "每轮上限 cap=1: {r1}");
        let r2 = corroborate_unverified_on(&mut c, &vecs).unwrap();
        assert_eq!(r2["corroborated"], serde_json::json!(1), "第二轮消化剩余 1 条: {r2}");
    }
}

// ═══ 有效期到期检测——过期现行记忆建 kind='expired' 票 ═══
#[cfg(test)]
mod validity_expiry_tests {
    use super::*;

    /// memories 带 valid_to（is_latest 文本形态照运行库）+ flags（列照 memory_aging_on 自建 DDL）
    fn fx() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               status TEXT DEFAULT 'active', space_id TEXT, valid_to TEXT,
               is_latest TEXT DEFAULT '1', created_at TEXT);
            CREATE TABLE flags(id TEXT PRIMARY KEY,kind TEXT,mem_ids TEXT,reason TEXT,
               status TEXT DEFAULT 'open',created_at TEXT,expires_at TEXT,deferred_until TEXT DEFAULT '');")
            .unwrap();
        c
    }

    fn seed(c: &Connection, id: &str, valid_to: &str) {
        c.execute("INSERT INTO memories(id,title,valid_to) VALUES(?,?,?)",
            rusqlite::params![id, format!("环境事实 {id}"), valid_to]).unwrap();
    }

    fn flags(c: &Connection, id: &str) -> Vec<(String, String, String)> {
        c.prepare("SELECT kind,status,COALESCE(reason,'') FROM flags WHERE mem_ids LIKE ?1 ORDER BY id")
            .unwrap().query_map([format!("%{id}%")], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap().flatten().collect()
    }

    fn expired() -> String { "2020-01-02T23:59:59Z".to_string() }

    #[test]
    fn expiry_expired_memory_opens_one_ticket_and_is_idempotent() {
        let c = fx();
        seed(&c, "m1", &expired());
        seed(&c, "m2", &expired());
        let (checked, opened) = validity_expire_detect_core(&c).unwrap();
        assert_eq!((checked, opened), (2, 2));
        let f = flags(&c, "m1");
        assert_eq!(f.len(), 1, "{f:?}");
        assert_eq!(f[0].0, "expired");
        assert_eq!(f[0].1, "open");
        assert_eq!(f[0].2, "有效期已过：「环境事实 m1」有效期至 2020-01-02。请复核：仍成立则 resolve（视为已复核）；不再成立则改写或归档；仍需限定时效可用 /api/v2/memories/validity 续期。");
        let fid = crate::adjudicate::evt_id("expired", "m1");
        let (ea, mi): (String, String) = c.query_row("SELECT expires_at, mem_ids FROM flags WHERE id=?", [&fid], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(ea, "", "到期票必须等人处理，不自动关");
        assert_eq!(mi, serde_json::json!(["m1"]).to_string());
        // 重跑不重复建
        let again = validity_expire_detect_core(&c).unwrap();
        assert_eq!(again, (2, 0));
        let n: i64 = c.query_row("SELECT COUNT(*) FROM flags", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 2);
    }

    #[test]
    fn expiry_ignored_ticket_is_skipped() {
        let c = fx();
        seed(&c, "m1", &expired());
        c.execute("INSERT INTO flags(id,kind,mem_ids,reason,status,created_at) VALUES(?,'expired',?,'旧','ignored','2020-01-03T00:00:00Z')",
            rusqlite::params![crate::adjudicate::evt_id("expired", "m1"), r#"["m1"]"#]).unwrap();
        assert_eq!(validity_expire_detect_core(&c).unwrap(), (1, 0));
        assert_eq!(flags(&c, "m1")[0].1, "ignored");
    }

    #[test]
    fn expiry_resolved_after_expiry_not_reopened() {
        let c = fx();
        seed(&c, "m1", "2020-01-02T23:59:59Z");
        validity_expire_detect_core(&c).unwrap();
        // 到期之后人工复核：票创建时间不早于 valid_to
        c.execute("UPDATE flags SET status='resolved', created_at='2020-01-03T10:00:00Z' WHERE mem_ids='[\"m1\"]'", []).unwrap();
        assert_eq!(validity_expire_detect_core(&c).unwrap(), (1, 0));
        assert_eq!(flags(&c, "m1")[0].1, "resolved", "已复核的票不得重开");
        // 票创建时间恰等于 valid_to 同样视为已复核
        c.execute("UPDATE flags SET created_at='2020-01-02T23:59:59Z' WHERE mem_ids='[\"m1\"]'", []).unwrap();
        assert_eq!(validity_expire_detect_core(&c).unwrap(), (1, 0));
    }

    /// valid_to 为纯日期（仅 10 字符）的已过期记忆，票 resolve 后重跑不重开
    #[test]
    fn expiry_resolved_date_only_valid_to_not_reopened() {
        let c = fx();
        seed(&c, "m1", "2020-01-02");
        validity_expire_detect_core(&c).unwrap();
        c.execute("UPDATE flags SET status='resolved', created_at='2020-01-03T10:00:00Z' WHERE mem_ids='[\"m1\"]'", []).unwrap();
        assert_eq!(validity_expire_detect_core(&c).unwrap(), (1, 0));
        assert_eq!(flags(&c, "m1")[0].1, "resolved", "纯日期有效期的已复核票不得重开");
        // 票创建日 = 到期日（两边都是纯日期形态）：同日复核同样视为已复核
        c.execute("UPDATE flags SET created_at='2020-01-02' WHERE mem_ids='[\"m1\"]'", []).unwrap();
        assert_eq!(validity_expire_detect_core(&c).unwrap(), (1, 0));
        // 续期后再次到期：照常重开
        c.execute("UPDATE memories SET valid_to='2021-06-01' WHERE id='m1'", []).unwrap();
        assert_eq!(validity_expire_detect_core(&c).unwrap(), (1, 1));
        // 同一天内续期（续到晚于开票时刻、此刻已过的新有效期）：必须重开。
        // 端到端验证发现的回归——按日比较会把它误判成「已复核」而不再重开
        c.execute("UPDATE flags SET status='resolved', created_at='2021-06-01T10:00:00+00:00' WHERE mem_ids='[\"m1\"]'", []).unwrap();
        c.execute("UPDATE memories SET valid_to='2021-06-01T10:00:05Z' WHERE id='m1'", []).unwrap();
        assert_eq!(validity_expire_detect_core(&c).unwrap(), (1, 1), "同日续期后再次到期须重开");
        assert_eq!(flags(&c, "m1")[0].1, "open");
        // 秒级时间戳形态、票创建不早于到期时刻：视为已复核
        c.execute("UPDATE flags SET status='resolved', created_at='2021-06-01T10:00:05+00:00' WHERE mem_ids='[\"m1\"]'", []).unwrap();
        assert_eq!(validity_expire_detect_core(&c).unwrap(), (1, 0));
        // created 为空：不跳过，谨慎重开
        c.execute("UPDATE flags SET status='resolved', created_at='' WHERE mem_ids='[\"m1\"]'", []).unwrap();
        assert_eq!(validity_expire_detect_core(&c).unwrap(), (1, 1));
    }

    #[test]
    fn expiry_renewed_then_expired_again_reopens() {
        let c = fx();
        seed(&c, "m1", "2020-01-02T23:59:59Z");
        validity_expire_detect_core(&c).unwrap();
        // 票建于 2021-01（早于续期后的新有效期）且已 resolve；记忆续期到 2021-06-01 后再次到期
        c.execute("UPDATE flags SET status='resolved', created_at='2021-01-01T00:00:00Z' WHERE mem_ids='[\"m1\"]'", []).unwrap();
        c.execute("UPDATE memories SET valid_to='2021-06-01T23:59:59Z' WHERE id='m1'", []).unwrap();
        assert_eq!(validity_expire_detect_core(&c).unwrap(), (1, 1));
        let f = flags(&c, "m1");
        assert_eq!(f.len(), 1, "重开同一张确定性 id 的票，不新增: {f:?}");
        assert_eq!(f[0].1, "open");
        assert!(f[0].2.contains("2021-06-01"), "原因随新有效期刷新: {}", f[0].2);
    }

    #[test]
    fn expiry_unexpired_superseded_and_blank_untouched() {
        let c = fx();
        let fut = (chrono::Utc::now() + chrono::Duration::days(30)).to_rfc3339();
        seed(&c, "future", &fut);
        seed(&c, "blank", "");
        seed(&c, "nolatest", &expired());
        seed(&c, "gone", &expired());
        c.execute_batch("UPDATE memories SET is_latest='0' WHERE id='nolatest';
            UPDATE memories SET status='superseded' WHERE id='gone';").unwrap();
        assert_eq!(validity_expire_detect_core(&c).unwrap(), (0, 0), "候选只有过期的现行记忆");
        let n: i64 = c.query_row("SELECT COUNT(*) FROM flags", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn expiry_missing_flags_table_or_column_degrades_to_zero() {
        // 无 flags 表
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, valid_to TEXT, is_latest TEXT);").unwrap();
        c.execute("INSERT INTO memories VALUES('m1','t','2020-01-02T23:59:59Z','1')", []).unwrap();
        assert_eq!(validity_expire_detect_core(&c).unwrap(), (0, 0));
        // 无 valid_to 列（既有 aging 夹具形态）
        let c2 = Connection::open_in_memory().unwrap();
        c2.execute_batch("CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, is_latest TEXT);").unwrap();
        assert_eq!(validity_expire_detect_core(&c2).unwrap(), (0, 0));
    }
}

// ═══ 增强项：来源类别与印证口径 ═══
#[cfg(test)]
mod exp_t2_source_kind_tests {
    use super::*;

    fn cconn() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE memories(
               id TEXT PRIMARY KEY, title TEXT DEFAULT '', content TEXT DEFAULT '',
               type TEXT DEFAULT 'fact', importance REAL DEFAULT 0.5, labels TEXT DEFAULT '',
               source_ref TEXT DEFAULT '', created_at TEXT, status TEXT DEFAULT 'active',
               claim_status TEXT DEFAULT 'unverified', source_grounding TEXT DEFAULT '',
               space_id TEXT DEFAULT 'default');
             CREATE TABLE links(src TEXT, dst TEXT, relation TEXT, status TEXT DEFAULT 'active');
             CREATE TABLE flags(id TEXT PRIMARY KEY, kind TEXT, mem_ids TEXT, reason TEXT,
               status TEXT DEFAULT 'open', created_at TEXT, expires_at TEXT, deferred_until TEXT DEFAULT '');
             CREATE TABLE audit_log(ts TEXT, user TEXT, action TEXT, target_id TEXT, details TEXT);",
        ).unwrap();
        c
    }

    fn seed(c: &Connection, id: &str, title: &str, claim: &str, src: &str, space: &str) {
        c.execute(
            "INSERT INTO memories(id,title,content,source_ref,created_at,claim_status,space_id) \
             VALUES(?,?,?,?,?, ?,?)",
            rusqlite::params![id, title, title, src, "2026-11-20T00:00:00Z", claim, space],
        ).unwrap();
    }

    fn v(a: f32, b: f32) -> Vec<f32> { vec![a, b] }

    #[test]
    fn exp_t2_source_kind_of_dated_names_by_marker() {
        assert_eq!(source_kind_of("lib-distill:2026-12-08-session-nmem-codex-019f.md"), "session");
        assert_eq!(source_kind_of("lib-distill:2026-03-04-gitlog-工单100001.md"), "commit");
        assert_eq!(source_kind_of("lib-distill:2026-12-06-codereview-评审报告.md"), "review");
        assert_eq!(source_kind_of("lib-distill:2026-12-06-shutong-crystal-测试环境.md"), "crystal");
        assert_eq!(source_kind_of("lib-distill:2026-12-08-lib-manual-内核API-接入-手册.md"), "lib");
        assert_eq!(source_kind_of("lib-distill:2026-10-01-lib-vol.md"), "lib");
        assert_eq!(source_kind_of("lib-distill:2026-10-01-notes-redis.md"), "other");
        assert_eq!(source_kind_of("lib-distill:2026-11-04-session-codex-module-review-notes.md"),
            "session", "评审报告的标识是 codereview；会话名里的 review 字样不算评审");
    }

    #[test]
    fn exp_t2_source_kind_of_undated_names_and_other_prefixes() {
        assert_eq!(source_kind_of("lib-distill:gitlog-a.md"), "commit", "不以日期开头按首段判");
        assert_eq!(source_kind_of("lib-distill:lib-vol.md"), "lib");
        assert_eq!(source_kind_of("lib-distill:docA.md"), "other");
        assert_eq!(source_kind_of("lib-distill:z-doc.md"), "other");
        // 标识只在余下前三段里找
        assert_eq!(source_kind_of("lib-distill:2026-12-08-a-b-c-session-x.md"), "other");
        assert_eq!(source_kind_of("lib-distill:2026-12-08-a-b-session-x.md"), "session", "第三段内仍算");
        // 非 lib-distill 前缀：ref: + source_independence_key 归一结果
        assert_eq!(source_kind_of("git:src2"), "ref:src2");
        assert_eq!(source_kind_of("corpus:docA.md"), "ref:docA.md");
        assert_eq!(source_kind_of("DOC: docA.md "), "ref:docA.md");
        // 空串
        assert_eq!(source_kind_of(""), "");
        assert_eq!(source_kind_of("   "), "");
        assert_eq!(source_kind_of("lib-distill:"), "");
    }

    #[test]
    fn exp_t2_effective_source_key_is_kind_level_for_distill() {
        let row = |src: &str, claim: &str| ActiveClaimRow {
            id: "m1".into(), title: String::new(), claim_status: claim.into(),
            source_ref: src.into(), space_id: "default".into(),
        };
        assert_eq!(effective_source_key(&row("lib-distill:2026-12-08-session-a.md", "unverified")),
            Some("kind:session".into()));
        // other 不是一种来源：退回文件级（裸文件名=旧 source_independence_key 口径，
        // 与 corpus:/doc: 等前缀的同一底层文件仍归一键）
        assert_eq!(effective_source_key(&row("lib-distill:docA.md", "unverified")), Some("docA.md".into()));
        assert_eq!(effective_source_key(&row("lib-distill:2026-10-01-notes-redis.md", "unverified")),
            Some("2026-10-01-notes-redis.md".into()));
        assert_eq!(effective_source_key(&row("corpus:same.md", "unverified")), Some("same.md".into()));
        assert_eq!(effective_source_key(&row("lib-distill:", "unverified")), None);
        // 非 lib-distill 沿用旧逻辑（文件级 key；无 key 的 asserted 仍落 human:<id>）
        assert_eq!(effective_source_key(&row("git:src2", "unverified")), Some("src2".into()));
        assert_eq!(effective_source_key(&row("", "asserted")), Some("human:m1".into()));
        assert_eq!(effective_source_key(&row("", "unverified")), None);
    }

    #[test]
    fn exp_t2_same_kind_session_snapshots_not_corroborated_by_vector() {
        let _lock = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut c = cconn();
        seed(&c, "u1", "网关配置双写原则", "unverified",
            "lib-distill:2026-12-08-session-codex-a.md", "default");
        seed(&c, "u2", "网关配置双写约束", "unverified",
            "lib-distill:2026-12-09-session-codex-b.md", "default");
        let mut vecs = std::collections::HashMap::new();
        vecs.insert("u1".to_string(), v(1.0, 0.0));
        vecs.insert("u2".to_string(), v(1.0, 0.0));
        let res = corroborate_unverified_on(&mut c, &vecs).unwrap();
        assert_eq!(res["corroborated"], serde_json::json!(0),
            "同一种来源（两个会话快照）不算独立来源: {res}");
    }

    #[test]
    fn exp_t2_same_kind_unverified_pair_not_corroborated_by_link() {
        let _lock = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut c = cconn();
        seed(&c, "u1", "多源事实", "unverified", "lib-distill:2026-11-10-session-codex-aaa.md", "default");
        seed(&c, "u2", "印证事实", "unverified", "lib-distill:2026-11-10-session-codex-bbb.md", "default");
        c.execute("INSERT INTO links VALUES('u2','u1','confirms','active')", []).unwrap();
        let vecs = std::collections::HashMap::new();
        let res = corroborate_unverified_on(&mut c, &vecs).unwrap();
        assert_eq!(res["corroborated"], serde_json::json!(0),
            "两个会话快照是同一种来源，互连 confirms 也不晋升: {res}");
        // 对照：other 类的两个不同文件仍算两个来源
        let mut c2 = cconn();
        seed(&c2, "o1", "多源事实", "unverified", "lib-distill:2026-10-01-notes-a.md", "default");
        seed(&c2, "o2", "印证事实", "unverified", "lib-distill:2026-10-02-notes-b.md", "default");
        c2.execute("INSERT INTO links VALUES('o2','o1','confirms','active')", []).unwrap();
        let res2 = corroborate_unverified_on(&mut c2, &vecs).unwrap();
        assert_eq!(res2["corroborated"], serde_json::json!(2), "{res2}");
    }

    #[test]
    fn exp_t2_unverified_plus_asserted_link_still_promotes() {
        let _lock = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut c = cconn();
        seed(&c, "u1", "网关配置双写原则", "unverified",
            "lib-distill:2026-12-08-session-codex-a.md", "default");
        seed(&c, "u2", "人工确认的记忆", "asserted", "git:commit-99", "default");
        c.execute("INSERT INTO links VALUES('u2','u1','confirms','active')", []).unwrap();
        let vecs = std::collections::HashMap::new();
        let res = corroborate_unverified_on(&mut c, &vecs).unwrap();
        assert_eq!(res["corroborated"], serde_json::json!(1),
            "未验证笔记 + 人工确认记忆来源不同，仍可晋升: {res}");
    }

    #[test]
    fn exp_t2_distinct_kinds_still_corroborated_by_vector() {
        let _lock = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut c = cconn();
        seed(&c, "v1", "网关配置双写原则", "unverified",
            "lib-distill:2026-12-08-session-codex-a.md", "work");
        seed(&c, "v2", "网关配置双写约束", "asserted",
            "lib-distill:2026-03-04-gitlog-工单1.md", "work");
        let mut vecs = std::collections::HashMap::new();
        vecs.insert("v1".to_string(), v(1.0, 0.0));
        vecs.insert("v2".to_string(), v(1.0, 0.0));
        let res = corroborate_unverified_on(&mut c, &vecs).unwrap();
        assert_eq!(res["corroborated"], serde_json::json!(1), "会话 vs 提交是不同类别: {res}");
    }
}

// ═══ 增强项：结晶按中心点分桶——测试 ═══
#[cfg(test)]
mod exp_t8_crystal_bucket_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 三个方向上的单位向量各 n 条（相邻一维带确定性的小抖动）；下标 // n 即所属方向
    fn three_groups(n: usize) -> Vec<Vec<f32>> {
        let mut out = vec![];
        for g in 0..3 {
            for i in 0..n {
                let mut v = [0.0f32; 4];
                v[g] = 1.0;
                v[(g + 1) % 4] = 0.04 * ((i % 7) as f32) - 0.12;
                normalize(&mut v);
                out.push(v.to_vec());
            }
        }
        out
    }

    fn sizes_of(labels: &[usize], buckets: usize) -> Vec<usize> {
        let mut sizes = vec![0usize; buckets];
        for l in labels { sizes[*l] += 1; }
        sizes
    }

    #[test]
    fn fit_is_deterministic_and_keeps_each_bucket_on_one_direction() {
        let v = three_groups(40);
        let a = crystal_fit_buckets(&v);
        assert_eq!(a, crystal_fit_buckets(&v), "同样的输入拟合出同样的中心");
        assert!(a.len() >= 3, "三个方向至少各一桶: {}", a.len());
        let lab = crystal_assign(&v, &a);
        let mut dirs: std::collections::BTreeMap<usize, std::collections::BTreeSet<usize>> = Default::default();
        for (i, l) in lab.iter().enumerate() { dirs.entry(*l).or_default().insert(i / 40); }
        assert!(dirs.values().all(|s| s.len() == 1), "每个桶只装一个方向的成员: {dirs:?}");
        assert!(a.iter().all(|c| (dot(c, c) - 1.0).abs() < 1e-4), "中心是单位向量");
        assert_eq!(lab.len(), v.len(), "每条都有归属");
    }

    #[test]
    fn splitter_cuts_a_big_bucket_down_to_the_limit() {
        // 360 条挤在一个方向附近、沿第 2 维拉开：二分必须切到上限以内，且不丢不重
        let mut v = vec![];
        for i in 0..360 {
            let mut x = [1.0f32, 0.0, 0.0, 0.0];
            x[1] = ((i % 23) as f32) * 0.03;
            x[2] = ((i % 11) as f32) * 0.01;
            normalize(&mut x);
            v.push(x.to_vec());
        }
        let members: Vec<usize> = (0..360).collect();
        let parts = split_members(&v, &members, 7);
        assert!(parts.len() >= 3, "360 条至少切成三段: {}", parts.len());
        assert!(parts.iter().all(|p| p.len() <= CRYSTAL_BUCKET_MAX),
            "每段都不超上限: {:?}", parts.iter().map(Vec::len).collect::<Vec<_>>());
        let mut all: Vec<usize> = parts.concat();
        all.sort_unstable();
        assert_eq!(all, members, "不丢不重");
        // 不超上限的段原样返回
        assert_eq!(split_members(&v, &members[..10], 7), vec![members[..10].to_vec()]);
    }

    #[test]
    fn splitter_keeps_an_unsplittable_bucket_whole() {
        // 200 条完全相同：二分必然一边为空，整段保留，不能丢成员
        let v: Vec<Vec<f32>> = (0..200).map(|_| vec![1.0, 0.0, 0.0]).collect();
        let members: Vec<usize> = (0..200).collect();
        assert_eq!(split_members(&v, &members, 3), vec![members], "切不开就整段保留");
    }

    /// 取心会取到重复的中心（成员全同时距离差为零），空桶分支必须换心、不出 NaN、不塌
    #[test]
    fn duplicate_centers_do_not_collapse_or_poison_the_fit() {
        let mut v: Vec<Vec<f32>> = (0..11).map(|_| vec![1.0, 0.0]).collect();
        v.push(vec![0.0, 1.0]);
        let cents = crystal_fit_buckets(&v);
        assert_eq!(cents, crystal_fit_buckets(&v), "确定性的");
        let lab = crystal_assign(&v, &cents);
        assert_eq!(lab.len(), v.len(), "每条都有归属");
        assert!(cents.iter().all(|c| c.iter().all(|x| x.is_finite())), "中心里没有 NaN: {cents:?}");
    }

    /// 空桶换心取的是「离现有中心最远」的点：方向反了（取成最近）等于换了个重复中心，空桶永远空着
    #[test]
    fn farthest_point_is_the_one_least_covered_by_current_centers() {
        let v = three_groups(4);                        // 下标 0–3 / 4–7 / 8–11 是三个方向
        let far = farthest_from_centers(&v, &[v[0].clone()]);
        assert!((4..12).contains(&far), "只有一个中心时，最远的点在另外两组里: {far}");
        let far2 = farthest_from_centers(&v, &[v[0].clone(), v[4].clone()]);
        assert!((8..12).contains(&far2), "盖住两组后，最远的在第三组: {far2}");
    }

    #[test]
    fn fit_on_nothing_is_nothing_and_assign_covers_every_vector() {
        assert!(crystal_fit_buckets(&[]).is_empty());
        assert!(crystal_assign(&[], &[]).is_empty());
        let v = three_groups(5);
        let c = crystal_fit_buckets(&v);
        let l = crystal_assign(&v, &c);
        assert_eq!(l.len(), v.len());
        assert!(l.iter().all(|b| *b < c.len()));
        assert_eq!(sizes_of(&l, c.len()).iter().sum::<usize>(), v.len());
    }

    #[test]
    fn bucket_centroids_round_trip_through_the_table() {
        let m = Connection::open_in_memory().unwrap();
        assert!(crystal_buckets_load(&m).unwrap().is_empty(), "没有表时按「没有中心」处理，不报错");
        assert_eq!(crystal_bucket_gen(&m), None, "没有中心就没有代际");
        let cents = crystal_fit_buckets(&three_groups(12));
        crystal_buckets_save(&m, &cents, &[36]).unwrap();
        let back = crystal_buckets_load(&m).unwrap();
        assert_eq!(cents.len(), back.len());
        for (a, b) in cents.iter().zip(&back) { assert!((dot(a, b) - 1.0).abs() < 1e-5, "{a:?} vs {b:?}"); }
        let gen = crystal_bucket_gen(&m).unwrap();
        assert!(gen.ends_with("+00:00"), "{gen}");
        // 再存一次是整体替换，不是追加；被换掉的那一代进留底表
        crystal_buckets_save(&m, &cents[..1], &[36]).unwrap();
        assert_eq!(crystal_buckets_load(&m).unwrap().len(), 1);
        let prev: i64 = m.query_row("SELECT count(*) FROM crystal_buckets_prev", [], |r| r.get(0)).unwrap();
        assert_eq!(prev, cents.len() as i64, "留底表里是上一代");
        assert_ne!(crystal_bucket_gen(&m).unwrap(), gen, "换了代际");
    }

    fn mem_db() -> Connection {
        let m = Connection::open_in_memory().unwrap();
        m.execute_batch(
            "CREATE TABLE crystals(id TEXT PRIMARY KEY, title TEXT, content TEXT, mem_ids TEXT, score INTEGER,
               created_at TEXT, updated_at TEXT, archived INTEGER DEFAULT 0);
             CREATE TABLE audit_log(id INTEGER PRIMARY KEY AUTOINCREMENT, ts TEXT, user TEXT, action TEXT, target_id TEXT, details TEXT);").unwrap();
        m
    }

    fn rebuild_rows() -> Vec<CrystalRow> {
        (0..30).map(|i| (format!("m{i:03}"), format!("标题{i}"), "正文".into(), "2026-12-01".into(), "fact".into())).collect()
    }

    #[test]
    fn rebuild_preview_writes_nothing_and_apply_keeps_the_previous_generation() {
        let m = mem_db();
        let rows = rebuild_rows();
        let v = three_groups(10);
        let d = crystal_rebuild_core(&m, &rows, &v, false, false, 0).unwrap();
        assert_eq!((d["ok"].as_bool(), d["apply"].as_bool(), d["input"].as_u64(), d["previous_buckets"].as_u64()),
            (Some(true), Some(false), Some(30), Some(0)), "{d}");
        assert_eq!(d["samples"].as_array().unwrap().len(), d["buckets"].as_u64().unwrap() as usize, "每桶带样例标题");
        assert!(crystal_buckets_load(&m).unwrap().is_empty(), "预览不落库");
        let audits: i64 = m.query_row("SELECT count(*) FROM audit_log", [], |r| r.get(0)).unwrap();
        assert_eq!(audits, 0, "预览不写审计");
        let a = crystal_rebuild_core(&m, &rows, &v, true, false, 0).unwrap();
        assert_eq!(a["ok"], true, "{a}");
        let n = crystal_buckets_load(&m).unwrap().len();
        assert_eq!(Some(n as u64), a["buckets"].as_u64());
        let again = crystal_rebuild_core(&m, &rows, &v, false, false, 0).unwrap();
        for k in ["buckets", "size_min", "size_median", "size_max", "samples"] {
            assert_eq!(again[k], d[k], "同一输入两次拟合的 {k} 一致");
        }
        assert_eq!(again["previous_buckets"].as_u64(), Some(n as u64));
        let audit: String = m.query_row("SELECT action || ' ' || details FROM audit_log", [], |r| r.get(0)).unwrap();
        assert!(audit.starts_with("crystal_bucket_rebuild") && audit.contains("\"from\":0") && audit.contains(&format!("\"to\":{n}")),
            "拟合写了审计: {audit}");
    }

    struct Home { _lock: std::sync::MutexGuard<'static, ()>, root: std::path::PathBuf, mem: Connection }
    impl Drop for Home { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.root); } }

    /// ST_HOME 钉到临时目录：真相库带结晶相关的表、内核库带 chunks、inbox 在兄弟目录。
    /// 整测持 ST_HOME_TEST_LOCK（h4 惯例）；日志钉到临时目录。
    fn home(tag: &str) -> Home {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("st_t8_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(root.join("data")).unwrap();
        std::fs::create_dir_all(root.join("corpus/inbox")).unwrap();
        std::env::set_var("ST_HOME", root.join("data").to_str().unwrap());
        crate::log::log_path_override_set(Some(root.join("logs/kernel.log").to_str().unwrap().to_string()));
        let mem = Connection::open(root.join("data/memory.db")).unwrap();
        mem.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT, created_at TEXT, status TEXT);
             CREATE TABLE crystals(id TEXT PRIMARY KEY, title TEXT, content TEXT, mem_ids TEXT, score INTEGER,
               created_at TEXT, updated_at TEXT, archived INTEGER DEFAULT 0);
             CREATE TABLE audit_log(id INTEGER PRIMARY KEY AUTOINCREMENT, ts TEXT, user TEXT, action TEXT, target_id TEXT, details TEXT);
             CREATE TABLE links(src TEXT, dst TEXT, relation TEXT, created_at TEXT, PRIMARY KEY(src,dst,relation));").unwrap();
        Connection::open(root.join("data/kernel.db")).unwrap()
            .execute_batch("CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, text TEXT)").unwrap();
        Home { _lock: lock, root, mem }
    }

    /// `ST_KERNEL_DB` is process-wide. Fixtures in this module hold `ST_HOME_TEST_LOCK` for
    /// their whole lifetime, so no other test reads it meanwhile; the guard makes sure the
    /// variable is removed on scope exit, panic unwinding included.
    struct KernelDbUnset;
    impl Drop for KernelDbUnset {
        fn drop(&mut self) { std::env::remove_var("ST_KERNEL_DB"); }
    }

    /// 写入 v.length 条已归类记忆（id 按下标补零，与 v 同序），外加 2 条不该进结晶的
    fn seed(h: &Home, v: &[Vec<f32>]) -> (Vec<CrystalRow>, Vec<Vec<f32>>) {
        for i in 0..v.len() {
            h.mem.execute("INSERT INTO memories VALUES(?1, ?2, '正文', 'fact', '2026-12-01', 'active')",
                rusqlite::params![format!("m{i:03}"), format!("标题{i}")]).unwrap();
        }
        h.mem.execute_batch(
            "INSERT INTO memories VALUES('znote','未归类笔记','正文','note','2026-12-01','active');
             INSERT INTO memories VALUES('zgone','已下线','正文','fact','2026-12-01','superseded');").unwrap();
        (crystal_rows(&h.mem).unwrap(), v.to_vec())
    }

    fn set_hook(f: Option<Box<dyn FnMut(&str, &str) -> Option<serde_json::Value>>>) {
        CRYSTAL_LLM_TEST_HOOK.with(|c| *c.borrow_mut() = f);
    }

    /// 模型桩：每次调用出一步格的结晶，并计数
    fn counting_hook(score: i64) -> std::rc::Rc<std::cell::Cell<usize>> {
        let calls = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let c2 = calls.clone();
        set_hook(Some(Box::new(move |_, _| {
            c2.set(c2.get() + 1);
            Some(serde_json::json!({"title": "桶题", "content": "正文 [m000]", "value_score": score}))
        })));
        calls
    }

    fn big_buckets(vecs: &[Vec<f32>], cents: &[Vec<f32>]) -> usize {
        bucket_groups(&crystal_assign(vecs, cents), cents.len()).iter().filter(|g| g.len() >= CRYSTAL_MIN_CLUSTER).count()
    }

    #[test]
    fn input_is_classified_active_memories_in_id_order() {
        let h = home("input");
        let (rows, _) = seed(&h, &three_groups(4));
        assert_eq!(rows.len(), 12, "未归类笔记与已下线的不进结晶: {}", rows.len());
        assert_eq!(rows[0].0, "m000");
        assert_eq!(rows[11].0, "m011");
        assert_eq!(rows[3].4, "fact", "行尾带类型");
    }

    #[test]
    fn native_skips_without_fitted_buckets_and_touches_nothing() {
        let h = home("noskip");
        seed(&h, &three_groups(30));
        std::fs::write(h.root.join("data/config.json"),
            r#"{"intelligence":{"background_intelligence":true,"crystallization":true}}"#).unwrap();
        let r = crystal_native().unwrap();
        assert_eq!(r["skipped"], "尚无分桶中心", "{r}");
        assert_eq!(r["input"], 90);
        let n: i64 = h.mem.query_row("SELECT count(*) FROM crystals", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
        let t: i64 = h.mem.query_row("SELECT count(*) FROM sqlite_master WHERE name='crystal_buckets'", [], |r| r.get(0)).unwrap();
        assert_eq!(t, 0, "没有中心点的夜晚不建表、不嵌入");
    }

    #[test]
    fn core_counts_unfinished_when_model_calls_fail() {
        let h = home("unfinished");
        let v = three_groups(30);
        let (rows, vecs) = seed(&h, &v);
        let cents = crystal_fit_buckets(&vecs);
        set_hook(Some(Box::new(|_, _| None)));
        let r = crystal_run_core(&h.mem, &rows, &vecs, &cents).unwrap();
        let n_big = big_buckets(&vecs, &cents) as u64;
        assert_eq!((r["clusters"].as_u64(), r["made"].as_u64(), r["unchanged"].as_u64(), r["unfinished"].as_u64(), r["pending"].as_u64()),
            (Some(10), Some(0), Some(0), Some(n_big), Some(0)), "调用失败是真失败：算未完成、不算没轮到: {r}");
        let n: i64 = h.mem.query_row("SELECT count(*) FROM crystals", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "调用失败不落库");
    }

    #[test]
    fn core_makes_one_crystal_per_bucket_and_only_reworks_changed_buckets() {
        let h = home("covered");
        let v = three_groups(30);
        let (rows, vecs) = seed(&h, &v);
        let cents = crystal_fit_buckets(&vecs);
        let sizes = sizes_of(&crystal_assign(&vecs, &cents), cents.len());
        let is_small = |s: &usize| *s > 0 && *s < CRYSTAL_MIN_CLUSTER;
        let (small_buckets, small_members) = (
            sizes.iter().filter(|s| is_small(s)).count() as u64,
            sizes.iter().filter(|s| is_small(s)).sum::<usize>());
        // 第三夜往第一个够三条的桶里加新成员
        let target = sizes.iter().position(|s| *s >= CRYSTAL_MIN_CLUSTER).unwrap();
        let bucket_target = sizes[target];
        let n_big = big_buckets(&vecs, &cents) as u64;
        let calls = counting_hook(7);
        let inbox = corpus_inbox_dir();
        let r = crystal_run_core(&h.mem, &rows, &vecs, &cents).unwrap();
        assert_eq!((r["clusters"].as_u64(), r["made"].as_u64(), calls.get() as u64), (Some(10), Some(n_big), n_big), "{r}");
        let (n, members, links): (i64, i64, i64) = h.mem.query_row(
            "SELECT (SELECT count(*) FROM crystals), (SELECT sum(json_array_length(mem_ids)) FROM crystals),
                    (SELECT count(*) FROM links WHERE relation='crystallized_from')", [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!(r["too_small"].as_u64(), Some(small_buckets), "{r}");
        assert_eq!((n, members), (n_big as i64, (90 - small_members) as i64), "够三条的桶一桶一颗、成员全覆盖");
        assert_eq!(links, members, "每条成员一条结构边");
        assert_eq!(std::fs::read_dir(&inbox).unwrap().count(), n_big as usize, "每颗结晶写一个反哺语料文件");
        // 第二夜：成员没变 → 全部已覆盖或照旧跳过，不调模型
        calls.set(0);
        let r = crystal_run_core(&h.mem, &rows, &vecs, &cents).unwrap();
        assert_eq!((r["unchanged"].as_u64(), r["made"].as_u64(), r["updated"].as_u64(), calls.get()),
            (Some(n_big), Some(0), Some(0), 0), "{r}");
        // 第三夜：一个桶新进 4 条（超过一成）→ 只重算这一桶，成员换成这次归属的全部
        let mut vecs2 = vecs.clone();
        for i in 0..4 {
            h.mem.execute("INSERT INTO memories VALUES(?1, ?2, '正文', 'lesson', '2026-12-18', 'active')",
                rusqlite::params![format!("n{i:03}"), format!("新{i}")]).unwrap();
            let mut x = cents[target].clone();
            x[3] += 0.01 * i as f32;
            normalize(&mut x);
            vecs2.push(x);
        }
        let rows2 = crystal_rows(&h.mem).unwrap();
        assert_eq!(rows2.len(), 94);
        assert_eq!(&rows2[..90], &rows[..], "原有行与向量仍一一对应");
        let r = crystal_run_core(&h.mem, &rows2, &vecs2, &cents).unwrap();
        assert_eq!((r["updated"].as_u64(), r["made"].as_u64(), calls.get()),
            (Some(1), Some(0), 1), "{r}");
        let (updated_len, total, n): (i64, i64, i64) = h.mem.query_row(
            "SELECT (SELECT json_array_length(mem_ids) FROM crystals WHERE mem_ids LIKE '%n000%'),
                    (SELECT sum(json_array_length(mem_ids)) FROM crystals), (SELECT count(*) FROM crystals)", [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!((updated_len, total, n), (bucket_target as i64 + 4, (94 - small_members) as i64, n_big as i64),
            "更新的那颗成员换成这次归属的 原有 {} + 新进 4 条，结晶总数不变", bucket_target);
        assert_eq!(std::fs::read_dir(&inbox).unwrap().count(), n_big as usize, "更新换掉旧语料文件，不增不减");
    }

    /// 软时限到点：不再开新的模型调用，剩下的桶里已覆盖的记未变、其余记未完成，任务正常返回
    #[test]
    fn core_stops_at_the_soft_deadline_and_counts_the_rest() {
        let h = home("soft");
        let v = three_groups(30);
        let (rows, vecs) = seed(&h, &v);
        let cents = crystal_fit_buckets(&vecs);
        let n_big = big_buckets(&vecs, &cents) as u64;
        let calls = counting_hook(7);
        let r = crystal_run_timed(&h.mem, &rows, &vecs, &cents, 0).unwrap();
        assert_eq!((r["made"].as_u64(), r["time_stop"].as_bool(), r["budget_stop"].as_bool(), calls.get()),
            (Some(0), Some(true), Some(false), 0), "时限为 0：一次模型调用都不开: {r}");
        assert_eq!((r["pending"].as_u64(), r["unfinished"].as_u64(), r["unchanged"].as_u64()), (Some(n_big), Some(0), Some(0)),
            "没轮到的记 pending，不算未完成（补齐期夜夜到点是正常节奏）: {r}");
        assert!(r["note"].as_str().unwrap().contains("时限"), "{}", r["note"]);
        let r = crystal_run_timed(&h.mem, &rows, &vecs, &cents, u64::MAX).unwrap();
        assert_eq!((r["made"].as_u64(), r["time_stop"].as_bool(), r["pending"].as_u64()), (Some(n_big), Some(false), Some(0)), "不限时时出齐: {r}");
        calls.set(0);
        let r = crystal_run_timed(&h.mem, &rows, &vecs, &cents, 0).unwrap();
        assert_eq!((r["unchanged"].as_u64(), r["pending"].as_u64(), r["unfinished"].as_u64(), calls.get()), (Some(n_big), Some(0), Some(0), 0),
            "出齐之后再到点：剩下的全是已覆盖，记未变: {r}");
    }

    #[test]
    fn low_value_buckets_back_off_for_a_few_days() {
        let h = home("lowvalue");
        let v = three_groups(30);
        let (rows, vecs) = seed(&h, &v);
        let cents = crystal_fit_buckets(&vecs);
        let n_big = big_buckets(&vecs, &cents) as u64;
        let calls = counting_hook(3);       // 打分不过关
        let r = crystal_run_core(&h.mem, &rows, &vecs, &cents).unwrap();
        assert_eq!((r["dropped_low_value"].as_u64(), r["made"].as_u64(), calls.get() as u64), (Some(n_big), Some(0), n_big), "{r}");
        let n: i64 = h.mem.query_row("SELECT count(*) FROM crystals", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "低分稿不落库");
        // 退避期内不再试：一次模型调用都不开
        calls.set(0);
        let r = crystal_run_core(&h.mem, &rows, &vecs, &cents).unwrap();
        assert_eq!((r["low_value_backoff"].as_u64(), calls.get()), (Some(n_big), 0), "{r}");
        // 记录过了七天就失效
        h.mem.execute("UPDATE audit_log SET ts='2000-01-01T00:00:00+00:00' WHERE action='crystal_bucket_low_value'", []).unwrap();
        crystal_run_core(&h.mem, &rows, &vecs, &cents).unwrap();
        assert_eq!(calls.get() as u64, n_big, "过期后重试");
        // 换了代际：旧记录不再生效（同号的桶是新桶）
        calls.set(0);
        h.mem.execute("UPDATE audit_log SET ts='2999-01-01T00:00:00+00:00' WHERE action='crystal_bucket_low_value'", []).unwrap();
        crystal_run_core(&h.mem, &rows, &vecs, &cents).unwrap();
        assert_eq!(calls.get(), 0, "同代际内仍然跳过");
        let sizes = sizes_of(&crystal_assign(&vecs, &cents), cents.len());
        crystal_buckets_save(&h.mem, &cents, &sizes).unwrap();
        crystal_run_core(&h.mem, &rows, &vecs, &cents).unwrap();
        assert_eq!(calls.get() as u64, n_big, "换了代际就重试");
    }

    #[test]
    fn buckets_under_three_members_do_not_get_a_crystal() {
        let h = home("small");
        let v = three_groups(10);           // 30 条切 10 个桶，最小的桶只有一两条
        let (rows, vecs) = seed(&h, &v);
        let cents = crystal_fit_buckets(&vecs);
        let sizes = sizes_of(&crystal_assign(&vecs, &cents), cents.len());
        let tiny = sizes.iter().filter(|s| **s > 0 && **s < CRYSTAL_MIN_CLUSTER).count();
        assert!(tiny > 0, "这组数据里要有不足三条的桶才有意义: {sizes:?}");
        let calls = counting_hook(7);
        let r = crystal_run_core(&h.mem, &rows, &vecs, &cents).unwrap();
        assert_eq!((r["too_small"].as_u64(), r["made"].as_u64(), calls.get() as u64),
            (Some(tiny as u64), Some((10 - tiny) as u64), (10 - tiny) as u64), "{r}");
        let smallest: i64 = h.mem.query_row("SELECT min(json_array_length(mem_ids)) FROM crystals", [], |r| r.get(0)).unwrap();
        assert!(smallest >= CRYSTAL_MIN_CLUSTER as i64, "落库的结晶成员都不少于三条（质量门的口径）: {smallest}");
    }

    #[test]
    fn rebuild_refuses_when_bucket_born_crystals_exist_unless_asked_to_archive() {
        let h = home("guard");
        let v = three_groups(30);
        let (rows, vecs) = seed(&h, &v);
        let a = crystal_rebuild_core(&h.mem, &rows, &vecs, true, false, 0).unwrap();
        assert_eq!(a["ok"], true, "第一次拟合没有包袱: {a}");
        let n = crystal_buckets_load(&h.mem).unwrap().len();
        // 一颗分桶之后出的在册结晶（带语料文件与检索块）
        h.mem.execute_batch(&format!(
            "INSERT INTO crystals(id,title,content,mem_ids,score,created_at,updated_at,archived) VALUES
             ('c1','按桶出的','正文','[\"m000\",\"m001\",\"m002\"]',7,'{}','{}',0);",
            now_utc(), now_utc())).unwrap();
        let inbox = corpus_inbox_dir();
        std::fs::write(inbox.join("c1.md"), "---\norigin: \"crystal:c1\"\n---\n\n正文\n").unwrap();
        Connection::open(h.root.join("data/kernel.db")).unwrap()
            .execute_batch("INSERT INTO chunks(file,text) VALUES('c1.md','旧')").unwrap();
        let audits = |action: &str| -> i64 {
            h.mem.query_row("SELECT count(*) FROM audit_log WHERE action=?1", [action], |r| r.get(0)).unwrap()
        };
        let r = crystal_rebuild_core(&h.mem, &rows, &vecs, true, false, 0).unwrap();
        assert_eq!((r["ok"].as_bool(), r["error"].as_str().unwrap().contains("archive_existing")), (Some(false), true), "{r}");
        assert_eq!(crystal_buckets_load(&h.mem).unwrap().len(), n, "拒绝时不换中心");
        assert_eq!((audits("crystal_bucket_rebuild"), audits("crystal_legacy_archive")), (1, 0), "拒绝时不写审计");
        let arch: i64 = h.mem.query_row("SELECT archived FROM crystals WHERE id='c1'", [], |r| r.get(0)).unwrap();
        assert_eq!(arch, 0, "拒绝时不动结晶");
        // 显式要求：先归档这些结晶（走 legacy 同一套审计），再换一代中心
        let r = crystal_rebuild_core(&h.mem, &rows, &vecs, true, true, 0).unwrap();
        assert_eq!((r["ok"].as_bool(), r["archived_existing"].as_u64()), (Some(true), Some(1)), "{r}");
        let arch: i64 = h.mem.query_row("SELECT archived FROM crystals WHERE id='c1'", [], |r| r.get(0)).unwrap();
        assert_eq!(arch, 1, "按桶出的旧结晶已归档");
        assert_eq!((audits("crystal_bucket_rebuild"), audits("crystal_legacy_archive")), (2, 1));
        assert_eq!(names_in(&inbox).len(), 0, "它的语料一并移走");
        let left: i64 = Connection::open(h.root.join("data/kernel.db")).unwrap()
            .query_row("SELECT count(*) FROM chunks", [], |r| r.get(0)).unwrap();
        assert_eq!(left, 0, "检索块一并删除");
        // 没有按桶出的在册结晶了：再拟合不用带标记
        let r = crystal_rebuild_core(&h.mem, &rows, &vecs, true, false, 0).unwrap();
        assert_eq!((r["ok"].as_bool(), r["previous_buckets"].as_u64()), (Some(true), Some(n as u64)), "{r}");
        let prev: i64 = h.mem.query_row("SELECT count(*) FROM crystal_buckets_prev", [], |r| r.get(0)).unwrap();
        assert_eq!(prev, n as i64, "上一代中心留底");
    }

    #[test]
    fn legacy_archive_previews_applies_and_restores() {
        let h = home("legacy");
        let big = serde_json::json!((0..200).map(|i| format!("b{i}")).collect::<Vec<_>>()).to_string();
        h.mem.execute_batch(&format!(
            "INSERT INTO crystals(id,title,content,mem_ids,score,created_at,updated_at,archived) VALUES
             ('big','旧的大结晶','旧正文','{big}',7,'2026-12-01','2026-12-01',0),
             ('small','旧的小结晶','旧正文','[\"s1\",\"s2\",\"s3\"]',7,'2026-12-01','2026-12-01',0),
             ('gone','早已归档','旧正文','{big}',7,'2026-11-01','2026-11-01',1);")).unwrap();
        let inbox = corpus_inbox_dir();
        let front = |cid: &str| format!("---\nsource: shutong\ntype: crystal\norigin: \"crystal:{cid}\"\n---\n\n# t\n\n正文\n");
        std::fs::write(inbox.join("a-big.md"), front("big")).unwrap();
        std::fs::write(inbox.join("b-small.md"), front("small")).unwrap();
        std::fs::write(inbox.join("c-gone.md"), front("gone")).unwrap();
        std::fs::write(inbox.join("d-other.md"), "没有 origin").unwrap();
        let k = Connection::open(h.root.join("data/kernel.db")).unwrap();
        k.execute_batch("INSERT INTO chunks(file,text) VALUES('a-big.md','旧'),('b-small.md','留')").unwrap();
        // Ingest ledger: both legacy crystals have a row keyed by content hash.
        k.execute_batch("CREATE TABLE ingest_ledger(file TEXT PRIMARY KEY, sig TEXT, updated_at TEXT);
            INSERT INTO ingest_ledger VALUES('a-big.md','s1','2026-12-01'),('b-small.md','s2','2026-12-01');").unwrap();
        let ledger = || -> Vec<String> {
            k.prepare("SELECT file FROM ingest_ledger ORDER BY file").unwrap().query_map([], |r| r.get(0)).unwrap().flatten().collect()
        };
        let arch = |id: &str| -> i64 {
            h.mem.query_row("SELECT archived FROM crystals WHERE id=?1", [id], |r| r.get(0)).unwrap()
        };
        // 预览：只清点，什么都不动。旧结晶＝分桶之前建的在册结晶，不看成员多少
        let d = crystal_legacy_archive(false, false, false).unwrap();
        assert_eq!((d["ok"].as_bool(), d["apply"].as_bool(), d["crystals"].as_u64(), d["files"].as_u64()),
            (Some(true), Some(false), Some(2), Some(2)), "{d}");
        assert_eq!((arch("big"), names_in(&inbox).len()), (0, 4), "预览不改归档位、不动文件");
        // 执行：在册的两颗都归档（成员少的也是旧分桶的产物），语料移到归档目录、检索块删除；
        // 早已归档的和别人的文件都不碰
        let a = crystal_legacy_archive(true, false, false).unwrap();
        assert_eq!((a["ok"].as_bool(), a["archived"].as_u64(), a["moved"].as_u64(), a["chunk_failed"].as_u64()),
            (Some(true), Some(2), Some(2), Some(0)), "{a}");
        assert_eq!((arch("big"), arch("small"), arch("gone")), (1, 1, 1));
        assert_eq!(names_in(&inbox), ["c-gone.md", "d-other.md"]);
        let dir = inbox.parent().unwrap().join("archive").join(a["batch"].as_str().unwrap());
        assert_eq!(names_in(&dir), ["a-big.md", "b-small.md"], "语料移走而不删，留作恢复");
        let left: Vec<String> = Connection::open(h.root.join("data/kernel.db")).unwrap()
            .prepare("SELECT file FROM chunks ORDER BY file").unwrap()
            .query_map([], |r| r.get(0)).unwrap().flatten().collect();
        assert_eq!(left, Vec::<String>::new(), "两颗旧结晶的检索块都删掉");
        assert_eq!(ledger(), Vec::<String>::new(), "ledger rows are dropped as well, so files moved back get re-chunked");
        // Stand in for batches archived before ledger cleanup existed: put the two rows back,
        // then restore.
        k.execute_batch("INSERT INTO ingest_ledger VALUES('a-big.md','s1','2026-12-01'),('b-small.md','s2','2026-12-01');").unwrap();
        assert_eq!(crystal_legacy_archive(true, false, false).unwrap()["archived"].as_u64(), Some(0), "没有可归档的了");
        // 恢复：结晶先回来；语料没全部移回不算恢复完，可以再调接着移
        std::fs::create_dir_all(inbox.join("b-small.md")).unwrap();          // 目标位置被占：模拟一个文件移不回来
        std::fs::write(inbox.join("b-small.md/占位"), "x").unwrap();
        let r = crystal_legacy_archive(false, true, false).unwrap();
        assert_eq!((r["ok"].as_bool(), r["restored"].as_u64(), r["files_moved_back"].as_u64(), r["move_failed"].as_u64(), r["complete"].as_bool()),
            (Some(true), Some(2), Some(1), Some(1), Some(false)), "{r}");
        assert_eq!((arch("big"), arch("small")), (0, 0), "结晶已回到未归档");
        assert_eq!(ledger(), ["b-small.md"], "the row of the file back in the inbox is dropped; the other one waits");
        std::fs::remove_dir_all(inbox.join("b-small.md")).unwrap();
        std::fs::remove_file(inbox.join("a-big.md")).unwrap();              // a-big 两边都不在了：算丢失，不再卡住恢复完
        // Second restore while the retrieval DB cannot be opened: the file still moves back,
        // its ledger row cannot be dropped, so the restore does not count as complete and the
        // record is not marked as restored.
        {
            let _u = KernelDbUnset;
            std::env::set_var("ST_KERNEL_DB", h.root.join("nodir").join("kernel.db"));
            let r = crystal_legacy_archive(false, true, false).unwrap();
            assert_eq!((r["restored"].as_u64(), r["files_moved_back"].as_u64(), r["files_lost"].as_u64(), r["ledger_failed"].as_u64(), r["complete"].as_bool()),
                (Some(0), Some(1), Some(1), Some(1), Some(false)), "{r}");
        }
        assert_eq!(names_in(&inbox), ["b-small.md", "c-gone.md", "d-other.md"]);
        assert_eq!(ledger(), ["b-small.md"], "the uncleaned row stays for the next call");
        // Third call with the DB reachable: the file is already in the inbox, so that branch
        // drops the row and the restore completes.
        let r = crystal_legacy_archive(false, true, false).unwrap();
        assert_eq!((r["restored"].as_u64(), r["files_moved_back"].as_u64(), r["move_failed"].as_u64(), r["files_lost"].as_u64(), r["ledger_failed"].as_u64(), r["complete"].as_bool()),
            (Some(0), Some(1), Some(0), Some(1), Some(0), Some(true)), "{r}");
        assert_eq!(ledger(), Vec::<String>::new(), "ledger rows of both files are gone: the next ingest re-chunks them");
        let restores: i64 = h.mem.query_row("SELECT count(*) FROM audit_log WHERE action='crystal_legacy_restore'", [], |r| r.get(0)).unwrap();
        assert_eq!(restores, 3, "三次有效的恢复各写一行审计");
        let done = crystal_legacy_archive(false, true, false).unwrap();
        assert_eq!((done["ok"].as_bool(), done["error"].as_str().is_some()), (Some(false), true), "恢复完的批次不能再恢复: {done}");
        let restores: i64 = h.mem.query_row("SELECT count(*) FROM audit_log WHERE action='crystal_legacy_restore'", [], |r| r.get(0)).unwrap();
        assert_eq!(restores, 3, "被拒绝的恢复不写审计");
        // Sweep the corpus of long-archived crystals: flags stay untouched and the sweep does
        // not occupy the "latest archive record", so restore is not misled by it.
        let s = crystal_legacy_archive(true, false, true).unwrap();
        assert_eq!((s["crystals"].as_u64(), s["moved"].as_u64()), (Some(1), Some(1)), "{s}");
        assert_eq!((arch("big"), arch("small"), arch("gone")), (0, 0, 1), "the sweep leaves the archived flags alone");
        assert_eq!(names_in(&inbox), ["b-small.md", "d-other.md"]);
    }

    /// When the retrieval DB cannot be opened, archiving and sweeping do nothing at all:
    /// no archived flag, no audit row, no file touched, and the error says why. Before this
    /// guard the files were still moved while the chunks stayed, leaving chunks without a
    /// source file and no visible reason for the caller.
    #[test]
    fn archive_and_sweep_do_nothing_when_kernel_db_unavailable() {
        let h = home("nokdb");
        h.mem.execute_batch(
            "INSERT INTO crystals(id,title,content,mem_ids,score,created_at,updated_at,archived) VALUES
             ('c1','legacy crystal still active','body','[\"a1\"]',7,'2026-11-01','2026-11-01',0),
             ('c2','archived long ago','body','[\"a2\"]',7,'2026-11-01','2026-11-01',1);").unwrap();
        let inbox = corpus_inbox_dir();
        let front = |cid: &str| format!("---\nsource: shutong\ntype: crystal\norigin: \"crystal:{cid}\"\n---\n\n# t\n\nbody\n");
        std::fs::write(inbox.join("a-c1.md"), front("c1")).unwrap();
        std::fs::write(inbox.join("b-c2.md"), front("c2")).unwrap();
        let audits = |action: &str| -> i64 {
            h.mem.query_row("SELECT count(*) FROM audit_log WHERE action=?1", [action], |r| r.get(0)).unwrap()
        };
        {
            let _u = KernelDbUnset;
            std::env::set_var("ST_KERNEL_DB", h.root.join("nodir").join("kernel.db"));
            assert!(kg_conn().is_err(), "precondition: the retrieval DB cannot be opened");
            let e = crystal_legacy_archive(true, false, false).unwrap_err();
            assert!(e.contains("retrieval DB unavailable"), "archive: {e}");
            let e = crystal_legacy_archive(true, false, true).unwrap_err();
            assert!(e.contains("retrieval DB unavailable"), "sweep: {e}");
            // The preview does not need the retrieval DB and keeps working.
            let d = crystal_legacy_archive(false, false, true).unwrap();
            assert_eq!((d["crystals"].as_u64(), d["files"].as_u64()), (Some(1), Some(1)), "{d}");
        }
        let arch: i64 = h.mem.query_row("SELECT archived FROM crystals WHERE id='c1'", [], |r| r.get(0)).unwrap();
        assert_eq!(arch, 0, "the crystal was not flagged as archived");
        assert_eq!((audits("crystal_legacy_archive"), audits("crystal_corpus_sweep")), (0, 0), "no audit row is written");
        assert_eq!(names_in(&inbox), ["a-c1.md", "b-c2.md"], "no file is touched");
        assert!(!inbox.parent().unwrap().join("archive").exists(), "no batch directory is created");
        // Once the DB is reachable again the same calls go through.
        let a = crystal_legacy_archive(true, false, false).unwrap();
        assert_eq!((a["archived"].as_u64(), a["moved"].as_u64()), (Some(1), Some(1)), "{a}");
        let s = crystal_legacy_archive(true, false, true).unwrap();
        assert_eq!((s["crystals"].as_u64(), s["moved"].as_u64(), s["skipped"].as_u64()), (Some(1), Some(1), Some(0)), "{s}");
        assert_eq!(names_in(&inbox), Vec::<String>::new());
    }

    /// Sweep the corpus of archived crystals: only `archived=1` crystals whose files are still
    /// in the inbox are touched. Active crystals, foreign files and unrelated chunks stay.
    /// The audit action is separate from archiving.
    #[test]
    fn sweep_archived_corpus_previews_applies_and_leaves_flags() {
        let h = home("sweep");
        h.mem.execute_batch(
            "INSERT INTO crystals(id,title,content,mem_ids,score,created_at,updated_at,archived) VALUES
             ('old1','archived long ago, one','old body','[\"a1\"]',7,'2026-11-01','2026-11-01',1),
             ('old2','archived long ago, two','old body','[\"a2\"]',7,'2026-11-02','2026-11-02',1),
             ('nofile','archived, corpus already gone','old body','[\"a3\"]',7,'2026-11-03','2026-11-03',1),
             ('live','active crystal','new body','[\"b1\",\"b2\",\"b3\"]',7,'2026-12-17','2026-12-17',0);").unwrap();
        let inbox = corpus_inbox_dir();
        let front = |cid: &str| format!("---\nsource: shutong\ntype: crystal\norigin: \"crystal:{cid}\"\n---\n\n# t\n\nbody\n");
        std::fs::write(inbox.join("o1-old1.md"), front("old1")).unwrap();
        std::fs::write(inbox.join("o2-old2.md"), front("old2")).unwrap();
        std::fs::write(inbox.join("l-live.md"), front("live")).unwrap();
        std::fs::write(inbox.join("n-other.md"), "no origin").unwrap();
        let k = Connection::open(h.root.join("data/kernel.db")).unwrap();
        k.execute_batch("INSERT INTO chunks(file,text) VALUES('o1-old1.md','a'),('o1-old1.md','b'),('o2-old2.md','c'),('l-live.md','d'),('n-other.md','e')").unwrap();
        // Ingest ledger with a row (content hash) for each of the four files. Dropping chunks
        // without the row would make the next ingest skip a file moved back into the inbox.
        k.execute_batch("CREATE TABLE ingest_ledger(file TEXT PRIMARY KEY, sig TEXT, updated_at TEXT);
            INSERT INTO ingest_ledger VALUES('o1-old1.md','s1','2026-11-01'),('o2-old2.md','s2','2026-11-02'),
            ('l-live.md','s3','2026-12-17'),('n-other.md','s4','2026-12-01');").unwrap();
        let ledger = |k: &Connection| -> Vec<String> {
            k.prepare("SELECT file FROM ingest_ledger ORDER BY file").unwrap().query_map([], |r| r.get(0)).unwrap().flatten().collect()
        };
        let arch = |id: &str| -> i64 {
            h.mem.query_row("SELECT archived FROM crystals WHERE id=?1", [id], |r| r.get(0)).unwrap()
        };
        let chunk_files = || -> Vec<String> {
            k.prepare("SELECT file FROM chunks ORDER BY file, text").unwrap().query_map([], |r| r.get(0)).unwrap().flatten().collect()
        };
        let audits = |action: &str| -> i64 {
            h.mem.query_row("SELECT count(*) FROM audit_log WHERE action=?1", [action], |r| r.get(0)).unwrap()
        };
        // Preview only counts: two of the four files belong to long-archived crystals; the
        // active crystal and the file without an origin do not count.
        let d = crystal_legacy_archive(false, false, true).unwrap();
        assert_eq!((d["ok"].as_bool(), d["apply"].as_bool(), d["crystals"].as_u64(), d["files"].as_u64()),
            (Some(true), Some(false), Some(2), Some(2)), "{d}");
        assert_eq!(d["items"][0]["id"], "old1", "{d}");
        assert_eq!((names_in(&inbox).len(), chunk_files().len(), ledger(&k).len()), (4, 5, 4),
            "the preview touches neither files, chunks nor ledger rows");
        // Run: the two files move to the archive directory and their three chunks and ledger
        // rows are dropped; the archived flags do not change.
        let a = crystal_legacy_archive(true, false, true).unwrap();
        assert_eq!((a["ok"].as_bool(), a["sweep_archived"].as_bool(), a["crystals"].as_u64(), a["moved"].as_u64(),
            a["move_failed"].as_u64(), a["chunk_failed"].as_u64(), a["chunks_deleted"].as_u64()),
            (Some(true), Some(true), Some(2), Some(2), Some(0), Some(0), Some(3)), "{a}");
        assert_eq!((arch("old1"), arch("old2"), arch("nofile"), arch("live")), (1, 1, 1, 0), "the sweep leaves the flags alone");
        assert_eq!(names_in(&inbox), ["l-live.md", "n-other.md"]);
        let dir = inbox.parent().unwrap().join("archive").join(a["batch"].as_str().unwrap());
        assert!(a["batch"].as_str().unwrap().starts_with("crystals-sweep-"), "batch id prefix: {a}");
        assert_eq!(names_in(&dir), ["o1-old1.md", "o2-old2.md"], "corpus files are moved, not deleted");
        assert_eq!(chunk_files(), ["l-live.md", "n-other.md"], "only the chunks of these two crystals are dropped");
        assert_eq!(ledger(&k), ["l-live.md", "n-other.md"], "their ledger rows are dropped as well");
        // Audit: one sweep row (crystal and file lists, batch id as target) and no archive
        // row, so restore does not pick up a new record.
        assert_eq!((audits("crystal_corpus_sweep"), audits("crystal_legacy_archive")), (1, 0));
        let (target, details): (String, String) = h.mem.query_row(
            "SELECT target_id, details FROM audit_log WHERE action='crystal_corpus_sweep'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        let v: serde_json::Value = serde_json::from_str(&details).unwrap();
        assert_eq!((target, v["ids"].clone(), v["files"].clone()),
            (a["batch"].as_str().unwrap().to_string(), serde_json::json!(["old1", "old2"]), serde_json::json!(["o1-old1.md", "o2-old2.md"])));
        let r = crystal_legacy_archive(false, true, false).unwrap();
        assert_eq!(r["ok"], false, "there is no archive record to restore: {r}");
        // A second run finds nothing to sweep and writes no audit row.
        let again = crystal_legacy_archive(true, false, true).unwrap();
        assert_eq!((again["crystals"].as_u64(), again["files"].as_u64(), again["chunks_deleted"].as_u64()), (Some(0), Some(0), Some(0)), "{again}");
        assert_eq!(audits("crystal_corpus_sweep"), 1, "an empty sweep writes no audit row");
        // restore and sweep_archived are mutually exclusive.
        assert!(crystal_legacy_archive(false, true, true).is_err());
        // Crystals of the latest unrestored archive record are skipped: files that failed to
        // move back then still sit in the inbox and belong to a restore; sweeping them would
        // make a later restore count them as lost.
        h.mem.execute_batch(
            "INSERT INTO crystals(id,title,content,mem_ids,score,created_at,updated_at,archived) VALUES
             ('stuck','archived, file never moved','old body','[\"a4\"]',7,'2026-11-04','2026-11-04',1);").unwrap();
        std::fs::write(inbox.join("s-stuck.md"), front("stuck")).unwrap();
        let d = crystal_legacy_archive(false, false, true).unwrap();
        assert_eq!((d["crystals"].as_u64(), d["skipped"].as_u64()), (Some(1), Some(0)), "no restorable record yet: counted as usual: {d}");
        // The latest unrestored archive record now contains it.
        h.mem.execute(
            "INSERT INTO audit_log(ts,user,action,target_id,details) VALUES('2026-12-18','crystal_t8','crystal_legacy_archive','crystals-legacy-t',?1)",
            [serde_json::json!({"ids": ["stuck"], "files": [], "tag": "legacy"}).to_string()]).unwrap();
        let d = crystal_legacy_archive(false, false, true).unwrap();
        assert_eq!((d["crystals"].as_u64(), d["skipped"].as_u64()), (Some(0), Some(1)), "in the restorable record: skipped by the preview: {d}");
        let a = crystal_legacy_archive(true, false, true).unwrap();
        assert_eq!((a["moved"].as_u64(), a["skipped"].as_u64()), (Some(0), Some(1)), "{a}");
        assert_eq!(names_in(&inbox), ["l-live.md", "n-other.md", "s-stuck.md"], "its corpus stays where it is");
        assert_eq!(audits("crystal_corpus_sweep"), 1, "nothing to sweep: no audit row");
    }

    /// 分桶落库之后出的结晶不算旧结晶：成员再多也不会被归档接口归掉
    #[test]
    fn legacy_archive_ignores_crystals_born_after_bucketing() {
        let h = home("cutoff");
        let big = serde_json::json!((0..200).map(|i| format!("b{i}")).collect::<Vec<_>>()).to_string();
        let future = chrono::Utc::now() + chrono::Duration::days(1);
        let future_ts = future.to_rfc3339();
        let future_day = future.format("%Y-%m-%d").to_string();
        h.mem.execute_batch(&format!(
            "INSERT INTO crystals(id,title,content,mem_ids,score,created_at,updated_at,archived) VALUES
             ('old','分桶前的大结晶','旧正文','{big}',7,'2026-12-01T00:00:00+00:00','2026-12-01',0),
             ('new','分桶后出的结晶','新正文','{big}',7,'{future_ts}','{future_day}',0);")).unwrap();
        let d = crystal_legacy_archive(false, false, false).unwrap();
        assert_eq!(d["crystals"], 2, "还没分桶时在册的全算: {d}");
        crystal_buckets_save(&h.mem, &[vec![1.0, 0.0]], &[1]).unwrap();
        let d = crystal_legacy_archive(false, false, false).unwrap();
        assert_eq!((d["crystals"].as_u64(), d["items"][0]["id"].as_str()), (Some(1), Some("old")), "{d}");
    }

    /// 向量按行清单对齐：顺序跟行走、全部归一化、表里没有的留空（交给现嵌）
    #[test]
    fn align_vectors_follows_rows_normalizes_and_leaves_gaps() {
        let rows: Vec<CrystalRow> = ["r1", "r2", "r3"].iter().enumerate()
            .map(|(i, id)| (id.to_string(), format!("t{i}"), "正文".into(), "2026-12-01".into(), "fact".into())).collect();
        let mut have = std::collections::HashMap::new();
        have.insert("r3".to_string(), vec![5.0, 0.0]);
        have.insert("r1".to_string(), vec![3.0, 4.0]);
        have.insert("不在清单里".to_string(), vec![1.0, 0.0]);
        let out = align_vectors(&rows, &mut have);
        assert_eq!(out, vec![vec![0.6, 0.8], vec![], vec![1.0, 0.0]], "跟输入行的顺序，归一化，缺的留空，多余的不要");
    }

    #[test]
    fn vectors_dim_rejects_empty_or_mixed() {
        assert_eq!(vectors_dim(&[vec![1.0, 0.0], vec![0.0, 1.0]]), Ok(2));
        assert_eq!(vectors_dim(&[]), Ok(0));
        assert!(vectors_dim(&[vec![1.0, 0.0], vec![]]).unwrap_err().contains("没有向量"), "空向量要报错：夜间会悄悄归进 0 号桶");
        assert!(vectors_dim(&[vec![1.0, 0.0], vec![1.0, 0.0, 0.0]]).unwrap_err().contains("维度不一致"), "维度不齐要报错");
    }

    /// 结晶输入的向量读镜像库：行序跟输入行走；镜像里缺的只能现嵌，夹具里没有模型就明确报错
    #[test]
    fn crystal_vectors_reads_the_mirror_in_row_order() {
        let h = home("vectors");
        let v = three_groups(6);
        let (rows, _) = seed(&h, &v);
        let k = Connection::open(h.root.join("data/kernel.db")).unwrap();
        k.execute_batch("CREATE TABLE memories(id TEXT PRIMARY KEY, status TEXT, type TEXT, vector BLOB)").unwrap();
        // 倒着插：证明输出顺序跟的是输入行，不是表里的物理顺序
        for i in (0..rows.len()).rev() {
            let raw: Vec<f32> = (0..4).map(|d| if d == i % 3 { 5.0 } else { 0.0 }).collect();
            k.execute("INSERT INTO memories VALUES(?1, 'active', 'fact', ?2)",
                rusqlite::params![rows[i].0, crate::obs::vec_to_blob(&raw)]).unwrap();
        }
        let (out, fresh) = crystal_vectors(&h.mem, &rows).unwrap();
        assert_eq!((out.len(), fresh), (rows.len(), 0), "镜像里都有：不用现嵌");
        for (i, x) in out.iter().enumerate() {
            assert_eq!(x.len(), 4);
            assert!((x[i % 3] - 1.0).abs() < 1e-6 && x.iter().sum::<f32>() == x[i % 3],
                "第 {i} 行拿到的是自己的向量，且已归一化: {x:?}");
        }
        // 抹掉一条的向量：缺的只能现嵌，夹具里没有模型 → 明确报错，不悄悄往下走
        let gone = rows[2].0.clone();
        k.execute("UPDATE memories SET vector=NULL WHERE id=?1", [&gone]).unwrap();
        let e = crystal_vectors(&h.mem, &rows).unwrap_err();
        assert!(e.contains("本地嵌入模型"), "{e}");
        // 镜像里有行但不是「活跃且已归类」：同样算缺
        k.execute("UPDATE memories SET vector=X'0000803F' WHERE id=?1", [&gone]).unwrap();
        k.execute("UPDATE memories SET status='superseded' WHERE id=?1", [&rows[3].0.clone()]).unwrap();
        assert!(crystal_vectors(&h.mem, &rows).unwrap_err().contains("本地嵌入模型"));
    }

    /// 这两条是主人的操作面（结晶是跨空间全局层），不得进身份 key 的放行名单
    #[test]
    fn exp_t8_routes_not_in_identity_whitelist() {
        use axum::http::Method;
        for path in ["/api/v2/crystals/buckets/rebuild", "/api/v2/crystals/legacy"] {
            assert!(!crate::auth::identity_api_allowed(&Method::POST, path), "{path} 不得对身份密钥开放");
        }
    }

    #[test]
    fn t32_kg_upsert_populates_and_preserves_valid_from() {
        let conn = Connection::open_in_memory().unwrap();
        kg_ensure_union_schema(&conn).unwrap();
        kg_upsert_relation(&conn, "svc_a", "svc_b", "DEPENDS_ON", "d1", "doc", 1.0, 1.0, "a.md");
        let vf1: String = conn.query_row(
            "SELECT valid_from FROM kg_relations WHERE a='svc_a' AND b='svc_b'", [], |r| r.get(0)
        ).unwrap();
        assert!(!vf1.is_empty(), "valid_from should be populated on insert");
        conn.execute("UPDATE kg_relations SET valid_from='2025-01-01T00:00:00Z' WHERE a='svc_a'", []).unwrap();
        kg_upsert_relation(&conn, "svc_a", "svc_b", "DEPENDS_ON", "d2", "doc", 2.0, 1.0, "a.md");
        let vf2: String = conn.query_row(
            "SELECT valid_from FROM kg_relations WHERE a='svc_a' AND b='svc_b'", [], |r| r.get(0)
        ).unwrap();
        assert_eq!(vf2, "2025-01-01T00:00:00Z", "valid_from must be preserved on re-extraction");
    }

    #[test]
    fn t23_compute_task_metrics_uses_kind_column() {
        let k = Connection::open_in_memory().unwrap();
        k.execute_batch(
            "CREATE TABLE query_log(id INTEGER PRIMARY KEY, ts TEXT, user TEXT, query TEXT, kind TEXT);
             INSERT INTO query_log VALUES
               (1, '2026-12-28T00:00:00Z', 'owner', 'flat index', 'memory'),
               (2, '2026-12-28T00:01:00Z', 'owner', 'Flat Index', 'memory'),
               (3, '2026-12-28T00:02:00Z', 'owner', 'flat index ', 'recall_evidence'),
               (4, '2026-12-28T00:03:00Z', 'owner', 'kg path', 'graph');",
        ).unwrap();
        let m = compute_task_metrics(&k);
        assert_eq!(m["total_queries"], 4);
        assert_eq!(m["repeated_query_clusters"], 1);
        assert_eq!(m["drilldown_ratio"], 0.5);

        k.execute_batch(
            "INSERT INTO query_log VALUES
               (5, '2026-12-28T00:04:00Z', 'owner', 'auth flow', 'context_pack'),
               (6, '2026-12-28T00:05:00Z', 'owner', 'auth-wiki', 'wiki_read'),
               (7, '2026-12-28T00:06:00Z', 'owner', 'mem_123', 'detail'),
               (8, '2026-12-28T00:07:00Z', 'owner', 'other', 'memory');",
        ).unwrap();
        let m2 = compute_task_metrics(&k);
        assert_eq!(m2["total_queries"], 8);
        assert_eq!(m2["repeated_query_clusters"], 1);
        // 5 drilldowns out of 8: recall_evidence, graph, context_pack, wiki_read, detail
        assert_eq!(m2["drilldown_ratio"], 0.625);
    }

    #[test]
    fn t61_auto_invalidate_conflicting_edges_preserves_history() {
        let conn = Connection::open_in_memory().unwrap();
        kg_ensure_union_schema(&conn).unwrap();
        kg_upsert_relation(&conn, "api", "node_a", "deployed_on", "old host", "doc", 1.0, 1.0, "a.md");
        let n = kg_auto_invalidate_conflicting_edges(&conn, "api", "node_b", "deployed_on", "b.md");
        assert_eq!(n, 1);
        kg_upsert_relation(&conn, "api", "node_b", "deployed_on", "new host", "doc", 1.0, 1.0, "b.md");

        let (inv_at, inv_by): (String, String) = conn.query_row(
            "SELECT invalid_at, invalidated_by FROM kg_relations WHERE a='api' AND b='node_a'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert!(!inv_at.is_empty(), "old edge must be stamped invalid_at, never deleted");
        assert!(inv_by.contains("superseded_by:api->node_b:deployed_on"), "{inv_by}");

        let new_inv: String = conn.query_row(
            "SELECT invalid_at FROM kg_relations WHERE a='api' AND b='node_b'",
            [],
            |r| r.get(0),
        ).unwrap();
        assert!(new_inv.is_empty(), "new edge must stay active");
    }

    #[test]
    fn i2_1_derive_flag_reason_code_handles_legacy_and_new_reasons() {
        let (code, params) = derive_flag_reason_code(
            "duplicate",
            "疑似重复（相似度 0.91）——请人工确认后合并/替代",
        );
        assert_eq!(code, "near_duplicate");
        assert_eq!(params["sim"], serde_json::json!(0.91));

        let (code, params) = derive_flag_reason_code("duplicate", "near duplicate (sim=0.94)");
        assert_eq!(code, "near_duplicate");
        assert_eq!(params["sim"], serde_json::json!(0.94));

        let (code, params) = derive_flag_reason_code("duplicate", "疑似重复");
        assert_eq!(code, "near_duplicate");
        assert_eq!(params, serde_json::json!({}));

        assert_eq!(
            derive_flag_reason_code("contradiction", "两条记忆存在冲突"),
            ("contradiction", serde_json::json!({}))
        );
        assert_eq!(
            derive_flag_reason_code("expired", "已过期"),
            ("expired", serde_json::json!({}))
        );
        assert_eq!(
            derive_flag_reason_code("unverified", "unverified claim"),
            ("unverified", serde_json::json!({}))
        );
        assert_eq!(
            derive_flag_reason_code("entity_canon", "entity_canon: 「A」→「B」"),
            ("entity_canon", serde_json::json!({}))
        );
        assert_eq!(
            derive_flag_reason_code("impact", "impacted by source update"),
            ("impact", serde_json::json!({}))
        );
        assert_eq!(
            derive_flag_reason_code("stale", "旧结论"),
            ("generic", serde_json::json!({}))
        );
    }
}
