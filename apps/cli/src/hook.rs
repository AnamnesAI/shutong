//! st-cli 钩子事件处理（ 二批）：SessionStart 上下文注入 / UserPromptSubmit
//! 记忆召回 / Stop 会话归档——stdin JSON 进、additionalContext 出（stdout 恒干净）。
//! 自 cli.rs 搬移，零行为变化。

use std::io::Read;

use serde_json::{json, Value};

use crate::Args;
use crate::client::{base, get, mcp_call, post, post_with_headers};
use crate::session_scan;
use crate::die;

// ── 二批：钩子事件处理器（stdin JSON → additionalContext 注入 / 归档）──
/// SessionStart/UserPromptSubmit 注入上限（沿用既有上限）
const HOOK_CONTEXT_CAP: usize = 6000;

/// UserPromptSubmit 召回触发词（旧版仅英文，团队中文场景扩充双语）
/// 英文词按词界匹配——子串判定会把 asynchronous 误触 sync、prehistory 误触 history
#[cfg_attr(not(test), allow(dead_code))]
fn recall_triggered(prompt: &str) -> bool {
    recall_triggered_with_entities(prompt, &[])
}

/// Smart hook recall trigger: combines bilingual keywords with deterministic code/error/entity signals.
fn recall_triggered_with_entities(prompt: &str, entities: &[String]) -> bool {
    const EN: &[&str] = &["previous", "prior", "history", "remember", "remind", "decision", "decided",
        "regression", "release", "connector", "sync", "hook", "thread", "memory", "context", "incident", "review",
        "rollback", "migration", "idempotent", "isolation", "schema", "postmortem", "architecture", "auth"];
    const EN_PHRASES: &[&str] = &["circuit breaker", "rate limit"];
    const ZH: &[&str] = &["记得", "记忆", "以前", "之前", "历史", "上次", "上回", "早先", "先前",
        "老规矩", "规则", "事故", "复盘", "评审", "回顾", "教训", "踩过", "惯例", "约定",
        "发版", "发布", "查一下", "查下", "架构",
        "隔离", "鉴权", "链路", "回滚", "迁移", "熔断", "幂等", "选型", "规范"];
    let trimmed = prompt.trim();
    if trimmed.is_empty() {
        return false;
    }
    if ZH.iter().any(|k| trimmed.contains(k)) {
        return true;
    }
    if trimmed.chars().count() < 4 {
        return false;
    }
    let lp = trimmed.to_lowercase();
    let word_at = |i: usize, len: usize| -> bool {
        let before_ok = lp[..i].chars().next_back().map_or(true, |c| !c.is_ascii_alphanumeric());
        let after_ok = lp[i + len..].chars().next().map_or(true, |c| !c.is_ascii_alphanumeric());
        before_ok && after_ok
    };
    let is_generic_diff_qa = lp.starts_with("what is the difference between ")
        || lp.starts_with("explain the difference between ");
    if !is_generic_diff_qa
        && EN.iter().chain(EN_PHRASES.iter()).any(|k| lp.match_indices(k).any(|(i, _)| word_at(i, k.len())))
    {
        return true;
    }
    // Engineering & diagnostic signals: file paths/extensions, error prefixes, tickets, snake_case/CamelCase.
    const FILE_EXTS: &[&str] = &[
        ".rs", ".ts", ".tsx", ".js", ".jsx", ".py", ".go", ".java",
        ".sql", ".toml", ".yml", ".yaml", ".json", ".sh", ".md",
    ];
    let has_file_ext = trimmed
        .split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '(' | ')' | '[' | ']' | '"' | '\'' | '`'))
        .any(|tok| {
            let clean = tok.trim_end_matches(|c: char| matches!(c, '.' | ':' | '!' | '?')).to_ascii_lowercase();
            if clean.contains("://") || clean.starts_with("www.") || clean == "docs.rs" {
                return false;
            }
            FILE_EXTS.iter().any(|ext| {
                clean.ends_with(ext)
                    && clean.len() > ext.len()
                    && clean[..clean.len() - ext.len()]
                        .chars()
                        .next_back()
                        .map_or(false, |c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            })
        });
    if has_file_ext {
        return true;
    }
    const ERR_SIGNALS: &[&str] = &[
        "err_", "sqlite_", "panic", "traceback", "exception", "timeout",
        "exit code", "http error", "http 500", "http 502", "http 503", "http 504",
        "400 bad request", "401 unauthorized", "403 forbidden", "404 not found",
        "429 too many", "500 internal", "502 bad", "503 service", "504 gateway",
        "ticket-", "mem_", "pr #",
    ];
    if ERR_SIGNALS.iter().any(|sig| lp.contains(sig)) {
        return true;
    }
    for tok in trimmed.split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '(' | ')' | '[' | ']' | '"' | '\'' | '`')) {
        if tok.len() < 5 {
            continue;
        }
        // snake_case identifier (e.g. session_index, kg_relations)
        if tok.contains('_')
            && tok.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            && tok.split('_').filter(|seg| !seg.is_empty()).count() >= 2
        {
            return true;
        }
        // Multi-hump CamelCase identifier (e.g. FlatIndex, SessionStart)
        let bytes = tok.as_bytes();
        if bytes.first().map_or(false, |b| b.is_ascii_uppercase())
            && bytes.iter().filter(|b| b.is_ascii_uppercase()).count() >= 2
            && bytes.iter().any(|b| b.is_ascii_lowercase())
            && tok.chars().all(|c| c.is_ascii_alphanumeric())
        {
            return true;
        }
    }
    entities.iter().any(|e| {
        let Some(et) = valid_entity_hint(e) else {
            return false;
        };
        let le = et.to_lowercase();
        if le.is_ascii() {
            lp.match_indices(&le).any(|(i, _)| word_at(i, le.len()))
        } else {
            lp.contains(&le)
        }
    })
}

const HOOK_ENTITY_CACHE_TTL_SECS: u64 = 24 * 3600;

fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn hook_entity_cache_enabled() -> bool {
    std::env::var("ST_HOOK_ENTITY_CACHE").ok().as_deref() != Some("0")
}

fn valid_entity_hint(raw: &str) -> Option<&str> {
    let t = raw.trim();
    if t.is_empty() || t.len() > 64 || t.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let min_chars = if t.is_ascii() { 3 } else { 2 };
    if t.chars().count() < min_chars {
        return None;
    }
    Some(t)
}

fn extract_bundle_entity_hints(bundle: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut push_hint = |raw: &str| {
        let Some(t) = valid_entity_hint(raw) else {
            return;
        };
        if seen.insert(t.to_lowercase()) && out.len() < 40 {
            out.push(t.to_string());
        }
    };
    if let Some(arr) = bundle["top_entities"].as_array() {
        for item in arr {
            if let Some(s) = item.as_str() {
                push_hint(s);
            }
        }
    }
    if let Some(l0) = bundle["l0_index"].as_array() {
        for card in l0 {
            if let Some(anchors) = card["anchors"].as_array() {
                for a in anchors {
                    if let Some(s) = a.as_str() {
                        push_hint(s);
                    }
                }
            }
        }
    }
    out
}

fn hook_entity_cache_path_for(base_url: &str, cwd: Option<&str>) -> std::path::PathBuf {
    use sha2::{Digest, Sha256};
    let cwd_key = cwd.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("global");
    let composite = format!("{}\0{}", base_url.trim(), cwd_key);
    let digest = Sha256::digest(composite.as_bytes());
    let hex: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    shutong_home::resolve_data_paths_current()
        .data_root
        .join("cache")
        .join(format!("hook-entities-{hex}.json"))
}

fn hook_entity_cache_path(cwd: Option<&str>) -> std::path::PathBuf {
    hook_entity_cache_path_for(&base(), cwd)
}

fn save_hook_entity_cache(path: &std::path::Path, entities: &[String]) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let payload = json!({
        "updated_at": now_unix_secs(),
        "entities": entities,
    });
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    if std::fs::write(&tmp, payload.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

fn load_hook_entity_cache(path: &std::path::Path, max_age_secs: u64) -> Vec<String> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return vec![];
    };
    let Ok(v) = serde_json::from_str::<Value>(&raw) else {
        return vec![];
    };
    let updated_at = v["updated_at"].as_u64().unwrap_or(0);
    if now_unix_secs().saturating_sub(updated_at) > max_age_secs {
        return vec![];
    }
    v["entities"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| e.as_str().and_then(valid_entity_hint).map(String::from))
        .collect()
}

fn merge_hook_entities(cached: Vec<String>, env_raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for item in cached.into_iter().chain(env_raw.split(',').map(|s| s.trim().to_string())) {
        let Some(valid) = valid_entity_hint(&item) else {
            continue;
        };
        if seen.insert(valid.to_lowercase()) {
            out.push(valid.to_string());
        }
    }
    out
}

fn is_zh_lang_tag(raw: &str) -> bool {
    let l = raw.trim().to_ascii_lowercase();
    l == "zh" || l.starts_with("zh-") || l.starts_with("zh_") || l.starts_with("zh.")
}

fn hook_is_zh() -> bool {
    let st_lang = std::env::var("ST_LANG")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(tag) = st_lang {
        return is_zh_lang_tag(&tag);
    }
    let cfg_path = shutong_home::resolve_data_paths_current().config_file;
    if let Ok(raw) = std::fs::read_to_string(cfg_path) {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            if let Some(loc) = v.get("ui_locale").and_then(|x| x.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
                return is_zh_lang_tag(loc);
            }
        }
    }
    let lc = std::env::var("LC_ALL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::env::var("LANG")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        });
    matches!(lc, Some(ref tag) if is_zh_lang_tag(tag))
}

fn format_handoff_banner_lang(handoff: &Value, zh: bool) -> String {
    let payload = handoff["payload_md"].as_str().unwrap_or("").trim();
    if payload.is_empty() {
        return String::new();
    }
    let from_tool = handoff["from_tool"].as_str().unwrap_or("unknown");
    let clipped: String = payload.chars().take(1800).collect();
    if zh {
        format!("🤝 自动交接上下文（来自 `{from_tool}`，已一次性认领）：\n{clipped}")
    } else {
        format!("🤝 Auto-handoff context (from `{from_tool}`, claimed once):\n{clipped}")
    }
}

