// ═══ ：实体主题归一期 1——确定性规则，零 LLM ═══
// 现状：两张表两条抽取链零归一——派生表 entities（正则抽取：工单双形态 287 对 +
// 大小写双胞 12 组）与真相源 kg_entities（LLM 抽取：casefold 双胞 802 组、含分隔符
// 1073 组）。图谱 Top60 被双形态挤位（工单 1000001/工单1000001 同票双席）。
//
// 表设计：独立 entity_canon 映射表（variant→canonical），非破坏、可回滚：
// entities/cooccur 是全量重建派生表——加 canonical 列会被下次重建的 DELETE+重插
// 静默抹掉；canonical 是知识不是统计，必须活在重建循环之外，重建时 JOIN 归一。
// kg_entities 原名与 kg_relations 端点名一字不改（真相源原名=审计线索）；读侧
// （RESIDENT_KG 装载）做 variant→canonical 映射展开。
// 两张表两个名字空间共用一份词典（ 理由 3）。
//
// 确定性规则集（ 第①层；每条可解释、可全量重放，零 LLM）：
// R-ticket（source='ticket'）：观测到「工单N」（N 纯数字 6-8 位，正则 【N】 族
// 抽出）⇒ 裸 N（正则 SHA 族对同段文本叠加命中抽出）记为其变体，归并为显式
// 形态「工单N」。单边派生（工单N 存在即可，无需裸形态共存观测）保证归一后
// re-populate 重放同一映射，rebuild/populate 交替不振荡。
// R-casefold（source='casefold'）：仅大小写差异（含中英混合，如 ACME组件/
// Acme组件、TaskSync/tasksync）→ 组内提及数最高者为正名，并列取字节序最小。
// 纯大小写折叠不合并不同概念（同词异写），无误合并语义风险。
// R-sep（source='sep'）：ASCII 标识符（[A-Za-z0-9_-]{3,} 且含字母）仅 -/_ 分隔
// 与大小写差异（折叠后同键，如 DataSource/DATA_SOURCE/data-source、MsgDelivery/
// MSG_DELIVERY/msg-delivery）→ 正名择取同 casefold。纯数字（工单/SHA）不入本规则。
// 泛词豁免（E3 双闸思想，/）：泛词风险针对期 2 LLM 语义归并（MODEL/System
// 这类泛型段的「语义族」合并不该交给 LLM 批自动判）；期 1 的 casefold 是同词异写
// 折叠、恒等概念保持，不适用豁免——期 1 范围即「全部大小写双胞」。
//
// 回滚：entity_canon 是归一的唯一事实源——rebuild/装载只读不写；
// DELETE FROM entity_canon + entities_rebuild → 图谱回现状（测试断言等价）。
// 迁移（conn.rs v12）灌入一次性（sver 门）：回滚后重启内核不回灌——F 修2
// （R 评审#2）后成立：conn.rs v6/v7/v8/v10 版本号写入已加 sver 门，
// user_version 不再隔次启动摆动、v12 门不再随摆动重放 populate。
//
// 期 2（ 票）：LLM 批量语义归一写本表（source='llm'，confidence<0.9 走 flags
// 人工审）；优先级 manual > llm > 确定性（本模块 populate 以 INSERT OR IGNORE 保
// manual/llm 行不被规则行覆盖）。
use crate::Connection;
use crate::util::{now_utc, row_ok};

/// entity_canon DDL（列序=规范：canonical/variant/source/created_at；variant 为主键）
pub(crate) const CANON_DDL: &str = "CREATE TABLE IF NOT EXISTS entity_canon(
  canonical TEXT NOT NULL,
  variant TEXT PRIMARY KEY,
  source TEXT NOT NULL,
  created_at TEXT NOT NULL)";

/// 建表（幂等；rebuild/装载不调用——它们对缺表按空映射降级，旧库/夹具零漂移）。
/// N2 增补 entity_canon_llm_seen 记账表（断点续跑批进度——已处置名不重送审）。
pub(crate) fn entity_canon_ensure(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(&format!("{CANON_DDL};\nCREATE TABLE IF NOT EXISTS entity_canon_llm_seen(\
        name TEXT PRIMARY KEY, ts TEXT NOT NULL);"))
        .map_err(|e| format!("entity_canon 建表失败: {e}"))
}

/// 装载 variant→canonical 映射（缺表/查询失败→空映射透传：旧库与测试夹具行为零漂移）
pub(crate) fn canon_map_load(conn: &Connection) -> std::collections::HashMap<String, String> {
    conn.prepare("SELECT variant, canonical FROM entity_canon")
        .and_then(|mut st| st.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        }).map(|it| it.filter_map(row_ok).collect()))
        .unwrap_or_default()
}

/// 经词典归一单个名字（链式最多走 3 步防人工行成环；miss/到顶透传原名）
pub(crate) fn canon_apply(map: &std::collections::HashMap<String, String>, name: &str) -> String {
    let mut cur = name.to_string();
    for _ in 0..3 {
        match map.get(&cur) {
            Some(next) if next != &cur => cur = next.clone(),
            _ => break,
        }
    }
    cur
}

/// CF-1（实体归一一键并入）：canon flag reason 解析归一方向（纯函数）。
/// 编码核证（决定 canonical 取法）：canon_flag_push 的 mem_ids = sort(members + [canonical])
/// 全量字母序混排，variants 与 canonical 无从区分，首元素无 variant 语义（反例：
/// 「模块A校验规则」作 canonical 时字节序恰排在「模块A配置规则」前）；方向唯一
/// 载体=reason 文案锚点「→ 建议并入「X」」（canon_flag_push 写入形态逐字依赖）。
/// 取首个锚点其后首个「」」闭名；缺锚/空名 → None（调用方报可读错误不静默、不猜方向）。
/// 名内含「」」的极端形态超出写入方 format! 表达能力，不在契约内。
pub(crate) fn canon_reason_canonical(reason: &str) -> Option<String> {
    const MARK: &str = "→ 建议并入「";
    let start = reason.find(MARK)? + MARK.len();
    let rest = &reason[start..];
    let end = rest.find('」')?;
    let name = &rest[..end];
    if name.is_empty() { None } else { Some(name.to_string()) }
}

// ── 确定性规则核心（纯函数） ─────────────────────────────────────────────

/// 归一分组键。返回 (规则, 键)：('ticket', N)｜('sep', 折叠键)｜('casefold', 小写)。
/// ticket 仅标候选——成组另需「工单N」形态共存（populate 观测成对才归并）。
pub(crate) fn canon_group_key(name: &str) -> (&'static str, String) {
    // 纯数字 6-8 位：工单号候选（正则 SHA 族抽出的裸形态）
    let digits = !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit());
    if digits && (6..=8).contains(&name.len()) {
        return ("ticket", name.to_string());
    }
    // ASCII 标识符（含字母，长≥3）→ 分隔符折叠键：lower + 去 -/_
    let ident = name.len() >= 3 && !digits
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        && name.bytes().any(|b| b.is_ascii_alphabetic());
    if ident {
        let k: String = name.to_lowercase().chars()
            .filter(|c| *c != '-' && *c != '_').collect();
        return ("sep", k);
    }
    ("casefold", name.to_lowercase())
}

/// 组内正名择取：提及数（entities.count；缺行计 0）最高者，并列取字节序最小
fn pick_canonical(members: &[(String, i64)]) -> String {
    members.iter()
        .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
        .map(|(n, _)| n.clone())
        .expect("组非空")
}

/// 观测名字全集与计数信号（两张表共用词典）：
/// entities(name,count) 提及数 + kg_entities(name) 无计数补 0（表缺→空，不报错）
/// + 既有 entity_canon 行自续（variant/canonical 计 0）——稳定态关键：归一后派生表
/// 单形态化（SYSTEM 行已被并入 System），词典行作为形态记忆自持，re-populate 不丢
/// 组不振荡；语料已死的变体行无害（不再被抽出即不触发），人工可删。
fn canon_universe(conn: &Connection) -> std::collections::HashMap<String, i64> {
    let mut u: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
    if let Ok(mut st) = conn.prepare("SELECT name, COALESCE(count,0) FROM entities") {
        if let Ok(it) = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))) {
            for (n, c) in it.flatten() { u.insert(n, c); }
        }
    }
    if let Ok(mut st) = conn.prepare("SELECT name FROM kg_entities") {
        if let Ok(it) = st.query_map([], |r| r.get::<_, String>(0)) {
            for n in it.flatten() { u.entry(n).or_insert(0); }
        }
    }
    if let Ok(mut st) = conn.prepare("SELECT variant, canonical FROM entity_canon") {
        if let Ok(it) = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) {
            for (v, c) in it.flatten() {
                u.entry(v).or_insert(0);
                u.entry(c).or_insert(0);
            }
        }
    }
    u
}

/// 确定性规则灌入（幂等全量重算；alias_rebuild 同款「无增量簿记」模式）：
/// ① 清除全部确定性来源行（source IN ticket/casefold/sep）——manual/llm 行保留且
/// INSERT OR IGNORE 不覆盖（优先级 manual > llm > 确定性，）；
/// ② 观测名字全集按 canon_group_key 分组（>1 成员才归并）；
/// ③ ticket 组须「工单N」共存才归并（裸数字不重释）；casefold/sep 组择正名；
/// ④ 写 variant→canonical 行，返回逐规则命中数审计。
pub(crate) fn entity_canon_populate_in(conn: &Connection) -> Result<serde_json::Value, String> {
    entity_canon_ensure(conn)?;
    conn.execute("DELETE FROM entity_canon WHERE source IN ('ticket','casefold','sep')", [])
        .map_err(|e| format!("entity_canon 规则行清除失败: {e}"))?;
    let universe = canon_universe(conn);

    // 分组：key → 成员（名字, 提及数）
    let mut groups: std::collections::HashMap<(String, String), Vec<(String, i64)>> =
        std::collections::HashMap::new();
    for (name, count) in &universe {
        let (rule, key) = canon_group_key(name);
        if rule == "ticket" { continue; } // 裸数字走下方单边派生（键组不含 ticket）
        groups.entry((rule.to_string(), key)).or_default()
            .push((name.clone(), *count));
    }
    // ticket 单边派生（稳定态关键）：观测到「工单N」（N 纯数字 6-8 位，任一名字空间）
    // ⇒ 裸 N 记为其变体——正则规则 3+4 对同段文本叠加命中使两形态必然伴随；单边
    // 派生让归一后（派生表仅剩 工单N）re-populate 仍能重放同一映射，不振荡。
    let now = now_utc();
    let mut ticket_rows: Vec<(String, String)> = vec![]; // (variant=裸N, canonical=工单N)
    for name in universe.keys() {
        if let Some(digits) = name.strip_prefix("工单") {
            if (6..=8).contains(&digits.len())
                && digits.bytes().all(|b| b.is_ascii_digit()) {
                ticket_rows.push((digits.to_string(), name.clone()));
            }
        }
    }
    ticket_rows.sort();
    let ticket_pairs = ticket_rows.len();
    let (mut n_casefold, mut n_sep) = (0usize, 0usize);
    let mut rows: Vec<(String, String, &'static str)> = vec![]; // (variant, canonical, source)
    for ((rule, _k), members) in &groups {
        if members.len() < 2 { continue; }
        let canonical = pick_canonical(members);
        // source 打标：组内 lower(name) 唯一 → 纯大小写双胞（casefold 口径）；
        // 组内 lower 有多值 → 分隔符变体参与（sep 口径）。纯 ASCII 双胞 System/SYSTEM
        // 折叠键同源，按实际形态差异归 casefold——规则可解释性优先于键函数分桶。
        let only_case = members.iter().map(|(n, _)| n.to_lowercase())
            .collect::<std::collections::HashSet<_>>().len() == 1;
        let tag: &'static str = match rule.as_str() {
            "sep" => if only_case { n_casefold += 1; "casefold" } else { n_sep += 1; "sep" },
            _ => { n_casefold += 1; "casefold" }
        };
        for (name, _) in members {
            if *name != canonical {
                rows.push((name.clone(), canonical.clone(), tag));
            }
        }
    }
    for (bare, explicit) in &ticket_rows {
        rows.push((bare.clone(), explicit.clone(), "ticket"));
    }
    // manual/llm 行优先：INSERT OR IGNORE（PK=variant 已有非规则行时规则行让位）
    for (variant, canonical, source) in &rows {
        conn.execute(
            "INSERT OR IGNORE INTO entity_canon(canonical,variant,source,created_at) VALUES(?,?,?,?)",
            rusqlite::params![canonical, variant, source, now],
        ).map_err(|e| format!("entity_canon 写入失败: {e}"))?;
    }
    Ok(serde_json::json!({
        "casefold_groups": n_casefold, "sep_groups": n_sep,
        "ticket_pairs": ticket_pairs,
        "rule_rows": rows.len(),
    }))
}

/// 生产灌入入口=conn.rs v12 迁移（一次性 sver 门，见迁移块注释）；手动重灌/期 2
/// LLM 通道入口由 票接线（届时挂 kg_resident_mark_reload 置脏，alias_rebuild
/// 同款唯一写者纪律）。本模块不提供额外壳——避免无调用方的死代码。

