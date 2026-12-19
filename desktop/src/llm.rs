// ═══ 结构重构 自 serve 内嵌迁出（纯结构搬移零行为变化）═══
// 模块：llm——内核 LLM 客户端三件套（：async llm_chat / llm_chat_with / extract_json）。
// 刻意不做根部 glob 重导出（lib.rs 根无 `pub(crate) use llm:*;`）：agent.rs 已有同名同步版
// llm_chat -> Option<String>，且经根部 `use agent:*` 占用根命名空间该名；若本模块 async 版
// （-> Result<String,String>）也重导出到根，根部同名二义（E0659）会波及 queue.rs 等处裸
// `llm_chat` 调用的解析。同名不同签名两 fn 分居 agent / llm 两模块；lib.rs（serve）通过
// 函数体头部 `use crate:llm:{…}` 消歧，其余处经模块路径 crate:llm:… 访问。
// 显式导入：同名消歧纪律见文件头注释
// NATIVE_AUTOMATION_CONTEXT（thread_local!）+ record_rust_llm_usage 自 sync.rs
// 原样迁入（LLM 域归位，纯结构搬移零行为变化）；引用方直改 crate:llm:… 不留兼容转发。
// LLM 配置族并入；经根部显式清单重导出（三件套仍不重导出）
use crate::{Connection, data_file, kernel_db, llm_budget_cap, llm_day_calls, local_llm_once, log_event, now_utc, queue_conn, token_budget_check};
use crate::model_catalog::ModelMeta;

/// ═══ ：provider 健康冷却 ═══
/// 连败 CD_THRESHOLD 次 → 冷却 CD_SECS 秒；冷却期满即半开放行（下次调用即探测）。
/// 红线不变：冷却只让失败云跳到下一顺位云，绝不自动降级本地。
pub(crate) const CD_THRESHOLD: u32 = 3;
pub(crate) const CD_SECS: u64 = 600;

pub(crate) struct CooldownState {
    pub(crate) failures: u32,
    pub(crate) until: Option<std::time::Instant>,
}

impl CooldownState {
    pub(crate) fn new() -> Self { Self { failures: 0, until: None } }
    pub(crate) fn in_cooldown(&self, now: std::time::Instant) -> bool {
        matches!(self.until, Some(u) if now < u)
    }
    pub(crate) fn remaining_secs(&self, now: std::time::Instant) -> u64 {
        match self.until { Some(u) if now < u => (u - now).as_secs(), _ => 0 }
    }
    pub(crate) fn on_success(&mut self) { self.failures = 0; self.until = None; }
    /// 入参版内部逻辑：仅供测试注入时点做时间推演；生产调用一律走无参 on_fail
    pub(crate) fn on_fail_at(&mut self, now: std::time::Instant) {
        self.failures = self.failures.saturating_add(1);
        if self.failures >= CD_THRESHOLD { self.until = Some(now + std::time::Duration::from_secs(CD_SECS)); }
    }
    /// E-：冷却起点必须自取真实失败时刻——调用方若传循环前捕获的 now，
    /// 多槽位串行 failover（单供应商超时上限 240s）下末位供应商的起点最多提前
    /// 480s，600s 冷却实际只剩 ~120s，闸门被击穿。
    /// in_cooldown/remaining_secs 保持入参不动：全部调用点均即时取 now 无偏差，
    /// 且测试依赖入参做时间推演（只改确有偏差的方法）。
    pub(crate) fn on_fail(&mut self) { self.on_fail_at(std::time::Instant::now()); }
}

pub(crate) fn provider_cooldown() -> &'static std::sync::Mutex<std::collections::HashMap<String, CooldownState>> {
    static M: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, CooldownState>>> =
        std::sync::OnceLock::new();
    M.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

// ═══ （迭代，）：模型调用失败留痕与健康面 ═══
// 401/5xx/断网这类「发出后失败」被压成
// LlmSendError:AttemptFailedWhy 后被调用方 .ok 吞掉、零日志；「无可用供应商」分支
// 同样零留痕——Key 失效三夜无人知晓。本节把每次失败登记到进程级 last_failure 槽 +
// 写 warn 日志（scope="llm"，T4 巡检依赖此口径）+ 同 (provider,why,status) 300s 窗口去重。
// 凭据红线：message 入日志/登记前由调用方把本次请求 Key 子串掩成 ***（Key 仅调用方可见）。

/// 同 (provider, why, status) 失败日志去重窗口（秒）——窗内只累加 count 不重复写日志
pub(crate) const LLM_FAIL_LOG_DEDUPE_SECS: u64 = 300;

/// 最近一次失败登记槽（进程级；内核启动后尚无失败为 None）。锁毒化容忍（全库范式）。
fn llm_last_failure_slot() -> &'static std::sync::Mutex<Option<serde_json::Value>> {
    static M: std::sync::OnceLock<std::sync::Mutex<Option<serde_json::Value>>> = std::sync::OnceLock::new();
    M.get_or_init(|| std::sync::Mutex::new(None))
}

/// 失败日志去重表，key=(provider|why|status) -> 最近一次写日志时刻（进程级）。
fn llm_fail_dedupe() -> &'static std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>> {
    static M: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>> =
        std::sync::OnceLock::new();
    M.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// 读取最近一次模型调用失败（健康面 /api/v2/llm/health 的 last_failure 键消费；
/// 内核启动后尚无失败为 None → 响应里 last_failure 为 null）。
pub(crate) fn llm_last_failure() -> Option<serde_json::Value> {
    llm_last_failure_slot().lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// T1 补（端到端验证 ）：最近一次成功调用时刻（进程级；内核启动后尚无成功为 None）。
fn llm_last_success_slot() -> &'static std::sync::Mutex<Option<String>> {
    static M: std::sync::OnceLock<std::sync::Mutex<Option<String>>> = std::sync::OnceLock::new();
    M.get_or_init(|| std::sync::Mutex::new(None))
}

/// T1 补：读取最近一次成功调用时刻（健康面 last_success 键；巡检脚本据「末次失败 vs 末次
/// 成功」判模型是否仍故障，不读库——kernel.db 为 WAL，immutable 快照读看不到未 checkpoint
/// 的最新行，端到端实测恢复并成功 9 次后仍读成「从未成功」）。
pub(crate) fn llm_last_success() -> Option<String> {
    llm_last_success_slot().lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// T1 补：成功登记——记 last_success；若失败登记槽里有尚未恢复的失败，写一条恢复留痕
///（info，scope=llm，每个故障期一条）并把该登记标记 recovered。恢复行是巡检脚本日志兜底
/// 信号的另一半（内核重启后内存登记即失，日志仍可判「末次失败 vs 末次恢复」）。
/// 只在「拿到非空模型回复」的出口调用：原先挂在 record_rust_llm_usage 开头，
/// 而 empty_content 形态先入账再判空——同一次失败会先记成功并写一条「恢复」行，
/// 巡检据此把仍在故障的模型判成已恢复。
pub(crate) fn note_llm_success(source: &str) {
    *llm_last_success_slot().lock().unwrap_or_else(|e| e.into_inner()) = Some(now_utc());
    let mut slot = llm_last_failure_slot().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(f) = slot.as_mut() {
        if f["recovered"].as_bool() != Some(true) {
            log_event("info", "llm", &format!(
                "云 LLM 调用恢复: source={source}（此前失败: 形态={} {}{}）",
                f["why"].as_str().unwrap_or("?"),
                f["status"].as_u64().map(|s| format!("HTTP {s} ")).unwrap_or_default(),
                f["message"].as_str().unwrap_or("")));
            f["recovered"] = serde_json::json!(true);
        }
    }
}

/// 去重判定纯函数（免环境单测）——key 首次出现或已在窗口外 → 写日志（刷新 seen 并
/// 返回 true）；窗口内 → 不写（返回 false，且不刷新 seen：窗口锚定最近一次真实写日志时刻，
/// 连续失败按固定节拍每 window 秒放行一条，而非「最后一条起算」无限抑制）。
fn llm_fail_should_log(seen: &mut std::collections::HashMap<String, std::time::Instant>,
    key: &str, now: std::time::Instant, window: std::time::Duration) -> bool {
    match seen.get(key) {
        // 窗内（距最近一次真实写日志 < window）→ 抑制，不刷新 seen
        Some(prev) if now.duration_since(*prev) < window => false,
        // 首次出现或窗外 → 放行并刷新 seen（窗口锚定本次写日志时刻）
        _ => { seen.insert(key.to_string(), now); true }
    }
}

/// 脱敏——message 里本次请求 Key 子串一律替换为 ***（凭据红线：Key 原文绝不入日志/登记）。
/// key 为空时原样返回（无可掩内容）。掩码后再由 note_llm_failure 截 200 字。
fn mask_llm_key(message: &str, key: &str) -> String {
    if key.is_empty() { message.to_string() } else { message.replace(key, "***") }
}

/// 从非 2xx 响应体提取错误文案（依次尝试 error.message → error(字符串) → message →
/// error.code，都无则空串）。error.code 为字符串取其值、为数字取其字面量。
fn extract_llm_error_message(body: &str) -> String {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else { return String::new(); };
    if let Some(s) = v["error"]["message"].as_str() { return s.to_string(); }
    if let Some(s) = v["error"].as_str() { return s.to_string(); }
    if let Some(s) = v["message"].as_str() { return s.to_string(); }
    let code = &v["error"]["code"];
    if let Some(s) = code.as_str() { return s.to_string(); }
    if !code.is_null() { return code.to_string(); }
    String::new()
}

/// 修：一次失败的留痕决策（纯函数）——返回 (是否写日志, count)。
/// recovered=登记槽里的失败已标记恢复 → 视为新故障期：清掉去重键立即写一行、count 从 1 起
///（否则恢复后 300s 内同签名再失败会被去重压掉一行，日志兜底信号误判「已恢复」，
/// 且 count 跨故障期累加失真）；同签名且窗内被去重 → count 承接上次 +1；其余 count=1。
fn llm_fail_decide(seen: &mut std::collections::HashMap<String, std::time::Instant>,
    recovered: bool, same_sig: bool, prev_count: u64, key: &str, now: std::time::Instant,
    window: std::time::Duration) -> (bool, u64) {
    if recovered { seen.remove(key); }
    let should_log = llm_fail_should_log(seen, key, now, window);
    let count = if same_sig && !recovered && !should_log { prev_count + 1 } else { 1 };
    (should_log, count)
}

/// 登记一次模型调用失败——
/// a. 组装 {ts,provider,model,why,status,message(截 200 字),count} 写入进程级 last_failure 槽
/// （同签名连败 count 累加；上一故障期已恢复则 count 从 1 起——新故障期）；
/// b. log_event("warn","llm",…) 留痕（T4 巡检快信号依赖 scope="llm" warn 行）；
/// c. 同 (provider,why,status) 300s 窗口去重：窗内只累加 count、不重复写日志；上一故障期
/// 已恢复则不受去重约束（新故障期首行必写）。
/// 调用方须在传入前完成 Key 掩码（Key 仅调用方作用域可见，本函数不持有 Key）。
fn note_llm_failure(provider: &str, model: &str, why: &str, status: Option<u16>, message: &str) {
    // a. message 截 200 字（Key 掩码已由调用方完成；此处只控长度）
    let msg: String = message.chars().take(200).collect();
    // c. 去重判定：同 (provider,why,status) 在窗口内只累加 count、不重复写日志
    let dedupe_key = format!("{provider}|{why}|{}",
        status.map(|s| s.to_string()).unwrap_or_else(|| "-".into()));
    let now_inst = std::time::Instant::now();
    let should_log = {
        // 锁序恒为 登记槽 → 去重表（去重表别处不单独持有，无锁序环）
        let mut slot = llm_last_failure_slot().lock().unwrap_or_else(|e| e.into_inner());
        let recovered = slot.as_ref().map(|v| v["recovered"].as_bool() == Some(true)).unwrap_or(false);
        let same_sig = !recovered && slot.as_ref().map(|v|
            v["provider"].as_str() == Some(provider)
                && v["why"].as_str() == Some(why)
                && v["status"].as_u64() == status.map(|s| s as u64)
        ).unwrap_or(false);
        let prev = slot.as_ref().and_then(|v| v["count"].as_u64()).unwrap_or(0);
        let mut seen = llm_fail_dedupe().lock().unwrap_or_else(|e| e.into_inner());
        let (log, count) = llm_fail_decide(&mut seen, recovered, same_sig, prev, &dedupe_key, now_inst,
            std::time::Duration::from_secs(LLM_FAIL_LOG_DEDUPE_SECS));
        *slot = Some(serde_json::json!({
            "ts": now_utc(), "provider": provider, "model": model, "why": why,
            "status": status, "message": &msg, "count": count,
        }));
        log
    };
    // b. warn 日志留痕（T4 巡检快信号依赖 scope="llm" warn 行；窗内去重不重复写）
    if should_log {
        let status_str = status.map(|s| format!("HTTP {s} ")).unwrap_or_default();
        log_event("warn", "llm",
            &format!("云 LLM 调用失败: provider={provider} model={model} 形态={why} {status_str}{msg}"));
    }
}

/// 修：reqwest 错误文案——Display 只给「error sending request for url (完整 URL)」，
/// 原因链藏在 source 里：所有网络故障一个样，且把供应商 base_url 带进日志与健康面
///（/api/v2/llm/health 对 viewer 身份可读）。这里去掉 URL，取原因链最深一层作文案
///（DNS 解析失败 / Connection refused / 证书错误 / timed out 可区分），不含请求头与 Key。
fn reqwest_error_text(e: reqwest::Error) -> String {
    let mut root: &dyn std::error::Error = &e;
    while let Some(next) = root.source() { root = next; }
    let cause = root.to_string();
    let head = e.without_url().to_string();
    if cause.is_empty() || cause == head { head } else { format!("{head}: {cause}") }
}

pub(crate) fn llm_cfg() -> Option<(String, String, String)> {
    llm_cfgs().into_iter().next().map(|(b, k, m, _a)| (b, k, m))
}

/// 供应商协议判定：显式 format 优先；未标注时按 base_url 含 "anthropic" 推断（Coding Plan 端点惯例）
pub(crate) fn llm_is_anthropic(base: &str, format: Option<&str>) -> bool {
    match format {
        Some("anthropic") => true,
        Some("openai") => false,
        _ => base.contains("anthropic"),
    }
}

pub(crate) fn llm_cfgs() -> Vec<(String, String, String, bool)> {
    llm_cfgs_id().into_iter().map(|(_, b, k, m, a)| (b, k, m, a)).collect()
}

/// 带 provider id 的有序云配置（冷却表按 id 记账）
/// 供应商协议判定（自包含——顶层不可引用 main 内同名工具）
pub(crate) fn llm_proto(base: &str, format: Option<&str>) -> bool {
    match format {
        Some("anthropic") => true,
        Some("openai") => false,
        _ => base.contains("anthropic"),
    }
}

pub(crate) fn llm_cfgs_id() -> Vec<(String, String, String, String, bool)> {
    let Ok(t) = std::fs::read_to_string(data_file("llm.json")) else { return vec![]; };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) else { return vec![]; };
    if v["route_mode"].as_str().unwrap_or("cloud") != "cloud" { return vec![]; }
    if let Some(providers) = v["providers"].as_object() {
        let mut order: Vec<&str> = v["cloud_order"].as_array().map(|a| a.iter()
            .filter_map(|x| x.as_str()).collect()).unwrap_or_default();
        if !v["failover_enabled"].as_bool().unwrap_or(false) { order.truncate(1); }
        return order.into_iter().filter_map(|id| {
            let p = providers.get(id)?;
            if !p["enabled"].as_bool().unwrap_or(true) { return None; }
            let base = p["base_url"].as_str()?.trim_end_matches('/').to_string();
            let anthropic = llm_proto(&base, p["format"].as_str());
            Some((id.to_string(), base, p["api_key"].as_str()?.to_string(), p["model"].as_str()?.to_string(), anthropic))
        }).filter(|(_i,b,k,m,_a)| !b.is_empty() && !k.is_empty() && !m.is_empty()).collect();
    }
    match (v["base_url"].as_str(), v["api_key"].as_str(), v["model"].as_str()) {
        (Some(b), Some(k), Some(m)) if !b.is_empty() && !k.is_empty() =>
            vec![("default".into(), b.trim_end_matches('/').into(), k.into(), m.into(),
                llm_proto(b, v["format"].as_str()))],
        _ => vec![],
    }
}