fn clamp_chars(text: &str, n: usize) -> String { text.chars().take(n).collect() }

/// 召回注入正文（ 双形态）：chunk 命中 → 「- 文件（日期）: 摘要450字」；
/// memory 命中 → 「- 记忆·标题（日期）: 摘要450字」；每条命中最多带 2 行联想 related[]
#[cfg_attr(not(test), allow(dead_code))]
fn format_recall_context(hits: &[Value]) -> String {
    format_recall_context_lang(hits, true)
}

fn format_recall_context_lang(hits: &[Value], zh: bool) -> String {
    let mut lines: Vec<String> = vec![];
    for h in hits.iter().take(5) {
        let text: String = h["text"].as_str().unwrap_or("").split_whitespace()
            .collect::<Vec<_>>().join(" ");
        let text = clamp_chars(text.trim(), 450);
        if text.is_empty() { continue; }
        let line = if h["kind"].as_str() == Some("memory") {
            let title = h["title"].as_str().unwrap_or(if zh { "记忆" } else { "Memory" });
            let date = h["date"].as_str().unwrap_or("");
            if zh {
                if date.is_empty() { format!("- 记忆·{title}: {text}") }
                else { format!("- 记忆·{title}（{date}）: {text}") }
            } else {
                if date.is_empty() { format!("- Memory · {title}: {text}") }
                else { format!("- Memory · {title} ({date}): {text}") }
            }
        } else {
            let file = h["file"].as_str().unwrap_or(if zh { "记忆" } else { "Memory" });
            let date = h["date"].as_str().unwrap_or("");
            if zh {
                if date.is_empty() { format!("- {file}: {text}") }
                else { format!("- {file}（{date}）: {text}") }
            } else {
                if date.is_empty() { format!("- {file}: {text}") }
                else { format!("- {file} ({date}): {text}") }
            }
        };
        lines.push(line);
        for r in h["related"].as_array().unwrap_or(&vec![]).iter().take(2) {
            let rel = r["relation"].as_str().unwrap_or("");
            let rtitle = r["title"].as_str().unwrap_or("");
            let reason = r["reason"].as_str().unwrap_or("");
            if rel.is_empty() || rtitle.is_empty() { continue; }
            if zh {
                lines.push(if reason.is_empty() { format!("  ↳ 联想[{rel}] {rtitle}") }
                           else { format!("  ↳ 联想[{rel}] {rtitle} — {reason}") });
            } else {
                lines.push(if reason.is_empty() { format!("  ↳ Related [{rel}] {rtitle}") }
                           else { format!("  ↳ Related [{rel}] {rtitle} — {reason}") });
            }
        }
    }
    if lines.is_empty() { return String::new(); }
    if zh {
        format!("相关团队记忆（书童自动召回，引用请注明文件名）：\n{}", lines.join("\n"))
    } else {
        format!("Related Team Memory (auto-recalled by Shutong; cite filenames):\n{}", lines.join("\n"))
    }
}

/// 钩子规则段预算解析（纯函数可测）——缺省 2000 字符；`0`=不限；非法回落缺省。
/// st-cli 是独立 bin 读不到内核 rules_api 的 rules_budget_from（ST_RULES_BUDGET_CHARS
/// 不生效于此），故镜像一份：入口 hook_rules_budget 读 ST_HOOK_RULES_BUDGET_CHARS。
fn hook_rules_budget_from(raw: Option<&str>) -> usize {
    match raw {
        None => 2000,
        Some(s) => s.trim().parse::<usize>().unwrap_or(2000),
    }
}

/// 钩子规则段预算入口（ST_HOOK_RULES_BUDGET_CHARS）
fn hook_rules_budget() -> usize {
    hook_rules_budget_from(std::env::var("ST_HOOK_RULES_BUDGET_CHARS").ok().as_deref())
}

/// 钩子进程可能无法继承交互式终端变量，支持从配置读取规则预算。
fn hook_space_rules_budget_from(raw: Option<&str>) -> usize {
    match raw {
        None => 5000,
        Some(s) => s.trim().parse::<usize>().unwrap_or(5000),
    }
}

/// 钩子项目规则段预算入口（ST_HOOK_SPACE_RULES_BUDGET_CHARS）
fn hook_space_rules_budget() -> usize {
    hook_space_rules_budget_from(std::env::var("ST_HOOK_SPACE_RULES_BUDGET_CHARS").ok().as_deref())
}

/// stdin JSON 取 cwd——非空字符串才用（缺/空/非串 → None）。不回退钩子
/// 进程自身 cwd：只认宿主显式输入，别的宿主没给 cwd 就维持现状（ 锚）。
fn hook_stdin_cwd(v: &Value) -> Option<String> {
    v.get("cwd").and_then(|c| c.as_str())
        .filter(|c| !c.is_empty())
        .map(String::from)
}

/// 本机 bundle 请求参数（纯函数可测，不触网）——无 cwd 与现状逐字节
/// 同参（空参数表）；client.rs get_impl 对参数值 urlencode，路径含中文/空格/& 无碍。
fn hook_bundle_params_local(cwd: Option<&str>) -> Vec<(&'static str, String)> {
    match cwd {
        Some(c) => vec![("cwd", c.to_string())],
        None => vec![],
    }
}

/// 远端 /mcp bundle 参数（纯函数可测）——无 cwd = 现状空对象。
fn hook_bundle_args_remote(cwd: Option<&str>) -> Value {
    match cwd {
        Some(c) => json!({"cwd": c}),
        None => json!({}),
    }
}

/// 钩子规则排序比较器（纯函数可测）——与内核 rules_api:rules_priority_cmp 为
/// 同一取舍规则的两份实现（内核侧基于 RuleRow 结构体、本侧基于 context_bundle 的
/// JSON 字段），改动须同步：scope 升序 → manual 先 learned → manual 层内
/// nmem-import 批量导入靠后 → learned confidence 降序 → updated_at 降序 → id 升序。
/// 缺字段按空串/0 处理；调用方用稳定排序（等键保持服务端原序）。
fn hook_rules_priority_cmp(a: &Value, b: &Value) -> std::cmp::Ordering {
    use std::cmp::Ordering as O;
    // 嵌套 fn 而非闭包——闭包参数单一生存期承载不了 a/b 两个不同引用（E0515 系寿命
    // 推断限制，fn 条目按调用点各自走省略规则，天然多寿命）
    fn s<'a>(v: &'a Value, k: &str) -> &'a str { v.get(k).and_then(|x| x.as_str()).unwrap_or("") }
    // kind：manual(0) 先于 learned(1)；nmem-import：manual 层内批量导入靠后；
    // confidence：仅 learned 层内比（其余层恒 0，不影响全局序）
    fn k(v: &Value) -> u8 { if s(v, "kind") == "learned" { 1 } else { 0 } }
    fn imp(v: &Value) -> u8 {
        (s(v, "kind") != "learned" && s(v, "created_by") == "nmem-import") as u8 }
    fn c(v: &Value) -> f64 { if s(v, "kind") == "learned" {
        v.get("confidence").and_then(|x| x.as_f64()).unwrap_or(0.0) } else { 0.0 } }
    match s(a, "scope").cmp(s(b, "scope")) { O::Equal => {} o => return o }
    match k(a).cmp(&k(b)) { O::Equal => {} o => return o }
    match imp(a).cmp(&imp(b)) { O::Equal => {} o => return o }
    match c(b).partial_cmp(&c(a)) { Some(O::Equal) | None => {} Some(o) => return o }
    match s(b, "updated_at").cmp(s(a, "updated_at")) { O::Equal => {} o => return o }
    s(a, "id").cmp(s(b, "id"))
}

/// SessionStart 注入正文：简报预览 + 规则栈（/api/v2/context/bundle 形态）。
/// 委托 format_session_start_with——预算读 ST_HOOK_RULES_BUDGET_CHARS（缺省 2000）。
/// hook_cmd 直调 format_session_start_with_sp（须拿路由段在场标记算总闸），
/// 本入口与 format_session_start_with 保留给既有测试——test-only 活代码，同款 allow。
#[cfg_attr(not(test), allow(dead_code))]
fn format_session_start(bundle: &Value) -> String {
    format_session_start_with(bundle, hook_rules_budget())
}

/// 规则段共用构建（基础组/路由组完全同一套：稳定排序→滤空 content→
/// 试放-跳过-尾注回挪；一条都放不下 → None 不输出该段）。基础组传现值 title/尾注
/// 名词即逐字节复刻旧输出。budget=0 不限全保（保服务端序，与内核文件区块同口径）。
fn hook_rules_section_lang(rules: &[&Value], budget: usize, title: &str, footer_noun: &str, zh: bool)
    -> Option<String> {
    let mut sorted: Vec<&Value> = rules.to_vec();
    if budget > 0 { sorted.sort_by(|a, b| hook_rules_priority_cmp(a, b)); }
    let usable: Vec<&Value> = sorted.into_iter()
        .filter(|r| !r["content"].as_str().unwrap_or("").is_empty()).collect();
    if usable.is_empty() { return None; }
    let format_item = |r: &Value| -> String {
        let t = r["title"].as_str().unwrap_or("");
        let c = r["content"].as_str().unwrap_or("");
        if zh { format!("- {t}：{c}\n") } else { format!("- {t}: {c}\n") }
    };
    let format_footer = |n: usize| -> String {
        if zh { format!("（另有 {n} 条{footer_noun}未注入）\n") }
        else { format!("({n} more {footer_noun} not injected)\n") }
    };
    // 规则段字符数（含标题行与尾注）的度量
    let measure = |kept: &[&Value], dropped_n: usize| -> usize {
        let mut sec = String::from(title);
        for r in kept {
            sec.push_str(&format_item(r));
        }
        if dropped_n > 0 { sec.push_str(&format_footer(dropped_n)); }
        sec.chars().count()
    };
    let mut kept: Vec<&Value> = Vec::new();
    let mut dropped: Vec<&Value> = Vec::new();
    if budget == 0 {
        kept.extend(usable.iter().copied());
    } else {
        for r in &usable {
            kept.push(r);
            if measure(&kept, dropped.len()) > budget {
                kept.pop(); dropped.push(r);
            }
        }
        // 尾注挤爆预算时从 kept 尾部逐条回挪（与内核 rules_budget_select 同构）
        while !dropped.is_empty() && measure(&kept, dropped.len()) > budget {
            match kept.pop() { Some(x) => dropped.push(x), None => break }
        }
    }
    if kept.is_empty() { return None; }
    let mut sec = String::from(title);
    for r in &kept {
        sec.push_str(&format_item(r));
    }
    if !dropped.is_empty() {
        sec.push_str(&format_footer(dropped.len()));
    }
    Some(sec)
}