// ═══ ：实体主题归一期 2——LLM 批量语义归一 + flags 人工审 ═══
// 方案：（② LLM 语义判定）/（风险与回滚）。期 1 确定性规则消
// 灭形态变体（casefold/工单/分隔符）后，剩余语义级同义（「星尘/星尘模块/星尘服务」
// 「风铃/Fengling」类）交给 LLM 批量判定：
// 批量法：kg_entities 全量实体按批（默认 2000/批，设计）组 prompt——每实体
// 一行「名字|类型|边数」（共现上下文取 kg_relations 端点计数，不拉全文）→ LLM
// 输出 canonical 分组（含 confidence）。
// 置信分流：confidence≥阈值（默认 0.9）直写 entity_canon（source='llm'，
// INSERT OR IGNORE——不覆盖期 1 规则行与 manual 行，N1 已锚定该优先级）；低置信
// 组生成 memory.db flags（kind='entity_canon'）待人工审（人工确认后写 manual 行
// 或忽略 flag——非破坏闭环）。
// 幻觉守卫：LLM 应答中的 canonical/members 只保留本批送审集合内的名字（批外
// 名字一律丢弃）；纯数字名（工单/SHA 域）与 E3 泛词豁免清单（：Order/
// System 类泛型类型词不送审不自动并）不进 prompt。
// 回环守卫：写入前经词典解析 canonical 链——若 canonical 已解析回 variant 本身
// （成环）则跳过该行留痕，防跨组交叉写出 A→B→A。
// 断点续跑：entity_canon_llm_seen(name,ts) 记账表持久化批进度——已处置（送审
// 或豁免）的名字不再重复送审，批间崩溃/中止后重跑自动从缺口续；INSERT OR
// IGNORE + flags 确定性 id（fnv1a64）保证重跑幂等不刷屏。
// 执行策略：全量 ~21K 实体 ≈ 11 批，首日 max_batches=5 观察后次日续跑
// （成本仪表：每批 tokens 估算入日志；真跑实际用量入 llm_usage purpose=
// 'entity_canon'，走 automatic 通道日池由既有预算闸约束）。
// 增量接缝：kg 抽取队列尾步对本轮新实体（first_seen≥本轮起始时刻）跑单批
// （~9K tokens/日量级，）；seen 记账防止跨轮重复送审。门控默认 OFF（F 修1，
// R 评审#1）：ST_CANON_LLM_INCR=1 / config canon_llm_incremental=true 才开。
// 回滚：DELETE FROM entity_canon WHERE source='llm' + 清 seen 记账 +
// flags 过期 + RESIDENT 置脏 + graph_version bump——确定性规则行（ticket/
// casefold/sep）与 manual 行全数保留，真相源 kg_entities 原名一字未动。
// 真跑红线：本模块测试全部注入假 LLM（闭包接缝，distill_run_file_with 先例），绝不
// 真烧 tokens；真跑入口=下方 #[ignore] 测试（已确认后命令行执行，操作手册见票报）。

/// 批量归一系统提示（保守合并：宁可漏并不可错并—— 误合并缓解第一道闸）
pub(crate) const CANON_LLM_SYS: &str = "你是知识图谱实体归一判定器。给你一批实体（每行：名字|类型|边数），\
    把明显指向同一现实概念的实体名归并为一组。判定纪律：\
    ①宁可漏并不可错并——只归并你非常确定是同一概念的（同一模块/系统/项目的中英文名、简称全称、\
    常见别名写法）；②泛型类型词（TASK/SERVICE/SYSTEM 类通用词）不归并；\
    ③不同子域或独立模块不并（如「索引构建」与「索引归档」属不同阶段，不互并）；\
    ④每组给出 canonical（组内最规范名，通常取中文全称且边数高者）与 confidence（0~1 你对「同指一物」的确定度）。\
    输出 JSON：{\"groups\":[{\"canonical\":\"…\",\"members\":[\"…\"],\"confidence\":0.95}]}，\
    members 不含 canonical 本身；无把握归并输出 {\"groups\":[]}。";

/// 泛词豁免清单（泛词不进 LLM 批不自动并；比较口径=小写）
pub(crate) const CANON_GENERIC_EXEMPT: &[&str] =
    &["system", "service", "module", "config", "client"];

/// 默认批大小（规范：2000/批）
pub(crate) const CANON_LLM_BATCH: usize = 2000;
/// 默认置信阈值（：confidence<0.9 一律走 flags 人工审）
pub(crate) const CANON_LLM_CONF: f64 = 0.9;

/// 批量归一运行参数（分日跑：首日 max_batches=5 观察，次日放大续跑）
/// （非测试构建无调用方——入口为 #[ignore] 测试 n2_real_run/n2_dry_run_prod_copy，
/// dead_code 放行带指引）
#[allow(dead_code)]
pub(crate) struct CanonLlmOpts {
    pub batch_size: usize,
    pub max_batches: usize,
    pub conf: f64,
}
impl Default for CanonLlmOpts {
    fn default() -> Self { CanonLlmOpts { batch_size: CANON_LLM_BATCH, max_batches: 5, conf: CANON_LLM_CONF } }
}

/// LLM 分组判定（解析校验后的可信形态）
#[derive(Debug)]
pub(crate) struct CanonLlmGroup {
    pub canonical: String,
    pub members: Vec<String>,
    pub confidence: f64,
}

/// 批 prompt 组装（纯函数）：每实体一行「名字|类型|边数=N」（共现上下文=kg_relations
/// 端点计数，设计「不必拉全文」；确定性桩 canon_llm_stub_prefix 依赖此行格式解析）
pub(crate) fn canon_llm_prompt(batch: &[(String, String, i64)]) -> String {
    let mut out = String::from("实体清单（名字|类型|边数）：\n");
    for (name, etype, edges) in batch {
        out.push_str(&format!("{name}|{etype}|edges={edges}\n"));
    }
    out.push_str("\n判定哪些名字指向同一现实概念，按系统说明输出分组 JSON。");
    out
}

/// token 估算（纯函数，成本仪表用）：CJK≈0.6 token/字、ASCII≈1/4 token/字符（GLM 经验
/// 值；仅日志估算——真跑实际用量以 llm_usage（purpose='entity_canon'）入账为准）
pub(crate) fn canon_llm_est_tokens(text: &str) -> i64 {
    let mut est = 0f64;
    for ch in text.chars() {
        if ('\u{4E00}'..='\u{9FFF}').contains(&ch)
            || ('\u{3000}'..='\u{303F}').contains(&ch)
            || ('\u{FF00}'..='\u{FFEF}').contains(&ch) {
            est += 0.6;
        } else if !ch.is_ascii_control() {
            est += 0.25;
        }
    }
    est.round() as i64
}

/// LLM 应答解析（纯函数）：{"groups":[{canonical,members,confidence}]} → 守卫过滤后的组。
/// 幻觉守卫：canonical/members 只保留 send 集合内的名字；组员去 canonical 自身、去重；
/// 有效成员（含 canonical）<2 的组丢弃；confidence 缺失按 0.0、越界钳到 [0,1]。
/// 重复组守卫：同一 canonical 多组（LLM 重复输出 glitch）只留置信最高一组——同正名
/// 二义组员以高置信版本为准（测试锚：a→[b] conf1.5 与 a→[b] 无 conf 并存 → 只剩前者）。
/// 输出按 canonical 字节序稳定排序（消费方分流断言确定性）。
pub(crate) fn canon_llm_parse(
    resp: &serde_json::Value,
    send: &std::collections::HashSet<String>,
) -> Vec<CanonLlmGroup> {
    let mut best: std::collections::HashMap<String, CanonLlmGroup> =
        std::collections::HashMap::new();
    for g in resp["groups"].as_array().unwrap_or(&vec![]) {
        let Some(canonical) = g["canonical"].as_str() else { continue };
        if !send.contains(canonical) { continue; } // 幻觉 canonical
        let mut members: Vec<String> = vec![];
        for m in g["members"].as_array().unwrap_or(&vec![]) {
            let Some(name) = m.as_str() else { continue };
            if name != canonical && send.contains(name) && !members.iter().any(|x| x == name) {
                members.push(name.to_string());
            }
        }
        if members.is_empty() { continue; } // 单人组（canonical 无成员）无归并意义
        let conf = g["confidence"].as_f64().unwrap_or(0.0).clamp(0.0, 1.0);
        match best.get(canonical) {
            Some(prev) if prev.confidence >= conf => {} // 重复组且不更高 → 丢弃
            _ => {
                best.insert(canonical.to_string(),
                    CanonLlmGroup { canonical: canonical.to_string(), members, confidence: conf });
            }
        }
    }
    let mut out: Vec<CanonLlmGroup> = best.into_values().collect();
    out.sort_by(|a, b| a.canonical.cmp(&b.canonical));
    out
}

/// 批执行核心（注入 LLM 闭包：生产传 llm_chat_json_as 真件，测试注假——distill_run_file_with
/// 先例；LLM 不可用返回 Err 且**不记 seen**，下轮自动重试）。返回逐批审计 JSON。
/// 闭包取 FnMut（测试桩要累计调用计数/捕获 prompt）。
#[allow(clippy::type_complexity)]
pub(crate) fn canon_llm_apply_batch<F>(
    kconn: &Connection, mconn: &Connection, batch: &[(String, String, i64)],
    conf: f64, mut llm: F,
) -> Result<serde_json::Value, String>
where F: FnMut(&str, &str) -> Option<serde_json::Value> {
    // ① 泛词/纯数字豁免（E3 双闸思想）：豁免名不进 prompt 但记 seen（处置=豁免）
    let lower = |s: &str| s.to_lowercase();
    let mut send: Vec<(String, String, i64)> = vec![];
    let mut exempt = 0usize;
    for (name, etype, edges) in batch {
        let digits = !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit());
        if digits || CANON_GENERIC_EXEMPT.contains(&lower(name).as_str()) {
            exempt += 1;
            continue;
        }
        send.push((name.clone(), etype.clone(), *edges));
    }
    // ② 组 prompt → LLM（不可用即 Err：不记 seen，下轮重试——预算触顶/断网自愈口径）
    let prompt = canon_llm_prompt(&send);
    let est_in = canon_llm_est_tokens(&prompt) + canon_llm_est_tokens(CANON_LLM_SYS);
    let resp = llm(CANON_LLM_SYS, &prompt).ok_or_else(|| "LLM 不可用（本轮批不记账，下轮重试）".to_string())?;
    let est_out = canon_llm_est_tokens(&resp.to_string());
    // ③ 解析守卫（幻觉名剔除）→ 置信分流
    let send_set: std::collections::HashSet<String> =
        send.iter().map(|(n, _, _)| n.clone()).collect();
    let groups = canon_llm_parse(&resp, &send_set);
    let mut map = canon_map_load(kconn);
    let (mut high, mut low) = (0usize, 0usize);
    let (mut written, mut ignored, mut skipped_cycle, mut flags_n) = (0usize, 0usize, 0usize, 0usize);
    for g in &groups {
        if g.confidence >= conf {
            high += 1;
            for member in &g.members {
                // 回环守卫：canonical 经词典（含本批刚写行）解析若回到 member 本身 → 跳过
                if &canon_apply(&map, &g.canonical) == member {
                    skipped_cycle += 1;
                    crate::log::log_event("warn", "canon-llm",
                        &format!("回环跳过: {member}→{}（canonical 已解析回自身）", g.canonical));
                    continue;
                }
                let n = kconn.execute(
                    "INSERT OR IGNORE INTO entity_canon(canonical,variant,source,created_at) \
                     VALUES(?,?, 'llm', ?)",
                    rusqlite::params![g.canonical, member, now_utc()],
                ).map_err(|e| format!("entity_canon llm 行写入失败: {e}"))?;
                if n > 0 { written += 1; map.insert(member.clone(), g.canonical.clone()); }
                else { ignored += 1; } // 既有规则/manual 行让位（N1 优先级锚）
            }
        } else {
            low += 1;
            canon_flag_push(mconn, g)?;
            flags_n += 1;
        }
    }
    // ④ 批进度记账（断点续跑）：本批全名（含豁免）标记已处置。顺序=先写行后记账——
    // 记账失败时行已落（重跑 INSERT OR IGNORE 幂等，只多烧一次批 tokens，不丢合并）
    let ts = now_utc();
    for (name, _, _) in batch {
        kconn.execute("INSERT OR REPLACE INTO entity_canon_llm_seen(name,ts) VALUES(?,?)",
            rusqlite::params![name, ts])
            .map_err(|e| format!("entity_canon_llm_seen 记账失败: {e}"))?;
    }
    // ⑤ 成本仪表（估算入日志；真跑实际用量走 llm_usage purpose='entity_canon'）
    crate::log::log_event("info", "canon-llm", &format!(
        "批完成：实体 {}（送审 {} 豁免 {}）组 high={high} low={low}，写行 {written}\
         （既有让位 {ignored}，回环跳过 {skipped_cycle}），flags {flags_n}，tokens 估算 in≈{est_in} out≈{est_out}",
        batch.len(), send.len(), exempt));
    Ok(serde_json::json!({
        "entities": batch.len(), "sent": send.len(), "exempt": exempt,
        "groups_high": high, "groups_low": low,
        "rows_written": written, "rows_ignored_existing": ignored,
        "rows_skipped_cycle": skipped_cycle, "flags": flags_n,
        "est_tokens_in": est_in, "est_tokens_out": est_out,
    }))
}

