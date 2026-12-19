// ═══ 结构重构 自 kernel 单体按横幅分区搬移（保持原有行为）═══
// 模块：ingest
// 去 `use crate:*;` 过渡 glob，显式导入真实引用项（依赖：根/alias/auth/conn/
// kg/obs/queue/retrieval/util 九处）；遗留 axum 预导入本模块零使用，直接清退。
// 仅被 #[test] 函数体引用的项（test 体在非 test 编译下被剥离，不计入 unused 判定）
// 在 w3/h4/h6 测试模块内就地 use，避免文件头清单在 cargo check 下报 unused import
use crate::{Connection, Path, gguf_path};
use crate::alias::{alias_bridge_enabled, alias_rebuild_native};
use crate::auth::audit;
use crate::conn::{chunks_ensure_occurred_columns, data_file, kernel_db};
use crate::kg::entities_rebuild;
use crate::log::log_event;
use crate::obs::{Embedder, embed_batch_shared, shared_embedder_ensure, vec_to_blob};
use crate::queue::{corpus_inbox_dir, file_content_sig, file_legacy_sig, inbox_md_files, ingest_inbox_native, kg_init_schema};
use crate::retrieval::{MRL_DIM, kg_resident_mark_reload, parse_frontmatter, profile_for, refresh_pagerank, resident_notify_file, vec_to_i8_blob_prefix};
use crate::util::{now_utc, qr_noise, row_ok};


// ── ：inbox 文档空间归属解析（纯函数，默认 default；缺省保持历史行行为不变）──
pub(crate) fn ingest_doc_space(meta: &std::collections::HashMap<String, String>) -> String {
    meta.get("space")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("default")
        .to_string()
}

// ── 时间锚定（12 规则直译；(?![（]) 用环视等价实现：替换函数里跳过已注解） ──

pub(crate) fn fmt_date(d: chrono::NaiveDate) -> String { d.format("%Y-%m-%d").to_string() }
pub(crate) fn monday(d: chrono::NaiveDate) -> chrono::NaiveDate {
    use chrono::Datelike;
    let wd = d.weekday().num_days_from_monday();
    d - chrono::Duration::days(wd as i64)
}
pub(crate) fn parse_doc_date(s: &str) -> Option<chrono::NaiveDate> {
    // 旧实现为前缀正则：允许 2026-9-2 / 2026.09.02 / 尾部多余字符；缺月日补 1
    let re = regex::Regex::new(r"^(\d{4})(?:[-/.](\d{1,2}))?(?:[-/.](\d{1,2}))?").unwrap();
    let c = re.captures(s.trim())?;
    chrono::NaiveDate::from_ymd_opt(
        c[1].parse().ok()?,
        c.get(2).and_then(|m| m.as_str().parse().ok()).unwrap_or(1),
        c.get(3).and_then(|m| m.as_str().parse().ok()).unwrap_or(1),
    )
}
/// 中文数量词（timeanchor._num 直译）：一~十单字、十X/X十/X十Y、阿拉伯数字
pub(crate) fn cn_num(s: &str) -> i64 {
    if let Ok(n) = s.parse::<i64>() { return n; }
    let cn = |c: &str, dflt: i64| match c {
        "一" => 1, "二" | "两" => 2, "三" => 3, "四" => 4, "五" => 5,
        "六" => 6, "七" => 7, "八" => 8, "九" => 9, "十" => 10, _ => dflt,
    };
    if s.chars().count() == 1 { return cn(s, 1); }
    if let Some(rest) = s.strip_prefix('十') {
        return 10 + if rest.is_empty() { 0 } else { cn(rest, 0) };
    }
    if let Some(head) = s.strip_suffix('十') {
        return cn(head, 1) * 10;
    }
    if let Some(pos) = s.find('十') {
        let (a, b) = (&s[..pos], &s[pos + '十'.len_utf8()..]);
        return cn(a, 1) * 10 + cn(b, 0);
    }
    1
}
pub(crate) const CN_NUM: &str = "(?:\\d+|[一二两三四五六七八九十]{1,2})";

/// 锚定：相对时间 → 「原文（绝对时间）」。已带（ 的跳过（负向环视等价）。
pub(crate) fn anchor_body(body: &str, date_str: &str) -> String {
    use chrono::Datelike;
    let Some(d) = parse_doc_date(date_str) else { return body.to_string() };
    let mut t = body.to_string();
    let not_anchored = |cap_next: char| cap_next != '（';

    // 周几组合（先于裸周匹配）
    let re_wd = regex::Regex::new(
        r"(上上|上|本|这|下|下下)周([一二三四五六日天末])").unwrap();
    let wd_map: std::collections::HashMap<&str, i64> = [
        ("一",0),("二",1),("三",2),("四",3),("五",4),("六",5),("日",6),("天",6),("末",5)]
        .into_iter().collect();
    t = re_wd.replace_all(&t, |c: &regex::Captures| {
        let whole = c.get(0).unwrap().as_str();
        let end = whole.len();
        let after = t[c.get(0).unwrap().end()..].chars().next().unwrap_or(' ');
        if !not_anchored(after) { return whole.to_string(); }
        let _ = end;
        let prefix = &c[1];
        let wd = wd_map[&c[2]];
        let off = match prefix { "上上" => -2, "上" => -1, "本" | "这" => 0, "下" => 1, _ => 2 };
        let base = monday(d);
        format!("{whole}（{}）", fmt_date(base + chrono::Duration::days(7 * off + wd)))
    }).to_string();

    // 裸周（前瞻 (?![一二三四五六日天末（])：跟周几的交给上面的组合规则）
    let re_week = regex::Regex::new(r"(上周|上一周|本周|这周|这一周|下周|下一周)").unwrap();
    t = re_week.replace_all(&t, |c: &regex::Captures| {
        let whole = c.get(0).unwrap().as_str();
        let after = t[c.get(0).unwrap().end()..].chars().next().unwrap_or(' ');
        if after == '（' || "一二三四五六日天末".contains(after) { return whole.to_string(); }
        let off = if whole.starts_with('上') { -1 } else if whole.starts_with('下') { 1 } else { 0 };
        use chrono::Datelike;
        let mon = monday(d) + chrono::Duration::days(7 * off);
        let end = mon + chrono::Duration::days(6);
        let tail = if end.year() == mon.year() { end.format("%m-%d").to_string() } else { fmt_date(end) };
        format!("{whole}（{}~{tail}）", fmt_date(mon))
    }).to_string();

    // 天级
    let re_day = regex::Regex::new(r"(大前天|前天|昨天|今天|明天|后天)").unwrap();
    t = re_day.replace_all(&t, |c: &regex::Captures| {
        let whole = c.get(0).unwrap().as_str();
        let after = t[c.get(0).unwrap().end()..].chars().next().unwrap_or(' ');
        if !not_anchored(after) { return whole.to_string(); }
        let off = match whole { "大前天" => -3, "前天" => -2, "昨天" => -1, "今天" => 0, "明天" => 1, _ => 2 };
        format!("{whole}（{}）", fmt_date(d + chrono::Duration::days(off)))
    }).to_string();

    // 月
    let re_month = regex::Regex::new(
        r"(上个月|上一月|上月|本月|这个月|当月|下个月|下一月|下月)").unwrap();
    t = re_month.replace_all(&t, |c: &regex::Captures| {
        let whole = c.get(0).unwrap().as_str();
        let after = t[c.get(0).unwrap().end()..].chars().next().unwrap_or(' ');
        if !not_anchored(after) { return whole.to_string(); }
        let k = if whole.starts_with('上') { -1 } else if whole.starts_with('下') { 1 } else { 0 };
        let (y, mo) = month_shift(d, k);
        format!("{whole}（{y}-{mo:02}）")
    }).to_string();

    // 季度
    let re_q = regex::Regex::new(r"(上季度|上一季度|上季|本季度|这季度|当季度|下季度|下一季度)").unwrap();
    t = re_q.replace_all(&t, |c: &regex::Captures| {
        let whole = c.get(0).unwrap().as_str();
        let after = t[c.get(0).unwrap().end()..].chars().next().unwrap_or(' ');
        if !not_anchored(after) { return whole.to_string(); }
        let q = (d.month0() / 3) as i64 + 1;
        let (y, q) = if whole.starts_with('上') {
            if q == 1 { (d.year() - 1, 4) } else { (d.year(), q - 1) }
        } else if whole.starts_with('下') {
            if q == 4 { (d.year() + 1, 1) } else { (d.year(), q + 1) }
        } else { (d.year(), q) };
        format!("{whole}（{y}-Q{q}）")
    }).to_string();

    // 年
    let re_y = regex::Regex::new(r"(去年|今年|明年)").unwrap();
    t = re_y.replace_all(&t, |c: &regex::Captures| {
        let whole = c.get(0).unwrap().as_str();
        let after = t[c.get(0).unwrap().end()..].chars().next().unwrap_or(' ');
        if !not_anchored(after) { return whole.to_string(); }
        let k = if whole == "去年" { -1 } else if whole == "明年" { 1 } else { 0 };
        format!("{whole}（{}）", d.year() + k)
    }).to_string();

    // 最近N月/周/天、N天/周/月前
    // 最近N月/周/天（闭包借用问题 → 逐条展开）
    t = recent_n(&t, d, "月", 30, false);
    t = recent_n(&t, d, "周", 7, false);
    t = recent_n(&t, d, "天", 1, true);

    for (unit, days) in [("天", 1i64), ("周", 7i64)] {
        let re = regex::Regex::new(&format!(r"({CN_NUM}){unit}前")).unwrap();
        t = re.replace_all(&t, |c: &regex::Captures| {
            let whole = c.get(0).unwrap().as_str();
            let after = t[c.get(0).unwrap().end()..].chars().next().unwrap_or(' ');
            if !not_anchored(after) { return whole.to_string(); }
            format!("{whole}（{}）", fmt_date(d - chrono::Duration::days(days * cn_num(&c[1]))))
        }).to_string();
    }
    let re_ma = regex::Regex::new(&format!(r"({CN_NUM})个?月前")).unwrap();
    t = re_ma.replace_all(&t, |c: &regex::Captures| {
        let whole = c.get(0).unwrap().as_str();
        let after = t[c.get(0).unwrap().end()..].chars().next().unwrap_or(' ');
        if !not_anchored(after) { return whole.to_string(); }
        let (y, mo) = month_shift(d, -cn_num(&c[1]));
        format!("{whole}（{y}-{mo:02}）")
    }).to_string();
    t
}


pub(crate) fn recent_n(t: &str, d: chrono::NaiveDate, unit: &str, days: i64, until_today: bool) -> String {
    let re = regex::Regex::new(&format!(r"(?:最近|近)({CN_NUM})个?{unit}")).unwrap();
    re.replace_all(t, |c: &regex::Captures| {
        let whole = c.get(0).unwrap().as_str();
        let n = cn_num(&c[1]);
        let end = if until_today { d } else { d - chrono::Duration::days(1) };
        let start = d - chrono::Duration::days(days * n - if until_today { 1 } else { 0 });
        format!("{whole}（{}~{}）", fmt_date(start), fmt_date(end))
    }).to_string()
}

pub(crate) fn month_shift(d: chrono::NaiveDate, k: i64) -> (i32, i32) {
    use chrono::Datelike;
    let total = d.year() as i64 * 12 + (d.month() as i64 - 1) + k;
    ((total.div_euclid(12)) as i32, (total.rem_euclid(12) + 1) as i32)
}

// ═══ H5 入库脱敏（redact 段）════════════════════════════════════════════════
// 把「结论不输出密钥」红线从出口约束前移到入库约束——文本进分块管道前
// 对全文 redact 一次，密钥替换为 [REDACTED:label]（占位保留原文位置、仍可检索）；
// 审计只存 label+指纹预览+来源文件名，绝不存原文。不回扫存量。
//
// 边界教训（hindsight）：旧实现用 (?<![A-Za-z0-9_]) 做 ASCII 边界，防 Unicode
// 词边界把中文当词字符致「凭证为sk_test_」漏检；rust regex 无 lookaround，以捕获
// 组 (^|[^A-Za-z0-9_]) 等价实现，替换时回填前导字符。行首无需 (?m)：^ 匹配文本
// 起点，跨行时前一字符是 '\n' 恰属 [^A-Za-z0-9_]，两条路都覆盖。

/// 一次命中：label + 指纹预览（审计仅此二者加来源文件名，绝不存原文）
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RedactionHit {
    pub(crate) label: String,
    pub(crate) preview: String,
}

/// 指纹预览三档：len<6 全遮 *****；6..=15 首尾各 2；>15 首尾各 4（如 sk-a…AAAA）。
/// 按字符切——连接串密码可能含多字节字符，不能按字节下标切。
pub(crate) fn redact_fingerprint(secret: &str) -> String {
    let chars: Vec<char> = secret.chars().collect();
    let n = chars.len();
    if n < 6 {
        "*****".to_string()
    } else if n <= 15 {
        format!("{}…{}",
            chars[..2].iter().collect::<String>(),
            chars[n - 2..].iter().collect::<String>())
    } else {
        format!("{}…{}",
            chars[..4].iter().collect::<String>(),
            chars[n - 4..].iter().collect::<String>())
    }
}

/// 替换形态：Boundary=保留 ASCII 边界前导字符+占位（lookaround 缺位的捕获组等价）；
/// Whole=整段替换（PEM 块/slack webhook URL，整体即凭证）；SchemeKeep=保留连接串
/// scheme、凭证段（user:pass）整体遮蔽——host 保留是实现决定：审计/排障需定位
/// 哪个库泄漏，凭证部分 [REDACTED:db_conn] 全遮。
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum RedactMode { Boundary, Whole, SchemeKeep }

pub(crate) struct RedactRule {
    pub(crate) label: &'static str,
    pub(crate) mode: RedactMode,
    /// 指纹取哪个捕获组（0=整个匹配）
    pub(crate) secret_group: usize,
    pub(crate) re: regex::Regex,
}