// ═══ ：模型目录消费——thinking 开关 / 云路径裁窗 / max_output 钳制 ═══
// 核心纪律：元数据未知（目录不认识 + 无用户 meta 覆盖）→ 行为与现状逐字节一致；
// 所有新逻辑都在「已知 meta」分支内。元数据来源：llm.json 生效 provider 条目的可选
// "meta" 对象（持久化通道）× model_catalog 静态目录，经 merged_meta 合并。

/// 当前生效 provider 条目的模型元数据（用户 meta 覆盖 × 静态目录合并）。
/// 读取口径与 llm_cfgs_id 完全同序（route_mode=cloud 才有云条目；cloud_order 顺序、
/// failover 关闭时只认首条、enabled/base/key/model 有效性过滤）——在该生效顺序里找
/// model 一致（trim + ASCII 大小写不敏感，与目录归一口径对齐）的首个条目，取其可选
/// meta 经 merged_meta 合并静态目录；无匹配条目时 user meta 视同 None → 纯静态目录
///（静态值仍是对该模型名成立的事实知识）。
/// 返回 None = 目录不认识且无用户覆盖 → 消费侧（thinking/钳制/裁窗）全部跳过，
/// 请求与现状逐字节一致（此处验收红线）。
/// llm_cfgs_id 本体签名不动（被全库引用），本助手独立读取 llm.json。
pub(crate) fn llm_meta_for(model: &str) -> Option<ModelMeta> {
    let t = std::fs::read_to_string(data_file("llm.json")).ok()?;
    let v = serde_json::from_str::<serde_json::Value>(&t).ok()?;
    if v["route_mode"].as_str().unwrap_or("cloud") != "cloud" { return None; }
    let want = model.trim();
    let user_meta = if let Some(providers) = v["providers"].as_object() {
        let mut order: Vec<&str> = v["cloud_order"].as_array().map(|a| a.iter()
            .filter_map(|x| x.as_str()).collect()).unwrap_or_default();
        if !v["failover_enabled"].as_bool().unwrap_or(false) { order.truncate(1); }
        order.iter().filter_map(|id| providers.get(*id))
            .filter(|p| p["enabled"].as_bool().unwrap_or(true))
            .find(|p| {
                let nonempty = |x: &serde_json::Value| x.as_str().map(|s| !s.is_empty()).unwrap_or(false);
                nonempty(&p["base_url"]) && nonempty(&p["api_key"])
                    && p["model"].as_str().map(|m| !m.is_empty()
                        && m.trim().eq_ignore_ascii_case(want)).unwrap_or(false)
            })
            .and_then(|p| p.get("meta"))
    } else {
        // 旧版顶层单供应商形态：model 一致且 base/key 非空时读顶层可选 meta
        //（历史配置无此键 → None → 纯静态，行为不变）
        let nonempty = |x: &serde_json::Value| x.as_str().map(|s| !s.is_empty()).unwrap_or(false);
        if nonempty(&v["base_url"]) && nonempty(&v["api_key"])
            && v["model"].as_str().map(|m| !m.is_empty()
                && m.trim().eq_ignore_ascii_case(want)).unwrap_or(false) {
            v.get("meta")
        } else { None }
    };
    crate::model_catalog::merged_meta(model, user_meta)
}

// ── B12 纯函数族（估token / 预算 / 钳制 / 裁窗 / thinking 开关）——全部可单测，不碰网络 ──

// 估token口径（刻意保守高估：宁可多裁，绝不撑爆真实窗口）：
// ASCII 按 0.25 token/字符（4 字符≈1 token）；CJK 及其余一切非 ASCII 字符
//（汉字/全角标点/emoji 等）按 1 token/字。整数化实现：ASCII 记 1 当量、
// 非 ASCII 记 4 当量，4 当量 = 1 token，向上取整。
const ASCII_TOKEN_UNITS: u64 = 1;
const CJK_TOKEN_UNITS: u64 = 4;
const TOKEN_UNITS_PER_TOKEN: u64 = 4;

fn char_units(c: char) -> u64 {
    if c.is_ascii() { ASCII_TOKEN_UNITS } else { CJK_TOKEN_UNITS }
}

/// 保守估token（CJK 1 token/字、ASCII 0.25 token/字符，向上取整）
pub(crate) fn estimate_tokens(s: &str) -> u64 {
    let units = s.chars().map(char_units).fold(0u64, |a, b| a.saturating_add(b));
    units.saturating_add(TOKEN_UNITS_PER_TOKEN - 1) / TOKEN_UNITS_PER_TOKEN
}

/// max_output 钳制（只降不升）——meta 未知、或 max_output=0（静态未知且用户
/// 未给该字段，约定 0=「不限/未知」）一律不钳；仅调用方请求值超上限时降。
pub(crate) fn clamp_max_tokens_with_meta(meta: Option<ModelMeta>, max_tokens: u64) -> u64 {
    match meta {
        Some(m) if m.max_output > 0 && max_tokens > m.max_output as u64 => m.max_output as u64,
        _ => max_tokens,
    }
}

/// 输入 token 预算 = ctx_window − max_tokens − 512 安全边（饱和减法）。
/// 预算为 0（小窗模型或 max_tokens 顶满）时调用方不裁——裁到空仍必超窗，
/// 保持现状交 provider 报错。
pub(crate) fn ctx_budget_tokens(meta: ModelMeta, max_tokens: u64) -> u64 {
    let mt = u32::try_from(max_tokens).unwrap_or(u32::MAX);
    meta.ctx_window.saturating_sub(mt).saturating_sub(512) as u64
}

/// B12 单 prompt 形态截断标记（追加为独立一行）
const CTX_TRIM_MARKER: &str = "\n…[输入超出上下文窗口已截断]";
/// B12 messages 形态单条中段截断标记
const MID_TRUNC_MARKER: &str = "…[单条消息超出上下文窗口已中段截断]";

/// 单 prompt 形态裁窗——system（我方任务指令模板，承载任务语义）优先整体保留，
/// 超支全部记在 user 上：user 保留头部至预算长，尾部追加截断标记行。
/// 未超预算时逐字节原样返回（trimmed=false）。极端小预算（不足标记行本身）时
/// user 退化为仅标记行——估token口径已保守高估 2~4 倍，真实窗口仍安全。
/// 返回 (system, user, 是否发生截断)。
pub(crate) fn trim_prompt_to_budget(system: &str, user: &str, budget: u64) -> (String, String, bool) {
    let sys_est = estimate_tokens(system);
    let usr_est = estimate_tokens(user);
    if sys_est.saturating_add(usr_est) <= budget {
        return (system.to_string(), user.to_string(), false);
    }
    let marker_est = estimate_tokens(CTX_TRIM_MARKER);
    // user 可用预算 = 总预算 − system − 标记行（饱和；极端小预算退化为 0=只留标记）
    let allow_units = budget.saturating_sub(sys_est).saturating_sub(marker_est)
        .saturating_mul(TOKEN_UNITS_PER_TOKEN);
    let mut kept = String::new();
    let mut used_units = 0u64;
    for c in user.chars() {
        let cu = char_units(c);
        if used_units + cu > allow_units { break; }
        kept.push(c);
        used_units += cu;
    }
    kept.push_str(CTX_TRIM_MARKER);
    (system.to_string(), kept, true)
}

/// messages 形态单条中段截断——保留头 20% + 尾 60%（按估token当量），
/// 中段以标记替代（余 20% 为标记取整余量，头+尾 ≤ 预算恒成立）。
/// 内容未超 allowance 时原样返回。
#[allow(dead_code)] // 当前两云入口均为 system+user 单 prompt 形态；随 trim_messages_to_budget 预置多消息形态
pub(crate) fn mid_truncate(content: &str, allowance: u64) -> String {
    if estimate_tokens(content) <= allowance { return content.to_string(); }
    let marker_est = estimate_tokens(MID_TRUNC_MARKER);
    let body_allow = allowance.saturating_sub(marker_est);
    if body_allow == 0 { return MID_TRUNC_MARKER.to_string(); }
    let head_allow = body_allow * 20 / 100; // 头 20%
    let tail_allow = body_allow * 60 / 100; // 尾 60%（头+尾=80%，余 20% 给标记取整误差）
    let chars: Vec<char> = content.chars().collect();
    let mut head_end = 0usize;
    let mut acc = 0u64;
    let head_budget = head_allow.saturating_mul(TOKEN_UNITS_PER_TOKEN);
    for (i, &c) in chars.iter().enumerate() {
        if acc + char_units(c) > head_budget { break; }
        acc += char_units(c);
        head_end = i + 1;
    }
    let mut tail_start = chars.len();
    let mut acc = 0u64;
    let tail_budget = tail_allow.saturating_mul(TOKEN_UNITS_PER_TOKEN);
    for i in (0..chars.len()).rev() {
        if acc + char_units(chars[i]) > tail_budget { break; }
        acc += char_units(chars[i]);
        tail_start = i;
    }
    // 头 20% + 尾 60% ≤ 100%，内容超窗时头尾必不相交（超窗即 units > 预算总当量）
    let head: String = chars[..head_end].iter().collect();
    let tail: String = chars[tail_start..].iter().collect();
    format!("{head}{MID_TRUNC_MARKER}{tail}")
}

/// messages 形态裁窗——system 消息整体保留（我方指令）；非 system 从最新往旧
/// 连续保留（最旧非 system 先丢，保留段=最新连续段）；若最新单条即超预算 →
/// 对该条中段截断（头 20% 尾 60% + 标记）。输出顺序 = system 组在前 + 保留的
/// 非 system 按原序在后。当前两云入口均为 system+user 单 prompt 形态，本纯函数
/// 为多消息调用方预置并以单测钉死丢弃序契约（ 票验收项），暂无生产调用方。
/// 入参 (is_system, content)；返回 (裁后列表, 是否发生改动)。
#[allow(dead_code)]
pub(crate) fn trim_messages_to_budget(msgs: &[(bool, String)], budget: u64) -> (Vec<(bool, String)>, bool) {
    let ests: Vec<u64> = msgs.iter().map(|(_, c)| estimate_tokens(c)).collect();
    let total = ests.iter().fold(0u64, |a, b| a.saturating_add(*b));
    if total <= budget { return (msgs.to_vec(), false); }
    // system 整体保留并计其预算
    let mut out: Vec<(bool, String)> = Vec::new();
    let mut sys_est = 0u64;
    for ((is_sys, c), e) in msgs.iter().zip(&ests) {
        if *is_sys { sys_est = sys_est.saturating_add(*e); out.push((*is_sys, c.clone())); }
    }
    let non_idx: Vec<usize> = (0..msgs.len()).filter(|&i| !msgs[i].0).collect();
    let mut remaining = budget.saturating_sub(sys_est);
    // 从最新往旧连续保留（首个放不下的即止，更旧全丢）
    let mut keep_count = 0usize;
    for &i in non_idx.iter().rev() {
        let e = ests[i];
        if e <= remaining { remaining -= e; keep_count += 1; } else { break; }
    }
    if keep_count == 0 {
        // 最新单条即超预算：只保 system + 中段截断的最新一条
        if let Some(&i) = non_idx.last() {
            out.push((false, mid_truncate(&msgs[i].1, remaining)));
        }
    } else {
        for &i in &non_idx[non_idx.len() - keep_count..] {
            out.push((false, msgs[i].1.clone()));
        }
    }
    (out, true)
}

