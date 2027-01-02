//! 结构拆分（大文件治理）：自 retrieval.rs 按域迁出——纯结构搬移零行为变化
//!
use crate::*;
// ═══ ：中文时间窗车道——查询侧 [start,end] 解析 ═══
// 「上季度的评审报告」「过去两周的改动」这类纯中文时间词目前只是普通 token 撞 BM25。
// 本段把查询里的时间表达解析成 ISO 日期对窗口，交 do_hybrid_timed 在 H6 occurred 列上
// 做温和窗口命中加成（乘法 ≤+10%，只加成不硬过滤——occurred 覆盖率未满时硬过滤会
// 吞掉无日期文档）。无窗口（None）或 temporal_boost=0 → 车道静默关闭，零行为变化。
// 覆盖 hindsight 15 类中的 6 类：since 族（[起点]以来/至今/迄今）、滚动窗、日历期、
// 相对周期、精确偏移、固定日词+星期组合。范围连接（周三到周五）、频率词（每周三）、
// 模糊口语（前两天）、小时粒度、中文数字年份（二〇二六）不在此处范围（遗留）。
// 防误切（中文无空格，\b 不可用）：匹配句尾直接接受；否则后继字符 ∈ 单字白名单
// （标点/助词/时间续接字）或后缀以高频词开头（「上周部署」接受、「本周刊」拒绝）；
// 前邻 每/隔/附/数字 一律拒（频率词「每周三」、方位词「附近」、长数字串切片）。
// 繁简归一只动匹配副本（週→周 禮→礼 後→后 等 1:1 单字映射，hindsight maketrans 同款）。

/// H7 候选：(匹配起点字节, 匹配终点字节, 窗口起, 窗口止, 是否绝对日期锚)
/// 第 5 元是 锚型标记：仅规则5 的 年月日/裸月日/年月/年 四形（RE_YMD/RE_MD/RE_YM/
/// RE_Y，裸月日锚定最近过去的绝对日期）为 true——绝对锚的窗口由题面日期唯一确定，
/// 窗外惩罚只对它生效；相对锚（滚动/偏移/固定日词/日历期/周月区间/裸月）
/// 依 today 漂移、语义是「距今一段」，只加成不惩罚（锚区 50 题结构性零触发，
/// ）。since 族后缀不改锚型（跟随起点）。
pub(crate) type H7Cand = (usize, usize, chrono::NaiveDate, chrono::NaiveDate, bool);

/// 繁简/全角归一（只归时间词汇与数字，1:1 单字映射；仅用于匹配副本，不改原句）
pub(crate) fn h7_normalize(q: &str) -> String {
    const PAIRS: &[(char, char)] = &[
        ('週', '周'), ('禮', '礼'), ('個', '个'), ('兩', '两'), ('幾', '几'),
        ('後', '后'), ('這', '这'), ('過', '过'), ('來', '来'), ('現', '现'),
        ('倆', '俩'), ('內', '内'), ('間', '间'), ('號', '号'), ('當', '当'),
        ('數', '数'), ('開', '开'), ('時', '时'), ('鐘', '钟'), ('鍾', '钟'),
        ('頭', '头'), ('萬', '万'),
        ('０', '0'), ('１', '1'), ('２', '2'), ('３', '3'), ('４', '4'),
        ('５', '5'), ('６', '6'), ('７', '7'), ('８', '8'), ('９', '9'),
    ];
    q.chars().map(|c| PAIRS.iter().find(|(t, _)| *t == c).map_or(c, |&(_, s)| s)).collect()
}

/// 中文数字 → (值, 消耗字节)。万进制（十万=100000）、两/俩=2、廿=20 卅=30、
/// 零/〇 跳过、阿拉伯串多位连续吃。无有效数字 → None。
pub(crate) fn h7_zh_num(s: &str) -> Option<(i64, usize)> {
    let mut total: i64 = 0;
    let mut section: i64 = 0;
    let mut cur: Option<i64> = None;
    let mut used = 0usize;
    for c in s.chars() {
        let digit = match c {
            '0'..='9' => Some(c as i64 - '0' as i64),
            '零' | '〇' => { used += c.len_utf8(); continue; }
            '一' => Some(1), '二' => Some(2), '两' | '俩' => Some(2), '三' => Some(3),
            '四' => Some(4), '五' => Some(5), '六' => Some(6), '七' => Some(7),
            '八' => Some(8), '九' => Some(9),
            _ => None,
        };
        let unit = match c {
            '十' => 10, '百' => 100, '千' => 1000, '廿' => 20, '卅' => 30, '万' => 10000,
            _ => 0,
        };
        if let Some(d) = digit {
            cur = Some(cur.unwrap_or(0) * 10 + d);
        } else if unit > 0 {
            if unit == 10000 {
                total = (total + section + cur.unwrap_or(0)) * unit;
                section = 0;
                cur = None;
            } else {
                // 无前置数字的位单位按 1 处理（十五=15、廿三=23、百=100）
                let m = cur.take().unwrap_or(1);
                section += m * unit;
            }
        } else {
            break;
        }
        used += c.len_utf8();
    }
    if used == 0 { return None; }
    Some((total + section + cur.unwrap_or(0), used))
}

/// 数量 token → f64（几/数→5 模糊档（hindsight 启发式）、半→0.5、其余走中文数字）
pub(crate) fn h7_qty_f64(tok: &str) -> Option<f64> {
    match tok {
        "几" | "数" => Some(5.0),
        "半" => Some(0.5),
        _ => h7_zh_num(tok).map(|(n, _)| n as f64),
    }
}

/// 单位 token → (类别, 单位内含半)（M=月 W=周 D=日 Y=年）。
/// 「个半月」自带半量（一个半月=1.5 月）——须排在「个月」前，否则 个_半_月 被
/// 劈成「半个月」错档（半月=0.5 月，丢掉整数部分）。
pub(crate) fn h7_unit_kind(u: &str) -> Option<(char, bool)> {
    match u {
        "个半月" => Some(('M', true)),
        "个月" | "月" => Some(('M', false)),
        "个星期" | "个礼拜" | "个周" | "星期" | "礼拜" | "周" => Some(('W', false)),
        "天" | "日" => Some(('D', false)),
        "年" => Some(('Y', false)),
        _ => None,
    }
}

/// 周几字符 → 周一=0..周日=6
pub(crate) fn h7_weekday_idx(c: &str) -> Option<i64> {
    match c {
        "一" => Some(0), "二" => Some(1), "三" => Some(2), "四" => Some(3),
        "五" => Some(4), "六" => Some(5), "日" | "天" => Some(6),
        _ => None,
    }
}

/// 季度序数字符（第N季度 / QN）→ 1..=4
pub(crate) fn h7_q_idx(s: &str) -> Option<u32> {
    match s {
        "一" => Some(1), "二" => Some(2), "三" => Some(3), "四" => Some(4),
        "1" => Some(1), "2" => Some(2), "3" => Some(3), "4" => Some(4),
        _ => None,
    }
}

/// 中文裸月（一~九、十、十一、十二）→ 1..=12
pub(crate) fn h7_cn_month(s: &str) -> Option<u32> {
    let n = |c: char| "一二三四五六七八九".find(c).map(|i| i as u32 / 3 + 1);
    if s == "十" { return Some(10); }
    if let Some(rest) = s.strip_prefix('十') { return rest.chars().next().and_then(n).map(|x| 10 + x); }
    if let Some(head) = s.strip_suffix('十') { return head.chars().next().and_then(n).map(|x| 10 * x); }
    s.chars().next().and_then(n)
}

/// 某月月末（h7 自备，不碰 H6 提取函数）
pub(crate) fn h7_month_end(y: i32, m: u32) -> Option<chrono::NaiveDate> {
    let (ny, nm) = if m == 12 { (y + 1, 1u32) } else { (y, m + 1) };
    chrono::NaiveDate::from_ymd_opt(ny, nm, 1)?.pred_opt()
}

/// 月加减（日超月末钳到月末：1/31 + 1月 → 2/28）
pub(crate) fn h7_add_months(d: chrono::NaiveDate, n: i32) -> chrono::NaiveDate {
    use chrono::Datelike;
    let (y, m) = month_shift(d, n as i64);
    let last = h7_month_end(y, m as u32).map(|e| e.day()).unwrap_or(d.day());
    chrono::NaiveDate::from_ymd_opt(y, m as u32, d.day().min(last)).unwrap_or(d)
}

/// today ± 数量+单位 → 目标日。D/W 按天（须正整数）；M 按月（半月=15 天）；
/// Y 按 12×数量 月（半年=6 月、一年半=18 月，hindsight 类11 同款）。
pub(crate) fn h7_shift(today: chrono::NaiveDate, qty: f64, unit: char, back: bool) -> Option<chrono::NaiveDate> {
    match unit {
        'D' | 'W' => {
            if qty.fract() != 0.0 || qty < 1.0 { return None; }
            let days = if unit == 'W' { 7 * qty as i64 } else { qty as i64 };
            today.checked_add_signed(chrono::Duration::days(if back { -days } else { days }))
        }
        'M' => {
            let base = h7_add_months(today, if back { -(qty.trunc() as i32) } else { qty.trunc() as i32 });
            if qty.fract() >= 0.5 {
                if back { base.checked_sub_signed(chrono::Duration::days(15)) }
                else { base.checked_add_signed(chrono::Duration::days(15)) }
            } else { Some(base) }
        }
        'Y' => {
            let m = (qty * 12.0).round() as i32;
            Some(h7_add_months(today, if back { -m } else { m }))
        }
        _ => None,
    }
}

/// 周区间 [周一, 周日]（off=0 本周、-1 上周、-2 上上周、+1 下周…）
pub(crate) fn h7_week_span(today: chrono::NaiveDate, off: i32) -> (chrono::NaiveDate, chrono::NaiveDate) {
    let mon = monday(today) + chrono::Duration::days(7 * off as i64);
    (mon, mon + chrono::Duration::days(6))
}