/// 规则集（顺序敏感：sk-ant-/sk-proj- 必须先于裸 sk-——裸规则字符类含连字符会把
/// sk-ant-xxx 贪婪吞掉、label 记错）。OnceLock 常驻，19 条 regex 只编译一次。
pub(crate) fn redact_rules() -> &'static Vec<RedactRule> {
    static RULES: std::sync::OnceLock<Vec<RedactRule>> = std::sync::OnceLock::new();
    RULES.get_or_init(|| {
        let b = r"(^|[^A-Za-z0-9_])"; // ASCII 边界前导：文本起点或非 [A-Za-z0-9_]（见段首教训）
        let specs: Vec<(&'static str, RedactMode, usize, String)> = vec![
            // ── AI keys ──
            ("anthropic_key", RedactMode::Boundary, 2, format!("{b}(sk-ant-[0-9A-Za-z_-]{{20,}})")),
            ("openai_key",    RedactMode::Boundary, 2, format!("{b}(sk-proj-[0-9A-Za-z_-]{{48,}})")),
            ("openai_key",    RedactMode::Boundary, 2, format!("{b}(sk-[0-9A-Za-z_-]{{20,}})")),
            ("google_key",    RedactMode::Boundary, 2, format!("{b}(AIza[0-9A-Za-z_-]{{35}})")),
            ("groq_key",      RedactMode::Boundary, 2, format!("{b}(gsk_[0-9A-Za-z]{{20,}})")),
            ("xai_key",       RedactMode::Boundary, 2, format!("{b}(xai-[0-9A-Za-z]{{40}})")),
            ("hf_token",      RedactMode::Boundary, 2, format!("{b}(hf_[0-9A-Za-z]{{30,}})")),
            // ── 源码/CI ──
            ("github_token",  RedactMode::Boundary, 2, format!("{b}(gh[pousr]_[0-9A-Za-z]{{36}})")),
            ("gitlab_token",  RedactMode::Boundary, 2, format!("{b}(glpat-[0-9A-Za-z_-]{{20,}})")),
            ("npm_token",     RedactMode::Boundary, 2, format!("{b}(npm_[0-9A-Za-z]{{30,}})")),
            // ── Stripe 凭据（stripe 的 sk_/rk_ 下划线族放裸 sk- 连字符族之后也无冲突，仍就近成组）──
            ("stripe_key",    RedactMode::Boundary, 2, format!("{b}(sk_(?:live|test)_[0-9a-zA-Z]{{20,}})")),
            ("stripe_key",    RedactMode::Boundary, 2, format!("{b}(rk_(?:live|test)_[0-9a-zA-Z]{{20,}})")),
            // ── 通讯 ──
            ("slack_token",   RedactMode::Boundary, 2, format!("{b}(xox[abprs]-[0-9A-Za-z-]{{10,}})")),
            ("slack_webhook", RedactMode::Whole, 1, r"(https://hooks\.slack\.com/services/[0-9A-Za-z_/+.-]+)".to_string()),
            ("telegram_bot",  RedactMode::Boundary, 2, format!("{b}([0-9]{{8,10}}:[0-9A-Za-z_-]{{35}})")),
            ("sendgrid_key",  RedactMode::Boundary, 2, format!(r#"{b}(SG\.[0-9A-Za-z_-]{{20,}}\.[0-9A-Za-z_-]{{40,}})"#)),
            // ── DB 连接串：仅吃 scheme 到 @ 的凭证段，host 之后原样保留 ──
            ("db_conn",       RedactMode::SchemeKeep, 0, r"((?:postgres(?:ql)?|mysql|mongodb(?:\+srv)?)://)[^\s:@]+:[^\s@]+@".to_string()),
            // ── 私钥/JWT ──
            ("pem_private_key", RedactMode::Whole, 1, r"(?s)(-----BEGIN [A-Z ]*PRIVATE KEY-----.*?-----END [A-Z ]*PRIVATE KEY-----)".to_string()),
            ("jwt",           RedactMode::Boundary, 2, format!(r#"{b}(eyJ[0-9A-Za-z_-]+\.[0-9A-Za-z_-]+\.[0-9A-Za-z_-]+)"#)),
        ];
        specs.into_iter().map(|(label, mode, secret_group, pat)| RedactRule {
            label, mode, secret_group,
            re: regex::Regex::new(&pat)
                .unwrap_or_else(|e| panic!("redact 规则 {label} 编译失败: {e}")),
        }).collect()
    })
}

/// 全文脱敏：依序跑 19 条规则（顺序即优先级），命中替换为 [REDACTED:label] 并收集
/// 命中清单（label+指纹预览）。规则间以「替换后的文本」继续喂下一条——同一处文本
/// 被多条规则命中时先到先得，替换产物 [REDACTED:label] 不含任何特征前缀，不会被
/// 后续规则二次改写。
pub(crate) fn redact_secrets(text: &str) -> (String, Vec<RedactionHit>) {
    let mut hits: Vec<RedactionHit> = Vec::new();
    let mut out = text.to_string();
    for rule in redact_rules() {
        let mut local: Vec<RedactionHit> = Vec::new();
        let (label, mode, sg) = (rule.label, rule.mode, rule.secret_group);
        let replaced = rule.re.replace_all(&out, |caps: &regex::Captures| {
            let secret = if sg == 0 {
                caps.get(0).map(|m| m.as_str()).unwrap_or_default()
            } else {
                caps.get(sg).map(|m| m.as_str()).unwrap_or_default()
            };
            local.push(RedactionHit {
                label: label.to_string(),
                preview: redact_fingerprint(secret),
            });
            match mode {
                RedactMode::Boundary => {
                    let lead = caps.get(1).map(|m| m.as_str()).unwrap_or("");
                    format!("{lead}[REDACTED:{label}]")
                }
                RedactMode::Whole => format!("[REDACTED:{label}]"),
                RedactMode::SchemeKeep => {
                    let scheme = caps.get(1).map(|m| m.as_str()).unwrap_or("");
                    format!("{scheme}[REDACTED:{label}]@")
                }
            }
        });
        if !local.is_empty() {
            hits.extend(local);
            out = replaced.into_owned();
        }
    }
    (out, hits)
}

/// 特征前缀预筛：任何规则的固定特征子串都不存在（且无 telegram 的「8+ 位数字紧跟
/// 冒号」形态）时直接短路——无命中文档不跑 19 条 regex、字节零变化。telegram token
/// 无固定前缀，用单次 O(n) 手写扫描代替 regex 预筛（仍是廉价判断）。
pub(crate) fn redact_fast_gate(text: &str) -> bool {
    const NEEDLES: &[&str] = &[
        "sk-", "sk_live", "sk_test", "rk_live", "rk_test", // sk- 覆盖 sk-ant-/sk-proj-/裸 sk-；sk_/rk_ 下划线族单列
        "AIza", "gsk_", "xai-", "hf_",
        "ghp_", "gho_", "ghu_", "ghs_", "ghr_",
        "glpat-", "npm_", "xox",
        "hooks.slack.com", "eyJ", "-----BEGIN",
        "postgres://", "postgresql://", "mysql://", "mongodb://", "mongodb+srv://",
    ];
    if NEEDLES.iter().any(|n| text.contains(n)) { return true; }
    let mut run = 0usize;
    for &c in text.as_bytes() {
        if c.is_ascii_digit() { run += 1; } else {
            if run >= 8 && c == b':' { return true; }
            run = 0;
        }
    }
    false
}

/// 入库脱敏统一入口（挂点用）：未命中 → Cow:Borrowed 原文零拷贝（字节完全不变，
/// 零审计零日志）；命中 → 脱敏 + log_event("warn","redact")（次数+label 清单，无
/// 原文）+ redaction_log 审计。写库/日志失败静默降级——脱敏结果照常入库，审计缺失
/// 绝不阻断主流程。
pub(crate) fn redact_for_ingest<'a>(text: &'a str, source: &str) -> std::borrow::Cow<'a, str> {
    if !redact_fast_gate(text) { return std::borrow::Cow::Borrowed(text); }
    let (out, hits) = redact_secrets(text);
    if hits.is_empty() { return std::borrow::Cow::Borrowed(text); } // 预筛误报兜底
    let labels = hits.iter().map(|h| h.label.as_str()).collect::<Vec<_>>().join(",");
    log_event("warn", "redact",
        &format!("入库脱敏 {} 处 source={source} labels={labels}", hits.len()));
    redaction_audit_write(source, &hits);
    std::borrow::Cow::Owned(out)
}

/// redaction_log 审计表（跟随 kernel.db 建表惯例：命中时幂等建表 + 静默降级，同
/// ingest_errors 的管道内建表先例）。只存 label+指纹预览+来源文件名+命中数（每文档
/// 一行聚合），绝不存原文。
pub(crate) fn redaction_audit_write(source: &str, hits: &[RedactionHit]) {
    let Ok(conn) = Connection::open(kernel_db()) else { return; };
    if let Err(e) = conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS redaction_log(
           id INTEGER PRIMARY KEY AUTOINCREMENT,
           ts TEXT NOT NULL,
           source TEXT NOT NULL,
           labels TEXT NOT NULL,
           previews TEXT NOT NULL,
           hits INTEGER NOT NULL);") {
        log_event("warn", "redact", &format!("redaction_log 建表失败: {e}"));
        return;
    }
    let labels = hits.iter().map(|h| h.label.as_str()).collect::<Vec<_>>().join(",");
    let previews = hits.iter().map(|h| h.preview.as_str()).collect::<Vec<_>>().join("|");
    let _ = conn.execute(
        "INSERT INTO redaction_log(ts,source,labels,previews,hits) VALUES(datetime('now'),?,?,?,?)",
        rusqlite::params![source, labels, previews, hits.len() as i64])
        .inspect_err(|e| log_event("warn", "redact", &format!("redaction_log 写入失败: {e}")));
}

// ── 单测：入库脱敏（密钥全用构造假串；纯函数直测，不连真实 DB/网络）──
#[cfg(test)]
pub(crate) mod h5_redact_tests {
    use super::*;

    // 中文邻接命中：hindsight 教训主用例——「凭证为」的「为」是非 ASCII，必须命中
    #[test]
    fn h5_redact_cjk_boundary_hit() {
        let text = "凭证为sk-ant-aaaaaaaaaaaaaaaaaaaaaaaa结束";
        let (out, hits) = redact_secrets(text);
        assert!(out.contains("凭证为[REDACTED:anthropic_key]结束"), "前导汉字须保留: {out}");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].label, "anthropic_key");
    }

    // ASCII 边界不误伤：task-management 里 sk- 前是字母 a（更长标识符的一部分），不得命中
    #[test]
    fn h5_redact_no_false_positive_inner_ascii() {
        for text in ["task-management", "凭证为task-management", "risk-management"] {
            let (out, hits) = redact_secrets(text);
            assert!(hits.is_empty(), "{text} 不应命中");
            assert_eq!(out, text);
        }
    }

    // 顺序敏感：sk-ant- 必须先于裸 sk- 规则，label 不得被 openai_key 抢记
    #[test]
    fn h5_redact_rule_order_sk_ant_before_bare_sk() {
        let ant = "sk-ant-aaaaaaaaaaaaaaaaaaaaaaaaaa";
        // 泄漏门友好：字面量拆开构造（kernel include_str 自嵌源码，key 形态字面量会撞发布门扫描）
        let bare = format!("sk-{}", "1234567890123456789012");
        let text = format!("k1 {ant} k2 {bare}");
        let (out, hits) = redact_secrets(&text);
        assert!(out.contains("[REDACTED:anthropic_key]"), "{out}");
        assert!(out.contains("[REDACTED:openai_key]"), "{out}");
        assert!(!out.contains(ant) && !out.contains(bare.as_str()), "两种 key 均须消失: {out}");
        let labels: Vec<&str> = hits.iter().map(|h| h.label.as_str()).collect();
        assert_eq!(labels.iter().filter(|l| **l == "anthropic_key").count(), 1,
            "sk-ant- 只能记 anthropic_key 一次: {labels:?}");
    }

    // PEM 块整块替换：BEGIN 到 END 的多行内容整体消失
    #[test]
    fn h5_redact_pem_block_whole() {
        let text = concat!("前置说明\n-----BEGIN RSA ", "PRIVATE KEY-----\nexample-line-1\nsensitiveline\n-----END RSA PRIVATE KEY-----\n后置说明");
        let (out, hits) = redact_secrets(text);
        assert!(out.contains("前置说明") && out.contains("后置说明"), "块外文本保留: {out}");
        assert!(out.contains("[REDACTED:pem_private_key]"), "{out}");
        assert!(!out.contains("example-line-1") && !out.contains("sensitiveline"),
            "块内行必须整体消失: {out}");
        assert_eq!(hits[0].label, "pem_private_key");
    }

    // JWT 三段式
    #[test]
    fn h5_redact_jwt_three_segments() {
        let jwt = "eyJexample.payload.signature";
        let (out, hits) = redact_secrets(&format!("token={jwt};"));
        assert!(out.contains("token=[REDACTED:jwt];"), "{out}");
        assert_eq!(hits[0].label, "jwt");
    }

    // 连接串：仅凭证段替换，scheme 与 host 保留（实现决定：host 留便于审计定位哪个库泄漏）
    #[test]
    fn h5_redact_db_conn_keeps_host() {
        let (out, hits) = redact_secrets("postgres://alice:s3cretpw@db.example.com:5432/appdb");
        assert_eq!(out, "postgres://[REDACTED:db_conn]@db.example.com:5432/appdb");
        assert_eq!(hits[0].label, "db_conn");
        let (out, _) = redact_secrets("mongodb+srv://bob:pw123@cluster.example.com/db");
        assert!(out.starts_with("mongodb+srv://[REDACTED:db_conn]@cluster.example.com"), "{out}");
        assert!(!out.contains("pw123"));
    }

    // telegram bot token（\d{8,10}:35 位）——无固定前缀，依赖 O(n) 预筛扫描进入慢路径
    #[test]
    fn h5_redact_telegram_bot() {
        let token = format!("bot 1234567890:{} 结束", format!("AAH7V{}", "x".repeat(30))); // 冒号后恰 35 位（真实 token 口径）
        let (out, hits) = redact_secrets(&token);
        assert!(out.contains("[REDACTED:telegram_bot]"), "{out}");
        assert_eq!(hits[0].label, "telegram_bot");
    }

    // slack webhook 与 sendgrid（URL/点分段形态）
    #[test]
    fn h5_redact_slack_webhook_and_sendgrid() {
        let path = ["T00000000", "B00000000", "aaaaaaaaaaaaaaaaaaaaaaaa"].join("/");
        let (out, hits) = redact_secrets(&format!("通知 https://hooks.slack.com/services/{path} 已发"));
        assert!(out.contains("[REDACTED:slack_webhook]"), "{out}");
        assert_eq!(hits[0].label, "slack_webhook");
        let sg = "SG.abcdefghijklmnopqrst.abcdefghijklmnopqrstuvwxyz0123456789abcd";
        let (out, hits) = redact_secrets(&format!("key {sg} end"));
        assert!(out.contains("[REDACTED:sendgrid_key]"), "{out}");
        assert_eq!(hits[0].label, "sendgrid_key");
    }

    // 行首与文本开头的边界锚：无前导字符时 ^ 分支/换行前导均须命中
    #[test]
    fn h5_redact_line_start_and_text_start() {
        let token = "sk-ant-bbbbbbbbbbbbbbbbbbbb";
        let (out, _) = redact_secrets(token); // 文本最开头（^ 分支）
        assert_eq!(out, "[REDACTED:anthropic_key]");
        let (out, _) = redact_secrets(&format!("标题行\n{token}\n结尾")); // 行首（前导是 \n）
        assert!(out.contains("\n[REDACTED:anthropic_key]\n"), "{out}");
    }

    // 指纹预览三档：<6 全遮；6-15 首尾各 2；>15 首尾各 4
    #[test]
    fn h5_redact_fingerprint_tiers() {
        assert_eq!(redact_fingerprint("abcde"), "*****");
        assert_eq!(redact_fingerprint("abcdefghij"), "ab…ij");
        let k = format!("sk-{}", "abcdefghijklmnopqrst");
        assert_eq!(redact_fingerprint(&k), "sk-a…qrst");
    }

    // 无命中快速路径：Cow:Borrowed 原文零拷贝（指针相同）、字节完全不变
    #[test]
    fn h5_redact_fast_path_borrowed_bytes_unchanged() {
        let text = "普通中文文档 task-management 没有任何凭证。";
        match redact_for_ingest(text, "unit.md") {
            std::borrow::Cow::Borrowed(b) =>
                assert!(std::ptr::eq(b.as_ptr(), text.as_ptr()), "必须零拷贝借用原文"),
            _ => panic!("无命中必须走 Borrowed 快速路径"),
        }
    }

    // 预筛误报兜底：含 "sk-" 字面但非凭证（task-management）→ 原文返回、零审计
    #[test]
    fn h5_redact_gate_false_positive_returns_original() {
        let text = "凭证为task-management";
        assert_eq!(redact_for_ingest(text, "unit.md"), text);
    }

    // 审计指纹绝不泄漏完整原文（够长假串断言预览遮蔽性）
    #[test]
    fn h5_redact_preview_never_leaks_full_secret() {
        // M9 指纹把全部源码 include_bytes! 进内核二进制——字面量合成密钥会
        // 原样入 binary 触发泄漏门（合成串也拦：防御纵深，binary 里不该有任何 key 形态
        // 连续串）。改运行期拼装：源面无 sk-…16+ 连续匹配，运行期仍是 60+ 字符真形态。
        let secret = format!("sk-{}{}{}", "proj-", "abcdefghij",
            "klmnopqrstuvwxyz0123456789abcdefghijklmnop");
        let (_, hits) = redact_secrets(&format!("k={secret}"));
        assert_eq!(hits.len(), 1);
        assert!(!hits[0].preview.contains(secret.as_str()), "预览不得包含完整密钥");
        assert!(hits[0].preview.contains('…'), "长密钥预览须有省略号: {}", hits[0].preview);
    }
}

/// Markdown 切块（旧版实现 直译）：按 #{1,4} 标题分节（携带标题路径），节内滑窗。
/// 入库脱敏挂点——文本进分块管道前对全文 redact 一次；manual 文档/会话 md/
/// corpus 灌库/native 灌库四个入口全收口到这里，审计来源即 source 文件名。
pub(crate) fn chunk_markdown(body: &str, source: &str, dtype: &str) -> Vec<(String, String)> {
    // 无命中走预筛快速路径（Cow:Borrowed 原文零拷贝，字节零变化）
    let body = redact_for_ingest(body, source);
    let (size, overlap) = profile_for(dtype);
    let mut sections: Vec<(Vec<String>, String)> = vec![];
    let mut path: Vec<String> = vec![];
    let mut buf: Vec<&str> = vec![];
    let re_h = regex::Regex::new(r"^(#{1,4})\s+(.*)$").unwrap();
    let flush = |path: &mut Vec<String>, buf: &mut Vec<&str>, sections: &mut Vec<(Vec<String>, String)>| {
        let t = buf.join("\n").trim().to_string();
        if !t.is_empty() {
            sections.push((path.clone(), t));
        }
        buf.clear();
    };
    for line in body.lines() {
        if let Some(h) = re_h.captures(line) {
            flush(&mut path, &mut buf, &mut sections);
            let level = h[1].chars().count();
            let title = h[2].trim().to_string();
            path.truncate(level - 1);
            path.push(title);
        } else {
            buf.push(line);
        }
    }
    flush(&mut path, &mut buf, &mut sections);

    let step = size - overlap;
    let mut out = vec![];
    for (sec_path, sec_text) in sections {
        let chars: Vec<char> = sec_text.chars().collect();
        if chars.len() <= size {
            out.push((sec_path.join(" > "), sec_text.clone()));
            continue;
        }
        let mut i = 0usize;
        while i < chars.len() {
            let seg: String = chars[i..(i + size).min(chars.len())].iter().collect();
            if !seg.trim().is_empty() {
                out.push((sec_path.join(" > "), seg));
            }
            if i + size >= chars.len() { break; }
            i += step;
        }
    }
    out
}

/// （WeKnora 吸收 ）：分块嵌入面包屑。向量召回只看分块文本本身，同名概念在
/// 不同文档/章节无法消歧——嵌入输入带「文件名 > 章节」前缀提升向量语境，**入库
/// text 列保持原文本纯净**（显示/原文检索不受污染）。面包屑口径：
/// `{文件名去 .md 后缀} > {section 按 > 切分取末段（最深层标题），超 40 字符截断}`；
/// section 空 → 仅文件名。只影响新入库分块，存量向量不重算（新旧向量共存：同库
/// 同模型仅输入差面包屑，冻结评测口径不变）。
pub(crate) fn chunk_breadcrumb(file: &str, section: &str) -> String {
    let stem = file.strip_suffix(".md").unwrap_or(file);
    let last = section.rsplit('>').next().unwrap_or("").trim();
    if last.is_empty() { return stem.to_string(); }
    let last: String = last.chars().take(40).collect();
    format!("{stem} > {last}")
}

/// 按分块清单装配嵌入输入（`面包屑\n{正文}`），与 pieces 逐条对齐（顺序/条数
/// 不变，调用方 zip 写库不受影响）。入库 text 列仍用 pieces 原文本——INSERT 不经
/// 过本函数（嵌入与存储的接缝分离点）。
pub(crate) fn embed_input_with_breadcrumb(file: &str, pieces: &[(String, String)]) -> Vec<String> {
    pieces.iter()
        .map(|(section, text)| format!("{}\n{text}", chunk_breadcrumb(file, section)))
        .collect()
}

/// R3-①（P1 假成功）：ingest 统计结构——files/chunks/failed 三计数随 Result 返回，
/// 调用方（/api/ingest、CLI）据此如实回报；目录不存在/模型缺失走 Err。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct IngestStat {
    pub(crate) files: usize,
    pub(crate) chunks: usize,
    pub(crate) failed: usize,
}