/// thinking 开关——meta 已知且 reasoning=true 时自请求体摘除 "thinking" 块
///（省略而非显式 enabled：成本行为交给 provider 缺省，最保守）。显式目录声明才
/// 启用推理，防推理模型行为突变；其余一切情况（meta 未知 / reasoning=false）
/// 不动请求体，保持 disabled 现状（逐字节一致）。
pub(crate) fn apply_thinking_switch(body: &mut serde_json::Value, meta: Option<ModelMeta>) {
    apply_think_override(body, meta, None);
}

/// 同步调用的 thinking 覆盖版（图谱抽取修复 ）：think=None 按模型目录（即
/// apply_thinking_switch，行为保持一致）；Some(false) 强制关——保留 disabled 块，目录声明可
/// 推理也不摘；Some(true) 强制开——摘除 disabled 块。非 Anthropic 形态请求体没有 thinking 键，
/// 三种取值都是无操作。纯函数供单测。
pub(crate) fn apply_think_override(body: &mut serde_json::Value, meta: Option<ModelMeta>, think: Option<bool>) {
    let drop_disabled = match think {
        Some(true) => true,
        Some(false) => false,
        None => matches!(meta, Some(m) if m.reasoning),
    };
    if drop_disabled {
        body.as_object_mut().expect("请求体恒为 json! 构造的 object").remove("thinking");
    }
}

/// 云路径输入裁窗包装（两云调用入口共用）——meta 已知 ctx_window、预算>0、
/// 且实际超预算时裁剪（单 prompt 形态），并 eprintln 一行告警（模型名/原长/截后长，
/// 不 fail）；其余情况返回 None，调用方沿用原入参（保持一致）。
pub(crate) fn trim_input_for_ctx(model: &str, meta: Option<ModelMeta>, max_tokens: u64,
    system: &str, user: &str) -> Option<(String, String)> {
    let m = meta?;
    if m.ctx_window == 0 { return None; } // 0=未知（静态未知且用户未给），不裁
    let budget = ctx_budget_tokens(m, max_tokens);
    if budget == 0 { return None; }
    let (s, u, trimmed) = trim_prompt_to_budget(system, user, budget);
    if !trimmed { return None; }
    eprintln!("[ctx-trim] model={model} 输入超窗已截断：估 {} tokens → {} tokens（预算 {budget}，口径 CJK 1/字 ASCII 0.25/字符）",
        estimate_tokens(system).saturating_add(estimate_tokens(user)),
        estimate_tokens(&s).saturating_add(estimate_tokens(&u)));
    Some((s, u))
}

// ── 后台专用模型路由（对标旧版：后台智能单独选便宜模型，交互不降级）──
/// 后台用途集合：命中才允许被 background_model 抢占路由；
/// 交互类（source_ask 资料问答 / graph_ask 图谱问答 / llm_debug 调试）刻意不进——交互永远走主用模型。
/// kernel_async 是异步云路径（wiki 生成/图谱洞察/记忆冲突判断等）唯一入账 purpose；wiki_gen 为前瞻预留。
pub(crate) const BACKGROUND_PURPOSES: &[&str] = &[
    "kernel_sync", "kernel_async", "wiki_gen", "wiki_topic_summary",
    "agent", "agent_summary", "source_distill", "source_report", "skill_bench",
    // 增强项 / ：提炼出口定型与存量回填的分类调用。此前记在 kernel_sync 下；单列是为了
    // 用量账本能分开看。留在后台集合里，选模型的路径与生产演练时一致（演练用的就是 kernel_sync）。
    "classify",
];

/// llm.json 顶层 background_model 键（后台任务路由的便宜模型名，按 model 名匹配；空=不启用）
pub(crate) fn llm_background_model() -> String {
    std::fs::read_to_string(data_file("llm.json")).ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v["background_model"].as_str().map(String::from))
        .unwrap_or_default()
}

/// 纯函数：后台用途且 bg_model 非空时，把 model==bg_model 的配置挪到最前（其余保序，作故障回退）。
/// 未命中（purpose 交互类 / bg_model 空 / 无匹配配置）一律原序返回——交互永不降级。
pub(crate) fn reorder_background_first(cfgs: Vec<(String, String, String, String, bool)>,
    purpose: &str, bg_model: &str) -> Vec<(String, String, String, String, bool)> {
    let bg = bg_model.trim();
    if !BACKGROUND_PURPOSES.contains(&purpose) || bg.is_empty() { return cfgs; }
    let (hit, rest): (Vec<_>, Vec<_>) = cfgs.into_iter().partition(|c| c.3 == bg);
    hit.into_iter().chain(rest).collect()
}

/// 预算闸此刻是否处于拒绝态（次数日顶触顶 / token 三层闸拒绝）——与
/// llm_chat_with 入口两道闸同口径，供异步 Err 分支区分「预算拒绝（未出网）」与「模型失败」。
fn llm_budget_exhausted() -> bool {
    llm_day_calls() >= llm_budget_cap() || token_budget_check().is_err()
}

/// LLM：内核云 LLM 客户端（读 llm.json；GLM thinking 模型 content 兼容）

/// chat → 文本（剥 <think> 段）；失败返回 Err（含可读原因）
pub(crate) async fn llm_chat(system: &str, user: &str, max_tokens: u64) -> Result<String, String> {
    let route_mode = std::fs::read_to_string(data_file("llm.json")).ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v["route_mode"].as_str().map(String::from)).unwrap_or_else(|| "cloud".into());
    if route_mode == "local" {
        let (s, u) = (system.to_string(), user.to_string());
        return tokio::task::spawn_blocking(move || local_llm_once(&s, &u, max_tokens as i64))
            .await.map_err(|e| format!("本地 LLM 任务失败: {e}"))?;
    }
    let configs = llm_cfgs_id();
    if configs.is_empty() { return Err("未选择可用的云 LLM；不会自动切换到本地".into()); }
    // 异步云路径（wiki 生成/图谱洞察/记忆冲突判断等后台智能）优先走后台专用模型
    let configs = reorder_background_first(configs, "kernel_async", &llm_background_model());
    let now = std::time::Instant::now();
    let (mut errors, mut usable) = (vec![], vec![]);
    {
        let mut cd = provider_cooldown().lock().unwrap();
        for cfg in configs {
            let st = cd.entry(cfg.0.clone()).or_insert_with(CooldownState::new);
            if st.in_cooldown(now) {
                errors.push(format!("{}（冷却中剩余 {}s，跳过）", cfg.3, st.remaining_secs(now)));
                continue;
            }
            usable.push(cfg);
        }
    }
    if usable.is_empty() { return Err(errors.join("；")); }
    for (id, base, key, model, anthropic) in usable {
        match llm_chat_with(&base, &key, &model, anthropic, system, user, max_tokens).await {
            Ok(v) => {
                if let Some(st) = provider_cooldown().lock().unwrap().get_mut(&id) { st.on_success(); }
                return Ok(v);
            }
            Err(e) => {
                // 预算闸拒绝（请求未出网，llm_chat_with 入口即拒）不是模型失败——
                // 与同步路径同口径：只写 scope=budget 日志，不登记 last_failure、不计供应商
                // 连败（此前被登记成 why=async 的失败，巡检在预算触顶日误报模型故障）
                if llm_budget_exhausted() {
                    log_event("warn", "budget", &format!("异步云调用被拒: {e}"));
                    errors.push(e);
                    continue;
                }
                // 异步路径供应商失败同样留痕（此前只进 errors 串被吞）——Key 掩码后登记
                note_llm_failure(&id, &model, "async", None, &mask_llm_key(&e, &key));
                let enter = {
                    let mut cd = provider_cooldown().lock().unwrap();
                    let st = cd.entry(id.clone()).or_insert_with(CooldownState::new);
                    // E-：无参 on_fail 内部自取真实时刻——此处绝不能传循环前捕获的 now
                    //（前面槽位各占至多 240s 超时，末位拿到陈旧起点会吃掉大半冷却窗）
                    st.on_fail();
                    st.failures == CD_THRESHOLD
                };
                let note = if enter { format!("（连败 {CD_THRESHOLD} 次进入冷却 {CD_SECS}s）") } else { String::new() };
                errors.push(format!("{model}: {e}{note}"));
            }
        }
    }
    Err(errors.join("；"))
}

pub(crate) async fn llm_chat_with(base: &str, key: &str, model: &str, anthropic: bool,
                       system: &str, user: &str, max_tokens: u64) -> Result<String, String> {
    // 日预算硬顶——超限拒绝，调用方按既有「LLM 失败静默降级」路径消化
    {
        let (cap, used) = (llm_budget_cap(), llm_day_calls());
        if used >= cap {
            return Err(format!("今日 LLM 预算已触顶（{used}/{cap} 次），次日自动恢复"));
        }
    }
    // token 总量三层闸（24h/7d/30d，全任务统一）——与次数日顶互补
    if let Err(reason) = token_budget_check() {
        return Err(reason);
    }
    // ── ：模型目录消费（max_output 钳制 / 输入裁窗 / thinking 开关）──
    // meta 未知（目录不认识且无用户覆盖）时三段全跳过：max_tokens 原值、不裁窗、
    // thinking disabled 块保留——请求体与现状逐字节一致（此处验收红线）
    // llm_meta_for 内含 llm.json 同步读盘——async 上下文禁磁盘 IO（公共
    // 前言纪律 3，X4 系先例），入 spawn_blocking；Join 失败按 meta 未知处理（零变化）
    let meta = {
        let m = model.to_string();
        tokio::task::spawn_blocking(move || llm_meta_for(&m)).await.ok().flatten()
    };
    let max_tokens = clamp_max_tokens_with_meta(meta, max_tokens);
    let (system, user) = match trim_input_for_ctx(model, meta, max_tokens, system, user) {
        Some((s, u)) => (s, u),
        None => (system.to_string(), user.to_string()),
    };
    let (base2, key2, model2) = (base.to_string(), key.to_string(), model.to_string());
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(240)).build().map_err(|e| e.to_string())?;
    // Anthropic Messages（GLM/Kimi 等 Coding Plan 套餐）与 OpenAI chat/completions 双协议
    let (url, body, is_anthropic) = if anthropic {
        let mut body = serde_json::json!({"model": model2, "max_tokens": max_tokens, "temperature": 0.3,
            "system": &system, "thinking": {"type": "disabled"},
            "messages": [{"role":"user","content":&user}]});
        // B12 thinking 开关：显式目录声明（reasoning=true）才摘除 disabled 块，其余保持现状
        apply_thinking_switch(&mut body, meta);
        (format!("{}/v1/messages", base2.trim_end_matches('/')), body, true)
    } else {
        (format!("{base2}/chat/completions"),
            serde_json::json!({"model": model2, "max_tokens": max_tokens, "temperature": 0.3,
                "messages": [{"role":"system","content":&system},{"role":"user","content":&user}]}), false)
    };
    let mut req = client.post(&url).bearer_auth(&key2).json(&body);
    if is_anthropic {
        req = req.header("x-api-key", &key2).header("anthropic-version", "2023-06-01");
    }
    let resp = req.send().await.map_err(|e| format!("云 LLM 不可达: {}", reqwest_error_text(e)))?;
    let status = resp.status();
    let v: serde_json::Value = resp.json().await
        .map_err(|e| format!("响应解析失败: {}", reqwest_error_text(e)))?;
    if !status.is_success() {
        let msg = v["error"]["message"].as_str()
            .or(v["error"].as_str()).unwrap_or("未知错误");
        return Err(format!("云 LLM HTTP {status}: {msg}"));
    }
    let content = if is_anthropic {
        // usage 归一化后入账；文本取 content[] 中 type==text 块（thinking 块天然隔离）
        record_rust_llm_usage(&serde_json::json!({"usage": {
            "prompt_tokens": v["usage"]["input_tokens"].as_i64().unwrap_or(0),
            "completion_tokens": v["usage"]["output_tokens"].as_i64().unwrap_or(0)}}),
            &format!("rust:{model}"), "kernel_async");
        v["content"].as_array().map(|blocks|
            blocks.iter().filter_map(|b| (b["type"] == "text")
                .then(|| b["text"].as_str().unwrap_or_default()).map(String::from))
            .collect::<Vec<_>>().join("")).unwrap_or_default()
    } else {
        record_rust_llm_usage(&v, &format!("rust:{model}"), "kernel_async");
        v["choices"][0]["message"]["content"].as_str().unwrap_or("").to_string()
    };
    let content = match content.find("</think>") {
        Some(i) => content[i + 8..].to_string(),
        None => content,
    };
    let content = content.trim().to_string();
    // 成功登记（从 record_rust_llm_usage 挪到此处）——仅非空回复算成功；
    // 用量入账仍在上方无条件执行（E-I6② 一次调用=一行）
    if !content.is_empty() { note_llm_success(&format!("rust:{model}")); }
    Ok(content)
}

