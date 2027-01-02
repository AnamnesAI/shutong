//! 结构拆分（大文件治理）：自 retrieval.rs 按域迁出——纯结构搬移零行为变化
//!
use crate::*;
use rusqlite::Connection;
// ═══ ：联想式检索——related 四源 + memories 混合检索 ═══

/// intel_enabled 的默认值正确版：config 未保存时回落 INTEL 表默认值
/// （存量 intel_enabled 缺省 unwrap_or(false)，与 INTEL 默认表不一致——观察项，存量行为不动）
pub(crate) fn intel_on(key: &str) -> bool {
    let saved = read_config()["intelligence"].clone();
    let val = |k: &str| saved.get(k).and_then(|v| v.as_bool())
        .unwrap_or_else(|| INTEL.iter().find(|(n, _, _, _)| *n == k)
            .map(|(_, d, _, _)| *d).unwrap_or(false));
    if key != "background_intelligence" && !val("background_intelligence") { return false; }
    val(key)
}

// ═══ 检索空间授权栈（与 RequestParamsGuard 同 thread_local 模式）═══
// search 入口压入身份授权空间（None=全权：loopback/Cli/Session），related 四源与
// adjacent_chunks 装配时读取挂谓词——堵住联想面跨空间泄露（跨空间
// active links 会经 related 带出他空间 title/uri）。
thread_local! {
    static SEARCH_SPACE_SCOPE: std::cell::RefCell<Option<Vec<String>>>
        = const { std::cell::RefCell::new(None) };
}
pub(crate) struct SearchSpaceGuard;
impl Drop for SearchSpaceGuard {
    fn drop(&mut self) { SEARCH_SPACE_SCOPE.with(|c| *c.borrow_mut() = None); }
}
/// 压入授权空间（None/空切片=全权不收口）；返回守卫，Drop 时清理（防池线程污染）
pub(crate) fn search_spaces_enter(spaces: Option<&[String]>) -> SearchSpaceGuard {
    SEARCH_SPACE_SCOPE.with(|c| *c.borrow_mut() = spaces.map(|s| s.to_vec()));
    SearchSpaceGuard
}
/// 共享空间 id 集（ 修复·评审1）：spaces.sharing='shared' 且未归档——并入授权 IN 列表，
/// 口径对齐 effective_read_spaces/space_sharing（memory.db 真相源；kernel.db 亦有 spaces 表）。
/// 旧实现的 `OR COALESCE(space_sharing,'')='shared'` 引用不存在的 memories.space_sharing 列
/// （memory.db 无此列）→ SQL prepare 报错被吞 → 身份域下联想四源全部
/// 静默清空。查询失败（无 spaces 表/sharing 列、连接不可用）→ 空集降级，只用授权 IN 列表。
fn shared_space_ids(conn: &Connection) -> Vec<String> {
    conn.prepare("SELECT id FROM spaces WHERE sharing='shared' AND COALESCE(archived,0)=0")
        .and_then(|mut st| st.query_map([], |r| r.get::<_, String>(0))
            .map(|it| it.filter_map(row_ok).collect()))
        .unwrap_or_default()
}

/// 空间谓词片段（拼接进 WHERE）：memories 侧 shared 记忆例外放行——shared_ok 时把共享
/// 空间 id 并入 IN 列表（不引用 memories.space_sharing 列）；chunks 侧无 sharing 概念
/// 严格同空间。空间名来自内部身份配置，单引号仍做逃逸。
pub(crate) fn spaces_pred(conn: &Connection, col: &str, shared_ok: bool) -> String {
    let cur = SEARCH_SPACE_SCOPE.with(|c| c.borrow().clone());
    match cur {
        None => String::new(),
        Some(list) if list.is_empty() => " AND 1=0".to_string(),
        Some(list) => {
            let mut q: Vec<String> = list.iter().map(|s| format!("'{}'", s.replace('\'', "''"))).collect();
            if shared_ok {
                for sid in shared_space_ids(conn) {
                    let quoted = format!("'{}'", sid.replace('\'', "''"));
                    if !q.contains(&quoted) { q.push(quoted); }
                }
            }
            format!(" AND COALESCE({col},'default') IN ({})", q.join(","))
        }
    }
}

/// 相邻块联想：同文件内按 id 距离最近的两块（ingest 顺序即 id 序）
pub(crate) fn adjacent_chunks(conn: &Connection, file: &str, id: i64) -> Vec<serde_json::Value> {
    let rows: Vec<(i64, String, String)> = conn.prepare(
            &format!("SELECT id, section, text FROM chunks WHERE file=?1 AND id!=?2{} ORDER BY ABS(id-?2) LIMIT 2",
                spaces_pred(conn, "space_id", false)))
        .and_then(|mut st| st.query_map(rusqlite::params![file, id], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        }).map(|it| it.filter_map(row_ok).collect()))
        .unwrap_or_default();
    rows.into_iter().map(|(cid, section, text)| serde_json::json!({
        "chunk_id": cid, "title": section,
        "relation": format!("adjacent:{section}"), "reason": "同一文件相邻块",
        "snippet": text.chars().take(80).collect::<String>(),
    })).collect()
}

/// 联想四源核心（可测纯库版）：links(active 双向) → EVOLVES 版本链 → 结晶同伴 → 共现实体。
/// 每条 {uri,title,relation,reason}；uri 去重、总数 ≤3。chunk/记忆 id 语义由调用方保证。
pub(crate) fn related_for_memory_with(mconn: &Connection, kconn: &Connection, id: &str,
                           evolves_on: bool, kg_on: bool) -> Vec<serde_json::Value> {
    let mut out: Vec<serde_json::Value> = vec![];
    // ① links（memory.db，双向，仅 active）
    let links: Vec<(String, String)> = mconn.prepare(
            "SELECT dst, relation FROM links WHERE src=?1 AND status='active' \
             UNION SELECT src, relation FROM links WHERE dst=?1 AND status='active' LIMIT 4")
        .and_then(|mut st| st.query_map([id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        }).map(|it| it.filter_map(row_ok).collect()))
        .unwrap_or_default();
    // 共享空间 id 自 mconn（memory.db 真相源）并入；谓词串同样作用于 kconn 镜像查询
    // （space_id 是跨库一致的全局标识，IN 列表字面值两库通用）
    let pred_mem = spaces_pred(mconn, "space_id", true);
    for (other, rel) in links {
        if out.len() >= 3 { break; }
        // 空间外的链端不联想（query 无行=skip，与 unwrap_or_default 的空 title 区分）
        let title = match mconn.query_row(
            &format!("SELECT COALESCE(title,'') FROM memories WHERE id=?{pred_mem}"), [&other],
            |r| r.get::<_, String>(0)) { Ok(t) => t, Err(_) => continue };
        out.push(serde_json::json!({"uri": format!("mem://memory/{other}"), "title": title,
            "relation": format!("links:{rel}"), "reason": format!("记忆连接（{rel}）")}));
    }
    // ② EVOLVES 版本链（T1 方向统一：被弃行.supersedes=保留行，old→new）：
    // 被弃行的指针目标=「取代本记忆的新版本」（后继）；supersedes=本记忆 的被弃行=「被本记忆
    // 取代的旧版本」（前驱）。方向感知（同 load_latest_map 口径）：现行行携带指针=存量
    // new→old 编码——读法反转（目标是前驱、带指针指向本记忆的现行行是后继），防标签互换。
    // 「非最新版」判定须 CAST 成文本比较——运行库 is_latest 是 TEXT 列（存量 '0' 为
    // 文本），原写法 COALESCE(is_latest,1)=0 永不相等（与过时结晶误判同根，见 adjudicate.rs）
    if evolves_on && out.len() < 3 {
        let (own_sup, dropped_self): (String, bool) = mconn.query_row(
            &format!("SELECT COALESCE(supersedes,''), \
                    CAST(COALESCE(is_latest,1) AS TEXT)='0' OR COALESCE(status,'active')='superseded' \
             FROM memories WHERE id=?{pred_mem}"), [id],
            |r| Ok((r.get(0)?, r.get::<_, i64>(1)? != 0))).unwrap_or_default();
        if !own_sup.is_empty() && out.len() < 3 {
            // T1 补口：指针目标标题查询同样挂空间谓词（与本函数 links/sibs/
            // crystals 各处一致）——目标行不在授权空间时跳过该 evolves 项，
            // 不得 unwrap_or_default 带出跨空间 title（query 无行=skip）
            if let Ok(title) = mconn.query_row(
                &format!("SELECT COALESCE(title,'') FROM memories WHERE id=?{pred_mem}"), [&own_sup],
                |r| r.get::<_, String>(0)) {
                if dropped_self {
                    out.push(serde_json::json!({"uri": format!("mem://memory/{own_sup}"), "title": title,
                        "relation": "evolves:next", "reason": "取代本记忆的新版本（现行）"}));
                } else {
                    out.push(serde_json::json!({"uri": format!("mem://memory/{own_sup}"), "title": title,
                        "relation": "evolves:prev", "reason": "被本记忆取代的旧版本（现行行存量指针）"}));
                }
            }
        }
        let sibs: Vec<(String, String, bool)> = mconn.prepare(
                &format!("SELECT id, COALESCE(title,''), \
                        CAST(COALESCE(is_latest,1) AS TEXT)='0' OR COALESCE(status,'active')='superseded' \
                 FROM memories WHERE supersedes=?1 AND status!='archived'{pred_mem} LIMIT 2"))
            .and_then(|mut st| st.query_map([id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)? != 0))
            }).map(|it| it.filter_map(row_ok).collect()))
            .unwrap_or_default();
        for (nid, ntitle, dropped) in sibs {
            if out.len() >= 3 { break; }
            if dropped {
                out.push(serde_json::json!({"uri": format!("mem://memory/{nid}"), "title": ntitle,
                    "relation": "evolves:prev", "reason": "被本记忆取代的旧版本"}));
            } else {
                out.push(serde_json::json!({"uri": format!("mem://memory/{nid}"), "title": ntitle,
                    "relation": "evolves:next", "reason": "取代本记忆的新版本（现行行存量指针）"}));
            }
        }
    }
    // ③ 结晶同伴（crystals.mem_ids 为 JSON 数组字符串；结晶表量小全扫）
    if out.len() < 3 {
        let crows: Vec<(String, String, String)> = mconn.prepare(
                "SELECT id, title, COALESCE(mem_ids,'[]') FROM crystals WHERE COALESCE(archived,0)=0")
            .and_then(|mut st| st.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
            }).map(|it| it.filter_map(row_ok).collect()))
            .unwrap_or_default();
        for (cid, ctitle, mems) in crows {
            if out.len() >= 3 { break; }
            let Ok(ids) = serde_json::from_str::<Vec<String>>(&mems) else { continue };
            if !ids.iter().any(|x| x == id) { continue; }
            for other in ids.iter().filter(|x| *x != id) {
                if out.len() >= 3 { break; }
                let title = match mconn.query_row(
                    &format!("SELECT COALESCE(title,'') FROM memories WHERE id=?{pred_mem}"), [other],
                    |r| r.get::<_, String>(0)) { Ok(t) => t, Err(_) => continue };
                out.push(serde_json::json!({"uri": format!("mem://memory/{other}"), "title": title,
                    "relation": format!("crystal:{cid}"), "reason": format!("同结晶：{ctitle}")}));
            }
        }
    }
    // ④ 共现实体：content 提及实体 → kg_relations 邻居实体 → 邻居名反查一条最高分记忆
    // （正文读真相源 mconn——镜像可能滞后；实体/关系读 kconn 检索面镜像）
    if kg_on && out.len() < 3 {
        let content: String = mconn.query_row(
            "SELECT COALESCE(content,'') FROM memories WHERE id=?", [id], |r| r.get(0))
            .unwrap_or_default();
        if !content.is_empty() {
            let ents: Vec<String> = kconn.prepare(
                    "SELECT name FROM entities WHERE instr(?1, name)>0 ORDER BY count DESC LIMIT 3")
                .and_then(|mut st| st.query_map([&content], |r| r.get::<_, String>(0))
                    .map(|it| it.filter_map(row_ok).collect()))
                .unwrap_or_default();
            'ents: for ent in ents {
                let nbrs: Vec<String> = kconn.prepare(
                        "SELECT CASE WHEN a=?1 THEN b ELSE a END FROM kg_relations \
                         WHERE (a=?1 OR b=?1) ORDER BY COALESCE(weight,0) DESC LIMIT 3")
                    .and_then(|mut st| st.query_map([&ent], |r| r.get::<_, String>(0))
                        .map(|it| it.filter_map(row_ok).collect()))
                    .unwrap_or_default();
                for nb in nbrs {
                    if out.len() >= 3 { break 'ents; }
                    if nb == ent { continue; }
                    let hits: Vec<(String, String)> = kconn.prepare(
                            &format!("SELECT id, COALESCE(title,'') FROM memories WHERE status='active' \
                             AND id!=?2 AND instr(content, ?1)>0{pred_mem} ORDER BY importance DESC LIMIT 1"))
                        .and_then(|mut st| st.query_map(rusqlite::params![nb, id], |r| {
                            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                        }).map(|it| it.filter_map(row_ok).collect()))
                        .unwrap_or_default();
                    for (mid, mtitle) in hits {
                        if out.len() >= 3 { break 'ents; }
                        out.push(serde_json::json!({"uri": format!("mem://memory/{mid}"),
                            "title": mtitle, "relation": "coentity",
                            "reason": format!("共享实体 {ent}→{nb}")}));
                    }
                }
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    out.retain(|j| seen.insert(j["uri"].as_str().unwrap_or("").to_string()));
    out.truncate(3);
    out
}

/// 时间意图解析 → (from, to) ISO 日期窗（含端点）；无时间词 None
pub(crate) fn parse_time_intent(q: &str) -> Option<(String, String)> {
    use chrono::Datelike;
    let today = chrono::Local::now().date_naive();
    let fmt = |d: chrono::NaiveDate| d.format("%Y-%m-%d").to_string();
    let dsl = |n: i64| fmt(today - chrono::Duration::days(n));
    let de = |n: i64| dsl(n);
    let qs = q.to_string();
    // YYYY-MM-DD / YYYY-MM 绝对时间优先。
    // 修复：非法绝对日期不再 `?` 提前返回吞掉整函数
    // 跳过该分支继续尝试后续相对词（上周/近N天…），无任何时间词命中才 None
    let re_ymd = regex::Regex::new(r"(20\d{2})-(\d{1,2})-(\d{1,2})").ok()?;
    if let Some(c) = re_ymd.captures(&qs) {
        if let (Ok(y), Ok(m), Ok(d)) = (c[1].parse::<i32>(), c[2].parse::<u32>(), c[3].parse::<u32>()) {
            if let Some(day) = chrono::NaiveDate::from_ymd_opt(y, m, d) {
                return Some((fmt(day), fmt(day)));
            }
        }
    }
    let re_ym = regex::Regex::new(r"(20\d{2})-(\d{1,2})月?").ok()?;
    if let Some(c) = re_ym.captures(&qs) {
        if let (Ok(y), Ok(m)) = (c[1].parse::<i32>(), c[2].parse::<u32>()) {
            if let Some(first) = chrono::NaiveDate::from_ymd_opt(y, m, 1) {
                let last = if m == 12 {
                    chrono::NaiveDate::from_ymd_opt(y, 12, 31)
                } else {
                    chrono::NaiveDate::from_ymd_opt(y, m + 1, 1).map(|d| d - chrono::Duration::days(1))
                };
                if let Some(last) = last {
                    return Some((fmt(first), fmt(last)));
                }
            }
        }
    }
    let re_ndays = regex::Regex::new(r"(?:近|最近|过去)(\d{1,3})\s*天").ok()?;
    if let Some(c) = re_ndays.captures(&qs) {
        let n: i64 = c[1].parse().ok()?;
        return Some((de(n), fmt(today)));
    }
    if qs.contains("上周") || qs.contains("上週") { return Some((de(13), de(7))); }
    if qs.contains("本周") || qs.contains("这一周") { return Some((de(7), fmt(today))); }
    if qs.contains("上月") || qs.contains("上个月") {
        let first_this = chrono::NaiveDate::from_ymd_opt(today.year(), today.month(), 1)?;
        let last_prev = first_this - chrono::Duration::days(1);
        let first_prev = if today.month() == 1 {
            chrono::NaiveDate::from_ymd_opt(today.year() - 1, 12, 1)?
        } else {
            chrono::NaiveDate::from_ymd_opt(today.year(), today.month() - 1, 1)?
        };
        return Some((fmt(first_prev), fmt(last_prev)));
    }
    if qs.contains("最近") || qs.contains("近期") { return Some((de(30), fmt(today))); }
    if qs.contains("今天") || qs.contains("今日") { return Some((fmt(today), fmt(today))); }
    if qs.contains("昨天") || qs.contains("昨日") { return Some((de(1), de(1))); }
    if qs.contains("去年") {
        let y = today.year() - 1;
        return Some((format!("{y}-01-01"), format!("{y}-12-31")));
    }
    None
}

/// T1 双窗统一：deep 预过滤窗口解析——中文时间词优先 timewin 的
/// parse_chinese_time_window（与语料道 H7 车道同口径：上周=日历周、上月=自然月），
/// 消除同一时间词「记忆道滚动 7 天 vs 语料道日历周」的分裂窗；H7 未覆盖的阿拉伯数字
/// 绝对日期回落 parse_time_intent。纯函数可测（today 注入）。
pub(crate) fn deep_prefilter_window(query: &str, today: chrono::NaiveDate) -> Option<(String, String)> {
    parse_chinese_time_window(query, today).map(|(s, e, _)| (s, e))
        .or_else(|| parse_time_intent(query))
}

/// HyDE 路（假设性答案向量对每行的余弦；LLM 不可用时调用方跳过本路）
pub(crate) fn hyde_lane(hyde_vec: &[f32], rows: &[MemHitRow]) -> ExtraLane {
    ExtraLane { name: "hyde", weight: 0.3,
        scores: rows.iter().map(|r| cosine(hyde_vec, &r.vector) as f64).collect() }
}

/// 报告句级拆分——跳过代码围栏与 markdown 结构行，按 。；;!?!?\n 切，≥6 字才算句
pub(crate) fn split_sentences(text: &str) -> Vec<String> {
    const BOUND: &[char] = &['。', '；', ';', '！', '！', '？', '?', '\n'];
    let mut out: Vec<String> = vec![];
    let mut in_fence = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") { in_fence = !in_fence; continue; }
        if in_fence { continue; }
        let t = line.trim();
        if t.starts_with('#') || t.starts_with('|') || t.starts_with("> ") || t.starts_with("---") {
            continue;
        }
        let mut cur = String::new();
        for c in t.chars() {
            cur.push(c);
            if BOUND.contains(&c) {
                let s = cur.trim().trim_end_matches(BOUND).trim().to_string();
                if s.chars().count() >= 6 && !out.last().map(|p| p == &s).unwrap_or(false) {
                    out.push(s);
                }
                cur.clear();
            }
        }
        let s = cur.trim();
        if s.chars().count() >= 6 { out.push(s.to_string()); }
    }
    out
}

/// 单句证据行（判定输入）
pub(crate) struct ClaimEv {
    pub(crate) cosine: f32,
    pub(crate) superseded: bool,   // T1：latest 映射≠自身（被弃行/幽灵指针载体），见 claims_superseded
    pub(crate) valid_to_past: bool, // valid_to 非空且已过今日
    pub(crate) claim_status: String,
    pub(crate) challenged: bool,    // 存在 challenges/contradicts 边（含空 status 的存量边）
    pub(crate) newer_linked: Option<String>, // 存在更新的活跃关联记忆（知识在演化，句子可能引旧表述）
}

/// claims_check 取代判定（纯函数可测）——latest 映射里被弃行（含幽灵指针载体）≠自身。
/// 旧实现的 `|| !supersedes.is_empty` 在写路径方向（被弃行.supersedes=保留行）下会把
/// 带指针的现行保留版误裁 SUPERSEDED（其指针恰是取代关系的合法编码），废除之：
/// 正向被弃边与幽灵指针均已体现在 latest 映射里。
pub(crate) fn claims_superseded(latest: &std::collections::HashMap<String, String>, id: &str) -> bool {
    latest.get(id).map(|l| l != id).unwrap_or(false)
}

/// 句级裁定（纯函数，ev 须已按 cosine 降序——ev[0]=最相关证据）。
/// SUPERSEDED > CONTESTED > OK；相关度不足 → UNSUPPORTED
pub(crate) fn claim_verdict(ev: &[ClaimEv]) -> (&'static str, String) {
    const MIN_COSINE: f32 = 0.5;
    let Some(top) = ev.first() else {
        return ("UNSUPPORTED", "库内无既有记忆命中".to_string());
    };
    if top.cosine < MIN_COSINE {
        return ("UNSUPPORTED", format!("最高相关度 {:.2} 低于 {:.2}", top.cosine, MIN_COSINE));
    }
    if top.superseded || top.valid_to_past {
        return ("SUPERSEDED", "最相关记忆已被取代或已过有效期——句子引用了过期知识".to_string());
    }
    // 「已修仍误报」异常场景：知识对用 confirms/challenges 等软关系连接、无 supersedes 链——
    // 只要最相关记忆存在更新的活跃关联版本，即视为引用旧表述
    if let Some(nl) = &top.newer_linked {
        return ("SUPERSEDED", format!("存在更新的关联记忆：{nl}——句子可能引用旧表述"));
    }
    let weak = ev.iter().any(|e| matches!(e.claim_status.as_str(), "proposed" | "explored" | "planned"));
    if weak || ev.iter().any(|e| e.challenged) {
        return ("CONTESTED", "证据链中存在弱主张（proposed/explored/planned）或被挑战的争议边".to_string());
    }
    ("OK", format!("由 {} 条既有记忆支撑", ev.len()))
}

/// PageRank 幂迭代（无向简化：kg_relations 的 a,b 作双向边；孤点不入图不炸）
pub(crate) fn pagerank(edges: &[(String, String)], damping: f64, iters: usize) -> std::collections::HashMap<String, f64> {
    let mut nodes: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut adj: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
    for (a, b) in edges {
        if a == b { continue; }
        nodes.insert(a.clone());
        nodes.insert(b.clone());
        adj.entry(a.clone()).or_default().push(b.clone());
        adj.entry(b.clone()).or_default().push(a.clone());
    }
    let n = nodes.len();
    let mut rank: std::collections::HashMap<String, f64> =
        nodes.iter().map(|x| (x.clone(), 1.0 / n as f64)).collect();
    if n == 0 { return rank; }
    let names: Vec<String> = nodes.iter().cloned().collect();
    for _ in 0..iters {
        let mut next: std::collections::HashMap<String, f64> =
            names.iter().map(|x| (x.clone(), (1.0 - damping) / n as f64)).collect();
        for name in &names {
            let Some(nbrs) = adj.get(name) else { continue };
            if nbrs.is_empty() { continue; }
            let share = damping * rank[name] / nbrs.len() as f64;
            for nb in nbrs { *next.entry(nb.clone()).or_insert(0.0) += share; }
        }
        // 收敛判定（20 轮内 delta 足够小可提前结束）
        let delta: f64 = names.iter().map(|x| (next[x] - rank[x]).abs()).sum();
        rank = next;
        if delta < 1e-6 { break; }
    }
    rank
}

/// 从 entities.db kg_relations 读有效边并回写 pagerank 列（社区检测后联动）
pub(crate) fn refresh_pagerank() -> Result<usize, String> {
    let mut conn = kg_conn()?;
    // 加列守卫（真相源）
    let has: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('kg_entities') WHERE name='pagerank'",
        [], |r| r.get(0)).map_err(|e| e.to_string())?;
    if has == 0 {
        conn.execute_batch("ALTER TABLE kg_entities ADD COLUMN pagerank REAL DEFAULT 0;")
            .map_err(|e| e.to_string())?;
    }
    let edges: Vec<(String, String)> = {
        let mut st = conn.prepare(
            "SELECT a, b FROM kg_relations WHERE COALESCE(invalid_at,'')='' ").map_err(|e| e.to_string())?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(|e| e.to_string())?;
        rows.filter_map(row_ok).collect()
    };
    let rank = pagerank(&edges, 0.85, 20);
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    let mut updated = 0usize;
    {
        let mut st = tx.prepare("UPDATE kg_entities SET pagerank=?1 WHERE name=?2").map_err(|e| e.to_string())?;
        for (name, pr) in &rank {
            updated += st.execute(rusqlite::params![pr, name]).map_err(|e| e.to_string())?;
        }
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(updated)
}

/// links relation 名标准化——小写、`-`/空格归一为 `_`、同义词收敛到八规范名+supersedes
pub(crate) fn normalize_relation(s: &str) -> String {
    let t: String = s.trim().to_lowercase()
        .chars().map(|c| if c == '-' || c == ' ' { '_' } else { c }).collect();
    match t.as_str() {
        "same_topic" | "related" | "related_to" | "same_as" | "同主题" => "same_topic".into(),
        "supports" | "support" | "supported_by" | "支持" => "supports".into(),
        "contradicts" | "contradicted_by" | "challenges" | "challenged_by" | "矛盾" => "challenges".into(),
        "depends_on" | "depends" | "requires" | "依赖" => "depends_on".into(),
        "generalizes" | "generalization" => "generalizes".into(),
        "example_of" | "example" | "examples_of" => "example_of".into(),
        "enriches" | "enriched_by" | "enrich" => "enriches".into(),
        "confirms" | "confirmed_by" | "confirm" => "confirms".into(),
        "supersedes" | "superseded_by" | "replaces" => "supersedes".into(),
        other => other.to_string(),
    }
}

/// asserted 确认必须带一句话依据（接地留痕）；其他状态不要求
pub(crate) fn check_grounding(status: &str, grounding: &str) -> Result<String, String> {
    const CLAIMS: &[&str] = &["asserted", "corroborated", "explored", "proposed", "planned", "unverified"];
    if !CLAIMS.contains(&status) {
        return Err(format!("status 须为 {}", CLAIMS.join("/")));
    }
    let g = grounding.trim();
    if status == "asserted" && g.is_empty() {
        return Err("asserted 需一句话依据（grounding）：凭什么确认这条为真？".to_string());
    }
    Ok(g.chars().take(500).collect())
}

/// 联想四源（生产版：evolves/kg 源受后台智能开关约束）
pub(crate) fn related_for_memory(mconn: &Connection, kconn: &Connection, id: &str) -> Vec<serde_json::Value> {
    related_for_memory_with(mconn, kconn, id,
        intel_on("evolves_detection"), intel_on("kg_extraction"))
}

pub(crate) struct MemHitRow {
    pub(crate) id: String, pub(crate) title: String, pub(crate) content: String, pub(crate) mtype: String,
    pub(crate) importance: f64, pub(crate) labels: String, pub(crate) vector: Vec<f32>,
}

/// kernel.db memories 镜像加载（12 列 schema：id/title/content/type/importance/labels/status/vector/origin/space_id/rev/source_ref）
pub(crate) fn load_mem_rows(conn: &Connection, space: Option<&str>) -> Vec<MemHitRow> {
    let sql = "SELECT id,title,content,type,importance,labels,vector FROM memories WHERE status='active'";
    let map = |r: &rusqlite::Row| -> rusqlite::Result<MemHitRow> {
        Ok(MemHitRow {
            id: r.get(0)?, title: r.get(1)?, content: r.get(2)?, mtype: r.get(3)?,
            importance: r.get(4)?, labels: r.get(5)?, vector: blob_to_vec(&r.get::<_, Vec<u8>>(6)?),
        })
    };
    match space {
        Some(sp) => conn.prepare(&format!("{sql} AND space_id=?1"))
            .and_then(|mut st| st.query_map([sp], map).map(|it| it.filter_map(row_ok).collect()))
            .unwrap_or_default(),
        None => conn.prepare(sql)
            .and_then(|mut st| st.query_map([], map).map(|it| it.filter_map(row_ok).collect()))
            .unwrap_or_default(),
    }
}

/// BM25（Okapi，固定 k1=1.5 b=0.75——rank_bm25 缺省档）——输入已分词文档与查询，返回每文档得分。
/// L2：本函数与 do_hybrid/bm25 主路**非**同式——主路 k1 自
/// 起定版 1.2 且经 HybridParams.bm25_k1 可调（b=0.75 同）；本函数是 memories 镜像
/// 检索路（ 系）的独立常量实现，保留 1.5 为该路行为锚——两路分值不可直接对拍。
pub(crate) fn bm25_scores(docs: &[Vec<String>], q: &[String]) -> Vec<f64> {
    let n_docs = docs.len() as f64;
    if n_docs == 0.0 { return vec![]; }
    let avgdl = docs.iter().map(|d| d.len() as f64).sum::<f64>() / n_docs;
    let mut df: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for d in docs {
        let mut seen = std::collections::HashSet::new();
        for t in d { seen.insert(t.as_str()); }
        for t in seen { *df.entry(t).or_insert(0) += 1; }
    }
    docs.iter().map(|d| {
        let mut s = 0.0;
        for qt in q {
            let df_t = *df.get(qt.as_str()).unwrap_or(&0) as f64;
            if df_t == 0.0 { continue; }
            let idf = ((n_docs - df_t + 0.5) / (df_t + 0.5) + 1.0).ln();
            let tf = d.iter().filter(|t| *t == qt).count() as f64;
            s += idf * tf * 2.5 / (tf + 1.5 * (1.0 - 0.75 + 0.75 * d.len() as f64 / avgdl));
        }
        s
    }).collect()
}

/// memories 混合排序（可测纯函数）：向量 0.4 + BM25 0.6 双路 RRF（RRF_K=60、LANE_K=20
/// 固定常量——与 do_hybrid 的 HybridParams 缺省值同数值、不同通道；主路显式调参时两路分叉，
/// bm25 侧 k1 亦非同式：本路 1.5 常量 vs 主路定版 1.2，见 bm25_scores 头注 L2）
#[allow(dead_code)] // 仅供测试或独立二进制使用。
pub(crate) fn memory_hybrid_rank(qv: &[f32], q_tokens: &[String],
                      rows: &[MemHitRow]) -> Vec<(usize, f64, &'static str)> {
    memory_hybrid_rank_full(qv, q_tokens, rows, &[])
        .into_iter().map(|p| (p.idx, p.score, p.lane)).collect()
}

/// 扩展路定义：调用方算好每行得分（SQL 侧），rank 只管归一排序融合
pub(crate) struct ExtraLane {
    pub(crate) name: &'static str,
    pub(crate) weight: f64,
    pub(crate) scores: Vec<f64>, // 与 rows 等长；0=不沾
}

/// 单条命中：行索引 + 总分 + 首命中路 + 各路得分明细（breakdown 数据基础）
#[derive(Clone, Debug)]
pub(crate) struct MemPick {
    pub(crate) idx: usize,
    pub(crate) score: f64,
    pub(crate) lane: &'static str,
    pub(crate) points: Vec<(&'static str, f64)>,
}

/// memories 混合排序完整版：基础双路 + graph 扩展路（entity/label/community）
pub(crate) fn memory_hybrid_rank_full(qv: &[f32], q_tokens: &[String], rows: &[MemHitRow],
                           extra: &[ExtraLane]) -> Vec<MemPick> {
    const RRF_K: f64 = 60.0;
    const LANE_K: usize = 20;
    let mut fused: std::collections::HashMap<usize, (f64, Vec<(&'static str, f64)>)> =
        std::collections::HashMap::new();
    let mut hit = |i: usize, w: f64, rank: usize, name: &'static str| {
        let pts = w / (RRF_K + rank as f64 + 1.0);
        let e = fused.entry(i).or_insert((0.0, vec![]));
        e.0 += pts;
        match e.1.iter_mut().find(|(n, _)| *n == name) {
            Some((_, p)) => *p += pts,
            None => e.1.push((name, pts)),
        }
    };
    {
        let mut lane: Vec<(usize, f64)> = rows.iter().enumerate()
            .map(|(i, r)| (i, cosine(qv, &r.vector) as f64)).collect();
        lane.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
        for (rank, (i, _)) in lane.iter().take(LANE_K).enumerate() {
            hit(*i, 0.4, rank, "vector");
        }
    }
    let docs: Vec<Vec<String>> = rows.iter()
        .map(|r| tokenize_zh(&format!("{} {}", r.title, r.content))).collect();
    let scores = bm25_scores(&docs, q_tokens);
    let mut lane: Vec<(usize, f64)> = scores.into_iter().enumerate().collect();
    lane.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
    for (rank, (i, _)) in lane.iter().take(LANE_K).enumerate() {
        hit(*i, 0.6, rank, "bm25");
    }
    for x in extra {
        // 只让得分>0 的行进路（零分行白送 RRF 分会淹没扩展路；基线两路保持原语义不动）
        let mut lane: Vec<(usize, f64)> = x.scores.iter().enumerate()
            .filter(|(_, s)| **s > 0.0)
            .map(|(i, s)| (i, *s)).collect();
        lane.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
        for (rank, (i, _)) in lane.iter().take(LANE_K).enumerate() {
            hit(*i, x.weight, rank, x.name);
        }
    }
    let mut picks: Vec<MemPick> = fused.into_iter()
        .map(|(i, (s, pts))| {
            let lane = pts.first().map(|(n, _)| *n).unwrap_or("vector");
            MemPick { idx: i, score: s, lane, points: pts }
        })
        .collect();
    picks.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap());
    picks
}

/// EVOLVES 折叠（非最新版映射到最新版行）+ 按行去重，纯函数可测。
/// The former crystal-member boost (x1.2) was removed on purpose: memory-lane baselines
/// ranked best without it (P@5 +0.053, no query got worse). Once crystals are produced per
/// bucket, a boost would only ever lift classified memories and never plain notes.
pub(crate) fn fold_dedupe(mut picks: Vec<MemPick>, rows: &[MemHitRow],
                     latest: &std::collections::HashMap<String, String>) -> Vec<MemPick> {
    let row_idx: std::collections::HashMap<&str, usize> = rows.iter().enumerate()
        .map(|(i, r)| (r.id.as_str(), i)).collect();
    for p in picks.iter_mut() {
        if let Some(lid) = latest.get(rows[p.idx].id.as_str()) {
            if let Some(&li) = row_idx.get(lid.as_str()) {
                if li != p.idx && !p.points.iter().any(|(n, _)| *n == "evolves") {
                    p.points.push(("evolves", 0.0));
                }
                p.idx = li;
            }
        }
    }
    // Keep the best pick per row (picks are already sorted); scores and order stay untouched.
    let mut seen = std::collections::HashSet::new();
    picks.retain(|p| seen.insert(p.idx));
    picks
}

/// supersedes 链 → id→最新版 id 映射（链断裂/环自兜底：断链停在当前、>32 跳防环）。
/// T1 方向统一（定案=写路径方向，queue.rs evt_apply 与 lib.rs adjudicate_apply 两处一致）：
/// **被弃行.supersedes=保留行（old→new）**——沿本行指针前进（旧→新）直至链尾即最新版。
/// 方向感知（复用 queue 侧 supersedes_forwards 的 created_at 校验思路，两向存量兼容、只读不迁移）：
/// 载体是被弃行（status='superseded' 或 is_latest=0，写路径两处均同时维护）→ 正向边
/// next[载体]=目标。keep_newer/keep_older 皆合法：被弃行不一定比保留行旧（keep_older 留旧弃新），
/// 故载体身份以被弃标志为准、不以 created_at 新旧判定——纯 created_at 规则会误裁 keep_older 合法指针。
/// 载体自称现行（active/is_latest=1）却带指针 → 存量 new→old 编码（新版.supersedes=旧版）：反转理解为「目标被本行取代」→ next[目标]=本行，
/// 须过 created_at 校验（本行比目标新才可信，不可比保守计——supersedes_forwards 同款）；
/// 目标已有自身正向边（互指对）时正向优先，不覆盖。
/// 目标行不存在：仍按被弃计（防幽灵复活）——next 指向不存在的 id，latest[id]≠id。
pub(crate) fn load_latest_map(conn: &Connection) -> std::collections::HashMap<String, String> {
    let rows: Vec<(String, String, i64, String, String)> = conn.prepare(
            // is_latest 生产列声明为 TEXT（'1'/'0' 文本），rusqlite get:<i64>
            // 对 TEXT 严格拒收 → 每轮全表行被 row_ok 丢弃（日志每轮转 7 万条
            // Invalid column type 告警 + latest 映射恒空）。SQL 内 CAST 归一。
            "SELECT id, COALESCE(supersedes,''), CAST(COALESCE(is_latest,1) AS INTEGER), COALESCE(status,'active'), COALESCE(created_at,'') FROM memories")
        .and_then(|mut st| st.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?, r.get::<_, String>(4)?))
        }).map(|it| it.filter_map(row_ok).collect()))
        .unwrap_or_default();
    let created_at: std::collections::HashMap<&str, &str> = rows.iter()
        .map(|(id, _, _, _, ca)| (id.as_str(), ca.as_str())).collect();
    // 第一遍：被弃行载体的正向边（写路径方向）
    let mut next: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    // (目标, 载体, 载体created_at)：现行行载体的存量 new→old 编码，二次回填
    let mut legacy: Vec<(String, String, String)> = vec![];
    for (id, s, il, st, ca) in &rows {
        if s.is_empty() { continue; }
        if *il == 0 || st == "superseded" {
            next.insert(id.clone(), s.clone());
        } else {
            legacy.push((s.clone(), id.clone(), ca.clone()));
        }
    }
    // 第二遍：存量 new→old 指针反转理解（目标已有自身正向边=互指对，正向优先不覆盖）
    for (tgt, carrier, cca) in legacy {
        if next.contains_key(&tgt) { continue; }
        let carrier_newer = created_at.get(tgt.as_str())
            .and_then(|&tca| ts_instant(&cca).zip(ts_instant(tca)))
            .map_or(true, |(a, b)| a > b); // 时间不可比：保守按「载体取代目标」计
        if carrier_newer { next.entry(tgt).or_insert(carrier); }
    }
    let mut latest: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for (id, _, _, _, _) in &rows {
        let mut cur = id.clone();
        let mut hops = 0;
        while let Some(n) = next.get(&cur) {
            cur = n.clone();
            hops += 1;
            if hops > 32 { break; }
        }
        latest.insert(id.clone(), cur);
    }
    latest
}