/// R3-① 兼容壳：bootstrap.rs real_main 匹配臂（`"ingest" => ingest(...)`，臂类型须与
/// 其余 臂统一）与 api_mem.rs ingest_api 旧语句位调用均在此处 4 文件边界之外，
/// 不能随签名改动——ingest 名字保留返回 （行为等价：同实现、stdout 契约不变），
/// 统计/Err 语义经 ingest_with_stat 承载（lib.rs ingest_api 遮蔽版消费）。
/// ingest 主入口：目录内 .md 新文件（ 内容 sha256 签名单层账，幂等；
/// 存量 mtime:len 旧账回退比对+补账迁移）
/// S1-A：每文件事务化——DELETE 旧块+INSERT 新块+账本同事务提交，
/// 任一步失败整体回滚（旧索引块保留可检索，绝不半解析）；失败落 ingest_errors
/// （sources 面显示 error 态，重解析成功自动清除）。
/// R3-①（P1 假成功）：返回 Result<IngestStat,String>——旧实现 void + 尾行打印
/// JSON，HTTP 调用方（api ingest_api）拿不到统计只能无条件回 {"ok":true}（目录
/// 不存在/模型缺失时亦然，假成功）。stdout 逐行打印保留（bootstrap st-kernel
/// 直跑路径的输出契约不变）。
/// R3-① 缺省目录收口："inbox" 哨兵（bootstrap/ingest_api 双侧缺省值）旧按进程
/// CWD 解析（serve 下多为 desktop/inbox → 假报目录不存在），收口到队列侧同源
/// corpus_inbox_dir（ST_HOME 兄弟目录 corpus/inbox）；显式绝对/其他相对路径
/// 不收口。
pub(crate) fn ingest(dir: String) -> Result<IngestStat, String> {
    let resolved: std::path::PathBuf = if dir.is_empty() || dir == "inbox" {
        corpus_inbox_dir()
    } else {
        std::path::PathBuf::from(&dir)
    };
    let dir_disp = resolved.to_string_lossy().to_string();
    let inbox = &resolved;
    if !inbox.exists() {
        println!("{{\"error\":\"目录不存在: {dir_disp}\"}}");
        return Err(format!("目录不存在: {dir_disp}"));
    }
    // 无模型守卫——Embedder:load 缺 gguf 直接 assert panic（CLI 进程异常退出），
    // 入口显式查模型存在性，缺失输出 JSON 错误返回（serve 侧端点均有同款 gguf 守卫先例）
    if !Path::new(&gguf_path()).exists() {
        println!("{{\"error\":\"本地检索模型缺失，请先在 App 设置页下载模型: {}\"}}", gguf_path());
        return Err(format!("本地检索模型缺失，请先在 App 设置页下载模型: {}", gguf_path()));
    }
    let mut conn = Connection::open(&kernel_db()).expect("kernel.db");
    conn.execute_batch(
        // 补 origin 列对齐内核建表 DDL（queue.rs ingest_inbox_native_jid
        // / reprocess 同款）。此前 CLI 全新库路径建出的窄表缺 origin，而下方 INSERT 显式写
        // origin='desktop' → 全新库上 CLI 直跑每文件必失败（no such column: origin）；
        // 仅 CLI 全新库可触发（serve 路径由 init_empty_storage 建全列表）。
        // 随迁 space_id 列对齐 conn.rs v5 生产 DDL——
        // 下方换血 DELETE 带 space_id 谓词，自举窄表缺列会在全新库上 no such column。
        "CREATE TABLE IF NOT EXISTS chunks(
           id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT,
           text TEXT, vector BLOB, vector_i8 BLOB, origin TEXT NOT NULL DEFAULT 'python',
           space_id TEXT NOT NULL DEFAULT 'default');
         CREATE TABLE IF NOT EXISTS ingest_ledger(
           file TEXT PRIMARY KEY, sig TEXT, updated_at TEXT);
         CREATE TABLE IF NOT EXISTS ingest_errors(
           file TEXT PRIMARY KEY, error TEXT NOT NULL, ts TEXT NOT NULL);").unwrap();
    chunks_ensure_occurred_columns(&conn); // H6：自举建表随迁 occurred 双列+部分索引（幂等）
    // 零产出审计表（CLI 直跑不经 main 初始化，随自举建表）
    conn.execute_batch("CREATE TABLE IF NOT EXISTS ingest_anomalies(\
           id INTEGER PRIMARY KEY AUTOINCREMENT, time TEXT, source TEXT, path TEXT,\
           reason TEXT, stage TEXT, resolved_at TEXT NOT NULL DEFAULT '');").unwrap();
    let mut emb = Embedder::load().map_err(|e| {
        // 坏 gguf 优雅退出（上方存在性守卫只挡缺失；原 load panic
        // 炸整个 CLI/队列 ingest），与头部目录检查同款 JSON 错误惯例
        println!("{{\"error\":\"{e}\"}}");
        e
    })?;
    let mut files = 0usize;
    let mut chunks = 0usize;
    let mut failed = 0usize;
    for f in std::fs::read_dir(inbox).unwrap().flatten() {
        let p = f.path();
        if p.extension().map(|e| e != "md").unwrap_or(true) { continue; }
        let name = p.file_name().unwrap().to_string_lossy().to_string();
        let Ok(md) = std::fs::metadata(&p) else { continue };
        // sig 从 mtime:len 改内容 sha256 前 16 位——触碰 mtime/重导不再触发全量重嵌
        let sig = file_content_sig(&p).or_else(|| file_legacy_sig(&p)).unwrap_or_default();
        // S1-A 空文件守卫（同 ingest_inbox_native）：0 字节防换血清索引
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
        // 零重嵌跨过格式切换（否则升级首扫会全量重嵌一次）
        if let Some(old_sig) = known.as_deref() {
            if file_legacy_sig(&p).as_deref() == Some(old_sig) {
                conn.execute("INSERT OR REPLACE INTO ingest_ledger VALUES(?,?,datetime('now'))",
                    rusqlite::params![name, sig]).inspect_err(|er| log_event("warn", "db-write", &er.to_string())).ok();
                continue;
            }
        }
        // 每文件封闭处理：读文/分词/嵌入/换血全在此，Err 或 panic 都不落半态
        let md_len = md.len(); // H4：零产出断言取样（源字节数，闭包外取）
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<usize, String> {
            let text = std::fs::read_to_string(&p).map_err(|e| format!("读取失败: {e}"))?;
            let (meta, body) = parse_frontmatter(&text);
            let dtype = meta.get("type").cloned().unwrap_or_else(|| detect_type(&name));
            let doc_space = ingest_doc_space(&meta);
            // H6 双时间轴：文档级有效时间提取一次（frontmatter date > 正文落款；补录文书
            // 的正文事件日期由此生效），全 chunk 继承；提取不到留 NULL 不猜
            let (h6_os, h6_oe) = extract_occurred_from_doc(&meta, &body);
            // date 兜底收口：frontmatter date > 文件名 ISO
            // 前缀（严格解析）> occurred 证据日期 > 空串；旧 take(10) 盲截文件名片段
            // 曾致无效日期，根扫描/重灌两处共用 ingest_doc_date 同口径
            let date = ingest_doc_date(&name, &meta, &h6_os, &h6_oe);
            let anchored = anchor_body(&body, &date);
            let pieces = chunk_markdown(&anchored, &name, &dtype);
            // 嵌入输入带面包屑前缀（text 列仍存下方 INSERT 的原文本 seg）
            let texts = embed_input_with_breadcrumb(&name, &pieces);
            let vecs = emb.embed(&texts);
            let piece_n = pieces.len(); // H4：零产出断言取样（分块产出数）
            let tx = conn.transaction().map_err(|e| e.to_string())?;
            // + ：按文档 frontmatter space（缺省 default）换血——
            // 既保 跨空间同名共存隔离，又防止非 default 空间文档被重扫拖回 default。
            tx.execute("DELETE FROM chunks WHERE file=? AND space_id=?",
                rusqlite::params![name, doc_space]).map_err(|e| e.to_string())?;
            let mut n = 0usize;
            // 同文件同文本只入一份——zcode 会话 md 是追加式快照，同一条消息
            // 可重复出现几十遍，忠实入库即冗余
            let mut seen_text: std::collections::HashSet<String> = std::collections::HashSet::new();
            for ((section, seg), v) in pieces.into_iter().zip(vecs) {
                if !seen_text.insert(seg.clone()) { continue; }
                tx.execute(
                    "INSERT INTO chunks(file,section,type,date,occurred_start,occurred_end,text,vector,vector_i8,origin,space_id) VALUES(?,?,?,?,?,?,?,?,?, 'desktop', ?)",
                    rusqlite::params![name, section, dtype, date, occ_opt(&h6_os), occ_opt(&h6_oe),
                        seg, vec_to_blob(&v), vec_to_i8_blob_prefix(&v, MRL_DIM), doc_space],
                ).map_err(|e| e.to_string())?;
                n += 1;
            }
            tx.execute("INSERT OR REPLACE INTO ingest_ledger VALUES(?,?,datetime('now'))",
                        rusqlite::params![name, sig]).map_err(|e| e.to_string())?;
            tx.commit().map_err(|e| e.to_string())?;
            resident_notify_file(&conn, &name); // T2.3/F2：常驻快照后台重装通知（提交后；立即返回）
            // 零产出断言——可见正文非空却产出零块=解析/分块/写库吞文（「存进去了但查不到」
            // 的静默失败形态），告警+审计；纯 frontmatter/纯标题文件本就无可索引正文，合法零不告警
            if n == 0 {
                if let Some(stage) = ingest_zero_stage(md_len, &anchored, piece_n) {
                    ingest_anomaly_record(&conn, "cli", &name,
                        &format!("原文 {} 字节（可见正文非空）但产出 0 块", md_len), stage);
                }
            }
            Ok(n)
        }));
        match outcome {
            Ok(Ok(n)) => {
                let _ = conn.execute("DELETE FROM ingest_errors WHERE file=?", [&name]);
                files += 1;
                chunks += n;
                println!("[ingest] ✓ {name}（{n} 块）");
            }
            Ok(Err(e)) => {
                failed += 1;
                let _ = conn.execute(
                    "INSERT OR REPLACE INTO ingest_errors VALUES(?,?,datetime('now'))",
                    rusqlite::params![name, e]).inspect_err(|er| log_event("warn", "db-write", &er.to_string()));
                println!("[ingest] ✗ {name}: {e}（旧索引块保留）");
            }
            Err(_) => {
                failed += 1;
                let _ = conn.execute(
                    "INSERT OR REPLACE INTO ingest_errors VALUES(?,?,datetime('now'))",
                    rusqlite::params![name, "处理线程 panic（已回滚，旧索引块保留）"])
                    .inspect_err(|er| log_event("warn", "db-write", &er.to_string()));
                println!("[ingest] ✗ {name}: panic（旧索引块保留）");
            }
        }
    }
    println!("{{\"ok\":true,\"files\":{files},\"chunks\":{chunks},\"failed\":{failed}}}");
    Ok(IngestStat { files, chunks, failed })
}

pub(crate) fn detect_type(name: &str) -> String {
    let n = name.to_lowercase();
    for t in ["review", "retro", "rule", "weekly", "session", "design", "meeting", "crystal"] {
        if n.contains(t) { return t.into(); }
    }
    "default".into()
}

// ════ H6 双时间轴：occurred 有效时间（事件时间 ≠ 摄入时间） ════
// 票号 （hindsight 调研）：团队知识大量事后补录（回顾：常晚于事故一周）——只用
// 摄入时间做新鲜度会把补录文书误当最近事件。落地：chunks.occurred_start/occurred_end
// （ISO8601 可空）+ 新鲜度有效时间 COALESCE(occurred_start, date, occurred_end)。
// 提取不到 → NULL 不猜（宁可空不可错）；occurred 全空=纯 date，与旧公式逐位一致
// （锚区零漂移的结构保证）。测试见 h6_dual_timeline_tests。

/// 空串→NULL（occurred 列语义：NULL=未提取到，不写空串占位）
pub(crate) fn occ_opt(s: &str) -> Option<String> {
    if s.is_empty() { None } else { Some(s.to_string()) }
}

/// 月末日（年月粒度补全当月首/末；12 月跨年）
pub(crate) fn h6_month_end(y: i32, m: u32) -> Option<chrono::NaiveDate> {
    let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
    chrono::NaiveDate::from_ymd_opt(ny, nm, 1)?.pred_opt()
}

/// 日粒度日期 token → ISO 日串。支持 / 2026.10.05 / 2026/10/5 /
/// 2026年10月5日；越界（13 月/40 日/年份须 2000-2099）→ None：宁可空不可错。
pub(crate) fn h6_day_iso(tok: &str) -> Option<String> {
    let (y, m, d) = if let Some(i) = tok.find('年') {
        let rest = &tok[i + '年'.len_utf8()..];
        let j = rest.find('月')?;
        (tok[..i].parse().ok()?, rest[..j].parse().ok()?,
         rest[j + '月'.len_utf8()..].trim_end_matches('日').parse().ok()?)
    } else {
        let sep = tok.chars().find(|c| !c.is_ascii_digit())?;
        let mut it = tok.split(sep);
        let (a, b, c) = (it.next()?, it.next()?, it.next()?);
        if it.next().is_some() { return None; }
        (a.parse().ok()?, b.parse().ok()?, c.parse().ok()?)
    };
    if !(2000..2100).contains(&y) { return None; }
    Some(chrono::NaiveDate::from_ymd_opt(y, m, d)?.format("%Y-%m-%d").to_string())
}

/// 月粒度 token → 当月首/末 ISO 串。支持 2026年10月 / 2026-10（须非日粒度前缀）。
pub(crate) fn h6_month_span(tok: &str) -> Option<(String, String)> {
    let (y, m) = if let Some(i) = tok.find('年') {
        let rest = &tok[i + '年'.len_utf8()..];
        let j = rest.find('月')?;
        (tok[..i].parse().ok()?, rest[..j].parse().ok()?)
    } else {
        let sep = tok.chars().find(|c| !c.is_ascii_digit())?;
        let mut it = tok.split(sep);
        let (a, b) = (it.next()?, it.next()?);
        if it.next().is_some() { return None; }
        (a.parse().ok()?, b.parse().ok()?)
    };
    if !(2000..2100).contains(&y) || !(1..=12).contains(&m) { return None; }
    let first = chrono::NaiveDate::from_ymd_opt(y, m, 1)?;
    Some((first.format("%Y-%m-%d").to_string(),
          h6_month_end(y, m)?.format("%Y-%m-%d").to_string()))
}

/// 正文日期 token（off/stop=字节区间；s/e=ISO span——单日两者相同，月粒度=当月首末）
pub(crate) struct H6Tok { off: usize, stop: usize, s: String, e: String }

/// 正文显式日期扫描（日粒度+月粒度，按 off 升序）。
/// regex crate 无环视，「长数字串切片」（1误配）与「月粒度吃掉日粒度前缀」
/// 用字节级手工守卫：UTF-8 续字节 ≥0x80 恒非 ASCII 数字，字节级判定即安全。
pub(crate) fn h6_date_tokens(text: &str) -> Vec<H6Tok> {
    let re_day = regex::Regex::new(
        r"20\d{2}[-./]\d{1,2}[-./]\d{1,2}|20\d{2}年\d{1,2}月\d{1,2}日").unwrap();
    let re_month = regex::Regex::new(r"20\d{2}年\d{1,2}月|20\d{2}[-./]\d{1,2}").unwrap();
    let b = text.as_bytes();
    let digit_at = |i: usize| i < b.len() && b[i].is_ascii_digit();
    let sep_at = |i: usize| i < b.len() && matches!(b[i], b'-' | b'.' | b'/');
    let mut toks: Vec<H6Tok> = vec![];
    for m in re_day.find_iter(text) {
        // 前后贴数字=长数字串切片，弃（宁可空不可错）
        if m.start() > 0 && digit_at(m.start() - 1) { continue; }
        if digit_at(m.end()) { continue; }
        let Some(s) = h6_day_iso(m.as_str()) else { continue };
        toks.push(H6Tok { off: m.start(), stop: m.end(), s: s.clone(), e: s });
    }
    for m in re_month.find_iter(text) {
        if m.start() > 0 && digit_at(m.start() - 1) { continue; }
        // 尾贴分隔符/数字=日粒度前缀，弃
        if sep_at(m.end()) || digit_at(m.end()) { continue; }
        // 与已收日粒度 token 区间重叠（同源匹配），弃
        if toks.iter().any(|t| m.start() < t.stop && t.off < m.end()) { continue; }
        let Some((s, e)) = h6_month_span(m.as_str()) else { continue };
        toks.push(H6Tok { off: m.start(), stop: m.end(), s, e });
    }
    toks.sort_by_key(|t| t.off);
    toks
}

/// 日期候选装配——相邻 token 间隔恰为范围连接词（至/到/~ 等）→ 合并为 (首.s, 次.e)
/// 范围日期；其余单 token 自成候选。返回 (off, stop, s, e) 升序列表。
pub(crate) fn h6_date_candidates(text: &str) -> Vec<(usize, usize, String, String)> {
    const CONN: &[&str] = &["至", "到", "~", "～", "—", "–"];
    let toks = h6_date_tokens(text);
    let mut cands: Vec<(usize, usize, String, String)> = vec![];
    let mut i = 0usize;
    while i < toks.len() {
        if i + 1 < toks.len() && CONN.contains(&text[toks[i].stop..toks[i + 1].off].trim()) {
            cands.push((toks[i].off, toks[i + 1].stop, toks[i].s.clone(), toks[i + 1].e.clone()));
            i += 2;
        } else {
            cands.push((toks[i].off, toks[i].stop, toks[i].s.clone(), toks[i].e.clone()));
            i += 1;
        }
    }
    cands
}

/// 文档级有效时间提取（摄入写路径分块前调用一次，全 chunk 继承同一对 occurred）。
/// 来源优先级：frontmatter/元数据 date 字段 > 正文显式日期（取最靠近文首或文末者——
/// 中段日期多为叙事引用，文首标题行/文末落款才是文档自身时间）。都无 → ("", "") 留 NULL。
pub(crate) fn extract_occurred_from_doc(
    meta: &std::collections::HashMap<String, String>, body: &str,
) -> (String, String) {
    if let Some(d) = meta.get("date") {
        // 元数据字段短且语义明确，取首个可解析候选（范围/年月同口径）
        if let Some((_, _, s, e)) = h6_date_candidates(d).first() {
            return (s.clone(), e.clone());
        }
    }
    let cands = h6_date_candidates(body);
    if cands.is_empty() { return (String::new(), String::new()); }
    let n = body.len();
    let best = cands.iter().min_by_key(|(off, stop, ..)| (*off).min(n - stop)).unwrap();
    (best.2.clone(), best.3.clone())
}