/// 从 LLM 文本提取 JSON（首个 { 或 [ 起，到**最后一个**配对闭符截止——尾随散文剥除；
/// LLM 常在 JSON 后追加说明文字，旧实现解析整串必失败）。整串本就是合法 JSON 时
/// 最后闭符即串尾，截断退化为不截——旧调用零行为漂移。
pub(crate) fn extract_json(text: &str) -> Option<serde_json::Value> {
    let t = text.trim();
    // 旧实现这里对整串 from_str（等于「切到串尾」），与头注
    // 「到最后配对符」不符——尾随散文场景（{"ok":true} 希望对您有帮助）恒 None。
    // 现按注释实现：定位首开符后 rfind 对应闭符截断；截断解析失败再回退整串
    // （rfind 误含尾散文中的同形闭符时，不比旧行为差）。
    let open = t.find(['{', '['])?;
    let close = if t.as_bytes()[open] == b'{' { '}' } else { ']' };
    let end = t.rfind(close)? + close.len_utf8();
    let cut = &t[open..end];
    serde_json::from_str(cut).ok().or_else(|| serde_json::from_str(t).ok())
}

// ═══ 自 sync.rs 迁入（原样搬移零行为变化，LLM 域归位）═══
thread_local! {
    pub(crate) static NATIVE_AUTOMATION_CONTEXT: std::cell::RefCell<Option<(String,String)>> = const { std::cell::RefCell::new(None) };
}

/// E-：预算入账三条红线——
/// ① usage.db 打不开/写失败必须 log_event("warn","budget") 留痕：预算体系静默失效
/// 即无观测的失控（次数闸/token 闸全部空转而无从发现）；
/// ② 零 token 不得提前 return：不回传 usage 的 OpenAI 兼容代理调用若跳过入账，
/// 整次调用逃出 llm_day_calls 次数闸（闸按 llm_usage 行数计数）——必须仍插一行
/// tokens=0，保住「一次调用=一行」口径；
/// ③ automation_usage 分账写失败同样留痕（run 级 tokens 汇总失真须可追）。
pub(crate) fn record_rust_llm_usage(response: &serde_json::Value, source: &str, purpose: &str) {
    // 成功登记不在此处：本函数在拿到文本之前调用，empty_content 形态会被误记成功；
    // note_llm_success 改由各调用点在确认非空回复后显式调用
    let tokens_in = response["usage"]["prompt_tokens"].as_i64().unwrap_or(0);
    let tokens_out = response["usage"]["completion_tokens"].as_i64().unwrap_or(0);
    let native = NATIVE_AUTOMATION_CONTEXT.with(|slot| slot.borrow().clone());
    let run_id = native.as_ref().map(|v|v.0.clone())
        .unwrap_or_else(||std::env::var("ST_AUTOMATION_RUN_ID").unwrap_or_default());
    let channel_owned = native.as_ref().map(|v|v.1.clone()).unwrap_or_else(||
        if std::env::var("ST_USAGE_CHANNEL").as_deref()==Ok("automatic") {"automatic".into()} else {"interactive".into()});
    let channel = channel_owned.as_str();
    match Connection::open(kernel_db()).map(|c| { let _ = c.execute_batch("PRAGMA busy_timeout=8000;"); c }) {
        Ok(usage) => {
            if let Err(e) = usage.execute(
                "INSERT INTO llm_usage(ts,tokens_in,tokens_out,source,purpose,run_id,channel)
                 VALUES(?,?,?,?,?,?,?)",
                rusqlite::params![now_utc(), tokens_in, tokens_out, source, purpose, run_id, channel],
            ) {
                log_event("warn", "budget", &format!("llm_usage 入账失败（次数闸将漏计）: source={source} e={e}"));
            }
        }
        Err(e) => log_event("warn", "budget",
            &format!("usage.db 打不开，LLM 用量入账整体失效（次数闸/token 闸均漏计）: {e}")),
    }
    if !run_id.is_empty() {
        if let Some(queue) = queue_conn() {
            if let Err(e) = queue.execute(
                "INSERT INTO automation_usage(run_id,ts,channel,tokens,steps,purpose)
                 VALUES(?,?,?,?,0,?)",
                rusqlite::params![run_id, now_utc(), channel, tokens_in + tokens_out, purpose],
            ) {
                log_event("warn", "budget", &format!("automation_usage 分账失败 run_id={run_id}: {e}"));
            }
            if let Err(e) = queue.execute(
                "UPDATE automation_runs SET tokens=(SELECT COALESCE(SUM(tokens),0)
                 FROM automation_usage WHERE run_id=?) WHERE id=?",
                [&run_id, &run_id],
            ) {
                log_event("warn", "budget", &format!("automation_runs tokens 汇总刷新失败 run_id={run_id}: {e}"));
            }
        }
    }
}

// ═══ ：自 agent.rs 搬入同步云客户端 llm_chat_as（保持原有行为； 的
// agent 执行器与 conn.rs 消费方经 crate:llm / 根部显式清单引用）═══

/// 同步云调用拒绝分类——「发不出」与「发出但
/// 失败」分离。问题定位：llm_chat_as 预算闸拒绝静默 return None，kg 层只见 None 把
/// 「预算触顶」误判成「LLM 全段无响应」入死信（766 条文案失真）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LlmSendError {
    /// 未出网即被拒——调用方应把原因透传给上游死信/文案，不得归「无响应」：
    /// 次数日顶「今日 x/y 次」/ token 三层闸 / 自动通道日池 / 无可用供应商（含冷却剩余）
    NotSent(String),
    /// 已发起请求但全部供应商尝试失败（failover 后仍败）——调用方按现状归「无响应」
    AttemptFailed,
    /// 首跑观测表明（wiki_roll 大素材窗实体生成必死票）修复④：AttemptFailed 的
    /// 形态细分短码——timeout/send/http_status/parse/empty_content。旧 AttemptFailed
    /// 保留（本地路由与既有调用方零变化）；wiki 车道消费本变体做失败归因
    ///（pages[].fail_reason）与重试降级差异化。既有 match 全面收口后与 AttemptFailed
    /// 同语义（发出但失败），不加变化。
    AttemptFailedWhy(&'static str),
}

/// llm_chat_as 的原因穿透变体（同参）——成功 Ok(text)；「发不出（预算/无供应商）」
/// Err(NotSent(具体原因))；「发出但失败」Err(AttemptFailed)（云路径细化形态为
/// AttemptFailedWhy 短码，首跑观测表明修复④；本地路由仍归 AttemptFailed）。
/// 日志口径与原 llm_chat_as 完全一致（三类闸拒各自 log_event warn 留痕，不在此去重）——
/// 观感收敛靠调用方短路：kg 层首次 NotSent 即短路整文件，不再做必拒的第二次尝试
///（每个文件只记录一次警告）。
pub(crate) fn llm_chat_as_reason(system: &str, user: &str, max_tokens: i64, purpose: &str) -> Result<String, LlmSendError> {
    llm_chat_as_reason_think(system, user, max_tokens, purpose, None)
}

/// 带-thinking 覆盖的同参变体（图谱抽取修复 ）：think 语义见 apply_think_override；
/// None 即 llm_chat_as_reason 原行为（既有调用方零改动）。其余闸拒/供应商轮询/失败留痕全同。
pub(crate) fn llm_chat_as_reason_think(system: &str, user: &str, max_tokens: i64, purpose: &str, think: Option<bool>)
    -> Result<String, LlmSendError> {
    let route_mode = std::fs::read_to_string(data_file("llm.json")).ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v["route_mode"].as_str().map(String::from)).unwrap_or_else(|| "cloud".into());
    if route_mode == "local" {
        // 本地路由不设预算闸（只管云通道真金成本）；推理失败=已尝试未成 → AttemptFailed
        return local_llm_once(system, user, max_tokens).map_err(|_| LlmSendError::AttemptFailed);
    }
    // 同步云路径补 token 总量闸（与异步 llm_chat_with 同口径——此前绕闸）
    // 审计 E3：次数日顶此前只有异步路径检查（240/日熔断对同步调用全失效）——补齐双闸
    {
        let (cap, used) = (crate::llm_budget_cap(), crate::llm_day_calls());
        if used >= cap {
            log_event("warn", "budget", &format!("同步云调用被拒：今日 {used}/{cap} 次触顶"));
            return Err(LlmSendError::NotSent(format!(
                "LLM 预算触顶：今日 {used}/{cap} 次同步云调用已用满（data/budget.json llm_calls_per_day 可调，次日自动恢复）")));
        }
    }
    if let Err(reason) = token_budget_check() {
        log_event("warn", "budget", &format!("同步云调用被拒: {reason}"));
        return Err(LlmSendError::NotSent(format!("token 预算闸拒绝: {reason}")));
    }
    // 自动化通道日池——本线程处于后台任务上下文（队列 native job / agent run）
    // 时共享一个 token 总池（crystal/agent/insights/wiki 等全部后台 LLM 调用），触顶
    // 拒绝新调用；循环侧另有带标签的优雅停点，此闸是失控兜底（chokepoint）
    let in_automatic_ctx = NATIVE_AUTOMATION_CONTEXT.with(|slot|
        slot.borrow().as_ref().map(|v| v.1 == "automatic")).unwrap_or(false);
    if in_automatic_ctx {
        if let Some(reason) = crate::automatic_daily_verdict(crate::automatic_daily_cap(), crate::automatic_day_used()) {
            log_event("warn", "budget", &format!("自动通道调用被拒: {reason}"));
            return Err(LlmSendError::NotSent(format!("自动通道日池触顶: {reason}")));
        }
    }
    // 后台用途（kernel_sync/wiki 摘要/agent/提炼等）优先走后台专用模型；交互 purpose 原序
    let configs = reorder_background_first(llm_cfgs_id(), purpose, &llm_background_model());
    let now = std::time::Instant::now();
    let (usable, cooling): (Vec<_>, Vec<String>) = {
        let mut cd = provider_cooldown().lock().unwrap();
        let mut u = vec![];
        let mut c = vec![];
        for cfg in configs {
            let st = cd.entry(cfg.0.clone()).or_insert_with(CooldownState::new);
            if st.in_cooldown(now) {
                c.push(format!("{}（冷却中剩余 {}s）", cfg.3, st.remaining_secs(now)));
            } else {
                u.push(cfg);
            }
        }
        (u, c)
    };
    if usable.is_empty() {
        let reason = if cooling.is_empty() {
            "无可用云 LLM 供应商（llm.json 未配置或未启用）".to_string()
        } else {
            format!("无可用云 LLM 供应商（全部冷却中）：{}", cooling.join("；"))
        };
        // 无可用供应商也须留痕（此前零日志静默出口）——provider/model 无对象记 "-"
        note_llm_failure("-", "-", "no_provider", None, &reason);
        return Err(LlmSendError::NotSent(reason));
    }
    // 换用全库统一 sync_http_client（util.rs）——键缓存+runtime 上下文首建
    // 自防御， 的临时 OnceLock 退役；240s 键与各调用点超时键互不串台
    let client = crate::util::sync_http_client(240, None);
    let mut last_why: &'static str = "send";
    for (id, base, key, model, anthropic) in usable {
        // ── ：模型目录消费（按本条 provider 的模型逐条解析）——meta 未知（目录
        // 不认识且无用户覆盖）时三段全跳过，请求体与现状逐字节一致（此处验收红线）
        let meta = llm_meta_for(&model);
        // max_output 钳制（只降不升；i64 负值/未知原样）
        let max_tokens = match meta {
            Some(m) if m.max_output > 0 && max_tokens > m.max_output as i64 => m.max_output as i64,
            _ => max_tokens,
        };
        // 输入裁窗（单 prompt 形态；未裁 None → 沿用原入参保持一致）
        let (sys_owned, usr_owned) = trim_input_for_ctx(
            &model, meta, max_tokens.max(0) as u64, system, user)
            .map(|(s, u)| (Some(s), Some(u))).unwrap_or((None, None));
        let system: &str = sys_owned.as_deref().unwrap_or(system);
        let user: &str = usr_owned.as_deref().unwrap_or(user);
        let mut body = if anthropic {
            serde_json::json!({"model": model, "max_tokens": max_tokens,
                "temperature": 0.2, "system": system,
                "thinking": {"type": "disabled"},
                "messages": [{"role": "user", "content": user}]})
        } else {
            serde_json::json!({"model": model,"messages": [
                {"role": "system", "content": system},{"role": "user", "content": user}],
                "max_tokens": max_tokens, "temperature": 0.2})
        };
        if anthropic {
            // B12 thinking 开关：显式目录声明（reasoning=true）才摘除 disabled 块，其余保持现状；
            // 图谱抽取修复：调用方显式覆盖（Some）优先于目录
            apply_think_override(&mut body, meta, think);
        }
        // 单供应商尝试封闭为闭包（失败/空文本=Err(形态短码) 记败，成功记成并复位）。
        // 形态短码（首跑观测表明修复④）：timeout=客户端超时（reqwest is_timeout）/
        // send=其余网络错 / http_status=非 2xx / parse=响应体非 JSON / empty_content=
        // 成功响应但文本为空（顶格截断无 text 块形态）
        // 闭包错误类型自 &'static str 升级为 (why 短码, Option<HTTP 状态>, 错误文案)——
        // 携带文案供失败留痕（仅本函数内部可见，对外仍收口为 AttemptFailedWhy(why)）。
        let attempt = (|| -> Result<String, (&'static str, Option<u16>, String)> {
            let text = if anthropic {
            // Anthropic Messages（GLM/Kimi 等 Coding Plan 套餐）：base + /v1/messages
            let sent = client.post(format!("{}/v1/messages", base.trim_end_matches('/')))
                .header("x-api-key", &key).header("anthropic-version", "2023-06-01")
                .bearer_auth(&key).json(&body).send();
            let resp = match sent {
                Ok(r) => r,
                Err(e) => return Err(if e.is_timeout() {
                    ("timeout", None, String::new())
                } else {
                    // send 形态：去 URL 的原因链文案（可判 DNS/拒连/证书），见 reqwest_error_text
                    ("send", None, reqwest_error_text(e))
                }),
            };
            let http_st = resp.status();
            let code = http_st.as_u16();
            if !http_st.is_success() {
                // 非 2xx 先解析响应体取错误文案；HTTP 401/403 → "auth" 短码（T3 消费），
                // 其余非 2xx → "http_status"
                let body_text = resp.text().unwrap_or_default();
                let why = if code == 401 || code == 403 { "auth" } else { "http_status" };
                return Err((why, Some(code), extract_llm_error_message(&body_text)));
            }
            let Ok(v) = resp.json::<serde_json::Value>() else { return Err(("parse", None, String::new())); };
            // usage 归一化为 openai 形状后入账（input_tokens/output_tokens）
            record_rust_llm_usage(&serde_json::json!({"usage": {
                "prompt_tokens": v["usage"]["input_tokens"].as_i64().unwrap_or(0),
                "completion_tokens": v["usage"]["output_tokens"].as_i64().unwrap_or(0)}}),
                &format!("rust:{model}"), purpose);
            v["content"].as_array().map(|blocks|
                blocks.iter().filter_map(|b| (b["type"] == "text")
                    .then(|| b["text"].as_str().unwrap_or_default()).map(String::from))
                .collect::<Vec<_>>().join("")).unwrap_or_default()
        } else {
            let sent = client.post(format!("{}/chat/completions", base.trim_end_matches('/')))
                .bearer_auth(&key).json(&body).send();
            let resp = match sent {
                Ok(r) => r,
                Err(e) => return Err(if e.is_timeout() {
                    ("timeout", None, String::new())
                } else {
                    // send 形态：去 URL 的原因链文案（可判 DNS/拒连/证书），见 reqwest_error_text
                    ("send", None, reqwest_error_text(e))
                }),
            };
            let http_st = resp.status();
            let code = http_st.as_u16();
            if !http_st.is_success() {
                // 非 2xx 先解析响应体取错误文案；HTTP 401/403 → "auth" 短码（T3 消费），
                // 其余非 2xx → "http_status"
                let body_text = resp.text().unwrap_or_default();
                let why = if code == 401 || code == 403 { "auth" } else { "http_status" };
                return Err((why, Some(code), extract_llm_error_message(&body_text)));
            }
            let Ok(v) = resp.json::<serde_json::Value>() else { return Err(("parse", None, String::new())); };
            record_rust_llm_usage(&v, &format!("rust:{model}"), purpose);
            v["choices"][0]["message"]["content"].as_str().unwrap_or_default().to_string()
        };
            if text.trim().is_empty() { Err(("empty_content", None, String::new())) } else { Ok(text) }
        })();
        match attempt {
            Ok(text) => {
                if let Some(st) = provider_cooldown().lock().unwrap().get_mut(&id) { st.on_success(); }
                // 成功登记（从 record_rust_llm_usage 挪到此处——空文本不算成功）
                note_llm_success(&format!("rust:{model}"));
                return Ok(text);
            }
            Err((why, status, message)) => {
                last_why = why;
                // 失败留痕——登记 + warn 日志（Key 掩码后再入；凭据红线）。
                // 对外返回类型不变（仍 AttemptFailedWhy(last_why)），调用方零改动。
                note_llm_failure(&id, &model, why, status, &mask_llm_key(&message, &key));
                let mut cd = provider_cooldown().lock().unwrap();
                // E-：无参 on_fail 自取真实失败时刻（拒绝循环前捕获的陈旧 now）
                cd.entry(id.clone()).or_insert_with(CooldownState::new).on_fail();
                continue;
            }
        }
    }
    // 形态细分出口：末位供应商的失败短码即整体归因（failover 链同因为主，混因时取末位）
    Err(LlmSendError::AttemptFailedWhy(last_why))
}