/// 自然月区间（off 月偏移：0 本月、-1 上月…）
pub(crate) fn h7_month_span_off(today: chrono::NaiveDate, off: i32) -> (chrono::NaiveDate, chrono::NaiveDate) {
    let (y, m) = month_shift(today, off as i64);
    let s = chrono::NaiveDate::from_ymd_opt(y, m as u32, 1).expect("月起点合法");
    (s, h7_month_end(y, m as u32).expect("月终点合法"))
}

/// 自然年区间 [1/1, 12/31]
pub(crate) fn h7_year_span(y: i32) -> (chrono::NaiveDate, chrono::NaiveDate) {
    (chrono::NaiveDate::from_ymd_opt(y, 1, 1).expect("年起点合法"),
     chrono::NaiveDate::from_ymd_opt(y, 12, 31).expect("年终点合法"))
}

/// 季度区间（q 1..=4）
pub(crate) fn h7_quarter_span(y: i32, q: u32) -> (chrono::NaiveDate, chrono::NaiveDate) {
    let m0 = (q - 1) * 3 + 1;
    (chrono::NaiveDate::from_ymd_opt(y, m0, 1).expect("季度起点合法"),
     h7_month_end(y, m0 + 2).expect("季度终点合法"))
}

/// 季度区间按偏移（-1 上季度 / 0 本季度 / +1 下季度，跨年自动进退位）
pub(crate) fn h7_quarter_off(today: chrono::NaiveDate, off: i32) -> (chrono::NaiveDate, chrono::NaiveDate) {
    use chrono::Datelike;
    let q = (today.month0() / 3) as i32 + 1 + off;
    let (y, q) = if q < 1 { (today.year() - 1, q + 4) }
        else if q > 4 { (today.year() + 1, q - 4) }
        else { (today.year(), q) };
    h7_quarter_span(y, q as u32)
}

/// 裸月 → 最近过去的那个自然月（本月含今天=本月；未来月 → 去年同月，hindsight 类15）。
/// 修复：m 由 RE_M `(\d{1,2})月`（0/13..99 可达）与中文数字月（二十月=20，
/// h7_cn_month 十字头可达）两路喂入，非法月 from_ymd_opt None 曾 expect panic（检索路径
/// 每查询必经）——改 Option 模式（仿 h7_recent_monthday）：入口守卫 m∈1..=12，
/// 非法月返回 None，调用点跳过该候选。
pub(crate) fn h7_recent_month(today: chrono::NaiveDate, m: u32) -> Option<(chrono::NaiveDate, chrono::NaiveDate)> {
    use chrono::Datelike;
    if !(1..=12).contains(&m) { return None; }
    let mut y = today.year();
    if m > today.month() { y -= 1; }
    let s = chrono::NaiveDate::from_ymd_opt(y, m, 1)?;
    Some((s, h7_month_end(y, m)?))
}

/// 裸 月日 → 最近过去的那个日期（今年未到 → 去年同日）
pub(crate) fn h7_recent_monthday(today: chrono::NaiveDate, m: u32, d: u32) -> Option<chrono::NaiveDate> {
    use chrono::Datelike;
    let mut y = today.year();
    if let Some(c) = chrono::NaiveDate::from_ymd_opt(y, m, d) {
        if c <= today { return Some(c); }
    }
    y -= 1;
    chrono::NaiveDate::from_ymd_opt(y, m, d)
}

/// H7 后继单字白名单：标点/空白、助词（的得地了过着吗呢吧呀…）、时间续接字
/// （和及与或至到起内里中时后前左右以从在…）、高频动词/代词首字。
/// 「上周部署」靠词表接受；「本周刊」的 刊、「2026年版」的 版 不在表 → 拒。
pub(crate) const H7_FOLLOWER_CHARS: &str = concat!(
    "，。、；：！？,.;:!?()（）【】《》「」『』\"'`…—·~～\\|/&%+=<>@#$%^* ",
    "\t\r\n\u{3000}",
    "0123456789",
    "的得地了过着吗呢吧呀啊嘛哦哈啦晚",
    "和及与或至到起内里中时后前左右以从在把是被会将能给想需要",
    "做去说聊谈讨论查找看问讲听写读发收改办处理完份",
    "我你他她它您咱",
);

/// H7 后继词白名单：时间续接词 + 团队高频动作/名词首词（「上周部署」「过去两周的改动」）
pub(crate) const H7_FOLLOWER_WORDS: &[&str] = &[
    "以来", "至今", "迄今", "为止", "之前", "之后", "以后", "以内", "期间", "的时候",
    "左右", "前后", "开始", "是否", "已经", "曾经", "上午", "下午", "晚上", "中午", "凌晨",
    "部署", "评审", "复盘", "发布", "上线", "提交", "改动", "变更", "会议", "周报",
    "日报", "月报", "年报", "汇报", "总结", "报告", "工单", "问题", "事故", "故障",
    "任务", "需求", "文档", "测试", "验证", "回归", "修复", "优化", "调整", "计划",
    "安排", "进度", "沟通", "讨论", "记录", "数据", "版本", "迭代", "方案", "工作",
    "项目", "阅读", "组织", "跟进", "完成", "确认", "验收", "审批",
    "关于", "有关", "针对",
];

/// 后继白名单判定——句尾 true；后继首字 ∈ 单字表 或 后缀 ∈ 词表 → true
pub(crate) fn h7_follower_ok(s: &str, pos: usize) -> bool {
    if pos >= s.len() { return true; }
    let rest = &s[pos..];
    if rest.chars().next().map_or(false, |c| H7_FOLLOWER_CHARS.contains(c)) { return true; }
    H7_FOLLOWER_WORDS.iter().any(|w| rest.starts_with(w))
        || std::env::var("ST_TIME_EXTRA_WORDS").is_ok_and(|words| extra_follower(rest, &words))
}

fn extra_follower(rest: &str, words: &str) -> bool {
    words.split(',').map(str::trim).any(|w| !w.is_empty() && rest.starts_with(w))
}

#[test]
fn extra_followers_match_only_nonempty_prefixes() {
    assert!(extra_follower("归档记录", " , 归档,导出"));
    assert!(!extra_follower("记录归档", " , 归档,导出"));
}

/// 窗口重叠谓词——occurred 区间 [os,oe] 与查询窗 [ws,we] 相交（ISO 日期串字典序=日序，
/// H6 报告同款语义）。occurred 缺失/全空 → false（只加成不硬过滤）。单边缺失按点区间
/// 处理（ 写路径两侧成对，此处仅防御）；两侧防御性截到日粒度（H6 恒 %Y-%m-%d）。
pub(crate) fn h7_window_overlap(occ: Option<&(String, String)>, win_start: &str, win_end: &str) -> bool {
    fn d10(s: &str) -> &str { s.get(..10).unwrap_or(s) }
    let Some((os, oe)) = occ else { return false; };
    let (os, oe) = (d10(os), d10(oe));
    let (lo, hi) = if os.is_empty() { (oe, oe) } else if oe.is_empty() { (os, os) } else { (os, oe) };
    !lo.is_empty() && lo <= win_end && hi >= win_start
}

/// occurred 区间到查询窗的天距离（窗外惩罚的梯度自变量）——区间与窗相交 → 0；
/// 区间整体在窗前 → ws − hi 天；整体在窗后 → lo − we 天（两端近端距离，对称不分方向）。
/// 单边缺失按点区间（与 h7_window_overlap 同口径）；occurred 缺失/全空 → None
/// （=豁免不罚，候选③护栏：无日期块不因时间锚被压）。日期串解析失败亦 None（宁可
/// 空不可错）。ISO 串截断到日粒度（d10）后走 chrono 解析求天数差。
pub(crate) fn h7_window_distance(occ: Option<&(String, String)>, win_start: &str, win_end: &str) -> Option<u32> {
    fn d10(s: &str) -> &str { s.get(..10).unwrap_or(s) }
    fn day(s: &str) -> Option<chrono::NaiveDate> {
        chrono::NaiveDate::parse_from_str(d10(s), "%Y-%m-%d").ok()
    }
    let (os, oe) = occ?;
    let (os, oe) = (d10(os), d10(oe));
    let (lo, hi) = if os.is_empty() { (oe, oe) } else if oe.is_empty() { (os, os) } else { (os, oe) };
    if lo.is_empty() { return None; } // 全空（与 overlap 的 false 同口径）
    // 相交判定与 h7_window_overlap 逐字相同（判定/距离不可有口径缝）
    if lo <= win_end && hi >= win_start { return Some(0); }
    let (wl, wh) = (day(win_start)?, day(win_end)?);
    let gap = if hi < win_start { wl - day(hi)? } else { day(lo)? - wh };
    Some(gap.num_days().unsigned_abs() as u32)
}

/// 距离梯度窗外惩罚因子 fin ×= (1−p0)·(1−p1·min(dist/D, 1))——平抖分量 p0 管
/// 近距孪生（跨期同工单号），梯度分量 p1 管 远距规则块/当日 dump；D=梯度满档跨度（天）。
/// p0=p1=0 → 恒 1.0（缺省零行为红线，逐位现状）；D=0 防御按 1 处理（=梯度即满档）。
/// 设计：。
pub(crate) fn h7_penalty_factor(p0: f64, p1: f64, span: u32, dist: u32) -> f64 {
    let d = if span == 0 { 1.0 } else { span as f64 };
    (1.0 - p0) * (1.0 - p1 * f64::min(dist as f64 / d, 1.0))
}