/// 文件名 ISO 日期前缀严格解析：^YYYY-MM-DD（零填充、
/// 日历合法、后界非数字防 1 歧义截断）。旧 `chars.take(10)` 盲截无校验
/// 是无效日期 根因——解析不出一律 None（走 occurred/空串兜底），
/// 绝不把文件名片段写进 date 列（docsupp.rs 日期前缀「不合法则空串」同款保守口径）。
pub(crate) fn filename_date_prefix(name: &str) -> Option<String> {
    let b = name.as_bytes();
    if b.len() < 10 { return None; }
    let digits = |r: std::ops::Range<usize>| b[r].iter().all(|c| c.is_ascii_digit());
    if !(digits(0..4) && b[4] == b'-' && digits(5..7) && b[7] == b'-' && digits(8..10)) {
        return None;
    }
    if b.len() > 10 && b[10].is_ascii_digit() { return None; }
    chrono::NaiveDate::from_ymd_opt(
        name[0..4].parse().ok()?, name[5..7].parse().ok()?, name[8..10].parse().ok()?,
    ).map(|_| name[..10].to_string())
}

/// ingest date 兜底链（根因收口）：根扫描（ingest）与重灌
/// （reprocess_file_with）两处共用同口径——frontmatter date > 文件名 ISO 前缀（严格
/// 解析，兼容 YYYY-MM-DD-* 命名约定）> occurred 证据日期（正文落款等，H6 已提取）>
/// 空串（下游 chunk_effective_date 空串视同 NULL、ORDER BY date DESC 沉尾，宁可空
/// 不可错）。禁止回写文件名片段：旧 `name.chars.take(10)` 兜底（
/// 引入）曾把无日期前缀文件名前 10 字符当 date 写库（会产生无效日期，
/// ）；occurred 兜底与生产数据修复同果
/// （正文落款日期合法入窗，报告）。
pub(crate) fn ingest_doc_date(
    name: &str, meta: &std::collections::HashMap<String, String>, os: &str, oe: &str,
) -> String {
    if let Some(d) = meta.get("date") { return d.clone(); }
    if let Some(d) = filename_date_prefix(name) { return d; }
    // occurred 成对产出（同一候选的 s/e，同空或同非空），防御性双查后取 start 优先
    if !os.is_empty() { return os.to_string(); }
    oe.to_string()
}

/// 新鲜度有效时间选取 = COALESCE(occurred_start, date, occurred_end)（空串视同 NULL）。
/// occurred 无值 → 纯 date：与旧公式 days_since(&r.date) 逐位一致（零漂移锚区）。
pub(crate) fn chunk_effective_date<'a>(occurred: Option<&'a (String, String)>, date: &'a str) -> Option<&'a str> {
    let (os, oe) = occurred.map(|(s, e)| (s.as_str(), e.as_str())).unwrap_or(("", ""));
    if !os.is_empty() { Some(os) }
    else if !date.is_empty() { Some(date) }
    else if !oe.is_empty() { Some(oe) }
    else { None }
}

/// occurred 双列映射（id→(start,end)）——只载非空子集（与部分索引同口径）；
/// 回填前全 NULL=空映射零开销；列不存在（CLI 自举旧库漏迁移）→ 空映射降级不炸检索。
pub(crate) fn occurred_dates_map(conn: &Connection) -> std::collections::HashMap<i64, (String, String)> {
    conn.prepare(
            "SELECT id, COALESCE(occurred_start,''), COALESCE(occurred_end,'') FROM chunks \
             WHERE occurred_start IS NOT NULL OR occurred_end IS NOT NULL")
        .and_then(|mut st| st.query_map([], |r| Ok(
            (r.get::<_, i64>(0)?, (r.get::<_, String>(1)?, r.get::<_, String>(2)?))))
            .map(|it| it.filter_map(row_ok).collect()))
        .unwrap_or_default()
}

/// 无原文 file 的兜底文档文本——该 file 现有块文本拼接（仍是文档级一次提取）；
/// 块文本自带锚定日期头（anchor_body 产物），提取信号不劣于正文。
pub(crate) fn backfill_chunk_text(conn: &Connection, file: &str) -> String {
    conn.prepare("SELECT COALESCE(text,'') FROM chunks WHERE file=?")
        .and_then(|mut st| st.query_map([file], |r| r.get::<_, String>(0))
            .map(|it| it.filter_map(row_ok).collect::<Vec<String>>()))
        .map(|texts| texts.join("\n\n"))
        .unwrap_or_default()
}

/// 存量 occurred 回填核心（conn 注入便于单测 in-memory）。
/// 文档级提取一次、全 file 行共享：原文在 corpus 找得到 → frontmatter+全文
/// （与摄入同口径）；找不到（python 镜像行等）→ 该 file 现有块文本拼接兜底。
/// 幂等：任一 occurred 列已有值的行跳过；提取不到 → 留 NULL 不猜（宁可空不可错）。
/// 纯增量元数据：不动 text/vector，不触 chunks_stamp（COUNT/MAX(id)）→ 常驻索引零失效。
pub(crate) fn backfill_occurred_conn(conn: &Connection) -> serde_json::Value {
    chunks_ensure_occurred_columns(conn); // CLI 自举建表可能未带列（幂等兜底）
    let files: Vec<String> = conn.prepare(
            "SELECT DISTINCT file FROM chunks WHERE occurred_start IS NULL AND occurred_end IS NULL")
        .and_then(|mut st| st.query_map([], |r| r.get::<_, String>(0))
            .map(|it| it.filter_map(row_ok).collect()))
        .unwrap_or_default();
    // corpus 原文清单（basename → 路径；内容惰性读——只读回填涉及的 file，不全量预读）
    let mut sources: std::collections::HashMap<String, std::path::PathBuf> =
        std::collections::HashMap::new();
    for p in inbox_md_files() {
        if let Some(name) = p.file_name().map(|x| x.to_string_lossy().to_string()) {
            sources.insert(name, p);
        }
    }
    let (mut updated, mut no_date) = (0i64, 0i64);
    for f in &files {
        let base = std::path::Path::new(f).file_name()
            .map(|x| x.to_string_lossy().to_string()).unwrap_or_else(|| f.clone());
        let (meta, doc_text) = match sources.get(&base).and_then(|p| std::fs::read_to_string(p).ok()) {
            Some(txt) => parse_frontmatter(&txt),
            None => (Default::default(), backfill_chunk_text(conn, f)),
        };
        let (os, oe) = extract_occurred_from_doc(&meta, &doc_text);
        if os.is_empty() && oe.is_empty() { no_date += 1; continue; }
        match conn.execute(
            "UPDATE chunks SET occurred_start=?1, occurred_end=?2 \
             WHERE file=?3 AND occurred_start IS NULL AND occurred_end IS NULL",
            rusqlite::params![occ_opt(&os), occ_opt(&oe), f]) {
            Ok(n) => updated += n as i64,
            Err(e) => log_event("warn", "db-write", &format!("backfill_occurred {f}: {e}")),
        }
    }
    serde_json::json!({"ok": true, "files": files.len(), "updated": updated, "no_date": no_date})
}

/// 存量回填入口（kernel.db；HTTP 端点与任务通道共用）
pub(crate) fn backfill_occurred_run() -> serde_json::Value {
    match Connection::open(kernel_db()) {
        Ok(conn) => backfill_occurred_conn(&conn),
        Err(e) => serde_json::json!({"ok": false, "error": format!("kernel.db 打开失败: {e}")}),
    }
}

// ── H6 测试：日期提取矩阵 / COALESCE 优先序 / 零漂移锚 / 回填幂等 ──
#[cfg(test)]
pub(crate) mod h6_dual_timeline_tests {
    use super::*;
    // 本模块（cfg(test)）专用项就地导入
    use crate::retrieval::days_since;

    fn meta(pairs: &[(&str, &str)]) -> std::collections::HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }
    fn span(s: &str, e: &str) -> (String, String) { (s.to_string(), e.to_string()) }

    /// 提取：中文/斜杠/点分 ISO 日期格式矩阵（粒度到日）
    #[test]
    fn h6_extract_day_format_matrix() {
        assert_eq!(extract_occurred_from_doc(&meta(&[]), "事故发生在2026年10月5日。"),
                   span("2026-10-05", "2026-10-05"), "中文年月日");
        assert_eq!(extract_occurred_from_doc(&meta(&[]), "2026-10-05 处置完成"),
                   span("2026-10-05", "2026-10-05"), "ISO 横线");
        assert_eq!(extract_occurred_from_doc(&meta(&[]), "版本 2026.10.05 发布"),
                   span("2026-10-05", "2026-10-05"), "点分");
        assert_eq!(extract_occurred_from_doc(&meta(&[]), "发布于 2026/10/5 上午"),
                   span("2026-10-05", "2026-10-05"), "斜分单位数日");
    }

    /// 提取：年月粒度补全当月首/末（含闰年）
    #[test]
    fn h6_extract_month_granularity_expands_bounds() {
        assert_eq!(extract_occurred_from_doc(&meta(&[]), "2026年10月完成切换"),
                   span("2026-10-01", "2026-10-31"), "中文年月");
        assert_eq!(extract_occurred_from_doc(&meta(&[]), "涉及 2026-02 排期"),
                   span("2026-02-01", "2026-02-28"), "ISO 年月平年");
        assert_eq!(extract_occurred_from_doc(&meta(&[]), "2024年2月上线"),
                   span("2024-02-01", "2024-02-29"), "闰年月末");
    }

    /// 提取：范围日期（至/到/~ 连接）取 start/end
    #[test]
    fn h6_extract_range_takes_start_end() {
        assert_eq!(extract_occurred_from_doc(&meta(&[]), "故障窗口 2026-10-01至2026-10-03 复盘"),
                   span("2026-10-01", "2026-10-03"), "至");
        assert_eq!(extract_occurred_from_doc(&meta(&[]), "2026年10月1日到2026年10月3日整改"),
                   span("2026-10-01", "2026-10-03"), "到");
        assert_eq!(extract_occurred_from_doc(&meta(&[]), "窗口 2026-10-01~2026-10-04"),
                   span("2026-10-01", "2026-10-04"), "半角~");
        assert_eq!(extract_occurred_from_doc(&meta(&[]), "窗口 2026-10-01～2026-10-04"),
                   span("2026-10-01", "2026-10-04"), "全角～");
    }

    /// 提取：正文多个日期取最靠近文首或文末者（中段为叙事引用）
    #[test]
    fn h6_extract_prefers_date_nearest_edge() {
        let (s, _) = extract_occurred_from_doc(&meta(&[]),
            "2026-10-05 复盘\n\n中段提到 2026-09-01 的事故与 2026-09-02 的恢复。\n");
        assert_eq!(s, "2026-10-05", "文首优先");
        let (s2, _) = extract_occurred_from_doc(&meta(&[]),
            "中段 2026-09-01 提及。\n中段二 2026-09-02。\n落款 2026-09-20");
        assert_eq!(s2, "2026-09-20", "文末落款次优");
    }

    /// 提取：无日期→NULL 不猜（长数字串切片/非法日历一律不留值）
    #[test]
    fn h6_extract_no_date_yields_null() {
        assert_eq!(extract_occurred_from_doc(&meta(&[]), "无任何日期的正文"),
                   (String::new(), String::new()));
        assert_eq!(extract_occurred_from_doc(&meta(&[]), "工单号 12026-10-05 不算日期"),
                   (String::new(), String::new()), "长数字串切片边界守卫");
        assert_eq!(extract_occurred_from_doc(&meta(&[]), "2026年13月40日 是乱码"),
                   (String::new(), String::new()), "非法日历拒绝");
        assert_eq!(extract_occurred_from_doc(&meta(&[]), "时间戳 2026-10-0514:30 连写不猜"),
                   (String::new(), String::new()), "尾贴数字守卫");
    }

    /// 提取：frontmatter/元数据日期 > 正文日期；元数据不可解析回落正文
    #[test]
    fn h6_frontmatter_date_beats_body() {
        assert_eq!(extract_occurred_from_doc(&meta(&[("date", "2026-09-04")]), "正文 2026年8月1日 事件"),
                   span("2026-09-04", "2026-09-04"), "元数据优先");
        assert_eq!(extract_occurred_from_doc(&meta(&[("date", "待定")]), "正文 2026年8月1日 事件"),
                   span("2026-08-01", "2026-08-01"), "元数据无效回落正文");
    }

    /// 有效时间 COALESCE 优先序：occurred_start > date > occurred_end（空串视同 NULL）
    #[test]
    fn h6_effective_date_coalesce_priority() {
        let full = ("2026-09-01".to_string(), "2026-09-03".to_string());
        assert_eq!(chunk_effective_date(Some(&full), "2026-10-05"), Some("2026-09-01"),
            "occurred_start 最高优先");
        assert_eq!(chunk_effective_date(None, "2026-10-05"), Some("2026-10-05"),
            "无 occurred=纯 date（零漂移锚）");
        let end_only = (String::new(), "2026-09-30".to_string());
        assert_eq!(chunk_effective_date(Some(&end_only), "2026-10-05"), Some("2026-10-05"),
            "start 空 → date 先于 occurred_end");
        assert_eq!(chunk_effective_date(Some(&end_only), ""), Some("2026-09-30"),
            "date 亦空 → occurred_end 兜底");
        assert_eq!(chunk_effective_date(None, ""), None, "全空=无有效时间");
    }

    /// 零漂移锚：occurred 无值时新鲜度天数与旧公式 days_since(&r.date) 逐位一致
    /// （固定日期构造；两边同刻取 now，容差仅计时噪声）
    #[test]
    fn h6_freshness_without_occurred_matches_legacy() {
        let legacy = |date: &str| days_since(date);
        let h6 = |date: &str, occ: Option<&(String, String)>| {
            chunk_effective_date(occ, date).and_then(days_since)
        };
        let d = "2026-09-15";
        let a = legacy(d).unwrap();
        let b = h6(d, None).unwrap();
        assert!((a - b).abs() < 1e-9, "occurred 空：{a} vs {b}");
        let occ = ("2026-08-01".to_string(), String::new());
        let c = h6(d, Some(&occ)).unwrap();
        let d0 = days_since("2026-08-01").unwrap();
        assert!((c - d0).abs() < 1e-9, "occurred 生效取 occurred_start");
        assert!(c > a, "更早事件时间 → 距今天数更大（补录文书不再误判新鲜）");
    }

    /// occurred 映射只载非空子集 + 回填幂等（有值跳过）+ NULL 行有效时间纯 date
    #[test]
    fn h6_occurred_map_and_backfill_idempotent() {
    let _g6_home = crate::conn::g6_pin_home("h6_occurred_map_and_backfill_idempotent"); // G6：钉数据根（本测试经 data_file 间接解析，防落生产）
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT, \
             text TEXT, vector BLOB, vector_i8 BLOB, origin TEXT NOT NULL DEFAULT 'python', \
             alias_tokens TEXT NOT NULL DEFAULT '');").unwrap();
        conn.execute("INSERT INTO chunks(file,section,type,date,text) \
            VALUES('a.md','s','review','2026-10-01','正文 2026-09-01 事故')", []).unwrap();
        conn.execute("INSERT INTO chunks(file,section,type,date,text) \
            VALUES('a.md','s','review','2026-10-01','无日期块')", []).unwrap();
        conn.execute("INSERT INTO chunks(file,section,type,date,text) \
            VALUES('b.md','s','review','2026-10-01','纯叙述')", []).unwrap();
        // 回填前：occurred 全 NULL → 映射为空 → 有效时间纯 date（零漂移）
        assert!(occurred_dates_map(&conn).is_empty(), "回填前映射空");
        let r = backfill_occurred_conn(&conn);
        assert_eq!(r["updated"], 2, "a.md 两块继承文档级 occurred（无原文→块文本拼接路）");
        assert_eq!(r["no_date"], 1, "b.md 无日期不猜");
        let m = occurred_dates_map(&conn);
        assert_eq!(m.len(), 2, "只载非空子集");
        for (_, (s, e)) in &m {
            assert_eq!(s, "2026-09-01");
            assert_eq!(e, "2026-09-01", "单日 start=end");
        }
        // 幂等：二跑 updated=0（有值跳过）
        let r2 = backfill_occurred_conn(&conn);
        assert_eq!(r2["updated"], 0, "幂等：有值跳过");
        assert_eq!(r2["no_date"], 1, "no_date 行保持 NULL 不猜");
    }

    /// 迁移：ensure 幂等补双列 + 部分索引存在（occurred 非空子集）
    #[test]
    fn h6_migration_columns_and_partial_index() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, text TEXT);").unwrap();
        chunks_ensure_occurred_columns(&conn);
        let cols: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('chunks') WHERE name IN ('occurred_start','occurred_end')",
            [], |r| r.get(0)).unwrap();
        assert_eq!(cols, 2);
        chunks_ensure_occurred_columns(&conn); // 幂等重跑
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='idx_chunks_occurred'",
            [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "部分索引已建");
        conn.execute("INSERT INTO chunks(file,text) VALUES('x.md','t')", []).unwrap();
        conn.execute("UPDATE chunks SET occurred_start='2026-01-01' WHERE file='x.md'", []).unwrap();
        let hit: i64 = conn.query_row(
            "SELECT COUNT(*) FROM chunks INDEXED BY idx_chunks_occurred WHERE occurred_start IS NOT NULL",
            [], |r| r.get(0)).unwrap();
        assert_eq!(hit, 1, "部分索引可服务 occurred 非空子集查询");
    }

    /// 静态检查：hybrid 新鲜度路必须走 H6 有效时间（ 防回退检查）
    #[test]
    fn h6_freshness_path_wires_effective_date() {
        let src = concat!(include_str!("lib.rs"),
            include_str!("conn.rs"),
            include_str!("obs.rs"),
            include_str!("local_llm.rs"),
            include_str!("auth.rs"),
            include_str!("api_native.rs"),
            include_str!("retrieval.rs"),
            include_str!("ingest.rs"),
            include_str!("kg.rs"),
            include_str!("agent.rs"),
            include_str!("sync.rs"),
            include_str!("rules_api.rs"),
            include_str!("queue.rs"),
            include_str!("alias.rs"),
            include_str!("log.rs"),
            include_str!("bootstrap.rs"),
            include_str!("llm.rs"));
        assert!(src.contains("chunk_effective_date(occurred.get(&id), &r.date)"),
            "新鲜度 days 链须接 H6 有效时间");
        assert!(src.contains("usage.as_ref().map(occurred_dates_map)"), "occurred 映射按需装载在位");
    }
}