fn format_l0_index_section_lang(bundle: &Value, budget: usize, zh: bool) -> Option<String> {
    if budget == 0 {
        return None;
    }
    let items = bundle.get("l0_index").and_then(|v| v.as_array())?;
    if items.is_empty() {
        return None;
    }
    let header = if zh {
        "🗂️ L0 知识导航索引（按需用 fs_find/search_work_memory 下钻）："
    } else {
        "🗂️ L0 Knowledge Index (drill down via fs_find/search_work_memory):"
    };
    let mut lines = vec![header.to_string()];
    let mut total_chars = lines[0].chars().count();
    for item in items {
        let uri = item["uri"].as_str().unwrap_or("");
        let kind = item["kind"].as_str().unwrap_or("fact");
        let title = item["title"].as_str().unwrap_or("");
        let anchors: Vec<&str> = item["anchors"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|a| a.as_str())
            .collect();
        let line = if anchors.is_empty() {
            format!("- [{kind}] {title} → {uri}")
        } else {
            format!("- [{kind}] {title} ({}) → {uri}", anchors.join(", "))
        };
        let next_chars = total_chars + 1 + line.chars().count();
        if next_chars > budget {
            break;
        }
        total_chars = next_chars;
        lines.push(line);
    }
    if lines.len() <= 1 {
        return None;
    }
    Some(lines.join("\n"))
}

/// SessionStart 注入正文可注入版——委托 sp 版（路由段预算读环境变量）。
/// 仅既有测试引用（ 锚与 U1 预算五测），同上 allow。
#[cfg_attr(not(test), allow(dead_code))]
fn format_session_start_with(bundle: &Value, rules_budget: usize) -> String {
    format_session_start_with_sp(bundle, rules_budget, hook_space_rules_budget()).0
}

/// SessionStart 注入正文（含路由组）——顺序：简报预览 → 基础组 → 路由组，
/// 段间 \n\n。分组：基础组=scope!=space 或 space_id==主空间 id（现行为，保持一致）；
/// 路由组=scope==space 且 space_id 出现在 bundle.spaces[] 且不等于主空间 id（空间名取
/// spaces[].name，缺则用 id）。路由组为空或一条都放不下 → 不输出该段（ 锚：整体输出
/// 与现状逐字节相同）。返回 (正文, 路由段是否在场)——总闸据此上调。
#[cfg_attr(not(test), allow(dead_code))]
fn format_session_start_with_sp(bundle: &Value, rules_budget: usize, space_rules_budget: usize)
    -> (String, bool) {
    format_session_start_with_sp_lang(bundle, rules_budget, space_rules_budget, true)
}

fn format_session_start_with_sp_lang(
    bundle: &Value,
    rules_budget: usize,
    space_rules_budget: usize,
    zh: bool,
) -> (String, bool) {
    let mut parts: Vec<String> = vec![];
    if let Some(b) = bundle["briefing_preview"].as_str() {
        if !b.trim().is_empty() { parts.push(b.trim().to_string()); }
    }
    let mut route_present = false;
    if let Some(rules) = bundle["rules"].as_array() {
        // 分组（不排序不滤空——分组只看 scope/space_id；排序与滤空在各组构建内做）
        let primary = bundle["space"]["id"].as_str().unwrap_or("");
        let spaces_ids: Vec<&str> = bundle["spaces"].as_array().into_iter().flatten()
            .filter_map(|s| s.get("id").and_then(|v| v.as_str())).collect();
        let mut base: Vec<&Value> = Vec::new();
        let mut route: Vec<&Value> = Vec::new();
        for r in rules {
            let sid = r.get("space_id").and_then(|v| v.as_str()).unwrap_or("");
            if r.get("scope").and_then(|v| v.as_str()) == Some("space")
                && !sid.is_empty() && sid != primary && spaces_ids.contains(&sid) {
                route.push(r);
            } else {
                base.push(r);
            }
        }
        let (base_title, base_noun) = if zh {
            ("📋 团队规则栈（会话内生效）：\n", "规则")
        } else {
            ("📋 Team Rules Stack (active in session):\n", "rules")
        };
        if let Some(sec) = hook_rules_section_lang(&base, rules_budget, base_title, base_noun, zh) {
            parts.push(sec);
        }
        // 路由组（与基础组同一套算法；空间名取首条路由规则所属空间的 name，缺则 id；
        // 多个路由空间同段的极端路径取首条归属——cwd 命中单空间，默认部署形态恒单空间）
        if !route.is_empty() {
            let first_sid = route[0].get("space_id").and_then(|v| v.as_str()).unwrap_or("");
            let space_name = bundle["spaces"].as_array().into_iter().flatten()
                .find(|s| s.get("id").and_then(|v| v.as_str()) == Some(first_sid))
                .and_then(|s| s.get("name").and_then(|v| v.as_str()))
                .filter(|n| !n.is_empty())
                .map(String::from)
                .unwrap_or_else(|| first_sid.to_string());
            let (title, noun) = if zh {
                (format!("📋 项目规则（空间：{space_name}）：\n"), "项目规则")
            } else {
                (format!("📋 Project Rules (space: {space_name}):\n"), "project rules")
            };
            if let Some(sec) = hook_rules_section_lang(&route, space_rules_budget, &title, noun, zh) {
                parts.push(sec);
                route_present = true;
            }
        }
    }
    let l0_budget = std::env::var("ST_HOOK_L0_BUDGET_CHARS")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(1200);
    if let Some(l0_sec) = format_l0_index_section_lang(bundle, l0_budget, zh) {
        parts.push(l0_sec);
    }
    (parts.join("\n\n"), route_present)
}

/// 钩子应答协议：非空才输出 {"hookSpecificOutput":{hookEventName,additionalContext}}（ZCode 严格 schema）
fn hook_context_output(event: &str, ctx: &str) -> Option<String> {
    hook_context_output_cap(event, ctx, HOOK_CONTEXT_CAP)
}

/// 带上限变体——SessionStart 路由段在场时上限=HOOK_CONTEXT_CAP+路由段
/// 预算（防三段相加后尾部把路由段截半条：U1 已消灭「半条规则灌会话」，不能在总闸复发；
/// 路由段预算 0=不限时不设闸，见 session_start_cap）。无路由段闸值不变（ 锚）。
fn hook_context_output_cap(event: &str, ctx: &str, cap: usize) -> Option<String> {
    let t = ctx.trim();
    if t.is_empty() { return None; }
    Some(json!({"hookSpecificOutput": {"hookEventName": event,
        "additionalContext": clamp_chars(t, cap)}}).to_string())
}

/// SessionStart 总闸计算（纯函数可测）——无路由段 HOOK_CONTEXT_CAP 不变；
/// 有路由段 HOOK_CONTEXT_CAP+路由段预算；预算 0（不限）不设闸。
fn session_start_cap(route_present: bool, space_budget: usize) -> usize {
    if !route_present { return HOOK_CONTEXT_CAP; }
    match space_budget { 0 => usize::MAX, n => HOOK_CONTEXT_CAP + n }
}

/// 目标是否远端主机——base 的 host 非 loopback 即远端（薄客户端 connect 后
/// client.json 指向 https://域名）。ST_HOOK_LOCAL=1 可强制走本机路径（排障用）。
fn base_is_remote() -> bool {
    if std::env::var("ST_HOOK_LOCAL").ok().as_deref() == Some("1") { return false; }
    base_is_remote_of(&base())
}

/// 纯函数（可测）：base 的 host 非 loopback 即远端
fn base_is_remote_of(b: &str) -> bool {
    let host = b.strip_prefix("https://").or_else(|| b.strip_prefix("http://"))
        .unwrap_or(b)
        .split(['/', ':']).next().unwrap_or_default();
    !matches!(host, "" | "localhost" | "127.0.0.1" | "::1" | "[::1]")
}

/// 远端上传携带稳定会话标识，避免每次停止时都按时间戳生成重复快照。
fn stop_hook_upload_payload(tool: &str, stem: &str, messages: &[Value]) -> Value {
    json!({"tool": tool, "messages": messages,
        "metadata": {"source": "stop-hook", "remote": true, "session_id": stem}})
}

/// 远端 Stop 钩子载荷（可选 cwd）——无 cwd 与现状逐字节相同，
/// 有 cwd 才带顶层 cwd 字段供服务端按路由表选空间（不落库不写日志）。
#[cfg_attr(not(test), allow(dead_code))]
fn stop_hook_upload_payload_with_cwd(tool: &str, stem: &str, messages: &[Value],
    cwd: Option<&str>) -> Value {
    stop_hook_upload_payload_full(tool, stem, messages, cwd, None)
}

fn stop_hook_upload_payload_full(tool: &str, stem: &str, messages: &[Value],
    cwd: Option<&str>, title: Option<&str>) -> Value {
    let mut v = stop_hook_upload_payload(tool, stem, messages);
    if let Some(c) = cwd {
        v["cwd"] = json!(c);
    }
    if let Some(t) = title.map(str::trim).filter(|s| !s.is_empty()) {
        v["metadata"]["title"] = json!(t);
    }
    v
}

/// 本机 Stop 钩子请求路径（可选 cwd）——无 cwd 与现状逐字节相同，
/// 有 cwd 时 URL 编码附带 ?tool=...&cwd=...（路径含中文/空格/& 安全）。
fn stop_autoimport_path(tool: &str, cwd: Option<&str>) -> String {
    match cwd {
        Some(c) => format!("/api/session_autoimport?tool={tool}&cwd={}",
            crate::client::urlencode(c)),
        None => format!("/api/session_autoimport?tool={tool}"),
    }
}