/// memories 混合检索 + 联想四源（ kind=memory|all 的核心； graph_lanes 扩展路+折叠去重）
pub(crate) fn do_memory_hybrid_hits(kconn: &Connection, mconn: &Connection, query: &str,
                         top_n: usize, space: Option<&str>, graph_lanes: bool,
                         do_fresh: bool, deep: bool, do_rerank: bool,
                         event_win: Option<(String, String)>) -> Vec<serde_json::Value> {
    do_memory_hybrid_hits_timed(kconn, mconn, query, top_n, space, graph_lanes,
                                do_fresh, deep, do_rerank, event_win).0
}

pub(crate) fn do_memory_hybrid_hits_timed(kconn: &Connection, mconn: &Connection, query: &str,
                               top_n: usize, space: Option<&str>, graph_lanes: bool,
                               do_fresh: bool, deep: bool, do_rerank: bool,
                               event_win: Option<(String, String)>)
                               -> (Vec<serde_json::Value>, RetrievalTiming) {
    let mut t = RetrievalTiming::default();
    let t0 = std::time::Instant::now();
    let mut rows = load_mem_rows(kconn, space);
    if rows.is_empty() { return (vec![], t); }
    // 事件时间窗过滤——event_date 优先，空则回落 created_at（真相源查 id 集，镜像行过滤）
    if let Some((from, to)) = &event_win {
        let ids = event_window_ids(mconn, from, to);
        rows.retain(|r| ids.contains(&r.id));
        if rows.is_empty() { return (vec![], t); }
    }
    // deep：时间意图 → 窗口预过滤（真相源查 id 集，镜像行过滤；同走事件时间戳优先）。
    // T1 双窗统一：改调 deep_prefilter_window（H7 parse_chinese_time_window 优先，
    // 与语料道同口径），不再直接用 parse_time_intent 的滚动周口径
    let tw = if deep { deep_prefilter_window(query, chrono::Local::now().date_naive()) } else { None };
    if let Some((from, to)) = &tw {
        let ids = event_window_ids(mconn, from, to);
        rows.retain(|r| ids.contains(&r.id));
        if rows.is_empty() { return (vec![], t); }
    }
    t.load_ms += RetrievalTiming::ms(t0);
    let te = std::time::Instant::now();
    let qv = embed_query_shared(query);
    t.embed_ms += RetrievalTiming::ms(te);
    let ts = std::time::Instant::now();
    let q_tokens = tokenize_zh(query);
    let mut extra: Vec<ExtraLane> = vec![];
    // deep：HyDE——LLM 生成假设性答案，其向量作为第二语义路；LLM 不可用静默跳过（冷却红线：绝不报错降级）
    let mut hyde_used = false;
    if deep {
        let hyde_sys = crate::prompts::prompt_for_space(crate::prompts::HYDE_QUERY_SYS, Some(mconn), space);
        if let Some(ans) = llm_chat_json(
            &hyde_sys,
            query, 200).and_then(|v| v["answer"].as_str().map(String::from)) {
            let th = std::time::Instant::now();
            let hv = embed_query_shared(&ans);
            t.embed_ms += RetrievalTiming::ms(th);
            let tl = std::time::Instant::now();
            extra.push(hyde_lane(&hv, &rows));
            t.scan_ms += RetrievalTiming::ms(tl);
            hyde_used = true;
        }
    }
    if graph_lanes {
        // entity 路（0.3）：查询语义命中实体 → 记忆 title/content 提及计数
        if intel_on("kg_extraction") {
            let names: Vec<String> = kg_top_entities(&qv, 5).into_iter().map(|(n, _)| n).collect();
            if !names.is_empty() {
                let scores: Vec<f64> = rows.iter().map(|r| names.iter()
                    .filter(|n| r.title.contains(n.as_str()) || r.content.contains(n.as_str()))
                    .count() as f64).collect();
                if scores.iter().any(|s| *s > 0.0) {
                    // deep 且查询带实体 → 实体意图，加权 0.45
                    extra.push(ExtraLane { name: "entity", weight: if deep { 0.45 } else { 0.3 }, scores });
                }
            }
        }
        // label 路（0.3）：查询分词 ∩ labels
        let lscores: Vec<f64> = rows.iter().map(|r| q_tokens.iter()
            .filter(|t| r.labels.contains(t.as_str())).count() as f64).collect();
        if lscores.iter().any(|s| *s > 0.0) {
            extra.push(ExtraLane { name: "label", weight: 0.3, scores: lscores });
        }
        // community 路（0.2）：cooccur 邻接（社区检测同款图源）——查询实体 → 共现伙伴 → 内容提及
        if intel_on("community_detection") {
            let seeds: Vec<String> = kg_top_entities(&qv, 3).into_iter().map(|(n, _)| n).collect();
            let mut peers: Vec<String> = vec![];
            for name in &seeds {
                let ps: Vec<String> = kconn.prepare(
                        "SELECT CASE WHEN a=?1 THEN b ELSE a END FROM cooccur WHERE a=?1 OR b=?1 ORDER BY n DESC LIMIT 4")
                    .and_then(|mut st| st.query_map([name], |r| r.get::<_, String>(0))
                        .map(|it| it.filter_map(row_ok).collect()))
                    .unwrap_or_default();
                peers.extend(ps);
            }
            peers.retain(|p| !seeds.contains(p));
            peers.sort();
            peers.dedup();
            if !peers.is_empty() {
                let scores: Vec<f64> = rows.iter().map(|r| peers.iter()
                    .filter(|p| r.content.contains(p.as_str())).count() as f64).collect();
                if scores.iter().any(|s| *s > 0.0) {
                    extra.push(ExtraLane { name: "community", weight: 0.2, scores });
                }
            }
        }
    }
    let picks = memory_hybrid_rank_full(&qv, &q_tokens, &rows, &extra);
    t.scan_ms += RetrievalTiming::ms(ts);
    let tf = std::time::Instant::now();
    // 折叠：非最新版命中重定向到 latest 行（T1 后 latest 按写路径方向建——
    // 被弃行旧版命中折向保留行新版，不再反向把现行版折向旧行）
    let mapped = if graph_lanes {
        let latest = load_latest_map(mconn);
        fold_dedupe(picks, &rows, &latest)
    } else { picks };
    // freshness re-rank（访问驱动；无访问记录回落 created_at；fresh=false 跳过）
    // 半衰期随 importance 反比拉长——imp 0.5→30d（默认行为不变），1.0→45d，0.1→18d
    let usage = Connection::open(kernel_db()).ok();
    let has_source_kind = mconn.prepare("SELECT source_kind FROM memories WHERE 1=0").is_ok();
    let cands: Vec<MemPick> = mapped.into_iter().take(top_n * 2).collect();
    let mut source_kinds: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    if has_source_kind && !cands.is_empty() {
        let ph = std::iter::repeat("?").take(cands.len()).collect::<Vec<_>>().join(",");
        let sql = format!("SELECT id, COALESCE(source_kind,'') FROM memories WHERE id IN ({ph})");
        let params: Vec<&dyn rusqlite::ToSql> = cands
            .iter()
            .map(|p| &rows[p.idx].id as &dyn rusqlite::ToSql)
            .collect();
        if let Ok(mut st) = mconn.prepare(&sql) {
            if let Ok(it) = st.query_map(params.as_slice(), |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) {
                for (id, sk) in it.filter_map(row_ok) {
                    if !sk.is_empty() {
                        source_kinds.insert(id, sk);
                    }
                }
            }
        }
    }
    let mut scored: Vec<(MemPick, f64, f64)> = cands.into_iter().map(|p| {
        let r = &rows[p.idx];
        let days = if !do_fresh { 0.0 } else { usage.as_ref()
            .and_then(|u| last_access_days_memory(u, &r.id))
            .or_else(|| {
                mconn.query_row("SELECT COALESCE(created_at,'') FROM memories WHERE id=?",
                    [&r.id], |r| r.get::<_, String>(0)).ok()
                    .filter(|s| !s.is_empty())
                    .and_then(|s| days_since(&s))
            })
            .unwrap_or(0.0) };
        let hl = 30.0 * (0.5 + r.importance.clamp(0.0, 1.0));
        let fresh = freshness_hl(days, hl);
        let sk = source_kinds.get(&r.id).map(String::as_str).unwrap_or("");
        let trust_mult = crate::memory::write::source_kind_trust_multiplier(sk);
        let fin = p.score * (FRESH_BASE + FRESH_SPAN * fresh) * trust_mult;
        (p, fresh, fin)
    }).collect();
    scored.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap());
    t.fuse_ms += RetrievalTiming::ms(tf);
    // 可选 LLM 重排（deep_rerank=true 显式开）：top12 批量打分，解析失败保持原序
    let mut reranked = false;
    let mut scored = scored;
    // 精排组合分实验通道（WeKnora P1 吸收）：
    // rerank_combo=true 时组合分模式替代下方「整体替换式精排」——终分 =
    // w_r·norm(llm 0-10÷10) + w_b·norm(池内 fin 名次) + w_s·记忆来源分层。
    // 四件套落地：③降级不失败（LLM 缺席/部分出分→缺分项 rerank 项 0，序=基础+来源，
    // 绝不整体替换丢序也不失败）④候选池解耦（池=scored=top_n×2，输出 take(top_n)）
    // +砍量记账（pool→top_n 被砍数进日志）+逐行 combo 诊断块。缺省 rerank_combo=false
    // =下方 legacy 整体替换分支逐字节现状（触发面零变化：--rerank/deep_rerank 语义不变）。
    let hp = crate::retrieval::hybrid_params();
    // 诊断块按记忆 id 键控（HashMap，与 chunk 车道 combo_diag 同构）——排序/MMR 置换免疫。
    // 修复：旧实现按下标写入、scored.sort_by 后不随行置换→输出 diag 归因错行
    // （nb 恒呈完美降序即症状；四候选夹具 combo 序恰等于基础序时恒等置换遮蔽了失配）。
    let mut combo_diag: std::collections::HashMap<String, serde_json::Value> = Default::default();
    if deep && do_rerank && scored.len() > 1 && hp.rerank_combo {
        let tr = std::time::Instant::now();
        let n = scored.len();
        let listing: String = scored.iter().enumerate()
            .map(|(i, (p, _, _))| format!("{}. {}", i + 1,
                rows[p.idx].title.chars().take(40).collect::<String>())).collect::<Vec<_>>().join("\n");
        // LLM 打分→逐项 Option（部分出分可用：缺分项 rerank 项 0；整体解析失败=全 None
        // 降级基础+来源分序——与 legacy 严格等长校验不同，组合分逐项无损）
        let rerank_sys = crate::prompts::prompt_for_space(crate::prompts::RERANK_SCORES_SYS, Some(mconn), space);
        let llm_scores: Vec<Option<f64>> = llm_chat_json(
            &rerank_sys,
            &format!("查询：{}\n候选：\n{}", query, listing), 300)
            .and_then(|jv| jv["scores"].as_array().cloned())
            .map(|arr| arr.iter()
                .map(|v| v.as_f64().map(|s| (s / 10.0).clamp(0.0, 1.0))).collect())
            .unwrap_or_default();
        // 修复：reranked=「LLM 出过有效分」——部分出分（len≠n 但有 Some）也算已重排
        reranked = llm_scores.iter().any(|s| s.is_some());
        let mtypes: Vec<String> = scored.iter().map(|(p, _, _)| rows[p.idx].mtype.clone()).collect();
        let ids: Vec<String> = scored.iter().map(|(p, _, _)| rows[p.idx].id.clone()).collect();
        for (i, (_, _, fin_slot)) in scored.iter_mut().enumerate() {
            let nb = crate::retrieval::rank_norm(i, n);
            let src = crate::retrieval::memory_source_score(&mtypes[i], hp.source_scores.as_ref());
            let rs = llm_scores.get(i).copied().flatten();
            let sk = source_kinds.get(&ids[i]).map(String::as_str).unwrap_or("");
            let cb = crate::retrieval::combo_score(rs, nb, src, hp.rerank_w, hp.basesrc_w, hp.source_w)
                * crate::memory::write::source_kind_trust_multiplier(sk);
            let mut d = serde_json::json!({"nb": nb, "src": src});
            if let Some(v) = rs { d["rs"] = serde_json::json!(v); }
            combo_diag.insert(ids[i].clone(), d);
            *fin_slot = cb; // 终分=组合分（输出 score 字段消费）
        }
        scored.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap());
        // ②MMR token-Jaccard（可选；打分基础=组合分，diag 按 id 键控随行不随位）
        if hp.rerank_mmr {
            let ids2: Vec<(i64, f64)> = scored.iter().enumerate()
                .map(|(i, (_, _, cb))| (i as i64, *cb)).collect();
            let order = crate::retrieval::mmr_select(&ids2, hp.mmr_lambda, |k| {
                let (p, _, _) = &scored[k as usize];
                tokenize_zh(&format!("{} {}", rows[p.idx].title, rows[p.idx].content))
            });
            let mut reordered: Vec<(MemPick, f64, f64)> = Vec::with_capacity(n);
            for (k, jac) in order {
                let row = scored[k as usize].clone();
                if let Some(d) = combo_diag.get_mut(&rows[row.0.idx].id) {
                    d["jac"] = serde_json::json!(jac);
                }
                reordered.push(row);
            }
            scored = reordered;
        }
        // ④砍量记账（pool→输出 top_n）
        log_event("info", "search", &format!(
            "rerank_combo(memory): pool={n} -> top{top_n} cut={} llm={} mmr={} lambda={} w=({}/{}/{})",
            n.saturating_sub(top_n), reranked, hp.rerank_mmr, hp.mmr_lambda,
            hp.rerank_w, hp.basesrc_w, hp.source_w));
        t.rerank_ms += RetrievalTiming::ms(tr);
    } else if deep && do_rerank && scored.len() > 1 {
        let tr = std::time::Instant::now();
        let listing: String = scored.iter().enumerate()
            .map(|(i, (p, _, _))| format!("{}. {}", i + 1,
                rows[p.idx].title.chars().take(40).collect::<String>())).collect::<Vec<_>>().join("\n");
        let rerank_sys = crate::prompts::prompt_for_space(crate::prompts::RERANK_SCORES_SYS, Some(mconn), space);
        if let Some(jv) = llm_chat_json(
            &rerank_sys,
            &format!("查询：{}\n候选：\n{}", query, listing), 300) {
            if let Some(arr) = jv["scores"].as_array() {
                let mut with_llm: Vec<(usize, f64)> = arr.iter().enumerate()
                    .filter_map(|(i, v)| v.as_f64().map(|s| (i, s))).collect();
                if with_llm.len() == scored.len() {
                    with_llm.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
                    let reordered: Vec<(MemPick, f64, f64)> = with_llm.iter()
                        .filter_map(|(i, _)| scored.get(*i).cloned()).collect();
                    if reordered.len() == scored.len() {
                        scored = reordered;
                        reranked = true;
                    }
                }
            }
        }
        t.rerank_ms += RetrievalTiming::ms(tr);
    }
    let tf2 = std::time::Instant::now();
    let out: Vec<serde_json::Value> = scored.iter().enumerate().take(top_n)
        .map(|(_si, (p, fresh, fin))| {
        let r = &rows[p.idx];
        let (date, event_date): (String, String) = mconn.query_row(
            "SELECT COALESCE(created_at,''), COALESCE(event_date,'') FROM memories WHERE id=?", [&r.id],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap_or_default();
        // G-3：记忆车道与 chunk 车道同契约——此处出全文，
        // 瘦身截断（200 字+text_truncated 标记）由消费面 trim_slim_hits（api_native）
        // 统一兑现：原 chars.take(200) 恒截使 trim:false 全文契约不存在（「换关键词
        // 或去 trim 全量确认」路径对记忆不成立），且上游已截 200 令 trim:true 的
        // >200 截断判定不成立、标记被吞（268 字正文实测恒 200 无标记）。
        let text: String = r.content.clone();
        let mut bd = serde_json::Map::new();
        for (name, pts) in &p.points { bd.insert(name.to_string(), serde_json::json!(pts)); }
        bd.insert("recency".to_string(), serde_json::json!(fresh));
        let lanes: Vec<&str> = p.points.iter().map(|(n, _)| *n).collect();
        let reason = relevance_reason(&bd);
        // 出处 uri 与联想四源同构（mem://memory/{id}）——memory id 为 ASCII 标识
        // 免编码；trim 瘦身由消费面保留（api_native 剥除集不含 uri）
        let mut v = serde_json::json!({
            "kind": "memory", "id": r.id,
            "uri": format!("mem://memory/{}", r.id),
            "title": r.title, "type": r.mtype,
            "importance": r.importance, "labels": r.labels, "date": date,
            "event_date": event_date, "text": text,
            "rrf": p.score, "score": fin, "lane": p.lane, "lanes": lanes,
            "breakdown": serde_json::Value::Object(bd),
            "relevance_reason": reason,
            "related": related_for_memory(mconn, kconn, &r.id),
            "mode": if deep { "deep" } else { "quick" },
            "hyde_used": hyde_used, "reranked": reranked,
            "time_window": tw,
        });
        // 精排组合分实验逐行诊断块（nb=基础分名次归一/src=来源分/rs=LLM 归一分/
        // jac=MMR 选取时最大 Jaccard；仅 rerank_combo 开档时存在=响应保持一致红线）。
        // 按记忆 id 取块——排序/MMR 置换免疫（修复口径）
        if let Some(d) = combo_diag.get(&r.id) {
            v["combo"] = d.clone();
        }
        if let Some(sk) = source_kinds.get(&r.id) {
            v["source_kind"] = serde_json::json!(sk);
            v["source_trust_rank"] = serde_json::json!(crate::memory::write::source_kind_trust_rank(sk));
        }
        v
    }).collect();
    t.fuse_ms += RetrievalTiming::ms(tf2);
    (out, t)
}

/// 闲置基准链（纯函数可测）——人工确认 > 最近命中 > 创建时间（COALESCE 语义，空串视同 NULL）。
pub(crate) fn idle_refr(last_confirmed: &str, last_accessed_at: &str, created_at: &str) -> String {
    if !last_confirmed.is_empty() { return last_confirmed.to_string(); }
    if !last_accessed_at.is_empty() { return last_accessed_at.to_string(); }
    created_at.to_string()
}

/// 使用信号回流：记忆命中写回 hit_count+1 / last_accessed_at=now（memory.db 真相源）。
/// 衰减续期基准（review_queue 闲置=now−COALESCE(last_accessed_at,created_at)）的数据来源。
/// 铁律护栏：写回失败静默吞掉，绝不阻塞/报错检索主路径。
pub(crate) fn touch_memory_hits(mconn: &Connection, results: &[serde_json::Value]) -> usize {
    let now = now_utc();
    let mut n = 0usize;
    for r in results {
        if r["kind"].as_str() != Some("memory") { continue; }
        let Some(id) = r["id"].as_str() else { continue };
        if matches!(mconn.execute(
            "UPDATE memories SET hit_count=hit_count+1, last_accessed_at=? WHERE id=?",
            rusqlite::params![now, id]), Ok(c) if c > 0) { n += 1; }
    }
    n
}

/// 常量：最终分 = rrf × (FRESH_BASE + FRESH_SPAN × freshness)
pub(crate) const FRESH_BASE: f64 = 0.7;
pub(crate) const FRESH_SPAN: f64 = 0.3;

/// 访问驱动新鲜度（默认 30 天半衰期）
#[allow(dead_code)] // 仅供测试或独立二进制使用。
pub(crate) fn freshness_factor(days_since: f64) -> f64 { freshness_hl(days_since, 30.0) }

/// 可调半衰期的新鲜度（importance 越高衰减越慢，绝不删数据只调排序）
pub(crate) fn freshness_hl(days_since: f64, halflife_days: f64) -> f64 {
    0.5_f64.powf(days_since.max(0.0) / halflife_days.max(1.0))
}

/// 事件时间窗 id 集——event_date 优先，空则回落 created_at（ISO 日期串可直接字典序比较）
pub(crate) fn event_window_ids(mconn: &Connection, from: &str, to: &str) -> std::collections::HashSet<String> {
    mconn.prepare(
            "SELECT id FROM memories WHERE COALESCE(NULLIF(event_date,''), substr(COALESCE(created_at,''),1,10)) \
             BETWEEN ?1 AND ?2")
        .and_then(|mut st| st.query_map(rusqlite::params![from, to], |r| r.get::<_, String>(0))
            .map(|it| it.filter_map(row_ok).collect()))
        .unwrap_or_default()
}

/// 检索路中文名（M1-T4 归因文案用）
pub(crate) fn lane_label(name: &str) -> &'static str {
    match name {
        "vector" => "语义", "bm25" => "全文", "entity" => "实体", "label" => "标签",
        "community" => "社区", "hyde" => "假设", "recency" => "时近",
        "temporal" => "时间窗", "provenance" => "溯源", _ => "其他",
    }
}

/// 把 breakdown 归一成「语义 42% + 全文 33% + …」的透明归因文案
pub(crate) fn relevance_reason(bd: &serde_json::Map<String, serde_json::Value>) -> String {
    let total: f64 = bd.values().filter_map(|v| v.as_f64()).filter(|f| *f > 0.0).sum();
    if total <= 0.0 { return String::new(); }
    let mut parts: Vec<(String, f64)> = bd.iter()
        .filter_map(|(k, v)| v.as_f64().filter(|f| *f > 0.0).map(|f| (lane_label(k).to_string(), f)))
        .collect();
    parts.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
    parts.iter().map(|(l, f)| format!("{} {:.0}%", l, f / total * 100.0))
        .collect::<Vec<_>>().join(" + ")
}

/// 宽容时间解析 → 距今天数（RFC3339 / YYYY-MM-DD[ HH:MM:SS]；解析失败 None）
pub(crate) fn days_since(ts: &str) -> Option<f64> {
    if let Ok(t) = chrono::DateTime::parse_from_rfc3339(ts) {
        return Some((chrono::Utc::now() - t.with_timezone(&chrono::Utc)).num_seconds() as f64 / 86400.0);
    }
    let d = chrono::NaiveDate::parse_from_str(ts.get(0..10)?, "%Y-%m-%d").ok()?;
    let dt = d.and_hms_opt(12, 0, 0)?;
    Some((chrono::Utc::now().naive_utc() - dt).num_seconds() as f64 / 86400.0)
}

/// 某记忆最近一次被检索命中的距今天数（access_log 空 → None）
pub(crate) fn last_access_days_memory(usage: &Connection, memory_id: &str) -> Option<f64> {
    let ts: String = usage.query_row(
        "SELECT COALESCE(MAX(ts),'') FROM access_log WHERE memory_id=?",
        [memory_id], |r| r.get(0)).unwrap_or_default();
    if ts.is_empty() { None } else { days_since(&ts) }
}

/// 某语料块最近一次被检索命中的距今天数
pub(crate) fn last_access_days_chunk(usage: &Connection, chunk_id: i64) -> Option<f64> {
    let ts: String = usage.query_row(
        "SELECT COALESCE(MAX(ts),'') FROM access_log WHERE chunk_id=?",
        [chunk_id], |r| r.get(0)).unwrap_or_default();
    if ts.is_empty() { None } else { days_since(&ts) }
}

// M1告警清理：claims_check_sentences 零引用薄包装删除——
// claims_check 句级管道（HTTP/MCP 两面）均直调下方 _spaced 版（space=None 即无空间
// 老语义），本包装无调用方（grep 全仓含 bins 零命中）。

/// 句级管道带空间参数版——召回面收口（原身份作用域内恒拒，
/// SCOPED 自动注入首空间使拒绝无条件化，与 schema 描述不符）
/// GUI 卡死实现搬 spawn_blocking——原 async 内联实现把
/// 整条管线（逐句 sync llm_chat_json 阻塞 HTTP + 本地嵌入 + SQLite）直接跑在 tokio
/// runtime worker 线程上，单次实测 20-36s 持续占线程致全服务请求排队（GUI 观感「死住」）。
/// HTTP/MCP 响应契约零变化；embedder 锁经核为逐句短临界（embed_query_shared 每次调用
/// 取锁-推理-放锁，obs.rs F3 头注），无需再分段。llm_override/progress 仅异步任务面与测试消费。
pub(crate) async fn claims_check_sentences_spaced(text: &str, use_llm: bool, space: Option<&str>)
    -> serde_json::Value {
    let space = space.map(str::to_string);
    let text = text.to_string();
    tokio::task::spawn_blocking(move || {
        claims_check_sentences_core(&text, use_llm, space.as_deref(), None, None)
    })
    .await
    .unwrap_or_else(|e| serde_json::json!({"error": format!("核查任务线程异常: {e}"), "results": []}))
}

/// 句级管线进度快照通道——done/total 用 atomics（逐句推进，
/// 查询侧无锁读），stage 短临界 Mutex<String>（容忍毒化，全库范式）。
/// 仅存内存：进程重启任务即失效、客户端可重试（/api/claims_check/start 语义），不落库。
/// stage 取值：split（拆句）→ recall（逐句混合召回+确定性裁定）→ llm（逐句 LLM 判定，
/// 仅 use_llm=true 出现）→ done。
pub(crate) struct ClaimsCheckProgress {
    total: std::sync::atomic::AtomicUsize,
    done: std::sync::atomic::AtomicUsize,
    stage: std::sync::Mutex<String>,
}

impl ClaimsCheckProgress {
    pub(crate) fn new() -> Self {
        Self {
            total: std::sync::atomic::AtomicUsize::new(0),
            done: std::sync::atomic::AtomicUsize::new(0),
            stage: std::sync::Mutex::new("split".into()),
        }
    }
    fn set_total(&self, n: usize) { self.total.store(n, std::sync::atomic::Ordering::SeqCst); }
    fn step_done(&self) { self.done.fetch_add(1, std::sync::atomic::Ordering::SeqCst); }
    fn set_stage(&self, s: &str) {
        *self.stage.lock().unwrap_or_else(|e| e.into_inner()) = s.into();
    }
    /// 快照（done, total, stage）——进度查询端点只读消费
    pub(crate) fn snapshot(&self) -> (usize, usize, String) {
        (self.done.load(std::sync::atomic::Ordering::SeqCst),
         self.total.load(std::sync::atomic::Ordering::SeqCst),
         self.stage.lock().unwrap_or_else(|e| e.into_inner()).clone())
    }
}

/// 句级 LLM 判定函数类型——生产=agent:llm_chat_json（sync 阻塞 HTTP，Option<Value>）；
/// 测试注假件（canon_llm_apply_batch 闭包注入同款先例）
pub(crate) type LlmJsonFn = dyn Fn(&str, &str, i64) -> Option<serde_json::Value>;

/// 句级管线阻塞核心：
/// progress：Some=逐句推进进度（异步任务面 /api/claims_check/start 消费）；None=直跑
/// llm_override：Some=测试假件；None=生产 llm_chat_json
///
/// 响应 JSON 形状/字段零变化；kernel.db 打不开仍降级 JSON（ 口径）。
pub(crate) fn claims_check_sentences_core(text: &str, use_llm: bool, space: Option<&str>,
    progress: Option<&ClaimsCheckProgress>, llm_override: Option<&LlmJsonFn>) -> serde_json::Value {
    let sentences = split_sentences(text);
    if let Some(p) = progress { p.set_total(sentences.len()); p.set_stage("recall"); }
    // （ 同族）：kernel.db 打不开降级 JSON（claims_check 句级管道 HTTP 面，
    // 原 expect panic 断连——kconn_or_err 范式，错误形态对齐 claims_check_api）
    let kconn = match Connection::open(&kernel_db()) {
        Ok(c) => c,
        Err(_) => return serde_json::json!({"error": "kernel.db 不可用", "results": []}),
    };
    let mconn = mem_db();
    let latest = load_latest_map(&mconn);
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    // 顶层作用域可见的是 sync 版 llm_chat_json（Option<Value>）；async llm_chat 嵌在别处不可见。
    // 测试假件经 llm_override 注入（canon_llm_apply_batch 闭包注入同款先例），生产保持原有行为。
    let default_llm = |s: &str, u: &str, m: i64| llm_chat_json(s, u, m);
    let llm_fn: &LlmJsonFn = llm_override.unwrap_or(&default_llm);
    let mut rows: Vec<serde_json::Value> = vec![];
    let (mut n_ok, mut n_sup, mut n_con, mut n_unsup) = (0usize, 0usize, 0usize, 0usize);
    for (i, sent) in sentences.iter().enumerate() {
        let hits = do_memory_hybrid_hits(&kconn, &mconn, sent, 3, space, true, false, false, false, None);
        let qv = embed_query_shared(sent);
        let mut ev: Vec<ClaimEv> = vec![];
        let mut ev_json: Vec<serde_json::Value> = vec![];
        for h in &hits {
            let Some(id) = h["id"].as_str().map(String::from) else { continue };
            let cos = match kconn.query_row(
                "SELECT vector FROM memories WHERE id=?", [&id], |r| r.get::<_, Vec<u8>>(0)) {
                Ok(blob) => cosine(&qv, &blob_to_vec(&blob)),
                Err(_) => 0.0,
            };
            let (claim_status, valid_to): (String, String) = mconn.query_row(
                "SELECT COALESCE(claim_status,''), COALESCE(valid_to,'') FROM memories WHERE id=?", [&id],
                |r| Ok((r.get(0)?, r.get(1)?))).unwrap_or_default();
            // T1 方向统一：latest 按写路径方向建——现行保留版=自身不误裁；
            // 存量反向指针载体（现行版带指针）同样=自身。被弃行/幽灵指针载体才判 true。
            let superseded = claims_superseded(&latest, &id);
            let valid_to_past = !valid_to.is_empty()
                && valid_to.chars().take(10).collect::<String>() < today;
            let challenged: bool = mconn.query_row(
                "SELECT COUNT(*) FROM links WHERE relation IN ('challenges','contradicts') \
                 AND COALESCE(status,'active') IN ('active','') AND (src=?1 OR dst=?1)",
                [&id], |r| r.get::<_, i64>(0)).map(|c| c > 0).unwrap_or(false);
            // 更新的活跃关联记忆（存量知识对常用 confirms/challenges 软关系，无 supersedes 链）
            let newer_linked: Option<String> = mconn.query_row(
                "SELECT m.title || '（' || substr(m.created_at,1,10) || '）' FROM links l \
                 JOIN memories m ON (l.dst=m.id AND l.src=?1) OR (l.src=m.id AND l.dst=?1) \
                 WHERE COALESCE(l.status,'active') IN ('active','') AND m.status='active' \
                 AND COALESCE(m.created_at,'') > COALESCE((SELECT created_at FROM memories WHERE id=?1),'') \
                 ORDER BY m.created_at DESC LIMIT 1",
                [&id], |r| r.get::<_, String>(0)).ok();
            ev.push(ClaimEv { cosine: cos, superseded, valid_to_past,
                claim_status: claim_status.clone(), challenged,
                newer_linked: newer_linked.clone() });
            ev_json.push(serde_json::json!({"id": id, "title": h["title"],
                "claim_status": claim_status, "valid_to": valid_to,
                "superseded": superseded, "cosine": cos,
                "newer_linked": newer_linked}));
        }
        ev.sort_by(|a, b| b.cosine.partial_cmp(&a.cosine).unwrap());
        let (verdict, reason) = claim_verdict(&ev);
        match verdict {
            "OK" => n_ok += 1,
            "SUPERSEDED" => n_sup += 1,
            "CONTESTED" => n_con += 1,
            _ => n_unsup += 1,
        }
        let mut row = serde_json::json!({"idx": i + 1, "sentence": sent, "verdict": verdict,
            "reason": reason, "evidence": ev_json});
        if use_llm {
            if let Some(top1) = ev_json.first().cloned() {
                if let Some(p) = progress { p.set_stage("llm"); }
                let claim_sys = crate::prompts::prompt_for_space(
                    crate::prompts::CLAIM_SENTENCE_VERIFY_SYS,
                    Some(&mconn),
                    space,
                );
                if let Some(jv) = llm_fn(
                    &claim_sys,
                    &format!("新句子：{}\n既有记忆：{}", sent,
                             head_chars(top1["title"].as_str().unwrap_or(""), 200)), 300) {
                    row["llm"] = serde_json::json!({"relation": jv["relation"], "reason": jv["reason"]});
                }
            }
        }
        rows.push(row);
        if let Some(p) = progress { p.step_done(); }
    }
    if let Some(p) = progress { p.set_stage("done"); }
    let block = n_sup + n_con > 0;
    serde_json::json!({
        "sentences": rows,
        "counts": {"ok": n_ok, "superseded": n_sup, "contested": n_con, "unsupported": n_unsup},
        "verdict": if block { "block" } else { "pass" },
    })
}