/// Agent 执行器：入账 purpose 可指定（agent/agent_summary），默认 kernel_sync。
/// 签名与对外保持原有行为（None 语义/闸拒留痕日志全保留），内部改走原因穿透变体
/// `.ok`——既有调用方（agent.rs/conn.rs/adjudicate.rs/api_native.rs）零改动。
pub(crate) fn llm_chat_as(system: &str, user: &str, max_tokens: i64, purpose: &str) -> Option<String> {
    llm_chat_as_reason(system, user, max_tokens, purpose).ok()
}

// ═══ ：extract_json 头注与实现对齐的翻案测试 ═══
#[cfg(test)]
mod t13_l18_extract_json_tests {
    use super::extract_json;

    #[test]
    fn whole_string_json_unchanged() {
        // 整串合法 JSON：最后闭符即串尾，截断退化——旧调用零行为漂移
        assert_eq!(extract_json(r#"{"ok":true}"#).unwrap()["ok"], true);
        assert_eq!(extract_json(r#"[1,2,3]"#).unwrap().as_array().unwrap().len(), 3);
    }

    #[test]
    fn trailing_prose_is_stripped() {
        // L18 旧实现（切到串尾）恒 None；按头注「到最后配对符」截断后应命中
        let v = extract_json(r#"{"conflict":true,"reason":"矛盾"} 希望对您有帮助"#).unwrap();
        assert_eq!(v["conflict"], true);
        assert_eq!(v["reason"], "矛盾");
        let a = extract_json(r#"前置说明 [ {"a":1} ] 以上是结果"#).unwrap();
        assert_eq!(a[0]["a"], 1);
    }

    #[test]
    fn leading_prose_still_supported() {
        // 首个 { 前有散文（旧实现的递归分支场景）——定位首开符后同样截断
        let v = extract_json(r#"判断结果如下：{"relation":"supported"} 请参考"#).unwrap();
        assert_eq!(v["relation"], "supported");
    }

    #[test]
    fn garbage_stays_none() {
        // 无括号 / 有开符无闭符 / 非法内容——不放行
        assert!(extract_json("没有任何括号").is_none());
        assert!(extract_json(r#"{"unterminated": 1"#).is_none());
        assert!(extract_json("{not json}").is_none());
    }

    #[test]
    fn malformed_tail_bracket_falls_back() {
        // 尾散文含同形闭符（rfind 误含）→ 截断解析失败 → 回退整串（不比旧行为差）
        assert!(extract_json(r#"{"a":1} 备注 } 括号"#).is_none());
    }
}


// ═══ ：自动化通道日池 chokepoint 接线测试（后台上下文拒调+留痕，interactive 不受闸）═══
#[cfg(test)]
mod t138_automatic_pool_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    #[test]
    fn automatic_pool_blocks_background_llm_calls_when_exhausted() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_t138_{}", &crate::uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        // 云路由 + 零供应商：调用在闸处/选模处短路，绝无真实网络
        std::fs::write(dir.join("llm.json"), r#"{"route_mode":"cloud"}"#).unwrap();
        let k = Connection::open(dir.join("kernel.db")).unwrap();
        k.execute_batch(
            "CREATE TABLE llm_usage(ts TEXT, tokens_in INTEGER, tokens_out INTEGER,
             source TEXT, purpose TEXT, run_id TEXT DEFAULT '', channel TEXT DEFAULT 'interactive');").unwrap();
        let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
        k.execute(
            "INSERT INTO llm_usage(ts,tokens_in,tokens_out,source,purpose,run_id,channel) VALUES(?,300000,0,'t','t','r','automatic')",
            rusqlite::params![format!("{today}T00:00:00+00:00")]).unwrap();
        let log = dir.join("logs/kernel.log");
        // 后台上下文 + 池触顶（300k/300k）→ 拒 + 日志留痕
        NATIVE_AUTOMATION_CONTEXT.with(|s| *s.borrow_mut() = Some(("r".into(), "automatic".into())));
        assert!(llm_chat_as("sys", "user", 100, "t138").is_none(), "池触顶后台调用须拒");
        NATIVE_AUTOMATION_CONTEXT.with(|s| *s.borrow_mut() = None);
        crate::log::log_flush_wait(2000);
        let content = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(content.contains("自动通道调用被拒"), "拒因须留痕: {content}");
        // 控制组：interactive（无后台上下文）不受自动池闸——拒因行数不增
        assert!(llm_chat_as("sys", "user", 100, "t138").is_none(), "无供应商本来 None");
        let content2 = std::fs::read_to_string(&log).unwrap_or_default();
        assert_eq!(content.matches("自动通道调用被拒").count(),
            content2.matches("自动通道调用被拒").count(), "interactive 调用不触发自动池闸");
    }
}

// ═══ 同步云调用拒绝分类（NotSent/AttemptFailed）═══
// 问题定位：llm_chat_as 预算闸拒绝静默 return None，kg 层只见 None 把「预算触顶」误判成
// 「LLM 全段无响应」入死信（766 条文案失真）。本组钉死新入口原因穿透契约 + 原入口零变化。
#[cfg(test)]
mod t_fix7_llm_send_reason_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 夹具：ST_HOME 临时目录 + 指定 llm.json + 空 llm_usage 表 + 本线程日志 override。
    fn fix7_fixture(tag: &str, llm_json: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("st_fix7llm_{tag}_{}", &crate::uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        std::fs::write(dir.join("llm.json"), llm_json).unwrap();
        let k = Connection::open(dir.join("kernel.db")).unwrap();
        k.execute_batch(
            "CREATE TABLE llm_usage(ts TEXT, tokens_in INTEGER, tokens_out INTEGER,
             source TEXT, purpose TEXT, run_id TEXT DEFAULT '', channel TEXT DEFAULT 'interactive');").unwrap();
        crate::log::log_path_override_set(
            Some(dir.join("logs/kernel.log").to_str().unwrap().to_string()));
        dir
    }

    /// 红测 2：次数触顶时 llm_chat_as_reason 返回 NotSent 且文案带「今日 x/y 次」
    /// 数字；同参原入口 llm_chat_as 保持 None（零行为变化锚）且预算拒留痕日志不丢。
    #[test]
    fn day_cap_rejection_reason_carries_numbers_chat_as_stays_none() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = fix7_fixture("cap", r#"{"route_mode":"cloud"}"#);
        std::env::set_var("ST_LLM_DAILY_BUDGET", "0"); // cap=0：0/0 即触顶
        let err = llm_chat_as_reason("sys", "user", 100, "t_fix7").unwrap_err();
        match &err {
            LlmSendError::NotSent(reason) => {
                assert!(reason.contains("预算"), "拒因须点名预算: {reason}");
                assert!(reason.contains("今日 0/0 次"), "拒因须带次数数字: {reason}");
            }
            other => panic!("次数触顶须归 NotSent（未出网），实得 {other:?}"),
        }
        assert!(llm_chat_as("sys", "user", 100, "t_fix7").is_none(), "原入口零变化锚：仍 None");
        std::env::remove_var("ST_LLM_DAILY_BUDGET");
        crate::log::log_flush_wait(2000);
        let content = std::fs::read_to_string(dir.join("logs/kernel.log")).unwrap_or_default();
        assert!(content.contains("同步云调用被拒：今日 0/0 次触顶"), "预算拒留痕须保留: {content}");
    }

    /// 未配置供应商（llm.json 空 cloud 配置）→ NotSent 且点名「无可用」；原入口仍 None。
    #[test]
    fn no_provider_rejection_is_notsent_chat_as_stays_none() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fix7_fixture("noprov", r#"{"route_mode":"cloud"}"#);
        // 不设预算 env：默认 240/日、0 用量过次数闸；token 三层闸空表过；无后台上下文跳过自动池
        let err = llm_chat_as_reason("sys", "user", 100, "t_fix7").unwrap_err();
        match &err {
            LlmSendError::NotSent(reason) => assert!(reason.contains("无可用"),
                "无供应商拒因须点名无可用: {reason}"),
            other => panic!("无供应商须归 NotSent（未出网），实得 {other:?}"),
        }
        assert!(llm_chat_as("sys", "user", 100, "t_fix7").is_none(), "原入口零变化锚：仍 None");
    }

    /// 「发出但失败」（供应商指向本机必拒端口，连接拒绝=请求已发起）→ AttemptFailed 家族
    /// 而非 NotSent——两类语义分离是此处核心；原入口仍 None（failover 后静默语义保留）。
    /// 首跑观测表明云路径形态细分落地后连接拒绝归 AttemptFailedWhy("send")
    /// （与 AttemptFailed 同族「发出但失败」，NotSent 红线不变）。
    #[test]
    fn unreachable_provider_is_attempt_failed() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fix7_fixture("dead", r#"{"route_mode":"cloud","failover_enabled":true,"cloud_order":["p1"],
            "providers":{"p1":{"enabled":true,"base_url":"http://127.0.0.1:1","api_key":"k","model":"m"}}}"#);
        let err = llm_chat_as_reason("sys", "user", 100, "t_fix7").unwrap_err();
        match &err {
            LlmSendError::AttemptFailedWhy(why) =>
                assert_eq!(*why, "send", "连接拒绝短码=send（非超时）: {err:?}"),
            other => panic!("连接拒绝=发出但失败家族（AttemptFailedWhy/AttemptFailed），\
                不得归 NotSent（实得 {other:?}）"),
        }
        assert!(llm_chat_as("sys", "user", 100, "t_fix7").is_none(), "原入口零变化锚：仍 None");
    }
}
// ═══ ：模型目录消费测试（估token/裁窗/钳制/thinking 开关/llm_meta_for 生效序）═══
#[cfg(test)]
mod b12_meta_consume_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 夹具：ST_HOME 临时目录 + 指定 llm.json（各测全程持 ST_HOME_TEST_LOCK 防并行互踩）
    fn b12_fixture(tag: &str, llm_json: &str) {
        let dir = std::env::temp_dir().join(format!("st_b12llm_{tag}_{}", &crate::uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        std::fs::write(dir.join("llm.json"), llm_json).unwrap();
    }

    // ── 估token口径 ──

    #[test]
    fn estimate_tokens_cjk_ascii_mixed() {
        // 纯 CJK：1 token/字
        assert_eq!(estimate_tokens("中文字"), 3);
        // 纯 ASCII：0.25 token/字符（4 字符≈1 token，向上取整）
        assert_eq!(estimate_tokens("abcd"), 1);
        assert_eq!(estimate_tokens("abcde"), 2, "5 字符 = 1.25 token → 取整 2");
        // 混合：2 CJK(8 当量) + 4 ASCII(4 当量) = 12 当量 → 3 token
        assert_eq!(estimate_tokens("中文abcd"), 3);
    }

    // ── 单 prompt 截断 ──

    #[test]
    fn trim_prompt_tiny_budget_keeps_head_and_marker() {
        // tiny 夹具：预算 100（ctx=100 量级；max_tokens+512 已在外层预算式扣除）
        let user = "中".repeat(120); // 估 120 tokens > 预算
        let (s, u, trimmed) = trim_prompt_to_budget("", &user, 100);
        assert!(trimmed);
        assert_eq!(s, "", "system 为空原样");
        // 截后估token ≤ 预算，且含截断标记
        assert!(estimate_tokens(&u) <= 100, "截后估 {} tokens 须 ≤ 预算 100", estimate_tokens(&u));
        assert!(u.contains("[输入超出上下文窗口已截断]"), "须含截断标记");
        assert!(u.starts_with("中"), "保留头部");
        assert!(u.ends_with("[输入超出上下文窗口已截断]"), "标记行在尾部");
    }

    #[test]
    fn trim_prompt_under_budget_byte_identical() {
        // 不超窗：逐字节零改动（验收安全约束测试）
        let (s, u, trimmed) = trim_prompt_to_budget("系统指令", "正文内容", 1000);
        assert!(!trimmed);
        assert_eq!(s, "系统指令");
        assert_eq!(u, "正文内容");
    }

    // ── messages 丢弃序（纯函数契约；当前无多消息生产调用方，B12 预置钉死）──

    #[test]
    fn trim_messages_drops_oldest_nonsystem_first() {
        let msgs = vec![
            (true, "sys指令".to_string()),  // 估 3
            (false, "o".repeat(40)),        // 最旧，估 10
            (false, "m".repeat(40)),        // 估 10
            (false, "n".repeat(40)),        // 最新，估 10
        ];
        // 预算 24：system(3) 后余 21 → 从最新往旧保 n(10)、m(10)，o(10) 放不下 → 丢最旧
        let (out, changed) = trim_messages_to_budget(&msgs, 24);
        assert!(changed);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0], (true, "sys指令".to_string()), "system 整体保留");
        assert_eq!(out[1].1, "m".repeat(40), "较新保留");
        assert_eq!(out[2].1, "n".repeat(40), "最新保留");
        assert!(!out.iter().any(|(_, c)| c.starts_with('o')), "最旧非 system 先丢");
    }

    #[test]
    fn trim_messages_single_oversize_gets_mid_truncated() {
        let msgs = vec![
            (true, "s".to_string()),
            (false, "x".repeat(400)), // 估 100 tokens，单独就超预算
        ];
        // 预算 12：system(1) 后余 11 → 最新单条即超 → 中段截断（标记 18 > 余量 → 退化为仅标记行）
        let (out, changed) = trim_messages_to_budget(&msgs, 12);
        assert!(changed);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].0, true, "system 保留");
        assert!(out[1].1.contains("[单条消息超出上下文窗口已中段截断]"), "中段截断标记: {}", out[1].1);
    }

    #[test]
    fn mid_truncate_keeps_head_and_tail() {
        // 400 ASCII 字符（估 100）给 60 预算：标记 18 → 体 42 → 头 8 token(32字) 尾 25 token(100字)
        let content = "x".repeat(400);
        let out = mid_truncate(&content, 60);
        assert!(out.starts_with(&"x".repeat(32)), "保留头部");
        assert!(out.ends_with(&"x".repeat(100)), "保留尾部");
        assert!(out.contains("[单条消息超出上下文窗口已中段截断]"), "中间加截断标记");
        assert!(estimate_tokens(&out) <= 60, "截后估 {} 须 ≤ 60", estimate_tokens(&out));
        // 未超 allowance：原样返回
        assert_eq!(mid_truncate(&content, 100), content);
    }

    #[test]
    fn trim_messages_under_budget_unchanged() {
        let msgs = vec![(true, "s".to_string()), (false, "u".to_string())];
        let (out, changed) = trim_messages_to_budget(&msgs, 100);
        assert!(!changed);
        assert_eq!(out, msgs);
    }

    // ── max_output 钳制 ──

    #[test]
    fn max_tokens_clamp_only_down_and_unknown_noop() {
        let known = Some(ModelMeta { ctx_window: 131_072, max_output: 100, vision: false, reasoning: false });
        assert_eq!(clamp_max_tokens_with_meta(known, 500), 100, "超上限钳到上限");
        assert_eq!(clamp_max_tokens_with_meta(known, 50), 50, "低于上限不动（只降不升）");
        // max_output=0（静态未知且用户未给）=「不限」语义 → 不钳
        let zero = Some(ModelMeta { ctx_window: 131_072, max_output: 0, vision: false, reasoning: false });
        assert_eq!(clamp_max_tokens_with_meta(zero, 500), 500);
        // meta 未知 → 不钳（零变化红线）
        assert_eq!(clamp_max_tokens_with_meta(None, 500), 500);
    }

    // ── thinking 开关（构造体断言）──

    #[test]
    fn thinking_switch_body_assertions() {
        // 与生产 llm_chat_with 同字面量构造
        let mk = || serde_json::json!({"model": "m", "max_tokens": 100, "temperature": 0.3,
            "system": "s", "thinking": {"type": "disabled"},
            "messages": [{"role":"user","content":"u"}]});
        // meta 未知：逐字节一致（disabled 块原样保留——验收安全约束测试）
        let mut b = mk();
        let before = b.clone();
        apply_thinking_switch(&mut b, None);
        assert_eq!(b, before, "meta 未知路径零变化");
        // reasoning=false：保持 disabled 现状
        let mut b2 = mk();
        apply_thinking_switch(&mut b2, Some(ModelMeta {
            ctx_window: 131_072, max_output: 16_384, vision: false, reasoning: false }));
        assert_eq!(b2, before);
        assert_eq!(b2["thinking"]["type"], "disabled");
        // reasoning=true：省略 disabled 块（provider 缺省生效），其余字段不受影响
        let mut b3 = mk();
        apply_thinking_switch(&mut b3, Some(ModelMeta {
            ctx_window: 131_072, max_output: 16_384, vision: false, reasoning: true }));
        assert!(b3.as_object().unwrap().get("thinking").is_none(), "reasoning=true 须省略 disabled 块");
        assert_eq!(b3["model"], "m");
        assert_eq!(b3["messages"][0]["content"], "u");
    }

    /// 图谱抽取修复：同步调用的 thinking 覆盖——显式 Some 优先于模型目录，
    /// None 即原 apply_thinking_switch（逐字节同行为）。
    #[test]
    fn think_override_beats_catalog_and_none_keeps_switch() {
        let reasoning = Some(ModelMeta { ctx_window: 131_072, max_output: 16_384, vision: false, reasoning: true });
        let plain = Some(ModelMeta { ctx_window: 131_072, max_output: 16_384, vision: false, reasoning: false });
        let mk = || serde_json::json!({"model": "m", "max_tokens": 100, "temperature": 0.3,
            "system": "s", "thinking": {"type": "disabled"},
            "messages": [{"role":"user","content":"u"}]});
        // None + 目录可推理 → 摘除（= apply_thinking_switch）
        let mut b = mk();
        apply_think_override(&mut b, reasoning, None);
        assert!(b.as_object().unwrap().get("thinking").is_none());
        // None + 目录不可推理 → 保留（= apply_thinking_switch，验收安全约束测试不动）
        let mut b = mk();
        let before = b.clone();
        apply_think_override(&mut b, plain, None);
        assert_eq!(b, before);
        // Some(false)：目录声明可推理也保留 disabled 块（图谱抽取首发关思考）
        let mut b = mk();
        apply_think_override(&mut b, reasoning, Some(false));
        assert_eq!(b["thinking"]["type"], "disabled");
        // Some(true)：目录说不可推理也摘除
        let mut b = mk();
        apply_think_override(&mut b, plain, Some(true));
        assert!(b.as_object().unwrap().get("thinking").is_none());
        assert_eq!(b["messages"][0]["content"], "u", "只动 thinking 键");
        // 非 Anthropic 形态（无 thinking 键）：三种取值都无操作
        let mut o = serde_json::json!({"model": "m", "messages": []});
        let o_before = o.clone();
        apply_think_override(&mut o, reasoning, Some(false));
        apply_think_override(&mut o, reasoning, Some(true));
        assert_eq!(o, o_before);
    }

    // ── 预算式 ──

    #[test]
    fn ctx_budget_tokens_formula_and_zero_floor() {
        // 预算 = ctx − max_tokens − 512
        assert_eq!(ctx_budget_tokens(ModelMeta { ctx_window: 8192, max_output: 4096, vision: false, reasoning: false }, 4096), 3584);
        // 小窗（ctx=100）+ max_tokens 顶满 → 饱和到 0（调用方不裁，保现状交 provider 报错）
        assert_eq!(ctx_budget_tokens(ModelMeta { ctx_window: 100, max_output: 32, vision: false, reasoning: false }, 32), 0);
    }

    // ── llm_meta_for：生效 provider 条目读取顺序语义 ──

    #[test]
    fn meta_for_reads_effective_provider_and_merges_catalog() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        b12_fixture("eff", r#"{"route_mode":"cloud","failover_enabled":true,"cloud_order":["p1"],
            "providers":{"p1":{"enabled":true,"base_url":"https://a.example","api_key":"k",
            "model":"GLM-5.3","meta":{"ctx_window":1000}}}}"#);
        // 生效条目用户 meta 覆盖 ctx_window（大小写/空白归一匹配 GLM-5.3↔glm-5.3），
        // 其余字段回落静态 glm-5（reasoning=true / max_output=16384）
        let m = llm_meta_for("glm-5.3").expect("目录前缀命中+用户覆盖须 Some");
        assert_eq!(m.ctx_window, 1000, "生效条目用户 meta 须覆盖静态值");
        assert!(m.reasoning, "未覆盖字段回落静态 glm-5");
        assert_eq!(m.max_output, 16_384);
    }

    #[test]
    fn meta_for_failover_off_skips_nonfirst_entries() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        b12_fixture("foff", r#"{"route_mode":"cloud","failover_enabled":false,"cloud_order":["p1","p2"],
            "providers":{"p1":{"enabled":true,"base_url":"https://a.example","api_key":"k","model":"other-model"},
            "p2":{"enabled":true,"base_url":"https://b.example","api_key":"k","model":"glm-5.3","meta":{"ctx_window":1000}}}}"#);
        // failover 关闭只认首条：p2 不在生效序 → 其用户 meta 不读，回落纯静态 glm-5（ctx=131072）
        let m = llm_meta_for("glm-5.3").expect("静态目录命中须 Some");
        assert_eq!(m.ctx_window, 131_072, "非生效序条目的用户 meta 不得被读取");
    }

    #[test]
    fn meta_for_local_route_and_unknown_model_none() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        b12_fixture("local", r#"{"route_mode":"local","providers":{"p1":{"enabled":true,
            "base_url":"https://a.example","api_key":"k","model":"glm-5.3"}}}"#);
        assert_eq!(llm_meta_for("glm-5.3"), None, "本地路由无生效云条目 → None（零变化）");
        b12_fixture("unk", r#"{"route_mode":"cloud","failover_enabled":true,"cloud_order":["p1"],
            "providers":{"p1":{"enabled":true,"base_url":"https://a.example","api_key":"k","model":"my-private-xx"}}}"#);
        assert_eq!(llm_meta_for("my-private-xx"), None, "目录不认识且无用户 meta → None（零变化红线锚）");
    }

    #[test]
    fn meta_for_legacy_toplevel_meta() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        b12_fixture("legacy", r#"{"route_mode":"cloud","base_url":"https://a.example","api_key":"k",
            "model":"my-llm","meta":{"ctx_window":4096,"reasoning":true}}"#);
        let m = llm_meta_for("my-llm").expect("旧版顶层形态 meta 须读");
        assert_eq!(m.ctx_window, 4096);
        assert!(m.reasoning);
        assert_eq!(m.max_output, 0, "静态未知且用户未给 → 0=不限（钳制不生效）");
        assert!(!m.vision);
    }
}