/// 强分豁免阈值——scored 池 pre 分（第 5 元）第 k 大。k=0（缺省）或罚关 → None
/// （无豁免=纯 ）；池行数 < k → 最小 pre 兜底（第 min(k,n) 大，全池豁免上限语义）；
/// 调用点以 `fin >= thr` 判豁免（并列同分全豁免）。NaN 不设防：fin 链无 NaN 源，与
/// 排序 unwrap 同口径。打地鼠护栏：见终装二段循环注释（/S9 诱饵上浮观测表明）。
pub(crate) fn h7_exempt_threshold(
    scored: &[(i64, f64, Vec<(&'static str, f64)>, f64, f64)],
    k: u32, penalty_on: bool,
) -> Option<f64> {
    if !penalty_on || k == 0 { return None }
    let mut pres: Vec<f64> = scored.iter().map(|r| r.4).collect();
    pres.sort_by(|a, b| b.partial_cmp(a).unwrap());
    // 池行数 < k → 最小值兜底（第 min(k,n) 大=全池豁免上限语义）
    pres.get(((k as usize).saturating_sub(1)).min(pres.len().saturating_sub(1))).copied()
}

/// /：车道开关——(boost≠0 或 penalty 参数非零) 且解析出窗口且 occurred 非空
/// （空映射=整段跳过零开销）。H7a 起 penalty-only（boost=0、p0/p1≠0）也激活车道
/// 此时加成乘 1.0 无效应、仅惩罚分量起作用。
pub(crate) fn h7_lane_active(boost: f64, penalty_on: bool, win: &Option<(String, String, bool)>, occurred_rows: usize) -> bool {
    (boost != 0.0 || penalty_on) && win.is_some() && occurred_rows > 0
}

/// H7 规则1 滚动窗（hindsight 类13）：过去/最近/近/这 + N + 天|周|月|年 → [锚-N, 锚]；
/// 未来/今后/接下来 + N → [锚, 锚+N]；无前缀 N天以内/之内/内 → 近 N（过去方向）。
pub(crate) fn h7_rule_rolling(norm: &str, today: chrono::NaiveDate) -> Vec<H7Cand> {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(concat!(
        r"(过去|最近|近|这|未来|今后|接下来)",
        r"(半|[0-9]+|[零〇一二两俩三四五六七八九十百千万廿卅几数]{1,6})",
        r"(个半月|个月|个星期|个礼拜|个周|月|星期|礼拜|周|天|日|年)",
        r"|",
        r"([0-9]+|[零〇一二两俩三四五六七八九十百千万廿卅几数]{1,6})",
        r"(个半月|个月|个星期|个礼拜|个周|月|星期|礼拜|周|天|日|年)",
        r"(以内|之内|内)",
    )).unwrap());
    let mut out = vec![];
    for m in re.captures_iter(norm) {
        let (qty_t, unit_t, future) = if let Some(p) = m.get(1) {
            (m.get(2).map(|g| g.as_str()), m.get(3).map(|g| g.as_str()),
             matches!(p.as_str(), "未来" | "今后" | "接下来"))
        } else {
            (m.get(4).map(|g| g.as_str()), m.get(5).map(|g| g.as_str()), false)
        };
        let (Some(qty_t), Some(unit_t)) = (qty_t, unit_t) else { continue };
        let (Some(qty0), Some((unit, uh))) = (h7_qty_f64(qty_t), h7_unit_kind(unit_t)) else { continue };
        let qty = if uh { qty0 + 0.5 } else { qty0 };
        let w = m.get(0).unwrap();
        let cand = if future {
            h7_shift(today, qty, unit, false).map(|e| (w.start(), w.end(), today, e, false))
        } else {
            h7_shift(today, qty, unit, true).map(|s| (w.start(), w.end(), s, today, false))
        };
        if let Some(c) = cand { out.push(c); }
    }
    out
}

/// H7 规则2 精确偏移（hindsight 类11）：N 天|周|月|年 前|后 → 单日窗口；
/// 单位后可再吃「半」（一年半前=18 个月、一个半月前=1 月+15 天）。
pub(crate) fn h7_rule_offset(norm: &str, today: chrono::NaiveDate) -> Vec<H7Cand> {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(concat!(
        r"(半|[0-9]+|[零〇一二两俩三四五六七八九十百千万廿卅几数]{1,6})",
        r"(个半月|个月|个星期|个礼拜|个周|月|星期|礼拜|周|天|日|年)",
        r"(半)?(前|后)",
    )).unwrap());
    let mut out = vec![];
    for m in re.captures_iter(norm) {
        let g1 = m.get(1).and_then(|g| h7_qty_f64(g.as_str()));
        let g2 = m.get(2).and_then(|g| h7_unit_kind(g.as_str()));
        let (Some(qty0), Some((unit, uh))) = (g1, g2) else { continue };
        // 半的两处来源：单位内（个半月）+ 单位后缀（一年半）——独立叠加
        let mut qty = qty0;
        if uh { qty += 0.5; }
        if m.get(3).is_some() { qty += 0.5; }
        let back = m.get(4).map(|g| g.as_str() == "前").unwrap_or(false);
        let w = m.get(0).unwrap();
        if let Some(d) = h7_shift(today, qty, unit, back) {
            out.push((w.start(), w.end(), d, d, false));
        }
    }
    out
}

/// H7 规则3 固定日词+星期组合（hindsight 类10/裸周回退）：昨天/前天/大前天/明天/后天/
/// 大后天/今天（含 昨日/明日/昨晚/今晚/今日）单日；（上上个|上个|上上周|…）+（周|星期|
/// 礼拜）?+周X 单日；裸周X → 最近过去的那个周X（今天即该周几 → 今天）。
pub(crate) fn h7_rule_fixed(norm: &str, today: chrono::NaiveDate) -> Vec<H7Cand> {
    static RE_DAY: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static RE_WK_PRE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static RE_WK_BARE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let mut out = vec![];
    let re_day = RE_DAY.get_or_init(|| regex::Regex::new(
        r"(大前天|大后天|前天|后天|昨天|昨日|昨晚|今天|今日|今晚|明天|明日)").unwrap());
    for m in re_day.find_iter(norm) {
        let off: i64 = match m.as_str() {
            "大前天" => -3, "前天" => -2, "昨天" | "昨日" | "昨晚" => -1,
            "今天" | "今日" | "今晚" => 0, "明天" | "明日" => 1, "后天" => 2, _ => 3,
        };
        let d = today + chrono::Duration::days(off);
        out.push((m.start(), m.end(), d, d, false));
    }
    let re_pre = RE_WK_PRE.get_or_init(|| regex::Regex::new(
        r"(上上个|上上周|下下个|下下周|上个|下个|上周|本周|这周|下周|这个)(周|星期|礼拜)?([一二三四五六日天])").unwrap());
    for m in re_pre.captures_iter(norm) {
        let Some(wd) = m.get(3).and_then(|g| h7_weekday_idx(g.as_str())) else { continue };
        let off: i64 = match m.get(1).unwrap().as_str() {
            "上上个" | "上上周" => -2, "下下个" | "下下周" => 2,
            "上个" | "上周" => -1, "下个" | "下周" => 1, _ => 0,
        };
        let d = monday(today) + chrono::Duration::days(7 * off + wd);
        let w = m.get(0).unwrap();
        out.push((w.start(), w.end(), d, d, false));
    }
    let re_bare = RE_WK_BARE.get_or_init(|| regex::Regex::new(
        r"(星期|礼拜|周)([一二三四五六日天])").unwrap());
    for m in re_bare.captures_iter(norm) {
        use chrono::Datelike;
        let Some(wd) = m.get(2).and_then(|g| h7_weekday_idx(g.as_str())) else { continue };
        let delta = (today.weekday().num_days_from_monday() as i64 - wd + 7) % 7;
        let d = today - chrono::Duration::days(delta);
        let w = m.get(0).unwrap();
        out.push((w.start(), w.end(), d, d, false));
    }
    out
}

/// H7 规则4 日历期（hindsight 类14）：第N/QN 季度（可带年份）、上/本/下季度、
/// （去年|今年|明年）?上下半年、（去年|今年|明年）?年初/年末/年底（年初/年末口径=
/// 首/末月整月）、（上|本|下月）?月初/中旬/下旬/月底（裸=本月）、上周末
/// （锚定上周一+5/+6，hindsight 同款）。
pub(crate) fn h7_rule_calendar(norm: &str, today: chrono::NaiveDate) -> Vec<H7Cand> {
    use chrono::Datelike;
    static RE_Q: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static RE_QW: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static RE_HALF: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static RE_YEDGE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static RE_MPART: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static RE_WEND: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let mut out = vec![];
    let re_q = RE_Q.get_or_init(|| regex::Regex::new(
        r"(?:(20[0-9]{2})年)?第([一二三四1-4])季度|(?:(20[0-9]{2})年)?[Qq]([1-4])").unwrap());
    for m in re_q.captures_iter(norm) {
        let (y_t, q_t) = if m.get(2).is_some() { (m.get(1), m.get(2)) } else { (m.get(3), m.get(4)) };
        let Some(q) = q_t.and_then(|g| h7_q_idx(g.as_str())) else { continue };
        let y = y_t.map_or(today.year(), |g| g.as_str().parse().unwrap_or(today.year()));
        let (s, e) = h7_quarter_span(y, q);
        let w = m.get(0).unwrap();
        out.push((w.start(), w.end(), s, e, false));
    }
    let re_qw = RE_QW.get_or_init(|| regex::Regex::new(
        r"(上一季度|上个季度|上季度|这个季度|这季度|本季度|下一季度|下个季度|下季度)").unwrap());
    for m in re_qw.find_iter(norm) {
        let off = if m.as_str().starts_with('上') { -1 }
            else if m.as_str().starts_with('下') { 1 } else { 0 };
        let (s, e) = h7_quarter_off(today, off);
        out.push((m.start(), m.end(), s, e, false));
    }
    let re_half = RE_HALF.get_or_init(|| regex::Regex::new(
        r"(去年|今年|明年)?(上半年|下半年)").unwrap());
    for m in re_half.captures_iter(norm) {
        let k = match m.get(1).map(|g| g.as_str()) {
            Some("去年") => -1, Some("明年") => 1, _ => 0,
        };
        let (m1, m2) = if m.get(2).unwrap().as_str() == "上半年" { (1u32, 6u32) } else { (7u32, 12u32) };
        let y = today.year() + k;
        let s = chrono::NaiveDate::from_ymd_opt(y, m1, 1).expect("半年起点合法");
        let w = m.get(0).unwrap();
        out.push((w.start(), w.end(), s, h7_month_end(y, m2).expect("半年终点合法"), false));
    }
    let re_yedge = RE_YEDGE.get_or_init(|| regex::Regex::new(
        r"(去年|今年|明年)?(年初|年末|年底)").unwrap());
    for m in re_yedge.captures_iter(norm) {
        let k = match m.get(1).map(|g| g.as_str()) {
            Some("去年") => -1, Some("明年") => 1, _ => 0,
        };
        let y = today.year() + k;
        let (s, e) = if m.get(2).unwrap().as_str() == "年初" {
            (chrono::NaiveDate::from_ymd_opt(y, 1, 1).expect("年初起点合法"),
             h7_month_end(y, 1).expect("年初终点合法"))
        } else {
            (chrono::NaiveDate::from_ymd_opt(y, 12, 1).expect("年末起点合法"),
             h7_month_end(y, 12).expect("年末终点合法"))
        };
        let w = m.get(0).unwrap();
        out.push((w.start(), w.end(), s, e, false));
    }
    let re_mpart = RE_MPART.get_or_init(|| regex::Regex::new(
        r"(上个月|这个月|本月|上月|下个月|下月|这月)?(月初|中旬|下旬|月底|月末)").unwrap());
    for m in re_mpart.captures_iter(norm) {
        let off = match m.get(1).map(|g| g.as_str()) {
            Some("上个月") | Some("上月") => -1, Some("下个月") | Some("下月") => 1, _ => 0,
        };
        let (y, mo) = month_shift(today, off as i64);
        let end = h7_month_end(y, mo as u32).expect("月末合法");
        let part = m.get(2).unwrap().as_str();
        let sd = match part { "月初" => 1, "中旬" => 11, "下旬" => 21, _ => end.day() };
        let ed = match part { "月初" => 10, "中旬" => 20, "下旬" => end.day(), _ => end.day() };
        let s = chrono::NaiveDate::from_ymd_opt(y, mo as u32, sd).expect("旬起点合法");
        let e = chrono::NaiveDate::from_ymd_opt(y, mo as u32, ed).expect("旬终点合法");
        let w = m.get(0).unwrap();
        out.push((w.start(), w.end(), s, e, false));
    }
    let re_wend = RE_WEND.get_or_init(|| regex::Regex::new(r"上周末").unwrap());
    for m in re_wend.find_iter(norm) {
        let mon = monday(today) - chrono::Duration::days(7);
        out.push((m.start(), m.end(), mon + chrono::Duration::days(5), mon + chrono::Duration::days(6), false));
    }
    out
}

/// H7 规则5 相对周期（hindsight 类15 + 精确日补位）：年/年月/年月日（裸月/月日回退
/// 最近过去）、（上上|上|本/这|下|下下）周区间、（上上|上|本/这|下|下下）月区间、
/// 去年/今年/明年/前年/大前年。子正则按特异性降序收集（同起点靠收集序 tie-break）。
pub(crate) fn h7_rule_relative(norm: &str, today: chrono::NaiveDate) -> Vec<H7Cand> {
    use chrono::Datelike;
    static RE_YMD: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static RE_YM: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static RE_Y: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static RE_MD: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static RE_M: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static RE_CNM: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static RE_WK: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static RE_MON: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static RE_YW: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let mut out = vec![];
    let re_ymd = RE_YMD.get_or_init(|| regex::Regex::new(
        r"(20[0-9]{2})年(\d{1,2})月(\d{1,2})[日号]?").unwrap());
    for m in re_ymd.captures_iter(norm) {
        let d = chrono::NaiveDate::from_ymd_opt(
            m.get(1).unwrap().as_str().parse().unwrap_or(0),
            m.get(2).unwrap().as_str().parse().unwrap_or(0),
            m.get(3).unwrap().as_str().parse().unwrap_or(0));
        if let Some(d) = d {
            let w = m.get(0).unwrap();
            out.push((w.start(), w.end(), d, d, true)); // H7a 绝对锚：年月日形
        }
    }
    let re_ym = RE_YM.get_or_init(|| regex::Regex::new(r"(20[0-9]{2})年(\d{1,2})月").unwrap());
    for m in re_ym.captures_iter(norm) {
        let y: i32 = m.get(1).unwrap().as_str().parse().unwrap_or(0);
        let mo: u32 = m.get(2).unwrap().as_str().parse().unwrap_or(0);
        if let Some(s) = chrono::NaiveDate::from_ymd_opt(y, mo, 1) {
            let w = m.get(0).unwrap();
            out.push((w.start(), w.end(), s, h7_month_end(y, mo).unwrap_or(s), true)); // H7a 绝对锚：年月形
        }
    }
    let re_y = RE_Y.get_or_init(|| regex::Regex::new(r"(20[0-9]{2})年").unwrap());
    for m in re_y.find_iter(norm) {
        if let Ok(y) = m.as_str().get(..4).unwrap_or("").parse::<i32>() {
            let (s, e) = h7_year_span(y);
            out.push((m.start(), m.end(), s, e, true)); // H7a 绝对锚：年形
        }
    }
    let re_md = RE_MD.get_or_init(|| regex::Regex::new(r"(\d{1,2})月(\d{1,2})[日号]?").unwrap());
    for m in re_md.captures_iter(norm) {
        let (mo, d) = (m.get(1).unwrap().as_str().parse().unwrap_or(0),
                       m.get(2).unwrap().as_str().parse().unwrap_or(0));
        if let Some(d) = h7_recent_monthday(today, mo, d) {
            let w = m.get(0).unwrap();
            out.push((w.start(), w.end(), d, d, true)); // H7a 绝对锚：裸月日（锚定最近过去的绝对日期）
        }
    }
    let re_m = RE_M.get_or_init(|| regex::Regex::new(r"(\d{1,2})月").unwrap());
    for m in re_m.find_iter(norm) {
        if let Ok(mo) = m.as_str().get(..m.as_str().len() - '月'.len_utf8()).unwrap_or("").parse::<u32>() {
            // 非法月（0/13..99）→ None 跳过该候选（T1 评审2：不 panic）
            if let Some((s, e)) = h7_recent_month(today, mo) {
                out.push((m.start(), m.end(), s, e, false)); // 裸月=最近过去自然月，相对锚
            }
        }
    }
    let re_cnm = RE_CNM.get_or_init(|| regex::Regex::new(r"([一二三四五六七八九十]{1,2})月").unwrap());
    for m in re_cnm.captures_iter(norm) {
        if let Some(mo) = m.get(1).and_then(|g| h7_cn_month(g.as_str())) {
            // 中文数字月可达 20（二十月）——非法月 None 跳过该候选（T1 评审2：不 panic）
            if let Some((s, e)) = h7_recent_month(today, mo) {
                let w = m.get(0).unwrap();
                out.push((w.start(), w.end(), s, e, false)); // 中文裸月=最近过去自然月，相对锚
            }
        }
    }
    let re_wk = RE_WK.get_or_init(|| regex::Regex::new(
        r"(上上周|上一周|这一周|这周|本周|上周|下周|下下周)").unwrap());
    for m in re_wk.find_iter(norm) {
        let off: i32 = match m.as_str() {
            "上上周" => -2, "下下周" => 2, "上一周" | "上周" => -1,
            "下周" => 1, _ => 0,
        };
        let (s, e) = h7_week_span(today, off);
        out.push((m.start(), m.end(), s, e, false)); // 周区间，相对锚
    }
    let re_mon = RE_MON.get_or_init(|| regex::Regex::new(
        r"(上上个月|上上月|下下个月|下下月|上一个月|下一个月|上个月|下个月|这个月|上月|本月|这月|下月)").unwrap());
    for m in re_mon.find_iter(norm) {
        let off: i32 = match m.as_str() {
            "上上个月" | "上上月" => -2, "下下个月" | "下下月" => 2,
            "上一个月" | "上个月" | "上月" => -1, "下一个月" | "下个月" | "下月" => 1, _ => 0,
        };
        let (s, e) = h7_month_span_off(today, off);
        out.push((m.start(), m.end(), s, e, false)); // 月区间，相对锚
    }
    let re_yw = RE_YW.get_or_init(|| regex::Regex::new(r"(大前年|前年|去年|今年|明年)").unwrap());
    for m in re_yw.find_iter(norm) {
        let k: i32 = match m.as_str() {
            "大前年" => -3, "前年" => -2, "去年" => -1, "明年" => 1, _ => 0,
        };
        let (s, e) = h7_year_span(today.year() + k);
        out.push((m.start(), m.end(), s, e, false)); // 去年/今年等年词，相对锚
    }
    out
}

/// Parsed Chinese time-window match paired with the residual query after removing the matched span.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TimeWindowSpan {
    pub(crate) start: String,
    pub(crate) end: String,
    pub(crate) absolute: bool,
    pub(crate) residual: String,
}