// ════ ：零产出告警 + reprocess 修复闭环（「存进去了但查不到」的静默失败显式化）════

/// 零产出分类。返回 Some(stage)=异常零产出环节；None=合法零产出或非零产出。
/// 「原文非空」按可见正文口径（去空行/标题行后仍有内容）——纯 frontmatter/纯标题文件
/// 本就无可索引正文，属合法零产出，不告警防噪声；0 字节源另有 S1-A 换血守卫覆盖。
/// stage 口径：chunk=分块端产零（解析/分块吞文）；write=分块有产出但落库为零（去重/写库吞文）。
pub(crate) fn ingest_zero_stage(source_len: u64, body: &str, pieces: usize) -> Option<&'static str> {
    if source_len == 0 { return None; } // 空文件合法零（S1-A 守卫另案处理）
    let visible = body.lines().any(|l| {
        let t = l.trim();
        !t.is_empty() && !t.starts_with('#')
    });
    if !visible { return None; } // 纯 frontmatter/标题 = 合法零
    Some(if pieces == 0 { "chunk" } else { "write" })
}

/// 零产出异常落审计表 + warn 日志（一次异常一条；写失败降级日志不阻断 ingest——
/// 告警通道自身不可成为入库失败的源）。
pub(crate) fn ingest_anomaly_record(conn: &Connection, source: &str, path: &str, reason: &str, stage: &str) {
    let _ = conn.execute(
        "INSERT INTO ingest_anomalies(time,source,path,reason,stage) VALUES(?,?,?,?,?)",
        rusqlite::params![now_utc(), source, path, reason, stage])
        .inspect_err(|e| log_event("warn", "db-write", &format!("ingest_anomalies 写入失败: {e}")));
    log_event("warn", "ingest", &format!("零产出异常 stage={stage} source={source} path={path}: {reason}"));
}

/// 单文件重灌（幂等修复路径）。doc_id（chunks.id）或 source（文件名）二选一反查；
/// 原文取 corpus/inbox 下的 md（ingest 真相源），按 ingest_inbox_native 同口径
/// 旧块全删→重切→重嵌→重写→账本刷新；成功后该文件历史零产出异常闭环置 resolved。
/// embed 由调用方注入：生产走共享 Embedder，测试注假向量（免真模型依赖）。
pub(crate) fn reprocess_file_with<F>(doc_id: Option<i64>, source: &str, embed: F) -> Result<serde_json::Value, String>
where F: FnOnce(&[String]) -> Vec<Vec<f32>> {
    if doc_id.is_none() && source.trim().is_empty() {
        return Err("doc_id / source 必填其一".into());
    }
    let mut conn = Connection::open(kernel_db()).map_err(|e| e.to_string())?;
    conn.execute_batch(
        // 随迁 space_id 列对齐 conn.rs v5 生产 DDL——
        // 下方换血 DELETE 带 space_id 谓词，自举窄表缺列会在全新库上 no such column。
        "CREATE TABLE IF NOT EXISTS chunks(
           id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT,
           text TEXT, vector BLOB, vector_i8 BLOB, origin TEXT NOT NULL DEFAULT 'python',
           space_id TEXT NOT NULL DEFAULT 'default');
         CREATE TABLE IF NOT EXISTS ingest_ledger(
           file TEXT PRIMARY KEY, sig TEXT, updated_at TEXT);
         CREATE TABLE IF NOT EXISTS ingest_anomalies(
           id INTEGER PRIMARY KEY AUTOINCREMENT, time TEXT, source TEXT, path TEXT,
           reason TEXT, stage TEXT, resolved_at TEXT NOT NULL DEFAULT '');").map_err(|e| e.to_string())?;
    chunks_ensure_occurred_columns(&conn); // H6：自举建表随迁 occurred 双列+部分索引（幂等）
    let name = match doc_id {
        Some(id) => {
            let f: Option<String> = conn.query_row(
                "SELECT file FROM chunks WHERE id=?", [id], |r| r.get(0)).inspect_err(qr_noise).ok();
            f.ok_or_else(|| format!("doc_id {id} 无对应 chunk，无法重灌"))?
        }
        None => source.trim().to_string(),
    };
    // corpus 内按文件名定位原文（chunks.file 存 basename；无原文=无从重灌，显式报错不静默）
    let base = std::path::Path::new(&name).file_name()
        .map(|x| x.to_string_lossy().to_string()).unwrap_or_else(|| name.clone());
    let Some(path) = inbox_md_files().into_iter().find(|p| {
        p.file_name().map(|x| x.to_string_lossy().to_string()) == Some(base.clone())
    }) else {
        return Err(format!("原文未在 corpus/inbox 找到: {base}"));
    };
    let md_len = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    // M15-①（S1-A 同款守卫，评审 ）：0 字节源几乎必然是意外截断——换血会把
    // 该文件旧块全部 DELETE 后写入 0 块，且 ledger 刷新后 sig 命中永久跳过=索引清空且
    // 不再自愈。ingest/reprocess 其余入口（ingest.rs:614 / queue.rs:3053）均有此守卫，
    // 本入口此前漏配；显式 Err 不静默（对齐「修复路径不许静默失败」）。
    if md_len == 0 {
        return Err(format!("{base}: 源文件 0 字节（疑似意外截断），拒绝重灌（防索引清空）"));
    }
    let text = std::fs::read_to_string(&path).map_err(|e| format!("读取失败: {e}"))?;
    let (meta, body) = parse_frontmatter(&text);
    let dtype = meta.get("type").cloned().unwrap_or_else(|| detect_type(&base));
    let doc_space = ingest_doc_space(&meta);
    // H6 双时间轴：重灌同口径提取有效时间（与 ingest_inbox_native 一致），全 chunk 继承
    let (h6_os, h6_oe) = extract_occurred_from_doc(&meta, &body);
    // date 兜底收口：与根扫描 ingest 共用 ingest_doc_date
    // 同口径（frontmatter > 文件名 ISO 前缀 > occurred 证据日期 > 空串），禁止文件名
    // 片段写库（旧 take(10) 曾致无效日期）
    let date = ingest_doc_date(&base, &meta, &h6_os, &h6_oe);
    let anchored = anchor_body(&body, &date);
    let pieces = chunk_markdown(&anchored, &base, &dtype);
    let piece_n = pieces.len();
    // 嵌入输入带面包屑前缀（text 列仍存下方 INSERT 的原文本 seg）
    let texts = embed_input_with_breadcrumb(&base, &pieces);
    let vecs = embed(&texts);
    // 加固：嵌入 Err 被调用方 Vec 签名兜底吞成空集、且该文件已有旧块时拒绝
    // 换血——下方 DELETE 是「旧块全删」，0 写入=静默清空索引。无旧块的全新文件走
    // 既有 M15 语义（0 产出记 write 环节异常审计），不在此拦截。
    let existing: i64 = conn.query_row(
        "SELECT COUNT(*) FROM chunks WHERE file=?1 AND space_id=?2",
        rusqlite::params![base, doc_space], |r| r.get(0)).unwrap_or(0);
    if vecs.is_empty() && !texts.is_empty() && existing > 0 {
        return Err("嵌入产出为空（模型不可用？）——拒绝换血，旧块保留".to_string());
    }
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    // + ：按文档 frontmatter space（缺省 default）换血重灌，
    // 既保跨空间同名共存隔离，又保非 default 空间文档重灌不回流 default。
    tx.execute("DELETE FROM chunks WHERE file=? AND space_id=?",
        rusqlite::params![base, doc_space]).map_err(|e| e.to_string())?;
    let mut n = 0i64;
    // 同口径去重（M2 评审 后与 ingest_inbox_native_jid / CLI ingest 三通道齐备，
    // seen_text 同款）：会话 md 追加式快照重灌不放大冗余
    let mut seen_text: std::collections::HashSet<String> = std::collections::HashSet::new();
    for ((section, seg), v) in pieces.into_iter().zip(vecs) {
        if !seen_text.insert(seg.clone()) { continue; }
        tx.execute("INSERT INTO chunks(file,section,type,date,occurred_start,occurred_end,text,vector,vector_i8,origin,space_id) VALUES(?,?,?,?,?,?,?,?,?, 'desktop', ?)",
            rusqlite::params![base, section, dtype, date, occ_opt(&h6_os), occ_opt(&h6_oe),
                seg, vec_to_blob(&v), vec_to_i8_blob_prefix(&v, MRL_DIM), doc_space])
            .map_err(|e| e.to_string())?;
        n += 1;
    }
    let sig = file_content_sig(&path).or_else(|| file_legacy_sig(&path)).unwrap_or_default();
    tx.execute("INSERT OR REPLACE INTO ingest_ledger VALUES(?,?,datetime('now'))",
        rusqlite::params![base, sig]).map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    resident_notify_file(&conn, &base); // T2.3/F2：常驻快照后台重装通知（提交后；立即返回）
    // M15-②异常闭环的 id 上界——只置 resolve「本次重灌开始前已
    // 存在」的历史异常。旧实现全量 UPDATE … WHERE resolved_at='' 会把下方刚插入的
    // reprocess 自身异常一并抹平，「修复路径不许静默失败」在简报面即刻失效。
    // 自增 id 单调：本调用（含并发）新插入的行 id 必大于该上界，被排除。
    let anomaly_ceiling: i64 = conn.query_row(
        "SELECT COALESCE(MAX(id),0) FROM ingest_anomalies", [], |r| r.get(0))
        .inspect_err(qr_noise).unwrap_or(0);
    // 重灌自身再产零也要有信号：同走告警+审计（修复路径不许静默失败）
    if n == 0 {
        if let Some(stage) = ingest_zero_stage(md_len, &anchored, piece_n) {
            ingest_anomaly_record(&conn, "reprocess", &base,
                &format!("原文 {} 字节重灌后仍 0 块", md_len), stage);
        }
    }
    // 修复闭环：历史未解决异常置 resolved（审计行保留，简报只数未解决）；
    // id<=上界=排除本调用刚插入的 reprocess 异常（M15-②，见上）
    let _ = conn.execute("UPDATE ingest_anomalies SET resolved_at=? WHERE path=? AND resolved_at='' AND id<=?",
        rusqlite::params![now_utc(), base, anomaly_ceiling]);
    log_event("info", "ingest", &format!("reprocess {base}: 重灌 {n} 块"));
    audit("ingest.reprocess", &base, &format!("chunks={n}"));
    Ok(serde_json::json!({"ok": true, "file": base, "chunks": n}))
}

// ── 单测：零产出分类/审计/reprocess（假向量免真模型；ST_HOME 钉 tmp 隔离，
// 依赖 --test-threads=1 防 env 竞态，同 r13_agent_tools_tests 手法）──
#[cfg(test)]
pub(crate) mod h4_ingest_anomaly_tests {
    use super::*;
    // 本模块（cfg(test)）专用项就地导入——主代码不引用，放文件头会在
    // 非 test 编译下报 unused import
    use crate::auth::briefing_render;
    use crate::obs::uuid_v4;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// ST_HOME=$dir/home ⇒ kernel.db=$ST_HOME/kernel.db、corpus=$dir/corpus/inbox（父级拼接）。
    /// 整测持 ST_HOME_TEST_LOCK：钉临时目录测试共用锁串行化，
    /// 防 e1b 鉴权矩阵类测试读到本测的未初始化 ST_HOME。
    fn fixture() -> (std::sync::MutexGuard<'static, ()>, Connection, std::path::PathBuf) {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_h4_{}", &uuid_v4()[..8]));
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(dir.join("corpus/inbox")).unwrap();
        std::env::set_var("ST_HOME", home.to_str().unwrap());
        let conn = Connection::open(home.join("kernel.db")).unwrap();
        conn.execute_batch(
            // space_id 列对齐 conn.rs v5 生产 DDL（w1 夹具同款）——reprocess 换血
            // DELETE 带 space_id 谓词，窄表缺列会 no such column。
            "CREATE TABLE IF NOT EXISTS chunks(
               id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT,
               text TEXT, vector BLOB, vector_i8 BLOB, origin TEXT NOT NULL DEFAULT 'python',
               space_id TEXT NOT NULL DEFAULT 'default');
             CREATE TABLE IF NOT EXISTS ingest_ledger(
               file TEXT PRIMARY KEY, sig TEXT, updated_at TEXT);
             CREATE TABLE IF NOT EXISTS ingest_anomalies(
               id INTEGER PRIMARY KEY AUTOINCREMENT, time TEXT, source TEXT, path TEXT,
               reason TEXT, stage TEXT, resolved_at TEXT NOT NULL DEFAULT '');").unwrap();
        (lock, conn, dir)
    }

    /// 假向量：文本长度当首维（重灌链路只验块数/换血/闭环，不验向量语义）
    fn fake_embed(texts: &[String]) -> Vec<Vec<f32>> {
        texts.iter().map(|t| vec![t.len() as f32, 1.0]).collect()
    }