/// （查询调用方归因）：本机钩子检索的调用方标签（请求头 x-st-caller）——
/// `hook:UserPromptSubmit:<tool>`，服务端 query_log.user 按它归因（search_caller_of
/// 第三档；身份/分发层注入为空时生效）。纯函数迁出可测。
fn hook_caller_tag(tool: &str) -> String {
    format!("hook:UserPromptSubmit:{tool}")
}

pub(crate) fn hook_cmd(a: &Args) {
    // event 必须显式——缺省 Stop 会在裸调（无 --tool）时静默归档 zcode 会话，
    // 宿主接线全部显式传参，无兼容影响。校验放在 ST_HOOK_SILENT 之前，裸调 usage 可见。
    let event = a.opt("event").unwrap_or_else(|| die("用法: st-cli hook --event SessionStart|UserPromptSubmit|Stop [--tool t]（stdin 收宿主 JSON）")).to_string();
    // 钩子契约总开关——本进程任何 die/网络失败静默退出 0（见 main.rs die）
    std::env::set_var("ST_HOOK_SILENT", "1");
    // stdin 读取加上限（1MB）——read_to_string 无界，畸形宿主/管道悬挂时可吃满内存
    let mut input = String::new();
    let _ = std::io::stdin().take(1 << 20).read_to_string(&mut input);
    let v: Value = serde_json::from_str(input.trim()).unwrap_or(json!({}));
    // 远端分流——/api/* 直打对远程身份 key 被防旁路拦截，
    // 且 session_autoimport 是内核扫自己主机会话目录（远端会话根本不在主机上，放行
    // 反而误传主机会话）。远端一律走 /mcp 工具面（身份 key 单点收口）；本机保持原有行为。
    let remote = base_is_remote();
    // 尽力而为：任何失败只走 stderr/退出码，stdout 恒干净（不破坏宿主钩子协议）
    let out = match event.as_str() {
        "SessionStart" => {
            // stdin JSON 带 cwd（非空字符串）才传参——不回退钩子进程自身
            // cwd（别的宿主没给就维持现状）。本机 GET 参数值经 client urlencode；远端走
            // /mcp 工具面（cwd 进 query 串，同一编码）。
            let cwd = hook_stdin_cwd(&v);
            let tool = a.opt("tool").unwrap_or("zcode");
            let b = if remote { mcp_call("context_bundle", hook_bundle_args_remote(cwd.as_deref())) }
                else { get("/api/v2/context/bundle", &hook_bundle_params_local(cwd.as_deref())) };
            if hook_entity_cache_enabled() && b.is_object() && b.get("error").is_none() {
                let hints = extract_bundle_entity_hints(&b);
                save_hook_entity_cache(&hook_entity_cache_path(cwd.as_deref()), &hints);
            }
            // 渲染（简报 → 基础组 → 路由组）+ 总闸：路由段在场时 6000+路由段预算
            // （预算 0=不设闸）；无路由段闸值仍是 6000（ 锚）
            let zh = hook_is_zh();
            let (mut ctx, route) =
                format_session_start_with_sp_lang(&b, hook_rules_budget(), hook_space_rules_budget(), zh);
            if !remote && std::env::var("ST_HOOK_HANDOFF").ok().as_deref() != Some("0") {
                if let Some(c) = cwd.as_deref() {
                    let claimed = post("/api/v2/handoffs/claim", json!({"cwd": c, "to_tool": tool}));
                    if claimed["claimed"].as_bool() == Some(true) {
                        let banner = format_handoff_banner_lang(&claimed["handoff"], zh);
                        if !banner.is_empty() {
                            ctx = if ctx.trim().is_empty() { banner } else { format!("{banner}\n\n{ctx}") };
                        }
                    }
                }
            }
            hook_context_output_cap("SessionStart", &ctx,
                session_start_cap(route, hook_space_rules_budget()))
        }
        "UserPromptSubmit" => {
            let prompt = v["prompt"].as_str().unwrap_or_default();
            let cwd = hook_stdin_cwd(&v);
            let cached_entities = if hook_entity_cache_enabled() {
                load_hook_entity_cache(&hook_entity_cache_path(cwd.as_deref()), HOOK_ENTITY_CACHE_TTL_SECS)
            } else {
                vec![]
            };
            let entities = merge_hook_entities(
                cached_entities,
                &std::env::var("ST_HOOK_ENTITIES").unwrap_or_default(),
            );
            if !recall_triggered_with_entities(prompt, &entities) { None } else {
                // kind=all 记忆+语料都召回，命中带 related 联想
                //（search_work_memory 即 POST /api/search，同端点同形状——远端经 /mcp 同义）
                // 本机路径盖 x-st-caller 调用方标签（请求体不变，post_with_headers
                // extra 为其余保持原有行为；远端 /mcp 面归因走 scope_caller，属小票 ）
                let hits = if remote {
                    mcp_call("search_work_memory", json!({"query": prompt, "top_n": 5, "kind": "all"}))
                } else {
                    post_with_headers("/api/search", json!({"query": prompt, "top_n": 5, "kind": "all"}),
                        &[("x-st-caller", hook_caller_tag(a.opt("tool").unwrap_or("zcode")))])
                };
                hook_context_output("UserPromptSubmit",
                    &format_recall_context_lang(hits.as_array().unwrap_or(&vec![]), hook_is_zh()))
            }
        }
        "Stop" => {
            let tool = a.opt("tool").unwrap_or("zcode");
            if crate::watch::stop_hook_should_yield_to_watch(tool) {
                eprintln!(
                    "[hook] 检测到 sessions watch 已启用并覆盖 {tool}，跳过 Stop 会话上传（由 watch 统一增量切片；ST_HOOK_STOP_FORCE=1 可强制上传）"
                );
            } else {
                let cwd = hook_stdin_cwd(&v);
                if remote {
                    // 远端：本机扫+解析会话文件（与内核 autoimport 同源解析器）→ /mcp 上传
                    let home = std::env::var("HOME").unwrap_or_default();
                    let latest = session_scan::scan_tool_sessions(&home, &tool, 1).into_iter().next();
                    if let Some(entry) = latest {
                        let path = std::path::PathBuf::from(entry["file"].as_str().unwrap_or_default());
                        let messages = session_scan::parse_session_by_tool(&tool, &path);
                        if !messages.is_empty() {
                            let sid = session_scan::session_id_for_path(&tool, &path);
                            let eff_cwd = cwd.or_else(|| session_scan::extract_session_cwd(&tool, &path));
                            let title = entry["title"].as_str();
                            let r = mcp_call("upload_session",
                                stop_hook_upload_payload_full(&tool, &sid, &messages, eff_cwd.as_deref(), title));
                            eprintln!("[hook] 远端会话上传: {}", r.get("ok").unwrap_or(&json!("?")));
                        }
                    }
                } else {
                    let resp = post(&stop_autoimport_path(&tool, cwd.as_deref()), json!({}));
                    if std::env::var("ST_HOOK_HANDOFF").ok().as_deref() != Some("0") {
                        if let (Some(c), Some(s_key)) = (cwd.as_deref(), resp["session_key"].as_str()) {
                            let _ = post("/api/v2/handoffs/emit", json!({
                                "cwd": c,
                                "from_tool": tool,
                                "session_key": s_key,
                            }));
                        }
                    }
                }
            }
            None
        }
        _ => None,
    };
    if let Some(s) = out { println!("{s}"); }
}

// 原 r13_21_setup_tests 中测钩子格式化/触发词的四条（接线原语三条随函数留 setup.rs）
#[cfg(test)]
mod r13_21_setup_tests {
    use super::*;

    #[test]
    fn recall_trigger_bilingual() {
        assert!(recall_triggered("上次的熔断事故怎么处理的"));
        assert!(recall_triggered("这个功能我记得之前讨论过"));
        assert!(recall_triggered("any previous decision on this?"));
        assert!(recall_triggered("What about the Release notes"));
        assert!(!recall_triggered("帮我把这个函数重命名一下"));
        assert!(!recall_triggered("write a fibonacci in rust"));
        // 回归：英文词界——子串不触发（asynchronous≠sync、prehistory≠history）
        assert!(!recall_triggered("asynchronous processing pipeline"));
        assert!(!recall_triggered("check the prehistory section"));
        assert!(!recall_triggered("remeber typo"), "子串+词界外不触发");
        assert!(recall_triggered("please sync the config"), "词界内命中");
        assert!(recall_triggered("history"), "整词即命中");
        // T1.3 smart triggers
        assert!(recall_triggered("Check apps/kernel/src/session_index.rs for bugs"));
        assert!(recall_triggered("Why did ERR_CONNECTION_RESET happen?"));
        assert!(recall_triggered("FlatIndex panics on reload"));
        assert!(recall_triggered("Inspect kg_relations table"));
        assert!(recall_triggered_with_entities("如何排查动态加价超时", &["动态加价".to_string()]));
        assert!(recall_triggered("复盘"));
        assert!(recall_triggered("记得吗"));
        assert!(recall_triggered("老规矩"));
        assert!(!recall_triggered("Check https://www.google.com and docs.google.com"));
        assert!(!recall_triggered("visit https://docs.rs"));
        assert!(recall_triggered("visit https://docs.rs and fix apps/cli/src/hook.rs"));
        assert!(!recall_triggered("ok"));
    }

    #[test]
    fn t21_l0_index_section_renders_compact_anchors_within_budget() {
        let bundle = json!({
            "briefing_preview": "",
            "rules": [],
            "l0_index": [
                {
                    "uri": "mem://memory/mem_1",
                    "kind": "decision",
                    "title": "Handoff protocol",
                    "anchors": ["session_handoffs", "hook.rs"]
                },
                {
                    "uri": "mem://memory/mem_2",
                    "kind": "lesson",
                    "title": "Keep FlatIndex",
                    "anchors": ["FlatIndex"]
                }
            ]
        });
        let (out, route) = format_session_start_with_sp(&bundle, 2000, 5000);
        assert!(!route);
        assert!(out.contains("L0 知识导航索引"));
        assert!(out.contains("mem://memory/mem_1"));
        assert!(out.contains("session_handoffs, hook.rs"));
    }