/// 中文时间窗解析主入口——查询 → ISO (start, end, 是否绝对锚)。全部规则不中 →
/// None（车道静默关闭，非错误）。today 注入便于测试与确定性。
/// 有序规则链（hindsight：顺序即优先级）；多候选取最左（同起点靠规则链先后 tie-break）。
/// 第 3 元为 锚型（绝对日期锚 true——仅它可触发窗外惩罚；since 族后缀只改窗终
/// 不改锚型，跟随起点）。
pub(crate) fn parse_chinese_time_window(query: &str, today: chrono::NaiveDate) -> Option<(String, String, bool)> {
    parse_chinese_time_window_span(query, today).map(|s| (s.start, s.end, s.absolute))
}

/// Parse the leftmost valid Chinese time window and also return the query with the matched
/// time-window span stripped so BM25 does not over-weight date boilerplate tokens.
pub(crate) fn parse_chinese_time_window_span(
    query: &str,
    today: chrono::NaiveDate,
) -> Option<TimeWindowSpan> {
    let norm = h7_normalize(query);
    let mut cands: Vec<H7Cand> = vec![];
    for rule in [h7_rule_rolling as fn(&str, chrono::NaiveDate) -> Vec<H7Cand>,
                 h7_rule_offset, h7_rule_fixed, h7_rule_calendar, h7_rule_relative] {
        cands.extend(rule(&norm, today));
    }
    cands.sort_by_key(|c| c.0); // 稳定排序：同起点保持规则链优先序
    for (start, mut end, ws, mut we, absolute) in cands {
        // 前邻守卫：频率词（每/隔）、方位词（附）、长数字串切片（数字前邻）→ 非窗口
        if start > 0 {
            let prev = norm[..start].chars().next_back().unwrap_or(' ');
            if prev == '每' || prev == '隔' || prev == '附' || prev.is_ascii_digit() { continue; }
        }
        // since 族后缀（hindsight 类7）：[起点]以来/至今/迄今 → [起点, 今天]；
        // 裸 至今/截至目前 无起点锚 → 无候选 → None（窗口必须有起点，不造开区间）
        for sw in ["以来", "至今", "迄今"] {
            if norm[end..].starts_with(sw) && ws <= today {
                we = today;
                end += sw.len();
                break;
            }
        }
        // 后继白名单：句尾直接接受；否则后继字符/词须 ∈ 白名单（防词内误切）
        if !h7_follower_ok(&norm, end) { continue; }
        let residual = format!("{} {}", &norm[..start], &norm[end..]);
        return Some(TimeWindowSpan {
            start: fmt_date(ws),
            end: fmt_date(we),
            absolute,
            residual,
        });
    }
    parse_english_time_window_span(&norm, today)
}