/// 检索副作用落库（query_log 关联 + access_log 明细 + 90 天截断）——失败静默不阻塞检索
/// （查询调用方归因）：caller=调用方归因（服务端身份名 / 分发层注入 scope_caller /
/// 钩子 x-st-caller / "owner"），写入 query_log.user 列；写入前再净化一次
///（caller_sanitize，防调用方漏净化——控制字符/超长会脏了统计端点口径）。
pub(crate) fn log_search_hits(kind: &str, query: &str, memory_ids: &[String], chunk_ids: &[i64], caller: &str) {
    let qid = uuid_v4();
    let ts = chrono::Utc::now().to_rfc3339();
    let kind = kind.to_string();
    let query = query.to_string();
    let caller = crate::api_native::caller_sanitize(caller);
    let memory_ids = memory_ids.to_vec();
    let chunk_ids = chunk_ids.to_vec();
    std::thread::spawn(move || {
        let Ok(u) = Connection::open(kernel_db()) else { return };
        u.execute_batch(
            "CREATE TABLE IF NOT EXISTS access_log(
               id INTEGER PRIMARY KEY AUTOINCREMENT,
               memory_id TEXT DEFAULT '', chunk_id INTEGER DEFAULT 0,
               ts TEXT, source TEXT DEFAULT '');").ok();
            // D-中3：freshness 车道每候选一条 MAX(ts) 原全表扫（无索引，随日志量线性劣化）
            // D-中3：freshness 车道每候选一条 MAX(ts) 原全表扫（无索引，随日志量线性劣化）
            u.execute_batch("CREATE INDEX IF NOT EXISTS idx_access_chunk ON access_log(chunk_id, ts);
                CREATE INDEX IF NOT EXISTS idx_access_mem ON access_log(memory_id, ts);").ok();
        // 生产 query_log 是旧 schema（无新列）——写入点自愈迁移
        for (col, ddl) in [
            ("top_ids", "ALTER TABLE query_log ADD COLUMN top_ids TEXT DEFAULT ''"),
            ("kind", "ALTER TABLE query_log ADD COLUMN kind TEXT DEFAULT ''"),
            ("query_id", "ALTER TABLE query_log ADD COLUMN query_id TEXT DEFAULT ''"),
        ] {
            let has: i64 = u.query_row(
                &format!("SELECT COUNT(*) FROM pragma_table_info('query_log') WHERE name='{col}'"),
                [], |r| r.get(0)).unwrap_or(0);
            if has == 0 { u.execute_batch(ddl).ok(); }
        }
        let top = serde_json::json!({"memories": memory_ids, "chunks": chunk_ids}).to_string();
        let _ = u.execute(
            "INSERT INTO query_log(ts,user,query,top1_file,top1_type,top_ids,kind,query_id) VALUES(?,?,?,?,?,?,?,?)",
            rusqlite::params![ts, caller, query, "", "", top, kind, qid]);
        for mid in &memory_ids {
            let _ = u.execute("INSERT INTO access_log(memory_id,chunk_id,ts,source) VALUES(?,0,?,'search')",
                rusqlite::params![mid, ts]);
        }
        for cid in &chunk_ids {
            let _ = u.execute("INSERT INTO access_log(memory_id,chunk_id,ts,source) VALUES('',?,?,'search')",
                rusqlite::params![cid, ts]);
        }
        let _ = u.execute("DELETE FROM access_log WHERE ts < datetime('now','-90 days')", []);
    });
}

/// （利用率票包·隐式引用信号）：从文本中扫出记忆 id（隐式引用信号的纯函数核）。
/// 为什么只认示例三形态、且要求「极大段恰长」：任意 hex 串（commit 前缀、时间戳、
/// 普通编号）都会撞上 12 位窗口，误判即污染排序信号——所以 mem_ 后取极大 [0-9a-fA-F]
/// 连续段，恰 12 或恰 20 位才算（16 位等其它长度整体拒绝而非截取）；nmem- 后取极大
/// [0-9a-fA-F-] 连续段，40..=42 位才算。
/// 边界：前缀前一字符必须是文本开头或不在 id 字符类内——mem_ 类=[A-Za-z0-9_]，
/// nmem- 类=[A-Za-z0-9_-]（`xmem_…`/`nmem_x`/`-nmem-` 全拒；多字节 UTF-8 字节 ≥0x80
/// 天然不属于 ASCII 类，中文/中文标点紧邻=合法边界）。命中统一转小写，去重保首次
/// 出现序。手写扫描不用 regex：regex 无 lookaround，「极大段恰长 12/20」（16 位段
/// 整体拒绝而非匹配前 12 位）表达不出。
pub(crate) fn extract_cited_memory_ids(text: &str) -> Vec<String> {
    let b = text.as_bytes();
    // mem_ 边界类 [A-Za-z0-9_] / nmem- 边界类 [A-Za-z0-9_-]（i==0=文本开头即合法）
    let mem_prev_ok = |i: usize| {
        i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_')
    };
    let nmem_prev_ok = |i: usize| {
        i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_' || b[i - 1] == b'-')
    };
    let mut out: Vec<String> = vec![];
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut i = 0usize;
    while i < b.len() {
        if b[i..].starts_with(b"mem_") && mem_prev_ok(i) {
            let start = i + 4;
            let mut j = start;
            while j < b.len() && b[j].is_ascii_hexdigit() { j += 1; }
            let n = j - start;
            if n == 12 || n == 20 {
                let hex = text[start..j].to_lowercase();
                if seen.insert(format!("mem_{hex}")) { out.push(format!("mem_{hex}")); }
            }
            i = j.max(start); // 跳过整段（hex 段内无前缀可匹配），防重复扫描
        } else if b[i..].starts_with(b"nmem-") && nmem_prev_ok(i) {
            let start = i + 5;
            let mut j = start;
            while j < b.len() && (b[j].is_ascii_hexdigit() || b[j] == b'-') { j += 1; }
            let n = j - start;
            if (40..=42).contains(&n) {
                let seg = text[start..j].to_lowercase();
                if seen.insert(format!("nmem-{seg}")) { out.push(format!("nmem-{seg}")); }
            }
            i = j.max(start);
        } else {
            i += 1;
        }
    }
    out
}

/// 会话消息里 assistant 回答引用的记忆 id。只有 assistant 的字符串 content 算
/// 引用载体——用户侧消息出现的 id 是用户输入，不是「回答对记忆的使用」；content 非
/// 字符串（数组/数值/缺失）跳过不 panic。多条消息以 '\n' 拼接后单趟扫描（'\n' 不在
/// id 字符类内=干净边界，跨消息不会拼出假 id），整体去重保序由扫描核保证。
pub(crate) fn session_cited_ids(messages: &[serde_json::Value]) -> Vec<String> {
    let mut text = String::new();
    for m in messages {
        if m["role"] == "assistant" {
            if let Some(c) = m["content"].as_str() {
                text.push_str(c);
                text.push('\n');
            }
        }
    }
    extract_cited_memory_ids(&text)
}

/// 会话回答引用的记忆 id 落 access_log(source='cite')。为什么：显式反馈 3 个月
/// 仅 9 条不可用，而 Stop 钩子送进的回答里复现检索返回的记忆 id 即「用上了」的隐式
/// 信号——last_access_days_memory 取 MAX(ts) 不看 source，cite 行自然让被引用记忆
/// 保鲜，零排序权重改动。失败静默不阻塞入库链路（log_search_hits 同款异步线程）；
/// 零 schema 变更（建表/索引照抄 log_search_hits 的 IF NOT EXISTS 版）。三道闸：
/// ids 空→不 spawn 不建表；id 须真实存在于 memories（扫描假阳性/幽灵 id 不落库）；
/// 同 id 当日（UTC 日界）只写一行——重复入库刷新不放大信号。ts 取调用时刻一次，
/// 同批 cite 行同时序；mem_db_raw 而非 mem_db（后者 expect 会 panic 线程刷屏，
/// 前者静默返回同款连接）。
pub(crate) fn log_session_cites(ids: &[String]) {
    if ids.is_empty() { return; }
    let ids = ids.to_vec();
    let ts = chrono::Utc::now().to_rfc3339();
    std::thread::spawn(move || {
        let Ok(u) = Connection::open(kernel_db()) else { return };
        u.execute_batch(
            "CREATE TABLE IF NOT EXISTS access_log(
               id INTEGER PRIMARY KEY AUTOINCREMENT,
               memory_id TEXT DEFAULT '', chunk_id INTEGER DEFAULT 0,
               ts TEXT, source TEXT DEFAULT '');").ok();
        u.execute_batch("CREATE INDEX IF NOT EXISTS idx_access_chunk ON access_log(chunk_id, ts);
            CREATE INDEX IF NOT EXISTS idx_access_mem ON access_log(memory_id, ts);").ok();
        let Ok(m) = mem_db_raw() else { return };
        // 当日 UTC 零点（ts 同为 RFC3339 字符串，字符串序即时序）
        let day_start = chrono::Utc::now().format("%Y-%m-%dT00:00:00+00:00").to_string();
        for id in &ids {
            // 闸1：id 真实存在才写（文本扫描的假阳性不落库）
            let exists: i64 = m.query_row("SELECT 1 FROM memories WHERE id=?1", [id],
                |r| r.get(0)).unwrap_or(0);
            if exists != 1 { continue; }
            // 闸2：当日去重——同 id 已有 cite 行则跳过
            let dup: i64 = u.query_row(
                "SELECT 1 FROM access_log WHERE memory_id=?1 AND source='cite' AND ts>=?2",
                rusqlite::params![id, day_start], |r| r.get(0)).unwrap_or(0);
            if dup == 1 { continue; }
            let _ = u.execute(
                "INSERT INTO access_log(memory_id,chunk_id,ts,source) VALUES(?,0,?,'cite')",
                rusqlite::params![id, ts]);
        }
        let _ = u.execute("DELETE FROM access_log WHERE ts < datetime('now','-90 days')", []);
    });
}

/// chunk 命中补相邻块联想 + kind 标记
pub(crate) fn with_adjacent_related(kconn: &Connection, hits: &[serde_json::Value]) -> Vec<serde_json::Value> {
    hits.iter().map(|h| {
        let mut j = h.clone();
        j["kind"] = serde_json::json!("chunk");
        j["related"] = match (j["file"].as_str(), j["id"].as_i64()) {
            (Some(f), Some(cid)) => serde_json::json!(adjacent_chunks(kconn, f, cid)),
            _ => serde_json::json!([]),
        };
        j
    }).collect()
}

/// 从 /api/search 结果收集 memory 命中 id
pub(crate) fn hit_ids(results: &[serde_json::Value], kind: &str) -> Vec<String> {
    results.iter()
        .filter(|h| h["kind"].as_str() == Some(kind))
        .filter_map(|h| h["id"].as_str().map(String::from))
        .collect()
}

/// 从 /api/search 结果收集 chunk 命中 id
pub(crate) fn hit_ids_chunks(results: &[serde_json::Value]) -> Vec<i64> {
    results.iter().filter(|h| h["kind"].as_str() == Some("chunk"))
        .filter_map(|h| h["id"].as_i64()).collect()
}

// V7-3b：Rust ingest（frontmatter → 时间锚定 → 切块 → 嵌入 → chunks 表） ----------
// 规则直译自 src/shutong/旧版实现 与 旧版实现/quality.CHUNK_PROFILES。

pub(crate) const CHUNK_PROFILES: &[(&str, usize, usize)] = &[
    ("review", 500, 60), ("retro", 700, 80), ("rule", 400, 50), ("weekly", 600, 70),
    ("session", 800, 100), ("design", 800, 100), ("meeting", 600, 80),
    ("crystal", 500, 50), ("default", 700, 80),
];

pub(crate) fn profile_for(dtype: &str) -> (usize, usize) {
    CHUNK_PROFILES.iter().find(|(t, _, _)| *t == dtype)
        .map(|&(_, s, o)| (s, o)).unwrap_or((700, 80))
}

/// frontmatter：---\nkey: value\n---\n → (meta, body)
pub(crate) fn parse_frontmatter(text: &str) -> (std::collections::HashMap<String, String>, String) {
    let mut meta = std::collections::HashMap::new();
    let mut body = text.to_string();
    if let Some(rest) = text.strip_prefix("---\n") {
        if let Some(end) = rest.find("\n---") {
            for line in rest[..end].lines() {
                if let Some((k, v)) = line.split_once(':') {
                    meta.insert(k.trim().to_string(),
                                v.trim().trim_matches('"').to_string());
                }
            }
            body = rest[end + 4..].trim_start_matches('\n').to_string();
        }
    }
    (meta, body)
}

// ═══ 联想式检索测试（mini schema 内存库） ═══
#[cfg(test)]
pub(crate) mod related_tests {
    use super::*;
    use crate::agent::{event_win_from, extract_llm_json, normalize_event_date, skill_badges,
        skill_outcome_record, skill_proposals_ensure, wiki_export_core};
    use crate::kg::{artifact_append, graph_ask_core, graph_freeze_core, graph_tool_exec, objects_browse,
        source_report_core};
    use crate::queue::evt_id; // 仅测试引用，就地导入避免 lib 构建 unused
    use crate::queue::{adjudicate_evt, crystal_gate_conn, edges_asof_buckets, evt_action_allowed,
        extract_wikilinks, gov_daily_limit, health_pair_adjudicated, ingest_progress_flush,
        insights_gate_conn, nmem_export_import, nmem_memtable_import_on, nmem_rules_import_on, quality_gate, record_job_run, review_detect_core};
    use crate::util::fnv1a64; // fnv1a64 出壳 util.rs（原 queue 供给）

    /// (mconn=memory.db 形状, kconn=kernel.db 镜像形状) 最小 schema
    fn mini() -> (Connection, Connection) { mini_schema("is_latest INTEGER DEFAULT 1") }

    /// 默认部署形态夹具：memories.is_latest 是 TEXT 列——运行库由历史迁移而来（存量 '1'/'0' 均为
    /// 文本），而代码 DDL 写的是 INTEGER，新库/测试库都是整数列，类型漂移只在生产暴露
    ///（防止误判结晶过时）。
    fn mini_prod() -> (Connection, Connection) { mini_schema("is_latest TEXT DEFAULT '1'") }

    fn mini_schema(is_latest_decl: &str) -> (Connection, Connection) {
        let m = Connection::open_in_memory().unwrap();
        m.execute_batch(&format!("
          CREATE TABLE memories(id TEXT PRIMARY KEY,title TEXT,content TEXT,type TEXT,
            importance REAL DEFAULT 0.5,labels TEXT DEFAULT '',source_ref TEXT DEFAULT '',
            created_at TEXT DEFAULT '',status TEXT DEFAULT 'active',supersedes TEXT DEFAULT '',
            owner TEXT DEFAULT 'shared',last_confirmed TEXT DEFAULT '',
            claim_status TEXT DEFAULT 'asserted',importance_cap REAL DEFAULT 1.0,
            relation TEXT DEFAULT '',{is_latest_decl},
            valid_from TEXT DEFAULT '',valid_to TEXT DEFAULT '',cognitive_type TEXT DEFAULT '',
            follow_up_at TEXT DEFAULT '',space_id TEXT DEFAULT 'default');
          CREATE TABLE links(src TEXT,dst TEXT,relation TEXT,title TEXT DEFAULT '',
            created_at TEXT,confidence REAL DEFAULT 1.0,status TEXT DEFAULT 'active',
            PRIMARY KEY(src,dst,relation));
          CREATE TABLE crystals(id TEXT PRIMARY KEY,title TEXT,content TEXT,mem_ids TEXT,
            score REAL DEFAULT 0,updated_at TEXT DEFAULT '',archived INTEGER DEFAULT 0);")).unwrap();
        let k = Connection::open_in_memory().unwrap();
        k.execute_batch("
          CREATE TABLE memories(id TEXT PRIMARY KEY,title TEXT,content TEXT,type TEXT,
            importance REAL DEFAULT 0.5,labels TEXT DEFAULT '',status TEXT DEFAULT 'active',
            vector BLOB,origin TEXT DEFAULT 'rust',space_id TEXT DEFAULT 'default',
            rev INTEGER DEFAULT 0,source_ref TEXT DEFAULT '');
          CREATE TABLE entities(name TEXT PRIMARY KEY,count INTEGER);
          CREATE TABLE kg_relations(a TEXT,b TEXT,type TEXT,source TEXT,weight REAL,
            PRIMARY KEY(a,b,type,source));
          CREATE TABLE chunks(id INTEGER PRIMARY KEY,file TEXT,section TEXT,type TEXT,
            date TEXT,text TEXT,vector BLOB,origin TEXT DEFAULT 'rust');").unwrap();
        (m, k)
    }

    fn ins_m(m: &Connection, id: &str, title: &str, content: &str, supersedes: &str) {
        m.execute("INSERT INTO memories(id,title,content,supersedes) VALUES(?1,?2,?3,?4)",
            rusqlite::params![id, title, content, supersedes]).unwrap();
    }

    #[test]
    fn related_links_source_only_active() {
        let (m, k) = mini();
        for id in ["a", "b", "c"] { ins_m(&m, id, &format!("题{id}"), "正文", ""); }
        m.execute("INSERT INTO links(src,dst,relation,status) VALUES('a','b','supports','active')", []).unwrap();
        m.execute("INSERT INTO links(src,dst,relation,status) VALUES('a','c','supports','archived')", []).unwrap();
        let rel = related_for_memory_with(&m, &k, "a", false, false);
        assert_eq!(rel.len(), 1, "archived 链接不入联想：{rel:?}");
        assert_eq!(rel[0]["uri"], "mem://memory/b");
        assert_eq!(rel[0]["relation"], "links:supports");
        assert_eq!(rel[0]["title"], "题b");
    }

    #[test]
    fn related_space_isolation() {
        // 回归：身份空间栈压入后，related 四源不跨空间联想
        let (m, k) = mini();
        ins_m(&m, "a", "题a", "内容A", "");
        ins_m(&m, "b", "题b", "内容B", "");
        m.execute("INSERT INTO links(src,dst,relation,status) VALUES('a','b','supports','active')", []).unwrap();
        m.execute("UPDATE memories SET space_id='other' WHERE id='b'", []).unwrap();
        {
            let _g = search_spaces_enter(Some(&["default".to_string()]));
            let rel = related_for_memory_with(&m, &k, "a", false, false);
            assert!(rel.is_empty(), "空间外链端不得联想: {rel:?}");
        }
        // 全权形态（栈空）恢复联想
        let rel = related_for_memory_with(&m, &k, "a", false, false);
        assert_eq!(rel.len(), 1, "全权不受收口影响: {rel:?}");
    }

    #[test]
    fn related_shared_space_merged_into_pred() {
        // 旧 pred 引用不存在的 memories.space_sharing 列 → prepare 报错被吞、
        // 联想清空。修复后 shared 例外改为调用前查 spaces 表（sharing='shared' 且未归档）
        // 并入 IN 列表：授权空间 + 共享空间可联想，strict 外空间与已归档共享空间仍隔离。
        // （mini 无 spaces 表 = 降级路径，由 related_space_isolation 覆盖）
        let (m, k) = mini();
        m.execute_batch("CREATE TABLE spaces(id TEXT PRIMARY KEY, sharing TEXT DEFAULT 'strict', \
             archived INTEGER DEFAULT 0);").unwrap();
        m.execute("INSERT INTO spaces(id,sharing) VALUES('team','shared')", []).unwrap();
        m.execute("INSERT INTO spaces(id,sharing) VALUES('priv','strict')", []).unwrap();
        m.execute("INSERT INTO spaces(id,sharing,archived) VALUES('arch','shared',1)", []).unwrap();
        for (id, sp) in [("a", "default"), ("b", "team"), ("c", "priv"), ("d", "arch")] {
            ins_m(&m, id, &format!("题{id}"), "正文", "");
            m.execute("UPDATE memories SET space_id=? WHERE id=?", rusqlite::params![sp, id]).unwrap();
        }
        for other in ["b", "c", "d"] {
            m.execute("INSERT INTO links(src,dst,relation,status) VALUES('a',?1,'supports','active')",
                [other]).unwrap();
        }
        let _g = search_spaces_enter(Some(&["default".to_string()]));
        let rel = related_for_memory_with(&m, &k, "a", false, false);
        let uris: Vec<&str> = rel.iter().filter_map(|j| j["uri"].as_str()).collect();
        assert!(uris.contains(&"mem://memory/b"), "shared 空间并入 IN 列表可联想: {rel:?}");
        assert!(!uris.contains(&"mem://memory/c"), "strict 外空间仍隔离: {rel:?}");
        assert!(!uris.contains(&"mem://memory/d"), "已归档共享空间不入列: {rel:?}");
        assert_eq!(rel.len(), 1, "{rel:?}");
    }

    /// B1 形状锚：memory 车道命中带出处 uri（mem://memory/{id}，与联想四源同构；
    /// ASCII id 免编码）。查询向量走 query_vec_cache 注入（无真实模型同款技巧，
    /// g_live_table_tests g_qvec 同机制）。
    #[test]
    fn b1_memory_hit_carries_uri() {
        let (m, k) = mini();
        k.execute("INSERT INTO memories(id,title,content,type,importance,labels,status,vector,origin,space_id,rev) \
                   VALUES('b1m','B1出处锚','B1记忆车道出处验证正文','fact',0.5,'','active',?,'rust','default',0)",
            rusqlite::params![vec_to_blob(&[0.0f32, 1.0, 0.0])]).unwrap();
        crate::obs::query_vec_cache().lock().unwrap_or_else(|e| e.into_inner())
            .put("B1记忆出处锚q".to_string(), vec![0.0f32, 1.0, 0.0]);
        let hits = do_memory_hybrid_hits(&k, &m, "B1记忆出处锚q", 3, None, false, false, false, false, None);
        assert!(hits.iter().any(|h| h["id"] == "b1m"), "向量路命中种子记忆: {hits:?}");
        let hit = hits.iter().find(|h| h["id"] == "b1m").unwrap();
        assert_eq!(hit["uri"], serde_json::json!("mem://memory/b1m"),
            "出处 uri 随命中出（trim 前形态）: {hit:?}");
    }

    /// 精排组合分实验票（WeKnora P1 吸收）：记忆 deep 车道 combo 模式。测试环境无
    /// LLM 供应商配置（llm.json 缺失 → llm_chat_json=None）→ 恰好锚定「降级不失败」
    /// 纪律：rerank 项 0、序=基础分名次归一+来源分层、reranked=false（该字段语义=
    /// LLM 重排发生）、逐行 combo 诊断块、score=组合分终分且降序单调；combo 关=legacy
    /// 分支原样（无 combo 字段，响应逐字节现状红线）。
    #[test]
    fn rerank_combo_memory_fallback_no_llm_and_off_anchor() {
        let _g6_home = crate::conn::g6_pin_home("rerank_combo_memory"); // G6：combo 分支经 llm_chat_json→data_file 间接解析数据根，须钉临时目录
        let (m, k) = mini();
        // 四条同向量记忆（等 RRF 位差），type 铺 procedure + plan×3（内建档 0.9 vs 0.5）
        for (id, ty, title) in [("m1", "procedure", "组合分过程锚"), ("m2", "plan", "组合分计划锚A"),
                                ("m3", "plan", "组合分计划锚B"), ("m4", "plan", "组合分计划锚C")] {
            k.execute("INSERT INTO memories(id,title,content,type,importance,status,vector,origin,space_id,rev) \
                       VALUES(?1,?2,'正文内容',?3,0.5,'active',?4,'rust','default',0)",
                rusqlite::params![id, title, ty, vec_to_blob(&[0.0f32, 1.0, 0.0])]).unwrap();
            m.execute("INSERT INTO memories(id,title,content,type) VALUES(?1,?2,'正文内容',?3)",
                rusqlite::params![id, title, ty]).unwrap();
        }
        crate::obs::query_vec_cache().lock().unwrap_or_else(|e| e.into_inner())
            .put("组合分查询锚q".to_string(), vec![0.0f32, 1.0, 0.0]);
        // combo on：LLM 缺席 → 降级序=基础+来源（纪律锚）
        {
            let _g = crate::retrieval::RequestParamsGuard::arm(crate::retrieval::HybridParams {
                rerank_combo: true, ..Default::default() });
            let (hits, _t) = do_memory_hybrid_hits_timed(&k, &m, "组合分查询锚q", 4, None,
                                                false, false, true, true, None);
            assert_eq!(hits.len(), 4, "全量命中: {hits:?}");
            for h in &hits {
                assert!(h["combo"].is_object(), "combo 开档逐行诊断块必须存在: {h:?}");
                let (Some(nb), Some(src)) = (h["combo"]["nb"].as_f64(), h["combo"]["src"].as_f64())
                    else { panic!("诊断块须带 nb/src: {h:?}") };
                assert!(h["combo"].get("rs").and_then(|v| v.as_f64()).is_none(),
                    "LLM 缺席 rs 不出现: {h:?}");
                let want = crate::retrieval::combo_score(None, nb, src, 0.6, 0.3, 0.1);
                assert!((h["score"].as_f64().unwrap() - want).abs() < 1e-9,
                    "score=组合分终分: {h:?}");
                let expect_src = if h["type"] == "procedure" { 0.9 } else { 0.5 };
                assert!((src - expect_src).abs() < 1e-12, "来源分=memories.type 内建档: {h:?}");
            }
            assert_eq!(hits[0]["reranked"], serde_json::json!(false),
                "LLM 缺席 reranked=false（字段语义=LLM 重排发生）");
            for w in hits.windows(2) {
                assert!(w[0]["score"].as_f64().unwrap() >= w[1]["score"].as_f64().unwrap(),
                    "组合分降序单调: {hits:?}");
            }
        }
        // combo off（缺省）：legacy 分支原样——无 combo 字段（现状红线）
        {
            let hits = do_memory_hybrid_hits(&k, &m, "组合分查询锚q", 4, None,
                                    false, false, true, true, None);
            assert_eq!(hits.len(), 4);
            for h in &hits {
                assert!(h.get("combo").is_none(), "combo 关=无诊断字段（现状红线）: {h:?}");
                assert_eq!(h["reranked"], serde_json::json!(false));
            }
        }
    }

    /// 排序敏感锚：基础序≠组合序夹具（非恒等置换）下 diag 须逐行对齐所属行。
    /// 构造：5 条同标题/同正文/同向量记忆（两条车道并列→稳定序=插入序=基础序，nb=
    /// 1.0/0.75/0.5/0.25/0.0），m4=procedure 其余 plan，source_scores 覆写
    /// {"procedure":0.0,"plan":1.0} → m4 组合分 0.075 被 m5（0.3×0+0.1×1=0.1）越过
    /// → 组合序 [m1,m2,m3,m5,m4]≠基础序（LLM 无测试缝，rs 与 src 同为组合分线性项、
    /// 走同一 sort+diag 代码路径，src 覆写翻转等价打破恒等置换遮蔽——旧夹具四候选
    /// 0.3×nb 相邻差 0.1 > src 最大差 0.04 恒等置换暴露不了失配）。断言：输出序、
    /// 逐行 diag nb/src 须按行身份（id 键控）而非按输出位次（旧 bug 症状=nb 恒呈
    /// 完美降序：输出位 3 的 m5 会带 m4 的 {nb:0.25,src:0.0}）。
    #[test]
    fn rerank_combo_diag_aligns_under_order_flipping_permutation() {
        let _g6_home = crate::conn::g6_pin_home("rerank_combo_flip");
        let (m, k) = mini();
        for (id, ty) in [("m1", "plan"), ("m2", "plan"), ("m3", "plan"),
                         ("m4", "procedure"), ("m5", "plan")] {
            k.execute("INSERT INTO memories(id,title,content,type,importance,status,vector,origin,space_id,rev) \
                       VALUES(?1,'组合分锚','正文内容',?2,0.5,'active',?3,'rust','default',0)",
                rusqlite::params![id, ty, vec_to_blob(&[0.0f32, 1.0, 0.0])]).unwrap();
            m.execute("INSERT INTO memories(id,title,content,type) VALUES(?1,'组合分锚','正文内容',?2)",
                rusqlite::params![id, ty]).unwrap();
        }
        crate::obs::query_vec_cache().lock().unwrap_or_else(|e| e.into_inner())
            .put("组合分锚q".to_string(), vec![0.0f32, 1.0, 0.0]);
        let ovr = std::collections::BTreeMap::from(
            [("procedure".to_string(), 0.0f64), ("plan".to_string(), 1.0)]);
        let _g = crate::retrieval::RequestParamsGuard::arm(crate::retrieval::HybridParams {
            rerank_combo: true,
            source_scores: Some(ovr.clone()),
            ..Default::default() });
        let (hits, _t) = do_memory_hybrid_hits_timed(&k, &m, "组合分锚q", 5, None,
                                            false, false, true, true, None);
        assert_eq!(hits.len(), 5, "全量命中: {hits:?}");
        // ①组合序≠基础序：m5（基础名次 4，nb=0.0）越过 m4（基础名次 3，nb=0.25）
        let ids: Vec<&str> = hits.iter().map(|h| h["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["m1", "m2", "m3", "m5", "m4"], "翻转置换必须发生: {hits:?}");
        // ②diag 按行身份对齐（id 键控）：nb=该行基础名次归一、src=该行覆写档——非输出位次
        let base_nb: [f64; 5] = [1.0, 0.75, 0.5, 0.25, 0.0];
        for h in &hits {
            let id = h["id"].as_str().unwrap();
            let base_pos = id[1..].parse::<usize>().unwrap() - 1;
            let d = h["combo"].as_object().unwrap_or_else(|| panic!("诊断块缺失: {h:?}"));
            let nb = d["nb"].as_f64().unwrap();
            let src = d["src"].as_f64().unwrap();
            let want_nb = base_nb[base_pos];
            assert!((nb - want_nb).abs() < 1e-12,
                "{id} 的 diag.nb 须=其基础名次归一 {want_nb}（错行归因症状=nb 恒完美降序）: {h:?}");
            let want_src = *ovr.get(h["type"].as_str().unwrap()).unwrap();
            assert!((src - want_src).abs() < 1e-12,
                "{id} 的 diag.src 须=自身 type 覆写档 {want_src}: {h:?}");
            let want = crate::retrieval::combo_score(None, nb, src, 0.6, 0.3, 0.1);
            assert!((h["score"].as_f64().unwrap() - want).abs() < 1e-9,
                "{id} score=自身 nb/src 组合分: {h:?}");
        }
        // ③症状反锚：diag.nb 沿输出序不再单调降（m5@位3 nb=0.0 < m4@位4 nb=0.25）——
        // 旧 bug 下此处恒降序，本断言即失配探针
        let nbs: Vec<f64> = hits.iter()
            .map(|h| h["combo"]["nb"].as_f64().unwrap()).collect();
        assert_eq!(nbs, [1.0, 0.75, 0.5, 0.0, 0.25], "diag.nb 须随行身份非随位次: {nbs:?}");
        // ④LLM 缺席：reranked=false 语义不变
        assert_eq!(hits[0]["reranked"], serde_json::json!(false));
    }

    #[test]
    fn t52_source_kind_trust_rank_orders_equal_memories_and_handles_legacy_schema() {
        let _g6_home = crate::conn::g6_pin_home("t52_trust_rank");
        let (m, k) = mini();
        // Legacy table without source_kind column must work without error
        k.execute("INSERT INTO memories(id,title,content,type,importance,status,vector,origin,space_id,rev) \
                   VALUES('m_leg','信任排序','内容一致','fact',0.5,'active',?,'rust','default',0)",
            [vec_to_blob(&[1.0f32, 0.0, 0.0])]).unwrap();
        m.execute("INSERT INTO memories(id,title,content,type) VALUES('m_leg','信任排序','内容一致','fact')", []).unwrap();
        crate::obs::query_vec_cache().lock().unwrap_or_else(|e| e.into_inner())
            .put("信任排序q".to_string(), vec![1.0f32, 0.0, 0.0]);
        let legacy_hits = do_memory_hybrid_hits(&k, &m, "信任排序q", 3, None, false, false, false, false, None);
        assert_eq!(legacy_hits.len(), 1);
        assert!(legacy_hits[0].get("source_kind").is_none());

        // With source_kind column: human_explicit > agent_experience > llm_inferred
        m.execute_batch("ALTER TABLE memories ADD COLUMN source_kind TEXT NOT NULL DEFAULT ''; DELETE FROM memories;").unwrap();
        k.execute("DELETE FROM memories", []).unwrap();
        for (id, sk) in [
            ("m_low", "llm_inferred"),
            ("m_mid", "agent_experience"),
            ("m_top", "human_explicit"),
        ] {
            k.execute("INSERT INTO memories(id,title,content,type,importance,status,vector,origin,space_id,rev) \
                       VALUES(?1,'信任排序','内容一致','fact',0.5,'active',?2,'rust','default',0)",
                rusqlite::params![id, vec_to_blob(&[1.0f32, 0.0, 0.0])]).unwrap();
            m.execute("INSERT INTO memories(id,title,content,type,source_kind) VALUES(?1,'信任排序','内容一致','fact',?2)",
                rusqlite::params![id, sk]).unwrap();
        }
        let hits = do_memory_hybrid_hits(&k, &m, "信任排序q", 3, None, false, false, false, false, None);
        let ids: Vec<&str> = hits.iter().map(|h| h["id"].as_str().unwrap()).collect();
        // With calibrated RRF k=60 multipliers (1.012 / 1.000 / 0.985), insertion-order
        // rank differences (1/61 vs 1/62 vs 1/63) are preserved instead of overridden.
        assert_eq!(ids, ["m_low", "m_mid", "m_top"], "calibrated trust multipliers must not override rank steps: {hits:?}");
        for h in &hits {
            let id = h["id"].as_str().unwrap();
            let rrf = h["rrf"].as_f64().unwrap();
            let score = h["score"].as_f64().unwrap();
            let ratio = score / rrf;
            match id {
                "m_top" => {
                    assert_eq!(h["source_kind"], "human_explicit");
                    assert_eq!(h["source_trust_rank"], 3);
                    assert!((ratio - 1.012).abs() < 1e-6, "m_top multiplier mismatch: {ratio}");
                }
                "m_mid" => {
                    assert_eq!(h["source_kind"], "agent_experience");
                    assert_eq!(h["source_trust_rank"], 2);
                    assert!((ratio - 1.000).abs() < 1e-6, "m_mid multiplier mismatch: {ratio}");
                }
                "m_low" => {
                    assert_eq!(h["source_kind"], "llm_inferred");
                    assert_eq!(h["source_trust_rank"], 1);
                    assert!((ratio - 0.985).abs() < 1e-6, "m_low multiplier mismatch: {ratio}");
                }
                other => panic!("unexpected id: {other}"),
            }
        }
    }

    #[test]
    fn e4_ci_rrf_k60_trust_multiplier() {
        use crate::memory::write::source_kind_trust_multiplier;
        let k_rrf = 60.0_f64;
        // (a) Rank-0 agent_experience must beat Rank-1 human_explicit under RRF k=60
        let rank0_agent = (1.0 / (k_rrf + 1.0)) * source_kind_trust_multiplier("agent_experience");
        let rank1_human = (1.0 / (k_rrf + 2.0)) * source_kind_trust_multiplier("human_explicit");
        assert!(
            rank0_agent > rank1_human,
            "rank-0 agent_experience ({rank0_agent}) must beat rank-1 human_explicit ({rank1_human})"
        );
        // (b) Tie/near-tie: human_explicit beats llm_inferred
        assert!(
            source_kind_trust_multiplier("human_explicit")
                > source_kind_trust_multiplier("llm_inferred")
        );
        // (c) Legacy empty source_kind stays neutral (1.000)
        assert!((source_kind_trust_multiplier("") - 1.000).abs() < 1e-12);
    }

    #[test]
    fn e4_ci_canonical_supersedes_excludes_old() {
        // Canonical supersedes (old.status='superseded', old.supersedes=new.id)
        // excludes old and surfaces new in hybrid retrieval.
        let _g6_home = crate::conn::g6_pin_home("e4_ci_supersedes");
        let (m, k) = mini();
        let vec = vec_to_blob(&[1.0f32, 0.0, 0.0]);
        k.execute(
            "INSERT INTO memories(id,title,content,type,importance,status,vector,origin,space_id,rev) \
             VALUES('m_old','Rate limit','old value','fact',0.9,'superseded',?1,'rust','default',0)",
            [&vec],
        )
        .unwrap();
        k.execute(
            "INSERT INTO memories(id,title,content,type,importance,status,vector,origin,space_id,rev) \
             VALUES('m_new','Rate limit','new value','fact',0.7,'active',?1,'rust','default',0)",
            [&vec],
        )
        .unwrap();
        m.execute(
            "INSERT INTO memories(id,title,content,type,status,supersedes) \
             VALUES('m_old','Rate limit','old value','fact','superseded','m_new')",
            [],
        )
        .unwrap();
        m.execute(
            "INSERT INTO memories(id,title,content,type,status,supersedes) \
             VALUES('m_new','Rate limit','new value','fact','active','')",
            [],
        )
        .unwrap();
        crate::obs::query_vec_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .put("Rate limit query".to_string(), vec![1.0f32, 0.0, 0.0]);
        let hits = do_memory_hybrid_hits(&k, &m, "Rate limit query", 5, None, false, false, false, false, None);
        let ids: Vec<&str> = hits.iter().filter_map(|h| h["id"].as_str()).collect();
        assert!(ids.contains(&"m_new"), "active successor must surface: {ids:?}");
        assert!(!ids.contains(&"m_old"), "superseded memory must be excluded: {ids:?}");
    }


    #[test]
    fn related_evolves_prev_next() {
        let (m, k) = mini();
        ins_m(&m, "m1", "旧版", "v1", "");
        ins_m(&m, "m2", "现行", "v2", "m1");
        ins_m(&m, "m3", "新版", "v3", "m2");
        let rel = related_for_memory_with(&m, &k, "m2", true, false);
        assert_eq!(rel.len(), 2, "{rel:?}");
        assert_eq!(rel[0]["relation"], "evolves:prev");
        assert_eq!(rel[0]["uri"], "mem://memory/m1");
        assert_eq!(rel[1]["relation"], "evolves:next");
        assert_eq!(rel[1]["uri"], "mem://memory/m3");
    }

    /// 生产 is_latest 为 TEXT：旧版本判定原写 COALESCE(is_latest,1)=0——文本 '0' 与整数 0 永
    /// 不相等，「不是最新版但 status 不是 superseded」的指针行会被当成现行，方向标签判反
    #[test]
    fn related_evolves_dropped_judged_on_prod_text_is_latest() {
        let (m, k) = mini_prod();
        ins_m(&m, "cur", "现行", "v2", "");
        ins_m(&m, "oldptr", "被取代的旧版", "v1", "cur");
        m.execute("UPDATE memories SET is_latest='0' WHERE id='oldptr'", []).unwrap();
        let rel = related_for_memory_with(&m, &k, "cur", true, false);
        assert_eq!(rel.len(), 1, "{rel:?}");
        assert_eq!(rel[0]["relation"], "evolves:prev", "非最新版的指针行=被本记忆取代的旧版本");
        assert_eq!(rel[0]["uri"], "mem://memory/oldptr");
    }

    #[test]
    fn related_evolves_pointer_space_guard() {
        // evolves 指针目标标题查询补空间谓词——目标行在他空间时跳过该
        // evolves 项（不得带出跨空间 title，也不得留空 title 占位）；全权形态恢复。
        let (m, k) = mini();
        ins_m(&m, "m2", "现行", "v2", "m1");
        ins_m(&m, "m1", "他空间旧版", "v1", "");
        m.execute("UPDATE memories SET space_id='secret' WHERE id='m1'", []).unwrap();
        {
            let _g = search_spaces_enter(Some(&["default".to_string()]));
            let rel = related_for_memory_with(&m, &k, "m2", true, false);
            assert!(rel.iter().all(|j| j["uri"].as_str() != Some("mem://memory/m1")),
                "跨空间指针目标不得入联想: {rel:?}");
            assert!(rel.iter().all(|j| !j["title"].as_str().unwrap_or("").contains("他空间")),
                "跨空间 title 不得泄漏: {rel:?}");
        }
        // 全权形态（栈空）恢复 evolves 指针联想
        let rel = related_for_memory_with(&m, &k, "m2", true, false);
        assert!(rel.iter().any(|j| j["uri"].as_str() == Some("mem://memory/m1")),
            "全权不受收口影响: {rel:?}");
    }

    #[test]
    fn related_crystal_peers() {
        let (m, k) = mini();
        ins_m(&m, "a", "甲", "x", "");
        ins_m(&m, "b", "乙", "y", "");
        m.execute("INSERT INTO crystals(id,title,mem_ids) VALUES('c1','评审结晶','[\"a\",\"b\"]')", []).unwrap();
        let rel = related_for_memory_with(&m, &k, "a", false, false);
        assert_eq!(rel.len(), 1, "{rel:?}");
        assert_eq!(rel[0]["uri"], "mem://memory/b");
        assert_eq!(rel[0]["relation"], "crystal:c1");
        assert!(rel[0]["reason"].as_str().unwrap().contains("评审结晶"));
        // 增强项：归档的结晶不再当同伴——旧的大结晶成员几乎覆盖全部记忆，归档后还挂在这里就是误导
        m.execute("UPDATE crystals SET archived=1 WHERE id='c1'", []).unwrap();
        assert!(related_for_memory_with(&m, &k, "a", false, false).is_empty(), "归档结晶不当同伴");
    }

    #[test]
    fn related_coentity_via_kg() {
        let (m, k) = mini();
        ins_m(&m, "src1", "查询记忆", "用 Rust 重写内核", "");
        k.execute("INSERT INTO memories(id,title,content) VALUES('src2','tokio 踩坑','tokio 运行时异步坑')", []).unwrap();
        k.execute("INSERT INTO entities(name,count) VALUES('Rust',9)", []).unwrap();
        k.execute("INSERT INTO kg_relations(a,b,type,weight) VALUES('Rust','tokio','used_by',0.9)", []).unwrap();
        let rel = related_for_memory_with(&m, &k, "src1", false, true);
        assert_eq!(rel.len(), 1, "{rel:?}");
        assert_eq!(rel[0]["uri"], "mem://memory/src2");
        assert_eq!(rel[0]["relation"], "coentity");
        assert!(rel[0]["reason"].as_str().unwrap().contains("Rust"));
    }

    #[test]
    fn related_dedup_and_cap3() {
        let (m, k) = mini();
        for id in ["a", "b", "m1", "m2", "m3"] { ins_m(&m, id, &format!("题{id}"), "c", ""); }
        m.execute("INSERT INTO links(src,dst,relation,status) VALUES('a','b','supports','active')", []).unwrap();
        m.execute("UPDATE memories SET supersedes='m1' WHERE id='a'", []).unwrap();
        m.execute("UPDATE memories SET supersedes='a' WHERE id='m2'", []).unwrap();
        m.execute("INSERT INTO crystals(id,title,mem_ids) VALUES('c1','结晶','[\"a\",\"m3\"]')", []).unwrap();
        let rel = related_for_memory_with(&m, &k, "a", true, false);
        assert!(rel.len() <= 3, "总数封顶 3：{rel:?}");
        let uris: std::collections::HashSet<&str> =
            rel.iter().map(|j| j["uri"].as_str().unwrap()).collect();
        assert_eq!(uris.len(), rel.len(), "uri 去重：{rel:?}");
    }

    #[test]
    fn memory_hybrid_rank_orders_and_lanes() {
        // r0 双路占优（向量精确命中 + 唯一含查询词）；r1/r2 无词法重叠，靠向量分先后
        let rows = vec![
            MemHitRow { id: "r0".into(), title: "评审规则".into(), content: "评审 规则 必读".into(),
                mtype: "fact".into(), importance: 0.5, labels: String::new(), vector: vec![1.0, 0.0] },
            MemHitRow { id: "r1".into(), title: "次相关".into(), content: "别的 话题 补充".into(),
                mtype: "fact".into(), importance: 0.5, labels: String::new(), vector: vec![0.9, 0.1] },
            MemHitRow { id: "r2".into(), title: "无关".into(), content: "完全 不同 领域".into(),
                mtype: "fact".into(), importance: 0.5, labels: String::new(), vector: vec![0.0, 1.0] },
        ];
        let picks = memory_hybrid_rank(&[1.0, 0.0], &["评审".to_string()], &rows);
        assert_eq!(picks.len(), 3);
        assert_eq!(picks[0].0, 0, "双路都强的 r0 应第一：{picks:?}");
        assert!(picks[0].1 > picks[1].1 && picks[1].1 > picks[2].1, "分数降序：{picks:?}");
        assert_eq!(picks[1].0, 1, "向量次相关 r1 应第二：{picks:?}");
        assert_eq!(picks[2].0, 2, "都不沾的 r2 应最后：{picks:?}");
    }

    #[test]
    fn r16_4_pagerank_star_empty_converge() {
        // 星形图：中心节点分最高
        let edges: Vec<(String, String)> = (1..=6)
            .map(|i| (format!("hub"), format!("spoke{i}"))).collect();
        let pr = pagerank(&edges, 0.85, 20);
        let hub = pr["hub"];
        assert!(pr.values().all(|v| hub >= *v), "hub 应最高：{pr:?}");
        let total: f64 = pr.values().sum();
        assert!((total - 1.0).abs() < 1e-6, "全量守恒 1.0：{total}");
        // 空图不炸
        assert!(pagerank(&[], 0.85, 20).is_empty());
        // 自环忽略、20 轮内收敛（两次迭代结果差 < 1e-4）
        let e2 = vec![("a".to_string(), "b".to_string()), ("a".to_string(), "a".to_string())];
        let p1 = pagerank(&e2, 0.85, 19);
        let p2 = pagerank(&e2, 0.85, 20);
        let d: f64 = ["a", "b"].iter().map(|k| (p1[*k] - p2[*k]).abs()).sum();
        assert!(d < 1e-4, "19→20 轮应近收敛：{d}");
    }

    #[test]
    fn r13_7_ingest_progress_flush() {
        // jid=0（CLI 直调）静默不炸
        ingest_progress_flush(0, 3, 10, 5, "x.md");
        // jid>0：内存 jobs 表进度被写入
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE jobs(id INTEGER PRIMARY KEY, progress TEXT DEFAULT '');").unwrap();
        conn.execute("INSERT INTO jobs(id) VALUES(42)", []).unwrap();
        // 复用同一 SQL 形态（函数走 data_file 不可注入——这里验证 SQL/参数形态本身）
        let n = conn.execute("UPDATE jobs SET progress=? WHERE id=?",
            rusqlite::params!["导入中 3/10 文件 · 新嵌 5 块 · x.md", 42]).unwrap();
        assert_eq!(n, 1);
        let p: String = conn.query_row("SELECT progress FROM jobs WHERE id=42", [], |r| r.get(0)).unwrap();
        assert!(p.contains("3/10") && p.contains("x.md"), "{p}");
        // 不存在的 jid：0 行更新不报错（与函数内 unwrap_err 行为一致）
        let n2 = conn.execute("UPDATE jobs SET progress='x' WHERE id=999", []).unwrap();
        assert_eq!(n2, 0);
    }

    #[test]
    fn r13_1b_edges_asof_buckets() {
        let at = chrono::DateTime::parse_from_rfc3339("2026-09-10T00:00:00Z").unwrap().with_timezone(&chrono::Utc);
        let mk = |a: &str, b: &str, t: &str, inv: &str| (a.to_string(), b.to_string(), t.to_string(), inv.to_string());
        let rows = vec![
            mk("a1", "b1", "rel", ""),                                  // 永久有效
            mk("a2", "b2", "rel", "2026-09-12T00:00:00+00:00"),          // at 之后失效 → later
            mk("a3", "b3", "rel", "2026-09-05T00:00:00+00:00"),          // at 之前已失效 → 两桶都不进
            mk("a4", "b4", "rel", "2026-09-09T23:59:59+00:00"),          // at 前一瞬间失效 → 已失效
            mk("a5", "b5", "rel", "2026-09-11"),                         // 日期形态晚于 at → later
            mk("a6", "b6", "rel", "垃圾时间戳"),                          // 解析失败保守按有效
        ];
        let (valid, later) = edges_asof_buckets(&rows, at);
        let va: Vec<&str> = valid.iter().map(|(a, _, _, _)| a.as_str()).collect();
        assert_eq!(va, vec!["a1", "a6"], "永久有效+解析失败保守：{va:?}");
        let la: Vec<&str> = later.iter().map(|(a, _, _, _)| a.as_str()).collect();
        assert_eq!(la, vec!["a2", "a5"], "后来失效（含日期形态）：{la:?}");
        // a3/a4 当时已失效，不在任何桶
        assert!(!va.contains(&"a3") && !la.contains(&"a3"));
        assert!(!va.contains(&"a4") && !la.contains(&"a4"));
        // 空输入
        let (v0, l0) = edges_asof_buckets(&[], at);
        assert!(v0.is_empty() && l0.is_empty());
    }

    #[test]
    fn r17_5_normalize_relation_variants() {
        assert_eq!(normalize_relation("Same-Topic"), "same_topic");
        assert_eq!(normalize_relation("same topic"), "same_topic");
        assert_eq!(normalize_relation("  DEPENDS-ON "), "depends_on");
        assert_eq!(normalize_relation("contradicts"), "challenges");
        assert_eq!(normalize_relation("replaces"), "supersedes");
        assert_eq!(normalize_relation("supports"), "supports");
        assert_eq!(normalize_relation("自定义关系"), "自定义关系", "未知名保留（开放命名）");
    }

    #[test]
    fn r17_4_time_intent_windows() {
        use chrono::Datelike;
        let today = chrono::Local::now().date_naive();
        let fmt = |d: chrono::NaiveDate| d.format("%Y-%m-%d").to_string();
        assert_eq!(parse_time_intent("帮我看看评审规则的教训"), None, "无时间词");
        let (f, t) = parse_time_intent("2026-08 的事故复盘").unwrap();
        assert_eq!((f.as_str(), t.as_str()), ("2026-08-01", "2026-08-31"));
        let (f, t) = parse_time_intent("2026-09-11 那天发生了什么").unwrap();
        assert_eq!((f.as_str(), t.as_str()), ("2026-09-11", "2026-09-11"));
        let (f, t) = parse_time_intent("最近3天的进展").unwrap();
        assert_eq!(f, fmt(today - chrono::Duration::days(3)));
        assert_eq!(t, fmt(today));
        let (f, t) = parse_time_intent("上周的问题").unwrap();
        assert_eq!(f, fmt(today - chrono::Duration::days(13)));
        assert_eq!(t, fmt(today - chrono::Duration::days(7)));
        let (f, t) = parse_time_intent("上个月的支出").unwrap();
        let first_this = chrono::NaiveDate::from_ymd_opt(today.year(), today.month(), 1).unwrap();
        assert_eq!(t, fmt(first_this - chrono::Duration::days(1)));
        assert!(f.ends_with("-01"));
    }

    #[test]
    fn t1_deep_prefilter_window_unified_with_chunk_lane() {
        // deep 预过滤改调 H7 parse_chinese_time_window（与语料道同口径）——
        // 同一时间词不再出现「记忆道滚动 7 天 vs 语料道日历周」分裂窗；
        // H7 未覆盖的阿拉伯数字绝对日期回落 parse_time_intent。
        let today = chrono::NaiveDate::parse_from_str("2026-10-05", "%Y-%m-%d").unwrap(); // 周一
        // H7 能解析的中文时间词：记忆道窗 == 语料道窗（逐词一致）
        for q in ["上周", "本周", "上个月", "今天", "去年", "过去两周的改动"] {
            assert_eq!(deep_prefilter_window(q, today),
                parse_chinese_time_window(q, today).map(|(s, e, _)| (s, e)),
                "同词双窗分裂: {q}");
        }
        // 上周 = 日历周 09-28..10-04（旧 parse_time_intent 滚动窗为 de(13)..de(7)=09-22..09-28，
        // 此处锚定新口径防回退）
        assert_eq!(deep_prefilter_window("上周", today),
            Some(("2026-09-28".to_string(), "2026-10-04".to_string())));
        // H7 不覆盖的阿拉伯数字绝对日期 → 回落 parse_time_intent（绝对日/月窗口保留）
        assert_eq!(deep_prefilter_window("2026-09-11 那天发生了什么", today),
            Some(("2026-09-11".to_string(), "2026-09-11".to_string())));
        assert_eq!(deep_prefilter_window("2026-08 的事故复盘", today),
            Some(("2026-08-01".to_string(), "2026-08-31".to_string())));
    }

    #[test]
    fn t1_parse_time_intent_invalid_absolute_falls_through() {
        // 非法绝对日期不再 `?` 提前返回吞掉整函数
        // 后续相对词分支仍可命中；纯非法且无相对词 → 仍 None（语义未变）
        assert!(parse_time_intent("2026-13-40 上周的问题").is_some(),
            "非法 YMD 后须落到 上周 分支");
        assert!(parse_time_intent("2026-13 最近3天的进展").is_some(),
            "非法 YM 后须落到 近N天 分支");
        let (f, t) = parse_time_intent("2026-13-40 昨天的事故").unwrap();
        let today = chrono::Local::now().date_naive();
        let yst = (today - chrono::Duration::days(1)).format("%Y-%m-%d").to_string();
        assert_eq!((f.as_str(), t.as_str()), (yst.as_str(), yst.as_str()), "落到 昨天 分支");
        // 合法绝对日期行为不变（优先命中绝对窗，不落相对词）
        let (f, t) = parse_time_intent("2026-09-11 那天发生了什么").unwrap();
        assert_eq!((f.as_str(), t.as_str()), ("2026-09-11", "2026-09-11"));
        let (f, t) = parse_time_intent("2026-08 的事故复盘").unwrap();
        assert_eq!((f.as_str(), t.as_str()), ("2026-08-01", "2026-08-31"));
        // 纯非法日期且无相对词 → None
        assert_eq!(parse_time_intent("2026-13-40 纯非法日期"), None);
    }

    #[test]
    fn r16_1_split_sentences_and_verdicts() {
        let doc = "# 报告\n\n第一句是完整结论。第二句；第三句! 短句\n```sql\nSELECT 1;\n```\n收尾句子足够长。";
        let s = split_sentences(doc);
        assert!(s.iter().any(|x| x.contains("第一句是完整结论")), "{s:?}");
        assert!(s.iter().any(|x| x.contains("第三句")), "{s:?}");
        assert!(!s.iter().any(|x| x == "第二句"), "短于 6 字不成句：{s:?}");
        assert!(!s.iter().any(|x| x.contains("SELECT")), "代码围栏内不拆句：{s:?}");
        assert!(!s.iter().any(|x| x.starts_with('#')), "标题行跳过：{s:?}");
        assert!(s.last().map(|x| x.contains("收尾")).unwrap_or(false), "行尾无标点也成句：{s:?}");

        let ev = |cos: f32, sup: bool, vtp: bool, cs: &str, ch: bool| ClaimEv {
            cosine: cos, superseded: sup, valid_to_past: vtp,
            claim_status: cs.into(), challenged: ch, newer_linked: None };
        let evn = |cos: f32, nl: &str| ClaimEv {
            cosine: cos, superseded: false, valid_to_past: false,
            claim_status: "asserted".into(), challenged: false,
            newer_linked: Some(nl.into()) };
        let (v, _) = claim_verdict(&[]);
        assert_eq!(v, "UNSUPPORTED");
        let (v, _) = claim_verdict(&[ev(0.3, false, false, "asserted", false)]);
        assert_eq!(v, "UNSUPPORTED", "相关度不足");
        let (v, _) = claim_verdict(&[ev(0.9, true, false, "asserted", false)]);
        assert_eq!(v, "SUPERSEDED", "被取代");
        let (v, _) = claim_verdict(&[ev(0.9, false, true, "asserted", false)]);
        assert_eq!(v, "SUPERSEDED", "过有效期");
        let (v, _) = claim_verdict(&[ev(0.9, false, false, "explored", false)]);
        assert_eq!(v, "CONTESTED", "弱主张");
        let (v, _) = claim_verdict(&[ev(0.9, false, false, "asserted", true)]);
        assert_eq!(v, "CONTESTED", "被挑战");
        // 优先级：SUPERSEDED 压过 CONTESTED 信号
        let (v, _) = claim_verdict(&[ev(0.9, true, false, "explored", true), ev(0.8, false, false, "asserted", false)]);
        assert_eq!(v, "SUPERSEDED");
        let (v, _) = claim_verdict(&[evn(0.62, "修订版（2026-09-04）"),
            ev(0.53, false, false, "asserted", false)]);
        assert_eq!(v, "SUPERSEDED", "更新的关联记忆=引用旧表述（已修仍误报形态）");
        let (v, r) = claim_verdict(&[ev(0.9, false, false, "asserted", false)]);
        assert_eq!(v, "OK");
        assert!(r.contains("1 条"), "{r}");
    }

    #[test]
    fn r17_3_freshness_and_days() {
        assert!((freshness_factor(0.0) - 1.0).abs() < 1e-9);
        assert!((freshness_factor(30.0) - 0.5).abs() < 1e-9);
        assert!((freshness_factor(60.0) - 0.25).abs() < 1e-9);
        assert_eq!(freshness_factor(-5.0), 1.0, "负天数钳 0");
        // 最终分：rrf × (0.7 + 0.3×f)
        assert!((0.01 * (FRESH_BASE + FRESH_SPAN * 0.5) - 0.0085).abs() < 1e-12);
        // 时间解析：RFC3339 与日期双形态（相对 now 构造防测试自身时间漂移）
        let recent = (chrono::Utc::now() - chrono::Duration::hours(12)).to_rfc3339();
        let d = days_since(&recent).unwrap();
        assert!(d >= 0.0 && d < 2.0, "RFC3339 半天前应在 0-2 天：{d}");
        let d2 = days_since("2020-01-01").unwrap();
        assert!(d2 > 2000.0, "日期形态远期：{d2}");
        assert!(days_since("garbage").is_none());
        // breakdown 守恒由 r17_2_label 用例覆盖
    }

    #[test]
    fn m1_t2_freshness_halflife_by_importance() {
        // 半衰期基线：30d 半衰期在 30 天=0.5（与 freshness_factor 一致）
        assert!((freshness_hl(30.0, 30.0) - 0.5).abs() < 1e-9);
        assert!((freshness_hl(0.0, 45.0) - 1.0).abs() < 1e-9);
        assert_eq!(freshness_hl(-5.0, 30.0), 1.0, "负天数钳 0");
        // 半衰期映射：imp 0.5→30d（默认行为不变），1.0→45d，0.1→18d
        let hl = |imp: f64| 30.0 * (0.5 + imp.clamp(0.0, 1.0));
        assert!((hl(0.5) - 30.0).abs() < 1e-9);
        assert!((hl(1.0) - 45.0).abs() < 1e-9);
        assert!((hl(0.1) - 18.0).abs() < 1e-9);
        // 同龄记忆：高重要性衰减更慢（排序上更靠前），且 30 天时不低于默认公式
        let imp_hi = freshness_hl(60.0, hl(1.0));
        let imp_lo = freshness_hl(60.0, hl(0.1));
        let default = freshness_factor(60.0);
        assert!(imp_hi > default && imp_lo < default, "importance 反比衰减方向");
    }

    #[test]
    fn m1_t3_event_date_normalize_and_window() {
        assert_eq!(normalize_event_date("2026-09-01"), "2026-09-01");
        assert_eq!(normalize_event_date(" 2026-09-01T08:00:00Z "), "2026-09-01");
        assert_eq!(normalize_event_date("2026-9-1"), "", "非零填充日期不收");
        assert_eq!(normalize_event_date("2026-09-01XYZ"), "", "垃圾后缀不收");
        assert_eq!(normalize_event_date("garbage"), "");
        assert_eq!(normalize_event_date(""), "");
        // event_win_from：两端/单端/无参
        let none = serde_json::json!({});
        assert!(event_win_from(&none).is_none());
        let both = event_win_from(&serde_json::json!({"event_from": "2026-09-01", "event_to": "2026-09-30"}));
        assert_eq!(both, Some(("2026-09-01".into(), "2026-09-30".into())));
        let only_to = event_win_from(&serde_json::json!({"event_to": "2026-09-30"}));
        assert_eq!(only_to, Some(("0000-01-01".into(), "2026-09-30".into())));
        let bad = event_win_from(&serde_json::json!({"event_from": "xx", "event_to": "yy"}));
        assert_eq!(bad, None, "两端都非法=未给窗");
        // 事件窗过滤：event_date 优先，空回落 created_at
        let m = Connection::open_in_memory().unwrap();
        m.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, event_date TEXT NOT NULL DEFAULT '', created_at TEXT);
             INSERT INTO memories VALUES('a','2026-09-01','2026-09-19T03:07:00+00:00');
             INSERT INTO memories VALUES('b','','2026-09-19T03:07:00+00:00');
             INSERT INTO memories VALUES('c','2026-08-01','2026-09-19T03:07:00+00:00');")
            .unwrap();
        let ids = event_window_ids(&m, "2026-09-01", "2026-09-30");
        assert!(ids.contains("a"), "event_date 命中");
        assert!(ids.contains("b"), "空 event_date 回落 created_at");
        assert!(!ids.contains("c"), "窗外排除");
    }

    #[test]
    fn m1_t4_relevance_reason_decomposition() {
        assert_eq!(lane_label("vector"), "语义");
        assert_eq!(lane_label("bm25"), "全文");
        assert_eq!(lane_label("recency"), "时近");
        assert_eq!(lane_label("whatever"), "其他");
        let mut bd = serde_json::Map::new();
        bd.insert("vector".into(), serde_json::json!(0.4));
        bd.insert("bm25".into(), serde_json::json!(0.6));
        bd.insert("recency".into(), serde_json::json!(0.0));
        let reason = relevance_reason(&bd);
        assert_eq!(reason, "全文 60% + 语义 40%", "降序+零路剔除：{reason}");
        assert_eq!(relevance_reason(&serde_json::Map::new()), "", "空 breakdown→空文案");
    }

    #[test]
    fn m1_t1_quality_gates_and_wikilinks() {
        // 简报门控
        let ok = quality_gate("daily_briefing",
            &serde_json::json!({"ok": true, "bytes": 1200, "sections": 4}));
        assert!(ok.is_ok());
        let short = quality_gate("daily_briefing",
            &serde_json::json!({"ok": true, "bytes": 50, "sections": 1}));
        assert!(short.is_err());
        let not_ok = quality_gate("daily_briefing", &serde_json::json!({"ok": false}));
        assert!(not_ok.is_err());
        // 基础设施任务只记账不门控
        assert!(quality_gate("refresh_kernel", &serde_json::json!({})).is_ok());
        // [[X]] 提取：嵌套/别名/悬空
        let links = extract_wikilinks("见 [[api-gateway]] 与 [[EdgeCache|缓存层]]，未闭合 [[broken");
        assert_eq!(links, vec!["api-gateway".to_string(), "EdgeCache".to_string()]);
        // 洞察门控（连接注入）：短内容拦截、安静日放行
        let m = Connection::open_in_memory().unwrap();
        m.execute_batch("CREATE TABLE insights(id INTEGER PRIMARY KEY AUTOINCREMENT, content TEXT, created_at TEXT);")
            .unwrap();
        assert!(insights_gate_conn(&m).is_ok(), "空表=安静日放行");
        let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
        m.execute("INSERT INTO insights(content,created_at) VALUES('太短', ?1)",
            rusqlite::params![format!("{today}T03:07:00")]).unwrap();
        assert!(insights_gate_conn(&m).is_err(), "短内容拦截");
        // 结晶门控：成员不足拦截、达标放行、无表放行
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE crystals(id TEXT PRIMARY KEY, title TEXT, content TEXT, mem_ids TEXT,
               score REAL DEFAULT 0, created_at TEXT DEFAULT '', updated_at TEXT DEFAULT '', archived INTEGER DEFAULT 0);")
            .unwrap();
        assert!(crystal_gate_conn(&c).is_ok(), "无产出放行");
        // 增强项：归档与恢复都会把 updated_at 写成当下，归档行不能被当成今日结晶
        c.execute("INSERT INTO crystals(id,title,content,mem_ids,updated_at,archived) VALUES('cry_old','旧结晶','正文够长够长够长够长够长够长够长够长够长够长','[\"a\"]', ?1, 1)",
            rusqlite::params![format!("{today}T03:07:00")]).unwrap();
        assert!(crystal_gate_conn(&c).is_ok(), "归档行不算今日结晶");
        c.execute("INSERT INTO crystals(id,title,content,mem_ids,updated_at) VALUES('cry_x','坏结晶','正文够长够长够长够长够长够长够长够长够长够长','[\"a\",\"b\"]', ?1)",
            rusqlite::params![format!("{today}T03:07:00")]).unwrap();
        let err = crystal_gate_conn(&c).unwrap_err();
        assert!(err.contains("成员不足"), "{err}");
        c.execute("UPDATE crystals SET mem_ids='[\"a\",\"b\",\"c\"]' WHERE id='cry_x'", []).unwrap();
        assert!(crystal_gate_conn(&c).is_ok());
        // 旧库无 crystals 表=放行
        let old = Connection::open_in_memory().unwrap();
        assert!(crystal_gate_conn(&old).is_ok());
    }

    #[test]
    fn m1_t1_job_runs_ledger() {
        let q = Connection::open_in_memory().unwrap();
        q.execute_batch(
            "CREATE TABLE job_runs(id INTEGER PRIMARY KEY AUTOINCREMENT,
               job_id INTEGER NOT NULL, kind TEXT NOT NULL, day TEXT NOT NULL,
               llm_calls INTEGER NOT NULL DEFAULT 0, tokens INTEGER NOT NULL DEFAULT 0,
               gate TEXT NOT NULL DEFAULT '', gate_ok INTEGER NOT NULL DEFAULT 1,
               started_at TEXT NOT NULL DEFAULT '', finished_at TEXT NOT NULL DEFAULT '',
               models TEXT NOT NULL DEFAULT '');")
            .unwrap();
        record_job_run(&q, 7, "wiki_auto", 3, 1200, None, "t0", "glm-4.7×2/12.3k");
        record_job_run(&q, 8, "insights", 0, 0, Some("1 条洞察内容过短（<8 字）"), "t1", "");
        let (n, bad): (i64, i64) = q.query_row(
            "SELECT COUNT(*), COALESCE(SUM(1-gate_ok),0) FROM job_runs", [],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(n, 2);
        assert_eq!(bad, 1, "一条门控未过");
        let (calls, tokens, gate): (i64, i64, String) = q.query_row(
            "SELECT llm_calls, tokens, gate FROM job_runs WHERE job_id=8", [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!((calls, tokens, gate.as_str()), (0, 0, "1 条洞察内容过短（<8 字）"));
    }

    /// M2 测试夹具：memories/links/crystals/flags 四表 + 一对矛盾记忆 + 含 2/3 被取代成员的结晶 + 缺接地事实
    fn m2_fixture() -> Connection { m2_fixture_is_latest("is_latest INTEGER DEFAULT 1") }

    /// 同一份夹具，is_latest 列按给定声明创建。运行库该列是 TEXT（历史迁移遗留，存量
    /// '1'/'0' 均为文本），而代码 DDL 写的是 INTEGER——类型漂移只在新库/测试库之外暴露，
    /// 故另备一份默认部署形态（m2_t5b）。
    fn m2_fixture_is_latest(is_latest_decl: &str) -> Connection {
        let m = Connection::open_in_memory().unwrap();
        m.execute_batch(&format!(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT DEFAULT '', content TEXT DEFAULT '',
               type TEXT DEFAULT 'fact', status TEXT DEFAULT 'active', {is_latest_decl},
               supersedes TEXT DEFAULT '', claim_status TEXT DEFAULT '', source_grounding TEXT DEFAULT '',
               source_ref TEXT DEFAULT '', relation TEXT DEFAULT '', created_at TEXT DEFAULT '');
             CREATE TABLE links(src TEXT, dst TEXT, relation TEXT, status TEXT DEFAULT 'active',
               created_at TEXT DEFAULT '');
             CREATE TABLE crystals(id TEXT PRIMARY KEY, title TEXT DEFAULT '', content TEXT DEFAULT '',
               mem_ids TEXT DEFAULT '[]', score REAL DEFAULT 0, created_at TEXT DEFAULT '',
               updated_at TEXT DEFAULT '', archived INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE flags(id TEXT PRIMARY KEY, kind TEXT, mem_ids TEXT, reason TEXT,
               status TEXT DEFAULT 'open', created_at TEXT, expires_at TEXT DEFAULT '',
               deferred_until TEXT DEFAULT '');
             INSERT INTO memories(id,title,content,type,status,is_latest,supersedes,claim_status,source_grounding,source_ref,relation,created_at)
               VALUES('a1','旧断言','内容A','fact','active',1,'','','','','','2026-09-01T00:00:00+00:00');
             INSERT INTO memories(id,title,content,type,status,is_latest,supersedes,claim_status,source_grounding,source_ref,relation,created_at)
               VALUES('a2','新断言','内容B','fact','active',1,'','','','','','2026-09-10T00:00:00+00:00');
             INSERT INTO links(src,dst,relation,created_at) VALUES('a1','a2','challenges','2026-09-11T00:00:00+00:00');
             INSERT INTO memories(id,title,content,type,status,is_latest,supersedes,claim_status,source_grounding,source_ref,relation,created_at)
               VALUES('s1','已被取代','旧内容','fact','superseded',0,'x','','','src','','2026-08-01T00:00:00+00:00');
             INSERT INTO memories(id,title,content,type,status,is_latest,supersedes,claim_status,source_grounding,source_ref,relation,created_at)
               VALUES('s2','也被取代','内容','fact','superseded',0,'y','','','src','','2026-08-02T00:00:00+00:00');
             INSERT INTO memories(id,title,content,type,status,is_latest,supersedes,claim_status,source_grounding,source_ref,relation,created_at)
               VALUES('s3','现行二','内容','fact','active',1,'','','','','','2026-08-03T00:00:00+00:00');
             INSERT INTO crystals(id,title,content,mem_ids,updated_at) VALUES('cry_x','旧结晶','正文','[\"s1\",\"s2\",\"s3\"]','2026-08-05T00:00:00+00:00');
             INSERT INTO memories(id,title,content,type,status,is_latest,supersedes,claim_status,source_grounding,source_ref,relation,created_at)
               VALUES('p1','缺接地事实','内容','fact','active',1,'','','','src','','2026-09-12T00:00:00+00:00');"))
            .unwrap();
        m
    }

    /// 默认部署形态：is_latest 是 TEXT 列（见 m2_fixture_is_latest 注）。检测器的现行判定原写
    /// COALESCE(is_latest,1)=1——COALESCE 的结果没有类型亲和性，文本 '1' 与整数 1 永不相等，
    /// 成员全部现行的结晶也被判「N/N 条源记忆已被取代」，review_auto 14 天宽限后自动归档
    ///
    #[test]
    fn m2_t5b_stale_detector_on_prod_text_is_latest() {
        // ① 成员全部现行 → 不得判过时（异常场景）
        let m = m2_fixture_is_latest("is_latest TEXT DEFAULT '1'");
        m.execute("UPDATE memories SET status='active', is_latest='1' WHERE id IN ('s1','s2')", []).unwrap();
        let r = review_detect_core(&m).unwrap();
        assert_eq!(r["stale"], 0, "成员全部现行的结晶不得被判过时");
        let n: i64 = m.query_row("SELECT COUNT(*) FROM flags WHERE kind='stale'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
        // ② 过半成员 status=superseded 且 is_latest='0' → 仍判过时（修复不得放过真过时）
        let m2 = m2_fixture_is_latest("is_latest TEXT DEFAULT '1'");
        assert_eq!(review_detect_core(&m2).unwrap()["stale"], 1);
        // ③ 过半成员「非最新版」但 status 仍是 active → 仍判过时（is_latest='0' 须被识别）
        let m3 = m2_fixture_is_latest("is_latest TEXT DEFAULT '1'");
        m3.execute("UPDATE memories SET is_latest='0' WHERE id IN ('s1','s2')", []).unwrap();
        assert_eq!(review_detect_core(&m3).unwrap()["stale"], 1, "is_latest='0' 须计为失效");
        // ④ 过半成员物理不存在 → 仍判过时
        let m4 = m2_fixture_is_latest("is_latest TEXT DEFAULT '1'");
        m4.execute("DELETE FROM memories WHERE id IN ('s1','s2')", []).unwrap();
        assert_eq!(review_detect_core(&m4).unwrap()["stale"], 1);
        // ⑤ is_latest 为 NULL 视同现行（COALESCE 缺省语义保持）
        let m5 = m2_fixture_is_latest("is_latest TEXT DEFAULT '1'");
        m5.execute("UPDATE memories SET status='active', is_latest=NULL WHERE id IN ('s1','s2')", []).unwrap();
        assert_eq!(review_detect_core(&m5).unwrap()["stale"], 0);
        // ⑥ 对照：同样的「成员全部现行」在整数列夹具上本来就判对（测试库/运行库漂移的观测表明）
        let m6 = m2_fixture();
        m6.execute("UPDATE memories SET status='active', is_latest=1 WHERE id IN ('s1','s2')", []).unwrap();
        assert_eq!(review_detect_core(&m6).unwrap()["stale"], 0);
    }

    #[test]
    fn m2_t5_detectors_idempotent_and_expired() {
        let m = m2_fixture();
        let r1 = review_detect_core(&m).unwrap();
        assert_eq!(r1["contradiction"], 1, "矛盾对检出");
        assert_eq!(r1["stale"], 1, "过半成员被取代的结晶检出");
        assert_eq!(r1["provenance"], 1, "缺接地事实检出");
        // 幂等：再跑一轮不新增（确定性 id + INSERT OR IGNORE）
        let r2 = review_detect_core(&m).unwrap();
        assert_eq!(r2["contradiction"], 0);
        assert_eq!(r2["stale"], 0);
        assert_eq!(r2["provenance"], 0);
        let n: i64 = m.query_row("SELECT COUNT(*) FROM flags", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 3, "三轮共 3 条事件");
        // 到期自动无变化
        m.execute("UPDATE flags SET expires_at='2026-09-01T00:00:00+00:00' WHERE kind='stale'", []).unwrap();
        let r3 = review_detect_core(&m).unwrap();
        assert_eq!(r3["expired_auto_closed"], 1);
        let st: String = m.query_row(
            "SELECT status FROM flags WHERE kind='stale'", [], |r| r.get(0)).unwrap();
        assert_eq!(st, "resolved");
    }

    #[test]
    fn m2_t6_adjudicate_two_phase() {
    let _g6_home = crate::conn::g6_pin_home("m2_t6_adjudicate_two_phase"); // G6：钉数据根（本测试经 data_file 间接解析，防落生产）
        let m = m2_fixture();
        review_detect_core(&m).unwrap();
        let fid: String = m.query_row(
            "SELECT id FROM flags WHERE kind='contradiction'", [], |r| r.get(0)).unwrap();
        // 第一段：无票=预览，零写入
        let pv = adjudicate_evt(&m, &fid, "keep_newer", "").unwrap();
        assert_eq!(pv["phase"], "preview");
        assert!(pv["plan_id"].as_str().unwrap().starts_with("plan-"));
        let (st, sup): (String, String) = m.query_row(
            "SELECT status, COALESCE(supersedes,'') FROM memories WHERE id='a1'", [],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((st.as_str(), sup.as_str()), ("active", ""), "预览不写库");
        // 第二段：带错票 → 改为显式 Err（409 退回重新预览；
        // 原静默重出 preview，前端把「确认被拒」当「首次预览」）
        let err = adjudicate_evt(&m, &fid, "keep_newer", "plan-bad").unwrap_err();
        assert!(err.contains("失效"), "错票错误须指引重预览: {err}");
        // 带对票 → 应用：较旧 a1 标 superseded 且 supersedes=较新 a2，事件关闭
        let pv2 = adjudicate_evt(&m, &fid, "keep_newer", "").unwrap();
        let plan = pv2["plan_id"].as_str().unwrap().to_string();
        let ap = adjudicate_evt(&m, &fid, "keep_newer", &plan).unwrap();
        assert_eq!(ap["phase"], "applied");
        let (st, sup, il): (String, String, i64) = m.query_row(
            "SELECT status, COALESCE(supersedes,''), is_latest FROM memories WHERE id='a1'", [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!((st.as_str(), sup.as_str(), il), ("superseded", "a2", 0));
        let fs: String = m.query_row("SELECT status FROM flags WHERE id=?", [&fid],
            |r| r.get(0)).unwrap();
        assert_eq!(fs, "resolved", "事件关闭留痕");
        // 已关事件再裁 → 拒绝
        assert!(adjudicate_evt(&m, &fid, "keep_older", "").is_err());

        // 评审高2回归：created_at 混格式（空格本地时 vs RFC3339）下 keep_newer 方向正确——
        // 空格格式的字典序(0x20)恒小于 T 格式(0x54)，裸字符串比较会把真正较新的空格格式判旧
        {
            let m = m2_fixture();
            m.execute("UPDATE memories SET created_at='2026-10-12 08:00:00' WHERE id='a1'", []).unwrap(); // 新（空格格式）
            m.execute("UPDATE memories SET created_at='2026-10-12T07:00:00+00:00' WHERE id='a2'", []).unwrap(); // 旧（T 格式）
            m.execute("INSERT INTO flags(id,kind,mem_ids,reason,status) VALUES('f_mix','contradiction','[\"a1\",\"a2\"]','x','open')", []).unwrap();
            let pv = adjudicate_evt(&m, "f_mix", "keep_newer", "").unwrap();
            let plan = pv["plan_id"].as_str().unwrap().to_string();
            let ap = adjudicate_evt(&m, "f_mix", "keep_newer", &plan).unwrap();
            assert_eq!(ap["phase"], "applied");
            let keep_st: String = m.query_row("SELECT status FROM memories WHERE id='a1'", [], |r| r.get(0)).unwrap();
            let drop_st: String = m.query_row("SELECT status FROM memories WHERE id='a2'", [], |r| r.get(0)).unwrap();
            assert_eq!(keep_st, "active", "空格格式但时间更晚的 a1 是较新者，必须保留");
            assert_eq!(drop_st, "superseded", "T 格式但时间更早的 a2 必须被取代");
        }

        // 评审高2回归：parse_created_ts 纯函数口径
        {
            use crate::queue::parse_created_ts;
            let rfc = parse_created_ts("2026-10-12T07:00:00+00:00").unwrap();
            let sp = parse_created_ts("2026-10-12 07:00:00").unwrap();
            assert_eq!(rfc, sp, "同一时刻两种格式归一到同一 epoch");
            assert!(parse_created_ts("2026-10-12 08:00:00").unwrap() > sp, "晚 1 小时=更大");
            assert_eq!(parse_created_ts(""), None);
        }
        // 动作×类型校验
        let sid: String = m.query_row("SELECT id FROM flags WHERE kind='stale'", [],
            |r| r.get(0)).unwrap();
        assert!(adjudicate_evt(&m, &sid, "keep_newer", "").is_err(), "keep_newer 不适用 stale");
        // archive_crystal 两段式
        let pv3 = adjudicate_evt(&m, &sid, "archive_crystal", "").unwrap();
        let plan3 = pv3["plan_id"].as_str().unwrap().to_string();
        adjudicate_evt(&m, &sid, "archive_crystal", &plan3).unwrap();
        let arc: i64 = m.query_row("SELECT archived FROM crystals WHERE id='cry_x'", [],
            |r| r.get(0)).unwrap();
        assert_eq!(arc, 1);
        // 溯源补证
        let pid: String = m.query_row("SELECT id FROM flags WHERE kind='provenance'", [],
            |r| r.get(0)).unwrap();
        let pv4 = adjudicate_evt(&m, &pid, "mark_asserted", "").unwrap();
        let plan4 = pv4["plan_id"].as_str().unwrap().to_string();
        // 指纹预览后旁路修改涉事记忆 → 旧票失效（ 显式 Err 指引重预览，
        // 绝不按旧票写库；原语义静默重出 preview）
        m.execute("UPDATE memories SET claim_status='asserted' WHERE id='p1'", []).unwrap();
        let err4b = adjudicate_evt(&m, &pid, "mark_asserted", &plan4).unwrap_err();
        assert!(err4b.contains("失效"), "旁路修改后旧票必须失效: {err4b}");
        // 重新预览拿新票 → 应用
        let pv4c = adjudicate_evt(&m, &pid, "mark_asserted", "").unwrap();
        let plan4c = pv4c["plan_id"].as_str().unwrap().to_string();
        adjudicate_evt(&m, &pid, "mark_asserted", &plan4c).unwrap();
        let (cs, sg): (String, String) = m.query_row(
            "SELECT COALESCE(claim_status,''), COALESCE(source_grounding,'') FROM memories WHERE id='p1'",
            [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((cs.as_str(), sg.is_empty()), ("asserted", false));
    }

    #[test]
    fn m2_t7_governance_limit_formula() {
        // 纯公式：钳位边界与公式段
        assert_eq!(gov_daily_limit(0, 0.0), 36, "下限 36");
        assert_eq!(gov_daily_limit(10_000, 50.0), 216, "上限 216");
        assert_eq!(gov_daily_limit(300, 0.0), 36, "300/30=10 → 钳 36");
        assert_eq!(gov_daily_limit(1800, 0.0), 60, "1800/30=60");
        assert_eq!(gov_daily_limit(1800, 10.0), 65, "60+增速5=65");
        // FNV 确定性（幂等 id 的根基）
        assert_eq!(evt_id("contradiction", "a|b"), evt_id("contradiction", "a|b"));
        assert_ne!(fnv1a64("a|b"), fnv1a64("b|a"), "序不同哈希不同");
    }

    /// M4.1：疑似重复的裁决闭环——乱序 pair 按日期裁决、两段式写库、裁决留痕后不复发
    #[test]
    fn m2_t8_duplicate_adjudication_and_no_refire() {
    let _g6_home = crate::conn::g6_pin_home("m2_t8_duplicate_adjudication_and_no_refire"); // G6：钉数据根（本测试经 data_file 间接解析，防落生产）
        let m = m2_fixture();
        m.execute("INSERT INTO flags(id,kind,mem_ids,reason,status,created_at,expires_at)
            VALUES('fd','duplicate','[\"a1\",\"a2\"]','疑似重复（相似度 0.95）——请人工确认后合并/替代','open',?1,'')",
            [&now_utc()]).unwrap();
        // 动作×类型开闸：keep_* 可用，stale 专属动作拒绝
        assert!(evt_action_allowed("duplicate", "keep_newer"));
        assert!(evt_action_allowed("duplicate", "keep_both"));
        assert!(!evt_action_allowed("duplicate", "archive_crystal"));
        // 两段式：预览零写库
        let pv = adjudicate_evt(&m, "fd", "keep_newer", "").unwrap();
        assert_eq!(pv["phase"], "preview");
        let changes = pv["changes"].as_array().unwrap().iter().map(|c| c.as_str().unwrap().to_string())
            .collect::<Vec<_>>().join("|");
        assert!(changes.contains("旧断言") && changes.contains("新断言"), "预览列两条涉事记忆: {changes}");
        let (st, sup): (String, String) = m.query_row(
            "SELECT status, COALESCE(supersedes,'') FROM memories WHERE id='a1'", [],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((st.as_str(), sup.as_str()), ("active", ""), "预览不写库");
        // 应用：pair 乱序（a2 在前）仍按 created_at 裁决——留新 a2，弃旧 a1
        let plan = pv["plan_id"].as_str().unwrap().to_string();
        let ap = adjudicate_evt(&m, "fd", "keep_newer", &plan).unwrap();
        assert_eq!(ap["phase"], "applied");
        let (st, sup, il): (String, String, i64) = m.query_row(
            "SELECT status, COALESCE(supersedes,''), is_latest FROM memories WHERE id='a1'", [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!((st.as_str(), sup.as_str(), il), ("superseded", "a2", 0), "按 created_at 留新弃旧（非按位置）");
        let fa: String = m.query_row("SELECT status FROM flags WHERE id='fd'", [], |r| r.get(0)).unwrap();
        assert_eq!(fa, "resolved");
        // 裁决留痕后：同 pair 不再重报（keep_both 这类零修改裁决的防死循环根基）
        let pair = serde_json::json!(["a1", "a2"]).to_string();
        assert!(health_pair_adjudicated(&m, &pair), "resolved 后应判已裁决");
        assert!(!health_pair_adjudicated(&m, &serde_json::json!(["a1", "zz"]).to_string()), "其他 pair 不受影响");
        // 已关事件再裁 → 拒绝
        assert!(adjudicate_evt(&m, "fd", "keep_older", "").is_err());
    }

    /// M3 夹具：kernel.db 同构（entities/cooccur/kg_entities/kg_relations）
    fn m3_fixture() -> Connection {
        let k = Connection::open_in_memory().unwrap();
        k.execute_batch(
            "CREATE TABLE entities(name TEXT PRIMARY KEY, count INTEGER);
             CREATE TABLE cooccur(a TEXT, b TEXT, n INTEGER, PRIMARY KEY(a,b));
             CREATE TABLE kg_entities(name TEXT PRIMARY KEY, type TEXT, desc TEXT);
             CREATE TABLE kg_relations(a TEXT, b TEXT, type TEXT, source TEXT, weight REAL, invalid_at TEXT);
             INSERT INTO entities VALUES('星尘', 120), ('风铃', 80);
             INSERT INTO kg_entities VALUES('星尘','MODULE','星尘模块'), ('风铃','MODULE','风铃模块');
             INSERT INTO cooccur VALUES('星尘','风铃',9);
             INSERT INTO kg_relations VALUES('星尘','风铃','上下游','agent',3.0,'');
             INSERT INTO kg_relations VALUES('星尘','废边','旧','agent',1.0,'2026-09-01');")
            .unwrap();
        k
    }

    #[test]
    fn m3_t8_freeze_and_tools() {
        let k = m3_fixture();
        let frozen = graph_freeze_core(&k, Some(&k), &["星尘".into()], "重试策略差异", &[]);
        assert_eq!(frozen["context"]["entities"].as_array().unwrap().len(), 1);
        assert_eq!(frozen["context"]["entities"][0]["type"], "MODULE");
        assert_eq!(frozen["context"]["neighbors"].as_array().unwrap().len(), 1, "共现邻居");
        let rels = frozen["context"]["relations"].as_array().unwrap();
        assert_eq!(rels.len(), 1, "失效边被过滤");
        assert_eq!(rels[0]["b"], "风铃");
        assert_ne!(frozen["fingerprint"],
            graph_freeze_core(&k, Some(&k), &["风铃".into()], "重试策略差异", &[])["fingerprint"],
            "种子不同指纹不同");
        let fp = frozen["fingerprint"].as_str().unwrap().to_string();
        assert_eq!(fp, graph_freeze_core(&k, Some(&k), &["星尘".into()], "重试策略差异", &[])["fingerprint"],
            "同输入同指纹");
        // 工具面
        let noop = |_q: &str, _n: usize| -> Vec<serde_json::Value> { vec![] };
        let e = graph_tool_exec(&k, "entity", &serde_json::json!({"name": "星尘"}), &noop);
        assert_eq!(e["type"], "MODULE");
        // 工具 entity 走存量 related_entities（kernel.db 镜像无 invalid_at，含失效边=既有口径）
        assert_eq!(e["related"].as_array().unwrap().len(), 2);
        let nb = graph_tool_exec(&k, "neighbors", &serde_json::json!({"name": "星尘"}), &noop);
        assert_eq!(nb["neighbors"][0]["name"], "风铃");
        assert!(graph_tool_exec(&k, "entity", &serde_json::json!({}), &noop)["error"].is_string());
        assert!(graph_tool_exec(&k, "bogus", &serde_json::json!({}), &noop)["error"].is_string());
    }

    #[test]
    fn m3_t8_ask_loop_and_caps() {
        let k = m3_fixture();
        let noop = |_q: &str, _n: usize| -> Vec<serde_json::Value> { vec![] };
        // 脚本化假 LLM：轮1 要工具 → 轮2 给答案（工具执行结果进入 steps）
        let script = [
            serde_json::json!({"answer": null, "tools": [{"tool": "entity", "args": {"name": "星尘"}}]}),
            serde_json::json!({"answer": "星尘与风铃互为上下游模块。", "tools": []}),
        ];
        let mut it = script.iter();
        let mut llm = |_s: &str, _u: &str| -> Option<serde_json::Value> { it.next().cloned() };
        let r = graph_ask_core(&k, Some(&k), "模块差异", &["星尘".into()], &noop, &mut llm, &[]).unwrap();
        assert_eq!(r["rounds"], 2);
        assert_eq!(r["answer"], "星尘与风铃互为上下游模块。");
        let steps = r["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0]["calls"][0]["tool"], "entity");
        assert!(steps[0]["calls"][0]["summary"].as_str().unwrap().contains("MODULE"));
        // 每轮上限：轮内第 4 个工具被丢弃
        let script2 = [
            serde_json::json!({"answer": null, "tools": [
                {"tool": "entity", "args": {"name": "星尘"}}, {"tool": "entity", "args": {"name": "风铃"}},
                {"tool": "neighbors", "args": {"name": "星尘"}}, {"tool": "neighbors", "args": {"name": "风铃"}}]}),
            serde_json::json!({"answer": "答案", "tools": []}),
        ];
        let mut it2 = script2.iter();
        let mut llm2 = |_s: &str, _u: &str| -> Option<serde_json::Value> { it2.next().cloned() };
        let r2 = graph_ask_core(&k, Some(&k), "模块差异", &["星尘".into()], &noop, &mut llm2, &[]).unwrap();
        assert_eq!(r2["steps"][0]["calls"].as_array().unwrap().len(), 3, "每轮最多 3 个工具");
        // 轮次上限：永远只要工具 → 第 3 轮后报错
        let mut loop_llm = |_s: &str, _u: &str| -> Option<serde_json::Value> {
            Some(serde_json::json!({"answer": null, "tools": [{"tool": "entity", "args": {"name": "星尘"}}]}))
        };
        assert!(graph_ask_core(&k, Some(&k), "模块差异", &["星尘".into()], &noop, &mut loop_llm, &[]).is_err());
        // 空种子直接拒绝
        let mut unused = |_s: &str, _u: &str| -> Option<serde_json::Value> { None };
        assert!(graph_ask_core(&k, Some(&k), "问题", &[], &noop, &mut unused, &[]).is_err());
        // LLM 不可用
        let mut none_llm = |_s: &str, _u: &str| -> Option<serde_json::Value> { None };
        assert!(graph_ask_core(&k, Some(&k), "模块差异", &["星尘".into()], &noop, &mut none_llm, &[]).is_err());
    }

    #[test]
    fn m3_t10_export_obsidian_and_okf() {
        let tmp = std::env::temp_dir().join(format!("st-export-{}", uuid_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        let wiki = tmp.join("wiki");
        std::fs::create_dir_all(&wiki).unwrap();
        std::fs::write(wiki.join("星尘.md"), "# 星尘\n\n上下游 [[风铃]]，见 [[EdgeCache|缓存]]。\n").unwrap();
        std::fs::write(wiki.join("风铃.md"), "---\nsource: shutong\n---\n\n# 风铃\n").unwrap();
        let e = Connection::open_in_memory().unwrap();
        e.execute_batch(
            "CREATE TABLE kg_entities(name TEXT PRIMARY KEY, type TEXT, desc TEXT);
             CREATE TABLE kg_relations(a TEXT, b TEXT, type TEXT, source TEXT, weight REAL, invalid_at TEXT);
             INSERT INTO kg_entities VALUES('星尘','MODULE','星尘模块'), ('风铃','MODULE','风铃模块');
             INSERT INTO kg_relations VALUES('星尘','风铃','上下游','agent',3.0,'');
             INSERT INTO kg_relations VALUES('星尘','废边','旧','agent',1.0,'2026-09-01');")
            .unwrap();
        // obsidian：无前言补前言、有前言原样、链接保留
        let r1 = wiki_export_core(&wiki, Some(&e), &tmp, "obsidian").unwrap();
        assert_eq!(r1["files"], 2);
        let out = std::fs::read_to_string(r1["dir"].as_str().unwrap().to_string() + "/星尘.md").unwrap();
        assert!(out.starts_with("---\nsource: shutong"), "自动补 shutong 前言");
        assert!(out.contains("[[风铃]]"));
        let out2 = std::fs::read_to_string(r1["dir"].as_str().unwrap().to_string() + "/风铃.md").unwrap();
        assert_eq!(out2.matches("---\nsource: shutong").count(), 1, "已有前言不重复补");
        // okf：pages 链接抽取 + entities + 仅有效 relations
        let r2 = wiki_export_core(&wiki, Some(&e), &tmp, "okf").unwrap();
        assert_eq!(r2["pages"], 2);
        assert_eq!(r2["entities"], 2);
        assert_eq!(r2["relations"], 1, "已失效边不导出");
        let doc: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(r2["file"].as_str().unwrap()).unwrap()).unwrap();
        let mt = doc["pages"].as_array().unwrap().iter()
            .find(|p| p["id"] == "星尘").unwrap();
        assert_eq!(mt["links"].as_array().unwrap().len(), 2, "[[风铃]] + [[EdgeCache|缓存]]");
        assert_eq!(doc["format"], "okf");
        // 未知格式拒绝
        assert!(wiki_export_core(&wiki, Some(&e), &tmp, "bogus").is_err());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn m4_artifact_append_and_browse() {
    let _g6_home = crate::conn::g6_pin_home("m4_artifact_append_and_browse"); // G6：钉数据根（本测试经 data_file 间接解析，防落生产）
        let m = Connection::open_in_memory().unwrap();
        m.execute_batch(
            "CREATE TABLE artifacts(id TEXT, version INTEGER, title TEXT, kind TEXT,
               content_md TEXT, source_refs TEXT, created_at TEXT, updated_at TEXT,
               PRIMARY KEY(id,version));
             CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT DEFAULT '', type TEXT DEFAULT 'fact',
               status TEXT DEFAULT 'active', is_latest INTEGER DEFAULT 1, created_at TEXT DEFAULT '');
             CREATE TABLE crystals(id TEXT PRIMARY KEY, title TEXT DEFAULT '', archived INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE skills(id TEXT PRIMARY KEY, name TEXT, body TEXT, enabled INTEGER DEFAULT 1, created_at TEXT DEFAULT '');
             INSERT INTO memories(id,title,type,status,is_latest,created_at)
               VALUES('mm1','记忆A','decision','active',1,'2026-09-19T00:00:00+00:00');
             INSERT INTO crystals VALUES('cry1','结晶A',0);
             INSERT INTO skills VALUES('sk1','技能A','体',1,'');")
            .unwrap();
        let k = m3_fixture();
        let v1 = artifact_append(&m, "art_x", "问答A", "graph-ask", "正文1",
            &serde_json::json!(["mem://memory/mm1"])).unwrap();
        assert_eq!(v1, 1);
        let v2 = artifact_append(&m, "art_x", "问答A", "graph-ask", "正文2",
            &serde_json::json!([])).unwrap();
        assert_eq!(v2, 2);
        let created: Vec<String> = m.prepare("SELECT created_at FROM artifacts WHERE id='art_x' ORDER BY version")
            .unwrap().query_map([], |r| r.get(0)).unwrap().flatten().collect();
        assert_eq!(created[0], created[1], "追加版沿用首版 created_at");
        assert!(artifact_append(&m, "", "t", "k", "", &serde_json::json!([])).is_err());
        let b = objects_browse(&k, &m);
        let groups = b["groups"].as_array().unwrap();
        let kinds: Vec<&str> = groups.iter().filter_map(|g| g["kind"].as_str()).collect();
        assert_eq!(kinds, vec!["memory", "crystal", "entity", "skill", "artifact"],
            "空组（source）不出现；artifact 组因刚 append 而出现");
        let mem = groups.iter().find(|g| g["kind"] == "memory").unwrap();
        assert_eq!(mem["items"][0]["uri"], "mem://memory/mm1");
        assert_eq!(mem["items"][0]["sub"], "decision");
    }

    #[test]
    fn m4_source_report_core() {
    let _g6_home = crate::conn::g6_pin_home("m4_source_report_core"); // G6：钉数据根（本测试经 data_file 间接解析，防落生产）
        let k = m3_fixture();
        let _ = k.execute("DELETE FROM chunks WHERE file='doc.md'", []);
        k.execute_batch("CREATE TABLE IF NOT EXISTS chunks(id INTEGER PRIMARY KEY, file TEXT, section TEXT, \
             type TEXT, date TEXT, text TEXT, vector BLOB, origin TEXT NOT NULL DEFAULT 'rust');
             INSERT OR REPLACE INTO chunks VALUES(1,'doc.md','背景','design','2026-09-01','服务熔断策略正文',x'00','rust');")
            .unwrap();
        let m = Connection::open_in_memory().unwrap();
        m.execute_batch("CREATE TABLE artifacts(id TEXT, version INTEGER, title TEXT, kind TEXT, \
             content_md TEXT, source_refs TEXT, created_at TEXT, updated_at TEXT, \
             PRIMARY KEY(id,version));").unwrap();
        let mut llm = |_s: &str, _u: &str| -> Option<serde_json::Value> {
            Some(serde_json::json!({"report": "# 报告\n\n要点"}))
        };
        let r = source_report_core(&k, &m, "doc.md", &mut llm).unwrap();
        assert_eq!(r["version"], 1);
        assert_eq!(r["blocks"], 1);
        let refs: String = m.query_row("SELECT source_refs FROM artifacts WHERE id=?",
            [r["id"].as_str().unwrap()], |x| x.get(0)).unwrap();
        assert!(refs.contains("mem://source/doc.md"), "{refs}");
        let r2 = source_report_core(&k, &m, "doc.md", &mut llm).unwrap();
        assert_eq!(r2["version"], 2);
        assert!(source_report_core(&k, &m, "不存在.md", &mut llm).is_err());
        let mut none = |_s: &str, _u: &str| -> Option<serde_json::Value> { None };
        assert!(source_report_core(&k, &m, "doc.md", &mut none).is_err());
    }

    #[test]
    fn m3_t11_nmem_export_import() {
        let tmp = std::env::temp_dir().join(format!("st-nmemimp-{}", uuid_v4()));
        let exp = tmp.join("export");
        std::fs::create_dir_all(exp.join("nodes")).unwrap();
        std::fs::create_dir_all(exp.join("sources/src_ok")).unwrap();
        std::fs::create_dir_all(&tmp.join("inbox")).unwrap();
        std::fs::write(exp.join("manifest.json"),
            "{\"format\":\"nowledge-mem-export\",\"format_version\":3}").unwrap();
        std::fs::write(exp.join("nodes/Memory.jsonl"), concat!(
            "{\"id\":\"m1\",\"title\":\"团队评审结论\",\"content\":\"服务超时熔断阈值\",\"unit_type\":\"decision\",\"created_at\":\"2026-09-18T01:00:00Z\",\"is_latest\":\"True\",\"lifecycle_state\":\"active\"}\n",
            "{\"id\":\"m2\",\"title\":\"旧版本\",\"content\":\"已被取代\",\"unit_type\":\"fact\",\"created_at\":\"2026-09-01T01:00:00Z\",\"is_latest\":\"False\",\"lifecycle_state\":\"active\"}\n",
            "{\"id\":\"m3\",\"title\":\"生活\",\"content\":\"周末钓鱼日记\",\"unit_type\":\"context\",\"created_at\":\"2026-09-02T01:00:00Z\",\"is_latest\":\"True\",\"lifecycle_state\":\"active\"}\n",
            "{\"id\":\"m4\",\"title\":\"x\",\"content\":\"y\",\"unit_type\":\"fact\",\"created_at\":\"2026-09-03T01:00:00Z\",\"is_latest\":\"true\",\"lifecycle_state\":\"archived\"}\n"))
            .unwrap();
        std::fs::write(exp.join("nodes/Source.jsonl"),
            "{\"id\":\"src_ok\",\"original_name\":\"Data Consistency.md\",\"created_at\":\"2026-08-26T01:00:00Z\",\"lifecycle_state\":\"active\"}\n")
            .unwrap();
        std::fs::write(exp.join("sources/src_ok/doc.md"), "---\nfm: x\n---\n\n正文内容\n").unwrap();
        let inbox = tmp.join("inbox");
        let r = nmem_export_import(&exp, &inbox, &Default::default()).unwrap();
        assert_eq!(r["memories"]["written"], 1);
        assert_eq!(r["memories"]["filtered"], 1);
        assert_eq!(r["memories"]["skipped"], 2);
        assert_eq!(r["sources"]["written"], 1);
        let mem_file = std::fs::read_dir(&inbox).unwrap().flatten()
            .find(|e| e.file_name().to_string_lossy().contains("nmem-decision-m1")).unwrap().path();
        let text = std::fs::read_to_string(&mem_file).unwrap();
        assert!(text.contains("origin: nmem://memory/m1"));
        assert!(text.contains("type: decision"));
        let lib_file = std::fs::read_dir(&inbox).unwrap().flatten()
            .find(|e| e.file_name().to_string_lossy().contains("lib-src_ok")).unwrap().path();
        let lib_text = std::fs::read_to_string(&lib_file).unwrap();
        assert!(lib_text.contains("origin: nmem://library/src_ok"));
        assert!(!lib_text.contains("fm: x"), "原文前言剥离");
        let r2 = nmem_export_import(&exp, &inbox, &Default::default()).unwrap();
        assert_eq!(r2["memories"]["written"], 0);
        assert_eq!(r2["sources"]["written"], 0);
        let bad = tmp.join("bad");
        std::fs::create_dir_all(&bad).unwrap();
        assert!(nmem_export_import(&bad, &inbox, &Default::default()).is_err());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// include_personal——个人项（工作白名单外）缺省过滤不写；
    /// 开关打开时写入且标 confidential: personal（与工作语料机密级区分）。
    #[test]
    fn t15_m2a_personal_items_flag_gated() {
        let tmp = std::env::temp_dir().join(format!("st-nmemimp-p{}", uuid_v4()));
        let exp = tmp.join("export");
        std::fs::create_dir_all(exp.join("nodes")).unwrap();
        std::fs::create_dir_all(&tmp.join("inbox")).unwrap();
        std::fs::write(exp.join("manifest.json"),
            "{\"format\":\"nowledge-mem-export\",\"format_version\":3}").unwrap();
        std::fs::write(exp.join("nodes/Memory.jsonl"), concat!(
            "{\"id\":\"p1\",\"title\":\"生活\",\"content\":\"周末钓鱼日记\",\"unit_type\":\"context\",\"created_at\":\"2026-10-01T01:00:00Z\",\"is_latest\":\"True\",\"lifecycle_state\":\"active\"}\n"))
            .unwrap();
        let inbox = tmp.join("inbox");
        let r = nmem_export_import(&exp, &inbox, &Default::default()).unwrap();
        assert_eq!(r["memories"]["filtered"], 1, "缺省口径：个人项过滤");
        assert_eq!(r["memories"]["written"], 0);
        let r2 = nmem_export_import(&exp, &inbox,
            &crate::queue::NmemImportOpts { include_personal: true }).unwrap();
        assert_eq!(r2["memories"]["written"], 1, "开关打开：个人项写入");
        let f = std::fs::read_dir(&inbox).unwrap().flatten()
            .find(|e| e.file_name().to_string_lossy().contains("nmem-context-p1")).unwrap().path();
        let text = std::fs::read_to_string(&f).unwrap();
        assert!(text.contains("confidential: personal"), "个人项机密级标记: {text}");
        assert!(text.contains("origin: nmem://memory/p1"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 保真：importance/event 时间/结晶标记 bake 进 frontmatter（数值兼容
    /// 字符串形态——旧版导出数字字段混串）。缺省值（0.5）不写行。
    #[test]
    fn t15_m2a_metadata_baked_into_frontmatter() {
        let tmp = std::env::temp_dir().join(format!("st-nmemimp-m{}", uuid_v4()));
        let exp = tmp.join("export");
        std::fs::create_dir_all(exp.join("nodes")).unwrap();
        std::fs::create_dir_all(&tmp.join("inbox")).unwrap();
        std::fs::write(exp.join("manifest.json"),
            "{\"format\":\"nowledge-mem-export\",\"format_version\":3}").unwrap();
        std::fs::write(exp.join("nodes/Memory.jsonl"), concat!(
            "{\"id\":\"w1\",\"title\":\"团队服务熔断\",\"content\":\"超时阈值\",\"unit_type\":\"decision\",\"created_at\":\"2026-10-01T01:00:00Z\",\"is_latest\":\"True\",\"lifecycle_state\":\"active\",\"importance\":\"0.9\",\"event_start\":\"2026-09-01\",\"event_end\":\"2026-09-30\",\"is_crystal\":\"True\",\"crystal_title\":\"熔断原理\"}\n"))
            .unwrap();
        let inbox = tmp.join("inbox");
        nmem_export_import(&exp, &inbox, &Default::default()).unwrap();
        let f = std::fs::read_dir(&inbox).unwrap().flatten()
            .find(|e| e.file_name().to_string_lossy().contains("nmem-decision-w1")).unwrap().path();
        let text = std::fs::read_to_string(&f).unwrap();
        assert!(text.contains("importance: 0.9"), "字符串数值解析+写入: {text}");
        assert!(text.contains("event_start: 2026-09-01"));
        assert!(text.contains("event_end: 2026-09-30"));
        assert!(text.contains("crystal: 熔断原理"), "结晶标题 bake: {text}");
        assert!(!text.contains("importance: 0.5"), "缺省值不写行");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// T15-G：线程截断上限提参——400 条会话第 350 条仍在、3000 字消息保留到 8000。
    #[test]
    fn t15_m2g_thread_caps_raised() {
        let tmp = std::env::temp_dir().join(format!("st-nmemimp-c{}", uuid_v4()));
        let exp = tmp.join("export");
        std::fs::create_dir_all(exp.join("nodes")).unwrap();
        std::fs::create_dir_all(exp.join("content_store")).unwrap();
        std::fs::create_dir_all(&tmp.join("inbox")).unwrap();
        std::fs::write(exp.join("manifest.json"),
            "{\"format\":\"nowledge-mem-export\",\"format_version\":3}").unwrap();
        // Memory.jsonl 是 importer 硬前置（缺即 Err）——线程用例补空文件
        std::fs::write(exp.join("nodes/Memory.jsonl"), "\n").unwrap();
        std::fs::write(exp.join("nodes/Thread.jsonl"),
            "{\"thread_id\":\"codex-t15c\",\"title\":\"长会话\",\"summary\":\"s\",\"source\":\"codex\",\"created_at\":\"2026-10-01T01:00:00Z\"}\n").unwrap();
        let mut ml = String::new();
        for i in 0..400 {
            let content = if i == 349 { "第350条".to_string() + &"长".repeat(3000) }
                else { format!("msg-{i}") };
            ml.push_str(&format!(
                "{{\"thread_id\":\"codex-t15c\",\"role\":\"user\",\"content\":\"{}\",\"order_index\":{}}}\n",
                content.replace('"', "'"), i));
        }
        std::fs::write(exp.join("content_store/thread_messages.jsonl"), ml).unwrap();
        let inbox = tmp.join("inbox");
        let r = nmem_export_import(&exp, &inbox, &Default::default()).unwrap();
        assert_eq!(r["threads"]["written"], 1);
        let f = std::fs::read_dir(&inbox).unwrap().flatten()
            .find(|e| e.file_name().to_string_lossy().contains("session-nmem-codex-t15c")).unwrap().path();
        let text = std::fs::read_to_string(&f).unwrap();
        assert!(text.contains("**[350] user**"), "第 350 条消息在（旧上限 300 截掉）");
        assert!(text.contains("msg-399"), "第 400 条消息在");
        assert!(text.contains("第350条"), "3000 字消息保留（旧上限 2000 截断）");
        assert!(text.len() > 3000 + 350 * 10, "长消息未提前截断");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// rules 导入幂等（标题全等去重）+ 入栈即 active 可被 rules_stack 检索。
    /// T15-E：记忆本体入表（演化链方向 old.supersedes=new、个人项 personal 空间、
    /// links 边映射、幂等二跑零新增、schema 守卫）。
    #[test]
    fn t15_e_memtable_import_supersedes_links_idempotent() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL DEFAULT 0.5, labels TEXT DEFAULT '', source_ref TEXT DEFAULT '',
               created_at TEXT DEFAULT '', status TEXT DEFAULT 'active', supersedes TEXT DEFAULT '',
               is_latest INTEGER DEFAULT 1, space_id TEXT NOT NULL DEFAULT 'default',
               claim_status TEXT DEFAULT 'asserted');
             CREATE TABLE links(src TEXT, dst TEXT, relation TEXT, title TEXT DEFAULT '',
               created_at TEXT, confidence REAL DEFAULT 1.0, status TEXT DEFAULT 'active',
               PRIMARY KEY(src,dst,relation));
             CREATE TABLE spaces(id TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE, created_at TEXT NOT NULL);").unwrap();
        let tmp = std::env::temp_dir().join(format!("st-nmeme-{}", uuid_v4()));
        let exp = tmp.join("export");
        std::fs::create_dir_all(exp.join("nodes")).unwrap();
        std::fs::create_dir_all(exp.join("relationships")).unwrap();
        std::fs::write(exp.join("nodes/Memory.jsonl"), concat!(
            // 旧版（被演化取代）+ 新版（现行工作记忆）+ 个人项 + 归档项
            "{\"id\":\"old1\",\"title\":\"团队旧结论\",\"content\":\"服务超时旧值\",\"unit_type\":\"fact\",\"created_at\":\"2026-08-01T01:00:00Z\",\"is_latest\":\"False\",\"lifecycle_state\":\"active\",\"importance\":\"0.7\"}\n",
            "{\"id\":\"new1\",\"title\":\"团队新结论\",\"content\":\"服务超时熔断阈值修正\",\"unit_type\":\"decision\",\"created_at\":\"2026-09-01T01:00:00Z\",\"is_latest\":\"True\",\"lifecycle_state\":\"active\",\"importance\":0.9}\n",
            "{\"id\":\"per1\",\"title\":\"生活\",\"content\":\"周末钓鱼\",\"unit_type\":\"context\",\"created_at\":\"2026-09-02T01:00:00Z\",\"is_latest\":\"True\",\"lifecycle_state\":\"active\"}\n",
            "{\"id\":\"arc1\",\"title\":\"团队归档\",\"content\":\"旧记录\",\"unit_type\":\"fact\",\"created_at\":\"2026-09-03T01:00:00Z\",\"is_latest\":\"True\",\"lifecycle_state\":\"archived\"}\n")).unwrap();
        std::fs::write(exp.join("relationships/EVOLVES.jsonl"),
            "{\"start_id\":\"old1\",\"end_id\":\"new1\",\"start_label\":\"Memory\",\"end_label\":\"Memory\",\"properties\":{\"content_relation\":\"replaces\"}}\n").unwrap();
        std::fs::write(exp.join("relationships/MEMORY_RELATES_TO.jsonl"),
            "{\"start_id\":\"new1\",\"end_id\":\"per1\",\"properties\":{\"relation_type\":\"same_topic\",\"confidence\":0.8}}\n").unwrap();
        std::fs::write(exp.join("relationships/SYNTHESIZED_FROM.jsonl"),
            "{\"start_id\":\"old1\",\"end_id\":\"new1\",\"properties\":{\"confidence\":0.5}}\n").unwrap();
        let r1 = nmem_memtable_import_on(&conn, &exp);
        assert_eq!(r1["rows_written"], 4, "{r1}");
        assert_eq!(r1["supersedes_set"], 1, "EVOLVES 回填 1 条");
        assert_eq!(r1["links_written"], 2, "RELATES_TO+SYNTHESIZED 各 1");
        // 方向：被弃行(old1).supersedes=保留行(new1)——T1 口径 old→new
        let (sup, st, latest): (String, String, i64) = conn.query_row(
            "SELECT supersedes,status,is_latest FROM memories WHERE id LIKE 'nmem-old1%'", [],
            |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?))).unwrap();
        assert!(sup.starts_with("nmem-new1"), "old.supersedes=new: {sup}");
        assert_eq!((st.as_str(), latest), ("superseded", 0));
        let (st2, l2, sp2): (String, i64, String) = conn.query_row(
            "SELECT status,is_latest,space_id FROM memories WHERE id LIKE 'nmem-new1%'", [],
            |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?))).unwrap();
        assert_eq!((st2.as_str(), l2, sp2.as_str()), ("active", 1, "default"));
        let sp3: String = conn.query_row(
            "SELECT space_id FROM memories WHERE id LIKE 'nmem-per1%'", [], |x| x.get(0)).unwrap();
        assert_eq!(sp3, "personal", "个人项入 personal 空间");
        let imp: f64 = conn.query_row(
            "SELECT importance FROM memories WHERE id LIKE 'nmem-old1%'", [], |x| x.get(0)).unwrap();
        assert!((imp - 0.7).abs() < 1e-9, "字符串数值解析: {imp}");
        let rel: String = conn.query_row(
            "SELECT relation FROM links WHERE src LIKE 'nmem-new1%'", [], |x| x.get(0)).unwrap();
        assert_eq!(rel, "same_topic");
        let syn: usize = conn.query_row(
            "SELECT COUNT(*) FROM links WHERE relation='synthesized_from'", [], |x| x.get(0)).unwrap();
        assert_eq!(syn, 1, "SYNTHESIZED_FROM 原名进 links");
        // 幂等二跑
        let r2 = nmem_memtable_import_on(&conn, &exp);
        assert_eq!(r2["rows_written"], 0);
        assert_eq!(r2["links_written"], 0);
        // schema 守卫
        let bare = Connection::open_in_memory().unwrap();
        assert!(nmem_memtable_import_on(&bare, &exp).get("error").is_some());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn t15_m2b_rules_import_idempotent_and_active() {
        let conn = Connection::open_in_memory().unwrap();
        let rules = serde_json::json!({"rules": [
            {"title": "sync-hook-rule", "body": "同步钩子按异步队列处理"},
            {"title": "", "body": "空标题跳过"},
            {"title": "log-retention-rule", "body": "日志按天滚动保留"}]});
        let r1 = nmem_rules_import_on(&conn, &rules, "nmem-import");
        assert_eq!(r1["written"], 2, "空标题跳过: {r1}");
        assert_eq!(r1["skipped"], 1);
        let r2 = nmem_rules_import_on(&conn, &rules, "nmem-import");
        assert_eq!(r2["written"], 0, "二跑幂等");
        assert_eq!(r2["skipped"], 3, "2 条标题去重 + 1 条空标题恒跳过");
        let stack = crate::rules_api::rules_stack(&conn, "default");
        assert_eq!(stack.len(), 2, "入栈即 active");
        assert!(stack.iter().any(|r| r["title"].as_str().unwrap_or("").contains("sync-hook")));
        assert!(stack.iter().all(|r| r["scope"].as_str() == Some("global")));
    }

    #[test]
    fn m3_t9_skill_badges_and_outcome_ensure() {
        let mc = Connection::open_in_memory().unwrap();
        mc.execute_batch("CREATE TABLE skills(id TEXT PRIMARY KEY, name TEXT, body TEXT,
             enabled INTEGER DEFAULT 1, created_at TEXT DEFAULT '');").unwrap();
        skill_proposals_ensure(&mc);  // 顺带建 skill_bench（生产建表缺口回归）
        mc.execute_batch(
            "INSERT INTO skills VALUES('a','检','体',1,'');
             INSERT INTO skills VALUES('b','退化','体',1,'');
             INSERT INTO skills VALUES('c','实战','体',1,'');
             INSERT INTO skills VALUES('d','空白','体',1,'');
             INSERT INTO skill_proposals(id,skill_id,what,variant_body,status,bench_json,created_at,applied_at)
               VALUES('p1','a','改','新体','applied','{\"verdict\":\"improved\"}','t1','t2');
             INSERT INTO skill_proposals(id,skill_id,what,variant_body,status,bench_json,created_at,applied_at)
               VALUES('p2','b','改','新体','applied','{\"verdict\":\"regressed\"}','t1','t2');
             INSERT INTO skill_bench(skill_id,ts,outcome,note) VALUES
               ('c','t1','completed',''),('c','t2','completed',''),
               ('a','t1','completed',''),('a','t2','failed','');")
            .unwrap();
        let a = skill_badges(&mc, "a");
        assert_eq!(a["verified"], true, "improved 应用=已检验");
        assert_eq!(a["proven"], false, "有 failed 不算已证明");
        let b = skill_badges(&mc, "b");
        assert_eq!(b["verified"], false, "regressed 不算已检验");
        let c = skill_badges(&mc, "c");
        assert_eq!(c["verified"], false, "无 bench 不算已检验");
        assert_eq!(c["proven"], true, "completed×2 且零失败=已证明");
        let d = skill_badges(&mc, "d");
        assert_eq!(d["verified"], false);
        assert_eq!(d["proven"], false);
        assert_eq!(d["outcomes"]["completed"], 0);
        // 平手 force 生效也算已检验；inconclusive 不算
        mc.execute("INSERT INTO skill_proposals(id,skill_id,what,variant_body,status,bench_json,created_at,applied_at) VALUES('p3','c','改','新体','applied','{\"verdict\":\"clean_equal\"}','t3','t4')", []).unwrap();
        assert_eq!(skill_badges(&mc, "c")["verified"], true);
        mc.execute("INSERT INTO skill_proposals(id,skill_id,what,variant_body,status,bench_json,created_at,applied_at) VALUES('p4','d','改','新体','applied','{\"verdict\":\"inconclusive\"}','t5','t6')", []).unwrap();
        assert_eq!(skill_badges(&mc, "d")["verified"], false, "inconclusive 不算已检验");
        // deviation 不计入 completed 门槛也不算失败：1 completed + 3 deviation 仍不达标
        mc.execute("INSERT INTO skill_bench(skill_id,ts,outcome,note) VALUES('d','t1','completed',''),('d','t2','completed_with_deviation',''),('d','t3','completed_with_deviation','')", []).unwrap();
        assert_eq!(skill_badges(&mc, "d")["proven"], false, "completed 不足 2");
        mc.execute("INSERT INTO skill_bench(skill_id,ts,outcome,note) VALUES('d','t4','completed','')", []).unwrap();
        assert_eq!(skill_badges(&mc, "d")["proven"], true, "2 completed 达标（deviation 不算失败）");
        // outcome 落库走 ensure 后的表（生产建表缺口闭环）
        assert!(skill_outcome_record(&mc, "a", "completed", "").is_ok());
    }

    #[test]
    fn m3_llm_json_extraction_object_first() {
        // 对象含空数组：必须整对象返回（0.4.0 前被撕成 []，图谱问答死锁根因）
        let v = extract_llm_json("{\"answer\": null, \"tools\": []}").unwrap();
        assert!(v.is_object());
        assert!(v["tools"].is_array());
        // 对象含非空数组
        let v2 = extract_llm_json("前言 {\"scores\": [8, 7], \"answer\": \"好\"} 后记").unwrap();
        assert_eq!(v2["scores"][0], 8);
        // 裸数组仍可提取
        let v3 = extract_llm_json("[1, 2, 3]").unwrap();
        assert!(v3.is_array());
        // 无 JSON
        assert!(extract_llm_json("纯文本没有结构").is_none());
    }

    #[test]
    fn r16_2_grounding_required_for_asserted() {
        assert!(check_grounding("asserted", "  ").is_err(), "空依据拒绝");
        assert!(check_grounding("asserted", "").is_err());
        let ok = check_grounding("asserted", "由 2026-09-14 生产 e2e 输出确认").unwrap();
        assert_eq!(ok, "由 2026-09-14 生产 e2e 输出确认");
        assert!(check_grounding("unverified", "").is_ok(), "非 asserted 不要求依据");
        assert!(check_grounding("corroborated", "").is_ok(), "corroborated 允许空依据");
        assert_eq!(check_grounding("corroborated", "双源确认").unwrap(), "双源确认");
        assert!(check_grounding("bogus", "x").is_err(), "非法状态拒绝");
        let long = check_grounding("asserted", "长".repeat(600).as_str()).unwrap();
        assert_eq!(long.chars().count(), 500, "依据截 500 字");
    }

    #[test]
    fn r17_2_extra_lanes_boost_and_compat() {
        // 三行与查询向量正交（向量路几乎无差别）；entity 路只认 r2 → 完整版把 r2 提到第一
        let rows = vec![
            MemHitRow { id: "r0".into(), title: "甲".into(), content: "普通 内容".into(),
                mtype: "fact".into(), importance: 0.5, labels: String::new(), vector: vec![1.0, 0.0] },
            MemHitRow { id: "r1".into(), title: "乙".into(), content: "另外 内容".into(),
                mtype: "fact".into(), importance: 0.5, labels: String::new(), vector: vec![0.99, 0.01] },
            MemHitRow { id: "r2".into(), title: "实体关联".into(), content: "提到 tokio".into(),
                mtype: "fact".into(), importance: 0.5, labels: String::new(), vector: vec![0.98, 0.02] },
        ];
        let qv = [1.0_f32, 0.0];
        let qt = vec!["无".to_string()];
        let base = memory_hybrid_rank(&qv, &qt, &rows);
        assert_ne!(base[0].0, 2, "基线（空扩展路）r2 不应第一：{base:?}");
        let extra = vec![ExtraLane { name: "entity", weight: 0.3, scores: vec![0.0, 0.0, 3.0] }];
        let full = memory_hybrid_rank_full(&qv, &qt, &rows, &extra);
        assert_eq!(full[0].idx, 2, "entity 路 0.3 权重应把 r2 提到第一：{full:?}");
        assert!(full[0].points.iter().any(|(n, _)| *n == "entity"), "points 应含 entity：{full:?}");
        // 兼容：空扩展路完整版与旧签名逐位一致
        let full_empty = memory_hybrid_rank_full(&qv, &qt, &rows, &[]);
        assert_eq!(base.len(), full_empty.len());
        for (x, y) in base.iter().zip(full_empty.iter()) {
            assert!(x.0 == y.idx && (x.1 - y.score).abs() < 1e-12, "兼容破坏：{base:?} vs {full_empty:?}");
        }
    }

    #[test]
    fn r17_2_label_lane_matches() {
        let rows = vec![
            MemHitRow { id: "r0".into(), title: "甲".into(), content: "内容 评审".into(),
                mtype: "fact".into(), importance: 0.5, labels: "工作,评审".into(), vector: vec![1.0, 0.0] },
            MemHitRow { id: "r1".into(), title: "乙".into(), content: "内容 乙".into(),
                mtype: "fact".into(), importance: 0.5, labels: "生活".into(), vector: vec![0.5, 0.5] },
        ];
        // 向量路 r0 强；label 路「评审」命中 r0 → r0 双路第一
        let extra = vec![ExtraLane { name: "label", weight: 0.3, scores: vec![1.0, 0.0] }];
        let full = memory_hybrid_rank_full(&[1.0, 0.0], &["评审".to_string()], &rows, &extra);
        assert_eq!(full[0].idx, 0, "{full:?}");
        assert!(full[0].points.iter().any(|(n, _)| *n == "label")
            && full[0].points.iter().any(|(n, _)| *n == "bm25"), "{full:?}");
        // 分路明细之和=总分
        let sum: f64 = full[0].points.iter().map(|(_, p)| *p).sum();
        assert!((sum - full[0].score).abs() < 1e-12, "breakdown 守恒：{full:?}");
    }

    /// The crystal-member boost is gone: folding and de-duplication stay, scores never change.
    #[test]
    fn fold_dedupe_without_crystal_boost() {
        let rows = vec![
            MemHitRow { id: "v1".into(), title: "旧版".into(), content: "c".into(),
                mtype: "fact".into(), importance: 0.5, labels: String::new(), vector: vec![] },
            MemHitRow { id: "v2".into(), title: "中版".into(), content: "c".into(),
                mtype: "fact".into(), importance: 0.5, labels: String::new(), vector: vec![] },
            MemHitRow { id: "v3".into(), title: "最新".into(), content: "c".into(),
                mtype: "fact".into(), importance: 0.5, labels: String::new(), vector: vec![] },
            MemHitRow { id: "cry".into(), title: "结晶成员".into(), content: "c".into(),
                mtype: "fact".into(), importance: 0.5, labels: String::new(), vector: vec![] },
        ];
        let mut latest = std::collections::HashMap::new();
        latest.insert("v1".to_string(), "v3".to_string());
        latest.insert("v2".to_string(), "v3".to_string());
        latest.insert("v3".to_string(), "v3".to_string());
        latest.insert("cry".to_string(), "cry".to_string());
        // picks: v1 and v2 both fold into v3; cry stands alone (0.009). Under the old boost,
        // cry as a crystal member would be lifted to 0.0108 and overtake v3 (0.01).
        let mk = |idx: usize, score: f64, lane: &'static str| MemPick {
            idx, score, lane, points: vec![(lane, score)] };
        let picks = vec![mk(0, 0.01, "vector"), mk(1, 0.009, "vector"), mk(3, 0.009, "bm25")];
        let out = fold_dedupe(picks, &rows, &latest);
        // v1/v2 → v3 collapse into one pick that points at idx2 and carries an `evolves`
        // point; cry keeps its score and stays behind v3.
        assert_eq!(out.len(), 2, "折叠去重：{out:?}");
        assert_eq!(out[0].idx, 2, "no boost for crystal members, v3 stays first: {out:?}");
        let cry = out.iter().find(|p| p.idx == 3).unwrap();
        assert!((cry.score - 0.009).abs() < 1e-9, "score unchanged: {out:?}");
        let v3 = out.iter().find(|p| p.idx == 2).unwrap();
        assert!(v3.points.iter().any(|(n, _)| *n == "evolves"), "折叠行 points 带 evolves：{out:?}");
    }

    #[test]
    fn r17_2_load_latest_map_chain() {
        let m = Connection::open_in_memory().unwrap();
        m.execute_batch("
          CREATE TABLE memories(id TEXT PRIMARY KEY, supersedes TEXT DEFAULT '',
            is_latest INTEGER DEFAULT 1, status TEXT DEFAULT 'active',
            created_at TEXT DEFAULT '');").unwrap();
        // T1 夹具统一（old→new=写路径方向，与 m2_t8/evt_apply 造数一致）：
        // 被弃行携带指向保留行的指针；m1/m2 被弃（链中段），m3 现行
        for (id, sup, il, st, ca) in [
            ("m1", "m2", 0, "superseded", "2026-01-01T00:00:00Z"),
            ("m2", "m3", 0, "superseded", "2026-01-02T00:00:00Z"),
            ("m3", "", 1, "active", "2026-01-03T00:00:00Z")] {
            m.execute("INSERT INTO memories(id,supersedes,is_latest,status,created_at) VALUES(?1,?2,?3,?4,?5)",
                rusqlite::params![id, sup, il, st, ca]).unwrap();
        }
        m.execute("INSERT INTO memories(id) VALUES('orphan_latest0')", []).unwrap();
        m.execute("UPDATE memories SET is_latest=0 WHERE id='orphan_latest0'", []).unwrap();
        // 存量反向脏数据（new→old 编码：现行行带指针指向被弃旧版）
        m.execute_batch("
          INSERT INTO memories(id,supersedes,is_latest,status,created_at)
            VALUES('rev0','',0,'superseded','2026-01-04T00:00:00Z');
          INSERT INTO memories(id,supersedes,is_latest,status,created_at)
            VALUES('rev1','rev0',1,'active','2026-01-05T00:00:00Z');
          INSERT INTO memories(id,supersedes,is_latest,status,created_at)
            VALUES('mut_a','mut_b',0,'superseded','2026-01-06T00:00:00Z');
          INSERT INTO memories(id,supersedes,is_latest,status,created_at)
            VALUES('mut_b','mut_a',1,'active','2026-01-07T00:00:00Z');").unwrap();
        let lm = load_latest_map(&m);
        assert_eq!(lm["m1"], "m3", "链走到底：{lm:?}");
        assert_eq!(lm["m2"], "m3");
        assert_eq!(lm["m3"], "m3");
        assert_eq!(lm["orphan_latest0"], "orphan_latest0", "断链自兜底（无 supersedes 停在自己）");
        // 反向脏指针不误判：现行版 latest=自身、被取代旧版折向现行版
        assert_eq!(lm["rev1"], "rev1", "现行版不因携带指针被误判：{lm:?}");
        assert_eq!(lm["rev0"], "rev1", "反向指针按「目标被载体取代」理解：{lm:?}");
        // 互指对（A↔B 形态）：正向边优先，旧行折向新行
        assert_eq!(lm["mut_a"], "mut_b", "互指对旧行折向现行新行：{lm:?}");
        assert_eq!(lm["mut_b"], "mut_b");
    }

    /// T1 验收①：keep_newer 真实写路径（evt_apply）落地后 latest[保留版]=保留版——
    /// 旧实现按「新版→旧版」反向建图，会把现行保留版折向被弃行
    #[test]
    fn t1_keep_newer_latest_map_keeps_retained_version() {
        let _g6_home = crate::conn::g6_pin_home("t1_keep_newer_latest_map_keeps_retained_version"); // G6：钉数据根（evt_apply 镜像同步经 kernel_db 间接解析，防落生产）
        let m = m2_fixture();
        m.execute("INSERT INTO flags(id,kind,mem_ids,reason,status,created_at,expires_at)
            VALUES('fd','duplicate','[\"a1\",\"a2\"]','疑似重复（相似度 0.95）','open',?1,'')",
            [&now_utc()]).unwrap();
        let pv = adjudicate_evt(&m, "fd", "keep_newer", "").unwrap();
        let plan = pv["plan_id"].as_str().unwrap().to_string();
        let ap = adjudicate_evt(&m, "fd", "keep_newer", &plan).unwrap();
        assert_eq!(ap["phase"], "applied");
        // 写路径方向核对：较旧 a1 被弃且 a1.supersedes=较新 a2（old→new）
        let (st, sup): (String, String) = m.query_row(
            "SELECT status, COALESCE(supersedes,'') FROM memories WHERE id='a1'", [],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((st.as_str(), sup.as_str()), ("superseded", "a2"));
        let lm = load_latest_map(&m);
        assert_eq!(lm["a2"], "a2", "保留版 latest=自身（旧反向建图会折向被弃行）：{lm:?}");
        assert_eq!(lm["a1"], "a2", "被弃版 latest=保留版：{lm:?}");
    }

    /// T1 验收②：写路径方向（old→new）数据下 related 前驱/后继标签不互换——
    /// 旧实现把「本记忆 supersedes 指向」标 prev（实为保留新版=next）、「指向本记忆」标 next（实为被弃旧版=prev）
    #[test]
    fn t1_related_prev_next_labels_not_swapped() {
        let (m, k) = mini();
        // canonical 造数（写路径形态）：旧版被弃携带指向保留新版的指针
        ins_m(&m, "old", "旧版", "v", "new");
        ins_m(&m, "new", "新版", "v", "");
        m.execute("UPDATE memories SET status='superseded',is_latest=0 WHERE id='old'", []).unwrap();
        // 现行版联想：incoming 被弃行=前驱（被本记忆取代）
        let rel_new = related_for_memory_with(&m, &k, "new", true, false);
        assert_eq!(rel_new.len(), 1, "{rel_new:?}");
        assert_eq!(rel_new[0]["relation"], "evolves:prev", "被弃行是前驱，不得标 next：{rel_new:?}");
        assert_eq!(rel_new[0]["uri"], "mem://memory/old");
        assert!(rel_new[0]["reason"].as_str().unwrap().contains("被本记忆取代"), "{rel_new:?}");
        // 被弃版联想：own 指针目标=后继（取代它的新版）
        let rel_old = related_for_memory_with(&m, &k, "old", true, false);
        assert_eq!(rel_old.len(), 1, "{rel_old:?}");
        assert_eq!(rel_old[0]["relation"], "evolves:next", "保留版是后继，不得标 prev：{rel_old:?}");
        assert_eq!(rel_old[0]["uri"], "mem://memory/new");
        assert!(rel_old[0]["reason"].as_str().unwrap().contains("取代本记忆的新版本"), "{rel_old:?}");
    }

    /// T1 验收③：claims_check 判定对现行保留版不误裁 SUPERSEDED——旧实现「latest 反向
    /// +supersedes 非空即裁」双杀会把带指针的保留版判 superseded；被弃版/幽灵指针载体仍正确判
    #[test]
    fn t1_claims_check_retained_version_not_superseded() {
        let _g6_home = crate::conn::g6_pin_home("t1_claims_check_retained_version_not_superseded"); // G6：钉数据根（evt_apply 镜像同步经 kernel_db 间接解析，防落生产）
        let m = m2_fixture();
        m.execute("INSERT INTO flags(id,kind,mem_ids,reason,status,created_at,expires_at)
            VALUES('fd','duplicate','[\"a1\",\"a2\"]','疑似重复（相似度 0.95）','open',?1,'')",
            [&now_utc()]).unwrap();
        let pv = adjudicate_evt(&m, "fd", "keep_newer", "").unwrap();
        let plan = pv["plan_id"].as_str().unwrap().to_string();
        adjudicate_evt(&m, "fd", "keep_newer", &plan).unwrap();
        let latest = load_latest_map(&m);
        assert!(!claims_superseded(&latest, "a2"), "现行保留版不得误裁 superseded");
        assert!(claims_superseded(&latest, "a1"), "被弃版应判 superseded");
        assert!(claims_superseded(&latest, "s1"), "幽灵指针载体应判 superseded（防幽灵复活，m2_fixture s1→x）");
        // 存量 new→old 编码（现行版带指针指向被弃旧版）：载体不误裁、目标折向载体
        m.execute("INSERT INTO memories(id,title,content,type,status,is_latest,supersedes,claim_status,source_grounding,source_ref,relation,created_at)
            VALUES('leg_old','旧版','c','fact','superseded',0,'','','','src','','2026-09-01T00:00:00+00:00')", []).unwrap();
        m.execute("INSERT INTO memories(id,title,content,type,status,is_latest,supersedes,claim_status,source_grounding,source_ref,relation,created_at)
            VALUES('cur','现行','c','fact','active',1,'leg_old','','','src','','2026-09-20T00:00:00+00:00')", []).unwrap();
        let latest2 = load_latest_map(&m);
        assert!(!claims_superseded(&latest2, "cur"), "存量反向指针载体（现行版）不得误裁");
        assert_eq!(latest2["leg_old"], "cur", "被 cur 取代的旧版应折向 cur：{latest2:?}");
        // 裁定链路闭环：保留版作 top 证据 → verdict 不得是 SUPERSEDED
        let (v, _) = claim_verdict(&[ClaimEv { cosine: 0.9,
            superseded: claims_superseded(&latest2, "a2"), valid_to_past: false,
            claim_status: "asserted".into(), challenged: false, newer_linked: None }]);
        assert_eq!(v, "OK", "保留版证据不得裁 SUPERSEDED：{v}");
    }

    #[test]
    fn adjacent_chunks_nearest_same_file() {
        let (_m, k) = mini();
        for (id, sec) in [(10, "s1"), (11, "s2"), (12, "s3")] {
            k.execute("INSERT INTO chunks(id,file,section,text) VALUES(?1,'f.md',?2,'内容')",
                rusqlite::params![id, sec]).unwrap();
        }
        k.execute("INSERT INTO chunks(id,file,section,text) VALUES(99,'g.md','其他','别家')", []).unwrap();
        let rel = adjacent_chunks(&k, "f.md", 11);
        let ids: Vec<i64> = rel.iter().filter_map(|j| j["chunk_id"].as_i64()).collect();
        assert_eq!(ids, vec![10, 12], "{rel:?}");
        let rel10 = adjacent_chunks(&k, "f.md", 10);
        let ids10: Vec<i64> = rel10.iter().filter_map(|j| j["chunk_id"].as_i64()).collect();
        assert_eq!(ids10, vec![11, 12], "{rel10:?}");
    }
}

#[cfg(test)]
pub(crate) mod retrieval_timing_tests {
    use super::*;

    #[test]
    fn to_json_has_five_segments_plus_total() {
        let t = RetrievalTiming { embed_ms: 12.34, load_ms: 95.6, scan_ms: 3.15,
                                  rerank_ms: 0.0, fuse_ms: 8.27,
                                  vec_scan_ms: 3.15, bm25_scan_ms: 0.0, entity_scan_ms: 0.0,
                                  shadow_ms: 0.0,
                                  ..Default::default() };
        let j = t.to_json();
        for k in ["embed_ms", "load_ms", "scan_ms", "rerank_ms", "fuse_ms", "shadow_ms", "total_ms"] {
            assert!(j[k].is_f64(), "缺字段 {k}: {j}");
        }
        assert_eq!(j["embed_ms"].as_f64(), Some(12.3), "0.1ms 精度: {j}");
        assert_eq!(j["load_ms"].as_f64(), Some(95.6), "0.1ms 精度: {j}");
        // total = 五段和 + shadow_ms（L2b③ 影子并入 total 同待遇；同为 0.1ms 精度）
        let sum: f64 = ["embed_ms", "load_ms", "scan_ms", "rerank_ms", "fuse_ms", "shadow_ms"]
            .iter().map(|k| j[*k].as_f64().unwrap()).sum();
        assert!((j["total_ms"].as_f64().unwrap() - sum).abs() < 0.11, "total 应≈五段+影子: {j}");
    }

    /// L2b③：影子惰性构建成本入 timing——shadow_ms 单独留痕且计入 total_ms（盲区杜绝）
    #[test]
    fn shadow_ms_enters_total() {
        let t = RetrievalTiming { embed_ms: 10.0, load_ms: 1000.0, scan_ms: 5.0,
                                  rerank_ms: 0.0, fuse_ms: 5.0, shadow_ms: 1730.0,
                                  ..Default::default() };
        let j = t.to_json();
        assert_eq!(j["shadow_ms"].as_f64(), Some(1730.0), "shadow_ms 留痕: {j}");
        let expect = 10.0 + 1000.0 + 5.0 + 0.0 + 5.0 + 1730.0;
        assert_eq!(j["total_ms"].as_f64(), Some(expect), "total 并入 shadow_ms: {j}");
    }

    #[test]
    fn merge_sums_each_segment() {
        let a = RetrievalTiming { embed_ms: 1.0, load_ms: 2.0, scan_ms: 3.0, rerank_ms: 4.0, fuse_ms: 5.0,
                                  vec_scan_ms: 3.0, bm25_scan_ms: 0.0, entity_scan_ms: 0.0,
                                  shadow_ms: 7.0, ..Default::default() };
        let b = RetrievalTiming { embed_ms: 10.0, load_ms: 20.0, scan_ms: 30.0, rerank_ms: 40.0, fuse_ms: 50.0,
                                  vec_scan_ms: 30.0, bm25_scan_ms: 0.0, entity_scan_ms: 0.0,
                                  shadow_ms: 70.0, ..Default::default() };
        let m = a.merge(b);
        assert_eq!(m.embed_ms, 11.0);
        assert_eq!(m.load_ms, 22.0);
        assert_eq!(m.scan_ms, 33.0);
        assert_eq!(m.rerank_ms, 44.0);
        assert_eq!(m.fuse_ms, 55.0);
        assert_eq!(m.shadow_ms, 77.0, "L2b③：影子耗时随 merge 累加");
    }

    #[test]
    fn default_is_all_zero() {
        let j = RetrievalTiming::default().to_json();
        for k in ["embed_ms", "load_ms", "scan_ms", "rerank_ms", "fuse_ms", "shadow_ms", "total_ms"] {
            assert_eq!(j[k].as_f64(), Some(0.0), "{k} 应为 0: {j}");
        }
    }
}

#[cfg(test)]
pub(crate) mod query_vec_cache_tests {
    use super::*;

    #[test]
    fn hit_returns_same_vector_and_keys_do_not_cross() {
        let mut c = QueryVecCache::new(4, std::time::Duration::from_secs(600));
        c.put("查询甲".into(), vec![1.0, 2.0, 3.0]);
        c.put("查询乙".into(), vec![9.0, 9.0, 9.0]);
        assert_eq!(c.get("查询甲"), Some(vec![1.0, 2.0, 3.0]), "不同 query 不串：甲不能拿到乙的向量");
        assert_eq!(c.get("查询乙"), Some(vec![9.0, 9.0, 9.0]));
        assert_eq!(c.get("不存在的"), None);
        assert_eq!((c.hits, c.misses), (2, 1), "计数：2 命中 1 未命中");
    }

    #[test]
    fn ttl_zero_always_misses() {
        let mut c = QueryVecCache::new(4, std::time::Duration::ZERO);
        c.put("q".into(), vec![0.5]);
        assert_eq!(c.get("q"), None, "TTL=0 视为立即过期");
        assert_eq!(c.misses, 1);
    }

    #[test]
    fn lru_capacity_evicts_least_recently_used() {
        let mut c = QueryVecCache::new(2, std::time::Duration::from_secs(600));
        c.put("a".into(), vec![1.0]);
        c.put("b".into(), vec![2.0]);
        assert_eq!(c.get("a"), Some(vec![1.0]), "touch a：a 成为最近使用");
        c.put("c".into(), vec![3.0]); // 容量 2 → 逐出 b（最久未用）
        assert_eq!(c.get("b"), None, "b 应被 LRU 逐出");
        assert_eq!(c.get("a"), Some(vec![1.0]), "a 仍在（最近使用）");
        assert_eq!(c.get("c"), Some(vec![3.0]), "c 在");
    }

    #[test]
    fn put_existing_key_is_noop_keeps_first_vector() {
        let mut c = QueryVecCache::new(4, std::time::Duration::from_secs(600));
        c.put("q".into(), vec![1.0]);
        c.put("q".into(), vec![2.0]);
        assert_eq!(c.get("q"), Some(vec![1.0]), "同 key 二次 put 不覆盖（首值生效）");
    }
}

// ═══ W1a：查询重复率统计单测（往返 + 超限聚合 + JSON 形态/隐私红线） ═══
#[cfg(test)]
pub(crate) mod embed_query_stats_tests {
    use super::*;

    fn h(s: &str) -> u64 { query_dup_hash(s) }

    #[test]
    fn query_dup_hash_is_stable_and_text_sensitive() {
        assert_eq!(h("同一查询"), h("同一查询"), "同文本同哈希（固定种子，跨重启对账前提）");
        assert_ne!(h("查询甲"), h("查询乙"), "不同文本不同哈希");
        assert_ne!(h(""), h(" "), "空串与空格不混同");
    }

    #[test]
    fn record_roundtrip_counts_dup_rate_and_top() {
        let mut s = EmbedQueryStats::new(4096);
        let (a, b) = (h("q-甲"), h("q-乙"));
        s.record(a, true);  // 缓存命中路径同样计入 total（重复率看提交层）
        s.record(a, false);
        s.record(a, false);
        s.record(b, false);
        assert_eq!(s.total, 4);
        assert_eq!(s.cache_hits, 1);
        assert_eq!(s.unique(), 2, "两个 distinct 哈希");
        assert_eq!(s.dup_rate(), 0.5, "重复率=1-2/4");
        let top = s.top(10);
        assert_eq!(top.len(), 2);
        assert_eq!(top[0], (a, 3), "top 首项=最高次数；并列取哈希小（确定性）");
        let j = s.to_json();
        assert_eq!(j["total"], serde_json::json!(4));
        assert_eq!(j["unique"], serde_json::json!(2));
        assert_eq!(j["dup_rate"], serde_json::json!(0.5));
        assert_eq!(j["cache_hits"], serde_json::json!(1));
        assert_eq!(j["embed_calls"], serde_json::json!(3), "真实推理=total-cache_hits");
        assert_eq!(j["top"].as_array().unwrap().len(), 2);
        // 隐私红线：任何字段不得含 query 原文——top 只有 16 位 hex 哈希
        let raw = j.to_string();
        assert!(!raw.contains("q-甲") && !raw.contains("q-乙"), "绝不能泄漏原文: {raw}");
        let hash0 = j["top"][0]["hash"].as_str().unwrap();
        assert_eq!(hash0.len(), 16, "hash=16 位 hex: {hash0}");
        assert!(hash0.chars().all(|c| c.is_ascii_hexdigit()), "hex 形态: {hash0}");
    }

    #[test]
    fn capacity_overflow_gatekeeper_aggregates_long_tail() {
        let mut s = EmbedQueryStats::new(2);
        let (a, b, c) = (h("A"), h("B"), h("C"));
        s.record(a, false);
        s.record(b, false); // 表满（cap=2，A/B 计数并列 1）
        s.record(c, false); // 门卫：驱逐并列最小计数中哈希小者，C 入表（确定性，不依赖 A/B 顺序）
        assert_eq!(s.evictions, 1);
        s.record(c, false);
        s.record(c, false); // C 驻留 → 计数 3（高频项存活）
        assert_eq!(s.total, 5);
        assert_eq!(s.map.get(&c).map(|e| e.0), Some(3), "高频项 C 驻留且计数存活");
        // A/B 幸存者计数 1：表内计数和=4，未驻留提交=1
        let j = s.to_json();
        assert_eq!(j["overflow"]["evictions"], serde_json::json!(1));
        assert_eq!(j["overflow"]["calls"], serde_json::json!(1), "total5-表内计数和4");
        assert_eq!(s.unique(), 3, "est=表内2+驱逐1（本例无重入，恰好精确）");
        assert!((s.dup_rate() - 0.4).abs() < 1e-9, "1-3/5=0.4: {}", s.dup_rate());
        // 被驱逐者重入：再让位一次——估计语义（重入高估 unique）按规格成立
        let evicted = if s.map.contains_key(&a) { b } else { a };
        s.record(evicted, false); // 未驻留 → 驱逐幸存者（计数1 < C计数3），重入者入表
        assert_eq!(s.evictions, 2);
        assert_eq!(s.total, 6);
        assert_eq!(s.unique(), 4, "est=表内2+驱逐2（被逐哈希重入按规格计为新 distinct，dup_rate 低估=保守）");
        let j2 = s.to_json();
        assert_eq!(j2["overflow"]["calls"], serde_json::json!(2), "total6-表内计数和4");
        assert_eq!(j2["top"].as_array().unwrap().len(), 2, "top 只含表内项");
        assert_eq!(j2["top"][0]["count"], serde_json::json!(3), "top 首项仍是 C");
    }

    #[test]
    fn gatekeeper_keeps_high_frequency_resident_under_flood() {
        let mut s = EmbedQueryStats::new(4);
        let hot = h("热查询");
        s.record(hot, false);
        s.record(hot, false);
        s.record(hot, false); // 热查询计 3
        for i in 0..100 { s.record(h(&format!("长尾{i}")), false); } // unique 洪水
        assert_eq!(s.total, 103);
        assert_eq!(s.map.len(), 4, "表容量守恒");
        assert_eq!(s.map.get(&hot).map(|e| e.0), Some(3), "高频项洪水下驻留");
        assert_eq!(s.top(1)[0].0, hot, "top-1 仍是热查询");
        assert_eq!(s.evictions, 97, "前 3 个洪水入空位，其后 97 个各逐一个长尾");
        assert_eq!(s.unique(), 101, "本例无重入：4+97 恰好精确（hot+100 长尾）");
        assert!((s.dup_rate() - (1.0 - 101.0 / 103.0)).abs() < 1e-9);
    }

    #[test]
    fn empty_stats_zero_division_safe() {
        let s = EmbedQueryStats::new(4096);
        assert_eq!(s.dup_rate(), 0.0, "total=0 不除零");
        assert_eq!(s.to_json()["dup_rate"], serde_json::json!(0.0));
        assert!(s.top(10).is_empty());
    }

    #[test]
    fn top_truncates_to_requested_n() {
        let mut s = EmbedQueryStats::new(4096);
        for i in 0..20 { s.record(h(&format!("q{i}")), false); }
        assert_eq!(s.top(5).len(), 5, "top(n) 截断");
        assert_eq!(s.top(100).len(), 20, "不足 n 时全量返回");
    }
}

// ═══ ：kg_entities 实体向量常驻单测（常驻命中/戳失效重灌/打分逐位一致/降级） ═══
// RESIDENT_KG 与 ST_KERNEL_DB 都是进程级状态——本模块测试经 W5_ENV_LOCK 串行，
// 且各测试用独立临时库路径（db_path 校验天然触发重灌，互不串数据）。
#[cfg(test)]
pub(crate) mod w5_kg_resident_tests {
    use super::*;
    use crate::queue::{kg_init_schema, kg_upsert_entity}; // 仅测试引用，就地导入避免 lib 构建 unused

    static W5_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 建独立临时库：kg_entities(name,type,desc,vector) 最小 schema + 可选行集
    /// rows: (name, type, vector: Option<Vec<f32>>)，None=NULL 向量（row_ok 过滤对 parity）
    fn w5_setup_db(tag: &str, rows: &[(&str, &str, Option<Vec<f32>>)]) -> String {
        let dir = std::env::temp_dir().join(format!("st_w5_{}_{}", tag, &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("kernel.db").to_string_lossy().to_string();
        let c = Connection::open(&p).unwrap();
        c.execute_batch(
            "CREATE TABLE kg_entities(name TEXT PRIMARY KEY, type TEXT, desc TEXT, vector BLOB);")
            .unwrap();
        for (n, t, v) in rows {
            c.execute("INSERT INTO kg_entities(name,type,desc,vector) VALUES(?,?,?,?)",
                rusqlite::params![n, t, "", v.as_ref().map(|x| vec_to_blob(x))]).unwrap();
        }
        p
    }

    /// 进程级状态串行 + 环境就位；RAII 守卫（持锁到 drop；drop 时清场：标脏+摘 env+删目录）
    /// 双锁：ST_KERNEL_DB 覆盖 kernel_db 解析的第一优先级，须与所有 ST_HOME 敏感
    /// 读者（如 sync:m5_storage_stats 三明治快照）共用 ST_HOME_TEST_LOCK，否则
    /// remove_var 落在读者窗口内会把尾快照撕裂到空 home（发版门并行实测闪败）。
    /// 获取顺序固定 W5→HOME；全仓无反向（持 HOME 再取 ）路径，无死锁。
    struct W5Env {
        _lock: std::sync::MutexGuard<'static, ()>,
        _home: std::sync::MutexGuard<'static, ()>,
        db: String,
    }
    impl W5Env {
        fn new(tag: &str, rows: &[(&str, &str, Option<Vec<f32>>)]) -> W5Env {
            let lock = W5_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let home = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let p = w5_setup_db(tag, rows);
            std::env::set_var("ST_KERNEL_DB", &p);
            W5Env { _lock: lock, _home: home, db: p }
        }
        /// 已自建库（schema/行集定制场景）的包装：持锁 + env 就位
        fn wrap_existing(db: String) -> W5Env {
            let lock = W5_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let home = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            std::env::set_var("ST_KERNEL_DB", &db);
            W5Env { _lock: lock, _home: home, db: db }
        }
    }
    impl Drop for W5Env {
        fn drop(&mut self) {
            kg_resident_mark_reload();               // 下一个测试/环境重灌，不残留本库行
            std::env::remove_var("ST_KERNEL_DB");
            let dir = std::path::Path::new(&self.db).parent().unwrap().to_path_buf();
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// 旧实现参考（逐字对齐改动前代码）：每查询重开库+逐行解码+稳定排序
    fn w5_legacy_reference(db: &str, qv: &[f32], top_n: usize) -> Vec<(String, String)> {
        let conn = Connection::open(db).unwrap();
        let mut stmt = conn.prepare("SELECT name,type,vector FROM kg_entities").unwrap();
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Vec<u8>>(2)?))
        }).unwrap();
        let mut scored: Vec<(f32, String, String)> = rows.filter_map(row_ok)
            .map(|(n, t, v)| (cosine(qv, &blob_to_vec(&v)), n, t))
            .collect();
        scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap());
        scored.iter().take(top_n).map(|(_, n, t)| (n.clone(), t.clone())).collect()
    }

    #[test]
    fn w5_resident_hit_stamp_invalidate_reload() {
        let env = W5Env::new("hit", &[
            ("甲", "A", Some(vec![1.0, 0.0, 0.0])),
            ("乙", "B", Some(vec![0.0, 1.0, 0.0])),
            ("丙", "C", Some(vec![0.0, 0.0, 1.0])),
        ]);
        let qv = vec![1.0f32, 0.0, 0.0];
        // 首查装载；乙/丙同 0 分并列→稳定排序保持行序（乙在前）
        assert_eq!(kg_top_entities(&qv, 2), vec![("甲".into(), "A".into()), ("乙".into(), "B".into())]);
        // 二查命中常驻（同库同戳不重灌）——结果确定性一致
        assert_eq!(kg_top_entities(&qv, 2), vec![("甲".into(), "A".into()), ("乙".into(), "B".into())]);
        // INSERT → 戳变 → 重灌可见（常驻不是只读快照）
        {
            let c = Connection::open(&env.db).unwrap();
            c.execute("INSERT INTO kg_entities(name,type,desc,vector) VALUES('丁','D','',?)",
                rusqlite::params![vec_to_blob(&[0.9f32, 0.1, 0.0])]).unwrap();
        }
        assert_eq!(kg_top_entities(&qv, 2), vec![("甲".into(), "A".into()), ("丁".into(), "D".into())]);
        // DELETE → 戳变 → 重灌可见
        {
            let c = Connection::open(&env.db).unwrap();
            c.execute("DELETE FROM kg_entities WHERE name='丁'", []).unwrap();
        }
        assert_eq!(kg_top_entities(&qv, 2), vec![("甲".into(), "A".into()), ("乙".into(), "B".into())]);
    }

    #[test]
    fn w5_extraction_chain_update_hook_reloads_resident() {
    let _g6_home = crate::conn::g6_pin_home("w5_extraction_chain_update_hook_reloads_resident"); // G6：钉数据根（本测试经 data_file 间接解析，防落生产）
        // schema 用 kg_init_schema 全列形态——kg_upsert_entity（抽取链写漏斗）需要
        // aliases/sources/updated_at 列；本测试同时验证其更新分支的 W5 标脏钩子。
        let dir = std::env::temp_dir().join(format!("st_w5_hook_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("kernel.db").to_string_lossy().to_string();
        {
            let c = Connection::open(&p).unwrap();
            kg_init_schema(&c).unwrap();
            c.execute("INSERT INTO kg_entities(name,type,desc,vector) VALUES('实一','OLD','',?)",
                rusqlite::params![vec_to_blob(&[1.0f32, 0.0, 0.0])]).unwrap();
            c.execute("INSERT INTO kg_entities(name,type,desc,vector) VALUES('空向','N','',NULL)", []).unwrap();
            c.execute("INSERT INTO kg_entities(name,type,desc,vector) VALUES('实三','C','',?)",
                rusqlite::params![vec_to_blob(&[0.5f32, 0.5, 0.0])]).unwrap();
        }
        let _env = W5Env::wrap_existing(p);
        let qv = vec![1.0f32, 0.0, 0.0];
        let got = kg_top_entities(&qv, 10);
        assert!(got.iter().all(|(n, _)| n != "空向"), "NULL 向量行不参与打分（与旧路径一致）: {got:?}");
        assert_eq!(got[0], ("实一".into(), "OLD".into()));
        // 抽取链更新分支：desc 变更 → type 覆盖 + vector 置 NULL + W5 钩子标脏
        {
            let c = Connection::open(&_env.db).unwrap();
            kg_upsert_entity(&c, "实一", "NEW", "新描述", "self", &[], "f.md");
        }
        let got = kg_top_entities(&qv, 10);
        assert!(got.iter().all(|(n, _)| n != "实一"),
            "reembed 置 NULL 后实体退出打分（与当场查库行为一致）: {got:?}");
        // 非重嵌更新分支（desc 不变）：type 就地改 → 钩子标脏 → 重灌可见
        {
            let c = Connection::open(&_env.db).unwrap();
            kg_upsert_entity(&c, "实三", "C2", "", "self", &[], "f2.md");
        }
        assert_eq!(kg_top_entities(&qv, 10)[0], ("实三".into(), "C2".into()),
            "钩子标脏后 type 更新可见");
    }

    /// ═══ 验收核心：打分结果与旧实现逐位一致（语义零漂移）═══
    /// 覆盖面：并列分（稳定排序行序决策）、维度不匹配（zip 截断 parity）、
    /// 非 4 倍数 blob（chunks_exact 丢弃余数 parity）、NULL 向量、中文/标点名、全量排序。
    #[test]
    fn w5_scoring_matches_legacy_bitwise() {
    let _g6_home = crate::conn::g6_pin_home("w5_scoring_matches_legacy_bitwise"); // G6：钉数据根（本测试经 data_file 间接解析，防落生产）
        let env = W5Env::new("bitwise", &[
            ("索引中心", "SYSTEM", Some(vec![0.6f32, 0.8, 0.0])),
            ("晨光", "MODULE", Some(vec![0.6f32, 0.8, 0.0])),   // 与上一行同向量→并列分
            ("短维", "S", Some(vec![1.0f32, 0.0])),               // 2 维 vs 3 维查询→zip 截断
            ("零blob", "Z", Some(vec![])),                        // 空 blob→0 分（旧路径同）
            ("毛刺", "R", None),                                   // NULL→过滤
            (";：晨光，。", "P", Some(vec![0.2f32, 0.3, 0.9])),
        ]);
        // 追加一行 5 字节 blob（非 4 倍数，blob_to_vec 丢余数——两路同解码）
        {
            let c = Connection::open(&env.db).unwrap();
            let mut blob = vec_to_blob(&[0.1f32, 0.2, 0.3]);
            blob.extend_from_slice(&[0xAB, 0xCD]);               // 余数 2 字节
            c.execute("INSERT INTO kg_entities(name,type,desc,vector) VALUES('余数','Q','',?)",
                rusqlite::params![blob]).unwrap();
        }
        let qvs: Vec<Vec<f32>> = vec![
            vec![1.0, 0.0, 0.0],
            vec![0.6, 0.8, 0.0],          // 与两行精确并列
            vec![0.25, 0.25, 0.25],
            vec![1.0, 1.0, 1.0, 1.0],     // 4 维查询 vs 2/3 维实体→zip 截断 parity
            vec![0.0, 0.0, 0.0],          // 零查询→全 0 分→全并列→纯行序
        ];
        for qv in &qvs {
            for top_n in [1usize, 2, 3, 5, 7, 100] {
                let legacy = w5_legacy_reference(&env.db, qv, top_n);
                let resident = kg_top_entities(qv, top_n);
                assert_eq!(legacy, resident,
                    "逐位一致破坏：qv={qv:?} top_n={top_n}\nlegacy={legacy:?}\nresident={resident:?}");
            }
        }
    }

    #[test]
    fn w5_missing_table_degrades_and_self_heals() {
    let _g6_home = crate::conn::g6_pin_home("w5_missing_table_degrades_and_self_heals"); // G6：钉数据根（本测试经 data_file 间接解析，防落生产）
        let dir = std::env::temp_dir().join(format!("st_w5_notable_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("kernel.db").to_string_lossy().to_string();
        {
            let c = Connection::open(&p).unwrap();            // 有库无 kg_entities 表
            c.execute_batch("CREATE TABLE other(x);").unwrap();
        }
        let qv = vec![1.0f32, 0.0, 0.0];
        {
            let _g = W5_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let _gh = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            std::env::set_var("ST_KERNEL_DB", &p);
            assert!(kg_top_entities(&qv, 5).is_empty(), "表缺失降级空结果不 panic（旧实现 unwrap panic）");
            // 表后补 + 行写入 → 下轮自愈可见
            {
                let c = Connection::open(&p).unwrap();
                c.execute_batch(
                    "CREATE TABLE kg_entities(name TEXT PRIMARY KEY, type TEXT, desc TEXT, vector BLOB);
                     INSERT INTO kg_entities VALUES('后补','T','',X'0000803F0000000000000000');").unwrap();
            }
            assert_eq!(kg_top_entities(&qv, 5), vec![("后补".into(), "T".into())]);
            kg_resident_mark_reload();                    // 清场：摘 env 前标脏
            std::env::remove_var("ST_KERNEL_DB");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn w5_open_failure_degrades_to_empty() {
    let _g6_home = crate::conn::g6_pin_home("w5_open_failure_degrades_to_empty"); // G6：钉数据根（本测试经 data_file 间接解析，防落生产）
        // B6 flat_for_search 同款：ST_KERNEL_DB 指向不可创建路径 → 打开失败 → 空结果不 panic
        let dir = std::env::temp_dir().join(format!("st_w5_openfail_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        let _g = W5_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _gh = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("ST_KERNEL_DB", dir.join("nodir").join("kernel.db").to_str().unwrap());
        let qv = vec![1.0f32, 0.0, 0.0];
        assert!(kg_top_entities(&qv, 3).is_empty(), "打开失败降级空结果不 panic");
        kg_resident_mark_reload();
        std::env::remove_var("ST_KERNEL_DB");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn w5_stamp_detects_replace_and_in_place_vector_change_needs_mark() {
        // INSERT OR REPLACE（kg_upsert/import 的写形态）=删旧插新换 rowid → 戳必变
        let env = W5Env::new("replace", &[
            ("实体甲", "A", Some(vec![1.0f32, 0.0, 0.0])),
            ("实体乙", "B", Some(vec![0.0f32, 1.0, 0.0])),
        ]);
        let qv = vec![1.0f32, 0.0, 0.0];
        assert_eq!(kg_top_entities(&qv, 1), vec![("实体甲".into(), "A".into())]);
        {
            let c = Connection::open(&env.db).unwrap();
            c.execute("INSERT OR REPLACE INTO kg_entities(name,type,desc,vector) VALUES('实体乙','B2','',?)",
                rusqlite::params![vec_to_blob(&[0.9f32, 0.1, 0.0])]).unwrap();
        }
        let got = kg_top_entities(&qv, 2);
        assert_eq!(got[0].0, "实体甲");
        assert_eq!(got[1].0, "实体乙");
        assert_eq!(got[1].1, "B2", "REPLACE 换 rowid → 戳变 → 重灌可见");
    }
}

// ═══ W2a：向量扫描剖析微基准（全部 #[ignore]：-- --ignored --nocapture 显式跑） ═══
// 目的：把 scan_ms（T0 实测 55-73ms）分解到「遍历/距离/排序/精排回查」可动手的瓶颈。
// 纪律：只测不改——生产扫描代码零改动；数据用生产 kernel.db（ST_KERNEL_DB 指向副本更安全）；
// 查询向量用确定性 LCG 生成，不加载嵌入模型（避免 1GB GGUF 进基准）。
#[cfg(test)]
pub(crate) mod w2a_scan_profile_bench {
    use super::*;

    fn w2a_db() -> Connection {
        let p = kernel_db();
        assert!(std::path::Path::new(&p).exists(), "缺 kernel.db（ST_KERNEL_DB 指向生产库或副本）: {p}");
        Connection::open(&p).expect("打开 kernel.db")
    }

    fn w2a_i8_rows(conn: &Connection) -> Vec<ChunkRow> {
        let rows = load_chunks_i8_space(conn, None);
        assert!(!rows.is_empty(), "库内无 i8 行（基准前提）");
        rows
    }

    /// 生产 MRL 口径的查询前缀（1024→512 截断重归一化，同 vector_scan 分支）
    fn w2a_qc(qv: &[f32]) -> Vec<f32> {
        let mut p = qv[..MRL_DIM].to_vec();
        let n = p.iter().map(|x| x * x).sum::<f32>().sqrt();
        if n > 0.0 { for x in &mut p { *x /= n; } }
        p
    }

    /// 确定性伪随机单位向量（LCG，可复现）
    fn w2a_query_vec(seed: u64, dim: usize) -> Vec<f32> {
        let mut st = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let mut v: Vec<f32> = (0..dim).map(|_| {
            st = st.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((st >> 33) as f32 / (u32::MAX as f32)) * 2.0 - 1.0
        }).collect();
        let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        if n > 0.0 { for x in &mut v { *x /= n; } }
        v
    }

    fn w2a_ms(t: std::time::Instant) -> f64 { t.elapsed().as_secs_f64() * 1000.0 }

    fn w2a_report(name: &str, samples: &[f64]) {
        let mut s = samples.to_vec();
        s.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let mean = s.iter().sum::<f64>() / s.len() as f64;
        let p50 = s[s.len() / 2];
        println!("  {name:<46} mean {mean:8.2} ms   p50 {p50:8.2} ms");
    }

    /// 生产 i8 主路端到端 + 各阶段分解（同一样本循环，稳态取 mean/p50）
    #[test]
    #[ignore]
    fn w2a_bench_i8_scan_breakdown() {
        let conn = w2a_db();
        let rows = w2a_i8_rows(&conn);
        let n_rows = rows.len();
        let nq = 20usize;
        println!("== W2a i8 扫描分解 == rows={n_rows} 查询维=1024 blob维=512 queries={nq}");
        let qvs: Vec<Vec<f32>> = (0..nq).map(|i| w2a_query_vec(1000 + i as u64, 1024)).collect();
        let qcs: Vec<Vec<f32>> = qvs.iter().map(|qv| w2a_qc(qv)).collect();
        let pool = (20 * I8_RESCORE_FACTOR).max(I8_RESCORE_MIN);

        // ① 纯遍历（内存带宽下限：每行只碰 blob 一个字节）
        let mut s1 = Vec::new();
        for q in 0..nq {
            let t = std::time::Instant::now();
            let mut touch = 0u64;
            for r in &rows {
                if let Some(b) = &r.vector_i8 { touch += b[4] as u64; } else { touch += 1; }
            }
            assert!(touch < u64::MAX);
            if q == 0 { let _ = touch; }
            s1.push(w2a_ms(t));
        }

        // ② 距离计算：生产评分函数 cosine_i8_prefix(512)（含逐行 ssq 范数）
        let mut s2 = Vec::new();
        for q in 0..nq {
            let t = std::time::Instant::now();
            let qc = &qcs[q];
            let mut acc = 0.0f64;
            for r in &rows {
                acc += match &r.vector_i8 { Some(b) => cosine_i8_prefix(qc, b, MRL_DIM), None => 0.0 };
            }
            assert!(acc.is_finite());
            s2.push(w2a_ms(t));
        }

        // ③ dot-only（点积部分，无逐行 ssq——「装载期预计算行范数」机会的收益上限）
        let mut s3 = Vec::new();
        for q in 0..nq {
            let t = std::time::Instant::now();
            let qc = &qcs[q];
            let mut acc = 0.0f64;
            for r in &rows {
                if let Some(b) = &r.vector_i8 {
                    if b.len() == 4 + MRL_DIM {
                        let scale = f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                        let mut s = 0.0f32;
                        for i in 0..MRL_DIM { s += qc[i] * (b[4 + i] as i8 as f32); }
                        acc += (s * scale) as f64;
                    }
                }
            }
            assert!(acc.is_finite());
            s3.push(w2a_ms(t));
        }

        // ④ 距离 + 收集 (i64,f64) 元组（生产 map 段，含分配）
        let mut s4 = Vec::new();
        for q in 0..nq {
            let t = std::time::Instant::now();
            let qc = &qcs[q];
            let lane: Vec<(i64, f64)> = rows.iter()
                .map(|r| (r.id, match &r.vector_i8 { Some(b) => cosine_i8_prefix(qc, b, MRL_DIM), None => 0.0 }))
                .collect();
            assert_eq!(lane.len(), n_rows);
            s4.push(w2a_ms(t));
        }

        // ⑤ 生产粗扫全程：④ + 全量排序 + 取 pool（不含精排）
        let mut s5 = Vec::new();
        for q in 0..nq {
            let t = std::time::Instant::now();
            let qc = &qcs[q];
            let mut lane: Vec<(i64, f64)> = rows.iter()
                .map(|r| (r.id, match &r.vector_i8 { Some(b) => cosine_i8_prefix(qc, b, MRL_DIM), None => 0.0 }))
                .collect();
            lane.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
            assert_eq!(lane.into_iter().take(pool).count(), pool);
            s5.push(w2a_ms(t));
        }

        // ⑤' select_nth_unstable 替代全量排序（机会面对照）
        let mut s5b = Vec::new();
        for q in 0..nq {
            let t = std::time::Instant::now();
            let qc = &qcs[q];
            let mut lane: Vec<(i64, f64)> = rows.iter()
                .map(|r| (r.id, match &r.vector_i8 { Some(b) => cosine_i8_prefix(qc, b, MRL_DIM), None => 0.0 }))
                .collect();
            lane.select_nth_unstable_by(pool - 1, |a, b| b.1.partial_cmp(&a.1).unwrap());
            lane[..pool].sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
            s5b.push(w2a_ms(t));
        }

        // ⑥ 精排回查（生产 rescore_f32_conn：prepare + SQLite IN(80) + f32 全维余弦 + 排序）
        let mut s6 = Vec::new();
        for q in 0..nq {
            let qc = &qcs[q];
            let mut lane: Vec<(i64, f64)> = rows.iter()
                .map(|r| (r.id, match &r.vector_i8 { Some(b) => cosine_i8_prefix(qc, b, MRL_DIM), None => 0.0 }))
                .collect();
            lane.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
            let cands: Vec<(i64, f64)> = lane.into_iter().take(pool).collect();
            let t = std::time::Instant::now();
            let out = rescore_f32_conn(&conn, &qvs[q], cands, 20);
            assert_eq!(out.len(), 20);
            s6.push(w2a_ms(t));
        }

        // ⑦ 生产端到端（FlatIndex:vector_scan i8 路，含精排——对齐 T0 scan 口径）
        let ix = FlatIndex { rows, space: None, i8_mode: true, conn: std::sync::Mutex::new(conn), mrl_dims: Some(MRL_DIM),   // G1-fix-C：conn 方法级 Mutex（机械适配）
            stamp: (-1, -1), proof: Default::default(), cluster_root: Default::default(), vocab: Default::default(), docs_tok: vec![],
            df_tok: Default::default(), avgdl: 0.0,
            docs_field_tok: vec![], df_field: Default::default(), avgdl_field: 0.0 };
        let mut s7 = Vec::new();
        for q in 0..nq {
            let t = std::time::Instant::now();
            let lane = ix.vector_scan(&qvs[q], 20, None);
            assert_eq!(lane.len(), 20);
            s7.push(w2a_ms(t));
        }

        w2a_report("① 纯遍历（内存下限）", &s1);
        w2a_report("② 距离 cosine_i8_prefix(512) 含逐行ssq", &s2);
        w2a_report("③ dot-only（预计算范数机会上限）", &s3);
        w2a_report("④ 距离+收集元组", &s4);
        w2a_report("⑤ ④+全量排序+取pool", &s5);
        w2a_report("⑤' ④+select_nth+局部排序", &s5b);
        w2a_report("⑥ 精排回查 SQLite IN(80)+f32", &s6);
        w2a_report("⑦ 生产端到端 vector_scan", &s7);
    }

    /// f32 全量路对照（i8 落地前的旧路；量化近似成本的对照基线）
    #[test]
    #[ignore]
    fn w2a_bench_f32_scan() {
        let conn = w2a_db();
        let rows = load_chunks_space(&conn, None).expect("w2a 库装载");
        assert!(!rows.is_empty(), "库内无 f32 行");
        let nq = 20usize;
        let dim = rows.iter().map(|r| r.vector.len()).max().unwrap_or(0);
        println!("== W2a f32 全量路 == rows={} dim={dim} queries={nq}", rows.len());
        let qvs: Vec<Vec<f32>> = (0..nq).map(|i| w2a_query_vec(2000 + i as u64, dim)).collect();
        let mut s = Vec::new();
        for q in 0..nq {
            let t = std::time::Instant::now();
            let qv = &qvs[q];
            let mut lane: Vec<(i64, f64)> = Vec::with_capacity(rows.len());
            for r in &rows {
                if !r.vector.is_empty() && r.vector.len() == qv.len() {
                    lane.push((r.id, cosine(qv, &r.vector) as f64));
                }
            }
            lane.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
            lane.truncate(20);
            assert_eq!(lane.len(), 20);
            s.push(w2a_ms(t));
        }
        w2a_report("f32 全量路 cosine(全维)+全量排序", &s);
    }

    /// 并行距离扫描（std:thread:scope 分块，零新依赖——rayon 机会的实测收益代理）
    #[test]
    #[ignore]
    fn w2a_bench_parallel_distance() {
        let conn = w2a_db();
        let rows = w2a_i8_rows(&conn);
        let qc = w2a_qc(&w2a_query_vec(3000, 1024));
        println!("== W2a 并行距离（std::thread::scope 分块 cosine_i8_prefix 512）== rows={}", rows.len());
        for threads in [1usize, 2, 4, 8] {
            let mut samples = Vec::new();
            for _ in 0..10 {
                let t = std::time::Instant::now();
                let total: f64 = std::thread::scope(|s| {
                    let chunk = (rows.len() + threads - 1) / threads;
                    let handles: Vec<_> = rows.chunks(chunk)
                        .map(|ch| s.spawn(|| ch.iter()
                            .map(|r| match &r.vector_i8 { Some(b) => cosine_i8_prefix(&qc, b, MRL_DIM), None => 0.0 })
                            .sum::<f64>()))
                        .collect();
                    handles.into_iter().map(|h| h.join().unwrap()).sum()
                });
                assert!(total.is_finite());
                samples.push(w2a_ms(t));
            }
            w2a_report(&format!("并行距离 threads={threads}"), &samples);
        }
    }

    /// 排序策略隔离（同一份分数上对比全量排序 vs select_nth）
    #[test]
    #[ignore]
    fn w2a_bench_sort_strategies() {
        let conn = w2a_db();
        let rows = w2a_i8_rows(&conn);
        let qc = w2a_qc(&w2a_query_vec(3500, 1024));
        let base: Vec<(i64, f64)> = rows.iter()
            .map(|r| (r.id, match &r.vector_i8 { Some(b) => cosine_i8_prefix(&qc, b, MRL_DIM), None => 0.0 }))
            .collect();
        let pool = (20 * I8_RESCORE_FACTOR).max(I8_RESCORE_MIN);
        println!("== W2a 排序策略 == n={} pool={pool}", base.len());
        let mut full = Vec::new();
        for _ in 0..20 {
            let mut lane = base.clone();
            let t = std::time::Instant::now();
            lane.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
            full.push(w2a_ms(t));
        }
        w2a_report("全量 sort_by", &full);
        let mut sel = Vec::new();
        for _ in 0..20 {
            let mut lane = base.clone();
            let t = std::time::Instant::now();
            lane.select_nth_unstable_by(pool - 1, |a, b| b.1.partial_cmp(&a.1).unwrap());
            lane[..pool].sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
            sel.push(w2a_ms(t));
        }
        w2a_report("select_nth_unstable + 局部排序", &sel);
    }

    /// 精排回查分解：完整 rescore vs 仅 prepare（语句编译成本隔离）
    #[test]
    #[ignore]
    fn w2a_bench_rescore_decompose() {
        let conn = w2a_db();
        let rows = w2a_i8_rows(&conn);
        let qv = w2a_query_vec(4000, 1024);
        let qc = w2a_qc(&qv);
        let pool = (20 * I8_RESCORE_FACTOR).max(I8_RESCORE_MIN);
        let mut lane: Vec<(i64, f64)> = rows.iter()
            .map(|r| (r.id, match &r.vector_i8 { Some(b) => cosine_i8_prefix(&qc, b, MRL_DIM), None => 0.0 }))
            .collect();
        lane.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
        let cands: Vec<(i64, f64)> = lane.into_iter().take(pool).collect();
        println!("== W2a 精排分解 == pool={pool}");
        let mut a = Vec::new();
        for _ in 0..20 {
            let t = std::time::Instant::now();
            let out = rescore_f32_conn(&conn, &qv, cands.clone(), 20);
            assert_eq!(out.len(), 20);
            a.push(w2a_ms(t));
        }
        w2a_report("rescore 完整（prepare+IN(80)+f32余弦）", &a);

        let sql = format!("SELECT id, vector FROM chunks WHERE id IN ({})", vec!["?"; pool].join(","));
        let mut b = Vec::new();
        for _ in 0..20 {
            let t = std::time::Instant::now();
            assert!(conn.prepare(&sql).is_ok());
            b.push(w2a_ms(t));
        }
        w2a_report("仅 prepare IN(80) 语句编译", &b);
    }
    /// entity 车道分解（scan_ms 的另一半：T0 记载「vector_scan+entity 车道为主」）——
    /// kg_top_entities 每查询重开库+19361 实体 f32 blob 反序列化，text.contains 全行扫
    #[test]
    #[ignore]
    fn w2a_bench_entity_lane() {
        let conn = w2a_db();
        let rows = w2a_i8_rows(&conn);
        let qv = w2a_query_vec(6000, 1024);
        let nq = 10usize;
        let mut s_full = Vec::new();
        for _ in 0..nq {
            let t = std::time::Instant::now();
            let names: Vec<String> = kg_top_entities(&qv, 5).into_iter().map(|(n, _)| n).collect();
            assert!(!names.is_empty());
            s_full.push(w2a_ms(t));
        }
        // text.contains 段（拿到 names 后 do_hybrid_timed entity 路的行扫）
        let names: Vec<String> = kg_top_entities(&qv, 5).into_iter().map(|(n, _)| n).collect();
        let mut s_contains = Vec::new();
        for _ in 0..nq {
            let t = std::time::Instant::now();
            let mut hit_rows = 0usize;
            for r in &rows {
                let c = names.iter().filter(|n| r.text.contains(n.as_str())).count();
                if c > 0 { hit_rows += c; }
            }
            let _ = hit_rows;
            s_contains.push(w2a_ms(t));
        }
        println!("== W2a entity 车道分解 == rows={} kg_entities=19361 entity_top=5", rows.len());
        w2a_report("kg_top_entities 全程（开库+反序列化+余弦+排序）", &s_full);
        w2a_report("text.contains 行扫（22154 行×5 名）", &s_contains);
    }

    /// L3 冷缓存对照：生产中每次查询前嵌入器刚跑过 ~1GB GGUF 权重（远超 L3），
    /// 向量 blob 大概率不在缓存——用 256MB 缓冲区清扫模拟驱逐后重测距离扫描
    #[test]
    #[ignore]
    fn w2a_bench_cold_cache_scan() {
        let conn = w2a_db();
        let rows = w2a_i8_rows(&conn);
        let qvs: Vec<Vec<f32>> = (0..10).map(|i| w2a_query_vec(5000 + i as u64, 1024)).collect();
        let qcs: Vec<Vec<f32>> = qvs.iter().map(|qv| w2a_qc(qv)).collect();
        // 256MB 清扫区（M 系 L3 12-32MB，一次全量写扫保证驱逐）
        let mut sweep = vec![0u8; 256 * 1024 * 1024];
        let mut warm = Vec::new();
        let mut cold = Vec::new();
        for q in 0..10 {
            let qc = &qcs[q];
            // 热缓存：直接扫
            let t = std::time::Instant::now();
            let mut acc = 0.0f64;
            for r in &rows {
                acc += match &r.vector_i8 { Some(b) => cosine_i8_prefix(qc, b, MRL_DIM), None => 0.0 };
            }
            assert!(acc.is_finite());
            warm.push(w2a_ms(t));
            // 冷缓存：先写扫 256MB 驱逐 L3，再扫
            for chunk in sweep.chunks_mut(4096) { chunk[0] = chunk[0].wrapping_add(1); }
            let t2 = std::time::Instant::now();
            let mut acc2 = 0.0f64;
            for r in &rows {
                acc2 += match &r.vector_i8 { Some(b) => cosine_i8_prefix(qc, b, MRL_DIM), None => 0.0 };
            }
            assert!(acc2.is_finite());
            cold.push(w2a_ms(t2));
        }
        println!("== W2a 冷缓存对照 == rows={}（256MB 清扫模拟 GGUF 权重驱逐 L3）", rows.len());
        w2a_report("距离扫描 L3 热", &warm);
        w2a_report("距离扫描 L3 冷", &cold);
        // 报告差异倍数
        let wm = warm.iter().sum::<f64>() / warm.len() as f64;
        let cm = cold.iter().sum::<f64>() / cold.len() as f64;
        println!("  冷/热倍数 ≈ {:.1}×（DRAM 流式读 11.4MB blob 的代价）", cm / wm);
        let _ = &mut sweep;
    }
}

#[cfg(test)]
pub(crate) mod flat_index_tests {
    use super::*;
    use crate::agent::bm25_top; // 仅测试引用，就地导入避免 lib 构建 unused

    fn row(id: i64, text: &str, vec2: [f32; 2]) -> ChunkRow {
        ChunkRow { id, file: format!("f{id}.md"), section: format!("s{id}"), ctype: "fact".into(),
            date: "2026-09-22".into(), text: text.into(), vector: vec2.to_vec(), vector_i8: None,
            alias: String::new() }
    }

    fn idx() -> FlatIndex {
        let rows = vec![
            row(1, "熔断 限流 规则 详解", [1.0, 0.0]),
            row(2, "完全 无关 的 内容", [0.0, 1.0]),
            row(3, "熔断 阈值 配置", [0.8, 0.6]),
        ];
        let mut ix = FlatIndex { rows, space: None, i8_mode: false,
            conn: std::sync::Mutex::new(Connection::open_in_memory().unwrap()), mrl_dims: None,   // G1-fix-C：conn 方法级 Mutex（机械适配）
            stamp: (3, 3), proof: Default::default(), cluster_root: Default::default(), vocab: Default::default(), docs_tok: vec![],
            df_tok: Default::default(), avgdl: 0.0,
            docs_field_tok: vec![], df_field: Default::default(), avgdl_field: 0.0 };
        ix.build_tokens();
        ix
    }

    #[test]
    fn vector_scan_ranks_by_cosine_and_respects_top_n() {
        let ix = idx();
        let lane = ix.vector_scan(&[1.0, 0.0], 2, None);
        assert_eq!(lane.len(), 2, "top_n=2 只回 2 条");
        assert_eq!(lane[0].0, 1, "同向向量应排第一: {lane:?}");
        assert!((lane[0].1 - 1.0).abs() < 1e-5, "cos=1: {lane:?}");
        assert_eq!(lane[1].0, 3, "0.8/0.6 夹角小于正交: {lane:?}");
        assert!((lane[1].1 - 0.8).abs() < 1e-5, "cos=0.8: {lane:?}");
    }

    #[test]
    fn text_scan_ranks_keyword_doc_first() {
        let ix = idx();
        let lane = ix.text_scan("熔断 规则", 3, None);
        assert!(!lane.is_empty());
        assert!(lane[0].0 == 1 || lane[0].0 == 3, "含关键词的块应居首: {lane:?}");
        assert!(lane[0].1 > 0.0, "命中词应有正分: {lane:?}");
        // 完全不含查询词的块分数应为 0（仍可能因 top_n 进列表，但必在命中块之后）
        if lane.len() == 3 {
            assert_eq!(lane[2].0, 2);
            assert_eq!(lane[2].1, 0.0);
        }
    }

    #[test]
    fn memory_report_shape_and_query_discard_semantics() {
        let mut ix = idx();
        let r = ix.memory_report();
        assert_eq!(r["kind"], "flat");
        assert_eq!(r["chunks"], 3);
        assert_eq!(r["resident"], false);
        ix.incremental_upsert(&[]);            // 查询即弃：no-op 不炸
        assert_eq!(ix.rebuild_if_needed(), false); // 无图结构：不重建
    }

    #[test]
    fn vector_scan_space_param_ignored_by_flat() {
        // FlatIndex 构造期已按 space 过滤，scan 的 space 参数是留作多空间视图的占位
        let ix = idx();
        let a = ix.vector_scan(&[0.0, 1.0], 1, None);
        let b = ix.vector_scan(&[0.0, 1.0], 1, Some("任意空间"));
        assert_eq!(a, b, "Flat 忽略 scan 期 space：两调用应一致");
    }

    #[test]
    fn i8_blob_roundtrip_and_scale_header() {
        let v = vec![0.5f32, -0.25, 0.125, 0.0];
        let b = vec_to_i8_blob(&v);
        assert_eq!(b.len(), 4 + v.len(), "头 4B scale + dim 字节");
        let scale = f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        assert!((scale - 0.5 / 127.0).abs() < 1e-9, "scale=max/127: {scale}");
        // 反量化误差 ≤ 半步（scale/2）
        for (i, x) in v.iter().enumerate() {
            let dq = (b[4 + i] as i8) as f32 * scale;
            assert!((dq - x).abs() <= scale + 1e-6, "第{i} 维误差超半步: {dq} vs {x}");
        }
        // 全零向量不炸（scale=1）
        let z = vec_to_i8_blob(&[0.0, 0.0]);
        assert_eq!(f32::from_le_bytes([z[0], z[1], z[2], z[3]]), 1.0);
    }

    #[test]
    fn dot_i8_ranks_same_as_f32_on_clean_vectors() {
        let q = [0.9f32, 0.435889894354]; // 近归一化
        let docs = vec![[1.0f32, 0.0], [0.8, 0.6], [0.0, 1.0]];
        let mut f32_lane: Vec<(usize, f64)> = docs.iter().enumerate()
            .map(|(i, d)| (i, cosine(&q, d) as f64)).collect();
        f32_lane.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
        let mut i8_lane: Vec<(usize, f64)> = docs.iter().enumerate()
            .map(|(i, d)| (i, dot_i8(&q, &vec_to_i8_blob(d)))).collect();
        i8_lane.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
        let f_ids: Vec<usize> = f32_lane.iter().map(|(i, _)| *i).collect();
        let q_ids: Vec<usize> = i8_lane.iter().map(|(i, _)| *i).collect();
        assert_eq!(f_ids, q_ids, "量化前后排序一致: {f32_lane:?} vs {i8_lane:?}");
    }

    #[test]
    fn text_scan_survives_row_token_desync() {
        // 回归复现：rows 被 prune 而分词未同步→ 旧实现 rows[i] 越界 panic
        let mut ix = idx();
        let stale_len = ix.docs_tok.len();
        ix.rows.truncate(1); // 模拟只 prune 行、不动 docs_tok 的失配现场
        assert!(ix.docs_tok.len() > ix.rows.len());
        let lane = ix.text_scan("熔断 规则", 3, None); // 修复前在此 panic
        assert!(lane.iter().all(|(id, _)| *id == 1), "越界区不得出现在结果: {lane:?}");
        // notify_file 修复路径：build_tokens 重建后对齐
        ix.build_tokens();
        assert_eq!(ix.docs_tok.len(), ix.rows.len());
        let _ = stale_len;
        let lane2 = ix.text_scan("熔断", 3, None);
        assert!(lane2.len() <= ix.rows.len());
    }

    #[test]
    fn incremental_upsert_appends_with_tokens() {
        // T2.3：常驻增量语义=追加（行+分词+df+avgdl 同步）；替换/删除由文件级 prune+戳校验承担
        let mut ix = idx();
        ix.incremental_upsert(&[row(9, "新入块 熔断", [0.5, 0.5])]);
        assert_eq!(ix.rows().len(), 4, "追加新行");
        assert_eq!(ix.rows()[3].id, 9);
        assert_eq!(ix.docs_tok.len(), 4, "分词序列同步");
        let lane = ix.text_scan("新入块", 1, None);
        assert_eq!(lane[0].0, 9, "新块可被检索: {lane:?}");
    }

    #[test]
    fn l10_first_incremental_doc_gets_true_avgdl() {
        // L10：空表首条增量——原 max(1) 钳位把空表当 1 条，avgdl=dl/2 且偏差
        // 永久带入（后续均值全体偏低直到全量重建）；修后 n=0 → 首条即真均值。
        let mut ix = FlatIndex { rows: vec![], space: None, i8_mode: false,
            conn: std::sync::Mutex::new(Connection::open_in_memory().unwrap()), mrl_dims: None,   // G1-fix-C：conn 方法级 Mutex（机械适配）
            stamp: (0, 0), proof: Default::default(), cluster_root: Default::default(), vocab: Default::default(), docs_tok: vec![],
            df_tok: Default::default(), avgdl: 0.0,
            docs_field_tok: vec![], df_field: Default::default(), avgdl_field: 0.0 };
        ix.incremental_upsert(&[row(1, "熔断 阈值 配置", [1.0, 0.0])]);
        assert_eq!(ix.avgdl, ix.docs_tok[0].len() as f64,
            "首条主词袋 avgdl=自身 dl（非 dl/2）：{}", ix.avgdl);
        assert_eq!(ix.avgdl_field, ix.docs_field_tok[0].len() as f64,
            "首条字段词袋 avgdl_field=自身 fdl（非 fdl/2）：{}", ix.avgdl_field);
    }

    // ═══ ：bm25 file/section 字段加权 ═══

    /// 自定义 file/section 的行构造（字段加权场景：file 名承载查询词）
    fn row_fs(id: i64, file: &str, section: &str, text: &str) -> ChunkRow {
        ChunkRow { id, file: file.into(), section: section.into(), ctype: "fact".into(),
            date: String::new(), text: text.into(), vector: vec![], vector_i8: None,
            alias: String::new() }
    }

    /// A：文件名承载「100001」而正文无该词（纯文件名关键词场景）；B：正文含另一查询词；
    /// C：完全无关（零分对照）
    fn field_idx() -> FlatIndex {
        let rows = vec![
            row_fs(1, "2026-03-04-gitlog-工单100001.md", "处理记录", "异步队列 超时 缩短"),
            row_fs(2, "readme-notes.md", "说明", "熔断 阈值 配置"),
            row_fs(3, "other.md", "杂项", "完全 无关 的 内容"),
        ];
        let mut ix = FlatIndex { rows, space: None, i8_mode: false,
            conn: std::sync::Mutex::new(Connection::open_in_memory().unwrap()), mrl_dims: None,   // conn 方法级 Mutex
            stamp: (3, 3), proof: Default::default(), cluster_root: Default::default(), vocab: Default::default(), docs_tok: vec![],
            df_tok: Default::default(), avgdl: 0.0,
            docs_field_tok: vec![], df_field: Default::default(), avgdl_field: 0.0 };
        ix.build_tokens();
        ix
    }

    #[test]
    fn r4b_field_tokens_materialized_in_resident_index() {
        // 装载面预存：字段词袋与行平行同序、共享 vocab intern、字段语料独立 df（与主词袋互不污染）
        let ix = field_idx();
        assert_eq!(ix.docs_field_tok.len(), ix.rows.len(), "字段词袋与 docs_tok 平行同序");
        let qid = *ix.vocab.get("100001").expect("file 名 token 已入共享词表");
        assert!(ix.docs_field_tok[0].contains(&qid), "A 字段词袋含 100001");
        assert_eq!(*ix.df_field.get(&qid).unwrap_or(&0), 1, "字段语料独立 df 统计");
        assert!(!ix.docs_tok[0].contains(&qid), "text 主词袋不含 file-only token");
        assert_eq!(*ix.df_tok.get(&qid).unwrap_or(&0), 0, "主 df 不被字段 token 污染");
    }

    #[test]
    fn r4b_field_weight_zero_matches_legacy_bitwise() {
        // 缺省（0.0）与显式 0.0 输出逐位一致；file 含查询词而 text 不含的块 W=0 时得 0 分
        // （「file 仅透传不参与打分」行为锚）；字段词袋无查询词的块跨 W 分数逐位不变
        let ix = field_idx();
        // 缺省=0.6：零漂移锚改为显式 0.0
        let _g = RequestParamsGuard::arm(HybridParams { bm25_field_weight: 0.0, ..Default::default() });
        let lane_default = ix.text_scan("100001 熔断", 3, None);
        let lane_zero = ix.text_scan("100001 熔断", 3, None);
        drop(_g);
        assert_eq!(lane_default, lane_zero, "同参数两次调用须逐位一致（确定性）");
        let a = lane_zero.iter().find(|(id, _)| *id == 1).expect("A 在结果内");
        assert_eq!(a.1, 0.0, "W=0 时 file-only 命中不得产生得分: {lane_zero:?}");
        let b0 = lane_zero.iter().find(|(id, _)| *id == 2).unwrap().1;
        assert!(b0 > 0.0);
        let _g2 = RequestParamsGuard::arm(HybridParams { bm25_field_weight: 1.0, ..Default::default() });
        let lane_w1 = ix.text_scan("100001 熔断", 3, None);
        drop(_g2);
        let b1 = lane_w1.iter().find(|(id, _)| *id == 2).unwrap().1;
        assert_eq!(b0, b1, "B 字段词袋无查询词，跨 W 逐位一致（字段子得分只加不加扰）");
    }

    #[test]
    fn r4b_field_weight_pulls_up_file_bearing_doc() {
        // 核心场景：查询词只在 file 名、不在任何 text——W=0 全体零分（兜不住），
        // W=1.0 该块由字段子得分拉起为唯一正分块居首
        let ix = field_idx();
        let _g0 = RequestParamsGuard::arm(HybridParams { bm25_field_weight: 0.0, ..Default::default() });
        let lane0 = ix.text_scan("100001", 3, None);
        drop(_g0);
        assert!(lane0.iter().all(|(_, s)| *s == 0.0), "W=0 全体零分: {lane0:?}");
        let _g = RequestParamsGuard::arm(HybridParams { bm25_field_weight: 1.0, ..Default::default() });
        let lane1 = ix.text_scan("100001", 3, None);
        drop(_g);
        assert_eq!(lane1[0].0, 1, "file 承载查询词的块被拉到首位: {lane1:?}");
        assert!(lane1[0].1 > 0.0);
    }

    #[test]
    fn r4b_incremental_upsert_syncs_field_tokens() {
        // 增量写入与装载同口径：新块字段词袋同步入驻留表，W>0 即可被 file 命中拉起
        let rows = vec![row_fs(2, "readme-notes.md", "说明", "熔断 阈值 配置")];
        let mut ix = FlatIndex { rows, space: None, i8_mode: false,
            conn: std::sync::Mutex::new(Connection::open_in_memory().unwrap()), mrl_dims: None,   // conn 方法级 Mutex
            stamp: (1, 1), proof: Default::default(), cluster_root: Default::default(), vocab: Default::default(), docs_tok: vec![],
            df_tok: Default::default(), avgdl: 0.0,
            docs_field_tok: vec![], df_field: Default::default(), avgdl_field: 0.0 };
        ix.build_tokens();
        ix.incremental_upsert(&[row_fs(9, "gitlog-工单100001.md", "处理", "无关 正文")]);
        assert_eq!(ix.docs_field_tok.len(), 2, "字段词袋随增量同步追加");
        let _g = RequestParamsGuard::arm(HybridParams { bm25_field_weight: 1.0, ..Default::default() });
        let lane = ix.text_scan("100001", 2, None);
        drop(_g);
        assert_eq!(lane[0].0, 9, "增量块经字段命中拉起: {lane:?}");
    }

    #[test]
    fn r4b_bm25_top_same_field_semantics() {
        // 独立 bm25_top 与驻留 text_scan 同口径：W=0 与缺省一致（file 不参与），
        // W>0 时 file-only 命中块居首
        let rows = vec![
            row_fs(1, "2026-03-04-gitlog-工单100001.md", "处理记录", "异步队列 超时 缩短"),
            row_fs(2, "readme-notes.md", "说明", "熔断 阈值 配置"),
            row_fs(3, "other.md", "杂项", "完全 无关 的 内容"),
        ];
        let top_default = bm25_top(&rows, "100001", 3);
        let _g = RequestParamsGuard::arm(HybridParams { bm25_field_weight: 0.0, ..Default::default() });
        let top_zero = bm25_top(&rows, "100001", 3);
        drop(_g);
        let files: Vec<&str> = top_default.iter().map(|r| r.file.as_str()).collect();
        let files_zero: Vec<&str> = top_zero.iter().map(|r| r.file.as_str()).collect();
        assert_eq!(files, files_zero, "bm25_top 缺省与显式 0.0 同序（零漂移）");
        let _g2 = RequestParamsGuard::arm(HybridParams { bm25_field_weight: 1.0, ..Default::default() });
        let top1 = bm25_top(&rows, "100001", 3);
        drop(_g2);
        assert_eq!(top1[0].file, "2026-03-04-gitlog-工单100001.md",
            "bm25_top W>0 时 file-only 命中块居首: {files:?}");
    }

    #[test]
    fn mrl_prefix_cosine_ranks_like_truncated_f32() {
        // 1024 维合成数据（前 512 维承载区分度），512 截断余弦与 f32 截断余弦排序一致
        let mk = |seed: f32, dominant: bool| -> Vec<f32> {
            let mut v = vec![0.01f32; 1024];
            for i in 0..1024 { v[i] += (seed * (i as f32 + 1.0)).sin() * 0.02; }
            if dominant { v[3] = 0.9; v[7] = 0.4; } // 信号集中在前缀
            let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            for x in &mut v { *x /= n; }
            v
        };
        let q = mk(1.3, false);
        let docs = vec![(1i64, mk(2.0, true)), (2, mk(3.0, false)), (3, mk(4.0, true))];
        let mut qp = q[..512].to_vec();
        let n = qp.iter().map(|x| x * x).sum::<f32>().sqrt();
        for x in &mut qp { *x /= n; }
        let mut f32_lane: Vec<(i64, f64)> = docs.iter().map(|(id, d)| {
            let dp = d[..512].to_vec();
            let dn = dp.iter().map(|x| x * x).sum::<f32>().sqrt();
            (*id, (qp.iter().zip(&dp).map(|(a, b)| a * b).sum::<f32>() / dn) as f64)
        }).collect();
        f32_lane.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
        let mut i8_lane: Vec<(i64, f64)> = docs.iter()
            .map(|(id, d)| (*id, cosine_i8_prefix(&qp, &vec_to_i8_blob(d), 512))).collect();
        i8_lane.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
        assert_eq!(
            f32_lane.iter().map(|(i, _)| *i).collect::<Vec<_>>(),
            i8_lane.iter().map(|(i, _)| *i).collect::<Vec<_>>(),
            "512 截断 i8 与 f32 同序: {f32_lane:?} vs {i8_lane:?}");
        // 维度越界防御
        assert_eq!(cosine_i8_prefix(&qp, &vec_to_i8_blob(&[0.0; 8]), 512), 0.0);
    }

    #[test]
    fn flat_i8_mode_scan_with_rescore_matches_f32_top1() {
        // 真 in-memory 库：建表+双写插入+i8_ready → FlatIndex:load 走 i8 路，重打分后 top1 与 f32 一致
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, \
             date TEXT, text TEXT, vector BLOB, vector_i8 BLOB, alias_tokens TEXT NOT NULL DEFAULT '');").unwrap();
        let docs: Vec<(i64, &str, [f32; 2])> = vec![
            (1, "同向文档", [1.0, 0.0]), (2, "正交文档", [0.0, 1.0]), (3, "斜向文档", [0.8, 0.6])];
        for (id, text, v) in &docs {
            conn.execute("INSERT INTO chunks(id,file,section,type,date,text,vector,vector_i8) \
                VALUES(?1,'f.md','s','fact','2026-09-22',?2,?3,?4)",
                rusqlite::params![id, text, vec_to_blob(&v.to_vec()), vec_to_i8_blob(&v.to_vec())]).unwrap();
        }
        assert!(i8_ready(&conn, None), "全量有 i8 应就绪");
        let ix = FlatIndex::load(conn, None);
        assert!(ix.i8_mode);
        let lane = ix.vector_scan(&[1.0, 0.0], 3, None);
        assert_eq!(lane[0].0, 1, "重打分后同向应居首: {lane:?}");
        assert!((lane[0].1 - 1.0).abs() < 1e-5, "f32 精排分数: {lane:?}");
        // 维度不符防御
        assert_eq!(dot_i8(&[1.0], &vec_to_i8_blob(&[1.0f32, 0.0])), 0.0);
    }

    #[test]
    fn w4_dim_guard_old_dim_rows_skip_vector_scoring() {
    let _g6_home = crate::conn::g6_pin_home("w4_dim_guard_old_dim_rows_skip_vector_scoring"); // G6：钉数据根（本测试经 data_file 间接解析，防落生产）
        // W4 维度守卫：混合维库（嵌入模型升级后旧维残留）——旧维行不参与向量打分
        // （跳过，而非 cosine zip 截断静默部分余弦），且不 panic。f32 装配路 + i8 精排路双覆盖。
        // f32 路：3 行 4 维主流 + 2 行 2 维旧维（vector_i8 NULL → i8_ready=false 走 f32）
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, \
             date TEXT, text TEXT, vector BLOB, vector_i8 BLOB, alias_tokens TEXT NOT NULL DEFAULT '');").unwrap();
        let docs: Vec<(i64, &str, Vec<f32>)> = vec![
            (1, "同向新维", vec![1.0, 0.0, 0.0, 0.0]),
            (2, "正交新维", vec![0.0, 1.0, 0.0, 0.0]),
            (3, "斜向新维", vec![0.8, 0.6, 0.0, 0.0]),
            (4, "旧维甲", vec![1.0, 0.0]),
            (5, "旧维乙", vec![0.0, 1.0]),
        ];
        for (id, text, v) in &docs {
            conn.execute("INSERT INTO chunks(id,file,section,type,date,text,vector,vector_i8) \
                VALUES(?1,'f.md','s','fact','2026-09-22',?2,?3,NULL)",
                rusqlite::params![id, text, vec_to_blob(v)]).unwrap();
        }
        let ix = FlatIndex::load(conn, None);
        assert!(!ix.i8_mode, "vector_i8 有 NULL 应走 f32 路");
        let lane = ix.vector_scan(&[1.0, 0.0, 0.0, 0.0], 5, None);
        let ids: Vec<i64> = lane.iter().map(|(i, _)| *i).collect();
        assert_eq!(ids, vec![1, 3, 2], "旧维行 4/5 跳过，主流维序分不变: {lane:?}");
        assert!((lane[0].1 - 1.0).abs() < 1e-5 && (lane[1].1 - 0.8).abs() < 1e-5, "分数逐位: {lane:?}");
        let lane2 = ix.vector_scan(&[1.0, 0.0, 0.0, 0.0], 2, None);
        assert_eq!(lane2.iter().map(|(i, _)| *i).collect::<Vec<_>>(), vec![1, 3]);
        // i8 路：3 行 4 维 + 1 行 2 维旧维（全部填 i8 → i8_ready=true）。旧维 blob 粗扫 0 分
        // （既有 dot_i8 维度防御），但会混入候选池——精排必须把旧维 f32 候选弃掉。
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, \
             date TEXT, text TEXT, vector BLOB, vector_i8 BLOB, alias_tokens TEXT NOT NULL DEFAULT '');").unwrap();
        let docs8: Vec<(i64, &str, Vec<f32>)> = vec![
            (1, "同向新维", vec![1.0, 0.0, 0.0, 0.0]),
            (2, "正交新维", vec![0.0, 1.0, 0.0, 0.0]),
            (3, "斜向新维", vec![0.8, 0.6, 0.0, 0.0]),
            (4, "旧维甲", vec![1.0, 0.0]),
        ];
        for (id, text, v) in &docs8 {
            conn.execute("INSERT INTO chunks(id,file,section,type,date,text,vector,vector_i8) \
                VALUES(?1,'f.md','s','fact','2026-09-22',?2,?3,?4)",
                rusqlite::params![id, text, vec_to_blob(v), vec_to_i8_blob(v)]).unwrap();
        }
        let ix = FlatIndex::load(conn, None);
        assert!(ix.i8_mode, "全量有 i8 应走量化路");
        let lane = ix.vector_scan(&[1.0, 0.0, 0.0, 0.0], 4, None);
        let ids: Vec<i64> = lane.iter().map(|(i, _)| *i).collect();
        assert!(!ids.contains(&4), "精排须弃旧维候选（不因 zip 截断混入高分）: {lane:?}");
        assert_eq!(ids, vec![1, 3, 2], "主流维序不变: {lane:?}");
    }

    #[test]
    fn w4_cosine_dim_mismatch_zip_truncation_bounded_distortion() {
        // W4 留档：cosine 维度不匹配现状口径——zip 截断=前 min(len) 维部分余弦
        // （有界失真：值域仍 [-1,1]，不 panic 不跳过；子空间投影语义）。本体保留不改，
        // 守卫在上游（vector_scan/rescore_f32_conn/forget_restore_in，见 w4_* 单测）。
        assert_eq!(cosine(&[1.0, 0.0, 0.0, 0.0], &[1.0, 0.0]), 1.0, "前 2 维同向→截断满分（失真上界）");
        assert_eq!(cosine(&[0.0, 1.0, 0.0, 0.0], &[0.0, 1.0]), 1.0);
        assert_eq!(cosine(&[1.0, 0.0, 0.0, 0.0], &[0.0, 1.0]), 0.0, "前缀正交→0（漏掉后维信息）");
        assert!((cosine(&[0.6, 0.8, 0.0, 0.0], &[0.0, 1.0]) - 0.8).abs() < 1e-6, "部分余弦=前缀维点积");
        assert_eq!(cosine(&[1.0, 0.0], &[1.0, 0.0, 0.0, 0.0]), 1.0, "zip 取短边：文档侧截断同样生效");
        assert_eq!(cosine(&[1.0, 2.0], &[]), 0.0, "空向量→0（无向量行既有行为，守卫不误伤）");
    }

    /// f32 装载链 Result 化——无 chunks 表（fresh 库/损坏库）时
    /// load_chunks_space 双形态（None/space）Err 上抛而非旧实现两处 .expect panic。
    #[test]
    fn m3_load_chunks_space_missing_table_err_not_panic() {
        let conn = Connection::open_in_memory().unwrap();
        let e = load_chunks_space(&conn, None).err().expect("无表须 Err 而非 panic");
        assert!(e.contains("chunks"), "报错须指向 chunks 装载: {e}");
        assert!(load_chunks_space(&conn, Some("sp")).is_err(), "space 形态同口径 Err");
    }

    /// FlatIndex:load 兼容入口对坏库零 panic——降级空索引+脏戳 (-1,-1)+warn 留痕
    ///（首载占位/兼容消费方同款口径；生产检索路径经 try_load Err 上抛，见 flat_for_search）。
    #[test]
    fn m3_flat_load_degrades_to_empty_on_broken_db() {
        let _g6_home = crate::conn::g6_pin_home("m3_flat_load_degrades_to_empty_on_broken_db");
        let conn = Connection::open_in_memory().unwrap();
        let ix = FlatIndex::load(conn, None);
        assert!(ix.rows().is_empty(), "坏库须降级空行集而非 panic");
        assert_eq!(ix.stamp, (-1, -1), "降级索引须携带脏戳（下轮强制重装自愈）");
        assert!(ix.text_scan("任意查询", 5, None).is_empty(), "空索引检索空结果");
        // warn 留痕断言（thread 级日志路径钉在 g6 临时根； 异步落盘先冲刷）
        crate::log::log_flush_wait(2000);
        let log = std::fs::read_to_string(crate::log::log_path_override_get()).unwrap_or_default();
        assert!(log.contains("FlatIndex load failed"), "degraded warn must be logged: {log}");
    }

    /// space 检索对「库可开但表缺失」——装载失败 Err 上抛（do_hybrid_timed 降级空
    /// 结果+warn），旧实现此处 .expect("chunks(space) 查询") panic（残留缺口主形态）。
    #[test]
    fn m3_flat_for_search_space_broken_db_err_not_panic() {
        let _g = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_m3space_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        // 库文件可创建可打开、但无 chunks 表：开库成功 → 装载链 prepare 失败 → 须 Err
        std::env::set_var("ST_KERNEL_DB", dir.join("kernel.db").to_str().unwrap());
        let r = flat_for_search(Some("space-x"));
        std::env::remove_var("ST_KERNEL_DB");
        let e = r.err().expect("表缺失须 Err 上抛而非 panic");
        assert!(e.contains("装载失败") || e.contains("chunks"), "报错须指向装载环节: {e}");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 常驻重装判定——戳失配/空行集自愈为既有口径；
    /// 本测主断言 (-1,-1) 双重形态的显式强制重装（旧实现双侧同为 (-1,-1) 时判等相等，
    /// 吞掉 mark_reload 脏戳/首载占位的强制重装意图）。
    #[test]
    fn f15_resident_needs_reload_invalid_stamp_forces_reload() {
        // 既有口径回归：戳一致非空不重装；失配重装；空行集但库非空自愈重装
        assert!(!resident_needs_reload((2, 2), (2, 2), false), "稳态不重装");
        assert!(resident_needs_reload((2, 2), (3, 3), false), "数据变更须重装");
        assert!(resident_needs_reload((2, 2), (2, 2), true), "空行集+库非空须自愈重装");
        assert!(!resident_needs_reload((0, 0), (0, 0), true), "空库合法空态不重装（(0,0) 有效戳）");
        // F15 主形态：任一侧 (-1,-1) 显式强制重装
        assert!(resident_needs_reload((-1, -1), (-1, -1), false),
            "双侧无效戳（脏戳×戳查询失败交叠）须强制重装——旧实现此处判等跳过");
        assert!(resident_needs_reload((5, 5), (-1, -1), false), "当轮戳查询失败须强制重装");
        assert!(resident_needs_reload((-1, -1), (5, 5), false), "脏戳（mark_reload/占位）须强制重装");
    }

    /// M3→G 票翻案：parquet 快照装载路退役（do_search 已重接
    /// kernel.db chunks 活表）——本锚随之翻案为活表装载降级锚：kernel.db 不可开
    /// 环境降级空+warn 留痕不 panic（/ 零 panic 口径延续，do_search 层另有
    /// retrieval:g_live_table_tests 降级锚）。
    #[test]
    fn m3_snapshot_missing_degrades_empty_not_panic() {
        let _g6_home = crate::conn::g6_pin_home("m3_snapshot_missing_degrades_empty_not_panic");
        let rows = crate::retrieval::load_chunks_live();
        assert!(rows.is_empty(), "kernel.db 不可开须降级空（活表装载）");
        crate::log::log_flush_wait(2000);
        let log = std::fs::read_to_string(crate::log::log_path_override_get()).unwrap_or_default();
        assert!(log.contains("supporting corpus degraded to empty"), "degraded warn must be logged: {log}");
    }
}

// ═══ （ 同族）：claims_check 句级管道开库失败降级回归 ═══
#[cfg(test)]
pub(crate) mod r4_claims_sentence_open_tests {
    use super::*;
    // S4 测试卫生：改用 kg.rs r4_panic_surface_tests 的 RAII 守卫（pub(crate) 化），
    // 替内联 set_var/remove_var——被测函数中途 panic 时 Drop 仍摘 ST_KERNEL_DB，
    // 不漏坏路径给后续测试（api_mem.rs r4 links 同款改造属 S2 并行域，由对应模块负责）
    use crate::kg::r4_panic_surface_tests::pin_broken_kernel;

    #[tokio::test]
    async fn r4_kernel_open_failure_degrades_to_error_json() {
        let _env = pin_broken_kernel("claims");
        let v = claims_check_sentences_spaced("第一句。第二句。", false, None).await;
        assert_eq!(v["error"].as_str().unwrap_or_default(), "kernel.db 不可用",
            "句级管道开库失败须降级 JSON（原 expect panic 断连）: {v}");
        assert_eq!(v["results"].as_array().map(|a| a.len()), Some(0), "{v}");
    }
}

// ═══ GUI 卡死句级管线迁出（spawn_blocking）+ 进度通道 + 假件注路 ═══
#[cfg(test)]
pub(crate) mod claims_async_pipeline_tests {
    use super::*;

    /// 夹具：钉 ST_HOME → kernel.db/memory.db 全落临时目录（g6_pin_home 同款纪律；
    /// ST_HOME_TEST_LOCK 全程持锁，spawn_blocking 段读环境仍钉在临时根）。
    /// 双库 memories 最小超集（agent fixture 同款口径）+ links；无模型环境 embed_query_shared
    /// 降级空向量（X2 口径）、hybrid hits 空——本域锚进度计数/假件注路/响应形状，非召回质量。
    fn claims_fx(tag: &str) -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let lock = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_claimsfx_{tag}_{}", &uuid_v4()[..8]));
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

    /// 拆句样例：split_sentences 六字下限——三句各 ≥6 字（含句号）；句中专名与下方
    /// kernel.db 种子记忆正文词面重合（BM25 车道可命中，无模型环境向量道降级空不影响）
    const THREE_SENT: &str = "熔断阈值这条结论还成立。预算闸门的规则也仍然有效。降级路径依旧保持可用。";

    /// kernel.db 种子：三句各配一条词面重合的 active 记忆。vector 须为合法 f32 blob
    /// （load_mem_rows 对 NULL/坏 blob 行 filter_map 丢弃——seed 用 16 维全 0.1 占位；
    /// 无模型环境查询向量降级空、cosine=0 属预期，BM25 词面车道保命中非空证据链，
    /// 以触发每句 LLM 假件注路）
    fn seed_kernel_hits() {
        let k = Connection::open(kernel_db()).unwrap();
        let blob = vec_to_blob(&vec![0.1f32; 16]);
        for (id, t, c) in [("k1", "熔断阈值", "熔断阈值按连续错误率触发"),
                           ("k2", "预算闸门", "预算闸门规则约束并发配额上限"),
                           ("k3", "降级路径", "降级路径保持可用由配置开关控制")] {
            k.execute(
                "INSERT INTO memories(id,title,content,type,importance,labels,status,vector,space_id) \
                 VALUES(?,?,?,'fact',0.5,'','active',?,'default')",
                rusqlite::params![id, t, c, blob]).unwrap();
        }
    }

    /// 进度通道生命周期：初值 split/0/0 → 逐句推进 done==total → 终态 stage=done；
    /// 假件 LLM（canon_llm_apply_batch 闭包注入同款先例）注路后每句行携带 llm 判定。
    #[tokio::test]
    async fn core_progress_lifecycle_and_fake_llm() {
        let (_g, _dir) = claims_fx("prog");
        seed_kernel_hits();
        let prog = ClaimsCheckProgress::new();
        assert_eq!(prog.snapshot(), (0, 0, "split".into()), "初值 0/0/split");
        let fake = |_s: &str, _u: &str, _m: i64| {
            Some(serde_json::json!({"relation": "supported", "reason": "假件判定"}))
        };
        let v = claims_check_sentences_core(THREE_SENT, true, None, Some(&prog), Some(&fake));
        let total = split_sentences(THREE_SENT).len();
        assert_eq!(total, 3, "样例须拆出三句（六字下限）");
        assert_eq!(prog.snapshot(), (total, total, "done".to_string()),
            "终态 done==total 且 stage=done: {:?}", prog.snapshot());
        let rows = v["sentences"].as_array().expect("sentences 数组");
        assert_eq!(rows.len(), total, "{v}");
        for r in rows {
            assert_eq!(r["llm"]["relation"], "supported", "假件判定须落到每句 llm 字段: {r}");
            assert_eq!(r["llm"]["reason"], "假件判定", "{r}");
        }
        assert!(v["counts"].get("ok").is_some() && v["verdict"].is_string(),
            "counts/verdict 形状零变化: {v}");
    }

    /// 失败语义（票第 5 条）：单句 LLM 失败（假件返 None）不失败整任务——
    /// 该句无 llm 字段（既有语义），counts/verdict 完整，进度照常走满。
    #[tokio::test]
    async fn core_llm_failure_none_keeps_task_semantics() {
        let (_g, _dir) = claims_fx("llmfail");
        seed_kernel_hits();
        let prog = ClaimsCheckProgress::new();
        let none_llm = |_s: &str, _u: &str, _m: i64| -> Option<serde_json::Value> { None };
        let v = claims_check_sentences_core(THREE_SENT, true, None, Some(&prog), Some(&none_llm));
        let total = split_sentences(THREE_SENT).len();
        assert_eq!(prog.snapshot(), (total, total, "done".to_string()), "LLM 全败进度仍走满");
        for r in v["sentences"].as_array().unwrap() {
            assert!(r.get("llm").is_none(), "LLM 失败句不得伪造 llm 字段: {r}");
        }
        assert!(v["verdict"].is_string(), "判定主链不受 LLM 失败影响: {v}");
    }

    /// 迁出零漂移回归：spawn_blocking 包装（HTTP/MCP 实际路径）与阻塞核心
    /// （进度/假件=None 直跑）响应逐字段相等——旧调用方响应契约零变化。
    #[tokio::test]
    async fn wrapper_spawnblocking_parity_with_core() {
        let (_g, _dir) = claims_fx("parity");
        seed_kernel_hits();
        let v1 = claims_check_sentences_spaced(THREE_SENT, false, None).await;
        let v2 = claims_check_sentences_core(THREE_SENT, false, None, None, None);
        assert_eq!(v1, v2, "包装与核心输出必须逐字段一致（契约零变化）");
        assert!(v1.get("sentences").is_some() && v1.get("counts").is_some()
            && v1.get("verdict").is_some(), "响应形状: {v1}");
    }
}

// ═══ （查询调用方归因）：log_search_hits 落 user 列（异步线程写入 → 轮询等齐）═══
#[cfg(test)]
mod u3_log_search_hits_tests {
    use super::*;

    /// 夹具：钉 ST_HOME（ST_HOME_TEST_LOCK 全程持锁）+ kernel.db query_log 全列最小表
    ///（对齐自愈迁移后的生产列集——log_search_hits 只 INSERT 不建此表）。
    /// RAII 守卫（G4Fx 同款）：持锁到测试结束，Drop 时删临时目录；ST_HOME 粘性
    /// 口径——不 remove_var，防并行测试窗口撕裂
    struct U3Fx { _g: std::sync::MutexGuard<'static, ()>, dir: std::path::PathBuf }
    impl Drop for U3Fx {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dir); }
    }
    fn fx(tag: &str) -> U3Fx {
        let lock = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_u3lsh_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        Connection::open(dir.join("kernel.db")).unwrap().execute_batch(
            "CREATE TABLE query_log(
               id INTEGER PRIMARY KEY AUTOINCREMENT, ts TEXT, query TEXT DEFAULT '',
               user TEXT DEFAULT '', top1_file TEXT DEFAULT '', top1_type TEXT DEFAULT '',
               top_ids TEXT DEFAULT '', kind TEXT DEFAULT '', query_id TEXT DEFAULT '');").unwrap();
        U3Fx { _g: lock, dir }
    }

    /// 连写三行（三个非空调用方）→ query_log.user 各等于传入值、无空串行——
    /// 旧实现 user 硬编码 ""，修复前 COUNT(user='')==3
    #[test]
    fn u3_log_search_hits_writes_caller() {
        let _g = fx("caller");
        log_search_hits("memory", "q1", &["m1".to_string()], &[], "hook:UserPromptSubmit:zcode");
        log_search_hits("all", "q2", &[], &[1, 2], "  bob\n");        // 净化后=bob
        log_search_hits("chunk", "q3", &[], &[], "ida");
        // 异步线程落库：轮询等齐（200×25ms=5s 上限，超限按当前行数断言必败可见）
        let mut users: Vec<String> = vec![];
        for _ in 0..200 {
            let c = Connection::open(kernel_db()).unwrap();
            users = c.prepare("SELECT user FROM query_log")
                .and_then(|mut st| st.query_map([], |r| r.get::<_, String>(0))
                    .map(|it| it.filter_map(Result::ok).collect()))
                .unwrap_or_default();
            if users.len() >= 3 { break; }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert_eq!(users.len(), 3, "三行全落: {users:?}");
        let mut got = users.clone(); got.sort();
        let want = vec!["bob".to_string(), "hook:UserPromptSubmit:zcode".to_string(),
            "ida".to_string()];
        assert_eq!(got, want, "user 等于传入值（中间行净化换行）: {users:?}");
        let c = Connection::open(kernel_db()).unwrap();
        let empty: i64 = c.query_row("SELECT COUNT(*) FROM query_log WHERE user=''",
            [], |r| r.get(0)).unwrap();
        assert_eq!(empty, 0, "非空调用方三行后空串行为 0（旧实现恒 3）");
    }
}

// ═══ （利用率票包·隐式引用信号）：回答中复现的记忆 id =「用上了」，落 access_log(source='cite') ═══
#[cfg(test)]
mod u5_cite_signal_tests {
    use super::*;

    /// 夹具：钉 ST_HOME（ST_HOME_TEST_LOCK 全程持锁）+ Drop 守卫删临时目录（G4Fx 同款，
    /// 禁止裸 remove_var("ST_HOME")）。memory.db 预建最小 memories 表（id TEXT PRIMARY KEY）
    /// 由用例自行插真实形态 id；kernel.db 不预建（log_session_cites 自建 access_log，
    /// 空 ids 不建表另锚）。
    struct U5Fx { _g: std::sync::MutexGuard<'static, ()>, dir: std::path::PathBuf }
    impl Drop for U5Fx {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dir); }
    }
    fn fx(tag: &str) -> U5Fx {
        let lock = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_u5cite_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        Connection::open(dir.join("memory.db")).unwrap().execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY);").unwrap();
        U5Fx { _g: lock, dir }
    }

    /// 示例 nmem 形态（nmem- + 40 位 [0-9a-f-] 段，总长 45）
    const U5_NMEM: &str = "nmem-12345678-abcd1234-abcd-abcd-abcd1234abcd";

    /// (a) 三形态识别：mem_+12hex / mem_+20hex / nmem 各命中
    #[test]
    fn u5_extract_recognizes_mem12_mem20_nmem() {
        let t = format!("见 mem_a1b2c3d4e5f6 与 mem_0123456789abcdef0123 及 {U5_NMEM}。");
        assert_eq!(extract_cited_memory_ids(&t), vec![
            "mem_a1b2c3d4e5f6".to_string(),
            "mem_0123456789abcdef0123".to_string(),
            U5_NMEM.to_string()]);
    }

    /// (a) 拒绝面：16 位 hex 段整体不算（不是截前 12 位）；xmem_ 前缀被 [A-Za-z0-9_]
    /// 边界拒；nmem_（下划线）不是 nmem- 形态；-nmem-（前邻 '-' 在边界类内）拒
    #[test]
    fn u5_extract_rejects_16hex_xmem_and_nmem_underscore() {
        let t = format!("十六位 mem_0123456789abcdef 不算；xmem_a1b2c3d4e5f6 不算；\
            nmem_{} 不算；-{} 不算。", "1".repeat(40), U5_NMEM);
        let got = extract_cited_memory_ids(&t);
        assert!(got.is_empty(), "四类全部拒绝: {got:?}");
    }

    /// (a) 大写 hex 转小写；同 id 多次出现只出一个；保首次出现序
    #[test]
    fn u5_extract_lowercases_and_dedups_in_first_seen_order() {
        let t = "先 mem_A1B2C3D4E5F6 再 mem_a1b2c3d4e5f6，又见 mem_0123456789ABCDEF0123，\
                 末尾重复 mem_A1B2C3D4E5F6。";
        assert_eq!(extract_cited_memory_ids(t), vec![
            "mem_a1b2c3d4e5f6".to_string(),
            "mem_0123456789abcdef0123".to_string()]);
    }

    /// (a) 句中紧邻中文/标点/反引号均可作边界（多字节 UTF-8 字节 ∉ ASCII id 字符类）
    #[test]
    fn u5_extract_inside_sentence_boundaries() {
        let t = format!("依据`mem_a1b2c3d4e5f6`（记忆）与【{U5_NMEM}】，结论见 mem_0123456789abcdef0123。");
        let got = extract_cited_memory_ids(&t);
        assert_eq!(got.len(), 3, "反引号/中文标点紧邻均识别: {got:?}");
    }

    /// (b) 只有 assistant 的字符串 content 算引用载体；用户侧消息里的 id 不算
    #[test]
    fn u5_session_cited_takes_assistant_only() {
        let msgs = vec![
            serde_json::json!({"role": "user", "content": "帮我看看 mem_111111111111"}),
            serde_json::json!({"role": "assistant", "content": "查到 mem_111111111111 与 mem_222222222222"}),
            serde_json::json!({"role": "user", "content": "再查 mem_333333333333"}),
        ];
        assert_eq!(session_cited_ids(&msgs), vec![
            "mem_111111111111".to_string(),
            "mem_222222222222".to_string()],
            "用户侧消息里的 id（mem_333333333333）不算引用");
    }

    /// (b) 异常形状不 panic：content 数组/缺失/数值、非 assistant 角色均跳过
    #[test]
    fn u5_session_cited_skips_non_string_content_without_panic() {
        let msgs = vec![
            serde_json::json!({"role": "assistant", "content": ["数", "组"]}),
            serde_json::json!({"role": "assistant"}),
            serde_json::json!({"role": "assistant", "content": 42}),
            serde_json::json!({"role": "tool", "content": "mem_444444444444"}),
            serde_json::json!({"role": "assistant", "content": "正常引用 mem_555555555555"}),
        ];
        assert_eq!(session_cited_ids(&msgs), vec!["mem_555555555555".to_string()],
            "非字符串 content/非 assistant 角色跳过");
    }

    /// (c) 空 ids 直接返回：不 spawn 线程，连 kernel.db 都不建
    #[test]
    fn u5_cite_empty_ids_no_kernel_db_no_error() {
        let _f = fx("empty");
        log_session_cites(&[]);
        assert!(!std::path::Path::new(&kernel_db()).exists(),
            "空 ids 不 spawn 不建表（kernel.db 未创建）");
    }

    /// (c) 主链路：存在的 id 写 source='cite' 行（含 nmem 形态）；幽灵 id 不写；
    /// 当日去重（带「重复 id + 新 id」，轮询到新 id 落库即线程已完成——
    /// 此时重复 id 仍只 1 行即去重成立，消除「线程未跑完」与「去重生效」的不可分性）
    #[test]
    fn u5_cite_writes_existing_dedups_same_day_skips_ghost() {
        let f = fx("write");
        let mem12 = "mem_a1b2c3d4e5f6";
        let mem20 = "mem_0123456789abcdef0123";
        let ghost = "mem_ffffffffffff"; // memories 表没有——扫描假阳性不落库
        let m = Connection::open(f.dir.join("memory.db")).unwrap();
        for id in [mem12, mem20, U5_NMEM] {
            m.execute("INSERT INTO memories(id) VALUES(?1)", [id]).unwrap();
        }
        drop(m);
        // 真实 mem12 + 幽灵 + 真实 nmem → 只写 2 行
        log_session_cites(&[mem12.to_string(), ghost.to_string(), U5_NMEM.to_string()]);
        // 异步线程落库：轮询等齐（200×25ms=5s 上限，u3 同款）
        let mut n: i64 = 0;
        for _ in 0..200 {
            n = Connection::open(kernel_db()).map(|c|
                c.query_row("SELECT COUNT(*) FROM access_log", [], |r| r.get(0)).unwrap_or(0)
            ).unwrap_or(0);
            if n >= 2 { break; }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert_eq!(n, 2, "存在的两个 id 各一行，幽灵 id 不写: n={n}");
        // 重复 mem12 + 新 mem20 → 只新增 mem20 一行
        log_session_cites(&[mem12.to_string(), mem20.to_string()]);
        let mut rows12 = 0i64;
        for _ in 0..200 {
            let c = Connection::open(kernel_db()).unwrap();
            let total: i64 = c.query_row("SELECT COUNT(*) FROM access_log", [], |r| r.get(0)).unwrap_or(0);
            rows12 = c.query_row("SELECT COUNT(*) FROM access_log WHERE memory_id=?1",
                [mem12], |r| r.get(0)).unwrap_or(0);
            if total >= 3 { break; }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        let c = Connection::open(kernel_db()).unwrap();
        let total: i64 = c.query_row("SELECT COUNT(*) FROM access_log", [], |r| r.get(0)).unwrap_or(0);
        let ghost_rows: i64 = c.query_row("SELECT COUNT(*) FROM access_log WHERE memory_id=?1",
            [ghost], |r| r.get(0)).unwrap_or(0);
        assert_eq!(total, 3, "第二批只新增 mem20 一行: total={total}");
        assert_eq!(rows12, 1, "同 id 当日重复调用不重复写: rows12={rows12}");
        assert_eq!(ghost_rows, 0, "幽灵 id 始终不落库");
        // cite 行形状：source='cite'、chunk_id=0、ts=写入时刻 RFC3339（nmem 形态可识别）
        let (src, chunk, ts): (String, i64, String) = c.query_row(
            "SELECT source, chunk_id, ts FROM access_log WHERE memory_id=?1",
            [U5_NMEM], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!((src.as_str(), chunk), ("cite", 0));
        assert!(!ts.is_empty() && ts.starts_with(&chrono::Utc::now().format("%Y-%m-%d").to_string()),
            "ts 为写入时刻 RFC3339: {ts}");
    }
}