    #[test]
    fn recall_context_format() {
        let hits = vec![
            serde_json::json!({"file": "2026-08-26-retro-demo.md", "date": "2026-08-26",
                "text": "重试上限改为快速失败\n不再无限排队"}),
            serde_json::json!({"file": "empty.md", "date": "", "text": "   "}),
        ];
        let out = format_recall_context(&hits);
        assert!(out.starts_with("相关团队记忆"));
        assert!(out.contains("- 2026-08-26-retro-demo.md（2026-08-26）: 重试上限改为快速失败 不再无限排队"), "空白归一+日期格式");
        assert!(!out.contains("empty.md"), "空文本命中剔除");
        assert!(format_recall_context(&[]).is_empty());
        // 超长文本截 450 字
        let long = vec![serde_json::json!({"file": "f.md", "date": "d",
            "text": "长".repeat(600)})];
        let out = format_recall_context(&long);
        let body = out.split(": ").nth(1).unwrap();
        assert_eq!(body.chars().count(), 450);
    }

    #[test]
    fn recall_context_memory_shape_with_related() {
        // memory 命中形态 + related 联想行（每条命中最多 2 行）
        let hits = vec![serde_json::json!({
            "kind": "memory", "id": "mem_1", "title": "联想式检索定位", "date": "2026-09-14",
            "text": "书童定位是记忆系统",
            "related": [
                {"uri": "mem://memory/m2", "title": "R17-1 批次", "relation": "links:supports", "reason": "记忆连接（supports）"},
                {"uri": "mem://memory/m3", "title": "旧版定位", "relation": "evolves:prev", "reason": "被本记忆取代的旧版本"},
                {"uri": "mem://memory/m4", "title": "第三条", "relation": "crystal:c1", "reason": "同结晶"}
            ]})];
        let out = format_recall_context(&hits);
        assert!(out.contains("- 记忆·联想式检索定位（2026-09-14）: 书童定位是记忆系统"), "{out}");
        assert!(out.contains("↳ 联想[links:supports] R17-1 批次 — 记忆连接（supports）"), "{out}");
        assert!(out.contains("↳ 联想[evolves:prev] 旧版定位"), "{out}");
        assert!(!out.contains("第三条"), "联想每条命中截 2 行：{out}");
        // 无日期 memory 命中不带空括号
        let nodate = vec![serde_json::json!({
            "kind": "memory", "id": "m", "title": "T", "text": "x", "related": []})];
        let out2 = format_recall_context(&nodate);
        assert!(out2.contains("- 记忆·T: x"), "{out2}");
        assert!(!out2.contains("（）"));
    }

    #[test]
    fn session_start_format_and_cap() {
        let bundle = serde_json::json!({
            "briefing_preview": "# 简报\n今日动态",
            "rules": [{"title": "安全红线", "content": "禁止输出密钥原文"}]
        });
        let out = format_session_start(&bundle);
        assert!(out.contains("# 简报"));
        assert!(out.contains("📋 团队规则栈"));
        assert!(out.contains("- 安全红线：禁止输出密钥原文"));
        // 输出协议：空不出、超长截 6000
        assert!(hook_context_output("SessionStart", "  ").is_none());
        let long_out = hook_context_output("UserPromptSubmit", &"字".repeat(9000)).unwrap();
        let v: Value = serde_json::from_str(&long_out).unwrap();
        assert_eq!(v["hookSpecificOutput"]["hookEventName"], "UserPromptSubmit");
        assert_eq!(v["hookSpecificOutput"]["additionalContext"].as_str().unwrap().chars().count(), 6000);
    }
}

#[cfg(test)]
mod t150_hook_remote_tests {
    use super::*;

    /// 远端判定纯函数——域名/内网 IP=远端，loopback/缺省=本机
    #[test]
    fn hook_remote_detection() {
        assert!(base_is_remote_of("https://shutong.example.com"));
        assert!(base_is_remote_of("http://198.51.100.5:8431"));
        assert!(!base_is_remote_of("http://127.0.0.1:8431"));
        assert!(!base_is_remote_of("http://localhost:8431"));
        assert!(!base_is_remote_of("127.0.0.1:8431"));
    }

    /// （查询调用方归因）：本机钩子检索盖 x-st-caller=hook:UserPromptSubmit:<tool>
    /// 服务端 search_caller_of 第三档归因取值锁定
    #[test]
    fn hook_caller_tag_format() {
        assert_eq!(hook_caller_tag("zcode"), "hook:UserPromptSubmit:zcode");
        assert_eq!(hook_caller_tag("codex"), "hook:UserPromptSubmit:codex");
    }

    /// 会话导入量控：Stop 上传 payload 必须携带稳定 session_id
    /// （文件 stem）——缺省时间戳 sid 是 95% 重复病灶根因（见 stop_hook_upload_payload 头注）
    #[test]
    fn stop_hook_upload_payload_carries_stable_session_id() {
        let msgs = vec![json!({"role": "user", "content": "会话量控钩子锚测试内容"}),
            json!({"role": "assistant", "content": "回复锚"}),
            json!({"role": "user", "content": "再补锚"})];
        let p = stop_hook_upload_payload("codex",
            "rollout-2026-11-10T09-20-33-019a2b3c", &msgs);
        assert_eq!(p["metadata"]["session_id"],
            "rollout-2026-11-10T09-20-33-019a2b3c", "session_id=文件 stem（稳定幂等键）");
        assert_eq!(p["tool"], "codex");
        assert_eq!(p["messages"].as_array().unwrap().len(), 3);
        assert_eq!(p["metadata"]["source"], "stop-hook", "既有 metadata 字段保留");
        assert_eq!(p["metadata"]["remote"], true, "既有 metadata 字段保留");
        // 空 stem（极端路径无 stem）也不得回退时间戳缺省——空串进内核由
        // session_id 缺省链判定（upload handler 只认缺失字段，非空校验在内核 sid12 化）
        let p2 = stop_hook_upload_payload("zcode", "", &msgs);
        assert_eq!(p2["metadata"]["session_id"], "", "空 stem 原样透传（不伪造时间戳）");
    }

    /// Stop 钩子 cwd 透传（本机 URL 编码 + 远端 payload）——无 cwd 保持一致
    #[test]
    fn session_route_stop_hook_cwd_wiring() {
        // 本机路径：无 cwd 逐字节相同；有 cwd 时 URL 编码（含中文/空格/&）
        assert_eq!(stop_autoimport_path("zcode", None), "/api/session_autoimport?tool=zcode");
        let encoded = stop_autoimport_path("codex", Some("/Users/a b/工作&项目"));
        assert_eq!(encoded,
            "/api/session_autoimport?tool=codex&cwd=%2FUsers%2Fa%20b%2F%E5%B7%A5%E4%BD%9C%26%E9%A1%B9%E7%9B%AE");
        // 远端载荷：无 cwd 不新增键；有 cwd 带顶层 cwd
        let msgs = vec![json!({"role": "user", "content": "测试"})];
        let p_base = stop_hook_upload_payload("zcode", "sid1", &msgs);
        let p_none = stop_hook_upload_payload_with_cwd("zcode", "sid1", &msgs, None);
        assert_eq!(p_none, p_base, "无 cwd 远端载荷须逐字节相等");
        assert!(p_none.get("cwd").is_none());
        let p_cwd = stop_hook_upload_payload_with_cwd("zcode", "sid1", &msgs, Some("/ws/team"));
        assert_eq!(p_cwd["cwd"], json!("/ws/team"));
        assert_eq!(p_cwd["metadata"], p_base["metadata"]);
    }
}

// ═══ （利用率票包）：钩子规则段预算 + JSON 版保真优先序 单测 ═══
#[cfg(test)]
mod u1_hook_budget_tests {
    use super::*;

    /// 预算解析三态——缺省 2000、0=不限、非法回落缺省
    #[test]
    fn hook_rules_budget_parse_default_zero_and_invalid() {
        assert_eq!(hook_rules_budget_from(None), 2000);
        assert_eq!(hook_rules_budget_from(Some("0")), 0, "0=不限");
        assert_eq!(hook_rules_budget_from(Some("1500")), 1500);
        assert_eq!(hook_rules_budget_from(Some(" 800 ")), 800, "容首尾空白");
        assert_eq!(hook_rules_budget_from(Some("junk")), 2000, "非法回落缺省");
        assert_eq!(hook_rules_budget_from(Some("-1")), 2000, "负数非 usize，回落缺省");
    }

    /// JSON 版比较器与内核 rules_priority_cmp 同规则（改动须同步的同步锚）——
    /// scope 升序 → manual(app 最旧) 先于 manual(nmem-import) → learned 按置信度降序 →
    /// 同 updated_at 按 id 升序 → global 层整体先于 owner 层；缺字段按空串/0 处理
    #[test]
    fn hook_rules_priority_cmp_matches_kernel_order() {
        let mk = |id: &str, scope: &str, kind: &str, cb: &str, conf: f64, ts: &str| {
            json!({"id": id, "scope": scope, "kind": kind, "created_by": cb,
                "confidence": conf, "updated_at": ts, "title": "t", "content": "c"})
        };
        let mut rules = vec![
            mk("g_l09", "global", "learned", "app", 0.9, "2026-11-01"),
            mk("g_imp_b", "global", "manual", "nmem-import", 0.0, "2026-10-11T11:51"),
            mk("o_l08", "owner", "learned", "app", 0.8, "2026-11-01"),
            mk("g_l06", "global", "learned", "app", 0.6, "2026-11-01"),
            mk("g_app", "global", "manual", "app", 0.0, "2026-09-12"),
            mk("g_imp_a", "global", "manual", "nmem-import", 0.0, "2026-10-11T11:51"),
            mk("o_app", "owner", "manual", "app", 0.0, "2026-10-01"),
        ];
        rules.sort_by(|a, b| hook_rules_priority_cmp(a, b));
        let ids: Vec<&str> = rules.iter().map(|r| r["id"].as_str().unwrap()).collect();
        assert_eq!(ids, vec!["g_app", "g_imp_a", "g_imp_b", "g_l09", "g_l06", "o_app", "o_l08"],
            "与内核 rules_api::rules_priority_cmp 的 (d) 夹具同序");
        // 缺字段按空串/0 处理：两全缺规则等键 → id 升序兜底（panic-free）
        let mut bare = vec![json!({"id": "b2"}), json!({"id": "b1"})];
        bare.sort_by(|a, b| hook_rules_priority_cmp(a, b));
        let bid: Vec<&str> = bare.iter().map(|r| r["id"].as_str().unwrap()).collect();
        assert_eq!(bid, vec!["b1", "b2"], "缺字段不 panic，按 id 升序");
    }