fn h7_en_month(s: &str) -> Option<u32> {
    match s.to_ascii_lowercase().as_str() {
        "jan" | "january" => Some(1),
        "feb" | "february" => Some(2),
        "mar" | "march" => Some(3),
        "apr" | "april" => Some(4),
        "may" => Some(5),
        "jun" | "june" => Some(6),
        "jul" | "july" => Some(7),
        "aug" | "august" => Some(8),
        "sep" | "sept" | "september" => Some(9),
        "oct" | "october" => Some(10),
        "nov" | "november" => Some(11),
        "dec" | "december" => Some(12),
        _ => None,
    }
}

fn h7_en_standalone_ymd(norm: &str, start: usize, end: usize) -> bool {
    let prev_ok = start == 0
        || !matches!(
            norm[..start].chars().next_back(),
            Some(c) if c.is_alphanumeric() || c == '_' || c == '-'
        );
    let next_ok = end == norm.len()
        || !matches!(
            norm[end..].chars().next(),
            Some(c) if c.is_alphanumeric() || c == '_' || c == '-'
        );
    prev_ok && next_ok
}

fn parse_english_time_window_span(
    norm: &str,
    today: chrono::NaiveDate,
) -> Option<TimeWindowSpan> {
    static RE_ISO: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static RE_MON_DAY: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static RE_DAY_MON: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static RE_PAST_DAYS: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static RE_REL_FIXED: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();

    let mut cands: Vec<H7Cand> = Vec::new();

    let re_iso = RE_ISO.get_or_init(|| {
        regex::Regex::new(r"\b(\d{4})-(\d{2})-(\d{2})\b").unwrap()
    });
    for m in re_iso.captures_iter(norm) {
        let w = m.get(0).unwrap();
        if !h7_en_standalone_ymd(norm, w.start(), w.end()) {
            continue;
        }
        let (Ok(y), Ok(mo), Ok(d)) = (
            m.get(1).unwrap().as_str().parse::<i32>(),
            m.get(2).unwrap().as_str().parse::<u32>(),
            m.get(3).unwrap().as_str().parse::<u32>(),
        ) else {
            continue;
        };
        if let Some(dt) = chrono::NaiveDate::from_ymd_opt(y, mo, d) {
            cands.push((w.start(), w.end(), dt, dt, true));
        }
    }

    let re_mon_day = RE_MON_DAY.get_or_init(|| {
        regex::Regex::new(
            r"(?i)\b(january|jan|february|feb|march|mar|april|apr|may|june|jun|july|jul|august|aug|september|sept|sep|october|oct|november|nov|december|dec)\s+(\d{1,2})(?:st|nd|rd|th)?(?:\s*,?\s*(\d{4}))?\b",
        )
        .unwrap()
    });
    for m in re_mon_day.captures_iter(norm) {
        let w = m.get(0).unwrap();
        let Some(mo) = m.get(1).and_then(|g| h7_en_month(g.as_str())) else {
            continue;
        };
        let Ok(d) = m.get(2).unwrap().as_str().parse::<u32>() else {
            continue;
        };
        if !(1..=31).contains(&d) {
            continue;
        }
        let dt = if let Some(yg) = m.get(3) {
            let Ok(y) = yg.as_str().parse::<i32>() else {
                continue;
            };
            chrono::NaiveDate::from_ymd_opt(y, mo, d)
        } else {
            h7_recent_monthday(today, mo, d)
        };
        if let Some(dt) = dt {
            cands.push((w.start(), w.end(), dt, dt, true));
        }
    }

    let re_day_mon = RE_DAY_MON.get_or_init(|| {
        regex::Regex::new(
            r"(?i)\b(\d{1,2})(?:st|nd|rd|th)?\s+(january|jan|february|feb|march|mar|april|apr|may|june|jun|july|jul|august|aug|september|sept|sep|october|oct|november|nov|december|dec)(?:\s*,?\s*(\d{4}))?\b",
        )
        .unwrap()
    });
    for m in re_day_mon.captures_iter(norm) {
        let w = m.get(0).unwrap();
        let Ok(d) = m.get(1).unwrap().as_str().parse::<u32>() else {
            continue;
        };
        if !(1..=31).contains(&d) {
            continue;
        }
        let Some(mo) = m.get(2).and_then(|g| h7_en_month(g.as_str())) else {
            continue;
        };
        let dt = if let Some(yg) = m.get(3) {
            let Ok(y) = yg.as_str().parse::<i32>() else {
                continue;
            };
            chrono::NaiveDate::from_ymd_opt(y, mo, d)
        } else {
            h7_recent_monthday(today, mo, d)
        };
        if let Some(dt) = dt {
            cands.push((w.start(), w.end(), dt, dt, true));
        }
    }

    let re_past_days = RE_PAST_DAYS.get_or_init(|| {
        regex::Regex::new(r"(?i)\b(?:past|last)\s+(\d+)\s+days?\b").unwrap()
    });
    for m in re_past_days.captures_iter(norm) {
        let w = m.get(0).unwrap();
        let Ok(n) = m.get(1).unwrap().as_str().parse::<i64>() else {
            continue;
        };
        if !(1..=36500).contains(&n) {
            continue;
        }
        if let Some(s) = today.checked_sub_signed(chrono::Duration::days(n)) {
            cands.push((w.start(), w.end(), s, today, false));
        }
    }

    let re_rel_fixed = RE_REL_FIXED.get_or_init(|| {
        regex::Regex::new(r"(?i)\b(yesterday|today|last\s+week|this\s+week|last\s+month)\b")
            .unwrap()
    });
    for m in re_rel_fixed.find_iter(norm) {
        let low = m
            .as_str()
            .split_whitespace()
            .map(str::to_ascii_lowercase)
            .collect::<Vec<_>>()
            .join(" ");
        let (ws, we) = match low.as_str() {
            "yesterday" => {
                let d = today - chrono::Duration::days(1);
                (d, d)
            }
            "today" => (today, today),
            "last week" => h7_week_span(today, -1),
            "this week" => h7_week_span(today, 0),
            "last month" => h7_month_span_off(today, -1),
            _ => continue,
        };
        cands.push((m.start(), m.end(), ws, we, false));
    }

    cands.sort_by_key(|c| c.0);
    let (start, end, ws, we, absolute) = cands.into_iter().next()?;
    let residual = format!("{} {}", norm[..start].trim_end(), norm[end..].trim_start())
        .trim()
        .to_string();
    Some(TimeWindowSpan {
        start: fmt_date(ws),
        end: fmt_date(we),
        absolute,
        residual,
    })
}

// ── H7 测试：六大类正反矩阵 / 繁简 / 中文数字 / 防误切白名单 / 重叠谓词 / 参数锚 ──
#[cfg(test)]
pub(crate) mod h7_temporal_tests {
    use super::*;

    const T0: &str = "2026-10-05"; // 周一
    fn win(q: &str) -> Option<(String, String)> {
        parse_chinese_time_window(q, chrono::NaiveDate::parse_from_str(T0, "%Y-%m-%d").unwrap())
            .map(|(s, e, _)| (s, e)) // 锚型在既有窗口断言里无关，剥掉保持矩阵原样
    }
    fn win_abs(q: &str) -> Option<(String, String, bool)> {
        parse_chinese_time_window(q, chrono::NaiveDate::parse_from_str(T0, "%Y-%m-%d").unwrap())
    }
    fn span(s: &str, e: &str) -> Option<(String, String)> { Some((s.to_string(), e.to_string())) }