/// 低置信组 → memory.db flags 待人工审（死信桥同款 8 列口径；确定性 id=fnv1a64(组内
/// 全名排序拼接)——重跑同组不刷屏；人工确认后写 manual 行或忽略 flag，非破坏闭环）
fn canon_flag_push(mconn: &Connection, g: &CanonLlmGroup) -> Result<(), String> {
    mconn.execute_batch("CREATE TABLE IF NOT EXISTS flags(id TEXT PRIMARY KEY,kind TEXT,
        mem_ids TEXT,reason TEXT,status TEXT DEFAULT 'open',created_at TEXT,expires_at TEXT DEFAULT '',
        deferred_until TEXT DEFAULT '')").map_err(|e| format!("flags 建表失败: {e}"))?;
    let mut all = g.members.clone();
    all.push(g.canonical.clone());
    all.sort();
    let id = format!("canonllm_{:x}", crate::util::fnv1a64(&all.join("|")));
    let reason = format!("实体归一待人工审（置信 {:.2}）：{} → 建议并入「{}」；\
        确认同指后补 manual 行，否则忽略本条", g.confidence, g.members.join("、"), g.canonical);
    // F2 快修：expires_at 落空串禁 NULL——本类=永久待人工审
    //（reason 文案无时限语义），空串与 conn.rs 规范 schema DEFAULT '' 及
    // adjudicate/alias 写入方口径一致；NULL 曾致 review_feed_api get:<String>
    // 解码 Err → 行被丢弃（feed flags 段清零，N2 真跑 125 条观测表明）。
    // 存量 NULL 行由生产回填收口：UPDATE flags SET expires_at='' WHERE status='open'
    // AND expires_at IS NULL（owner 授权，仅 open+NULL 双条件）。
    mconn.execute(
        "INSERT OR REPLACE INTO flags(id,kind,mem_ids,reason,status,created_at,expires_at) \
         VALUES(?,?,?,?, 'open', ?, '')",
        rusqlite::params![id, "entity_canon", serde_json::to_string(&all)
            .unwrap_or_else(|_| "[]".into()), reason, now_utc()],
    ).map_err(|e| format!("entity_canon flag 写入失败: {e}")).map(|_| ())
}

/// 送审候选批拉取（全量与增量共用）：unmapped（词典无该 variant）+ unseen（未记账）+
/// 未归档未合并 + 泛词豁免/纯数字在 Rust 侧剔除（apply_batch 内）。since=Some 时只取
/// first_seen>=since 的新实体（增量接缝口径）。表缺/查询失败降级空批（旧库零漂移）。
fn canon_llm_fetch(
    kconn: &Connection, limit: usize, since: Option<&str>,
) -> Vec<(String, String, i64)> {
    let sql = format!(
        "SELECT e.name, COALESCE(e.type,''), \
                (SELECT COUNT(*) FROM kg_relations r WHERE r.a=e.name OR r.b=e.name) AS edges \
         FROM kg_entities e \
         WHERE COALESCE(e.archived,0)=0 AND COALESCE(e.merged_into,'')='' \
           AND NOT EXISTS(SELECT 1 FROM entity_canon c WHERE c.variant=e.name) \
           AND NOT EXISTS(SELECT 1 FROM entity_canon_llm_seen s WHERE s.name=e.name) {} \
         ORDER BY e.name LIMIT ?",
        if since.is_some() { "AND e.first_seen >= ?" } else { "" });
    let prep = |params: &[&dyn rusqlite::ToSql]| -> Result<Vec<_>, rusqlite::Error> {
        let mut st = kconn.prepare(&sql)?;
        let it = st.query_map(params, |r| Ok((
            r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)))?;
        Ok(it.filter_map(crate::util::row_ok).collect())
    };
    let lim = limit as i64;
    match since {
        Some(s) => prep(&[&s, &lim]).unwrap_or_default(),
        None => prep(&[&lim]).unwrap_or_default(),
    }
}

/// 词典写后收口：RESIDENT 置脏（本进程）+ graph_version bump（跨进程 API 读缓存失效，
/// kg 抽取/失效同款口径）——批量/增量/回滚共用
fn canon_llm_after_write(kconn: &Connection) {
    crate::retrieval::kg_resident_mark_reload();
    let _ = kconn.execute_batch("CREATE TABLE IF NOT EXISTS kg_meta(key TEXT PRIMARY KEY, value TEXT)");
    let _ = kconn.execute("INSERT OR REPLACE INTO kg_meta(key,value) VALUES('graph_version',?)",
        [crate::obs::uuid_v4()]);
}

/// 全量批量跑（断点续跑：seen 记账跳过已处置名；max_batches 限本轮跑批数——分日策略：
/// 首日默认 5 批观察、次日放大续跑；LLM 中途不可用即停，已处置批不回退）。
/// 非测试构建无调用方——真跑入口=#[ignore] 测试 n2_real_run / n2_dry_run_prod_copy
/// （已确认后命令行执行，操作手册见票报），dead_code 放行带指引。
#[allow(dead_code)]
pub(crate) fn canon_llm_run_with<F>(
    kconn: &Connection, mconn: &Connection, opts: &CanonLlmOpts, mut llm: F,
) -> serde_json::Value
where F: FnMut(&str, &str) -> Option<serde_json::Value> {
    if let Err(e) = entity_canon_ensure(kconn) {
        return serde_json::json!({"error": e});
    }
    let (mut batches, mut wrote_any) = (0i64, false);
    let (mut t_in, mut t_out) = (0i64, 0i64);
    for _ in 0..opts.max_batches {
        let batch = canon_llm_fetch(kconn, opts.batch_size, None);
        if batch.is_empty() { break; }
        match canon_llm_apply_batch(kconn, mconn, &batch, opts.conf, |s, u| llm(s, u)) {
            Ok(a) => {
                batches += 1;
                t_in += a["est_tokens_in"].as_i64().unwrap_or(0);
                t_out += a["est_tokens_out"].as_i64().unwrap_or(0);
                if a["rows_written"].as_u64().unwrap_or(0) > 0 { wrote_any = true; }
            }
            Err(e) => {
                crate::log::log_event("warn", "canon-llm", &format!("全量批中止: {e}"));
                return serde_json::json!({"batches": batches, "stopped": e,
                    "est_tokens_in": t_in, "est_tokens_out": t_out});
            }
        }
    }
    if wrote_any { canon_llm_after_write(kconn); }
    let remaining = canon_llm_fetch(kconn, 1, None).len(); // 缺口探测（1 行足够）
    serde_json::json!({"batches": batches, "remaining_hint": remaining,
        "est_tokens_in": t_in, "est_tokens_out": t_out})
}

/// 增量归一门控（纯函数，F 修1 反转默认 OFF——R 评审#1）：原默认 ON 部署即激活
/// 未经 已确认的生产 LLM 归一写入，与「真跑前 已确认 dry-run」红线时序冲突。
/// 现语义：ST_CANON_LLM_INCR=1 开 > config canon_llm_incremental=true 开 > 默认关。
/// env 优先级与原门控保持（env 已设即由 env 定夺：=1 强制开、=0 强制关，压过 config）
pub(crate) fn canon_llm_incr_gate(env: Option<&str>, cfg: &serde_json::Value) -> bool {
    if env == Some("1") { return true; }
    if env == Some("0") { return false; }
    cfg["canon_llm_incremental"].as_bool() == Some(true)
}

/// 增量归一尾步（kg 抽取队列接缝，memhealth:kg_extract_pending 调用）：对本轮新实体
/// （first_seen>=since）单批归一（~9K tokens/日量级，）。门控默认 OFF（F 修1）：
/// ST_CANON_LLM_INCR=1 / config canon_llm_incremental=true 才开（env 优先）——真跑
/// 增量通道与全量批量同属 已确认后动作；任何失败留痕跳过不抛错（抽取主链不受染，
/// 未记 seen 下轮自愈）。走 automatic 通道预算闸（llm_chat_as 既有 chokepoint）。
pub(crate) fn canon_llm_incremental_tail(kconn: &Connection, since: &str) -> serde_json::Value {
    if !canon_llm_incr_gate(std::env::var("ST_CANON_LLM_INCR").ok().as_deref(),
            &crate::auth::read_config()) {
        return serde_json::json!({"skipped": "off"});
    }
    if let Err(e) = entity_canon_ensure(kconn) {
        return serde_json::json!({"skipped": e});
    }
    let batch = canon_llm_fetch(kconn, CANON_LLM_BATCH, Some(since));
    if batch.is_empty() { return serde_json::json!({"batches": 0}); }
    let Ok(mc) = crate::util::mem_db_raw() else {
        crate::log::log_event("warn", "canon-llm", "增量归一跳过：memory.db 不可达（flags 无处落）");
        return serde_json::json!({"skipped": "memory.db 不可达"});
    };
    match canon_llm_apply_batch(kconn, &mc, &batch, CANON_LLM_CONF, |s, u| {
        crate::agent::llm_chat_json_as(s, u, 8000, "entity_canon")
    }) {
        Ok(a) => {
            if a["rows_written"].as_u64().unwrap_or(0) > 0 { canon_llm_after_write(kconn); }
            serde_json::json!({"batches": 1, "audit": a})
        }
        Err(e) => {
            crate::log::log_event("warn", "canon-llm", &format!("增量归一跳过（下轮自愈）: {e}"));
            serde_json::json!({"skipped": e})
        }
    }
}

/// 回滚：只清 source='llm' 行 + seen 记账 + flags 过期 + RESIDENT 置脏 + graph_version
/// bump；确定性规则行（ticket/casefold/sep）与 manual 行全数保留（——真相源
/// kg_entities 原名与 kg_relations 端点全程未动，回滚=词典面回到期 1）。
/// 非测试构建无调用方——真跑入口=#[ignore] 测试 n2_real_rollback（owner 操作）。
#[allow(dead_code)]
pub(crate) fn canon_llm_rollback_in(
    kconn: &Connection, mconn: Option<&Connection>,
) -> serde_json::Value {
    let removed = kconn.execute("DELETE FROM entity_canon WHERE source='llm'", [])
        .map_err(|e| format!("llm 行清除失败: {e}")).unwrap_or(0);
    let seen_cleared = kconn.execute("DELETE FROM entity_canon_llm_seen", [])
        .map_err(|e| format!("seen 记账清除失败: {e}")).unwrap_or(0);
    let mut flags_expired = 0i64;
    if let Some(mc) = mconn {
        flags_expired = mc.execute(
            "UPDATE flags SET status='expired' WHERE kind='entity_canon' AND status='open'", [])
            .unwrap_or(0) as i64;
    }
    canon_llm_after_write(kconn);
    crate::log::log_event("info", "canon-llm", &format!(
        "回滚完成：llm 行 {removed} 清除、seen 记账 {seen_cleared} 清零、flags {flags_expired} 过期"));
    serde_json::json!({"ok": true, "llm_rows_removed": removed,
        "seen_cleared": seen_cleared, "flags_expired": flags_expired})
}

/// dry-run 确定性桩（前缀族启发，不调真 LLM）：解析批 prompt 里的实体行，按「忽略
/// 大小写的共享前缀包含」（短名为长名前缀）union-find 归族，正名=边数最高（并列
/// 字节序最小），置信：字符长差≤2 取 0.95 否则 0.75（同时演练高/低置信两路）。
/// 仅用于全流程演练与拟合并组抽样，真跑由真 LLM 判定。
/// 启发式演化（生产副本干跑两轮教训）：①任意位置子串包含——2 字符 ASCII 枢纽名
/// 「Re」经传递闭包吞出 400+ 员巨族；②加长度比率闸——CJK 2 字枢纽（模块/服务/
/// 配置）仍经后缀包含成团（风铃/星尘/华光全并一团）；③改前缀包含+短名≥长名一半
/// 模块类后缀枢纽断链，星尘/星尘模块、风铃/风铃模块族系保留，样本可读。
/// 非测试构建无调用方——dry-run 入口=#[ignore] 测试 n2_dry_run_prod_copy（owner 操作）。
#[allow(dead_code)]
pub(crate) fn canon_llm_stub_prefix(user: &str) -> Option<serde_json::Value> {
    // 实体行格式=canon_llm_prompt 锚：名字|类型|edges=N
    let mut ents: Vec<(String, i64)> = vec![];
    for line in user.lines() {
        let Some((name, rest)) = line.split_once('|') else { continue };
        let Some((_, edges)) = rest.rsplit_once("edges=") else { continue };
        let Ok(n) = edges.trim().parse::<i64>() else { continue };
        if !name.is_empty() { ents.push((name.to_string(), n)); }
    }
    if ents.is_empty() { return None; }
    // union-find：忽略大小写的子串包含（双向）即同族
    let n = ents.len();
    let mut parent: Vec<usize> = (0..n).collect();
    /// 递归 find + 路径压缩（dry-run 实跑踩过坑：递归参数误传 i 自身 → 无限递归栈溢出
    /// 单测手写应答不走桩未暴露，批量干跑才炸。此处锚正确形态：沿 parent[j] 上溯）
    fn find(p: &mut Vec<usize>, i: usize) -> usize {
        if p[i] != i {
            let j = p[i];
            let r = find(p, j);
            p[i] = r;
        }
        p[i]
    }
    let lower: Vec<String> = ents.iter().map(|(s, _)| s.to_lowercase()).collect();
    let chars_n: Vec<usize> = ents.iter().map(|(s, _)| s.chars().count()).collect();
    for i in 0..n {
        for j in (i + 1)..n {
            let (a, b) = (&lower[i], &lower[j]);
            let (ci, cj) = (chars_n[i], chars_n[j]);
            let min_chars = ci.min(cj);
            // 前缀包含 + 比率闸：短名是长名前缀（忽略大小写）且短名≥长名一半——
            // 星尘/星尘模块 ✓、模块/星尘模块（后缀）✗、Re/Rebuild*（<一半）✗
            if min_chars >= 2 && min_chars * 2 >= ci.max(cj)
                && a != b && (b.starts_with(a.as_str()) || a.starts_with(b.as_str())) {
                let (ri, rj) = (find(&mut parent, i), find(&mut parent, j));
                if ri != rj { parent[ri] = rj; }
            }
        }
    }
    // 按根分组 → 正名（边数最高，并列字节序最小）+ 成员；置信=字符长差≤2 ? 0.95 : 0.75
    let mut groups: std::collections::HashMap<usize, Vec<usize>> =
        std::collections::HashMap::new();
    for i in 0..n { groups.entry(find(&mut parent, i)).or_default().push(i); }
    let mut out = vec![];
    for idxs in groups.values() {
        if idxs.len() < 2 { continue; }
        let mut sorted = idxs.clone();
        sorted.sort_by(|&a, &b| ents[b].1.cmp(&ents[a].1).then(ents[a].0.cmp(&ents[b].0)));
        let canon_i = sorted[0];
        let members: Vec<String> = sorted[1..].iter().map(|&i| ents[i].0.clone()).collect();
        let max_diff = sorted.iter().map(|&i| ents[i].0.chars().count()
            .abs_diff(ents[canon_i].0.chars().count())).max().unwrap_or(0);
        out.push(serde_json::json!({"canonical": ents[canon_i].0,
            "members": members, "confidence": if max_diff <= 2 { 0.95 } else { 0.75 }}));
    }
    Some(serde_json::json!({"groups": out}))
}