    /// (h) 简报预览占 2000 时规则段仍按预算完整输出——整条取舍不截半条，
    /// 被裁带「另有 N 条」尾注；budget=0 全保无尾注
    #[test]
    fn hook_rules_budget_selects_whole_lines_with_footer() {
        let briefing = "简".repeat(2000);
        let mk = |id: &str, title: &str, content: String| {
            json!({"id": id, "scope": "global", "kind": "manual", "created_by": "app",
                "confidence": 0.0, "updated_at": "2026-11-01", "title": title, "content": content})
        };
        let bundle = json!({
            "briefing_preview": briefing,
            "rules": [
                mk("r1", "规a", "内容一".repeat(10)),
                mk("r2", "规b", "内容二".repeat(10)),
                mk("r3", "规c", "内容三".repeat(10)),
            ]
        });
        // 每条规则行 = "- " + "规x" + "：" + 30 字内容 + 换行 = 36 字符；标题行 16 字符；
        // 尾注 14 字符。预算 = 16 + 2×36 + 14 = 102 → 恰容 2 条 + 尾注
        let out = format_session_start_with(&bundle, 102);
        assert!(out.starts_with(&briefing), "简报段原样在前（服务端已限幅）");
        assert!(out.contains(&format!("- 规a：{}\n", "内容一".repeat(10))), "kept 行完整含换行不截半条");
        assert!(out.contains(&format!("- 规b：{}\n", "内容二".repeat(10))));
        assert!(!out.contains("内容三"), "放不下整条跳过: {out}");
        assert!(out.contains("（另有 1 条规则未注入）"), "被裁带尾注");
        // 规则段（含标题行与尾注）字符数 ≤ 预算
        let sec = out.split("📋 团队规则栈").nth(1).map(|s| format!("📋 团队规则栈{s}")).unwrap();
        assert!(sec.chars().count() <= 102, "规则段 {} 字符 ≤ 预算 102", sec.chars().count());
        // budget=0 不限：三条全保、无尾注
        let out0 = format_session_start_with(&bundle, 0);
        assert!(out0.contains("内容三") && !out0.contains("另有"), "预算 0 全保无尾注");
        // 预算小到一条都容不下 → 不输出规则段（简报段仍在，协议不空）
        let tiny = format_session_start_with(&bundle, 10);
        assert!(tiny.starts_with(&briefing) && !tiny.contains("📋"), "整段放不下不输出规则段");
    }

    /// content 为空条目照旧跳过（不进取舍、不计入「另有 N 条」）
    #[test]
    fn hook_rules_empty_content_skipped_before_budget() {
        let bundle = json!({
            "rules": [
                {"id": "e1", "scope": "global", "kind": "manual", "title": "空规则", "content": ""},
                {"id": "k1", "scope": "global", "kind": "manual", "title": "实规则", "content": "有内容"},
            ]
        });
        let out = format_session_start_with(&bundle, 2000);
        assert!(out.contains("- 实规则：有内容"));
        assert!(!out.contains("空规则"), "空 content 条目跳过");
        assert!(!out.contains("另有"), "空条目不计 dropped");
    }

    /// 验收修正：预算 0=「不限=现行为」——保服务端序（context_bundle 的
    /// scope,updated_at 升序，即数组原序）不按优先序重排，与内核文件区块的预算 0
    /// 逐字节锚同口径；夹具的数组序（learned 在前）与优先序刻意不同
    #[test]
    fn hook_rules_budget_zero_keeps_server_order() {
        let bundle = json!({"rules": [
            {"id": "l1", "scope": "global", "kind": "learned", "created_by": "app",
                "confidence": 0.6, "updated_at": "2026-11-03", "title": "学习", "content": "学习内容"},
            {"id": "m1", "scope": "global", "kind": "manual", "created_by": "app",
                "updated_at": "2026-09-12", "title": "红线", "content": "红线内容"},
            {"id": "i1", "scope": "global", "kind": "manual", "created_by": "nmem-import",
                "updated_at": "2026-10-11T11:51", "title": "导入", "content": "导入内容"},
        ]});
        // 预算 0：按服务端序直接铺开，逐字节相等（learned 在最前，不重排、无尾注）
        let out0 = format_session_start_with(&bundle, 0);
        assert_eq!(out0,
            "📋 团队规则栈（会话内生效）：\n- 学习：学习内容\n- 红线：红线内容\n- 导入：导入内容\n",
            "预算 0 逐字节等服务端序铺开");
        // 对照：预算>0 才按优先序重排（manual app → nmem-import → learned 置后）
        let outp = format_session_start_with(&bundle, 10000);
        let red = outp.find("- 红线：").unwrap();
        let lrn = outp.find("- 学习：").unwrap();
        assert!(red < lrn, "预算态按优先序（manual 先于 learned）: {outp}");
    }
}

// ═══ ：钩子 cwd 路由段 + 总闸上调 单测（ 锚先行） ═══
#[cfg(test)]
mod route_hook_tests {
    use super::*;

    fn base_bundle() -> Value {
        json!({
            "briefing_preview": "# 简报\n今日动态",
            "rules": [{"title": "安全红线", "content": "禁止输出密钥原文"}]
        })
    }
    const W1_EXPECT: &str =
        "# 简报\n今日动态\n\n📋 团队规则栈（会话内生效）：\n- 安全红线：禁止输出密钥原文\n";

    /// 路由段预算解析——缺省 5000（生产缺省，见函数头注）、0=不限、非法回落
    #[test]
    fn hook_space_rules_budget_parse_default_zero_and_invalid() {
        assert_eq!(hook_space_rules_budget_from(None), 5000);
        assert_eq!(hook_space_rules_budget_from(Some("0")), 0, "0=不限");
        assert_eq!(hook_space_rules_budget_from(Some("1500")), 1500);
        assert_eq!(hook_space_rules_budget_from(Some(" 800 ")), 800, "容首尾空白");
        assert_eq!(hook_space_rules_budget_from(Some("junk")), 5000, "非法回落缺省");
        assert_eq!(hook_space_rules_budget_from(Some("-1")), 5000, "负数回落缺省");
    }

    /// 锚：bundle 无 spaces（stdin 无 cwd 同形态）→ SessionStart 输出与现状逐字节相同
    #[test]
    fn route_w1_anchor_no_spaces_byte_identical() {
        let (out, route) = format_session_start_with_sp(&base_bundle(), 2000, 2000);
        assert!(!route, "无路由段");
        assert_eq!(out, W1_EXPECT);
        // 既有入口（format_session_start_with）同输出——旧签名行为不变
        assert_eq!(format_session_start_with(&base_bundle(), 2000), W1_EXPECT);
    }

    /// 锚：bundle 有 spaces 但路由组为空（无 space 层规则 / space_id=主空间 /
    /// content 全空）→ 输出逐字节等于现状
    #[test]
    fn route_w1_anchor_spaces_but_route_group_empty() {
        let mut b = base_bundle();
        b["space"] = json!({"id": "default", "name": "默认"});
        b["spaces"] = json!([{"id": "default", "name": "默认"}, {"id": "ws", "name": "工作空间"}]);
        let (out0, route0) = format_session_start_with_sp(&b, 2000, 2000);
        assert!(!route0 && out0 == W1_EXPECT, "无 space 层规则 → 不出路由段: {out0:?}");
        // space 层规则但 space_id == 主空间 id → 基础组（不出路由段）
        b["rules"].as_array_mut().unwrap().push(json!({
            "id": "r_def", "scope": "space", "space_id": "default", "kind": "manual",
            "title": "主空间规则", "content": "主空间内容", "created_by": "app",
            "confidence": 0.0, "updated_at": "2026-12-01"}));
        let expect2 = format!("{W1_EXPECT}- 主空间规则：主空间内容\n");
        let (out1, route1) = format_session_start_with_sp(&b, 2000, 2000);
        assert!(!route1 && out1 == expect2, "space_id=主空间的规则归基础组: {out1:?}");
        // 路由空间的规则 content 全空 → 跳过不计 → 路由组为空
        b["rules"].as_array_mut().unwrap().push(json!({
            "id": "r_ws", "scope": "space", "space_id": "ws", "kind": "manual",
            "title": "空规则", "content": "", "created_by": "app",
            "confidence": 0.0, "updated_at": "2026-12-02"}));
        let (out2, route2) = format_session_start_with_sp(&b, 2000, 2000);
        assert!(!route2 && out2 == expect2, "content 全空的候选不产生路由段: {out2:?}");
    }