    /// 六大类正例矩阵（每类 ≥3 条；today=周一锚定，期望值逐条手推）
    #[test]
    fn h7_rule_matrix_positive() {
        let cases: &[(&str, Option<(String, String)>)] = &[
            // 固定日词 + 星期组合
            ("今天", span("2026-10-05", "2026-10-05")),
            ("今天下午", span("2026-10-05", "2026-10-05")),
            ("昨天", span("2026-10-04", "2026-10-04")),
            ("前天", span("2026-10-03", "2026-10-03")),
            ("大前天", span("2026-10-02", "2026-10-02")),
            ("明天", span("2026-10-06", "2026-10-06")),
            ("大后天", span("2026-10-08", "2026-10-08")),
            ("昨晚", span("2026-10-04", "2026-10-04")),
            ("上周五", span("2026-10-02", "2026-10-02")),
            ("本周五", span("2026-10-09", "2026-10-09")),
            ("下周一", span("2026-10-12", "2026-10-12")),
            ("上上周三", span("2026-09-23", "2026-09-23")),
            ("上个周五", span("2026-10-02", "2026-10-02")),
            ("下个礼拜三", span("2026-10-14", "2026-10-14")),
            ("周五", span("2026-10-02", "2026-10-02")),
            ("星期三", span("2026-09-30", "2026-09-30")),
            ("礼拜天", span("2026-10-04", "2026-10-04")),
            ("上周五的会议纪要", span("2026-10-02", "2026-10-02")),
            // since 族（[起点, 今天]）
            ("上季度以来的评审", span("2026-07-01", "2026-10-05")),
            ("2026年至今", span("2026-01-01", "2026-10-05")),
            ("去年迄今的复盘", span("2025-01-01", "2026-10-05")),
            ("上季度以来", span("2026-07-01", "2026-10-05")),
            ("过去两周至今的改动", span("2026-09-21", "2026-10-05")),
            ("上周五以来", span("2026-10-02", "2026-10-05")),
            // 滚动窗
            ("过去三天", span("2026-10-02", "2026-10-05")),
            ("过去两周的改动", span("2026-09-21", "2026-10-05")),
            ("过去2周", span("2026-09-21", "2026-10-05")),
            ("近一个月", span("2026-09-05", "2026-10-05")),
            ("这几个月", span("2026-05-05", "2026-10-05")),
            ("过去半年", span("2026-04-05", "2026-10-05")),
            ("最近几周", span("2026-08-31", "2026-10-05")),
            ("过去数月", span("2026-05-05", "2026-10-05")),
            ("三天以内", span("2026-10-02", "2026-10-05")),
            ("两周以内", span("2026-09-21", "2026-10-05")),
            ("三个月内", span("2026-07-05", "2026-10-05")),
            ("未来两周", span("2026-10-05", "2026-10-19")),
            ("未来半年", span("2026-10-05", "2027-04-05")),
            ("接下来三个月", span("2026-10-05", "2027-01-05")),
            ("过去半个月", span("2026-09-20", "2026-10-05")),
            ("过去三个周", span("2026-09-14", "2026-10-05")),
            // 精确偏移
            ("三天前", span("2026-10-02", "2026-10-02")),
            ("3天前", span("2026-10-02", "2026-10-02")),
            ("二十天前", span("2026-09-15", "2026-09-15")),
            ("三个月后", span("2027-01-05", "2027-01-05")),
            ("半年前", span("2026-04-05", "2026-04-05")),
            ("一个半月前", span("2026-08-21", "2026-08-21")),
            ("两年半后", span("2029-04-05", "2029-04-05")),
            ("两周前", span("2026-09-21", "2026-09-21")),
            // 日历期
            ("上季度", span("2026-07-01", "2026-09-30")),
            ("上季度的评审报告", span("2026-07-01", "2026-09-30")),
            ("本季度", span("2026-10-01", "2026-12-31")),
            ("下季度", span("2027-01-01", "2027-03-31")),
            ("第三季度", span("2026-07-01", "2026-09-30")),
            ("第2季度", span("2026-04-01", "2026-06-30")),
            ("2024年第四季度", span("2024-10-01", "2024-12-31")),
            ("2024年Q3", span("2024-07-01", "2024-09-30")),
            ("今年上半年", span("2026-01-01", "2026-06-30")),
            ("下半年", span("2026-07-01", "2026-12-31")),
            ("去年下半年", span("2025-07-01", "2025-12-31")),
            ("年初", span("2026-01-01", "2026-01-31")),
            ("去年年底", span("2025-12-01", "2025-12-31")),
            ("月初", span("2026-10-01", "2026-10-10")),
            ("中旬", span("2026-10-11", "2026-10-20")),
            ("上个月中旬", span("2026-09-11", "2026-09-20")),
            ("上个月下旬", span("2026-09-21", "2026-09-30")),
            ("月底", span("2026-10-31", "2026-10-31")),
            ("上周末", span("2026-10-03", "2026-10-04")),
            // 相对周期
            ("本周", span("2026-10-05", "2026-10-11")),
            ("上周", span("2026-09-28", "2026-10-04")),
            ("上上周", span("2026-09-21", "2026-09-27")),
            ("下周", span("2026-10-12", "2026-10-18")),
            ("本月", span("2026-10-01", "2026-10-31")),
            ("上个月", span("2026-09-01", "2026-09-30")),
            ("上月", span("2026-09-01", "2026-09-30")),
            ("上上月", span("2026-08-01", "2026-08-31")),
            ("上上个月", span("2026-08-01", "2026-08-31")),
            ("下个月", span("2026-11-01", "2026-11-30")),
            ("今年", span("2026-01-01", "2026-12-31")),
            ("去年", span("2025-01-01", "2025-12-31")),
            ("明年", span("2027-01-01", "2027-12-31")),
            ("2026年9月", span("2026-09-01", "2026-09-30")),
            ("9月", span("2026-09-01", "2026-09-30")),
            ("11月", span("2025-11-01", "2025-11-30")),
            ("十月", span("2026-10-01", "2026-10-31")),
            ("十一月", span("2025-11-01", "2025-11-30")),
            ("10月5日", span("2026-10-05", "2026-10-05")),
            ("2026年10月5日", span("2026-10-05", "2026-10-05")),
            ("9月3号", span("2026-09-03", "2026-09-03")),
            ("2026年", span("2026-01-01", "2026-12-31")),
            ("10月份", span("2026-10-01", "2026-10-31")),
            // 防误切正例（后继白名单接受）
            ("上周部署", span("2026-09-28", "2026-10-04")),
            ("上周工作", span("2026-09-28", "2026-10-04")),
            ("本月工单", span("2026-10-01", "2026-10-31")),
            ("上周5个需求", span("2026-09-28", "2026-10-04")),
            // 繁简归一（週/個/兩/後/幾）
            ("過去兩週", span("2026-09-21", "2026-10-05")),
            ("上個季度", span("2026-07-01", "2026-09-30")),
            ("本週", span("2026-10-05", "2026-10-11")),
            ("三天後", span("2026-10-08", "2026-10-08")),
            ("過去幾個月", span("2026-05-05", "2026-10-05")),
        ];
        for (q, want) in cases {
            assert_eq!(win(q), *want, "query: {q}");
        }
    }

    /// 防误切反例矩阵：全部必须 None（车道静默关闭，非错误）
    #[test]
    fn h7_anti_false_cut_matrix() {
        for q in [
            "过去的教训", "在过去", "过去", "过去的", "本周刊", "本月度", "2026年版",
            "每周三", "隔周五", "附近的文档", "三个周期", "一周年", "五周年", "至今",
            "截至目前", "评审报告", "工单100001的评审", "上线部署", "过去2小时",
            "半年报", "本周报", "三个周期内",
        ] {
            assert_eq!(win(q), None, "防误切失败: {q}");
        }
    }

    /// 中文数字：万进制 / 两=2 / 廿卅 / 阿拉伯多位 / 模糊档
    #[test]
    fn h7_zh_number_and_qty() {
        let n = |s: &str| h7_zh_num(s).map(|(v, _)| v);
        assert_eq!(n("十"), Some(10));
        assert_eq!(n("十五"), Some(15));
        assert_eq!(n("二十三"), Some(23));
        assert_eq!(n("两百"), Some(200));
        assert_eq!(n("三千"), Some(3000));
        assert_eq!(n("两万"), Some(20000));
        assert_eq!(n("十万"), Some(100000));
        assert_eq!(n("廿三"), Some(23));
        assert_eq!(n("两"), Some(2));
        assert_eq!(n("俩"), Some(2));
        assert_eq!(n("23"), Some(23));
        assert_eq!(n("评审"), None);
        assert_eq!(h7_qty_f64("几"), Some(5.0));
        assert_eq!(h7_qty_f64("数"), Some(5.0));
        assert_eq!(h7_qty_f64("半"), Some(0.5));
        assert_eq!(h7_qty_f64("两"), Some(2.0));
    }

    /// 窗口重叠谓词：区间相交 / 单边点区间 / 缺失与全空不命中
    #[test]
    fn h7_window_overlap_predicate() {
        let occ = ("2026-09-01".to_string(), "2026-09-30".to_string());
        assert!(h7_window_overlap(Some(&occ), "2026-09-01", "2026-09-30"), "完全重合");
        assert!(h7_window_overlap(Some(&occ), "2026-08-15", "2026-09-15"), "窗口左越");
        assert!(h7_window_overlap(Some(&occ), "2026-09-15", "2026-10-15"), "窗口右越");
        assert!(h7_window_overlap(Some(&occ), "2026-08-01", "2026-10-01"), "窗口包含区间");
        assert!(!h7_window_overlap(Some(&occ), "2026-08-01", "2026-08-31"), "窗口早于区间");
        assert!(!h7_window_overlap(Some(&occ), "2026-10-01", "2026-10-05"), "窗口晚于区间");
        let day = ("2026-10-05".to_string(), "2026-10-05".to_string());
        assert!(h7_window_overlap(Some(&day), "2026-10-05", "2026-10-05"), "单日重合");
        assert!(!h7_window_overlap(Some(&day), "2026-10-04", "2026-10-04"), "单日错开");
        let end_only = ("".to_string(), "2026-09-30".to_string());
        assert!(h7_window_overlap(Some(&end_only), "2026-09-30", "2026-09-30"), "单边=点区间");
        assert!(!h7_window_overlap(Some(&end_only), "2026-10-01", "2026-10-02"));
        assert!(!h7_window_overlap(None, "2026-09-01", "2026-10-01"), "无 occurred 不命中");
        let empty = ("".to_string(), "".to_string());
        assert!(!h7_window_overlap(Some(&empty), "2026-09-01", "2026-10-01"), "全空不命中");
    }

    /// 车道开关与参数白名单：boost=0 且 penalty 关 / 无窗口 / occurred 空映射 → 全部关闭
    /// （缺省逐位不变）；H7a 起 penalty-only（boost=0、p0/p1≠0）也激活车道。
    #[test]
    fn h7_lane_active_and_params() {
        let w = Some(("2026-09-01".into(), "2026-09-30".into(), true));
        assert!(h7_lane_active(0.1, false, &w, 3));
        assert!(!h7_lane_active(0.0, false, &w, 3), "boost=0 且 penalty 关 → 车道必须关闭（缺省逐位不变红线）");
        assert!(h7_lane_active(0.0, true, &w, 3), "H7a penalty-only 也须激活车道");
        assert!(h7_lane_active(0.1, true, &w, 3), "boost+penalty 同开");
        assert!(!h7_lane_active(0.1, true, &None, 3), "无窗口=静默关闭");
        assert!(!h7_lane_active(0.1, true, &w, 0), "occurred 空映射=整段跳过");
        // 参数白名单：temporal_boost 可透传；拼写变体仍被拦截；缺省 0.1
        let p = HybridParams::from_json(&serde_json::json!({"temporal_boost": 0.1})).unwrap();
        assert_eq!(p.temporal_boost, 0.1);
        assert!(HybridParams::from_json(&serde_json::json!({"temporal_boosts": 0.1})).is_err(),
            "拼写变体必须被白名单拦截");
        assert_eq!(HybridParams::default().temporal_boost, 0.1); // 0.6.95 定版（席7 五题鉴别力矩阵：2/5→5/5 严格更优+锚区零回退）
    }