    #[test]
    fn h4_nonempty_body_zero_chunks_audits_anomaly() {
        let (_g, conn, _d) = fixture();
        // 非空可见正文 + 分块为零 → 异常（chunk 环节）→ 落审计行 + 触发记录
        let stage = ingest_zero_stage(1024, "# 标题\n\n熔断策略正文本该产出块", 0);
        assert_eq!(stage, Some("chunk"), "可见正文非空产零须判 chunk 环节");
        ingest_anomaly_record(&conn, "queue", "bad.md", "原文 1024 字节（可见正文非空）但产出 0 块", stage.unwrap());
        let (n, st, src): (i64, String, String) = conn.query_row(
            "SELECT COUNT(*), COALESCE(MAX(stage),''), COALESCE(MAX(source),'') FROM ingest_anomalies",
            [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!(n, 1, "异常须落一行审计");
        assert_eq!((st.as_str(), src.as_str()), ("chunk", "queue"));
        // 分块有产出但落库为零 → write 环节
        assert_eq!(ingest_zero_stage(512, "正文非空", 3), Some("write"), "分块有产出却写零须判 write 环节");
    }

    #[test]
    fn h4_legal_zero_yields_no_alert() {
        let (_g, conn, _d) = fixture();
        // 空文件（S1-A 另案）：不分类；「非零产出不告警」由调用方 n==0 守卫保证，
        // 本函数只在落库为零前提下被问分类（pieces>0 ⇒ write 环节，见上一测）
        assert_eq!(ingest_zero_stage(0, "", 0), None, "0 字节文件合法零");
        // 纯 frontmatter：文件有字节但无可见正文 → 合法零
        let fm_only = "---\ntype: note\ndate: 2026-10-05\n---\n";
        let (_meta, body) = parse_frontmatter(fm_only);
        assert_eq!(ingest_zero_stage(fm_only.len() as u64, &body, 0), None, "纯 frontmatter 合法零");
        // 纯标题（分块 flush 空段不产出）→ 合法零
        assert_eq!(ingest_zero_stage(64, "# 只有标题\n## 二级\n", 0), None, "纯标题合法零");
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM ingest_anomalies", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "合法零不得落审计行");
    }

    #[test]
    fn h4_reprocess_rebuilds_chunks_resolves_anomaly_idempotent() {
        let (_g, conn, dir) = fixture();
        let f = dir.join("corpus/inbox/2026-10-05-h4-doc.md");
        std::fs::write(&f,
            "---\ntype: design\ndate: 2026-10-05\n---\n\n# H4 重灌\n\n熔断策略正文，足够分块的可见内容。\n").unwrap();
        // 预置该文件历史异常 + 一条旧块（验证换血与闭环）
        conn.execute("INSERT INTO ingest_anomalies(time,source,path,reason,stage) VALUES(?1,'queue','2026-10-05-h4-doc.md','产出 0 块','chunk')",
            rusqlite::params![now_utc()]).unwrap();
        conn.execute("INSERT INTO chunks(file,section,type,date,text) VALUES('2026-10-05-h4-doc.md','旧','design','2026-10-05','旧块残留')",
            []).unwrap();
        let out = reprocess_file_with(None, "2026-10-05-h4-doc.md", fake_embed).unwrap();
        assert_eq!(out["ok"], serde_json::json!(true), "{out}");
        let chunks = out["chunks"].as_i64().unwrap();
        assert!(chunks > 0, "重灌后须有块: {out}");
        let (n, files): (i64, i64) = conn.query_row(
            "SELECT COUNT(*), COUNT(DISTINCT file) FROM chunks WHERE file='2026-10-05-h4-doc.md'",
            [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((n, files), (chunks, 1), "旧块须被换血、只此一份");
        let resolved: String = conn.query_row(
            "SELECT resolved_at FROM ingest_anomalies WHERE path='2026-10-05-h4-doc.md'", [], |r| r.get(0)).unwrap();
        assert!(!resolved.is_empty(), "重灌成功须闭环历史异常");
        // 幂等：同参数再跑一遍块数不变
        let out2 = reprocess_file_with(None, "2026-10-05-h4-doc.md", fake_embed).unwrap();
        assert_eq!(out2["chunks"], out["chunks"], "重灌须幂等");
        // doc_id 反查路径与 source 直指等价
        let cid: i64 = conn.query_row("SELECT MIN(id) FROM chunks WHERE file='2026-10-05-h4-doc.md'",
            [], |r| r.get(0)).unwrap();
        let out3 = reprocess_file_with(Some(cid), "", fake_embed).unwrap();
        assert_eq!(out3["chunks"], out["chunks"], "doc_id 反查重灌等价");
    }

    /// M15-①0 字节源拒绝重灌——旧索引不得被清空、账本不得被
    /// 刷新（旧实现 DELETE 全部旧块→写 0→ledger 刷新→sig 命中永久跳过=索引无声蒸发）
    #[test]
    fn m15_reprocess_zero_byte_rejected_keeps_index() {
        let (_g, conn, dir) = fixture();
        let name = "2026-10-11-m15-empty.md";
        std::fs::write(dir.join("corpus/inbox").join(name), "").unwrap(); // 0 字节
        conn.execute("INSERT INTO chunks(file,section,type,date,text) VALUES(?1,'旧','note','2026-10-11','旧块不该被清')",
            rusqlite::params![name]).unwrap();
        let err = reprocess_file_with(None, name, fake_embed).unwrap_err();
        assert!(err.contains("0 字节"), "须明示 0 字节拒绝: {err}");
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM chunks WHERE file=?1",
            rusqlite::params![name], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "0 字节拒绝路径：旧索引不得被清空");
        let ledger: i64 = conn.query_row("SELECT COUNT(*) FROM ingest_ledger WHERE file=?1",
            rusqlite::params![name], |r| r.get(0)).unwrap();
        assert_eq!(ledger, 0, "拒绝路径不得写账本（防 sig 命中永久跳过）");
    }

    /// M15-②：重灌自身再产零的异常必须保持未解决——闭环 UPDATE 按自增 id 上界排除
    /// 本调用刚插入的行；重灌前已存在的历史异常仍正常闭环。
    /// 构造：嵌入器返回空向量 → pieces 全被 zip 丢弃 → n==0（write 环节异常）
    #[test]
    fn m15_reprocess_own_anomaly_stays_unresolved() {
        let (_g, conn, dir) = fixture();
        let name = "2026-10-11-m15-still-zero.md";
        std::fs::write(dir.join("corpus/inbox").join(name),
            "---\ntype: design\ndate: 2026-10-11\n---\n\n# M15 重灌仍零\n\n可见正文若干。\n").unwrap();
        // 重灌前已存在的历史未解决异常（应被闭环）
        conn.execute("INSERT INTO ingest_anomalies(time,source,path,reason,stage) \
            VALUES(?1,'queue',?2,'产出 0 块','chunk')", rusqlite::params![now_utc(), name]).unwrap();
        let out = reprocess_file_with(None, name, |_| vec![]).unwrap();
        assert_eq!(out["chunks"], serde_json::json!(0), "空嵌入器 → n==0: {out}");
        let rows: Vec<(String, String, String)> = {
            let mut st = conn.prepare(
                "SELECT source, COALESCE(stage,''), COALESCE(resolved_at,'') \
                 FROM ingest_anomalies WHERE path=?1 ORDER BY id").unwrap();
            st.query_map(rusqlite::params![name], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap().flatten().collect()
        };
        assert_eq!(rows.len(), 2, "历史 1 行 + 本调用新记 1 行: {rows:?}");
        assert_eq!(rows[0].0, "queue");
        assert!(!rows[0].2.is_empty(), "历史异常须闭环置 resolved");
        assert_eq!((rows[1].0.as_str(), rows[1].1.as_str()), ("reprocess", "write"),
            "重灌自身异常按 write 环节落账: {rows:?}");
        assert!(rows[1].2.is_empty(),
            "M15-②：本调用刚插入的 reprocess 异常不得被闭环 UPDATE 即刻抹平（简报须持续可见）: {rows:?}");
    }

    #[test]
    fn h4_briefing_lists_unresolved_zero_output_only_when_nonzero() {
        let m = Connection::open_in_memory().unwrap();
        m.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL, labels TEXT, status TEXT, created_at TEXT);
             CREATE TABLE flags(id TEXT PRIMARY KEY, kind TEXT, mem_ids TEXT, reason TEXT,
               status TEXT, created_at TEXT, expires_at TEXT);
             CREATE TABLE insights(id INTEGER PRIMARY KEY, content TEXT, created_at TEXT);
             CREATE TABLE crystals(id TEXT PRIMARY KEY);").unwrap();
        let k = Connection::open_in_memory().unwrap();
        k.execute_batch(
            "CREATE TABLE chunks(id INTEGER PRIMARY KEY, file TEXT, type TEXT, date TEXT);
             CREATE TABLE ingest_anomalies(id INTEGER PRIMARY KEY AUTOINCREMENT, time TEXT,
               source TEXT, path TEXT, reason TEXT, stage TEXT, resolved_at TEXT NOT NULL DEFAULT '');").unwrap();
        // N=0 不显示（防噪声）；表缺失（旧库 unwrap_or(0)）同样不显示
        assert!(!briefing_render(&m, &k).contains("零产出文档"), "零条目不该出现");
        k.execute("INSERT INTO ingest_anomalies(time,source,path,reason,stage) VALUES(?1,'queue','a.md','产出 0 块','chunk')",
            rusqlite::params![now_utc()]).unwrap();
        assert!(briefing_render(&m, &k).contains("近 24h 零产出文档（1）"), "未解决异常须显示");
        // 已解决 → 不显示
        k.execute("UPDATE ingest_anomalies SET resolved_at=?1", rusqlite::params![now_utc()]).unwrap();
        assert!(!briefing_render(&m, &k).contains("零产出文档"), "已解决不该显示");
        // 超 24h → 不显示
        k.execute("UPDATE ingest_anomalies SET resolved_at='', time='2026-09-01T00:00:00+00:00'", []).unwrap();
        assert!(!briefing_render(&m, &k).contains("零产出文档"), "超 24h 不该显示");
    }
}

// ── 单测：date 兜底链语义锁（84 行垃圾 date 根因收口）──
// 旧兜底 `name.chars.take(10)`把无日期前缀文件名前 10 字符
// 当 date 写库，会产生无效日期。
// 三用例锁语义：带前缀不变 / 无前缀 ASCII 空-occurred 派生 / 无前缀 CJK 复现 84 行案型。
#[cfg(test)]
pub(crate) mod bad_date_fix_tests {
    use super::*;

    fn baddate_fake_embed(texts: &[String]) -> Vec<Vec<f32>> {
        texts.iter().map(|t| vec![t.len() as f32, 1.0]).collect()
    }

    /// 用例 1：带日期前缀文件（YYYY-MM-DD-* 命名约定）语义不变——严格解析照旧生效，
    /// frontmatter date 优先级不变（压过文件名前缀）；非零填充/日历非法/数字粘连
    /// 一律不算 ISO 前缀（宁可空不可错）。
    #[test]
    fn baddate_prefix_filename_keeps_iso_date() {
        let meta = std::collections::HashMap::new();
        assert_eq!(ingest_doc_date("2026-10-05-h4-doc.md", &meta, "", ""),
            "2026-10-05", "YYYY-MM-DD-* 前缀文件 date 语义不变");
        let mut m2 = std::collections::HashMap::new();
        m2.insert("date".to_string(), "2026-01-01".to_string());
        assert_eq!(ingest_doc_date("2026-10-05-h4-doc.md", &m2, "", ""),
            "2026-01-01", "frontmatter date 优先级不变");
        assert_eq!(filename_date_prefix("2026-1-5-note.md"), None, "非零填充不算 ISO 前缀");
        assert_eq!(filename_date_prefix("2026-13-40-note.md"), None, "日历非法不算 ISO 前缀");
        assert_eq!(filename_date_prefix("2026-10-051-note.md"), None, "后界贴数字=歧义截断");
        assert_eq!(filename_date_prefix("2026-10-0.md"), None, "长度不足直接 None");
    }

    /// 用例 2：无前缀 ASCII 文件——date 空串（正文也无日期，下游 COALESCE 已兜底）
    /// 或 occurred 证据日期派生（正文有日期），任何情况不写文件名字符。
    #[test]
    fn baddate_ascii_no_prefix_empty_or_occurred() {
        let meta = std::collections::HashMap::new();
        assert_eq!(ingest_doc_date("meeting-notes.md", &meta, "", ""), "",
            "无前缀且 occurred 空 → 空串，绝不写文件名片段");
        assert_eq!(ingest_doc_date("meeting-notes.md", &meta, "2026-10-05", "2026-10-05"),
            "2026-10-05", "occurred 证据日期兜底");
        // 全链佐证：正文落款场景经 parse_frontmatter + extract_occurred_from_doc
        let text = "---\ntype: note\n---\n\n# 会议记录\n\n正文若干足够分块。\n\nmeeting-note · 2026-10-05\n";
        let (meta2, body) = parse_frontmatter(text);
        let (os, oe) = extract_occurred_from_doc(&meta2, &body);
        assert_eq!((os.as_str(), oe.as_str()), ("2026-10-05", "2026-10-05"), "正文落款须提取");
        let d = ingest_doc_date("meeting-notes.md", &meta2, &os, &oe);
        assert_eq!(d, "2026-10-05", "无前缀 ASCII 文件 date 由 occurred 派生");
        assert!(!d.contains("meeting"), "date 不得含文件名字符: {d:?}");
    }

    /// 用例 3：无前缀 CJK 文件（NN-中文标题.md），确保不将文件名片段误写入 date 列；
    /// 正文有落款 → 落款日期入 date。
    #[test]
    fn baddate_cjk_no_prefix_never_filename_fragment() {
        const CASES: &[(&str, &str)] = &[
            ("07-系统总览.md", "07-系统总览.md"),
            ("03-写入侧链路.md", "03-写入侧链路.m"),
            ("02-同步侧链路.md", "02-同步侧链路.m"),
            ("01-架构与三层职责分工.md", "01-架构与三层职责分"),
            ("06-解析层字段映射.md", "06-解析层字段映射"),
            ("05-后台队列与空间隔离.md", "05-后台队列与空间"),
            ("04-重试退避与索引双版本.md", "04-重试退避与索引"),
        ];
        let meta = std::collections::HashMap::new();
        let iso = regex::Regex::new(r"^\d{4}-\d{2}-\d{2}$").unwrap();
        for (file, old_garbage) in CASES {
            let d = ingest_doc_date(file, &meta, "", "");
            assert_ne!(d, *old_garbage, "旧截断垃圾值不得复现: {file}");
            assert!(d.is_empty() || iso.is_match(&d),
                "date 只允许空串或 ISO 日期: {file} → {d:?}");
        }
        // 正文落款 → date=
        let text = "# 团队学习 wiki\n\n正文若干足够分块。\n\n团队学习 wiki · 第 1 轮 · 2026-09-17\n";
        let (meta2, body) = parse_frontmatter(text);
        let (os, oe) = extract_occurred_from_doc(&meta2, &body);
        assert_eq!((os.as_str(), oe.as_str()), ("2026-09-17", "2026-09-17"), "落款须提取为 occurred");
        let d = ingest_doc_date("01-架构与三层职责分工.md", &meta2, &os, &oe);
        assert_eq!(d, "2026-09-17", "date 须为落款派生");
        assert!(d.chars().all(|c| c.is_ascii_digit() || c == '-'),
            "date 不得含文件名 CJK 字符: {d:?}");
    }

    /// 写路径集成：无前缀 CJK 文件落库 date=正文落款派生、带前缀文件落库 date=前缀——写库值受锁。
    #[test]
    fn baddate_reprocess_persists_fixed_fallback() {
        use crate::obs::uuid_v4;
        use crate::rules_api::ST_HOME_TEST_LOCK;
        let _lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_baddate_{}", &uuid_v4()[..8]));
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(dir.join("corpus/inbox")).unwrap();
        std::env::set_var("ST_HOME", home.to_str().unwrap());
        let conn = Connection::open(home.join("kernel.db")).unwrap();
        // 案型 A：无前缀 CJK 名 + 无 frontmatter date + 正文落款
        let cjk = "01-架构与三层职责分工.md";
        std::fs::write(dir.join("corpus/inbox").join(cjk),
            "# 团队学习 wiki\n\n熔断策略正文，足够分块的可见内容。\n\n团队学习 wiki · 2026-09-17\n").unwrap();
        // 案型 B：带日期前缀文件（无 frontmatter date）——前缀照旧生效
        let pref = "2026-10-05-baddate-doc.md";
        std::fs::write(dir.join("corpus/inbox").join(pref),
            "# 前缀文档\n\n可见正文若干，足够分块。\n").unwrap();
        let out_a = reprocess_file_with(None, cjk, baddate_fake_embed).unwrap();
        assert!(out_a["chunks"].as_i64().unwrap() > 0, "{out_a}");
        let out_b = reprocess_file_with(None, pref, baddate_fake_embed).unwrap();
        assert!(out_b["chunks"].as_i64().unwrap() > 0, "{out_b}");
        let da: String = conn.query_row(
            "SELECT MIN(date) FROM chunks WHERE file=?1", rusqlite::params![cjk], |r| r.get(0)).unwrap();
        assert_eq!(da, "2026-09-17", "84 行案型：落库 date 须为落款派生，不得是文件名片段");
        assert!(da.chars().all(|c| c.is_ascii_digit() || c == '-'), "date 不得含文件名字符: {da:?}");
        let (os_a, oe_a): (String, String) = conn.query_row(
            "SELECT COALESCE(MIN(occurred_start),''), COALESCE(MIN(occurred_end),'') FROM chunks WHERE file=?1",
            rusqlite::params![cjk], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((os_a.as_str(), oe_a.as_str()), ("2026-09-17", "2026-09-17"), "occurred 同源佐证");
        let db_: String = conn.query_row(
            "SELECT MIN(date) FROM chunks WHERE file=?1", rusqlite::params![pref], |r| r.get(0)).unwrap();
        assert_eq!(db_, "2026-10-05", "带前缀文件语义不变");
    }
}

/// refresh_kernel 原生链（进程内四步，替代旧导出中转链）：
/// memories/kg 直连 data 运行库 SQL 同步；chunks 走 inbox 自建（收养）；末尾实体共现重建。
pub(crate) fn refresh_kernel_native() -> Result<serde_json::Value, String> {
    let kernel = Connection::open(&kernel_db()).map_err(|e| e.to_string())?;
    let mut result = serde_json::json!({});
    // C-：四步原以 `?` 串联——memories 挂则 kg/chunks/entities 连坐停跑（当天内核同步全废）。
    // 改逐步降级：每步独立 catch，errors 记入返回值后继续后续步；schema DDL 随所属步下沉
    //（kg 表初始化挂不再殃及 memories 步）。kernel 连接打不开仍是致命（四步共用，无步可降）。
    let mut errors = serde_json::Map::<String, serde_json::Value>::new();
    // ── memories：data/memory.db → kernel（delta：同文复用向量，异文重嵌，源删同步删）──
    match (|| -> Result<(usize, usize, usize), String> {
        kernel.execute_batch(
            "CREATE TABLE IF NOT EXISTS memories(
               id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL, labels TEXT, status TEXT, vector BLOB,
               origin TEXT NOT NULL DEFAULT 'python', space_id TEXT NOT NULL DEFAULT 'default', rev INTEGER DEFAULT 1, source_ref TEXT);").map_err(|e| e.to_string())?;
        let src = Connection::open(data_file("memory.db")).map_err(|e| e.to_string())?;
        let rows: Vec<(String,String,String,String,f64,String,String,String)> = src.prepare(
            "SELECT id,title,content,type,importance,labels,status,COALESCE(space_id,'default') FROM memories")
            .and_then(|mut st| st.query_map([], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?,r.get(7)?)))
                .map(|it| it.filter_map(row_ok).collect())).map_err(|e| e.to_string())?;
        let mut same = 0usize;
        let del;
        let mut fresh: Vec<&(String,String,String,String,f64,String,String,String)> = vec![];
        for r in &rows {
            let cur: Option<String> = kernel.query_row(
                "SELECT content FROM memories WHERE id=?", [&r.0], |x| x.get(0)).inspect_err(qr_noise).ok();
            match cur {
                Some(c) if c == r.2 => {
                    kernel.execute("UPDATE memories SET title=?,type=?,importance=?,labels=?,status=?,space_id=? WHERE id=?",
                        rusqlite::params![r.1, r.3, r.4, r.5, r.6, r.7, r.0]).map_err(|e| e.to_string())?;
                    same += 1;
                }
                _ => fresh.push(r),
            }
        }
        // 源侧删除同步（只对 python 来源行；desktop 原生写入不参与源对账）
        kernel.execute_batch("CREATE TEMP TABLE src_ids(id TEXT PRIMARY KEY);").map_err(|e| e.to_string())?;
        for r in &rows {
            kernel.execute("INSERT OR IGNORE INTO src_ids VALUES(?1)", [&r.0]).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
        }
        del = kernel.query_row(
            "SELECT COUNT(*) FROM memories WHERE id NOT IN (SELECT id FROM src_ids) AND (origin IS NULL OR origin='python')",
            [], |x| x.get(0)).inspect_err(qr_noise).unwrap_or(0);
        kernel.execute(
            "DELETE FROM memories WHERE id NOT IN (SELECT id FROM src_ids) AND (origin IS NULL OR origin='python')",
            []).map_err(|e| e.to_string())?;
        kernel.execute_batch("DROP TABLE src_ids;").map_err(|e| e.to_string())?;
        if !fresh.is_empty() {
            // G1-fix-B：
            // 装载前置锁外（shared_embedder_ensure——坏 gguf → Err 落本步 errors 降级
            // 续跑，X2 口径），批嵌入换 embed_batch_shared 让锁通道（每 4 块取锁-嵌-
            // 放锁+冷却窗）——原整次持 EMBEDDER 锁，全库重嵌分钟级期间检索实体道
            // 排队=软冻结。unwrap_or_default 同 ：Err 仅装载失败、ensure 后理论
            // 空产出理论不可达（Err 仅装载失败且 ensure 已前置）；refresh 的 memories/kg 步不在 ——memories 步换血 DELETE 不打击 fresh 行（fresh id ∈ src_ids），嵌入失败无静默清空形态、下次 refresh 自然重试
            shared_embedder_ensure()?;
            let texts: Vec<String> = fresh.iter().map(|r| r.2.clone()).collect();
            let vectors = embed_batch_shared(&texts).unwrap_or_default();
            for (r, v) in fresh.iter().zip(&vectors) {
                kernel.execute("INSERT OR REPLACE INTO memories(id,title,content,type,importance,labels,status,vector,origin,space_id)
                    VALUES(?,?,?,?,?,?,?,?,'python',?)", rusqlite::params![r.0, r.1, r.2, r.3, r.4, r.5, r.6, vec_to_blob(v), r.7])
                    .map_err(|e| e.to_string())?;
            }
        }
        Ok((fresh.len(), same, del))
    })() {
        Ok((mem_new, mem_same, mem_del)) => {
            result["memories"] = serde_json::json!({"new": mem_new, "same": mem_same, "deleted": mem_del});
        }
        Err(e) => {
            log_event("warn", "refresh",
                &format!("refresh_kernel memories 步失败，降级跳过继续后续步: {e}"));
            errors.insert("memories".into(), serde_json::json!(e));
        }
    }
    // ── kg：库内 vector 回填（v8 单库化——原跨库镜像同步已废：同库自删自灌必须去掉）──
    // 存量缺向量的实体按 name+desc[:100] 重嵌（分批，Embedder 用法沿用原镜像段）。
    // kg 表并集 schema 初始化随本步下沉（原前置 `?` 会连坐 memories 步）
    match (|| -> Result<usize, String> {
        // kg 表统一走 kg_init_schema（并集 schema 单一出口，原镜像窄 DDL 移除防漂移）
        kg_init_schema(&kernel)?;
        // E5：pagerank 刷新从 GET 读路径（detect_communities）移交至此——
        // 图谱新鲜度由刷新链保障，C 端 GET 纯读不再触发真相源写
        if let Err(e) = refresh_pagerank() { log_event("warn", "pagerank", &format!("刷新链 pagerank 失败: {e}")); }
        let rows: Vec<(String, String)> = kernel.prepare(
            "SELECT name, COALESCE(desc,'') FROM kg_entities WHERE vector IS NULL")
            .and_then(|mut st| st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .map(|it| it.filter_map(row_ok).collect())).map_err(|e| e.to_string())?;
        if rows.is_empty() { return Ok(0); }
        // G1-fix-B：
        // 装载前置锁外（shared_embedder_ensure——坏 gguf → Err 落本步 errors 降级续跑，
        // X2 口径），批嵌入换 embed_batch_shared 让锁通道——原整次持 EMBEDDER 锁，
        // 全库重嵌分钟级期间检索实体道排队=软冻结。unwrap_or_default 同 ：Err
        // 空产出理论不可达（Err 仅装载失败且 ensure 已前置）；refresh 的 memories/kg 步不在 ——memories 步换血 DELETE 不打击 fresh 行（fresh id ∈ src_ids），嵌入失败无静默清空形态、下次 refresh 自然重试
        shared_embedder_ensure()?;
        let mut done = 0usize;
        for chunk in rows.chunks(64) {
            let texts: Vec<String> = chunk.iter()
                .map(|(n, d)| format!("{n} {}", d.chars().take(100).collect::<String>())).collect();
            let vectors = embed_batch_shared(&texts).unwrap_or_default();
            for ((n, _), v) in chunk.iter().zip(&vectors) {
                // AND vector IS NULL：防并发写侧已回填的重复覆盖
                kernel.execute("UPDATE kg_entities SET vector=? WHERE name=? AND vector IS NULL",
                    rusqlite::params![vec_to_blob(v), n]).map_err(|e| e.to_string())?;
            }
            done += chunk.len();
        }
        // 就地回填 vector 不改 kg_stamp（COUNT/MAX(rowid) 盲区，见 kg_stamp 注）
        // 回填前 NULL 向量行不参与 entity 车道打分，回填后参与，必须标脏重灌。
        if done > 0 { kg_resident_mark_reload(); }
        Ok(done)
    })() {
        Ok(kg_embedded) => {
            result["kg"] = serde_json::json!({"entities_embedded": kg_embedded});
        }
        Err(e) => {
            log_event("warn", "refresh",
                &format!("refresh_kernel kg 步失败，降级跳过继续后续步: {e}"));
            errors.insert("kg".into(), serde_json::json!(e));
        }
    }
    // ── chunks：inbox 自建（收养）──
    match ingest_inbox_native() {
        Ok(chunks) => { result["chunks"] = chunks; }
        Err(e) => {
            log_event("warn", "refresh",
                &format!("refresh_kernel chunks 步失败，降级跳过继续后续步: {e}"));
            errors.insert("chunks".into(), serde_json::json!(e));
        }
    }
    // ── entities：共现重建（entities_rebuild 直返 Value 无 Result，无 Err 可降级；
    // 其内部 panic 由 native_job_body 的 catch_unwind 兜底）──
    result["entities"] = entities_rebuild();
    // ── ：alias 互灌重算（retrieval.alias_bridge=true 时随 refresh 自动跑；
    // 手动入口 st-kernel alias-rebuild / 队列 kind=alias_rebuild 不受闸约束）──
    if alias_bridge_enabled() {
        match alias_rebuild_native() {
            Ok(v) => { result["alias"] = v; }
            Err(e) => {
                log_event("warn", "refresh",
                    &format!("refresh_kernel alias 步失败，降级跳过: {e}"));
                errors.insert("alias".into(), serde_json::json!(e));
            }
        }
    }
    // per-step ok/errors 出口：半成功仍 Ok（done 落账不触发重排——半成功重跑无收益），
    // errors 明细随 result 进 jobs.log / refresh-native 输出可查。
    // 实质步（memories+chunks）全灭时不再伪装 done——返回 Err 走 failed+timer 补排，
    // 否则当天索引/镜像零更新而 UI 显示成功。
    let fatal = errors.contains_key("memories") && errors.contains_key("chunks");
    if !errors.is_empty() { result["errors"] = serde_json::Value::Object(errors); }
    if fatal {
        return Err(format!("refresh 实质步全灭（memories+chunks）：{:?}",
            result["errors"].to_string()));
    }
    Ok(result)
}

// ═══ ：自 agent.rs 搬入 remember_core_src（保持原有行为；remember_core/
// conn.rs/lib.rs 消费方经根部 glob 与 crate:ingest: 引用，实体落地走
// agent.rs 的 remember_core_event 不动）═══
/// remember 核心（extraction 复用）：嵌入 + 0.92 查重 + 写入；返回 ok/duplicate。
/// 记忆写入核心；source_ref 记录来源（如 corpus/inbox/<file>#message-N），供 derivations 证据链回跳。
/// event_date 记事情发生日（双时间戳；空=同 created_at 记录日）。
pub(crate) fn remember_core_src(emb: &mut Embedder, content: &str, title: &str,
                 mtype: &str, imp: f64, cap: f64, source_ref: &str, owner: &str) -> serde_json::Value {
    crate::memory::write::remember_core_src(emb, content, title, mtype, imp, cap, source_ref, owner)
}

// ═══ W3 记忆管道批量嵌入：改造点一致性/吞吐测试 ═══
// 本模块真实模型直跑（llama Metal），默认 #[ignore]——常规套件保持不加载真 Embedder
// （既有口径：ST_HOME 钉临时目录防退出析构撞 llama.cpp 断言）。显式验证：
// cd desktop && cargo test --bin st-kernel w3_ -- --ignored --test-threads=1
// 无模型/ST_HOME 已设时本模块测试打印跳过说明后直接通过（不阻塞常规绿盘）。
// Embedder 在测试内 std:mem:forget 永不 Drop，对齐 llama_backend OnceLock 常驻范式。
pub(crate) mod w3_batch_embed_tests {
    use super::*;
    // 仅 #[test] 函数体引用的项就地导入（本模块未挂 cfg(test) 恒编译，
    // test 体在非 test 编译下被剥离，故 use 行须随 #[cfg(test)] 门控）
    #[cfg(test)]
    use crate::agent::source_distill_core;
    #[cfg(test)]
    use crate::obs::uuid_v4;

#[allow(dead_code)] // 仅供测试或独立二进制使用。
    fn w3_real_model_ready() -> bool {
        if std::env::var_os("ST_HOME").is_some() {
            eprintln!("[w3] 跳过：ST_HOME 已设（无法定位生产 gguf）；验证须在 desktop/ 裸环境跑 --ignored");
            return false;
        }
        if !Path::new(&gguf_path()).exists() {
            eprintln!("[w3] 跳过：未找到 {}；下载检索模型后复跑", gguf_path());
            return false;
        }
        true
    }

    /// 确定性样本（无 rng）：CJK/ASCII/数字混合，长度 20~200 字符。
    /// 加 index 防重复串——重复文本在批内/批间仍应同值（embed 确定性），不碍逐位断言。
#[allow(dead_code)] // 仅供测试或独立二进制使用。
    fn w3_sample_text(i: usize) -> String {
        if i % 3 == 0 {
            format!("规则{i}：当请求并发超过 {i}00 QPS 且优先级为 P{i} 时，启用限流保护，参考编号 DOC-200{i}，有效期至 2026-12-31。")
        } else if i % 3 == 1 {
            format!("Decision {i}: we migrate the embedding pipeline to batched writes because throughput matters; ticket W3, revision {i}.")
        } else {
            format!("事故复盘 {i}：长文本一次入 batch 顶穿 n_batch 会 GGML_ASSERT abort；分批 decode 后 LAST 池化口径不变（样例 {i}）。")
        }
    }

    #[test]
    #[ignore]
    fn w3_batch_vs_per_item_bitwise_10texts() {
        if !w3_real_model_ready() { return; }
        let texts: Vec<String> = (0..10).map(w3_sample_text).collect();
        // 装载失败跳过对拍（真实模型门已过仍可能坏文件，不 panic 测试进程）
        let Ok(mut emb) = Embedder::load() else {
            eprintln!("[w3] 模型装载失败，跳过真实模型对拍"); return; };
        // 基准：逐条（旧调用点形态 embed(&[one]).remove(0)）
        let per_item: Vec<Vec<f32>> = texts.iter()
            .map(|t| emb.embed(&[t.clone()]).remove(0)).collect();
        // 批量（改造后形态）
        let batched = emb.embed(&texts);
        assert_eq!(batched.len(), per_item.len());
        for (i, (b, p)) in batched.iter().zip(per_item.iter()).enumerate() {
            assert_eq!(b, p, "第 {i} 条批量 vs 逐条向量必须逐位一致");
        }
        // 三改造点形态等价性复证（10 条各一遍）：
        // 点1 crystal_native 旧形 rows.iter.map(embed(&[one])) vs 新形 embed(&texts)
        let crystal_old: Vec<Vec<f32>> = texts.iter()
            .map(|t| emb.embed(&[t.clone()]).remove(0)).collect();
        let crystal_new = emb.embed(&texts);
        assert_eq!(crystal_new, crystal_old, "crystal 形态逐位一致");
        // 点2 compact_memories_native 旧形 for 循环逐条 embed 后 vec_to_blob vs 新形批量后 blob
        let compact_old: Vec<Vec<u8>> = texts.iter()
            .map(|t| vec_to_blob(&emb.embed(&[t.clone()]).remove(0))).collect();
        let compact_new: Vec<Vec<u8>> = emb.embed(&texts).iter().map(|v| vec_to_blob(v)).collect();
        assert_eq!(compact_new, compact_old, "compact 形态逐位一致");
        // 点3 process_document 旧形 remember_core(逐条 embed) vs 新形批量后 remember_event_persist
        // 同型子断言：批量向量 == 逐条向量（持久化半区入参透传，不改变数值）
        let pd_old: Vec<Vec<f32>> = texts.iter()
            .map(|t| emb.embed(&[t.clone()]).remove(0)).collect();
        let pd_new = emb.embed(&texts);
        assert_eq!(pd_new, pd_old, "process_document 形态逐位一致");
        std::mem::forget(emb); // 规避退出析构 llama.cpp 断言（llama_backend OnceLock 同范式）
    }

    #[test]
    #[ignore]
    fn w3_distill_core_batched_vectors_bitwise_10files() {
        if !w3_real_model_ready() { return; }
        let dir = std::env::temp_dir().join(format!("st_w3d_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        // 不钉 ST_HOME（gguf 探测须命中生产模型）；mc/kc 入参化连接不碰运行库
        let mc = Connection::open(dir.join("memory.db")).unwrap();
        mc.execute_batch("CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT,
            type TEXT, importance REAL, labels TEXT, source_ref TEXT, created_at TEXT,
            status TEXT, owner TEXT, claim_status TEXT, space_id TEXT)").unwrap();
        let kc = Connection::open(dir.join("kernel.db")).unwrap();
        kc.execute_batch("CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT,
            type TEXT, importance REAL, labels TEXT, status TEXT, vector BLOB,
            origin TEXT, space_id TEXT, rev INTEGER)").unwrap();
        // 装载失败跳过对拍（不 panic 测试进程）
        let Ok(mut emb) = Embedder::load() else {
            eprintln!("[w3] 模型装载失败，跳过真实模型对拍"); return; };
        for i in 0..10 {
            let content = w3_sample_text(i + 100);
            let cands = serde_json::json!([
                {"title": format!("结论{i}A"), "content": content, "value": "high"},
                {"title": format!("结论{i}B"), "content": format!("低价值闲聊 {i}"), "value": "low"},
            ]);
            let r = source_distill_core(&mc, &kc, &format!("w3doc{i}.md"), Some(cands));
            assert_eq!(r["kept"], serde_json::json!(1), "第 {i} 文件应保留 1 条（low 被门控）");
            // 检索面落库 blob == 直接逐条 embed 同文本（旧形）逐位一致
            let mid: String = mc.query_row(
                "SELECT id FROM memories WHERE source_ref=?", [&format!("lib-distill:w3doc{i}.md")],
                |x| x.get(0)).unwrap();
            let blob: Vec<u8> = kc.query_row(
                "SELECT vector FROM memories WHERE id=?", [&mid], |x| x.get(0)).unwrap();
            let per_item = vec_to_blob(&emb.embed(&[content]).remove(0));
            assert_eq!(blob, per_item, "第 {i} 文件落库向量与逐条嵌入必须逐位一致");
        }
        std::mem::forget(emb);
    }

    #[test]
    #[ignore]
    fn w3_throughput_100texts_batch_vs_per_item() {
        if !w3_real_model_ready() { return; }
        let texts: Vec<String> = (0..100).map(w3_sample_text).collect();
        // 装载失败跳过吞吐对拍（不 panic 测试进程）
        let Ok(mut emb) = Embedder::load() else {
            eprintln!("[w3] 模型装载失败，跳过真实模型对拍"); return; };
        // 预热一次（首条含 Metal kernel 编译/缓存，不进计时口径）
        let warm = emb.embed(&["预热文本 warmup".to_string()]);
        assert_eq!(warm.len(), 1);
        // 改造前形态：逐条 embed(&[one]) ×100（crystal/compact/distill/process_document 旧形）
        let t0 = std::time::Instant::now();
        let old_n = texts.iter().map(|t| emb.embed(&[t.clone()]).remove(0)).count();
        let t_old = t0.elapsed();
        // 改造后形态：一次 embed(&texts)
        let t1 = std::time::Instant::now();
        let new_vecs = emb.embed(&texts);
        let t_new = t1.elapsed();
        eprintln!("[w3] 100 条 · 逐条形态(旧): {:?} · 批量形态(新): {:?} · 加速比 {:.3}x",
            t_old, t_new, t_old.as_secs_f64() / t_new.as_secs_f64().max(1e-9));
        assert_eq!(old_n, 100);
        assert_eq!(new_vecs.len(), 100);
        // 抽 3 条复核两形态逐位一致（吞吐跑里的向量子集抽查）
        for i in [0usize, 49, 99] {
            let per_item = emb.embed(&[texts[i].clone()]).remove(0);
            assert_eq!(new_vecs[i], per_item, "第 {i} 条吞吐样本逐位复核失败");
        }
        std::mem::forget(emb);
    }
}

// ════ （WeKnora 吸收 ）：新分块嵌入面包屑接缝测试 ════
// 向量召回只看分块文本本身，同名概念跨文档/章节无法消歧——吸收 WeKnora 方案：
// **嵌入输入**带「文件名 > 章节」面包屑前缀（提升向量语境），**入库 text 列保持
// 原文本纯净**（显示不受污染）。夹具断言三件套：
// ① 新入库 chunk 的向量输入含面包屑（捕获式假 embed 抓取实参首行）
// ② text 列不含面包屑（正文原样）
// ③ 无 section 文档降级为仅文件名前缀。
// env 纪律：ST_HOME_TEST_LOCK 全程锁 + ST_HOME 钉临时目录，Drop 守卫清目录不摘 env
// （粘性口径，摘 ST_HOME 开未钉窗口毒化并行——X2 教训），禁止裸 remove_var。
#[cfg(test)]
pub(crate) mod w1_breadcrumb_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;
    use crate::obs::uuid_v4;

    /// W1 夹具守卫：持锁全程 + Drop 清临时目录（票 H 改粘性口径：不摘 ST_HOME——
    /// 摘了开「未钉窗口」，并行无锁测试撞 G6 守卫 panic，X2 教训/rules_api t3 观测表明）
    struct W1Env {
        _g: std::sync::MutexGuard<'static, ()>,
        dir: std::path::PathBuf,
    }
    impl Drop for W1Env {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// 钉 ST_HOME=<dir>/home（inbox=<dir>/corpus/inbox、kernel.db=<dir>/home/kernel.db）
    /// 并预建编排所需最小 schema（chunks 全列 + ledger + anomalies，t13 同款）
    fn w1_env(tag: &str) -> W1Env {
        let g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_w1_{tag}_{}", &uuid_v4()[..8]));
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(dir.join("corpus/inbox")).unwrap();
        std::env::set_var("ST_HOME", home.to_str().unwrap());
        let conn = Connection::open(home.join("kernel.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS chunks(
               id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT,
               occurred_start TEXT, occurred_end TEXT, text TEXT, vector BLOB, vector_i8 BLOB,
               origin TEXT NOT NULL DEFAULT 'python', alias_tokens TEXT,
               space_id TEXT NOT NULL DEFAULT 'default');
             CREATE TABLE IF NOT EXISTS ingest_ledger(
               file TEXT PRIMARY KEY, sig TEXT, updated_at TEXT);
             CREATE TABLE IF NOT EXISTS ingest_anomalies(
               id INTEGER PRIMARY KEY AUTOINCREMENT, time TEXT, source TEXT, path TEXT,
               reason TEXT, stage TEXT, resolved_at TEXT NOT NULL DEFAULT '');").unwrap();
        W1Env { _g: g, dir }
    }

    fn chunk_texts(conn: &Connection, file: &str) -> Vec<String> {
        conn.prepare("SELECT text FROM chunks WHERE file=?1")
            .and_then(|mut st| st.query_map(rusqlite::params![file], |r| r.get::<_, String>(0))
                .map(|it| it.filter_map(row_ok).collect()))
            .unwrap()
    }

    /// ①+②：reprocess 接缝——嵌入输入首行=「文件名去.md > section 末段」面包屑，
    /// 入库 text 列保持原文本纯净（不含面包屑）
    #[test]
    fn w1_reprocess_embed_input_breadcrumb_text_column_pure() {
        let env = w1_env("reproc");
        let name = "2026-10-22-w1-doc.md";
        std::fs::write(env.dir.join("corpus/inbox").join(name),
            "---\ntype: design\ndate: 2026-10-22\n---\n\n# 顶层设计\n\n## 限流链路\n\n面包屑验证正文：同名概念需要文件与章节语境才能消歧。\n").unwrap();
        let mut captured: Vec<String> = Vec::new();
        let out = reprocess_file_with(None, name, |texts| {
            captured = texts.to_vec();
            texts.iter().map(|t| vec![t.len() as f32, 1.0]).collect()
        }).unwrap();
        let n = out["chunks"].as_i64().unwrap();
        assert!(n > 0, "须有块入库: {out}");
        assert_eq!(captured.len(), n as usize, "嵌入输入条数=入库块数");
        // ① 向量输入带面包屑：首行恰为「-w1-doc > 限流链路」（> 后末段）
        for t in &captured {
            let first = t.lines().next().unwrap_or_default();
            assert_eq!(first, "2026-10-22-w1-doc > 限流链路",
                "嵌入输入首行须为面包屑: {t:?}");
            assert!(t.contains('\n'), "面包屑与正文以换行分隔: {t:?}");
        }
        // ② text 列纯净：不含面包屑（文件名前缀不出现在任何入库正文里）
        let conn = Connection::open(env.dir.join("home/kernel.db")).unwrap();
        let rows = chunk_texts(&conn, name);
        assert_eq!(rows.len(), n as usize, "入库块数与申报一致");
        for t in &rows {
            assert!(!t.contains("2026-10-22-w1-doc > "), "text 列不得混入面包屑: {t:?}");
            assert!(!t.starts_with("2026-10-22-w1-doc"), "text 列不得带文件名前缀: {t:?}");
            assert!(t.contains("面包屑验证正文"), "正文原样入库: {t:?}");
        }
    }

    /// ①+②：ingest_session_core 接缝（lib.rs）——会话新分块嵌入输入带
    /// 「会话文件名 > 消息段标题」面包屑，text 列纯净
    #[test]
    fn w1_session_core_embed_input_breadcrumb_text_column_pure() {
        let env = w1_env("session");
        let messages = vec![
            serde_json::json!({"role": "user", "content": "第一条会话消息：面包屑接缝验证的正文内容一"}),
            serde_json::json!({"role": "assistant", "content": "回复正文内容二：会话分块应带面包屑前缀"}),
        ];
        let mut captured: Vec<String> = Vec::new();
        let (file, n) = crate::ingest_session_core("zcode", "w1breadcrumb99",
            &serde_json::json!({}), &messages, "default", |texts| {
                captured = texts.to_vec();
                texts.iter().map(|_| vec![0.5f32, 1.0]).collect()
            }).unwrap();
        let stem = file.strip_suffix(".md").unwrap_or(&file).to_string();
        assert!(n > 0, "会话须产块: {file} n={n}");
        assert_eq!(captured.len(), n as usize, "嵌入输入条数=入库块数（消息互异无去重）");
        for t in &captured {
            let first = t.lines().next().unwrap_or_default();
            assert!(first.starts_with(&stem), "会话嵌入输入首行须带文件名: {first:?} stem={stem}");
            assert!(first.contains(" > "), "面包屑须含章节段: {first:?}");
            assert!(t.contains('\n'), "面包屑与正文以换行分隔: {t:?}");
        }
        assert!(captured.iter().any(|t|
                t.lines().next().unwrap_or_default().ends_with("👤 user")),
            "用户消息块的面包屑末段须为消息标题（## 👤 user 形态）: {captured:?}");
        // ② text 列纯净
        let conn = Connection::open(env.dir.join("home/kernel.db")).unwrap();
        let rows = chunk_texts(&conn, &file);
        assert_eq!(rows.len(), n as usize, "入库块数与申报一致");
        for t in &rows {
            assert!(!t.contains(&format!("{stem} > ")), "text 列不得混入面包屑: {t:?}");
            assert!(!t.starts_with(&stem), "text 列不得带文件名前缀: {t:?}");
        }
    }

    /// ③ 无 section 降级：无井号标题的文档面包屑仅文件名（无「 > 」段）
    #[test]
    fn w1_no_section_doc_breadcrumb_filename_only() {
        let env = w1_env("flat");
        let name = "2026-10-22-w1-flat.md";
        std::fs::write(env.dir.join("corpus/inbox").join(name),
            "---\ntype: note\ndate: 2026-10-22\n---\n\n无标题文档正文：没有任何井号标题行，section 为空。\n").unwrap();
        let mut captured: Vec<String> = Vec::new();
        reprocess_file_with(None, name, |texts| {
            captured = texts.to_vec();
            texts.iter().map(|t| vec![t.len() as f32, 1.0]).collect()
        }).unwrap();
        assert!(!captured.is_empty(), "无标题文档仍须产块");
        for t in &captured {
            let first = t.lines().next().unwrap_or_default();
            assert_eq!(first, "2026-10-22-w1-flat",
                "section 空 → 面包屑仅文件名去.md: {first:?}");
        }
    }

    /// 纯形态矩阵：> 后末段截取 / 40 字截断 / 无 .md 后缀 / 空 section 与空末段降级
    #[test]
    fn w1_breadcrumb_form_matrix() {
        assert_eq!(chunk_breadcrumb("doc.md", "一级 > 二级 > 三级"), "doc > 三级",
            "取 > 后末段（最深层标题）");
        assert_eq!(chunk_breadcrumb("doc.md", "单级标题"), "doc > 单级标题",
            "单级 section 无 > 原样作末段");
        assert_eq!(chunk_breadcrumb("doc.md", ""), "doc", "section 空 → 仅文件名");
        assert_eq!(chunk_breadcrumb("notes.txt", "节"), "notes.txt > 节",
            "无 .md 后缀的文件名原样保留");
        assert_eq!(chunk_breadcrumb("2026-10-22-w1-doc.md", "顶层 > 限流链路"),
            "2026-10-22-w1-doc > 限流链路", "标准格式样例");
        assert_eq!(chunk_breadcrumb("doc.md", &"标".repeat(60)),
            format!("doc > {}", "标".repeat(40)), "末段超 40 字截断到 40");
        let exact: String = "字".repeat(40);
        assert_eq!(chunk_breadcrumb("doc.md", &exact), format!("doc > {exact}"),
            "恰 40 字不截");
        assert_eq!(chunk_breadcrumb("doc.md", "a > "), "doc",
            "末段空（防御）降级为仅文件名");
    }
}

/// ═══ 按文件删 chunks 补 space 谓词 ═══
/// 评审修正评估落地：ingest.rs 两处换血 DELETE（CLI ingest / reprocess）补
/// `space_id='default'` 谓词——本族 INSERT 不带 space_id 列恒落列缺省 default，
/// 「各删各的」与 G-15 会话路径同款口径：身份上传的同名文件块
/// （space_id=alpha/beta， 后合法共存态）不得被 root 全量重扫/修复路径
/// 连坐清空拖回 default。memhealth.rs 队列通道同型（锚在彼文件）；
/// api_native.rs:1014/1310 评估为不补（sha8 内容哈希命名 + kb 守卫闭环，见票报告）。
#[cfg(test)]
mod fix9_space_scoped_swap_tests {
    use super::*;
    use crate::obs::uuid_v4;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// ST_HOME=$dir/home ⇒ kernel.db/corpus 同 h4 夹具；chunks 表带 space_id 列
    ///（对齐 conn.rs v5 生产 DDL；自举 DDL 同步对齐见 ingest_inbox_native）。
    struct Fx9Env {
        _g: std::sync::MutexGuard<'static, ()>,
        dir: std::path::PathBuf,
    }
    fn fx9(tag: &str) -> (Fx9Env, Connection) {
        let g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_fix9_{tag}_{}", &uuid_v4()[..8]));
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(dir.join("corpus/inbox")).unwrap();
        std::env::set_var("ST_HOME", home.to_str().unwrap());
        let conn = Connection::open(home.join("kernel.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS chunks(
               id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT,
               text TEXT, vector BLOB, vector_i8 BLOB, origin TEXT NOT NULL DEFAULT 'python',
               space_id TEXT NOT NULL DEFAULT 'default');
             CREATE TABLE IF NOT EXISTS ingest_ledger(
               file TEXT PRIMARY KEY, sig TEXT, updated_at TEXT);
             CREATE TABLE IF NOT EXISTS ingest_anomalies(
               id INTEGER PRIMARY KEY AUTOINCREMENT, time TEXT, source TEXT, path TEXT,
               reason TEXT, stage TEXT, resolved_at TEXT NOT NULL DEFAULT '');").unwrap();
        (Fx9Env { _g: g, dir }, conn)
    }
    impl Drop for Fx9Env {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dir); }
    }

    fn fake_embed(texts: &[String]) -> Vec<Vec<f32>> {
        texts.iter().map(|t| vec![t.len() as f32, 1.0]).collect()
    }

    /// 行为级红绿（reprocess 接缝可注假嵌入；CLI/队列通道因 Embedder:load 硬依赖
    /// 不可注入，W3 先例由静态检查 + 本同型接缝覆盖）：换血只清 default 自己的块，
    /// 身份空间（alpha）同名块保留——红=旧无谓词 DELETE 把 alpha 连坐清空。
    #[test]
    fn fix9_reprocess_swap_scoped_to_default_space() {
        let (_e, conn) = fx9("reproc");
        let name = "2026-10-26-fix9-doc.md";
        std::fs::write(std::path::Path::new(&crate::queue::corpus_inbox_dir()).join(name),
            "---\ntype: design\ndate: 2026-10-26\n---\n\n# FIX9\n\n熔断策略正文，足够分块的可见内容。\n").unwrap();
        // 预置：default 旧块（root 语料）+ alpha 身份块（同文件名跨空间共存， 后合法态）
        conn.execute("INSERT INTO chunks(file,section,type,date,text,space_id) \
                      VALUES(?1,'旧','design','2026-10-26','旧块残留','default')",
            rusqlite::params![name]).unwrap();
        conn.execute("INSERT INTO chunks(file,section,type,date,text,space_id) \
                      VALUES(?1,'身份','design','2026-10-26','身份空间块','alpha')",
            rusqlite::params![name]).unwrap();
        let out = reprocess_file_with(None, name, fake_embed).unwrap();
        assert_eq!(out["ok"], serde_json::json!(true), "{out}");
        let alpha: i64 = conn.query_row(
            "SELECT COUNT(*) FROM chunks WHERE file=?1 AND space_id='alpha'",
            rusqlite::params![name], |r| r.get(0)).unwrap();
        assert_eq!(alpha, 1, "红=无 space_id 谓词时身份空间块被连坐清空；绿=各删各的保留 alpha: {out}");
        let dflt: i64 = conn.query_row(
            "SELECT COUNT(*) FROM chunks WHERE file=?1 AND space_id='default'",
            rusqlite::params![name], |r| r.get(0)).unwrap();
        assert!(dflt > 0, "default 块照常换血重灌: {out}");
        // 同空间幂等替换语义不变（t4/h4 既有锚同款）
        let out2 = reprocess_file_with(None, name, fake_embed).unwrap();
        let dflt2: i64 = conn.query_row(
            "SELECT COUNT(*) FROM chunks WHERE file=?1 AND space_id='default'",
            rusqlite::params![name], |r| r.get(0)).unwrap();
        assert_eq!(dflt2, dflt, "default 换血须幂等（重灌不叠加）: {out2}");
    }

    /// 静态检查（CLI ingest / reprocess 两处换血 DELETE 均须带谓词；队列通道锚在
    /// memhealth.rs）。Embedder:load 硬依赖不可注入，/api_native 503 锚同款手法。
    /// concat! 分段拼接防锚自匹配（include_str! 含本测试源码，整串字面量会自计数）。
    #[test]
    fn fix9_ingest_swap_deletes_carry_space_predicate() {
        let src = include_str!("ingest.rs");
        let pat = concat!("DELETE FROM chunks WHERE file=?", " AND space_id=?");
        let n = src.matches(pat).count();
        assert_eq!(n, 2, "ingest.rs 两处换血 DELETE（CLI ingest / reprocess）均须带 space_id=? 谓词，实见 {n}");
    }

    /// 带 `space: sp_ws` frontmatter 的 inbox 文档重灌时只更新 sp_ws，
    /// 不得回流 default；无 space frontmatter 的仍走 default（保 隔离语义）。
    #[test]
    fn session_route_reprocess_preserves_frontmatter_space() {
        let (_e, conn) = fx9("t4sp");
        let name = "2026-12-07-session-zcode-t4sp.md";
        std::fs::write(std::path::Path::new(&crate::queue::corpus_inbox_dir()).join(name),
            "---\nsource: session_zcode\ntype: session\ndate: 2026-12-07\nspace: sp_ws\n---\n\n# 会话\n\n工作空间会话正文，足够分块的可见内容。\n").unwrap();
        conn.execute("INSERT INTO chunks(file,section,type,date,text,space_id) \
                      VALUES(?1,'旧','session','2026-12-07','旧块','sp_ws')",
            rusqlite::params![name]).unwrap();
        let out = reprocess_file_with(None, name, fake_embed).unwrap();
        assert_eq!(out["ok"], serde_json::json!(true), "{out}");
        let sp_ws: i64 = conn.query_row(
            "SELECT COUNT(*) FROM chunks WHERE file=?1 AND space_id='sp_ws'",
            rusqlite::params![name], |r| r.get(0)).unwrap();
        let dflt: i64 = conn.query_row(
            "SELECT COUNT(*) FROM chunks WHERE file=?1 AND space_id='default'",
            rusqlite::params![name], |r| r.get(0)).unwrap();
        assert!(sp_ws > 0, "sp_ws 空间块须重灌更新: {out}");
        assert_eq!(dflt, 0, "带 space: sp_ws 的会话不得回流 default: {out}");

        // ingest_doc_space 纯函数边界
        let mut m = std::collections::HashMap::new();
        assert_eq!(ingest_doc_space(&m), "default");
        m.insert("space".into(), "  ".into());
        assert_eq!(ingest_doc_space(&m), "default");
        m.insert("space".into(), " sp_ws ".into());
        assert_eq!(ingest_doc_space(&m), "sp_ws");
    }
}

// ═══ G1-fix-B：refresh 批嵌入让锁通道测试锚 ═══
// env 纪律同 fix9/w1：ST_HOME_TEST_LOCK 全程锁 + ST_HOME 钉临时目录 + Drop 清目录不摘 env。
// 锚点照 /x2_embed_batch_shared_bad_gguf_errs 先例：refresh 路径坏 gguf → Err 可读
//（memories 步落 errors 明细降级、chunks 步续跑不连坐）；让锁时序机制面在 obs.rs
// batch_yield_slices 注入式核心上已验，此处不重复（真 Embedder 不可注入，W3 先例口径）。
#[cfg(test)]
mod g1fix_refresh_embed_tests {
    use super::*;
    use crate::obs::uuid_v4;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    struct G1Env {
        _g: std::sync::MutexGuard<'static, ()>,
        dir: std::path::PathBuf,
    }
    impl Drop for G1Env {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dir); }
    }

    /// 钉 ST_HOME=<dir>/home + 坏 gguf 占位 + 源 memory.db 一行 fresh 记忆
    ///（kernel.db 各步自举建表，无需预建 schema）
    fn g1_env(tag: &str) -> G1Env {
        let g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_g1fix_{tag}_{}", &uuid_v4()[..8]));
        let home = dir.join("home");
        std::fs::create_dir_all(home.join("models")).unwrap();
        std::fs::create_dir_all(dir.join("corpus/inbox")).unwrap();
        std::env::set_var("ST_HOME", home.to_str().unwrap());
        std::fs::write(home.join("models/Qwen3-Embedding-0.6B-Q4_K_M-imat.gguf"),
            b"g1fix corrupt gguf placeholder: not a real model file").unwrap();
        let src = Connection::open(home.join("memory.db")).unwrap();
        src.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, type TEXT,
               importance REAL, labels TEXT, status TEXT, space_id TEXT);").unwrap();
        src.execute("INSERT INTO memories VALUES('g1m1','标题','内容正文','fact',0.5,'','active','default')", []).unwrap();
        G1Env { _g: g, dir }
    }

    /// refresh 路径坏 gguf → memories 步装载 Err 可读落 errors 明细（X2 口径：Err
    /// 上抛非 panic）、chunks 步降级续跑不连坐、整体不 fatal（仅 memories 灭不成 fatal）。
    #[test]
    fn g1fix_refresh_bad_gguf_memories_step_errs_readably() {
        let _env = g1_env("badgguf");
        let r = refresh_kernel_native().expect("仅 memories 步降级，整体须 Ok 非 Err");
        let mem_err = r["errors"]["memories"].as_str()
            .expect("memories 步 Err 须落 result.errors.memories 明细");
        assert!(mem_err.contains("gguf 加载失败"), "Err 须可读且指出加载失败: {mem_err}");
        assert!(r.get("chunks").is_some(), "chunks 步须降级续跑不连坐: {r}");
        // X2 None 语义：装载失败单例保持 None，供下次 refresh 自然重试
        assert!(crate::obs::shared_embedder().lock().unwrap_or_else(|e| e.into_inner()).is_none(),
            "装载失败后嵌入器单例须保持 None");
    }
}