    /// 路由组有规则：基础段保持一致；多出「📋 项目规则（空间：工作空间）：」段；
    /// 空间名取自 spaces[].name，缺 name 用 id
    #[test]
    fn route_group_renders_with_space_name() {
        let mut b = base_bundle();
        b["space"] = json!({"id": "default", "name": "默认"});
        b["spaces"] = json!([{"id": "default", "name": "默认"}, {"id": "ws", "name": "工作空间"}]);
        b["rules"].as_array_mut().unwrap().push(json!({
            "id": "r_ws", "scope": "space", "space_id": "ws", "kind": "manual",
            "title": "项目规则甲", "content": "ROUTE-RULE-A", "created_by": "app",
            "confidence": 0.0, "updated_at": "2026-12-02"}));
        let (out, route) = format_session_start_with_sp(&b, 2000, 2000);
        assert!(route, "路由段在场标记");
        assert!(out.starts_with(W1_EXPECT), "基础段逐字节不变: {out:?}");
        assert!(out.contains("📋 项目规则（空间：工作空间）：\n- 项目规则甲：ROUTE-RULE-A\n"),
            "路由段标题与条目: {out}");
        // 缺 name 用 id
        b["spaces"] = json!([{"id": "default", "name": "默认"}, {"id": "ws"}]);
        let (out2, _) = format_session_start_with_sp(&b, 2000, 2000);
        assert!(out2.contains("📋 项目规则（空间：ws）："), "缺 name 用 id: {out2}");
        // 不在 spaces[] 的 space 层规则：不进路由组（路由组判定要求 space_id ∈
        // spaces[]）；留在基础组=现状行为（服务端不会对未请求空间发规则，此形态仅防御）
        b["spaces"] = json!([{"id": "default", "name": "默认"}, {"id": "ws", "name": "工作空间"}]);
        b["rules"].as_array_mut().unwrap().push(json!({
            "id": "r_ghost", "scope": "space", "space_id": "ghost", "kind": "manual",
            "title": "幽灵规则", "content": "GHOST", "created_by": "app",
            "confidence": 0.0, "updated_at": "2026-12-03"}));
        let (out3, _) = format_session_start_with_sp(&b, 2000, 2000);
        let route_sec = out3.split("📋 项目规则").nth(1).unwrap_or("");
        assert!(!route_sec.contains("GHOST"), "不在 spaces[] 的 space 层规则不进路由段: {out3}");
        assert!(out3.contains("- 幽灵规则：GHOST"), "留在基础组（现状行为）");
    }

    /// 路由段预算只容 1 条（共 3 条）→ 1 条 + 「（另有 2 条项目规则未注入）」；
    /// 放不下任何一条 → 不出路由段；预算 0 → 全保无尾注
    #[test]
    fn route_group_budget_select_footer_and_skip() {
        let mk = |id: &str, scope: &str, sid: &str, title: &str, content: String| json!({
            "id": id, "scope": scope, "space_id": sid, "kind": "manual",
            "title": title, "content": content, "created_by": "app",
            "confidence": 0.0, "updated_at": "2026-12-02"});
        let b = json!({
            "space": {"id": "default", "name": "默认"},
            "spaces": [{"id": "default", "name": "默认"}, {"id": "ws", "name": "工作空间"}],
            "rules": [mk("base1", "global", "", "基础规则", "基础内容".to_string()),
                      mk("a", "space", "ws", "规a", "内容一".repeat(10)),
                      mk("b", "space", "ws", "规b", "内容二".repeat(10)),
                      mk("c", "space", "ws", "规c", "内容三".repeat(10))]
        });
        // 预算 = 标题行 + 1 条规则行 + 尾注（占位 2 条被裁）的实测字符数——恰容 1 条+尾注
        let title = "📋 项目规则（空间：工作空间）：\n";
        let line = format!("- 规a：{}\n", "内容一".repeat(10));
        let footer = "（另有 2 条项目规则未注入）\n";
        let budget = title.chars().count() + line.chars().count() + footer.chars().count();
        let (out, route) = format_session_start_with_sp(&b, 2000, budget);
        assert!(route);
        let sec = out.split("📋 项目规则").nth(1).map(|s| format!("📋 项目规则{s}")).unwrap();
        assert!(sec.contains("- 规a：") && !sec.contains("- 规b：") && !sec.contains("- 规c："),
            "只放得下 1 条: {sec}");
        assert!(sec.contains("（另有 2 条项目规则未注入）"), "路由段尾注: {sec}");
        assert!(sec.chars().count() <= budget, "路由段 {} ≤ 预算 {budget}", sec.chars().count());
        // 一条都放不下 → 不出路由段（基础段在，路由段缺席）
        let (tiny, route2) = format_session_start_with_sp(&b, 2000, 10);
        assert!(!route2 && !tiny.contains("项目规则（空间"), "整段放不下不出路由段: {tiny}");
        assert!(tiny.contains("- 基础规则：基础内容"), "基础段不受影响");
        // 预算 0 → 全保无尾注
        let (all, route3) = format_session_start_with_sp(&b, 2000, 0);
        assert!(route3 && all.contains("- 规c："), "预算 0 全保");
        assert!(!all.contains("另有"), "预算 0 无尾注");
    }

    /// 基础组与路由组互不挤占：路由组很长时基础段输出不变，反之亦然（各走各的预算）
    #[test]
    fn route_and_base_budgets_independent() {
        let mk = |id: &str, scope: &str, sid: &str, title: &str, content: String| json!({
            "id": id, "scope": scope, "space_id": sid, "kind": "manual",
            "title": title, "content": content, "created_by": "app",
            "confidence": 0.0, "updated_at": "2026-12-02"});
        let b = json!({
            "space": {"id": "default", "name": "默认"},
            "spaces": [{"id": "default", "name": "默认"}, {"id": "ws", "name": "工作空间"}],
            "rules": [mk("base1", "global", "", "基础规则", "基础内容".repeat(100)),
                      mk("r1", "space", "ws", "项目规则甲", "内容一".repeat(10)),
                      mk("r2", "space", "ws", "项目规则乙", "内容二".repeat(10))]
        });
        let (small_route, _) = format_session_start_with_sp(&b, 2000, 60);
        let (big_route, _) = format_session_start_with_sp(&b, 2000, 5000);
        // 剥掉段间 \n\n 后对比基础段（路由段缺席时无分隔尾，trim_end 归一）
        let base_of = |s: &str| s.split("📋 项目规则").next().unwrap().trim_end().to_string();
        assert_eq!(base_of(&small_route), base_of(&big_route),
            "路由段预算变化不影响基础段逐字节输出");
        // 反向：基础预算变化不影响路由段（取路由段对比）
        let (base_tight, _) = format_session_start_with_sp(&b, 60, 5000);
        let route_of = |s: &str| s.split("📋 项目规则").nth(1).map(|x| x.to_string());
        assert_eq!(route_of(&base_tight), route_of(&big_route),
            "基础段预算变化不影响路由段逐字节输出");
    }

    /// 总闸：简报 2000 + 基础段满 2000 + 路由段满 2000 → 闸随路由段上调到 8000，
    /// 输出末尾是完整的尾注/换行、无截半条；旧 6000 闸同输入会截（对照证明上调必要）；
    /// 无路由段闸值仍是 6000
    #[test]
    fn route_total_gate_cap() {
        assert_eq!(session_start_cap(false, 2000), HOOK_CONTEXT_CAP, "无路由段闸值不变");
        assert_eq!(session_start_cap(true, 2000), HOOK_CONTEXT_CAP + 2000, "有路由段上调");
        assert_eq!(session_start_cap(true, 0), usize::MAX, "路由预算 0=不限不设闸");
        // 满载 bundle：简报恰 2000；基础段恰满 2000；路由段第一条接近占满、第二条
        //（30 字行 > 16 字尾注）被裁补尾注——总闸上调后输出末尾是完整的尾注文本
        // （无截半条；ctx.trim 去掉最后换行是 hook_context_output 既有契约，尾注
        // 文本完整即「不截半条」）
        let fill = |n: usize, ch: char| std::iter::repeat(ch).take(n).collect::<String>();
        // 基础段预算 2058：标题行 16 字 + "- 红线：" 5 字 + 换行 1 → content = 2058-22
        //（三段相加 6051 > 6000，旧闸必然截——对照演示才成立）
        let base_content = fill(2058 - 22, '基');
        // 路由标题行 17 字；r1 行 = 5 + 1950 + 1；尾注 16 字——预算恰容 r1+尾注（1989），
        // r2（行 36 字）试放必爆被裁
        let route_content = fill(1950, '项');
        let route_budget = 17 + (5 + 1950 + 1) + 16; // 1989
        let b = json!({
            "briefing_preview": fill(2000, '简'),
            "space": {"id": "default", "name": "默认"},
            "spaces": [{"id": "default", "name": "默认"}, {"id": "ws", "name": "工作空间"}],
            "rules": [
                {"id": "base1", "scope": "global", "kind": "manual", "created_by": "app",
                 "confidence": 0.0, "updated_at": "2026-12-01", "title": "红线",
                 "content": base_content},
                {"id": "r1", "scope": "space", "space_id": "ws", "kind": "manual",
                 "created_by": "app", "confidence": 0.0, "updated_at": "2026-12-02",
                 "title": "规r", "content": route_content},
                {"id": "r2", "scope": "space", "space_id": "ws", "kind": "manual",
                 "created_by": "app", "confidence": 0.0, "updated_at": "2026-12-01",
                 "title": "规s", "content": fill(30, '小')},
            ]
        });
        let (ctx, route) = format_session_start_with_sp(&b, 2058, route_budget);
        assert!(route);
        // 基础段 = 标题 16 + 行 2042 = 2058；路由段 = 标题 17 + r1 行 1956 + 尾注 16 = 1989
        assert_eq!(ctx.chars().count(), 2000 + 2 + 2058 + 2 + 1989,
            "三段相加（含段间 \\n\\n）恰 6051（>旧闸 6000）");
        let capped = hook_context_output_cap("SessionStart", &ctx, session_start_cap(true, route_budget));
        // ↑ 新闸 = 6000 + 1989 = 7989
        let v: Value = serde_json::from_str(&capped.unwrap()).unwrap();
        let out = v["hookSpecificOutput"]["additionalContext"].as_str().unwrap();
        assert_eq!(out.chars().count(), 6050, "新闸 7989 ≥ 6051：全文保留（-1=既有 trim 契约）");
        assert!(out.ends_with("（另有 1 条项目规则未注入）"),
            "闸上调后路由段尾注完整（不截半条，末尾换行被既有 trim 契约剥去）");
        // 对照：旧 6000 闸同输入会把路由段截半（证明上调是必要的）
        let old_cap = hook_context_output("SessionStart", &ctx).unwrap();
        let v2: Value = serde_json::from_str(&old_cap).unwrap();
        let old_out = v2["hookSpecificOutput"]["additionalContext"].as_str().unwrap();
        assert_eq!(old_out.chars().count(), 6000, "旧闸 6000 仍在（无路由段路径）");
        assert!(!old_out.ends_with("未注入）"), "旧闸 6000 同输入截掉路由段尾部");
    }