    /// 锚型矩阵：规则5 的 年月日/裸月日/年月/年 四形 → 绝对锚 true；其余全部相对
    /// false（含裸月、周月区间、日历期、滚动/偏移/固定日词、since 族跟随起点）。
    /// 锚区 50 题经此口径结构性零触发。
    #[test]
    fn h7a_anchor_type_matrix() {
        let abs = |q: &str| win_abs(q).map(|(_, _, a)| a);
        // 绝对形（≥4 例）：年月日 / 裸月日 / 年月 / 年
        assert_eq!(abs("2026年10月5日的会议"), Some(true), "年月日形");
        assert_eq!(abs("9月8日的评审报告"), Some(true), "裸月日形（锚定最近过去的绝对日期）");
        assert_eq!(abs("2026年9月"), Some(true), "年月形");
        assert_eq!(abs("2025年"), Some(true), "年形");
        assert_eq!(abs("2月9日 100002 提交修复了什么问题？"), Some(true), "工单题面月日形");
        // since 族跟随起点：起点是绝对锚 → 仍绝对
        assert_eq!(abs("2026年至今"), Some(true), "since 跟随起点（年形）");
        assert_eq!(abs("9月8日以来的评审"), Some(true), "since 跟随起点（月日形）");
        // 相对形（≥6 例）：滚动窗 / 精确偏移 / 固定日词 / 日历期 / 周·月区间·年词 / 裸月
        assert_eq!(abs("过去两周的改动"), Some(false), "滚动窗");
        assert_eq!(abs("三天前"), Some(false), "精确偏移");
        assert_eq!(abs("昨天"), Some(false), "固定日词");
        assert_eq!(abs("上季度的评审报告"), Some(false), "日历期");
        assert_eq!(abs("上周"), Some(false), "周区间");
        assert_eq!(abs("上个月"), Some(false), "月区间");
        assert_eq!(abs("去年"), Some(false), "年词（相对）");
        assert_eq!(abs("9月"), Some(false), "裸月=最近过去自然月，相对锚");
        assert_eq!(abs("十月"), Some(false), "中文裸月，相对锚");
        assert_eq!(abs("上周五以来"), Some(false), "since 跟随起点（相对起点仍相对）");
        assert_eq!(abs("2024年第四季度"), Some(false), "日历期带显式年份仍是相对（日历期类）");
        // 窗口本身不变（锚型是增量信息，非改窗）
        assert_eq!(win("9月8日的评审报告"), span("2026-09-08", "2026-09-08"));
    }

    /// H7a 距离函数边界：相交=0 / 窗前窗后近端天差 / 贴窗 1 天 / 单边点区间同口径 /
    /// occurred 缺失与全空 → None（豁免口）
    #[test]
    fn h7a_window_distance_bounds() {
        let occ = ("2026-08-26".to_string(), "2026-08-26".to_string());
        // dist=0：相交/重合/跨界
        assert_eq!(h7_window_distance(Some(&occ), "2026-08-26", "2026-08-26"), Some(0), "单日重合");
        assert_eq!(h7_window_distance(Some(&occ), "2026-08-20", "2026-09-05"), Some(0), "窗含区间");
        // 区间在窗前：dist = ws − hi（PG 题 decoy 口径：08-26 → 窗 09-08 = 13 天）
        assert_eq!(h7_window_distance(Some(&occ), "2026-09-08", "2026-09-08"), Some(13));
        // 区间在窗后：dist = lo − we（对称近端）
        assert_eq!(h7_window_distance(Some(&occ), "2026-08-01", "2026-08-13"), Some(13));
        // 贴窗：不重叠但仅隔 1 天
        assert_eq!(h7_window_distance(Some(&occ), "2026-08-27", "2026-08-27"), Some(1));
        // 跨月/跨年边界
        let ny = ("2027-01-02".to_string(), "2027-01-02".to_string());
        assert_eq!(h7_window_distance(Some(&ny), "2026-12-30", "2026-12-31"), Some(2), "跨年天差");
        // 区间跨窗一端（半相交）=0
        let wide = ("2026-09-01".to_string(), "2026-09-30".to_string());
        assert_eq!(h7_window_distance(Some(&wide), "2026-09-25", "2026-10-05"), Some(0), "半相交");
        // 单边缺失按点区间（与 h7_window_overlap 同口径）
        let end_only = ("".to_string(), "2026-08-26".to_string());
        assert_eq!(h7_window_distance(Some(&end_only), "2026-09-08", "2026-09-08"), Some(13), "单边=点区间");
        // occurred 缺失/全空 → None（豁免：调用点 if-let 跳过=不罚）
        assert_eq!(h7_window_distance(None, "2026-09-01", "2026-09-30"), None, "无 occurred 不罚");
        let empty = ("".to_string(), "".to_string());
        assert_eq!(h7_window_distance(Some(&empty), "2026-09-01", "2026-09-30"), None, "全空不罚");
    }

    /// H7a 惩罚公式四点边界：dist=0 / 贴窗(dist=1) / dist=D 满档 / 超 D 封顶；
    /// span=0 防御；p0=p1=0 恒 1.0（缺省零行为红线）
    #[test]
    fn h7a_penalty_factor_four_points() {
        let (p0, p1, d) = (0.10f64, 0.20f64, 30u32);
        let f = |dist: u32| h7_penalty_factor(p0, p1, d, dist);
        // dist=0（与窗相交，实际走 boost 分支；公式点=纯平抖档）
        assert!((f(0) - 0.9).abs() < 1e-12, "dist=0 → (1−p0)");
        // 贴窗 dist=1：0.9×(1−0.2/30)=0.9×0.99333…
        assert!((f(1) - 0.9 * (1.0 - 0.2 / 30.0)).abs() < 1e-12, "贴窗=梯度最浅档");
        // dist=D：梯度满档 0.9×(1−0.2)=0.72
        assert!((f(30) - 0.72).abs() < 1e-12, "dist=D 满档");
        // 超 D：min 钳 1，封顶同 D 档（S8 的 d=196+ session dump 不再加深）
        assert!((f(31) - 0.72).abs() < 1e-12, "dist=D+1 封顶");
        assert!((f(196) - 0.72).abs() < 1e-12, "远距封顶");
        // span=0 防御：按 1 处理 → dist≥1 即满档
        assert!((h7_penalty_factor(p0, p1, 0, 1) - 0.72).abs() < 1e-12, "span=0 防御档");
        // 纯平抖对照（p1=0）：任意 dist 同因子
        assert!((h7_penalty_factor(0.10, 0.0, 30, 13) - 0.9).abs() < 1e-12, "p1=0 纯平抖");
        // 纯梯度对照（p0=0）
        assert!((h7_penalty_factor(0.0, 0.20, 30, 13) - (1.0 - 0.2 * 13.0 / 30.0)).abs() < 1e-12);
    }

    /// H7a 缺省零行为 + 豁免：三参 0 时惩罚因子恒 1.0（逐位与现实现一致）；occurred
    /// 缺失 → distance None → 调用点不乘（豁免）；三参白名单透传与拼写拦截。
    #[test]
    fn h7a_zero_default_and_exemption() {
        // 缺省零行为：p0=p1=0 → 因子逐位 1.0（f64 x×1.0 恒等 x），且 h7_penalty_on=false
        // 时 else-if 整段跳过——三参 0 的 Default 即现行行为
        for dist in [0u32, 1, 7, 13, 30, 31, 400] {
            assert_eq!(h7_penalty_factor(0.0, 0.0, 30, dist), 1.0, "缺省零行为 dist={dist}");
        }
        let dp = HybridParams::default();
        assert_eq!((dp.temporal_penalty_base, dp.temporal_penalty_grad, dp.temporal_penalty_span),
            (0.0, 0.0, 30), "H7a 落地锚：0/0/30（非零定版须冻结网格双门槛证据）");
        assert!(!(dp.temporal_penalty_base != 0.0 || dp.temporal_penalty_grad != 0.0),
            "缺省 penalty 车道关闭（与 boost-only 判定逐位一致）");
        // 豁免：occurred 缺失/全空 → distance None（调用点 if-let 跳过=不罚）
        assert_eq!(h7_window_distance(None, "2026-09-08", "2026-09-08"), None);
        // 白名单：三参可透传；拼写变体拦截；span 非整数拒绝
        let v = HybridParams::from_json(&serde_json::json!({
            "temporal_penalty_base": 0.1, "temporal_penalty_grad": 0.2, "temporal_penalty_span": 14
        })).unwrap();
        assert_eq!((v.temporal_penalty_base, v.temporal_penalty_grad, v.temporal_penalty_span),
            (0.1, 0.2, 14));
        assert!(HybridParams::from_json(&serde_json::json!({"temporal_penalty_bases": 0.1})).is_err(),
            "拼写变体必须被白名单拦截");
        assert!(HybridParams::from_json(&serde_json::json!({"temporal_penalty_span": 14.5})).is_err(),
            "span 必须是非负整数");
        // 强分豁免缺省 0=关（纯 ）；白名单可透传
        assert_eq!(dp.temporal_penalty_exempt_k, 0, "H7b 落地锚：exempt_k 缺省 0=无豁免");
        assert_eq!(HybridParams::from_json(&serde_json::json!({"temporal_penalty_exempt_k": 3}))
            .unwrap().temporal_penalty_exempt_k, 3);
    }