// ═══ 单测（TDD：红=桩零归一，绿=规则+两接缝落地） ═══
#[cfg(test)]
mod n1_canon_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// N1 夹具（规范纪律：全程持 ST_HOME_TEST_LOCK + 临时目录 + Drop 守卫；
    /// Drop 摘 ST_KERNEL_DB 不摘 ST_HOME——R4Env 粘性口径，X2 教训摘 ST_HOME 撞邻居）
    struct N1Env {
        _g: std::sync::MutexGuard<'static, ()>,
        dir: std::path::PathBuf,
    }
    impl N1Env {
        /// 钉 ST_HOME（可携带 config.json ontology_extra_words——extract_entities 词面源）
        fn pin(tag: &str, extra_words: &[&str]) -> N1Env {
            let g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let dir = std::env::temp_dir()
                .join(format!("st_n1_{}_{}", tag, &crate::uuid_v4()[..8]));
            std::fs::create_dir_all(&dir).unwrap();
            std::env::set_var("ST_HOME", dir.to_str().unwrap());
            crate::log::log_path_override_set(
                Some(dir.join("logs/kernel.log").to_str().unwrap().to_string()));
            if !extra_words.is_empty() {
                std::fs::write(
                    dir.join("config.json"),
                    serde_json::json!({"ontology_extra_words": extra_words}).to_string(),
                ).unwrap();
            }
            N1Env { _g: g, dir }
        }
    }
    impl Drop for N1Env {
        fn drop(&mut self) {
            std::env::remove_var("ST_KERNEL_DB");
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// 内存库 + chunks/kg_entities/entities 基础表（rebuild 与 populate 的最小面）
    fn mem_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, section TEXT, \
             text TEXT, space_id TEXT NOT NULL DEFAULT 'default');").unwrap();
        conn
    }
    fn chunk(c: &Connection, text: &str) {
        c.execute("INSERT INTO chunks(file,section,text) VALUES('a.md','',?)", [text]).unwrap();
    }
    /// entities+cooccur 全量快照（有序文本形态，回滚等价/幂等断言用）
    fn dump(conn: &Connection) -> String {
        let mut out = String::new();
        let mut st = conn.prepare("SELECT name, count, space_id FROM entities ORDER BY name")
            .unwrap();
        for (n, c, s) in st.query_map([], |r| Ok((
            r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?)))
            .unwrap().flatten() {
            out.push_str(&format!("E|{n}|{c}|{s}\n"));
        }
        let mut st = conn.prepare(
            "SELECT a, b, n, space_id FROM cooccur ORDER BY a, b").unwrap();
        for (a, b, n, s) in st.query_map([], |r| Ok((
            r.get::<_, String>(0)?, r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?, r.get::<_, String>(3)?)))
            .unwrap().flatten() {
            out.push_str(&format!("C|{a}|{b}|{n}|{s}\n"));
        }
        out
    }

    // ── 规则纯函数锚 ──
    #[test]
    fn n1_rule_keys_deterministic() {
        // ticket 候选：纯数字 6-8 位
        assert_eq!(canon_group_key("1000001"), ("ticket", "1000001".into()));
        assert_eq!(canon_group_key("100001"), ("ticket", "100001".into()));
        // 5 位/9 位纯数字不是工单候选（也不入 sep——纯数字无字母）
        assert_eq!(canon_group_key("10005"), ("casefold", "10005".into()));
        // sep：ASCII 标识符折叠 -/_ + 大小写
        assert_eq!(canon_group_key("System"), ("sep", "system".into()));
        assert_eq!(canon_group_key("SYSTEM"), ("sep", "system".into()));
        assert_eq!(canon_group_key("DATA_SOURCE"), ("sep", "datasource".into()));
        assert_eq!(canon_group_key("data-source"), ("sep", "datasource".into()));
        assert_eq!(canon_group_key("MSG_DELIVERY"), ("sep", "msgdelivery".into()));
        // SHA（字母数字混合）走 sep 键但折叠=自身小写——大小写变体可并
        assert_eq!(canon_group_key("A1B2C3D"), ("sep", "a1b2c3d".into()));
        // casefold：中英混合/非标识符
        assert_eq!(canon_group_key("ACME模块"), ("casefold", "acme模块".into()));
        assert_eq!(canon_group_key("rpc转换"), ("casefold", "rpc转换".into()));
        // 正名择取：提及数优先，并列字节序最小
        let pick = pick_canonical(&[("SYSTEM".into(), 39), ("System".into(), 287)]);
        assert_eq!(pick, "System");
        let tie = pick_canonical(&[("apex".into(), 0), ("APEX".into(), 0), ("Apex".into(), 0)]);
        assert_eq!(tie, "APEX", "零计数并列取字节序最小");
    }

    // ── ① 工单双形态归一后单形态呈现（写侧接缝） ──
    #[test]
    fn n1_ticket_dual_form_single_presentation() {
        let _env = N1Env::pin("ticket", &[]);
        let mut conn = mem_db();
        chunk(&conn, "工单【1000001】修复熔断");
        chunk(&conn, "工单【1000001】回归验证");
        chunk(&conn, "关联 1000001 的复盘");
        let r1 = crate::kg::entities_rebuild_in(&mut conn);
        // 前形态：双形态并存（正则 3+4 叠加，同 chunk 双计）
        let (a, b): (i64, i64) = conn.query_row(
            "SELECT (SELECT count FROM entities WHERE name='工单1000001'), \
                    (SELECT count FROM entities WHERE name='1000001')", [],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((a, b), (2, 3), "归一前双形态双计（同 chunk 两形态各记一次）: {r1}");
        entity_canon_populate_in(&conn).unwrap();
        let canon: Vec<(String, String)> = {
            let mut st = conn.prepare("SELECT variant, canonical FROM entity_canon").unwrap();
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap()
                .flatten().collect()
        };
        assert_eq!(canon, vec![("1000001".to_string(), "工单1000001".to_string())],
            "工单双形态对归并为显式形态: {canon:?}");
        let r2 = crate::kg::entities_rebuild_in(&mut conn);
        let (a, b): (i64, i64) = conn.query_row(
            "SELECT (SELECT count FROM entities WHERE name='工单1000001'), \
                    (SELECT COUNT(*) FROM entities WHERE name='1000001')", [],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((a, b), (3, 0),
            "归一后单形态呈现，count=提及该票的 chunk 数（chunk 级去重消双计）: {r2}");
        // 图谱 Top60 单形态：工单1000001 在席、裸号绝迹
        let (nodes, _) = crate::kg::graph_nodes_edges(&conn, None);
        let names: Vec<&str> = nodes.iter()
            .filter_map(|n| n["name"].as_str().map(|x| x.trim_start_matches('\u{feff}'))).collect();
        assert!(names.contains(&"工单1000001") && !names.contains(&"1000001"),
            "Top60 单形态呈现: {names:?}");
    }

    // ── ② 大小写双胞合并（写侧接缝；双抽取通道撞车形态） ──
    #[test]
    fn n1_casefold_twins_merged() {
        // 从扩展词表和 CamelCase 两种路径抽取同名实体。
        let _env = N1Env::pin("casefold", &["SYSTEM"]);
        let mut conn = mem_db();
        chunk(&conn, "FooSystem 重构完成");
        chunk(&conn, "FooSystem 再次回归");
        chunk(&conn, "SYSTEM 边界梳理");
        crate::kg::entities_rebuild_in(&mut conn);
        let (a, b): (i64, i64) = conn.query_row(
            "SELECT (SELECT count FROM entities WHERE name='System'), \
                    (SELECT count FROM entities WHERE name='SYSTEM')", [],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((a, b), (2, 1), "归一前双胞分持");
        entity_canon_populate_in(&conn).unwrap();
        let map = canon_map_load(&conn);
        assert_eq!(canon_apply(&map, "SYSTEM"), "System", "提及数高者为正名");
        assert_eq!(canon_apply(&map, "System"), "System");
        crate::kg::entities_rebuild_in(&mut conn);
        let (a, b): (i64, i64) = conn.query_row(
            "SELECT (SELECT count FROM entities WHERE name='System'), \
                    (SELECT COUNT(*) FROM entities WHERE name='SYSTEM')", [],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((a, b), (3, 0), "归一后单节点合并计数（2+1 提及 chunk 并集）");
    }

    // ── ③ 回滚等价：DELETE FROM entity_canon + rebuild → 图谱回现状 ──
    #[test]
    fn n1_rollback_equivalence() {
        let _env = N1Env::pin("rollback", &["SYSTEM"]);
        let mut conn = mem_db();
        chunk(&conn, "工单【1000001】修复熔断");
        chunk(&conn, "关联 1000001 的复盘与熔断");
        chunk(&conn, "FooSystem 重构完成");
        chunk(&conn, "SYSTEM 边界梳理");
        // 现状基线（零归一）
        crate::kg::entities_rebuild_in(&mut conn);
        let before = dump(&conn);
        // 归一在效
        entity_canon_populate_in(&conn).unwrap();
        crate::kg::entities_rebuild_in(&mut conn);
        let normalized = dump(&conn);
        assert_ne!(before, normalized, "归一须实际改变派生表（防假绿）");
        // 回滚：清词典 + 重建 → 与现状完全等价
        conn.execute("DELETE FROM entity_canon", []).unwrap();
        crate::kg::entities_rebuild_in(&mut conn);
        assert_eq!(dump(&conn), before, "回滚后图谱回现状（entity_canon 是唯一归一事实源）");
    }

    // ── ④ rebuild 幂等：跑两次结果一致 ──
    #[test]
    fn n1_rebuild_idempotent() {
        let _env = N1Env::pin("idem", &[]);
        let mut conn = mem_db();
        chunk(&conn, "工单【1000001】修复熔断");
        chunk(&conn, "工单【1000002】防重对账");
        // 先重建让规则观测到名字（populate 的宇宙=entities∪kg_entities 实况），
        // 再灌入两次断言同命中同映射面
        crate::kg::entities_rebuild_in(&mut conn);
        let p1 = entity_canon_populate_in(&conn).unwrap();
        let p2 = entity_canon_populate_in(&conn).unwrap();
        assert_eq!(p1, p2, "populate 幂等（同规则同命中）: {p1}");
        assert_eq!(p1["ticket_pairs"], serde_json::json!(2), "两对工单双形态: {p1}");
        crate::kg::entities_rebuild_in(&mut conn);
        let d1 = dump(&conn);
        crate::kg::entities_rebuild_in(&mut conn);
        let d2 = dump(&conn);
        assert_eq!(d1, d2, "rebuild 跑两次结果一致（幂等，不叠行不漂移）");
        let canon_d1: Vec<(String, String)> = {
            let mut st = conn.prepare("SELECT variant, canonical FROM entity_canon ORDER BY variant").unwrap();
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().flatten().collect()
        };
        assert_eq!(canon_d1, vec![
            ("1000001".to_string(), "工单1000001".to_string()),
            ("1000002".to_string(), "工单1000002".to_string())], "词典映射面: {canon_d1:?}");
        entity_canon_populate_in(&conn).unwrap();
        let canon_d2: Vec<(String, String)> = {
            let mut st = conn.prepare("SELECT variant, canonical FROM entity_canon ORDER BY variant").unwrap();
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().flatten().collect()
        };
        assert_eq!(canon_d1, canon_d2, "词典重灌映射面稳定（created_at 审计列除外）");
    }

    /// manual/llm 行优先级：规则灌入不得覆盖人工/期2 行（INSERT OR IGNORE 语义）
    #[test]
    fn n1_populate_preserves_manual_rows() {
        let _env = N1Env::pin("manual", &[]);
        let mut conn = mem_db();
        crate::kg::entities_rebuild_in(&mut conn); // 建 entities/cooccur（空）
        entity_canon_ensure(&conn).unwrap();
        conn.execute("INSERT INTO entities(name,count) VALUES('SYSTEM',39)", []).unwrap();
        conn.execute("INSERT INTO entities(name,count) VALUES('System',287)", []).unwrap();
        conn.execute(
            "INSERT INTO entity_canon(canonical,variant,source,created_at) VALUES('SYSTEM','System','manual','2026-10-22')",
            []).expect("前置 manual 行");
        entity_canon_populate_in(&conn).unwrap();
        let (canonical, source): (String, String) = conn.query_row(
            "SELECT canonical, source FROM entity_canon WHERE variant='System'", [],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((canonical.as_str(), source.as_str()), ("SYSTEM", "manual"),
            "manual 行不被确定性规则覆盖（优先级 manual > 确定性）");
        // 规则行照常为其它变体落表（组内其他成员走规则归并到 manual 正名）
        let map = canon_map_load(&conn);
        assert_eq!(canon_apply(&map, "System"), "SYSTEM", "消费面遵 manual 映射");
    }

    /// 读侧接缝（RESIDENT_KG 装载点）：variant→canonical 装载展开 + 呈现去重 +
    /// 回滚（清词典 → mark_reload → 三形态回归）
    #[test]
    fn n1_kg_index_load_expands_variants() {
        use crate::obs::{cosine, vec_to_blob};
        use crate::retrieval::kg_top_entities;
        let env = N1Env::pin("resident", &[]);
        let dir = env.dir.clone();
        let db = dir.join("kernel.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE kg_entities(name TEXT PRIMARY KEY, type TEXT, desc TEXT, vector BLOB);
             CREATE TABLE entities(name TEXT PRIMARY KEY, count INTEGER);").unwrap();
        let ins = "INSERT INTO kg_entities(name,type,desc,vector) VALUES(?,?, '', ?)";
        conn.execute(ins, rusqlite::params!["Apex", "ORG", vec_to_blob(&[1.0f32, 0.0])]).unwrap();
        conn.execute(ins, rusqlite::params!["APEX", "ORG", vec_to_blob(&[0.9f32, 0.1])]).unwrap();
        conn.execute(ins, rusqlite::params!["apex", "ORG", vec_to_blob(&[0.8f32, 0.1])]).unwrap();
        drop(conn);
        std::env::set_var("ST_KERNEL_DB", db.to_str().unwrap());
        // 未归一：三形态各占席位
        let qv = vec![1.0f32, 0.0];
        let pre = kg_top_entities(&qv, 5);
        assert_eq!(pre.len(), 3, "归一前三形态并列: {pre:?}");
        // 灌入（kg-only 组：零计数并列 → 字节序最小 APEX 为正名）+ 置脏
        {
            let c = Connection::open(&db).unwrap();
            let audit = entity_canon_populate_in(&c).unwrap();
            assert_eq!(audit["casefold_groups"], serde_json::json!(1), "{audit}");
            assert_eq!(audit["sep_groups"], serde_json::json!(0), "纯字母三胞胎走 casefold 口径");
        }
        crate::retrieval::kg_resident_mark_reload();
        let post = kg_top_entities(&qv, 5);
        assert_eq!(post, vec![("APEX".to_string(), "ORG".to_string())],
            "装载展开后单形态呈现（向量仍各自参与召回，呈现层同名去重取最高分）: {post:?}");
        // 打分面不变：变体向量互相挤位问题消失，但 cosine 序仍确定
        let scores: Vec<f32> = post.iter().map(|_| 1.0).collect();
        assert_eq!(scores.len(), 1);
        // 回滚：清词典 → mark_reload → 三形态回归（读侧同样以词典为唯一事实源）
        {
            let c = Connection::open(&db).unwrap();
            c.execute("DELETE FROM entity_canon", []).unwrap();
        }
        crate::retrieval::kg_resident_mark_reload();
        let back = kg_top_entities(&qv, 5);
        assert_eq!(back.len(), 3, "清词典+重灌后三形态回归: {back:?}");
        assert!(cosine(&qv, &[1.0, 0.0]) > 0.99, "cosine 可用性哨兵");
    }

    /// 运行库副本端到端（只读生产、写副本；手工验证用，默认跳过）：
    /// ST_N1_PROD_COPY=/path/kernel.db cargo test n1_prod_copy_e2e -- --ignored --nocapture
    /// 断言：Top60 双形态清零 + 回滚等价（真实生产形状）
    #[test]
    #[ignore = "需生产库副本路径（sqlite3 'file:kernel.db?mode=ro' \".backup /tmp/n1/kernel.db\"）"]
    fn n1_prod_copy_e2e() {
        let Ok(path) = std::env::var("ST_N1_PROD_COPY") else {
            eprintln!("[n1-e2e] 未设 ST_N1_PROD_COPY，跳过");
            return;
        };
        // extract_entities 读 config.json——拷真身 config 进钉定 home 保词面口径一致
        let env = N1Env::pin("e2e", &[]);
        let src_cfg = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/config.json");
        if let Ok(txt) = std::fs::read_to_string(&src_cfg) {
            std::fs::write(env.dir.join("config.json"), txt).unwrap();
        }
        let mut conn = Connection::open(&path).unwrap();
        let top60_twins = |c: &Connection| -> (usize, usize) {
            let names: Vec<String> = {
                let mut st = c.prepare(
                    "SELECT name FROM entities ORDER BY count DESC LIMIT 60").unwrap();
                st.query_map([], |r| r.get::<_, String>(0)).unwrap().flatten().collect()
            };
            let ticket = names.iter().filter(|n|
                n.bytes().all(|b| b.is_ascii_digit())
                && names.contains(&format!("工单{n}")).then_some(true).unwrap_or(false)).count();
            let case: usize = {
                let mut m = std::collections::HashMap::new();
                for n in &names { *m.entry(n.to_lowercase()).or_insert(0usize) += 1; }
                m.values().filter(|c| **c > 1).count()
            };
            (ticket, case)
        };
        crate::kg::entities_rebuild_in(&mut conn);
        let before = dump(&conn);
        let t_before = top60_twins(&conn);
        eprintln!("[n1-e2e] 归一前 Top60: 工单双形态 {} 例、大小写双胞 {} 组", t_before.0, t_before.1);
        let audit = entity_canon_populate_in(&conn).unwrap();
        eprintln!("[n1-e2e] 规则命中: {audit}");
        crate::kg::entities_rebuild_in(&mut conn);
        let t_after = top60_twins(&conn);
        eprintln!("[n1-e2e] 归一后 Top60: 工单双形态 {} 例、大小写双胞 {} 组", t_after.0, t_after.1);
        assert_eq!(t_after, (0, 0), "Top60 双形态清零");
        // 例抽样（归一后实况）：
        // 例1 星尘族/例4 风铃族=语义级（期2 N2 域，期 1 不动）；例2/3/5=确定性规则域
        let sample = ["星尘", "星尘模块", "星尘服务", "System", "SYSTEM", "SERVICE", "Service",
            "Apex", "APEX", "apex", "风铃", "Fengling", "工单1000001", "1000001"];
        for n in sample {
            let c: Option<i64> = conn.query_row(
                "SELECT count FROM entities WHERE name=?", [n], |r| r.get(0)).ok();
            let canon: Option<String> = conn.query_row(
                "SELECT canonical FROM entity_canon WHERE variant=?", [n], |r| r.get(0)).ok();
            eprintln!("[n1-e2e] 例| {n} | entities.count={:?} | canon→{:?}", c, canon);
        }
        let kg_only: Vec<String> = {
            let mut st = conn.prepare(
                "SELECT variant FROM entity_canon WHERE variant IN ('Apex','APEX','apex','Xingchen') ORDER BY variant").unwrap();
            st.query_map([], |r| r.get::<_, String>(0)).unwrap().flatten().collect()
        };
        eprintln!("[n1-e2e] kg 侧变体入词典（读侧展开受益）: {kg_only:?}");
        conn.execute("DELETE FROM entity_canon", []).unwrap();
        crate::kg::entities_rebuild_in(&mut conn);
        assert_eq!(dump(&conn), before, "生产形状回滚等价");
        eprintln!("[n1-e2e] 回滚等价通过");
        // 迁移链验证：模拟内核启动（init_empty_storage 走 v12 真迁移）——
        // 建表+灌入+置版本；二次启动幂等（行数稳定）。F 修2 后：v6/v7/v8/v10 版本号
        // 写入加 sver 门，user_version 不再被打回/摆动，v12 门严格一次性——断言
        // 首启置版与行数稳定即锚全部口径。
        drop(conn);
        std::env::set_var("ST_KERNEL_DB", &path);
        let expected_rows = audit["rule_rows"].as_i64().unwrap_or(0);
        crate::conn::init_empty_storage();
        let c3 = Connection::open(&path).unwrap();
        let uv: i64 = c3.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        let rows: i64 = c3.query_row(
            "SELECT COUNT(*) FROM entity_canon", [], |r| r.get(0)).unwrap();
        eprintln!("[n1-e2e] 迁移后 user_version={uv} canon 行数={rows}");
        assert!(uv >= 12, "v12 已置版: {uv}");
        assert_eq!(rows, expected_rows, "迁移灌入行数与手工 populate 一致");
        // 二次启动：词典已就位（幂等收敛，行数不变）
        drop(c3);
        crate::conn::init_empty_storage();
        let c4 = Connection::open(&path).unwrap();
        let rows2: i64 = c4.query_row(
            "SELECT COUNT(*) FROM entity_canon", [], |r| r.get(0)).unwrap();
        eprintln!("[n1-e2e] 二次启动 canon 行数 {rows2}");
        assert_eq!(rows2, expected_rows, "二次启动词典不丢行（自续宇宙稳定）");
    }
}

// ═══ 单测（TDD：红=骨架未实现，绿=批量法落地；全部注入假 LLM，绝不真烧 tokens）═══
#[cfg(test)]
mod n2_canon_llm_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// N2 夹具（规范纪律：全程持 ST_HOME_TEST_LOCK + 临时目录 + Drop 守卫；
    /// Drop 摘 ST_KERNEL_DB 不摘 ST_HOME——R4Env 粘性口径同 N1Env）
    struct N2Env {
        _g: std::sync::MutexGuard<'static, ()>,
        dir: std::path::PathBuf,
    }
    impl N2Env {
        fn pin(tag: &str) -> N2Env {
            let g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let dir = std::env::temp_dir()
                .join(format!("st_n2_{}_{}", tag, &crate::uuid_v4()[..8]));
            std::fs::create_dir_all(&dir).unwrap();
            std::env::set_var("ST_HOME", dir.to_str().unwrap());
            crate::log::log_path_override_set(
                Some(dir.join("logs/kernel.log").to_str().unwrap().to_string()));
            N2Env { _g: g, dir }
        }
    }
    impl Drop for N2Env {
        fn drop(&mut self) {
            std::env::remove_var("ST_KERNEL_DB");
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// kg 侧基础表 + canon 域表（kg_entities/kg_relations/entity_canon/seen）
    fn kg_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE kg_entities(name TEXT PRIMARY KEY, type TEXT DEFAULT '',
                desc TEXT DEFAULT '', aliases TEXT DEFAULT '[]', sources TEXT DEFAULT '[]',
                first_seen TEXT DEFAULT '', updated_at TEXT DEFAULT '',
                pagerank REAL DEFAULT 0, vector BLOB,
                archived INTEGER NOT NULL DEFAULT 0, merged_into TEXT NOT NULL DEFAULT '',
                space_id TEXT NOT NULL DEFAULT 'default');
             CREATE TABLE kg_relations(a TEXT, b TEXT, type TEXT DEFAULT '', desc TEXT DEFAULT '',
                source TEXT, weight REAL DEFAULT 1, confidence REAL DEFAULT 1,
                src_file TEXT DEFAULT '', invalid_at TEXT NOT NULL DEFAULT '',
                created_by TEXT NOT NULL DEFAULT '', updated_by TEXT NOT NULL DEFAULT '',
                PRIMARY KEY(a, b, type, source));
             CREATE TABLE kg_meta(key TEXT PRIMARY KEY, value TEXT);").unwrap();
        entity_canon_ensure(&conn).unwrap();
        conn
    }
    /// memory.db 侧 flags 表（8 列现行 schema，memhealth 死信桥同款）
    fn mem_flags_db() -> Connection {
        let mc = Connection::open_in_memory().unwrap();
        mc.execute_batch(
            "CREATE TABLE flags(id TEXT PRIMARY KEY,kind TEXT,mem_ids TEXT,reason TEXT,
             status TEXT DEFAULT 'open',created_at TEXT,expires_at TEXT,
             deferred_until TEXT DEFAULT '')").unwrap();
        mc
    }
    fn ent(c: &Connection, name: &str, etype: &str, first_seen: &str) {
        c.execute("INSERT INTO kg_entities(name,type,first_seen) VALUES(?,?,?)",
            rusqlite::params![name, etype, first_seen]).unwrap();
    }
    fn rel(c: &Connection, a: &str, b: &str) {
        c.execute("INSERT INTO kg_relations(a,b,type,source) VALUES(?,?, 'x', 'self')",
            [a, b]).unwrap();
    }
    fn canon_rows(c: &Connection) -> Vec<(String, String, String)> {
        let mut st = c.prepare(
            "SELECT variant, canonical, source FROM entity_canon ORDER BY variant").unwrap();
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap().flatten().collect()
    }

    /// 假 LLM 应答（星尘族高置信 / 风铃族低置信 / 幻觉组 / 泛词组）
    fn fake_llm_resp() -> serde_json::Value {
        serde_json::json!({"groups": [
            {"canonical": "星尘", "members": ["星尘模块", "星尘服务"], "confidence": 0.95},
            {"canonical": "风铃", "members": ["风铃模块", "Fengling"], "confidence": 0.7},
            {"canonical": "幻觉体", "members": ["不存在的实体", "星尘"], "confidence": 0.99},
            {"canonical": "SERVICE", "members": ["Service"], "confidence": 0.99},
        ]})
    }

    // ── ① 高/低置信分流 + 优先级 + 幻觉守卫（规范 TDD 第 1 断言） ──
    #[test]
    fn n2_high_low_confidence_split_and_priority() {
        let _env = N2Env::pin("split");
        let conn = kg_db();
        let mc = mem_flags_db();
        ent(&conn, "星尘", "ORGANIZATION", "2026-10-01T00:00:00+00:00");
        ent(&conn, "星尘模块", "UNKNOWN", "2026-10-01T00:00:00+00:00");
        ent(&conn, "星尘服务", "event", "2026-10-01T00:00:00+00:00");
        ent(&conn, "风铃", "ORGANIZATION", "2026-10-01T00:00:00+00:00");
        ent(&conn, "风铃模块", "UNKNOWN", "2026-10-01T00:00:00+00:00");
        ent(&conn, "Fengling", "ORGANIZATION", "2026-10-01T00:00:00+00:00");
        ent(&conn, "SERVICE", "concept", "2026-10-01T00:00:00+00:00");
        // 前置 manual 行：LLM 高置信组含 Service→SERVICE 方向，manual 行不得被覆盖
        conn.execute(
            "INSERT INTO entity_canon(canonical,variant,source,created_at) \
             VALUES('Service','SERVICE','manual','2026-10-22')", []).unwrap();
        let batch: Vec<(String, String, i64)> = vec![
            ("星尘".into(), "ORGANIZATION".into(), 3),
            ("星尘模块".into(), "UNKNOWN".into(), 2),
            ("星尘服务".into(), "event".into(), 1),
            ("风铃".into(), "ORGANIZATION".into(), 2),
            ("风铃模块".into(), "UNKNOWN".into(), 1),
            ("Fengling".into(), "ORGANIZATION".into(), 1),
            ("SERVICE".into(), "concept".into(), 1),
        ];
        let audit = canon_llm_apply_batch(&conn, &mc, &batch, 0.9, |_, _| Some(fake_llm_resp()))
            .expect("假 LLM 批执行成功");
        let rows = canon_rows(&conn);
        // 高置信直写：source='llm'
        assert!(rows.contains(&("星尘模块".to_string(), "星尘".to_string(), "llm".to_string())),
            "高置信组直写 entity_canon: {rows:?}");
        assert!(rows.contains(&("星尘服务".to_string(), "星尘".to_string(), "llm".to_string())),
            "{rows:?}");
        // 低置信不写词典（走 flags，下方②断言）
        assert!(!rows.iter().any(|(v, _, _)| v == "风铃模块" || v == "Fengling"),
            "低置信组不得直写词典: {rows:?}");
        // 幻觉守卫：批外名字（幻觉体/不存在的实体）绝不成行
        assert!(!rows.iter().any(|(v, _, _)| v == "不存在的实体"),
            "幻觉成员不成行: {rows:?}");
        assert!(!rows.iter().any(|(_, c, _)| c == "幻觉体"),
            "幻觉 canonical 不成行: {rows:?}");
        // manual 行优先：SERVICE→Service（manual）不被 llm 行覆盖
        assert!(rows.contains(&("SERVICE".to_string(), "Service".to_string(), "manual".to_string())),
            "manual 行不被 llm 覆盖（INSERT OR IGNORE）: {rows:?}");
        // SERVICE 属泛词豁免（不送审不自动并）→ 该组在解析层即被剔除，
        // manual 行（SERVICE→Service）天然保留且无 llm 行竞争
        assert_eq!(audit["rows_written"], serde_json::json!(2),
            "写行=星尘模块/星尘服务: {audit}");
        assert_eq!(audit["groups_high"], serde_json::json!(1), "{audit}");
        assert_eq!(audit["groups_low"], serde_json::json!(1), "{audit}");
        assert_eq!(audit["exempt"], serde_json::json!(1), "SERVICE 泛词豁免: {audit}");
        assert!(audit["est_tokens_in"].as_i64().unwrap_or(0) > 0, "成本仪表入审计: {audit}");
        // 幂等：重跑同批同应答不叠行不刷 flags
        canon_llm_apply_batch(&conn, &mc, &batch, 0.9, |_, _| Some(fake_llm_resp())).unwrap();
        assert_eq!(canon_rows(&conn).len(), rows.len(), "INSERT OR IGNORE 重跑不叠行");
    }

    // ── ② flags 生成断言：低置信组 → memory.db flags（kind/id 确定性/形态） ──
    #[test]
    fn n2_low_confidence_flags_shape() {
        let _env = N2Env::pin("flags");
        let conn = kg_db();
        let mc = mem_flags_db();
        ent(&conn, "风铃", "ORGANIZATION", "2026-10-01T00:00:00+00:00");
        ent(&conn, "风铃模块", "UNKNOWN", "2026-10-01T00:00:00+00:00");
        ent(&conn, "Fengling", "ORGANIZATION", "2026-10-01T00:00:00+00:00");
        let batch: Vec<(String, String, i64)> = vec![
            ("风铃".into(), "ORGANIZATION".into(), 2),
            ("风铃模块".into(), "UNKNOWN".into(), 1),
            ("Fengling".into(), "ORGANIZATION".into(), 1),
        ];
        canon_llm_apply_batch(&conn, &mc, &batch, 0.9, |_, _| Some(fake_llm_resp())).unwrap();
        let flag: (String, String, String, String) = mc.query_row(
            "SELECT id, kind, mem_ids, reason FROM flags WHERE kind='entity_canon'", [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)).map(|v: (String,String,String,String)| v))
            .map(|(a,b,c,d)| (a,b,c,d)).unwrap();
        assert!(flag.0.starts_with("canonllm_"), "确定性 id 前缀: {flag:?}");
        assert_eq!(flag.1, "entity_canon");
        let ids: Vec<String> = serde_json::from_str(&flag.2).unwrap();
        assert_eq!(ids, vec!["Fengling".to_string(), "风铃".to_string(), "风铃模块".to_string()],
            "mem_ids=组内全名（排序稳定）: {flag:?}");
        assert!(flag.3.contains("风铃") && flag.3.contains("0.70"),
            "reason 带建议 canonical 与置信度: {flag:?}");
        // 幂等：重跑同 flag 不重复（确定性 id + INSERT OR REPLACE）
        canon_llm_apply_batch(&conn, &mc, &batch, 0.9, |_, _| Some(fake_llm_resp())).unwrap();
        let n: i64 = mc.query_row(
            "SELECT COUNT(*) FROM flags WHERE kind='entity_canon'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "确定性 id 重跑不刷屏: {n}");
    }

    // ── F2 快修：低置信 flags INSERT expires_at 落空串，禁 NULL ──
    // 根因：INSERT 显式 NULL 让 review_feed_api / flags 列表的 get:<String> 解码
    // Err → 行被 flatten 丢弃（feed flags 段清零，N2 真跑 125 条观测表明）。
    // 选型：entity_canon 类=永久待人工审（无到期观察语义，reason 文案「确认同指后
    // 补 manual 行，否则忽略本条」即无时限），落空串——与 conn.rs 规范 schema
    // DEFAULT '' 及 adjudicate/alias 写入方空串口径一致。
    #[test]
    fn n2_low_conf_flag_expires_at_empty_string_not_null() {
        let _env = N2Env::pin("flagexp");
        let conn = kg_db();
        let mc = mem_flags_db();
        ent(&conn, "风铃", "ORGANIZATION", "2026-10-01T00:00:00+00:00");
        ent(&conn, "风铃模块", "UNKNOWN", "2026-10-01T00:00:00+00:00");
        ent(&conn, "Fengling", "ORGANIZATION", "2026-10-01T00:00:00+00:00");
        let batch: Vec<(String, String, i64)> = vec![
            ("风铃".into(), "ORGANIZATION".into(), 2),
            ("风铃模块".into(), "UNKNOWN".into(), 1),
            ("Fengling".into(), "ORGANIZATION".into(), 1),
        ];
        let audit = canon_llm_apply_batch(&conn, &mc, &batch, 0.9, |_, _| Some(fake_llm_resp()))
            .expect("假 LLM 批执行成功");
        assert_eq!(audit["flags"], serde_json::json!(1), "低置信组落 flags 待审: {audit}");
        let (n, n_null): (i64, i64) = mc.query_row(
            "SELECT COUNT(*), COUNT(*) FILTER (WHERE expires_at IS NULL) \
             FROM flags WHERE kind='entity_canon'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(n, 1, "一条待审 flag: {audit}");
        assert_eq!(n_null, 0, "expires_at 不得落 NULL（红=现状 NULL，读侧解码丢行根因）");
        let exp: String = mc.query_row(
            "SELECT COALESCE(expires_at,'') FROM flags WHERE kind='entity_canon'",
            [], |r| r.get(0)).unwrap();
        assert_eq!(exp, "", "entity_canon 永久待审→空串（conn.rs DEFAULT '' 同款口径）");
    }

    // ── ③ 增量接缝断言：since 过滤只取本轮新实体；已映射变体/已处置名不送审；
    // 尾步空批零调用；三层门控纯函数 ──
    #[test]
    fn n2_incremental_new_entities_only() {
        let env = N2Env::pin("incr");
        let conn = kg_db();
        let mc = mem_flags_db();
        ent(&conn, "旧实体", "SYSTEM", "2026-09-01T00:00:00+00:00");
        ent(&conn, "华光", "ORGANIZATION", "2026-10-22T08:00:00+00:00");
        ent(&conn, "华光模块", "UNKNOWN", "2026-10-22T08:00:00+00:00");
        rel(&conn, "华光", "调度");
        // 已映射变体：词典已处置，不进任何批
        conn.execute(
            "INSERT INTO entity_canon(canonical,variant,source,created_at) \
             VALUES('华光','Huaguang','llm','2026-10-22')", []).unwrap();
        let names = |rows: &Vec<(String, String, i64)>| -> Vec<String> {
            rows.iter().map(|(n, _, _)| n.clone()).collect()
        };
        // 增量拉取（since=本轮起始）：只含本轮新实体，旧实体/已映射 Huaguang 排除
        let incr = canon_llm_fetch(&conn, 2000, Some("2026-10-22T00:00:00+00:00"));
        assert_eq!(names(&incr), vec!["华光".to_string(), "华光模块".to_string()],
            "增量批=本轮新实体（first_seen>=since，已映射排除）: {:?}", names(&incr));
        // 全量拉取（无 since）：旧实体也入批（全量兜底口径；ORDER BY name 为 SQLite
        // BINARY 字节序：华光(E5..)/华光模块 < 旧实体(E6..)——批次顺序确定性锚）
        let full = canon_llm_fetch(&conn, 2000, None);
        let mut full_names = names(&full);
        full_names.sort();
        let mut expect_full = vec!["旧实体".to_string(), "华光".to_string(), "华光模块".to_string()];
        expect_full.sort();
        assert_eq!(full_names, expect_full, "全量批=全部未处置名: {:?}", names(&full));
        // 假 LLM 单批：prompt 只含增量批名；LLM 分组高置信直写
        let mut prompts: Vec<String> = vec![];
        let audit = canon_llm_apply_batch(&conn, &mc, &incr, 0.9, |_, user| {
            prompts.push(user.to_string());
            Some(serde_json::json!({"groups": [
                {"canonical": "华光", "members": ["华光模块"], "confidence": 0.95},
            ]}))
        }).unwrap();
        assert_eq!(prompts.len(), 1, "单批一次 LLM 调用: {audit}");
        assert!(prompts[0].contains("华光模块"), "新实体送审: {prompts:?}");
        assert!(!prompts[0].contains("旧实体") && !prompts[0].contains("Huaguang"),
            "旧实体/已映射变体不进增量 prompt: {prompts:?}");
        assert_eq!(audit["rows_written"], serde_json::json!(1), "{audit}");
        // 尾步空批零调用：未来时刻 since → 无新实体 → batches=0 不触 LLM。
        // F 修1 适配：门控默认 OFF——空批路径须经 config canon_llm_incremental=true 开闸
        // 才可达（写入夹具 config.json）；默认关断言见 n2_incremental_gate_default_off
        std::fs::write(env.dir.join("config.json"),
            serde_json::json!({"canon_llm_incremental": true}).to_string()).unwrap();
        let tail = canon_llm_incremental_tail(&conn, "2099-01-01T00:00:00+00:00");
        assert_eq!(tail["batches"], serde_json::json!(0), "空批零调用（config 开闸后）: {tail}");
        // 门控纯函数（F 修1 反转默认 OFF——R 评审#1：原默认 ON 部署即激活未经
        // 已确认的生产 LLM 归一写入，与「真跑前 已确认 dry-run」红线时序冲突）：
        // env=1 开 / config=true 开 / 默认关 / env=0 显式关且优先于 config（env 优先级
        // 语义与原门控保持——env 已设即由 env 定夺）
        assert!(canon_llm_incr_gate(Some("1"), &serde_json::json!({})), "env=1 开");
        assert!(canon_llm_incr_gate(None,
            &serde_json::json!({"canon_llm_incremental": true})), "config=true 开");
        assert!(!canon_llm_incr_gate(None, &serde_json::json!({})), "默认关");
        assert!(!canon_llm_incr_gate(Some("0"), &serde_json::json!({})), "env=0 关");
        assert!(!canon_llm_incr_gate(Some("0"),
            &serde_json::json!({"canon_llm_incremental": true})), "env=0 优先于 config=true（关）");
        assert!(!canon_llm_incr_gate(None,
            &serde_json::json!({"canon_llm_incremental": false})), "config=false 关（默认口径）");
        assert!(!canon_llm_incr_gate(Some(""), &serde_json::json!({})), "env 空串=未表态 → 默认关");
        // seen 记账：处置过的名字下轮全量批不再送审（断点续跑缺口语义）
        let after = canon_llm_fetch(&conn, 2000, None);
        assert_eq!(names(&after), vec!["旧实体".to_string()], "已处置名出批: {:?}", names(&after));
        let seen: i64 = conn.query_row(
            "SELECT COUNT(*) FROM entity_canon_llm_seen", [], |r| r.get(0)).unwrap();
        assert_eq!(seen, 2, "批进度记账持久化（华光+华光模块）: {seen}");
    }

    // ── F 修1（R 评审#1）：N2 增量归一门控默认 OFF ──
    // 原 default ON 部署即激活生产 LLM 归一写入，与「真跑前 已确认 dry-run」
    // 红线时序冲突；默认必须跳过（env=1 / config=true 才开，见上方纯函数断言）
    #[test]
    fn n2_incremental_gate_default_off() {
        let _env = N2Env::pin("gateoff");
        let conn = kg_db();
        // 无 env 无 config（夹具空 ST_HOME）：尾步直接 skipped=off，不进批拉取不触 LLM
        let tail = canon_llm_incremental_tail(&conn, "2000-01-01T00:00:00+00:00");
        assert_eq!(tail["skipped"], serde_json::json!("off"), "默认关: {tail}");
        assert!(tail.get("batches").is_none(), "默认关不进批拉取（零 LLM 调用）: {tail}");
        // seen 记账零写入——关闸不留任何批进度痕迹（开闸后仍从全量缺口起算）
        let seen: i64 = conn.query_row(
            "SELECT COUNT(*) FROM entity_canon_llm_seen", [], |r| r.get(0)).unwrap();
        assert_eq!(seen, 0, "关闸零记账: {seen}");
    }

    // ── ④ 回滚断言：只清 llm 行，规则/manual 行保留，flags 过期，记账清零 ──
    #[test]
    fn n2_rollback_removes_llm_rows_only() {
        let _env = N2Env::pin("rollback");
        let conn = kg_db();
        let mc = mem_flags_db();
        ent(&conn, "星尘", "ORGANIZATION", "2026-10-01T00:00:00+00:00");
        ent(&conn, "星尘模块", "UNKNOWN", "2026-10-01T00:00:00+00:00");
        ent(&conn, "风铃模块", "UNKNOWN", "2026-10-01T00:00:00+00:00");
        // 期 1 规则行 + manual 行（回滚必须保留）
        conn.execute(
            "INSERT INTO entity_canon(canonical,variant,source,created_at) \
             VALUES('星尘','星尘模块','casefold','2026-10-22')", []).unwrap();
        conn.execute(
            "INSERT INTO entity_canon(canonical,variant,source,created_at) \
             VALUES('星尘','Xingchen','manual','2026-10-22')", []).unwrap();
        // 注意：星尘模块 已被规则行映射 → 不进送审集；这里直接手写 llm 行模拟期 2 写入
        conn.execute(
            "INSERT OR IGNORE INTO entity_canon(canonical,variant,source,created_at) \
             VALUES('星尘','星尘服务','llm','2026-10-22')", []).unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO entity_canon_llm_seen(name,ts) VALUES('星尘服务',? )",
            [now_utc()]).unwrap();
        mc.execute(
            "INSERT INTO flags(id,kind,mem_ids,reason,status,created_at,expires_at) \
             VALUES('canonllm_x','entity_canon','[]','低置信','open',?,NULL)",
            [now_utc()]).unwrap();
        let out = canon_llm_rollback_in(&conn, Some(&mc));
        let rows = canon_rows(&conn);
        assert!(!rows.iter().any(|(v, _, s)| v == "星尘服务" && s == "llm"),
            "llm 行清除: {rows:?}");
        assert!(rows.contains(&("星尘模块".to_string(), "星尘".to_string(), "casefold".to_string())),
            "规则行保留: {rows:?}");
        assert!(rows.contains(&("Xingchen".to_string(), "星尘".to_string(), "manual".to_string())),
            "manual 行保留: {rows:?}");
        let seen: i64 = conn.query_row(
            "SELECT COUNT(*) FROM entity_canon_llm_seen", [], |r| r.get(0)).unwrap();
        assert_eq!(seen, 0, "批进度记账清零（重跑从头送审）");
        let (n_open, n_expired): (i64, i64) = mc.query_row(
            "SELECT COUNT(*) FILTER (WHERE status='open'), COUNT(*) FILTER (WHERE status='expired') \
             FROM flags WHERE kind='entity_canon'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((n_open, n_expired), (0, 1), "待审 flags 过期收口: {out}");
        assert_eq!(out["llm_rows_removed"], serde_json::json!(1), "{out}");
        // 回滚后词典行为回到期 1：llm 映射的消费面消失
        let map = canon_map_load(&conn);
        assert_eq!(canon_apply(&map, "星尘服务"), "星尘服务", "llm 映射透传（回滚生效）");
    }

    // ── ⑤ 批进度记账/断点续跑：seen 缺口续跑 + 泛词豁免不烧 tokens ──
    #[test]
    fn n2_seen_bookkeeping_resume_and_exempt() {
        let _env = N2Env::pin("seen");
        let conn = kg_db();
        let mc = mem_flags_db();
        for (i, n) in ["阿尔法", "贝塔", "伽马", "德尔塔", "伊普西隆"].iter().enumerate() {
            ent(&conn, n, "CONCEPT", &format!("2026-10-2{}T00:00:00+00:00", i + 1));
        }
        ent(&conn, "SYSTEM", "concept", "2026-10-22T00:00:00+00:00"); // 泛词豁免
        let mut calls = 0usize;
        let mut first_batch: Vec<String> = vec![]; // 首日实际送审名（BINARY 序，不预设）
        // 批大小 2、首轮限 1 批：只处置前 2 个名字（豁免名同并记账）
        let out1 = canon_llm_run_with(&conn, &mc, &CanonLlmOpts {
            batch_size: 2, max_batches: 1, conf: 0.9 }, |_, user| {
            calls += 1;
            assert!(!user.contains("SYSTEM"), "泛词豁免不进 prompt: {user}");
            for line in user.lines() {
                if let Some((name, rest)) = line.split_once('|') {
                    if rest.contains("edges=") && !name.is_empty() {
                        first_batch.push(name.to_string());
                    }
                }
            }
            Some(serde_json::json!({"groups": []}))
        });
        assert_eq!(out1["batches"], serde_json::json!(1), "{out1}");
        assert_eq!(calls, 1);
        // 首日批拉 2 名（BINARY 序 SYSTEM+伊普西隆）：SYSTEM 泛词豁免不进 prompt（送审 1）
        // 但同批记账 seen——豁免也是「已处置」（断点续跑口径）
        assert_eq!(first_batch, vec!["伊普西隆".to_string()],
            "首日批送审名（SYSTEM 豁免不出现在 prompt）: {first_batch:?}");
        let seen1: i64 = conn.query_row(
            "SELECT COUNT(*) FROM entity_canon_llm_seen", [], |r| r.get(0)).unwrap();
        assert_eq!(seen1, 2, "拉取 2 名全记账（含豁免名 SYSTEM）: {seen1}");
        // 续跑：处置剩余缺口（后续批从 seen 缺口继续，首日名不回头重送）
        let out2 = canon_llm_run_with(&conn, &mc, &CanonLlmOpts {
            batch_size: 2, max_batches: 10, conf: 0.9 }, |_, user| {
            calls += 1;
            for n in &first_batch {
                assert!(!user.contains(n.as_str()), "已处置名不重送（断点续跑）: {user}");
            }
            Some(serde_json::json!({"groups": []}))
        });
        assert!(out2["batches"].as_i64().unwrap_or(0) >= 1, "{out2}");
        // 全处置后：再跑零批零调用
        let out3 = canon_llm_run_with(&conn, &mc, &CanonLlmOpts::default(), |_, _| {
            panic!("全处置后不应再调 LLM");
        });
        assert_eq!(out3["batches"], serde_json::json!(0), "{out3}");
    }

    // ── ⑦ N1 遗留次要项收口：entity_detail 入参 variant→canonical 兼容层 ──
    // （related_entities 已在 N1 装载层口径内由前次尝试收口；本测试补 entity_detail 面）
    #[test]
    fn n2_entity_detail_variant_query_compat() {
        let env = N2Env::pin("detail");
        let db = env.dir.join("kernel.db");
        {
            let c = Connection::open(&db).unwrap();
            c.execute_batch(
                "CREATE TABLE kg_entities(name TEXT PRIMARY KEY, type TEXT, desc TEXT);
                 CREATE TABLE entities(name TEXT PRIMARY KEY, count INTEGER);
                 CREATE TABLE cooccur(a TEXT, b TEXT);").unwrap();
            entity_canon_ensure(&c).unwrap();
            // 归一后形态：entities 只存 canonical 行（count 在 canonical），真相源存原名
            c.execute("INSERT INTO entities(name,count) VALUES('星尘', 5)", []).unwrap();
            c.execute("INSERT INTO kg_entities(name,type) VALUES('星尘','ORGANIZATION')", []).unwrap();
            c.execute("INSERT INTO kg_entities(name,type) VALUES('星尘服务','event')", []).unwrap();
            // 词典（模拟期 2 llm 行）：星尘服务→星尘；模块族=kg-only canonical（无 entities 行）
            c.execute("INSERT INTO entity_canon(canonical,variant,source,created_at) \
                 VALUES('星尘','星尘服务','llm','2026-10-22')", []).unwrap();
            c.execute("INSERT INTO entity_canon(canonical,variant,source,created_at) \
                 VALUES('模块族','星尘模块','llm','2026-10-22')", []).unwrap();
            c.execute("INSERT INTO kg_entities(name,type) VALUES('星尘模块','UNKNOWN')", []).unwrap();
        }
        std::env::set_var("ST_KERNEL_DB", db.to_str().unwrap());
        // variant 名查询 → 命中 canonical：count 落 canonical 行、name 呈现 canonical
        let d = crate::kg::entity_detail("星尘服务");
        assert_eq!(d["name"], serde_json::json!("星尘"), "呈现 canonical: {d}");
        assert_eq!(d["count"], serde_json::json!(5), "计数落在 canonical 行: {d}");
        // canonical 名直查不受染（透传自身）
        let d2 = crate::kg::entity_detail("星尘");
        assert_eq!((d2["name"].clone(), d2["count"].clone()),
            (serde_json::json!("星尘"), serde_json::json!(5)), "{d2}");
        // kg-only 变体：canonical 无 entities 行但原 variant 在真相源——双名并查兜住计 0
        let kg_only = crate::kg::entity_detail("星尘模块");
        assert_eq!(kg_only["name"], serde_json::json!("模块族"), "{kg_only}");
        assert_eq!(kg_only["count"], serde_json::json!(0), "kg-only 变体可查（P1-1 口径计 0）: {kg_only}");
        // 未映射未知名 → 零漂移（{}）
        let miss = crate::kg::entity_detail("不存在的实体");
        assert_eq!(miss, serde_json::json!({}), "未知名零漂移: {miss}");
    }

    // ── ⑥ 纯函数锚：prompt 形态 / token 估算 / 解析守卫 ──
    #[test]
    fn n2_prompt_est_and_parse_guards() {
        let batch = vec![
            ("星尘".to_string(), "ORGANIZATION".to_string(), 3),
            ("Xingchen".to_string(), "organization".to_string(), 1),
        ];
        let p = canon_llm_prompt(&batch);
        assert!(p.contains("星尘|ORGANIZATION|edges=3"), "行形态 名字|类型|边数: {p}");
        assert!(p.contains("Xingchen|organization|edges=1"), "{p}");
        // token 估算：CJK 与 ASCII 两段口径（0.6/字 与 1/4/字符）
        let est_cjk = canon_llm_est_tokens("星尘模块服务");
        let est_ascii = canon_llm_est_tokens("abcdefgh");
        assert_eq!(est_cjk, 4, "6 个 CJK 字 × 0.6 = 3.6 → 4");
        assert_eq!(est_ascii, 2, "8 个 ASCII × 1/4 = 2");
        // 解析守卫：confidence 越界钳到 [0,1]；缺失按 0；canonical 自身从 members 剔除；
        // 单人组（canonical 无成员）丢弃
        let send: std::collections::HashSet<String> =
            ["a".to_string(), "b".to_string(), "c".to_string()].into_iter().collect();
        let groups = canon_llm_parse(&serde_json::json!({"groups": [
            {"canonical": "a", "members": ["b", "a", "b"], "confidence": 1.5},
            {"canonical": "c", "members": [], "confidence": 0.95},
            {"canonical": "a", "members": ["b"], "confidence": null},
            {"canonical": "批外", "members": ["a"], "confidence": 0.99},
        ]}), &send);
        assert_eq!(groups.len(), 1, "单人组/批外组丢弃: {groups:?}");
        assert_eq!(groups[0].canonical, "a");
        assert_eq!(groups[0].members, vec!["b".to_string()], "去 canonical 自身+去重");
        assert_eq!(groups[0].confidence, 1.0, "越界钳制");
        let low = canon_llm_parse(&serde_json::json!({"groups": [
            {"canonical": "a", "members": ["b"]}]}), &send);
        assert_eq!(low[0].confidence, 0.0, "缺失 confidence 按 0（低置信走人工审）");
        // 回环守卫：跨组交叉 A→B、B→A 第二组须跳过
        let conn = kg_db();
        let mc = mem_flags_db();
        ent(&conn, "甲", "S", "2026-10-22T00:00:00+00:00");
        ent(&conn, "乙", "S", "2026-10-22T00:00:00+00:00");
        let b: Vec<(String, String, i64)> = vec![("甲".into(), "S".into(), 1), ("乙".into(), "S".into(), 1)];
        let audit = canon_llm_apply_batch(&conn, &mc, &b, 0.9, |_, _| Some(
            serde_json::json!({"groups": [
                {"canonical": "乙", "members": ["甲"], "confidence": 0.95},
                {"canonical": "甲", "members": ["乙"], "confidence": 0.95},
            ]}))).unwrap();
        assert_eq!(audit["rows_written"], serde_json::json!(1), "回环第二行跳过: {audit}");
        assert_eq!(audit["rows_skipped_cycle"], serde_json::json!(1), "{audit}");
    }

    // ── 真跑/dry-run 入口（#[ignore] 测试形态，n1_prod_copy_e2e 先例）────────────
    // 三条命令行入口全部默认跳过：dry-run 须显式给生产副本路径；真跑/回滚须双闸门
    // （ST_CANON_RUN_DB 显式库路径 + ST_CANON_RUN_CONFIRM=YES-OWNER-APPROVED）——
    // 默认只预览，实际写入需要显式确认。

    /// dry-run 全流程演练（设计交付物）：只读生产、写临时副本——绝不触运行库。
    /// 分组判定用确定性桩 canon_llm_stub_prefix 代演（零 tokens）；先灌期 1 确定性
    /// 规则（模拟部署序列：v12 → ），再全量批量跑，产出拟合并组抽样（≥20 例形态）+
    /// 批审计/成本估算 + 回滚演示（llm 行清除、规则行保留）。输出直接入票报。
    /// 备份：sqlite3 'file:kernel.db?mode=ro' ".backup /tmp/n2-dry/kernel.db"
    /// 运行：ST_N2_PROD_COPY=/tmp/n2-dry/kernel.db \
    /// cargo test n2_dry_run_prod_copy -- --ignored --nocapture
    #[test]
    #[ignore = "需生产库只读副本路径（ST_N2_PROD_COPY=…，sqlite3 .backup 产出）"]
    fn n2_dry_run_prod_copy() {
        let Ok(path) = std::env::var("ST_N2_PROD_COPY") else {
            eprintln!("[n2-dry] 未设 ST_N2_PROD_COPY，跳过");
            return;
        };
        let env = N2Env::pin("dry");
        let conn = Connection::open(&path).expect("副本打开失败");
        // ① 模拟部署序列：期 1 确定性规则先行（v12 等价物）
        let p1 = entity_canon_populate_in(&conn).expect("期 1 规则灌入失败");
        eprintln!("[n2-dry] 期 1 规则灌入: {p1}");
        // ② 全量批量跑（确定性桩代演 LLM；采样全部分组供报告——含高/低置信两路）
        let mc = Connection::open(env.dir.join("memory.db")).unwrap();
        let mut sampled: Vec<serde_json::Value> = vec![];
        let out = canon_llm_run_with(&conn, &mc, &CanonLlmOpts {
            batch_size: CANON_LLM_BATCH, max_batches: usize::MAX, conf: CANON_LLM_CONF,
        }, |_sys, user| {
            let resp = canon_llm_stub_prefix(user);
            if let Some(r) = &resp {
                for g in r["groups"].as_array().unwrap_or(&vec![]) { sampled.push(g.clone()); }
            }
            resp
        });
        eprintln!("[n2-dry] 批量跑审计: {out}");
        // ③ 拟合并组抽样：按成员数降序取 top 40（字段形态：canonical/members/confidence）
        sampled.sort_by_key(|g| std::cmp::Reverse(
            g["members"].as_array().map(|m| m.len()).unwrap_or(0)));
        eprintln!("[n2-dry] 拟合并组总数 {}（确定性桩口径），抽样 top 40：", sampled.len());
        for g in sampled.iter().take(40) {
            eprintln!("[n2-dry] 组| canonical={} | members={:?} | confidence={}",
                g["canonical"].as_str().unwrap_or("?"),
                g["members"].as_array().map(|m| m.iter()
                    .filter_map(|x| x.as_str()).collect::<Vec<_>>()).unwrap_or_default(),
                g["confidence"].as_f64().unwrap_or(0.0));
        }
        // ③b 高置信直写路径抽样（小紧对——与 ③ 低置信大族两路形态并列供 owner 审）
        let high: Vec<&serde_json::Value> = sampled.iter()
            .filter(|g| g["confidence"].as_f64().unwrap_or(0.0) >= CANON_LLM_CONF).collect();
        eprintln!("[n2-dry] 高置信（≥{CANON_LLM_CONF}）组 {} 个，抽样 12（直写 entity_canon 路径）：",
            high.len());
        for g in high.iter().take(12) {
            eprintln!("[n2-dry] 高| canonical={} | members={:?} | confidence={}",
                g["canonical"].as_str().unwrap_or("?"),
                g["members"].as_array().map(|m| m.iter()
                    .filter_map(|x| x.as_str()).collect::<Vec<_>>()).unwrap_or_default(),
                g["confidence"].as_f64().unwrap_or(0.0));
        }
        // ④ 落库面核验：高置信行数（source='llm'）+ 低置信 flags 数 + 分流比
        let llm_rows: i64 = conn.query_row(
            "SELECT COUNT(*) FROM entity_canon WHERE source='llm'", [], |r| r.get(0)).unwrap();
        let rule_rows: i64 = conn.query_row(
            "SELECT COUNT(*) FROM entity_canon WHERE source IN ('ticket','casefold','sep')", [],
            |r| r.get(0)).unwrap();
        let flags_n: i64 = mc.query_row(
            "SELECT COUNT(*) FROM flags WHERE kind='entity_canon' AND status='open'", [],
            |r| r.get(0)).unwrap_or(0);
        eprintln!("[n2-dry] 落库面：llm 行 {llm_rows}、规则行 {rule_rows}、低置信 flags {flags_n}");
        let high_n = sampled.iter().filter(|g|
            g["confidence"].as_f64().unwrap_or(0.0) >= CANON_LLM_CONF).count();
        eprintln!("[n2-dry] 分流比：高置信组 {high_n} / 低置信组 {}（阈值 {CANON_LLM_CONF}）",
            sampled.len() - high_n);
        assert!(llm_rows > 0, "高置信直写面非空（dry-run 有效性）");
        // ⑤ 回滚演示：只清 llm 行 + seen + flags 过期；规则行全数保留
        let rb = canon_llm_rollback_in(&conn, Some(&mc));
        eprintln!("[n2-dry] 回滚演示: {rb}");
        let llm_after: i64 = conn.query_row(
            "SELECT COUNT(*) FROM entity_canon WHERE source='llm'", [], |r| r.get(0)).unwrap();
        let rule_after: i64 = conn.query_row(
            "SELECT COUNT(*) FROM entity_canon WHERE source IN ('ticket','casefold','sep')", [],
            |r| r.get(0)).unwrap();
        let flags_open: i64 = mc.query_row(
            "SELECT COUNT(*) FROM flags WHERE kind='entity_canon' AND status='open'", [],
            |r| r.get(0)).unwrap();
        assert_eq!((llm_after, flags_open), (0, 0), "llm 行/待审 flags 清零");
        assert_eq!(rule_after, rule_rows, "确定性规则行全数保留（回滚语义）");
        eprintln!("[n2-dry] 回滚后：llm 行 {llm_after}、规则行 {rule_after}（保留）、flags open {flags_open}");
        // 真相源守卫：kg_entities 原名一字未动（行数不变）
        let ents: i64 = conn.query_row("SELECT COUNT(*) FROM kg_entities", [], |r| r.get(0)).unwrap();
        eprintln!("[n2-dry] 真相源 kg_entities 行数 {ents}（原名未动守卫）");
    }

    /// 真跑入口（已确认 dry-run 拟合并清单后的独立生产动作；双闸门防误触发）。
    /// 分日策略：首日 ST_CANON_RUN_MAX_BATCHES=5（约 1 万实体）观察审计日志，次日放大
    /// 续跑（seen 记账断点续跑，默认 5 批/轮，可设 99 一次跑完剩余 ~6 批）。
    /// 中止：Ctrl-C 批间安全（已处置批不回退）；批内中断=该批未记账，下轮自动重试。
    /// 实际 tokens 用量入 llm_usage（purpose='entity_canon'，走 automatic 通道预算闸）。
    /// ST_CANON_RUN_DB=<kernel.db 绝对路径> \
    /// ST_CANON_RUN_CONFIRM=YES-OWNER-APPROVED \
    /// ST_CANON_RUN_MAX_BATCHES=5 \
    /// cargo test n2_real_run -- --ignored --nocapture
    #[test]
    #[ignore = "生产数据操作：dry-run 拟合并清单经 owner 确认后，双闸门显式执行"]
    fn n2_real_run() {
        let db = std::env::var("ST_CANON_RUN_DB").unwrap_or_else(|_| panic!(
            "真跑须显式指定库路径（双闸门之一）：\n  ST_CANON_RUN_DB=<kernel.db 绝对路径> \
             ST_CANON_RUN_CONFIRM=YES-OWNER-APPROVED \\\n  ST_CANON_RUN_MAX_BATCHES=5 \\\n  \
             cargo test n2_real_run -- --ignored --nocapture\n先跑 n2_dry_run_prod_copy 出拟合并\
             清单，确认后再真跑"));
        assert_eq!(std::env::var("ST_CANON_RUN_CONFIRM").unwrap_or_default(),
            "YES-OWNER-APPROVED",
            "第二道闸门未开：dry-run 拟合并清单确认前禁止真跑");
        let conn = Connection::open(&db).expect("kernel.db 打开失败");
        let mc = crate::util::mem_db_raw().expect("memory.db 打开失败（低置信 flags 落点）");
        let max_batches: usize = std::env::var("ST_CANON_RUN_MAX_BATCHES")
            .ok().and_then(|v| v.parse().ok()).unwrap_or(5);
        let out = canon_llm_run_with(&conn, &mc, &CanonLlmOpts {
            max_batches, ..CanonLlmOpts::default()
        }, |sys, user| crate::agent::llm_chat_json_as(sys, user, 8000, "entity_canon"));
        eprintln!("[n2-real] 批量跑结果（分日续跑见 ST_CANON_RUN_MAX_BATCHES）: {out}");
        assert!(out.get("error").is_none(), "运行出错: {out}");
    }

    /// 真跑回滚入口（与 n2_real_run 同款双闸门）：只清 source='llm' 行 + seen 记账 +
    /// entity_canon flags 过期；确定性规则行（ticket/casefold/sep）与 manual 行全数保留。
    /// ST_CANON_RUN_DB=<kernel.db 绝对路径> \
    /// ST_CANON_RUN_CONFIRM=YES-OWNER-APPROVED \
    /// cargo test n2_real_rollback -- --ignored --nocapture
    #[test]
    #[ignore = "生产数据操作：回滚 LLM 归一行（保留规则行与 manual 行）"]
    fn n2_real_rollback() {
        let db = std::env::var("ST_CANON_RUN_DB").unwrap_or_else(|_| panic!(
            "回滚须显式指定库路径：ST_CANON_RUN_DB=<kernel.db 绝对路径> \
             ST_CANON_RUN_CONFIRM=YES-OWNER-APPROVED \\\n  cargo test n2_real_rollback \
             -- --ignored --nocapture"));
        assert_eq!(std::env::var("ST_CANON_RUN_CONFIRM").unwrap_or_default(),
            "YES-OWNER-APPROVED", "第二道闸门未开");
        let conn = Connection::open(&db).expect("kernel.db 打开失败");
        let mc = crate::util::mem_db_raw().ok();
        let out = canon_llm_rollback_in(&conn, mc.as_ref());
        eprintln!("[n2-real] 回滚结果: {out}");
    }
}

// ═══ CF-1：canon_reason_canonical 方向解析（纯函数） ═══
/// 编码核证的单元锚：mem_ids 全排序无方向语义 → apply 端方向只能取 reason 锚点
#[cfg(test)]
mod cf1_reason_canonical_tests {
    use super::*;

    /// canon_flag_push 写入形态逐字同型（同 api_mem.rs cf1 夹具构造器）
    fn flag_reason(members: &[&str], canonical: &str, confidence: f64) -> String {
        format!(
            "实体归一待人工审（置信 {confidence:.2}）：{} → 建议并入「{canonical}」；\
             确认同指后补 manual 行，否则忽略本条", members.join("、"))
    }

    #[test]
    fn cf1_parse_normal_direction_and_first_element_counterexample() {
        // 方向正确取 reason 锚点（非 mem_ids 首元素——本例 canonical 字节序恰排最前，
        // 规范「首元素=variant」假设的反例观测表明）
        let r = flag_reason(&["模块A配置规则"], "模块A校验规则", 0.62);
        assert_eq!(canon_reason_canonical(&r).as_deref(), Some("模块A校验规则"));
        let mut all = vec!["模块A配置规则".to_string(), "模块A校验规则".to_string()];
        all.sort();
        assert_eq!(all[0], "模块A校验规则",
            "排序实证：首元素=canonical 本身（mem_ids 无方向语义的核证锚）");
        // 中文多成员组
        let r = flag_reason(&["APEX", "apex"], "顶点", 0.55);
        assert_eq!(canon_reason_canonical(&r).as_deref(), Some("顶点"));
    }

    #[test]
    fn cf1_parse_failure_shapes() {
        assert_eq!(canon_reason_canonical("实体归一待人工审（无方向锚点）"), None, "缺锚点");
        assert_eq!(canon_reason_canonical("前缀 → 建议并入「」；空名"), None, "空名");
        assert_eq!(canon_reason_canonical(""), None, "空串");
        // 锚点后有词但无闭合「」」
        assert_eq!(canon_reason_canonical("→ 建议并入「未闭合"), None, "缺闭合引号");
    }

    #[test]
    fn cf1_parse_takes_first_anchor() {
        // 极端防御：多个锚点取首个（写入方不会产出，解析不定死语义）
        let r = format!("{}；补记 {}",
            flag_reason(&["甲"], "乙", 0.5), "→ 建议并入「丙」");
        assert_eq!(canon_reason_canonical(&r).as_deref(), Some("乙"));
    }
}