// ═══ （迭代，）：模型调用失败留痕与健康面 测试 ═══
// 夹具沿用 b12/fix7 手法（临时 ST_HOME + 指定 llm.json + 全程持 ST_HOME_TEST_LOCK + 本线程
// 日志 override）。假供应商用 TcpListener 绑 127.0.0.1:0（agent.rs fake_llm 同款）。
// 纪律：只钉 ST_HOME（夹具惯例，G6 守卫要求），不 set_var 任何行为控制 env（预算走默认 240/日
// 0 用量天然过闸）；provider id 每测唯一，防进程级冷却/去重/last_failure 表互踩。
#[cfg(test)]
mod t1_llm_failure_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;
    use std::io::{Read, Write};

    /// 夹具：临时 ST_HOME + 指定 llm.json + 空 llm_usage 表 + 本线程日志 override。
    /// 调用方须已持 ST_HOME_TEST_LOCK（整测持锁）。
    fn t1_fixture(tag: &str, llm_json: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("st_t1llm_{tag}_{}", &crate::uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        std::fs::write(dir.join("llm.json"), llm_json).unwrap();
        let k = Connection::open(dir.join("kernel.db")).unwrap();
        k.execute_batch(
            "CREATE TABLE llm_usage(ts TEXT, tokens_in INTEGER, tokens_out INTEGER,
             source TEXT, purpose TEXT, run_id TEXT DEFAULT '', channel TEXT DEFAULT 'interactive');").unwrap();
        crate::log::log_path_override_set(
            Some(dir.join("logs/kernel.log").to_str().unwrap().to_string()));
        dir
    }

    /// 假供应商：绑 127.0.0.1:0，循环 accept，每连接读完整请求后回固定状态行 + body。
    /// 返回 base_url（http://127.0.0.1:port）。支持同测多次调用（去重测两次）。
    fn fake_provider(status_line: &str, body: &str) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let status_line = status_line.to_string();
        let body = body.to_string();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { continue };
                s.set_read_timeout(Some(std::time::Duration::from_secs(5))).ok();
                let mut buf = String::new();
                let mut tmp = [0u8; 65_536];
                loop { // 读到完整请求：头分隔符出现且 Content-Length 已满足
                    if let Some(hp) = buf.find("\r\n\r\n") {
                        let clen = buf[..hp].lines()
                            .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
                            .and_then(|l| l.split(':').nth(1))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if buf.len() >= hp + 4 + clen { break; }
                    }
                    match s.read(&mut tmp) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.push_str(&String::from_utf8_lossy(&tmp[..n])),
                    }
                }
                let resp = format!("HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\n\
                    Content-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
            }
        });
        format!("http://{addr}")
    }

    /// 单供应商 llm.json（failover 关、openai 协议、唯一 provider id）。
    fn llm_json_one(id: &str, base: &str, key: &str) -> String {
        serde_json::json!({
            "route_mode": "cloud", "failover_enabled": false, "cloud_order": [id],
            "providers": { id: {"enabled": true, "base_url": base, "api_key": key,
                "model": "m", "format": "openai"} }
        }).to_string()
    }

    /// 清掉本 provider 的冷却条目（防连败触阈进冷却污染本测后续调用）。
    fn clear_cooldown(id: &str) {
        provider_cooldown().lock().unwrap_or_else(|e| e.into_inner()).remove(id);
    }

    /// 读 last_failure，命中目标 provider 即返回；并行被覆盖时短暂重试（持锁下通常首读即中）。
    fn read_my_failure(provider: &str) -> serde_json::Value {
        for _ in 0..100 {
            if let Some(v) = llm_last_failure() {
                if v["provider"].as_str() == Some(provider) { return v; }
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        panic!("last_failure 未命中 provider={provider}（实得 {:?}）", llm_last_failure());
    }

    /// 统计日志文件里 scope=llm 的 warn 行数。
    fn count_llm_warn(dir: &std::path::Path) -> usize {
        crate::log::log_flush_wait(2000);
        let log = std::fs::read_to_string(dir.join("logs/kernel.log")).unwrap_or_default();
        log.lines().filter(|l| l.contains("\"scope\":\"llm\"") && l.contains("\"level\":\"warn\"")).count()
    }

    // ── 验收①：401 → AttemptFailedWhy("auth")；last_failure status/why/message/provider ──

    #[test]
    fn auth_401_registers_failure_and_logs_once() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let id = format!("t1-auth-{}", &crate::uuid_v4()[..8]);
        clear_cooldown(&id);
        let key = "test-key-xyz";
        let base = fake_provider("401 Unauthorized",
            r#"{"error":{"message":"令牌已过期或验证不正确","type":"401"}}"#);
        let dir = t1_fixture("auth", &llm_json_one(&id, &base, key));
        let err = llm_chat_as_reason("sys", "user", 100, "t1").unwrap_err();
        match &err {
            LlmSendError::AttemptFailedWhy(why) =>
                assert_eq!(*why, "auth", "HTTP 401 → auth 短码（T3 消费，名字定死）: {err:?}"),
            other => panic!("401 须归发出但失败家族 AttemptFailedWhy(\"auth\")，实得 {other:?}"),
        }
        let v = read_my_failure(&id);
        assert_eq!(v["why"], "auth", "登记 why=auth: {v}");
        assert_eq!(v["status"].as_u64(), Some(401), "登记 status=401: {v}");
        assert!(v["message"].as_str().unwrap_or_default().contains("令牌"),
            "message 须含响应错误文案: {v}");
        assert_eq!(v["provider"].as_str(), Some(id.as_str()), "provider 为夹具 id: {v}");
        assert_eq!(v["model"], "m", "model 透传: {v}");
        assert_eq!(count_llm_warn(&dir), 1, "恰 1 条 scope=llm warn 行");
        // 验收②：日志与 last_failure 序列化文本均不含假 Key 子串
        let log = std::fs::read_to_string(dir.join("logs/kernel.log")).unwrap_or_default();
        assert!(!log.contains(key), "日志不得含假 Key: {log}");
        assert!(!serde_json::to_string(&v).unwrap().contains(key), "last_failure 不得含假 Key: {v}");
    }

    // ── 验收②（脱敏观测表明）：响应文案回显 Key → 日志与登记均掩成 *** ──

    #[test]
    fn failure_message_masks_api_key() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let id = format!("t1-mask-{}", &crate::uuid_v4()[..8]);
        clear_cooldown(&id);
        let key = "test-key-xyz";
        let base = fake_provider("401 Unauthorized",
            &format!(r#"{{"error":{{"message":"invalid api key {key} 无效"}}}}"#));
        let dir = t1_fixture("mask", &llm_json_one(&id, &base, key));
        let _ = llm_chat_as_reason("sys", "user", 100, "t1").unwrap_err();
        let v = read_my_failure(&id);
        let serialized = serde_json::to_string(&v).unwrap();
        assert!(!serialized.contains(key), "last_failure 不得含假 Key: {serialized}");
        assert!(v["message"].as_str().unwrap_or_default().contains("***"),
            "Key 子串须替换为 ***: {v}");
        assert_eq!(count_llm_warn(&dir), 1, "恰 1 条 scope=llm warn 行");
        let log = std::fs::read_to_string(dir.join("logs/kernel.log")).unwrap_or_default();
        assert!(!log.contains(key), "日志不得含假 Key: {log}");
        assert!(log.contains("***"), "日志须含掩码 ***: {log}");
    }

    // ── 验收③：500 → why=http_status、status=500 ──

    #[test]
    fn http_500_registers_http_status() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let id = format!("t1-500-{}", &crate::uuid_v4()[..8]);
        clear_cooldown(&id);
        let base = fake_provider("500 Internal Server Error", r#"{"error":{"message":"boom"}}"#);
        t1_fixture("500", &llm_json_one(&id, &base, "test-key-xyz"));
        let err = llm_chat_as_reason("sys", "user", 100, "t1").unwrap_err();
        match &err {
            LlmSendError::AttemptFailedWhy(why) =>
                assert_eq!(*why, "http_status", "非 401/403 的非 2xx → http_status: {err:?}"),
            other => panic!("500 须归 AttemptFailedWhy(\"http_status\")，实得 {other:?}"),
        }
        let v = read_my_failure(&id);
        assert_eq!(v["why"], "http_status", "登记 why=http_status: {v}");
        assert_eq!(v["status"].as_u64(), Some(500), "登记 status=500: {v}");
    }

    // ── 验收④：无启用供应商 → NotSent 且登记 why=no_provider ──

    #[test]
    fn no_provider_registers_no_provider() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        t1_fixture("noprov", r#"{"route_mode":"cloud"}"#);
        let err = llm_chat_as_reason("sys", "user", 100, "t1").unwrap_err();
        match &err {
            LlmSendError::NotSent(reason) =>
                assert!(reason.contains("无可用"), "无供应商须 NotSent 且点名无可用: {reason}"),
            other => panic!("无供应商须归 NotSent（未出网），实得 {other:?}"),
        }
        let v = read_my_failure("-");
        assert_eq!(v["why"], "no_provider", "登记 why=no_provider: {v}");
        assert_eq!(v["provider"], "-", "无对象 provider 记 '-': {v}");
    }

    // ── 验收⑤（端到端）：同 (provider,why,status) 连败 2 次 → 日志 1 行、count=2 ──

    #[test]
    fn dedupe_suppresses_second_log_and_accumulates_count() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let id = format!("t1-dedup-{}", &crate::uuid_v4()[..8]);
        clear_cooldown(&id);
        let base = fake_provider("401 Unauthorized", r#"{"error":{"message":"令牌失效"}}"#);
        let dir = t1_fixture("dedup", &llm_json_one(&id, &base, "test-key-xyz"));
        // 连败 2 次（同 provider/why=auth/status=401）；failures 达 2 < CD_THRESHOLD 3，不进冷却
        let _ = llm_chat_as_reason("sys", "user", 100, "t1").unwrap_err();
        let _ = llm_chat_as_reason("sys", "user", 100, "t1").unwrap_err();
        let v = read_my_failure(&id);
        assert_eq!(v["count"].as_u64(), Some(2), "同签名连败 2 次 count 累加为 2: {v}");
        assert_eq!(count_llm_warn(&dir), 1, "去重窗内仅 1 条 llm warn 行");
    }

    // ── 验收⑤（纯函数）：llm_fail_should_log 窗内 / 窗外 / 换 key 三情形 ──

    #[test]
    fn llm_fail_should_log_window_and_key_cases() {
        let mut seen = std::collections::HashMap::new();
        let window = std::time::Duration::from_secs(LLM_FAIL_LOG_DEDUPE_SECS);
        let t0 = std::time::Instant::now();
        // 首次：写日志
        assert!(llm_fail_should_log(&mut seen, "k", t0, window), "首次出现须写");
        // 窗内：不写（含边界 299s）
        assert!(!llm_fail_should_log(&mut seen, "k", t0 + std::time::Duration::from_secs(1), window),
            "窗内 1s 须去重");
        assert!(!llm_fail_should_log(&mut seen, "k", t0 + std::time::Duration::from_secs(299), window),
            "窗内 299s 须去重");
        // 窗外：写（窗口锚定最近真实写日志时刻 t0）
        assert!(llm_fail_should_log(&mut seen, "k", t0 + std::time::Duration::from_secs(301), window),
            "窗外 301s 须重新写");
        // 换 key：独立计时，首次即写
        assert!(llm_fail_should_log(&mut seen, "other", t0, window), "换 key 须独立写");
    }

    // ── 设计③：异步路径 llm_chat 供应商失败登记 why=async ──

    #[tokio::test]
    async fn async_path_registers_async_failure() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let id = format!("t1-async-{}", &crate::uuid_v4()[..8]);
        clear_cooldown(&id);
        // 指向本机必拒端口 → llm_chat_with 发送失败 → llm_chat Err 分支登记 why=async
        t1_fixture("async", &llm_json_one(&id, "http://127.0.0.1:1", "test-key-xyz"));
        let res = llm_chat("sys", "user", 100).await;
        assert!(res.is_err(), "死端口异步调用须失败");
        let v = read_my_failure(&id);
        assert_eq!(v["why"], "async", "异步路径登记 why=async: {v}");
        assert_eq!(v["provider"].as_str(), Some(id.as_str()), "provider 为夹具 id: {v}");
    }

    // ── 验收⑥：llm_health_api 响应含 last_failure 键（既有键不删）──

    #[tokio::test]
    async fn health_api_response_includes_last_failure_key() {
        let resp = crate::api_native::llm_health_api().await;
        let v = resp.0;
        assert!(v.get("last_failure").is_some(), "响应须含 last_failure 键: {v}");
        // 既有键只增不改不删
        assert!(v.get("providers").is_some(), "保留 providers 键: {v}");
        assert!(v.get("threshold").is_some(), "保留 threshold 键: {v}");
        assert!(v.get("cooldown_secs").is_some(), "保留 cooldown_secs 键: {v}");
    }

    // ── T1 补（端到端验证 ）：成功登记 last_success + 故障期恢复留痕 ──

    /// 首请求回 401、其后回 200 的假供应商（按请求序号切换；openai 协议成功体带 usage）。
    fn fake_provider_401_then_ok() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let mut n = 0u32;
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { continue };
                s.set_read_timeout(Some(std::time::Duration::from_secs(5))).ok();
                let mut buf = String::new();
                let mut tmp = [0u8; 65_536];
                loop { // 读到完整请求（头分隔符出现且 Content-Length 已满足）
                    if let Some(hp) = buf.find("\r\n\r\n") {
                        let clen = buf[..hp].lines()
                            .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
                            .and_then(|l| l.split(':').nth(1))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if buf.len() >= hp + 4 + clen { break; }
                    }
                    match s.read(&mut tmp) {
                        Ok(0) | Err(_) => break,
                        Ok(k) => buf.push_str(&String::from_utf8_lossy(&tmp[..k])),
                    }
                }
                n += 1;
                let (status_line, body) = if n == 1 {
                    ("401 Unauthorized", r#"{"error":{"message":"令牌已过期或验证不正确"}}"#.to_string())
                } else {
                    ("200 OK", r#"{"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#.to_string())
                };
                let resp = format!("HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\n\
                    Content-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
            }
        });
        format!("http://{addr}")
    }

    /// 失败之后首次成功：记 last_success、失败登记标记 recovered（登记本身保留，UI 仍可见
    /// 上次失败原因）、恢复留痕 info 恰一条（每个故障期一条，后续成功不再写）。
    #[test]
    fn success_after_failure_registers_last_success_and_logs_recovery_once() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let id = format!("t1-rec-{}", &crate::uuid_v4()[..8]);
        clear_cooldown(&id);
        let key = "test-key-xyz";
        let base = fake_provider_401_then_ok();
        let dir = t1_fixture("recover", &llm_json_one(&id, &base, key));
        let first = llm_chat_as_reason("sys", "user", 100, "t1");
        assert!(matches!(first, Err(LlmSendError::AttemptFailedWhy("auth"))), "首调须 401 归 auth: {first:?}");
        let v = read_my_failure(&id);
        assert_ne!(v["recovered"], serde_json::json!(true), "恢复前不得标记 recovered: {v}");
        let second = llm_chat_as_reason("sys", "user", 100, "t1").unwrap();
        assert_eq!(second, "ok", "次调须成功");
        assert!(llm_last_success().is_some(), "成功后 last_success 须有值");
        let v = read_my_failure(&id);
        assert_eq!(v["recovered"], serde_json::json!(true), "恢复后标记 recovered: {v}");
        assert_eq!(v["why"], "auth", "失败登记本身保留（不清空）: {v}");
        let third = llm_chat_as_reason("sys", "user", 100, "t1").unwrap();
        assert_eq!(third, "ok", "第三次亦成功");
        crate::log::log_flush_wait(2000);
        let log = std::fs::read_to_string(dir.join("logs/kernel.log")).unwrap_or_default();
        let recovers = log.lines().filter(|l| l.contains("\"scope\":\"llm\"")
            && l.contains("\"level\":\"info\"") && l.contains("云 LLM 调用恢复")).count();
        assert_eq!(recovers, 1, "恢复留痕恰 1 条（每个故障期一条）: {log}");
        assert_eq!(count_llm_warn(&dir), 1, "失败留痕仍只有 1 条 warn: {log}");
        assert!(!log.contains(key), "日志不得含假 Key: {log}");
    }

    /// 健康面含 last_success 键（巡检据「末次失败 vs 末次成功」判定，不读库）。
    #[tokio::test]
    async fn health_api_response_includes_last_success_key() {
        let resp = crate::api_native::llm_health_api().await;
        let v = resp.0;
        assert!(v.get("last_success").is_some(), "响应须含 last_success 键: {v}");
        assert!(v.get("last_failure").is_some(), "响应仍含 last_failure 键: {v}");
    }

    // ── 独立评审处置────────────────────────────────────────

    /// 按请求序号回放 (状态行, body) 序列的假供应商（openai 协议；序列用尽后重复末项）。
    fn fake_provider_sequence(steps: Vec<(&'static str, &'static str)>) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let mut n = 0usize;
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { continue };
                s.set_read_timeout(Some(std::time::Duration::from_secs(5))).ok();
                let mut buf = String::new();
                let mut tmp = [0u8; 65_536];
                loop {
                    if let Some(hp) = buf.find("\r\n\r\n") {
                        let clen = buf[..hp].lines()
                            .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
                            .and_then(|l| l.split(':').nth(1))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if buf.len() >= hp + 4 + clen { break; }
                    }
                    match s.read(&mut tmp) {
                        Ok(0) | Err(_) => break,
                        Ok(k) => buf.push_str(&String::from_utf8_lossy(&tmp[..k])),
                    }
                }
                let (status_line, body) = steps[n.min(steps.len() - 1)];
                n += 1;
                let resp = format!("HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\n\
                    Content-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
            }
        });
        format!("http://{addr}")
    }

    /// 空文本响应（200 + content 全空白）是失败不是成功——不得写「恢复」行、
    /// 失败登记不得标 recovered。原实现成功登记挂在用量入账开头（先入账再判空），
    /// empty_content 会先记成功并写一条「恢复」行，巡检据此把仍在故障的模型判成已恢复。
    /// 用量仍须入账（E-I6② 一次调用=一行）。
    #[test]
    fn empty_content_response_is_failure_not_success() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let id = format!("t1-empty-{}", &crate::uuid_v4()[..8]);
        clear_cooldown(&id);
        let base = fake_provider_sequence(vec![
            ("401 Unauthorized", r#"{"error":{"message":"令牌已过期或验证不正确"}}"#),
            ("200 OK", r#"{"choices":[{"message":{"content":"  "}}],"usage":{"prompt_tokens":9,"completion_tokens":0}}"#),
        ]);
        let dir = t1_fixture("empty", &llm_json_one(&id, &base, "test-key-xyz"));
        let first = llm_chat_as_reason("sys", "user", 100, "t1");
        assert!(matches!(first, Err(LlmSendError::AttemptFailedWhy("auth"))), "首调 401: {first:?}");
        let second = llm_chat_as_reason("sys", "user", 100, "t1");
        assert!(matches!(second, Err(LlmSendError::AttemptFailedWhy("empty_content"))),
            "空文本须归 empty_content 失败: {second:?}");
        let v = read_my_failure(&id);
        assert_eq!(v["why"], "empty_content", "{v}");
        assert_ne!(v["recovered"], serde_json::json!(true), "空文本不得标记 recovered: {v}");
        crate::log::log_flush_wait(2000);
        let log = std::fs::read_to_string(dir.join("logs/kernel.log")).unwrap_or_default();
        assert!(!log.contains("云 LLM 调用恢复"), "空文本响应不得写恢复行: {log}");
        let rows: i64 = Connection::open(dir.join("kernel.db")).unwrap()
            .query_row("SELECT COUNT(*) FROM llm_usage", [], |r| r.get(0)).unwrap();
        assert_eq!(rows, 1, "空文本调用仍须入账一行（E-I6②）");
    }

    /// 成功登记挪到各调用点后，异步路径拿到非空回复仍登记成功并标记恢复。
    #[tokio::test]
    async fn async_success_after_failure_marks_recovered() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let id = format!("t1-arec-{}", &crate::uuid_v4()[..8]);
        clear_cooldown(&id);
        let base = fake_provider_sequence(vec![
            ("401 Unauthorized", r#"{"error":{"message":"令牌已过期或验证不正确"}}"#),
            ("200 OK", r#"{"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#),
        ]);
        let dir = t1_fixture("arec", &llm_json_one(&id, &base, "test-key-xyz"));
        assert!(llm_chat("sys", "user", 100).await.is_err(), "首调 401 须失败");
        assert_eq!(llm_chat("sys", "user", 100).await.unwrap(), "ok", "次调成功");
        let v = read_my_failure(&id);
        assert_eq!(v["recovered"], serde_json::json!(true), "异步成功须标记 recovered: {v}");
        crate::log::log_flush_wait(2000);
        let log = std::fs::read_to_string(dir.join("logs/kernel.log")).unwrap_or_default();
        assert!(log.contains("云 LLM 调用恢复"), "异步成功须写恢复行: {log}");
    }

    /// 异步路径的预算闸拒绝（请求未出网）不登记为模型失败、不计供应商连败——
    /// 与同步路径同口径只写 scope=budget 日志；否则预算触顶日巡检 4a 误报模型故障。
    #[tokio::test]
    async fn async_budget_rejection_is_not_registered_as_model_failure() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let id = format!("t1-budget-{}", &crate::uuid_v4()[..8]);
        clear_cooldown(&id);
        let dir = t1_fixture("budget", &llm_json_one(&id, "http://127.0.0.1:1", "test-key-xyz"));
        // 日调用上限 1，今日已有 1 行用量 → llm_chat_with 入口次数闸即拒（请求不出网）
        std::fs::write(dir.join("budget.json"), r#"{"llm_calls_per_day":1}"#).unwrap();
        Connection::open(dir.join("kernel.db")).unwrap().execute(
            "INSERT INTO llm_usage(ts,tokens_in,tokens_out,source,purpose) VALUES(?1,1,1,'x','y')",
            [now_utc()]).unwrap();
        let err = llm_chat("sys", "user", 100).await.unwrap_err();
        assert!(err.contains("预算"), "须为预算闸拒绝: {err}");
        crate::log::log_flush_wait(2000);
        let log = std::fs::read_to_string(dir.join("logs/kernel.log")).unwrap_or_default();
        assert!(!log.contains("云 LLM 调用失败"), "预算拒绝不得写模型失败留痕: {log}");
        assert!(log.contains("\"scope\":\"budget\"") && log.contains("异步云调用被拒"),
            "预算拒绝须写 scope=budget 留痕: {log}");
        assert!(provider_cooldown().lock().unwrap_or_else(|e| e.into_inner()).get(&id).map(|st| st.failures).unwrap_or(0) == 0,
            "预算拒绝不计供应商连败");
    }

    /// send 形态文案不带请求 URL（base_url 属部署细节，健康面对 viewer 身份可读），
    /// 且带最深原因（拒连可辨）——reqwest 的 Display 只给「error sending request for url (…)」。
    #[test]
    fn send_error_text_strips_url_and_keeps_root_cause() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let id = format!("t1-sendtext-{}", &crate::uuid_v4()[..8]);
        clear_cooldown(&id);
        // 取一个本机空闲端口后立即释放 → 连接必被拒
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let dir = t1_fixture("sendtext", &llm_json_one(&id, &format!("http://127.0.0.1:{port}"), "test-key-xyz"));
        let err = llm_chat_as_reason("sys", "user", 100, "t1").unwrap_err();
        assert!(matches!(err, LlmSendError::AttemptFailedWhy("send")), "{err:?}");
        let msg = read_my_failure(&id)["message"].as_str().unwrap_or_default().to_string();
        assert!(!msg.contains("http") && !msg.contains(&port.to_string()), "文案不得带请求 URL: {msg}");
        let lower = msg.to_lowercase();
        assert!(lower.contains("refused") || lower.contains("connect") || lower.contains("os error"),
            "文案须含最深原因（拒连）: {msg}");
        crate::log::log_flush_wait(2000);
        let log = std::fs::read_to_string(dir.join("logs/kernel.log")).unwrap_or_default();
        assert!(!log.contains(&format!("127.0.0.1:{port}")), "日志不得带请求 URL: {log}");
    }

    /// 上一故障期已恢复 → 新故障期首行必写（不受 300s 去重约束）、count 从 1 起；
    /// 同一故障期内同签名窗内被去重则 count 承接 +1。
    #[test]
    fn new_outage_period_logs_immediately_and_resets_count() {
        let mut seen = std::collections::HashMap::new();
        let window = std::time::Duration::from_secs(LLM_FAIL_LOG_DEDUPE_SECS);
        let t0 = std::time::Instant::now();
        // 故障期 1：首行写、count=1；窗内同签名再败：去重、count=2
        assert_eq!(llm_fail_decide(&mut seen, false, false, 0, "k", t0, window), (true, 1), "首次");
        assert_eq!(llm_fail_decide(&mut seen, false, true, 1, "k", t0 + std::time::Duration::from_secs(5), window),
            (false, 2), "同故障期窗内：去重、count 累加");
        // 恢复后同签名 5s 内再失败：新故障期 → 立即写一行、count=1（原逻辑：被去重压掉且 count=3）
        assert_eq!(llm_fail_decide(&mut seen, true, false, 2, "k", t0 + std::time::Duration::from_secs(10), window),
            (true, 1), "新故障期首行必写、count 归 1");
        // 新故障期窗内再败：去重、count=2
        assert_eq!(llm_fail_decide(&mut seen, false, true, 1, "k", t0 + std::time::Duration::from_secs(15), window),
            (false, 2), "新故障期窗内累加");
        // 同故障期窗外：重新写、count=1
        assert_eq!(llm_fail_decide(&mut seen, false, true, 2, "k", t0 + std::time::Duration::from_secs(400), window),
            (true, 1), "窗外重新写");
    }
}