    /// 强分豁免阈值——k=0/罚关 → None；第 k 大语义；池小于 k → 最小值兜底；
    /// 并列同分全豁免由调用点 `>= thr` 判定承接（此处只锚阈值本体）。
    #[test]
    fn h7b_exempt_threshold_semantics() {
        let row = |fin: f64| (1i64, 0.0, Vec::<(&'static str, f64)>::new(), 0.0, fin);
        let pool = [row(0.9), row(0.5), row(0.7), row(0.7), row(0.1)];
        // k=0 或罚关 → None（无豁免=纯 ）
        assert_eq!(h7_exempt_threshold(&pool, 0, true), None);
        assert_eq!(h7_exempt_threshold(&pool, 3, false), None);
        // 第 k 大：k=3 → 降序 [0.9,0.7,0.7,0.5,0.1] 第 3 = 0.7（并列豁免面更大是调用点语义）
        assert_eq!(h7_exempt_threshold(&pool, 3, true), Some(0.7));
        assert_eq!(h7_exempt_threshold(&pool, 1, true), Some(0.9), "k=1 只豁免最高分");
        // 池行数 < k → 最小值兜底（全池豁免上限）
        assert_eq!(h7_exempt_threshold(&pool, 9, true), Some(0.1));
        // 空池 → None（k≥1 无第 k 大）
        assert_eq!(h7_exempt_threshold(&[], 1, true), None);
    }

    /// 后继白名单：句尾/助词/词表接受；词内嵌入（刊/版）拒绝
    #[test]
    fn h7_follower_whitelist() {
        let s = "上周部署";
        assert!(h7_follower_ok(s, s.len()), "句尾直接接受");
        assert!(h7_follower_ok("上季度的评审报告", 9), "的 在单字表");
        assert!(h7_follower_ok("上周部署的改动", 6), "部署 在词表");
        assert!(h7_follower_ok("昨天晚上", 6), "晚上 在词表");
        assert!(!h7_follower_ok("本周刊物", 6), "刊 不在白名单");
        assert!(!h7_follower_ok("2026年版", 7), "版 不在白名单");
        assert!(!h7_follower_ok("本月度", 6), "度 不在白名单");
    }

    /// since 族边界：裸 至今/截至目前 无起点 → None；正常起点锚 → [起点, 今天]
    #[test]
    fn h7_since_family_bounds() {
        assert_eq!(win("至今"), None, "裸至今无起点锚 → None");
        assert_eq!(win("截至目前"), None);
        assert_eq!(win("迄今"), None);
        assert_eq!(win("2026年10月至今"), span("2026-10-01", "2026-10-05"));
    }

    /// 最左优先：两个时间表达并存时取最左（「本周刊和上周的评审」须落到上周）
    #[test]
    fn h7_leftmost_candidate_wins() {
        assert_eq!(win("本周刊和上周的评审"), span("2026-09-28", "2026-10-04"),
            "本周刊被白名单拒绝后须回落到同规则下一候选");
        assert_eq!(win("上季度的评审和上周的复盘"), span("2026-07-01", "2026-09-30"),
            "最左的上季度胜出");
    }

    /// 非法月份不 panic——RE_M 数字月（0/13/99）与中文数字月（二十=20）均
    /// 可达非法月，from_ymd_opt None 不得 expect panic（检索路径每查询必经）：
    /// 函数面 None 跳过；入口面含非法月的整句安全且不误产窗口、合法裸月不受影响。
    /// h7_month_end 本体即 Option 无 expect，其调用方（month_shift/季度/日历期）月值
    /// 恒 1..=12，无同型风险。
    #[test]
    fn h7_invalid_month_no_panic() {
        let today = chrono::NaiveDate::parse_from_str(T0, "%Y-%m-%d").unwrap();
        // 函数面：非法月 → None（Option 模式，仿 h7_recent_monthday）；合法月行为不变
        assert_eq!(h7_recent_month(today, 0), None, "0 月非法");
        assert_eq!(h7_recent_month(today, 13), None, "13 月非法");
        assert_eq!(h7_recent_month(today, 20), None, "中文数字月可达 20，非法");
        assert_eq!(h7_recent_month(today, 99), None, "数字月上限 99 亦非法");
        let d = |s: &str| chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap();
        assert_eq!(h7_recent_month(today, 10), Some((d("2026-10-01"), d("2026-10-31"))), "本月合法");
        assert_eq!(h7_recent_month(today, 11), Some((d("2025-11-01"), d("2025-11-30"))), "未来月→去年同月");
        // 入口面：非法月整句不 panic、不误产窗口；有效裸月仍正常解析
        assert_eq!(win("0月的报告"), None);
        assert_eq!(win("13月的报告"), None);
        assert_eq!(win("二十月的报告"), None);
        assert_eq!(win("9月"), span("2026-09-01", "2026-09-30"));
    }

    #[test]
    fn h7_query_preposition_followers() {
        assert_eq!(
            win("9月29日关于「mq-project review」的记录要点是什么？"),
            span("2026-09-29", "2026-09-29"),
            "关于 must be accepted as a valid H7 follower"
        );
        assert_eq!(
            win("10月1日有关部署变更的说明"),
            span("2026-10-01", "2026-10-01"),
            "有关 must be accepted as a valid H7 follower"
        );
        assert_eq!(
            win("9月30日针对超时问题的复盘"),
            span("2026-09-30", "2026-09-30"),
            "针对 must be accepted as a valid H7 follower"
        );
    }

    #[test]
    fn parse_chinese_time_window_span_returns_residual_query() {
        let today = chrono::NaiveDate::parse_from_str(T0, "%Y-%m-%d").unwrap();
        let got = parse_chinese_time_window_span(
            "9月9日关于「demo-project hotel_supply_rate_config」的review记录要点是什么？",
            today,
        )
        .expect("should parse 9月9日");
        assert_eq!(got.start, "2026-09-09");
        assert_eq!(got.end, "2026-09-09");
        assert!(got.absolute, "裸月日 should be absolute anchor");
        assert!(!got.residual.contains("9月9日"), "residual query should strip matched span: {}", got.residual);
        assert!(got.residual.contains("hotel_supply_rate_config"));
    }

    #[test]
    fn english_temporal_absolute_and_relative_windows() {
        let d = |s: &str| chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap();
        let t0 = d("2026-10-05"); // Monday

        // YYYY-MM-DD standalone
        let iso = parse_chinese_time_window_span("Check 2026-09-15 incident", t0).unwrap();
        assert_eq!((iso.start.as_str(), iso.end.as_str(), iso.absolute), ("2026-09-15", "2026-09-15", true));
        assert_eq!(iso.residual, "Check incident");
        assert_eq!(parse_chinese_time_window("log-2026-09-15-v2", t0), None);

        // Month-day & day-month variants (all 12 months, case-insensitive)
        let cases = [
            ("Oct 30", "2025-10-30"),
            ("october 30", "2025-10-30"),
            ("Oct 30, 2026", "2026-10-30"),
            ("30 Oct", "2025-10-30"),
            ("30 October 2026", "2026-10-30"),
            ("JAN 5", "2026-01-05"),
            ("15 february 2026", "2026-02-15"),
            ("Mar 3", "2026-03-03"),
            ("April 4", "2026-04-04"),
            ("May 1", "2026-05-01"),
            ("June 6", "2026-06-06"),
            ("7 Jul", "2026-07-07"),
            ("Aug 8", "2026-08-08"),
            ("September 9", "2026-09-09"),
            ("Nov 11, 2025", "2025-11-11"),
            ("25 December 2025", "2025-12-25"),
        ];
        for (q, want) in cases {
            let got = parse_chinese_time_window(q, t0).unwrap_or_else(|| panic!("failed on {q}"));
            assert_eq!(got, (want.to_string(), want.to_string(), true), "query: {q}");
        }

        // Year wraparound: Oct 30 when today is 2027-01-02 -> 2026-10-30
        assert_eq!(
            parse_chinese_time_window("What happened on Oct 30 about mq-project?", d("2027-01-02")),
            Some(("2026-10-30".to_string(), "2026-10-30".to_string(), true))
        );

        // Leap years
        assert_eq!(
            parse_chinese_time_window("Feb 29, 2024", t0),
            Some(("2024-02-29".to_string(), "2024-02-29".to_string(), true))
        );
        assert_eq!(parse_chinese_time_window("Feb 29, 2025", t0), None);

        // False-positive guards
        for q in ["may fail", "march forward", "May 32", "Oct 300"] {
            assert_eq!(parse_chinese_time_window(q, t0), None, "false positive on {q}");
        }

        // Relative windows
        assert_eq!(
            parse_chinese_time_window("YESTERDAY", t0),
            Some(("2026-10-04".to_string(), "2026-10-04".to_string(), false))
        );
        assert_eq!(
            parse_chinese_time_window("Today", t0),
            Some(("2026-10-05".to_string(), "2026-10-05".to_string(), false))
        );
        assert_eq!(
            parse_chinese_time_window("last week", t0),
            Some(("2026-09-28".to_string(), "2026-10-04".to_string(), false))
        );
        assert_eq!(
            parse_chinese_time_window("THIS WEEK", t0),
            Some(("2026-10-05".to_string(), "2026-10-11".to_string(), false))
        );
        assert_eq!(
            parse_chinese_time_window("last month", t0),
            Some(("2026-09-01".to_string(), "2026-09-30".to_string(), false))
        );
        assert_eq!(
            parse_chinese_time_window("past 7 days", t0),
            Some(("2026-09-28".to_string(), "2026-10-05".to_string(), false))
        );
        assert_eq!(
            parse_chinese_time_window("Last 14 Days", t0),
            Some(("2026-09-21".to_string(), "2026-10-05".to_string(), false))
        );

        // Residual stripping
        let res = parse_chinese_time_window_span("What happened on Oct 30 about mq-project?", t0).unwrap();
        assert!(!res.residual.contains("Oct 30"), "residual: {}", res.residual);
        assert!(res.residual.contains("mq-project"), "residual: {}", res.residual);
    }
}