    /// hook_cmd stdin 取 cwd（纯函数）：非空字符串才用；空串/缺键/非串 → None
    #[test]
    fn hook_stdin_cwd_cases() {
        assert_eq!(hook_stdin_cwd(&json!({"cwd": "/ws/proj"})).as_deref(), Some("/ws/proj"));
        assert_eq!(hook_stdin_cwd(&json!({"cwd": ""})), None, "空串不用");
        assert_eq!(hook_stdin_cwd(&json!({})), None, "缺键不用");
        assert_eq!(hook_stdin_cwd(&json!({"cwd": 3})), None, "非字符串不用");
        assert_eq!(hook_stdin_cwd(&json!({"cwd": null})), None);
    }

    /// 本机/远端 bundle 请求参数（纯函数不触网）：无 cwd 与现状逐字节相同；有则携带
    #[test]
    fn hook_bundle_request_params_carry_cwd() {
        assert_eq!(hook_bundle_params_local(None), Vec::<(&str, String)>::new(),
            "无 cwd = 现状空参数表");
        assert_eq!(hook_bundle_args_remote(None), json!({}), "无 cwd = 现状空对象");
        assert_eq!(hook_bundle_params_local(Some("/ws/proj")),
            vec![("cwd", "/ws/proj".to_string())], "本机 GET 携 cwd");
        assert_eq!(hook_bundle_args_remote(Some("/ws/proj")),
            json!({"cwd": "/ws/proj"}), "远端 mcp_call 携 cwd");
    }

    #[test]
    fn t53_entity_cache_roundtrip_and_word_boundary_matching() {
        let bundle = json!({
            "top_entities": ["redis", "动态加价", "缓存", "ab", "FlatIndex"],
            "l0_index": [
                {"uri": "mem://memory/m1", "anchors": ["FlatIndex", "session_handoffs"]}
            ]
        });
        let hints = extract_bundle_entity_hints(&bundle);
        assert_eq!(hints, vec!["redis", "动态加价", "缓存", "FlatIndex", "session_handoffs"]);

        let tmp = std::env::temp_dir().join(format!("st-hook-t53-{}", std::process::id()));
        let cache_file = tmp.join("hook-entities-test.json");
        save_hook_entity_cache(&cache_file, &hints);
        let loaded = load_hook_entity_cache(&cache_file, HOOK_ENTITY_CACHE_TTL_SECS);
        assert_eq!(loaded, hints);

        // Saving empty hints clears stale cache atomically
        save_hook_entity_cache(&cache_file, &[]);
        assert!(load_hook_entity_cache(&cache_file, HOOK_ENTITY_CACHE_TTL_SECS).is_empty());

        // Expired cache when TTL is overridden by writing old timestamp
        std::fs::write(&cache_file, json!({"updated_at": 1, "entities": ["old_entity"]}).to_string()).unwrap();
        assert!(load_hook_entity_cache(&cache_file, HOOK_ENTITY_CACHE_TTL_SECS).is_empty());

        let merged = merge_hook_entities(loaded, "redis, ok, extra_entity");
        assert_eq!(merged, vec!["redis", "动态加价", "缓存", "FlatIndex", "session_handoffs", "extra_entity"]);

        // Cache path isolates different endpoints and workspaces
        assert_ne!(
            hook_entity_cache_path_for("http://127.0.0.1:21717", Some("/ws/a")),
            hook_entity_cache_path_for("https://remote.example.com", Some("/ws/a"))
        );

        // ASCII word boundary: "redis" matches "check redis timeout" but NOT "predispose"
        assert!(recall_triggered_with_entities("check redis timeout", &merged));
        assert!(!recall_triggered_with_entities("this predispose issue", &merged));
        // CJK entity substring match still works (including 2-char CJK)
        assert!(recall_triggered_with_entities("如何排查动态加价", &merged));
        assert!(recall_triggered_with_entities("排查缓存穿透", &merged));

        // Precision/recall tuning checks: generic HTTP concept Q&A should not false-trigger,
        // while concrete HTTP failures and architectural/release/reminder queries should trigger.
        assert!(!recall_triggered_with_entities("解释一下 HTTP 401 和 403 的区别", &merged));
        assert!(recall_triggered_with_entities("API 返回 HTTP 502", &merged));
        assert!(recall_triggered_with_entities("遇到 404 Not Found 报错", &merged));
        assert!(recall_triggered_with_entities("查一下 Shutong 的 MCP 三档权限是怎么划分的？", &merged));
        assert!(recall_triggered_with_entities("Remind me what we decided for remote /remote IPC isolation?", &merged));
        assert!(recall_triggered_with_entities("发布 macOS 安装包时为什么用 diskutil image create from？", &merged));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn recall_triggered_architecture_terms_and_negatives() {
        // Positive triggers from extended ZH architecture & system-engineering terms
        assert!(recall_triggered("Tauri v2 桌面壳和 Android 端如何做 IPC 隔离？"));
        assert!(recall_triggered("发布失败时如何回滚双库？"));
        assert!(recall_triggered("这个接口的鉴权和幂等怎么设计的？"));

        // Negative non-triggers must remain false
        assert!(!recall_triggered("解释一下 HTTP 401 和 403 的区别"));
        assert!(!recall_triggered("Explain TCP 3-way handshake briefly"));
        assert!(!recall_triggered("用一句话总结什么是快速排序"));
        assert!(!recall_triggered("写一个 Python 函数计算斐波那契数列"));
        assert!(!recall_triggered("收到，开始吧"));
    }

    #[test]
    fn i4_2_english_engineering_triggers_and_negatives() {
        // Positive triggers from English engineering/architecture terms & phrases
        assert!(recall_triggered("How should we handle database rollback on failure?"));
        assert!(recall_triggered("Plan the SQLite schema migration for v2"));
        assert!(recall_triggered("Is this retry endpoint idempotent?"));
        assert!(recall_triggered("Check workspace isolation boundaries"));
        assert!(recall_triggered("Update the table schema before release"));
        assert!(recall_triggered("Write a postmortem for yesterday's outage"));
        assert!(recall_triggered("Review the service architecture"));
        assert!(recall_triggered("How does token auth work here?"));
        assert!(recall_triggered("Add a circuit breaker to the upstream client"));
        assert!(recall_triggered("Configure a rate limit on the public API"));

        // Word-boundary non-triggers for new EN terms/phrases
        assert!(!recall_triggered("Who is the author of this book?"));
        assert!(!recall_triggered("Draw a schematic diagram"));
        assert!(!recall_triggered("There is an accurate limitation to note"));

        // Generic English QA, coding, and chitchat negatives must remain false
        assert!(!recall_triggered("Explain TCP 3-way handshake briefly"));
        assert!(!recall_triggered("What is 2 + 2?"));
        assert!(!recall_triggered("Write a Python function to compute Fibonacci"));
        assert!(!recall_triggered("Give me a bash one-liner to count lines in a file"));
        assert!(!recall_triggered("Convert 100 USD to cents"));
        assert!(!recall_triggered("hello"));
        assert!(!recall_triggered("thanks!"));
        assert!(!recall_triggered("sounds good, go ahead"));
    }

    #[test]
    fn i18n_hook_is_zh_precedence_and_en_formatting() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let st_home = std::env::temp_dir().join(format!("st_i18n_hook_{}_{}", std::process::id(), nanos));
        std::fs::create_dir_all(&st_home).unwrap();
        std::fs::write(st_home.join("config.json"), r#"{"ui_locale":"zh-CN"}"#).unwrap();

        {
            let _guard = crate::test_env::EnvGuard::lock(&["ST_HOME", "ST_LANG", "LC_ALL", "LANG"]);
            std::env::set_var("ST_HOME", &st_home);
            std::env::remove_var("ST_LANG");
            std::env::set_var("LC_ALL", "en_US.UTF-8");
            std::env::set_var("LANG", "en_US.UTF-8");
            assert!(hook_is_zh(), "config.json ui_locale=zh-CN should resolve true");

            std::env::set_var("ST_LANG", "en");
            assert!(!hook_is_zh(), "ST_LANG=en should override config.json ui_locale");

            std::env::remove_var("ST_LANG");
            std::fs::write(st_home.join("config.json"), r#"{}"#).unwrap();
            assert!(!hook_is_zh(), "LC_ALL=en_US.UTF-8 should resolve false");

            std::env::remove_var("LC_ALL");
            std::env::set_var("LANG", "zh_CN.UTF-8");
            assert!(hook_is_zh(), "LANG=zh_CN.UTF-8 should resolve true");
        }

        let bundle = json!({
            "briefing_preview": "# Briefing",
            "space": {"id": "default", "name": "Default"},
            "spaces": [{"id": "ws", "name": "Work"}],
            "rules": [
                {"id": "r1", "scope": "global", "title": "Auth", "content": "Never log keys"},
                {"id": "r2", "scope": "space", "space_id": "ws", "title": "API", "content": "Keep parity"}
            ],
            "l0_index": [
                {"uri": "mem://memory/m1", "kind": "decision", "title": "Use SQLite", "anchors": ["db"]}
            ]
        });
        let (en_ctx, route) = format_session_start_with_sp_lang(&bundle, 2000, 5000, false);
        assert!(route);
        assert!(en_ctx.contains("📋 Team Rules Stack (active in session):"));
        assert!(en_ctx.contains("- Auth: Never log keys"));
        assert!(en_ctx.contains("📋 Project Rules (space: Work):"));
        assert!(en_ctx.contains("🗂️ L0 Knowledge Index"));

        let banner_en = format_handoff_banner_lang(&json!({"from_tool": "codex", "payload_md": "step 1"}), false);
        assert!(banner_en.contains("🤝 Auto-handoff context (from `codex`, claimed once):"));

        let hits = vec![json!({
            "kind": "memory",
            "title": "Sync rule",
            "date": "2026-09-14",
            "text": "Always check lockstep",
            "related": [{"relation": "supports", "title": "Doc A", "reason": "same scope"}]
        })];
        let recall_en = format_recall_context_lang(&hits, false);
        assert!(recall_en.starts_with("Related Team Memory (auto-recalled by Shutong; cite filenames):"));
        assert!(recall_en.contains("- Memory · Sync rule (2026-09-14): Always check lockstep"));
        assert!(recall_en.contains("↳ Related [supports] Doc A — same scope"));

        let _ = std::fs::remove_dir_all(&st_home);
    }
}
