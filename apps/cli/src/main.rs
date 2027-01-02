//! st-cli——CLI Rust 化（薄壳，同 st-mcp 模式）
//! 子命令 → 内核 HTTP（127.0.0.1:8431，ST_CLI_BASE 可覆盖）。
//! 内核未启动时明确报错不挂起；留桩命令显式提示走旧版生产线归档（ 豁免清单）。
//! 远程薄客户端——base/凭据链尾部接 ~/.shutong/client.json（st-cli connect 产物），
//! 客户端机器无本地内核、不落本地记忆，直连远端主机；模型由客户端宿主自带。
//! cli.rs 单体（2828 行）拆为模块树——main 只留参数解析/通用小件/分发与
//! help 文案；HTTP 客户端（client）、远程接入与角色钉住（connect）、令牌（token）、
//! 宿主接线（setup）、钩子事件（hook）、 补齐命令（commands）、评测引擎（eval +
//! 题集 questions）各归其位。纯结构搬移，零行为变化。

use shutong_client::mcp_tools;

// 远端 Stop 钩子本地解析会话——与内核同源（shutong-session 共享库）
use shutong_session as session_scan;

mod client;
mod commands;
mod connect;
mod eval;
mod hook;
mod i18n;
use i18n::{is_zh, t, Locale};
mod questions;
mod setup;
mod token;
mod upgrade;
mod watch;

use serde_json::{json, Value};
use std::process::exit;

use client::{base, cli_token, get, get_soft, mcp_call, post, remote_client_mode};
use commands::{audit_cmd, skill_sync_cmd, wiki_topics_cmd};
use connect::connect_cmd;
use eval::eval_cmd;
use hook::hook_cmd;
use setup::setup_cmd;
use token::token_cmd;
use watch::{
    WatchOptions, batch_part_sid, watch_cmd, watch_install_cmd, watch_status_cmd,
    watch_uninstall_cmd, MAX_BATCHES_PER_SESSION,
};

pub(crate) fn die(msg: &str) -> ! {
    // 「未初始化」静默跳过收进钩子态门内——原实现按错误文本含
    // 「未初始化」对任意调用形态全局 exit(0)，正常命令的失败被吞成成功码（脚本/
    // 编排方拿不到失败）。钩子契约不变：ST_HOOK_SILENT 由 hook_cmd 入口自设，钩子
    // 态任何失败（含未初始化）静默退出 0，记忆系统故障绝不阻塞编码。
    if std::env::var("ST_HOOK_SILENT").is_ok() {
        if msg.contains("未初始化") || msg.contains("not initialized") {
            eprintln!(
                "{}",
                t(
                    "ℹ️ Shutong is not initialized (complete setup in the App first); skipping",
                    "ℹ️ 书童未初始化（首次使用请在 App 完成向导），本次跳过",
                )
            );
        } else if is_zh() {
            eprintln!("ℹ️ 钩子尽力而为跳过: {msg}");
        } else {
            eprintln!("ℹ️ Hook best-effort skip: {msg}");
        }
        exit(0)
    }
    eprintln!("⛔ {msg}");
    exit(2)
}

pub(crate) fn pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string())
}

/// ok:false 业务失败判定（纯函数）——内核业务失败返回 200+{ok:false,error}
fn biz_fail_reason(v: &Value) -> Option<String> {
    (v.get("ok").and_then(|x| x.as_bool()) == Some(false))
        .then(|| v["error"].as_str().unwrap_or(t("unknown error", "未知错误")).to_string())
}

/// error 对象判定（纯函数）——检索面内核守卫/降级返回
/// 200+{error,...}（如 MODEL_NOT_INSTALLED、graph_search 快照缺失），CLI 旧实现
/// 直接 as_array 渲染成「（无结果）」（走查实测模型缺失场景 exit 0 全静默）。
fn kernel_error_note(v: &Value) -> Option<String> {
    v.get("error").and_then(|x| x.as_str()).map(str::to_string)
}

/// /mcp 桥接应答错误提取（纯函数）——
/// mcp_bridge_call 失败时构造 rpc_error 形态 {"error":{"code":-32000,"message":…}}，
/// message 已是可读错误（如「远端 401: {"error":"需要鉴权…"}」）。doctor ②③ 旧实现
/// 失败只打猜测文案（「/mcp 桥接失败」「viewer 写限制或服务端异常」）把真实错误吞
/// 掉——401 未带 key 被误报成「服务端异常」（与 C1 走查⑤ search/graph 吞 error 同族）。
fn bridge_err_detail(v: &Value) -> Option<String> {
    v["error"]["message"].as_str().map(str::to_string)
}

/// wiki read 输出（纯函数）——未命中 found:false 打内核 hint（旧实现
/// 打印空行 exit 0，hint 被 CLI 层丢弃）；旧内核无 found 键时保持原 content 直出兼容。
fn wiki_read_out_for(v: &Value, entity: &str, locale: Locale) -> String {
    if v["found"].as_bool() == Some(false) {
        return match locale {
            Locale::Zh => {
                let hint = v["hint"].as_str().unwrap_or("无此 wiki 页");
                format!("（无此 wiki 页：{entity}——{hint}）")
            }
            Locale::En => {
                let hint = v["hint"].as_str().unwrap_or("no such wiki page");
                format!("(No such wiki page: {entity} — {hint})")
            }
        };
    }
    v["content"].as_str().map(|s| s.to_string())
        .unwrap_or_else(|| pretty(v))
}

fn wiki_read_out(v: &Value, entity: &str) -> String {
    wiki_read_out_for(v, entity, i18n::locale())
}

/// 写命令统一收口——响应打印后 ok:false 必须 die（exit 2），对齐 remember/
/// wiki-export 已修口径。旧实现 13 处写命令（pending/improve/skill add|drop/queue
/// add|cancel/sessions import/forget --restore/entities --merge|--delete/evolve
/// adjudicate|apply/ingest/crystal --run/wiki gen）无条件 exit 0，失败被吞成成功码。
fn post_checked(path: &str, body: Value) -> Value {
    post_checked_or_mcp(false, "", path, body)
}

/// Verify payload construction for `st-cli kg slim`.
fn kg_slim_request_body(apply: bool, space: Option<&str>, limit: Option<&str>) -> Result<Value, String> {
    let mut body = json!({
        "dry_run": !apply,
        "confirm": apply,
    });
    if let Some(sp) = space.map(str::trim).filter(|s| !s.is_empty()) {
        body["space"] = json!(sp);
    }
    if let Some(raw) = limit {
        let trimmed = raw.trim();
        let n = trimmed
            .parse::<u64>()
            .ok()
            .filter(|v| (1..=200).contains(v))
            .ok_or_else(|| format!("Invalid --limit value '{trimmed}': expected integer in 1..=200"))?;
        body["limit"] = json!(n);
    }
    Ok(body)
}

/// Format `POST /api/v2/kg/slim` response for human-readable CLI output.
fn format_kg_slim_response(v: &Value, apply: bool) -> String {
    let is_dry_run = !apply || v["dry_run"].as_bool() == Some(true);
    let mut lines = Vec::new();
    if is_dry_run {
        let candidates = v["candidates"].as_array();
        let count = v["count"]
            .as_u64()
            .or_else(|| candidates.map(|a| a.len() as u64))
            .unwrap_or(0);
        let total = v["total_candidates"].as_u64().unwrap_or(count);
        lines.push(format!("KG slim dry-run: {count} candidate(s) (total_candidates: {total})"));
        if let Some(arr) = candidates {
            for c in arr {
                let from = c["from"].as_str().unwrap_or("?");
                let to = c["to"].as_str().unwrap_or("?");
                let reason = c["reason"].as_str().unwrap_or("unknown");
                lines.push(format!("  - {from} -> {to} ({reason})"));
            }
        }
        if count > 0 {
            lines.push("Hint: back up kernel data first, then re-run with --apply to execute merges.".to_string());
        } else {
            lines.push("No duplicate entities found.".to_string());
        }
    } else {
        let merged = v["merged"].as_u64().unwrap_or(0);
        let skipped = v["skipped"].as_u64().unwrap_or(0);
        lines.push(format!("KG slim applied: merged={merged}, skipped={skipped}"));
        if let Some(arr) = v["applied"].as_array() {
            for c in arr {
                let from = c["from"].as_str().unwrap_or("?");
                let to = c["to"].as_str().unwrap_or("?");
                let sp = c["space_id"].as_str().unwrap_or("default");
                lines.push(format!("  - {from} -> {to} [space={sp}]"));
            }
        }
    }
    lines.join("\n")
}

/// search 请求体组装（纯函数便于测）——解析旗标布尔面到通道参数的透传单点，
/// 本机/远端共用同一构造（G3 双通道同形；C6 起 --trim 为布尔旗标不再吞后随查询词，
/// 通道参数 trim 透传语义不变）。
fn search_request_body(q: &str, n: i64, mode: &str, rerank: bool, timing: bool, trim: bool) -> Value {
    json!({"query": q, "top_n": n, "mode": mode,
        "deep_rerank": rerank, "timing": timing, "trim": trim})
}

// ═══ ：命令通道分流 ═══
//
// 交互命令需显式识别远端不支持的路由。
// /api/*，远程薄客户端形态（base=域名网关）下网关白名单仅 /mcp、/remote-api、
// /updater——/api/* 必撞 Go 网关 404，且远程身份 /api 直打本就被防旁路拦截。
// 修复口径：remote = client:remote_client_mode（client.rs canonical 判据「base
// 非回环即远端」，doctor 分流同源；hook.rs 另有 host 解析变体 base_is_remote_of，
// CLI 命令面统一走 client.rs 口径）；远端经 /mcp tools/call（client.rs mcp_call，
// hook 先例同通道、身份 key 单点收口）；本机形态零变化。/mcp 工具层是内核
// 端点同机代理（mcp_tools TOOLS 第二列路由），响应形状与本地 /api 一致，渲染层共用。

/// 远程薄客户端无 1:1 MCP 工具映射的命令/分支清单（预检拦截单一事实源）。
/// 整命令：review（review_queue/review_confirm 无工具）；evolve（chain 为客户端
/// 连通分量推导+apply 走 /api/adjudicate_apply plan 票体系——MCP adjudicate_apply
/// 是 evt flag 另一套，两段式断头，半支持比统一拦截更误排障）。分支级（首词对齐
/// 注册表）：forget --restore/--archived（主路径 forget_stale_memories 有映射不在列）。
/// G3 扩面：audit/entities 无对应工具面；export 导出文件落内核主机磁盘（--out 为主机
/// 路径，客户端机器取不到产物）；sessions import 的 import_session 工具虽在但
/// file 路径按内核主机磁盘解析（跨机语义不成立，主路径 scan 已切不在列）；
/// queue/skill/ingest 运维面（queue_add/ingest_corpus/skill 写宿主配置等身份面
/// 整面拒或主机路径语义）；crystal --run 结晶入队端点无工具（无参主路径已切
/// list_crystals 不在列，forget 分支先例同款）。
/// C6扩面（grep main.rs/commands.rs/eval.rs 全量残留
/// 收口）：wiki-export 导出落内核主机磁盘（export 同性质）；wiki batch 候选端点
/// /api/wiki_top_entities 无工具面（分支级，主路径 list/read/gen 已切 wiki_gen）；
/// wiki topics 的 MCP 工具面 wiki_topics 已开放但 CLI 渲染面在 commands.rs（此处
/// 红线外文件）未通道化（分支级）；eval 检索执行直打 /api/search（评测引擎不走
/// MCP 通道，开发回归工具仅本机使用）。
const T3_REMOTE_BLOCKED: &[&str] = &["review", "evolve", "forget --restore", "forget --archived",
    "audit", "export", "queue", "skill", "ingest", "entities", "sessions import", "sessions rename", "sessions delete", "crystal --run",
    "wiki-export", "wiki batch", "wiki topics", "eval"];

/// 无映射命令在远程薄客户端的预检拦截（纯函数可测）——Some(文案)=须 die
/// （exit 2），替代 Go 网关裸 404；本机形态恒 None。
/// 拦截理由按命令分型（无工具面/跨机路径/主机落盘/运维面），文案如实区分
/// import_session 等工具面存在但跨机语义不成立的命令不得谎称「无工具面」。
fn remote_unavailable_note_for(name: &str, remote: bool, locale: Locale) -> Option<String> {
    if !remote || !T3_REMOTE_BLOCKED.contains(&name) { return None; }
    match locale {
        Locale::Zh => {
            let why = match name {
                "sessions import" => "--file 路径按内核主机磁盘解析，客户端机器上的会话文件跨机不可达",
                "sessions rename" | "sessions delete" => "会话改名/删除为写治理端点，仅本机内核可用，无对应 MCP 工具面",
                "export" => "导出文件落在内核主机磁盘（--out 为主机路径），客户端机器取不到产物",
                "queue" | "skill" | "ingest" => "内核主机运维面（主机路径/宿主配置写入），远程身份无可用工具面",
                "crystal --run" => "结晶管线入队端点无对应 MCP 工具面",
                "wiki-export" => "导出文件落在内核主机磁盘（data/exports，与 export 同性质），客户端机器取不到产物",
                "wiki batch" => "批量候选端点 /api/wiki_top_entities 无 MCP 工具面（单页生成 wiki_gen 已通道化，可逐实体调用）",
                "wiki topics" => "MCP 工具面 wiki_topics 已开放（宿主 MCP 客户端可直用），CLI 渲染面暂未通道化",
                "eval" => "检索执行直打 /api/search（评测引擎不走 MCP 通道）——开发回归工具",
                _ => "无对应 MCP 工具面",
            };
            Some(format!("该命令（{name}）在远程薄客户端暂不可用（/api 通道未开放）——{why}，请在本机内核形态使用"))
        }
        Locale::En => {
            let why = match name {
                "sessions import" => "--file paths are resolved on the kernel host disk; client-machine files are unreachable across hosts",
                "sessions rename" | "sessions delete" => "session rename/delete are host-only write governance endpoints without MCP tools",
                "export" => "export files are written on the kernel host disk (--out is a host path)",
                "queue" | "skill" | "ingest" => "kernel host operations (host paths / host config writes) with no remote MCP tool surface",
                "crystal --run" => "crystal pipeline enqueue endpoint has no MCP tool",
                "wiki-export" => "export files are written on the kernel host disk (data/exports)",
                "wiki batch" => "batch candidate endpoint /api/wiki_top_entities has no MCP tool (use `wiki gen` per entity instead)",
                "wiki topics" => "MCP tool `wiki_topics` is available for MCP clients, but the CLI renderer is not yet channeled",
                "eval" => "eval hits /api/search directly (not channeled over MCP) — host-only dev regression tool",
                _ => "no corresponding MCP tool",
            };
            Some(format!("Command `{name}` is unavailable in remote thin-client mode (/api is closed) — {why}; run on the kernel host"))
        }
    }
}

fn remote_unavailable_note(name: &str, remote: bool) -> Option<String> {
    remote_unavailable_note_for(name, remote, i18n::locale())
}

/// mcp_call 传输/协议失败形态判定（纯函数可测）——client.rs mcp_call 网络失败
/// 返回 {"ok":false,"error":"mcp 无结果","raw":<JSON-RPC error>}；判别点 error 恒为
/// 「mcp 无结果」且带 raw（端点业务失败 200+{ok:false,error:业务文案} 不是此形态，
/// 须留给 biz_fail_reason/各臂既有检查走业务口径）。
fn mcp_transport_fail_note(v: &Value) -> Option<String> {
    (v.get("ok").and_then(|x| x.as_bool()) == Some(false)
        && v.get("error").and_then(|e| e.as_str()) == Some("mcp 无结果"))
        .then(|| {
            if is_zh() {
                format!("mcp 无结果（远端不可达/身份无效/工具缺失）: {}", v["raw"])
            } else {
                format!("mcp empty result (remote unreachable / invalid auth / missing tool): {}", v["raw"])
            }
        })
}

/// CLI 远端通道收口——mcp_call 结果先过传输失败守卫再交渲染层（列表类命令
/// 否则把失败吞成「（队列为空）」，C1 走查⑤同族）；业务失败形态原样返回。
fn mcp_call_cli(tool: &str, args: Value) -> Value {
    let v = mcp_call(tool, args);
    if let Some(e) = mcp_transport_fail_note(&v) {
        die(&if is_zh() {
            format!("远程 MCP 通道失败: {e}")
        } else {
            format!("Remote MCP channel failed: {e}")
        });
    }
    v
}

/// POST 类请求通道分流主开关——remote 经 /mcp tools/call，本机直打 /api 零变化。
fn post_or_mcp(remote: bool, tool: &str, path: &str, body: Value) -> Value {
    if remote { mcp_call_cli(tool, body) } else { post(path, body) }
}

/// GET 类同上（远端工具参数 JSON 与本地查询串同名同形，数值型参数保持数值）。
fn get_or_mcp(remote: bool, tool: &str, tool_args: Value, path: &str, params: &[(&str, String)]) -> Value {
    if remote { mcp_call_cli(tool, tool_args) } else { get(path, params) }
}

fn sessions_get_or_mcp(
    remote: bool,
    tool: &str,
    tool_args: Value,
    path: &str,
    params: &[(&str, String)],
) -> Value {
    let upgrade_hint = t(
        "Kernel version is below 0.6.222; please upgrade the server kernel to use full-text session search",
        "内核版本低于 0.6.222，请升级服务端内核后使用会话全文检索",
    );
    if remote {
        let is_export = tool_args.get("export_key").is_some();
        let v = client::mcp_call(tool, tool_args);
        let raw_err = v["raw"].to_string();
        let text_err = v["error"].as_str().unwrap_or_default();
        if text_err.contains("未知工具")
            || raw_err.contains("未知工具")
            || raw_err.contains("Method not found")
            || raw_err.contains("-32601")
        {
            die(upgrade_hint);
        }
        if let Some(e) = mcp_transport_fail_note(&v) {
            die(&if is_zh() {
                format!("远程 MCP 通道失败: {e}")
            } else {
                format!("Remote MCP channel failed: {e}")
            });
        }
        if let Some(err) = v.get("error").and_then(|e| e.as_str()).filter(|s| !s.is_empty()) {
            if tool == "search_sessions"
                && is_export
                && err.contains("检索关键词不能为空")
            {
                die(t(
                    "Remote server kernel does not support session export (export_key) yet; please upgrade to the latest kernel",
                    "远程服务端内核尚不支持会话导出（export_key），请升级至最新内核",
                ));
            }
            die(&if is_zh() {
                format!("内核错误: {err}")
            } else {
                format!("Kernel error: {err}")
            });
        }
        v
    } else {
        let (status, v) = client::get_status(path, params);
        if status == 404 {
            if let Some(err) = v.get("error").and_then(|e| e.as_str()).filter(|s| !s.is_empty()) {
                die(&if is_zh() {
                    format!("内核错误 404: {err}")
                } else {
                    format!("Kernel error 404: {err}")
                });
            }
            die(upgrade_hint);
        }
        if status >= 400 {
            let msg = v["error"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| v.to_string());
            die(&if is_zh() {
                format!("内核错误 {status}: {msg}")
            } else {
                format!("Kernel error {status}: {msg}")
            });
        }
        v
    }
}

/// post_checked 的通道分流版（打印+biz fail die 契约不变）。
fn post_checked_or_mcp(remote: bool, tool: &str, path: &str, body: Value) -> Value {
    let v = post_or_mcp(remote, tool, path, body);
    println!("{}", pretty(&v));
    if let Some(e) = biz_fail_reason(&v) {
        die(&if is_zh() {
            format!("内核业务失败: {e}")
        } else {
            format!("Kernel business failure: {e}")
        });
    }
    v
}

/// verify --file 的 verdict 门——内核口径仅 pass/block 两值
/// （related.rs claim_verdict），缺 verdict 字段（错误形态/旧内核）按失败处理，
/// 不得静默放行。
fn verify_passed(rep: &Value) -> bool {
    rep["verdict"].as_str() == Some("pass")
}

fn py_only(cmd: &str, reason: &str) -> ! {
    // 旧生产线已退役归档 历史 Python 脚本——此命令暂未移植，需要时从归档手动跑
    if is_zh() {
        eprintln!("⚠️  `{cmd}` {reason}——该命令尚未 Rust 化（当前未在 Rust CLI 中提供）");
    } else {
        eprintln!("⚠️  `{cmd}` ({reason}) — not available in the Rust CLI");
    }
    std::process::exit(2);
}

/// 取第 i 个位置参数之后的 --flag value / --flag=value / 布尔开关
pub(crate) struct Args { pos: Vec<String>, opts: Vec<(String, Option<String>)> }

/// A-低：布尔旗标白名单——这些开关永不吞后随值。原实现无差别吞值，
/// `search --json api-gateway` 把「api-gateway」当 --json 的值吞掉，query 只剩 usage 报错。
/// trim 入列——`search --trim 查询词` 旧形态把查询词吞成 trim 的值
/// （query 只剩空串 usage 报错），是吞值 bug 非有人依赖的行为；--trim 在全部消费点
/// （search .flag("trim")）均为布尔语义，入列后解析行为修复（behavior fix）。
const BOOL_FLAGS: &[&str] = &["admin", "allow-downgrade", "apply", "archived", "backlog", "deep", "delete",
    "dry-run", "enqueue", "execute", "export", "export-questions", "force", "fresh", "frozen", "full", "json", "llm",
    "local", "lock-model", "no-ghosts", "no-noise", "no-retitle", "once", "rebuild", "redact", "repin", "rerank", "run", "timing", "trim",
    "trap-lenient", "trend", "verbose", "viewer", "wiki", "yes", "zip"];

// ═══ ：全局 flag 注册表——未知 flag 运行时告警的事实源 ═══
//
// 事故实录（B10 插曲）：main.rs 的 parse 对任意 `--name` 一律收入 opts，dispatch
// 只读认识的键 → 未知 flag 被【静默忽略】；且非 BOOL_FLAGS 旗标吞掉后随值。 票曾
// 误用旧编译产物跑 `--register-expected`，旧 binary 静默忽略后落回普通 eval——零提示
// 跑错模式。实测 `eval lint --totally-unknown-flag` exit 0 无任何警告。
//
// 修复口径：本注册表枚举 st-cli 全部命令的全部已知 flag（grep 全部 `.opt("` / `.flag(`
// / BOOL_FLAGS / 间接消费点收齐）。main 在 dispatch 前对收到的每个 flag 名查表，
// 未命中 → stderr 一行醒目警告，【警告不 die】（向后兼容：脚本链里偶尔传环境特定参数，
// exit code 语义保持一致）。防漂移：c2 lint 测试 include_str! 扫描各命令源文件的
// `.opt("…"` / `.flag("…"` 字面量，断言全部 ⊆ 本注册表——新加 flag 忘记登记时测试红。
//
// 收齐口径（现场 grep 实录）：main.rs（含本文件测试模块调用点）、eval.rs（--set/--kind/
// deep/--mrl/--params/--budget/--max-tokens/--trap-lenient/--out/--output/--top-n/
// frozen/--register-expected/--trend/--lock-model/--export-questions/--file）、
// commands.rs（--limit/--rebuild/--agents）、connect.rs（--key/--space/--repin）、
// hook.rs（--event/--tool）、setup.rs（--tool/--server/--token/--agents）、
// token.rs（--admin/--viewer/--spaces）；backlog/dry-run 由 queue add 经数组间接
// `.flag(f)` 消费（main.rs:766，扫描器扫不到字面量，靠 BOOL_FLAGS ⊆ 注册表测试锚住）。
// 注：--trim 由 search 消费——C2 当时红线不动 BOOL_FLAGS 仅登记注册表；C6 定性吞值为
// bug 并入列白名单（见 BOOL_FLAGS 注）。
const KNOWN_FLAGS: &[&str] = &[
    "accept", "admin", "agents", "allow-downgrade", "apply", "archive", "archived", "backlog", "budget", "capsule", "channel", "confirm", "cursor",
    "days", "deep", "delete", "dir", "dry-run", "enqueue", "event", "event-date", "execute", "export",
    "export-questions", "feed", "feedback", "file", "force", "format", "fresh", "from-dir", "frozen", "full", "id", "ignore",
    "importance", "input", "interval", "json", "keep", "key", "kind", "labels", "lang", "limit", "llm", "local",
    "lock-model", "max-age-days", "max-tokens", "merge", "mode", "mrl", "n", "no-ghosts", "no-noise", "no-retitle", "note", "on-dup",
    "once", "out", "output", "params", "profile", "quiet", "rating", "rebuild", "recent", "redact",
    "register-expected", "reject", "repin", "resolve", "rerank", "restore", "run", "scope", "search-kind", "server", "set",
    "since", "sort", "source-ref", "space", "spaces", "text", "timing", "title", "token", "tool", "top-n",
    "trap-lenient", "trend", "trim", "type", "verbose", "viewer", "wiki", "yes", "zip",
];

/// 未知 flag 警告生成（纯函数便于测）——对收到的每个 flag 名（parse 收进 opts 的
/// 键，含 `--k=v` 形态的 k）查 KNOWN_FLAGS，未命中逐条产一行警告。警告不 die：
/// 向后兼容脚本链里偶尔传环境特定参数；旧二进制误用（跑新参数）是本告警的头号场景
/// （B10 插曲：旧 binary 静默忽略 --register-expected 落回普通 eval）。
fn unknown_flag_warnings_for(provided: &[String], locale: Locale) -> Vec<String> {
    provided.iter()
        .filter(|k| !KNOWN_FLAGS.contains(&k.as_str()))
        .map(|k| match locale {
            Locale::Zh => format!(
                "⚠ 未知的参数 --{k}（本版本不认识该参数：可能拼错，或正在用旧二进制跑新参数——行为可能不符合预期）"),
            Locale::En => format!(
                "⚠ Unknown flag --{k} (unrecognized in this version: possible typo, or running an older binary with newer flags)"),
        })
        .collect()
}

fn unknown_flag_warnings(provided: &[String]) -> Vec<String> {
    unknown_flag_warnings_for(provided, i18n::locale())
}

fn parse(argv: &[String]) -> Args {
    let mut pos = vec![];
    let mut opts = vec![];
    let mut i = 0;
    while i < argv.len() {
        let a = &argv[i];
        if let Some(name) = a.strip_prefix("--").or_else(|| a.strip_prefix('-').filter(|_| a.len() == 2)) {
            // 1 这类负数短参按位置参数处理（queue cancel -1 曾被吞成旗标）
            if name.chars().next().map_or(false, |c| c.is_ascii_digit()) {
                pos.push(a.clone());
                i += 1;
                continue;
            }
            if let Some((k, v)) = name.split_once('=') {
                opts.push((k.to_string(), Some(v.to_string())));
            } else if !BOOL_FLAGS.contains(&name) && i + 1 < argv.len() && !argv[i + 1].starts_with("--") {
                opts.push((name.to_string(), Some(argv[i + 1].clone())));
                i += 1;
            } else {
                opts.push((name.to_string(), None));
            }
        } else {
            pos.push(a.clone());
        }
        i += 1;
    }
    Args { pos, opts }
}

impl Args {
    pub(crate) fn opt(&self, name: &str) -> Option<&str> {
        self.opts.iter().find(|(k, _)| k == name).and_then(|(_, v)| v.as_deref())
    }
    pub(crate) fn flag(&self, name: &str) -> bool {
        self.opts.iter().any(|(k, _)| k == name)
    }
    /// 收到的全部 flag 名（opts 的键，去值）——unknown_flag_warnings 的输入
    pub(crate) fn flag_names(&self) -> Vec<String> {
        self.opts.iter().map(|(k, _)| k.clone()).collect()
    }
    pub(crate) fn pos(&self, i: usize) -> &str {
        self.pos.get(i).map(|s| s.as_str()).unwrap_or("")
    }
}

pub(crate) fn snip(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

// ═══ ：命令文档注册表——help 渲染唯一事实源 ═══
// 旧扁平 HELP 常量退役：34 个子命令按六域分组，每条四段式 detail（用途/参数/
// 语义定义/注意）。字段口径与 dispatch 实参逐条核对（参数名/类型/默认值不臆造），
// 未来加命令须同步补 COMMANDS（t5 commands_registry_self_consistent 守结构完整）。

/// 单命令文档条目
struct CmdDoc {
    name: &'static str,
    group: &'static str,
    group_en: &'static str,
    brief: &'static str,
    brief_en: &'static str,
    detail: &'static str,
    detail_en: &'static str,
    example: &'static str,
    example_en: &'static str,
}

/// 六域分组（渲染顺序即此表顺序）
const GROUPS: &[&str] = &["记忆管理", "检索与知识", "知识库卷宗", "会话", "队列与任务", "接入与运维"];
const GROUPS_EN: &[&str] = &["Memory", "Search & Knowledge", "Knowledge Base", "Sessions", "Queue & Jobs", "Setup & Ops"];

const COMMANDS: &[CmdDoc] = &[
    // ── 记忆管理 ──
    CmdDoc { name: "remember", group: "记忆管理", group_en: "Memory",
        brief: "存一条新记忆（七类类型/重要度）",
        brief_en: "Store a new memory (7 types / importance)",
        detail: "【用途】写入一条新记忆（工作记忆主通道）。\n【参数】<content>（位置 0，必填）；--title 文本（默认空）；--type fact|decision|lesson|preference|plan|procedure|context（默认 fact，白名单外直接报错）；--importance 0~1 小数（默认 0.5）；--event-date YYYY-MM-DD（默认空，事件双时间轴的事件日）。\n【语义定义】双通道：本机形态 POST /api/remember；远程薄客户端形态经 /mcp tools/call 的 remember 工具（内核同端点代理，参数同形：--event-date→event_date、--importance→importance）；响应 ok:false 时退出码 2；labels/source-ref/on-dup 暂不支持——传了只告警忽略（复杂写入走 Python 侧）。\n【注意】远程薄客户端形态走 /mcp 通道（网关白名单+身份 key 单点收口，/api 直打在域名网关 404）；七类类型口径见 setup 注入的 AGENTS.md 分类指南。\n【测试】连测试内核须设 ST_CLI_BASE（如 http://127.0.0.1:8432）；ST_KERNEL_PORT 无效；默认直连生产",
        detail_en: "[Purpose] Write a new memory (primary working-memory channel).\n[Args] <content> (pos 0, required); --title <text> (default empty); --type fact|decision|lesson|preference|plan|procedure|context (default fact); --importance 0..1 (default 0.5); --event-date YYYY-MM-DD.\n[Semantics] Dual-channel: local POST /api/remember; remote thin-client via /mcp `remember` tool; exits 2 on ok:false. labels/source-ref/on-dup are ignored with a warning.\n[Notes] Remote thin-client uses /mcp (gateway blocks /api/* with 404).\n[Testing] Set ST_CLI_BASE (e.g. http://127.0.0.1:8432) for test kernels; ST_KERNEL_PORT does not redirect st-cli.",
        example: "st-cli remember \"增量同步通道保留：export+import 幂等可重跑\" --type decision --title \"增量同步\"\nst-cli remember \"守卫须真实流量验证\" --importance 0.8 --event-date 2026-10-20",
        example_en: "st-cli remember \"Keep incremental sync idempotent\" --type decision --title \"Incremental Sync\"\nst-cli remember \"Verify guards with real traffic\" --importance 0.8 --event-date 2026-10-20" },
    CmdDoc { name: "recall", group: "记忆管理", group_en: "Memory",
        brief: "记忆混合检索，命中带证据块",
        brief_en: "Hybrid memory recall with evidence chunks",
        detail: "【用途】面向记忆面的混合检索，命中返回 id/标题/摘要与证据块数。\n【参数】<query>（位置 0，必填）；-n 条数（默认 5）。\n【语义定义】GET /api/recall_evidence；响应含 error 字段即报错退出；与 search 的区别在命中面（记忆 vs 语料块+记忆）。\n【注意】无结果时输出「（无结果）」正常退出。",
        detail_en: "[Purpose] Hybrid recall over memories, returning id/title/snippet and evidence counts.\n[Args] <query> (pos 0, required); -n <limit> (default 5).\n[Semantics] GET /api/recall_evidence (or /mcp `recall_with_evidence`); exits on error field.\n[Notes] Prints \"(No results)\" and exits 0 when empty.",
        example: "st-cli recall \"api-gateway 限流配置\" -n 3",
        example_en: "st-cli recall \"api-gateway rate limit\" -n 3" },
    CmdDoc { name: "improve", group: "记忆管理", group_en: "Memory",
        brief: "对记忆打分与反馈（调重要度）",
        brief_en: "Rate and give feedback on a memory",
        detail: "【用途】对单条记忆打分/写反馈。\n【参数】--id 记忆id（必填）；--rating 1|-1（默认 0=仅记反馈）；--feedback 文本（默认空）。\n【语义定义】POST /api/improve；内核语义：1=有益（importance+0.15）、-1=无用（-0.2，连续 2 次出 outdated flag）；ok:false 报错退出。\n【注意】评级与反馈可独立使用。\n【测试】连测试内核须设 ST_CLI_BASE（如 http://127.0.0.1:8432）；ST_KERNEL_PORT 无效；默认直连生产",
        detail_en: "[Purpose] Rate or leave feedback on a single memory.\n[Args] --id <memory_id> (required); --rating 1|-1 (default 0); --feedback <text>.\n[Semantics] POST /api/improve (or /mcp `improve_memory`); 1=helpful (+0.15 importance), -1=unhelpful (-0.2, 2 consecutive triggers outdated flag).\n[Notes] Rating and feedback can be used independently.\n[Testing] Set ST_CLI_BASE for test kernels; ST_KERNEL_PORT does not redirect st-cli.",
        example: "st-cli improve --id mem_123 --rating 1 --feedback \"评审时帮上忙\"",
        example_en: "st-cli improve --id mem_123 --rating 1 --feedback \"Helpful during review\"" },
    CmdDoc { name: "forget", group: "记忆管理", group_en: "Memory",
        brief: "遗忘清理：预览计划/执行/恢复归档",
        brief_en: "Stale memory cleanup, archive list, or restore",
        detail: "【用途】过期/低分记忆的清理与归档管理。\n【参数】--execute（布尔，真删）；--archived（布尔，列归档清单）；--restore <id>（恢复一条归档）。\n【语义定义】无参=干跑出清理计划（dry_run）并提示执行命令；--execute 才真删；决策/偏好/计划/流程/教训等保护类型不自动删（内核语义）；--restore 重嵌入保持可检索（POST /api/v2/memories/restore）；--archived 走 GET /api/v2/memories/archive。\n【注意】执行前后都建议先干跑核对计划再 --execute。\n【测试】连测试内核须设 ST_CLI_BASE（如 http://127.0.0.1:8432）；ST_KERNEL_PORT 无效；默认直连生产",
        detail_en: "[Purpose] Clean up stale/low-score memories and manage archives.\n[Args] --execute (apply deletion); --archived (list archived); --restore <id> (restore archived memory).\n[Semantics] Default is dry-run plan; --execute applies deletion; protected types are never auto-deleted.\n[Notes] Always review dry-run plan before running --execute.\n[Testing] Set ST_CLI_BASE for test kernels; ST_KERNEL_PORT does not redirect st-cli.",
        example: "st-cli forget\nst-cli forget --execute",
        example_en: "st-cli forget\nst-cli forget --execute" },
    CmdDoc { name: "pending", group: "记忆管理", group_en: "Memory",
        brief: "待确认记忆队列：查看/转正/拒绝",
        brief_en: "Pending memories queue: list/accept/reject",
        detail: "【用途】萃取候选中置信分流到待确认队列的记忆的处置入口。\n【参数】--accept <id>（转正入库）；--reject <id>（拒绝）。\n【语义定义】无参 GET /api/pending 列队（id/类型/标题）；处置走 POST /api/pending_resolve（accept true/false，经 remember_core 重复检测）；ok:false 报错退出。\n【注意】队列为空输出「（队列为空）」正常退出。\n【测试】连测试内核须设 ST_CLI_BASE（如 http://127.0.0.1:8432）；ST_KERNEL_PORT 无效；默认直连生产",
        detail_en: "[Purpose] Inspect and resolve extracted candidate memories in the pending queue.\n[Args] --accept <id>; --reject <id>.\n[Semantics] Without args lists pending items; --accept/--reject resolves via POST /api/pending_resolve (or /mcp `resolve_pending_memory`).\n[Notes] Exits 0 with \"(Queue empty)\" when empty.\n[Testing] Set ST_CLI_BASE for test kernels; ST_KERNEL_PORT does not redirect st-cli.",
        example: "st-cli pending --accept p_1",
        example_en: "st-cli pending --accept p_1" },
    CmdDoc { name: "review", group: "记忆管理", group_en: "Memory",
        brief: "衰减记忆两段式回顾（确认/归档）",
        brief_en: "Two-step review of decaying memories",
        detail: "【用途】衰减记忆回顾队列的两段式处置：先列队，再逐条确认保留或归档。\n【参数】--confirm <id>（确认保留）；--archive <id>（归档）。\n【语义定义】无参 GET /api/review_queue（id/衰减值/标题）；处置走 POST /api/review_confirm（keep true/false）；ok:false 报错退出。\n【注意】列表尾部直接提示下一步命令。\n【测试】连测试内核须设 ST_CLI_BASE（如 http://127.0.0.1:8432）；ST_KERNEL_PORT 无效；默认直连生产",
        detail_en: "[Purpose] Review decaying memories: list queue, then confirm or archive.\n[Args] --confirm <id>; --archive <id>.\n[Semantics] Host-only (/api/review_queue, /api/review_confirm); blocked in remote thin-client mode.\n[Notes] Next-step commands are printed after the queue listing.\n[Testing] Set ST_CLI_BASE for test kernels; ST_KERNEL_PORT does not redirect st-cli.",
        example: "st-cli review\nst-cli review --confirm r_9",
        example_en: "st-cli review\nst-cli review --confirm r_9" },
    CmdDoc { name: "flags", group: "记忆管理", group_en: "Memory",
        brief: "矛盾/过时标记的处理（解决/忽略）",
        brief_en: "Conflict/outdated flags: list/resolve/ignore",
        detail: "【用途】矛盾/过时等标记（flag）队列的查看与处置。\n【参数】--resolve <id>（置 resolved）；--ignore <id>（置 ignored）。\n【语义定义】无参 GET /api/flags（id/类别/原因摘要）；处置走 POST /api/flag_resolve；ok:false 报错退出（对不存在 id 不得打印成功）。\n【注意】flag 由 improve 连续差评/矛盾判定等内核链路产生。\n【测试】连测试内核须设 ST_CLI_BASE（如 http://127.0.0.1:8432）；ST_KERNEL_PORT 无效；默认直连生产",
        detail_en: "[Purpose] List and resolve contradiction/outdated flags.\n[Args] --resolve <id>; --ignore <id>.\n[Semantics] Dual-channel: GET /api/flags & POST /api/flag_resolve (or /mcp `list_flags`/`resolve_flag`). Exits 2 on ok:false.\n[Notes] Flags are raised by repeated negative ratings or conflict detection.\n[Testing] Set ST_CLI_BASE for test kernels; ST_KERNEL_PORT does not redirect st-cli.",
        example: "st-cli flags --resolve f_2",
        example_en: "st-cli flags --resolve f_2" },
    CmdDoc { name: "evolve", group: "记忆管理", group_en: "Memory",
        brief: "记忆演化链查询与冲突审裁",
        brief_en: "Memory evolution chains and conflict adjudication",
        detail: "【用途】记忆演化链查询、新旧结论冲突审裁。\n【参数】chain <id>；adjudicate <a> <b> <action> [--keep id] [--note 说明]；apply <plan_id>。\n【语义定义】chain 从 memory_graph 的 evolves 边走连通分量（上限 50），已删成员打印「（已删除）」占位不断链；adjudicate 仅建审裁预演计划返回 plan_id（keep_memory/keep_both_linked/mark_unrelated 等 action）；apply 按 plan_id 执行——审裁两段式：先预演后确认。\n【注意】内核无专用演化链端点，chain 为客户端连通分量推导。\n【测试】连测试内核须设 ST_CLI_BASE（如 http://127.0.0.1:8432）；ST_KERNEL_PORT 无效；默认直连生产",
        detail_en: "[Purpose] Inspect memory evolution chains and adjudicate conflicts.\n[Args] chain <id>; adjudicate <a> <b> <action> [--keep id] [--note text]; apply <plan_id>.\n[Semantics] Host-only; `adjudicate` creates a dry-run plan_id and `apply` executes it.\n[Notes] `chain` traverses `evolves` edges locally up to 50 nodes.\n[Testing] Set ST_CLI_BASE for test kernels; ST_KERNEL_PORT does not redirect st-cli.",
        example: "st-cli evolve chain mem_1\nst-cli evolve adjudicate mem_a mem_b keep_memory --keep mem_a --note \"新结论取代旧版\"",
        example_en: "st-cli evolve chain mem_1\nst-cli evolve adjudicate mem_a mem_b keep_memory --keep mem_a --note \"New conclusion supersedes old\"" },
    // ── 检索与知识 ──
    CmdDoc { name: "search", group: "检索与知识", group_en: "Search & Knowledge",
        brief: "混合检索语料与记忆（RRF 融合）",
        brief_en: "Hybrid search over corpus and memories (RRF)",
        detail: "【用途】主力检索：混合召回语料块与记忆，RRF 融合排序。\n【参数】<query>（位置 0，必填）；-n 条数（默认 5）；--mode hybrid|vector|bm25（默认 hybrid）；--json（原始 JSON 输出）；--rerank（深精排）；--timing（五段耗时）；--trim（瘦身模式：正文截 200 字+剥联想字段，超长条带 text_truncated:true）。\n【语义定义】双通道：本机形态 POST /api/search；远程薄客户端形态经 /mcp search_work_memory 工具（内核同端点代理，参数 schema 同名同型：query/top_n 数值/mode/deep_rerank/timing/trim；kind 是工具面参数 CLI 旗标面未暴露）；mode 定义：hybrid=向量+关键词融合、vector=纯向量、bm25=纯关键词；--rerank 发 deep_rerank（内核参数真名，记忆管道深重排）；--timing 输出嵌入/载入/扫描/重排/融合五段耗时；--trim 同名透传内核 trim 参数（agent 初筛推荐）；query 空串/纯空白内核 400。\n【注意】远程薄客户端形态走 /mcp 通道（网关白名单+身份 key 收口）；检索指南见 AGENTS.md 注入区块（支持工单号/SHA/类名/自然语言）。",
        detail_en: "[Purpose] Primary hybrid search across corpus chunks and memories with RRF fusion.\n[Args] <query> (pos 0, required); -n <N> (default 5); --mode hybrid|vector|bm25; --capsule <db>; --kind all|memory|chunk|entity; --json; --rerank; --timing; --trim.\n[Semantics] Dual-channel: local POST /api/search; remote via /mcp `search_work_memory`.\n[Notes] `--trim` truncates body text and strips extra fields for fast agent screening.",
        example: "st-cli search \"api-gateway 回调 schema\" -n 3 --mode hybrid\nst-cli search \"路由匹配 规则\" --rerank --json --trim",
        example_en: "st-cli search \"api-gateway callback schema\" -n 3 --mode hybrid\nst-cli search \"routing rules\" --rerank --json --trim" },
    CmdDoc { name: "graph", group: "检索与知识", group_en: "Search & Knowledge",
        brief: "图谱辅助检索（实体命中取语料）",
        brief_en: "Graph-assisted search via entity hits",
        detail: "【用途】图谱辅助检索：实体语义命中后取支撑语料块。\n【参数】<query>（位置 0，必填）；-n 条数（默认 3）。\n【语义定义】双通道：本机形态 POST /api/graph_search；远程薄客户端形态经 /mcp graph_search 工具（同端点代理，query/top_n 数值同形；机器 cli_token 走 root 轨，身份作用域面该工具不可用的限制不适用 CLI 通道）；适合多跳/关系类问题（先实体后语料两段式）。\n【注意】无结果输出「（无结果）」正常退出；语料支撑自 kernel.db chunks 活表实时检索，与 search 同语料源。",
        detail_en: "[Purpose] Graph-assisted search: matches entities semantically then fetches supporting chunks.\n[Args] <query> (pos 0, required); -n <N> (default 3).\n[Semantics] Dual-channel: local POST /api/graph_search; remote via /mcp `graph_search`.\n[Notes] Best for multi-hop / relational queries.",
        example: "st-cli graph \"api-gateway\" -n 5",
        example_en: "st-cli graph \"api-gateway\" -n 5" },
    CmdDoc { name: "kg", group: "检索与知识", group_en: "Search & Knowledge",
        brief: "知识图谱统计与去重瘦身（kg stats|slim）",
        brief_en: "Knowledge graph stats and deduplication (stats|slim)",
        detail: "【用途】知识图谱规模统计与同空间实体去重瘦身。\n【参数】stats（无额外参数）；slim [--space <id>] [--limit <N>] [--apply] [--json]（limit 范围 1..=200）。\n【语义定义】stats 双通道：本机形态 GET /api/stats，远程薄客户端形态经 /mcp kg_stats 工具（同端点代理，无参；该工具在身份作用域面有跨空间计数裁剪，CLI /mcp 通道恒走机器 cli_token（root 轨）响应全量）。slim 走 POST /api/v2/kg/slim（仅限 owner/root 本机形态，无 MCP 工具面）：默认 dry-run 预览同空间重复实体合并候选（from -> to），传入 --apply 才执行两段式事务合并（归档源实体并保留历史边，不物理删除）。\n【注意】执行 --apply 前建议先做冷备份并先干跑核对候选清单；图谱全景实体/边明细走 entities 或 MCP 实体工具。\n【测试】连测试内核须设 ST_CLI_BASE（如 http://127.0.0.1:8432）；ST_KERNEL_PORT 无效；默认直连生产",
        detail_en: "[Purpose] Knowledge graph statistics and same-space entity deduplication.\n[Args] stats; slim [--space <id>] [--limit <N>] [--apply] [--json] (limit 1..=200).\n[Semantics] `stats` is dual-channel (GET /api/stats or /mcp `kg_stats`). `slim` is host-only (POST /api/v2/kg/slim): defaults to dry-run, `--apply` merges duplicates.\n[Notes] Back up kernel data before running `slim --apply`.\n[Testing] Set ST_CLI_BASE for test kernels; ST_KERNEL_PORT does not redirect st-cli.",
        example: "st-cli kg stats\nst-cli kg slim --limit 50\nst-cli kg slim --space default --apply",
        example_en: "st-cli kg stats\nst-cli kg slim --limit 50\nst-cli kg slim --space default --apply" },
    CmdDoc { name: "wiki", group: "检索与知识", group_en: "Search & Knowledge",
        brief: "实体 Wiki 页列表/读取/生成",
        brief_en: "Entity wiki pages: list/read/gen/batch/topics",
        detail: "【用途】实体知识页（wiki）的列表、读取与生成。\n【参数】list；read <实体>；gen <实体> [--force]；batch [n] [--force]（n 默认 15）；topics [--rebuild]。\n【语义定义】list 走 GET /api/wiki_list（实体名+大小）；read 走 POST /api/wiki_read（未命中 found:false 打提示并指路 wiki list）；gen 走 POST /api/wiki_gen（已存在页须 --force 才重生）；batch 取 top 实体逐个生成（失败跳过并计数）；topics 输出主题投影（GET /api/v2/wiki/topics，--rebuild 触发重建）。双通道：远程薄客户端形态 list/read/gen 分别经 /mcp wiki_list/wiki_read/wiki_gen 工具（同端点代理，参数同形，响应形状一致）；batch/topics 走 /api 面，远程薄客户端形态预检拦截（batch 候选端点 /api/wiki_top_entities 无 MCP 工具面；topics 的 MCP 工具面 wiki_topics 已开放但 CLI 渲染面未通道化，宿主 MCP 客户端可直用）。\n【注意】未知子命令直接报错退出。\n【测试】连测试内核须设 ST_CLI_BASE（如 http://127.0.0.1:8432）；ST_KERNEL_PORT 无效；默认直连生产",
        detail_en: "[Purpose] List, read, generate, and inspect entity wiki pages.\n[Args] list; read <entity>; gen <entity> [--force]; batch [n] [--force]; topics [--rebuild].\n[Semantics] `list`/`read`/`gen` are dual-channel (/mcp `wiki_list`/`wiki_read`/`wiki_gen`); `batch`/`topics` are host-only.\n[Notes] Unknown subcommands exit with error.\n[Testing] Set ST_CLI_BASE for test kernels; ST_KERNEL_PORT does not redirect st-cli.",
        example: "st-cli wiki read api-gateway\nst-cli wiki gen api-gateway --force",
        example_en: "st-cli wiki read api-gateway\nst-cli wiki gen api-gateway --force" },
    CmdDoc { name: "wiki-export", group: "检索与知识", group_en: "Search & Knowledge",
        brief: "导出全部 Wiki 页（obsidian/okf）",
        brief_en: "Export all wiki pages (obsidian/okf)",
        detail: "【用途】全部实体 Wiki 页批量导出。\n【参数】--format obsidian|okf（默认 obsidian，白名单外报错）。\n【语义定义】POST /api/v2/export/wiki；导出文件写在内核主机磁盘（data/exports），远程薄客户端形态预检拦截（客户端机器取不到产物，与 export 同性质，退出码 2）；响应 ok:false 退出码 2。\n【注意】与 export（记忆/语料/会话 JSONL）是两个命令。\n【测试】连测试内核须设 ST_CLI_BASE（如 http://127.0.0.1:8432）；ST_KERNEL_PORT 无效；默认直连生产",
        detail_en: "[Purpose] Batch export all entity wiki pages.\n[Args] --format obsidian|okf (default obsidian).\n[Semantics] Host-only POST /api/v2/export/wiki; writes to kernel host disk (data/exports); blocked in remote mode.\n[Notes] Distinct from `export` (JSONL archive).\n[Testing] Set ST_CLI_BASE for test kernels; ST_KERNEL_PORT does not redirect st-cli.",
        example: "st-cli wiki-export --format obsidian",
        example_en: "st-cli wiki-export --format obsidian" },
    CmdDoc { name: "crystal", group: "检索与知识", group_en: "Search & Knowledge",
        brief: "知识结晶查看与结晶管线触发",
        brief_en: "List knowledge crystals or trigger pipeline",
        detail: "【用途】知识结晶（洞察沉淀）的查看与生成。\n【参数】--run（布尔，触发结晶管线）。\n【语义定义】双通道：无参本机形态 GET /api/crystals 列前 5 条（id+内容摘要）、远程薄客户端形态经 /mcp list_crystals 工具（同端点代理，机器 cli_token 可用）；--run 入队内核原生结晶管线（POST /api/v2/crystals/run，异步执行，进度看 queue list 或 App 队列页）——该端点无 MCP 工具面，远程薄客户端形态预检拦截。\n【注意】--run 是入队不是同步执行；远程形态只支持无参查看。\n【测试】连测试内核须设 ST_CLI_BASE（如 http://127.0.0.1:8432）；ST_KERNEL_PORT 无效；默认直连生产",
        detail_en: "[Purpose] View knowledge crystals or enqueue the crystallization pipeline.\n[Args] --run (boolean, enqueue crystallization job).\n[Semantics] Listing is dual-channel (GET /api/crystals or /mcp `list_crystals`); `--run` is host-only.\n[Notes] `--run` enqueues an async job; check progress with `st-cli queue list`.\n[Testing] Set ST_CLI_BASE for test kernels; ST_KERNEL_PORT does not redirect st-cli.",
        example: "st-cli crystal --run",
        example_en: "st-cli crystal --run" },
    CmdDoc { name: "extract", group: "检索与知识", group_en: "Search & Knowledge",
        brief: "从文件/文本萃取候选记忆",
        brief_en: "Extract candidate memories from file or text",
        detail: "【用途】把一篇文档/一段文本走记忆萃取（LLM 候选→噪声过滤→指纹止重→置信分流）。\n【参数】<文件路径或文本>（位置 0，必填）。\n【语义定义】参数按文件路径可读则读全文，否则按字面文本处理（文件读取发生在客户端本机，content 随体上行，跨机语义成立）；双通道：本机形态 POST /api/extract_memories（doc_type 固定 design）、远程薄客户端形态经 /mcp extract_memories 工具（同端点代理，content/doc_type 同形）；候选按置信分流 auto 入库 / pending 待确认；拒绝/转正过的同文候选按分空间指纹表抑制，不再重复进入分类/入库与 pending 人工处置（萃取主 LLM 调用在过滤之前，不因此节省）。\n【注意】萃取结果去 pending 队列处置。\n【测试】连测试内核须设 ST_CLI_BASE（如 http://127.0.0.1:8432）；ST_KERNEL_PORT 无效；默认直连生产",
        detail_en: "[Purpose] Extract candidate memories from a document or text snippet.\n[Args] <file-or-text> (pos 0, required).\n[Semantics] Reads local file if readable, else sends literal text; dual-channel (POST /api/extract_memories or /mcp `extract_memories`).\n[Notes] Review mid-confidence candidates via `st-cli pending`.\n[Testing] Set ST_CLI_BASE for test kernels; ST_KERNEL_PORT does not redirect st-cli.",
        example: "st-cli extract ./docs/README.md",
        example_en: "st-cli extract ./docs/README.md" },
    CmdDoc { name: "audit", group: "检索与知识", group_en: "Search & Knowledge",
        brief: "审计日志查询（谁何时做了什么）",
        brief_en: "Query kernel audit log",
        detail: "【用途】内核审计日志查询。\n【参数】--limit 条数（默认 30）。\n【语义定义】GET /api/audit_log；每行输出 时间/用户/动作/目标id；无对应 MCP 工具面，远程薄客户端形态预检拦截（退出码 2），请在本机内核形态使用。\n【注意】只读命令，无写操作。",
        detail_en: "[Purpose] Query the kernel audit log.\n[Args] --limit <N> (default 30).\n[Semantics] Host-only GET /api/audit_log; blocked in remote thin-client mode.\n[Notes] Read-only operation.",
        example: "st-cli audit --limit 50",
        example_en: "st-cli audit --limit 50" },
    CmdDoc { name: "briefing", group: "检索与知识", group_en: "Search & Knowledge",
        brief: "每日简报（洞察/标记/语料动态）",
        brief_en: "Daily briefing (insights, flags, corpus)",
        detail: "【用途】每日工作简报。\n【参数】--days 天数（默认 7）。\n【语义定义】双通道：本机形态 GET /api/briefing；远程薄客户端形态经 /mcp get_briefing 工具（同端点代理，days 透传——分发层 GET 参数裸序列化不做 schema 裁剪，端点语义 days 暂未生效，远端查询串与本地逐字节同形）；当前返回缓存简报。get_briefing 在身份作用域面 SPACE_UNSUPPORTED（身份不可用），CLI /mcp 通道恒走机器 cli_token（root 轨）不受影响。\n【注意】每日工作开始时先看简报是团队约定用法。",
        detail_en: "[Purpose] Display the daily working briefing.\n[Args] --days <N> (default 7).\n[Semantics] Dual-channel: GET /api/briefing or /mcp `get_briefing`.\n[Notes] Recommended at the start of a work session.",
        example: "st-cli briefing --days 7",
        example_en: "st-cli briefing --days 7" },
    // ── 知识库卷宗 ──
    CmdDoc { name: "doc-new", group: "知识库卷宗", group_en: "Knowledge Base",
        brief: "手写知识库新建/同名覆写（kb 模式）",
        brief_en: "Create or overwrite a KB document (kb mode)",
        detail: "【用途】手写知识库文档新建入口（kb 模式：type=lib、稳定文件名、标题进 slug）。\n【参数】<标题>（位置 0，必填）；--file 路径（读文件全文为 content）与 --text 内容（字面正文）二选一——同给报错、都缺报错。\n【语义定义】双通道：本机形态 POST /api/add_document（title+content+type=note+kb=true）；远程薄客户端形态经 /mcp add_document 工具（内核同端点代理，title/content/type/kb 与本地请求体同名同形）；同名幂等覆写更新（响应 mode: created/updated）；lib/重名判定在内核端点，CLI 不重复判型。\n【注意】远程薄客户端形态走 /mcp 通道（网关白名单+身份 key 收口）；新卷用本命令，旧卷改内容用 doc-write。\n【测试】连测试内核须设 ST_CLI_BASE（如 http://127.0.0.1:8432）；ST_KERNEL_PORT 无效；默认直连生产",
        detail_en: "[Purpose] Create or idempotently overwrite a knowledge base document (kb mode, type=lib).\n[Args] <title> (pos 0, required); --file <path> OR --text <content> (mutually exclusive, one required).\n[Semantics] Dual-channel: POST /api/add_document or /mcp `add_document`.\n[Notes] Use `doc-new` for new docs; `doc-write` to overwrite existing lib docs.\n[Testing] Set ST_CLI_BASE for test kernels; ST_KERNEL_PORT does not redirect st-cli.",
        example: "st-cli doc-new <标题> (--file 路径|--text 内容)\nst-cli doc-new \"评审规范\" --file ./review-spec.md",
        example_en: "st-cli doc-new <title> (--file path|--text content)\nst-cli doc-new \"Review Spec\" --file ./review-spec.md" },
    CmdDoc { name: "doc-write", group: "知识库卷宗", group_en: "Knowledge Base",
        brief: "知识库卷宗全量覆写（仅 lib 卷）",
        brief_en: "Full overwrite of a lib KB document",
        detail: "【用途】知识库卷宗（chunks.type=lib 的手写成品）全量覆写更新。\n【参数】<知识库文档>（位置 0，必填）；--file 路径 与 --text 内容 二选一——同给报错、都缺报错。\n【语义定义】双通道：本机形态 POST /api/write_document（file+content）；远程薄客户端形态经 /mcp write_document 工具（内核同端点代理，file/content 同名同形）；仅 type=lib 知识库卷可覆写，非 lib 内核拒「会话语料不可改」；覆写是全量替换非增量追加；CLI 不判型（判定在内核端点）。\n【注意】远程薄客户端形态走 /mcp 通道（网关白名单+身份 key 收口）；新卷用 doc-new，旧卷改内容用本命令。\n【测试】连测试内核须设 ST_CLI_BASE（如 http://127.0.0.1:8432）；ST_KERNEL_PORT 无效；默认直连生产",
        detail_en: "[Purpose] Full overwrite of an existing knowledge base document (chunks.type=lib).\n[Args] <doc_file> (pos 0, required); --file <path> OR --text <content> (mutually exclusive, one required).\n[Semantics] Dual-channel: POST /api/write_document or /mcp `write_document`.\n[Notes] Full replacement, not append; non-lib corpus files are rejected by kernel.\n[Testing] Set ST_CLI_BASE for test kernels; ST_KERNEL_PORT does not redirect st-cli.",
        example: "st-cli doc-write <知识库文档> (--file 路径|--text 内容)\nst-cli doc-write lib-team-rules.md --text \"新正文\"",
        example_en: "st-cli doc-write <doc_file> (--file path|--text content)\nst-cli doc-write lib-team-rules.md --text \"New content\"" },
    CmdDoc { name: "doc-link", group: "知识库卷宗", group_en: "Knowledge Base",
        brief: "登记增补篇→母卷关系（附注）",
        brief_en: "Link a supplement doc to a parent KB doc",
        detail: "【用途】登记知识库增补关系：增补篇指向母卷。\n【参数】<增补篇>（位置 0，必填）；<母卷>（位置 1，必填）；--note 说明（默认空，值参）。\n【语义定义】双通道：本机形态 POST /api/doc_supplement（action=register，child+parent+note）；远程薄客户端形态经 /mcp doc_link_supplement 工具（同端点代理，action/child/parent/note 同名同形）；ok:false 报错退出。\n【注意】文件名是稳定 slug 名，同 doc-new 产出的卷名。\n【测试】连测试内核须设 ST_CLI_BASE（如 http://127.0.0.1:8432）；ST_KERNEL_PORT 无效；默认直连生产",
        detail_en: "[Purpose] Register a supplement-to-parent document link.\n[Args] <child> (pos 0, required); <parent> (pos 1, required); --note <text>.\n[Semantics] Dual-channel: POST /api/doc_supplement or /mcp `doc_link_supplement` (action=register).\n[Notes] Filenames are stable slugs produced by `doc-new`.\n[Testing] Set ST_CLI_BASE for test kernels; ST_KERNEL_PORT does not redirect st-cli.",
        example: "st-cli doc-link 增补篇.md 母卷.md --note \"v1.1 补充\"",
        example_en: "st-cli doc-link supplement.md parent.md --note \"v1.1 addendum\"" },
    CmdDoc { name: "doc-unlink", group: "知识库卷宗", group_en: "Knowledge Base",
        brief: "解除增补篇与母卷的关系",
        brief_en: "Unlink a supplement doc from its parent",
        detail: "【用途】解除知识库增补关系。\n【参数】<增补篇>（位置 0，必填）。\n【语义定义】双通道：本机形态 POST /api/doc_supplement（action=unregister，child）；远程薄客户端形态经 /mcp doc_link_supplement 工具（同端点代理，action/child 同名同形）；ok:false 报错退出。\n【注意】只解除关系，不删除增补篇本身。\n【测试】连测试内核须设 ST_CLI_BASE（如 http://127.0.0.1:8432）；ST_KERNEL_PORT 无效；默认直连生产",
        detail_en: "[Purpose] Remove a supplement-to-parent document link.\n[Args] <child> (pos 0, required).\n[Semantics] Dual-channel: POST /api/doc_supplement or /mcp `doc_link_supplement` (action=unregister).\n[Notes] Only removes the link; does not delete the document.\n[Testing] Set ST_CLI_BASE for test kernels; ST_KERNEL_PORT does not redirect st-cli.",
        example: "st-cli doc-unlink 增补篇.md",
        example_en: "st-cli doc-unlink supplement.md" },
    CmdDoc { name: "doc-sync", group: "知识库卷宗", group_en: "Knowledge Base",
        brief: "知识库 Markdown 双向受控同步（哈希乐观锁）",
        brief_en: "Two-way controlled Markdown sync for KB docs",
        detail: "【用途】将 type=lib 知识库卷与本地 Markdown 目录做三方哈希比对同步（Pull/Push/Conflict，冲突绝不静默覆盖）。\n【参数】--dir <目录>（默认 ./shutong-docs）；--dry-run（仅预览同步计划）。\n【语义定义】本机内核形态执行，基于 .shutong-sync-state.json 乐观锁检测三方冲突；远程薄客户端形态预检拦截（本地目录与内核主机不在同机，退出码 2）。\n【注意】仅同步 type=lib 知识库文档，遇到三方冲突时跳过并保留双方内容。\n【测试】连测试内核须设 ST_CLI_BASE；ST_KERNEL_PORT 无效；默认直连生产",
        detail_en: "[Purpose] Three-way hash-checked sync between type=lib KB docs and a local Markdown directory.\n[Args] --dir <dir> (default ./shutong-docs); --dry-run (preview plan only).\n[Semantics] Host-only; uses .shutong-sync-state.json optimistic locking and never silently overwrites conflicts.\n[Notes] Syncs type=lib documents only.\n[Testing] Set ST_CLI_BASE for test kernels; ST_KERNEL_PORT does not redirect st-cli.",
        example: "st-cli doc-sync --dir ./docs-sync --dry-run",
        example_en: "st-cli doc-sync --dir ./docs-sync --dry-run" },
    // ── 会话 ──
    CmdDoc { name: "sessions", group: "会话", group_en: "Sessions",
        brief: "会话扫描、检索、导出交接、治理、推送与后台同步",
        brief_en: "Scan, search, export, manage, push & watch sessions",
        detail: "【用途】AI 工具会话文件的发现、全文检索、轻量交接导出、重命名/删除治理、一次性推送与后台无感增量同步（支持 zcode/opencode/antigravity/gemini_cli/codex/cursor/cindy SQLite+JSONL/claude_code/openclaw）。\n【参数】scan [--tool all|zcode|opencode|antigravity|gemini_cli|codex|cursor|cindy|claude_code|openclaw]（默认 all）[--limit N]（默认 10）[--local 扫本机目录]；search <关键词> [--tool ...] [--space ...] [--scope all|conversation|user] [--since 7d|YYYY-MM-DD] [--sort relevance|newest] [--limit N] [--cursor C] [--fresh] [--json]；status [--space ...] [--json]；export <session_key> [--format handoff|md|json] [--redact] [--recent N] [--out <路径>] [--json]；rename <session_key> --title <新标题>；delete <session_key> [--execute]；import --file <路径>（必填）[--tool <工具名>]；push [--tool <工具名>|all] [--file <本机路径或 sqlite://>] [--limit N] [--space <空间>] [--full 全量分片上传]；watch [install|uninstall|status [--json]] [--once] [--dry-run] [--force] [--interval N] [--quiet N] [--max-age-days N] [--tool <工具名>|all] [--limit N] [--space <空间>] [--verbose]。\n【语义定义】scan（不加 --local）走 GET /api/session_scan 列内核主机目录（远程薄客户端经 /mcp scan_sessions 工具代理，加 --local 则直接扫当前客户端本机目录，ZCode/OpenCode/Cindy 只读直读 SQLite 库并返回 sqlite:// URI）；search/status/export 本机走 GET /api/v2/sessions/search、/status、/export，远程走 /mcp search_sessions（严格按授权空间过滤，export 支持 handoff/md/json + --redact 脱敏）；rename/delete 为本机治理端点（delete 须传 --execute 才真删，保留已提炼 L1 记忆）；import 走 POST /api/session_import（只支持落盘文本会话，sqlite:// 会被拒）；push 在本机或远程均通过 upload_session / POST /api/session_upload 幂等上传本地解析后的会话（支持 sqlite:// URI）；watch 通过 v2 状态账本、字节偏移增量 tailing 与批次内容哈希实现无感增量同步（48+3 尾窗、failed_mtime 3 次失败冷却可由 --force 绕过），watch install 生成并加载 macOS LaunchAgent（不写入任何密钥）。\n【注意】薄客户端建议运行 `st-cli sessions watch install` 开启后台无感自动同步。\n【测试】连测试内核须设 ST_CLI_BASE（如 http://127.0.0.1:8432）；ST_KERNEL_PORT 无效；默认直连生产",
        detail_en: "[Purpose] Discover, search, export, rename/delete, push, and background-watch AI tool sessions.\n[Args] scan [--tool ...] [--limit N] [--local]; search <query> [--tool ...] [--space ...] [--scope all|conversation|user] [--since ...] [--sort ...] [--limit N] [--cursor C] [--fresh] [--json]; status [--space ...] [--json]; export <session_key> [--format handoff|md|json] [--redact] [--recent N] [--out <path>] [--json]; rename <session_key> --title <title>; delete <session_key> [--execute]; import --file <path> [--tool ...]; push [--tool ...] [--file ...] [--limit N] [--space ...] [--full]; watch [install|uninstall|status [--json]] [--once] [--dry-run] [--force] [--interval N] [--quiet N] [--max-age-days N] [--tool ...] [--limit N] [--space ...] [--verbose].\n[Semantics] `scan`/`search`/`status`/`export`/`push` are dual-channel; `rename`/`delete`/`import` are host-only; `watch install` sets up a macOS LaunchAgent.\n[Notes] Thin clients should run `st-cli sessions watch install` for automatic background sync.\n[Testing] Set ST_CLI_BASE for test kernels; ST_KERNEL_PORT does not redirect st-cli.",
        example: "st-cli sessions scan --local --tool all --limit 20\nst-cli sessions search \"ERR_CONNECTION_RESET\" --scope conversation --limit 10\nst-cli sessions export codex:abc123 --format handoff --redact\nst-cli sessions rename codex:abc123 --title \"会话 V3 对标改造\"\nst-cli sessions delete codex:abc123 --execute\nst-cli sessions sync-meta --export\nst-cli sessions status --json\nst-cli sessions push --tool zcode --limit 5 --full\nst-cli sessions watch --once --force --verbose",
        example_en: "st-cli sessions scan --local --tool all --limit 20\nst-cli sessions search \"ERR_CONNECTION_RESET\" --scope conversation --limit 10\nst-cli sessions export codex:abc123 --format handoff --redact\nst-cli sessions rename codex:abc123 --title \"Session V3 refactor\"\nst-cli sessions delete codex:abc123 --execute\nst-cli sessions sync-meta --export\nst-cli sessions status --json\nst-cli sessions push --tool zcode --limit 5 --full\nst-cli sessions watch --once --force --verbose" },
    CmdDoc { name: "hook", group: "会话", group_en: "Sessions",
        brief: "宿主钩子内部入口（stdin JSON 进）",
        brief_en: "Internal host lifecycle hook entrypoint",
        detail: "【用途】宿主（zcode/codex 等）钩子事件的处理入口，由 setup 接线后自动调用。\n【参数】--event SessionStart|UserPromptSubmit|Stop（必填，缺省直接报用法）；--tool 宿主名（Stop 归档用，默认 zcode）。\n【语义定义】stdin 收宿主 JSON（上限 1MB）；钩子态总开关 ST_HOOK_SILENT——本进程任何失败静默退出 0（记忆系统故障绝不阻塞编码）；SessionStart 注入简报+规则栈、UserPromptSubmit 按中英触发词召回（kind=all）、Stop 归档会话；远端形态经 /mcp 工具面（本机扫描+上传）；stdout 恒干净，非空才输出 additionalContext JSON（上限 6000 字）。\n【注意】一般不手动调用；若本机已安装或常驻运行覆盖同 tool 的 `sessions watch`，Stop 会自动避让跳过上传（由 watch 统一做全量增量切片），设 ST_HOOK_STOP_FORCE=1 可强制上传；排障可配 ST_HOOK_LOCAL=1 强制走本机路径。",
        detail_en: "[Purpose] Internal lifecycle hook entrypoint invoked by host runners configured via `setup`.\n[Args] --event SessionStart|UserPromptSubmit|Stop (required); --tool <host> (default zcode).\n[Semantics] Reads host JSON from stdin (1MB cap). Under ST_HOOK_SILENT, any failure exits 0 so memory issues never block coding.\n[Notes] Stop automatically yields when `sessions watch` covers the same tool (override with ST_HOOK_STOP_FORCE=1).",
        example: "st-cli hook --event Stop --tool zcode（宿主自动调用形态）",
        example_en: "st-cli hook --event Stop --tool zcode (invoked automatically by host)" },
    // ── 队列与任务 ──
    CmdDoc { name: "queue", group: "队列与任务", group_en: "Queue & Jobs",
        brief: "后台任务队列：查看/入队/取消/统计",
        brief_en: "Background job queue: list/add/cancel/stats",
        detail: "【用途】内核后台任务队列的操作面。\n【参数】list；add <kind>（可带旗标参数）；cancel <任务id>（数字）；stats。\n【语义定义】add 的 args 白名单：review_auto 可加 --backlog（忽略宽限期清积压）与 --dry-run（只出预演清单零写入）；wiki_roll 可加 --dry-run（只出陈旧度选型报告零重生）；entities_rebuild 可加 --report（只出机器名分布报告零写入）；chunks_dedup 可加 --dry-run（缺省即干跑，只出清洗报告零写入）/ --execute（真删，须先有新鲜冷备份否则拒绝执行）/ --vacuum（随 --execute 物理回收空间），其余 kind 服务端拒绝 args；cancel 支持 -1 这类负数短参；run 子命令已由内核原生队列替代；写子命令 ok:false 报错退出。任务队列是内核主机运维面（MCP queue_add/queue_jobs 等身份面整面拒），远程薄客户端形态预检拦截（退出码 2），请在本机内核形态使用。\n【注意】任务状态图符：⏳排队/▶️运行/✅完成/❌失败/🛑killed/🚫取消。\n【测试】连测试内核须设 ST_CLI_BASE（如 http://127.0.0.1:8432）；ST_KERNEL_PORT 无效；默认直连生产",
        detail_en: "[Purpose] Manage the kernel background job queue.\n[Args] list; add <kind> [--backlog] [--dry-run] [--report] [--execute] [--vacuum]; cancel <job_id>; stats.\n[Semantics] Host-only (/api/queue*); blocked in remote thin-client mode.\n[Notes] Status icons: ⏳queued / ▶️running / ✅done / ❌failed / 🛑killed / 🚫cancelled.\n[Testing] Set ST_CLI_BASE for test kernels; ST_KERNEL_PORT does not redirect st-cli.",
        example: "st-cli queue list\nst-cli queue add review_auto --backlog\nst-cli queue cancel 12",
        example_en: "st-cli queue list\nst-cli queue add review_auto --backlog\nst-cli queue cancel 12" },
    // ── 接入与运维 ──
    CmdDoc { name: "setup", group: "接入与运维", group_en: "Setup & Ops",
        brief: "宿主一键接线（MCP+钩子+指令）",
        brief_en: "One-command host wiring (MCP + hooks + rules)",
        detail: "【用途】AI 宿主一键接线：MCP 工具 + 三事件钩子 + AGENTS.md 指令注入三件套。\n【参数】--tool zcode|codex|claude_code|cursor|gemini_cli|openclaw|all|none（默认 all）；--server URL（默认当前 base 解析链，远程客户端形态自动指向远端）；--token T（默认凭据链：--token > env/auth.json/镜像/client.json > tokens.json 兜底）；--agents PATH（覆盖 zcode 的 AGENTS.md 位置）。\n【语义定义】幂等注入与迁移：托管区块/钩子组重复执行不叠加、旧形态自动迁移；只动 shutong 自己的条目，写前备份 .bak-shutong；远程形态持久化 client.json（裸钩子命令干净环境可解析）；--tool none 仅持久化不接线；完成后宿主须重启加载 MCP 与钩子。\n【注意】codex 首次接线须在 Codex 内跑一次 /hooks 审核信任新钩子。",
        detail_en: "[Purpose] Wire AI hosts with MCP tools, 3-event lifecycle hooks, and managed instruction blocks.\n[Args] --tool zcode|codex|claude_code|cursor|gemini_cli|openclaw|opencode|windsurf|antigravity|all|none (default all); --profile core|full; --lang en|zh-CN; --server URL; --token T; --agents PATH.\n[Semantics] Idempotent injection & migration; creates .bak-shutong backups before writing; persists client.json in remote mode.\n[Notes] Restart the host after setup to load MCP & hooks.",
        example: "st-cli setup --tool zcode\nst-cli setup --tool all --server https://host.example.com:8431",
        example_en: "st-cli setup --tool zcode\nst-cli setup --tool all --server https://host.example.com:8431" },
    CmdDoc { name: "token", group: "接入与运维", group_en: "Setup & Ops",
        brief: "内核访问令牌签发与列表（本机）",
        brief_en: "Issue & list kernel access tokens (local)",
        detail: "【用途】内核访问令牌（st_ 前缀）的签发与查看；doctor-keychain 只读诊断钥匙串污染。\n【参数】add <用户名> [--admin|--viewer] [--spaces sp_a,default]；list；doctor-keychain。\n【语义定义】直读写本机 tokens.json（flock 互斥+原子替换+0600，v2 信封/平铺双形态兼容）；角色缺省 member；--spaces 逗号分隔空间列表，未声明时 admin=全空间、其余角色仅 default；远程薄客户端形态直接报错（本机令牌对远端内核无效，须在主机执行）；doctor-keychain 只读列出钥匙串 shutong.* 条目并标记疑似测试假值（k_/FAKE 前缀或长度<30），不写不删——清理须 owner 逐条人工确认。\n【注意】令牌真值能进钥匙串则文件只留 kc: 引用；签发后令牌只显示一次；隔离验证请先 source scripts/blackbox_env.sh 隔离环境。",
        detail_en: "[Purpose] Issue and list local kernel access tokens (`st_` prefix), or diagnose keychain entries.\n[Args] add <user> [--admin|--viewer] [--spaces sp_a,default]; list; doctor-keychain.\n[Semantics] Host-only; reads/writes tokens.json with flock + atomic rename + 0600.\n[Notes] Secret is shown once on creation; isolate black-box tests with `source scripts/blackbox_env.sh`.",
        example: "st-cli token add alice --admin\nst-cli token list\nst-cli token doctor-keychain",
        example_en: "st-cli token add alice --admin\nst-cli token list\nst-cli token doctor-keychain" },
    CmdDoc { name: "connect", group: "接入与运维", group_en: "Setup & Ops",
        brief: "远程薄客户端接入（写 client.json）",
        brief_en: "Connect remote thin client (writes client.json)",
        detail: "【用途】把本机接入远程书童主机：兑换/验证身份后写 ~/.shutong/client.json（0600），之后 st-cli/st-mcp/setup 全链路自动指向远端。\n【参数】<配对链接|服务器URL>（位置 0，必填）；--key 身份key（直连 URL 必给，配对链接免）；--space 空间（默认取 whoami 首空间）；--repin（显式重钉角色）。\n【语义定义】配对链接（?pair= 或 /api/v2/remote_pair/redeem?token= 形态）一次性兑换；whoami 验证身份（user/role/spaces）；角色钉住纵深防御：同 base 的服务端声明抬升（角色升高或空间集扩张）拒绝更新，--repin 才放行。\n【注意】双凭据池：机器 cli_token 走 /mcp 通道（setup 接线/doctor 体检），tokens.json 身份 key 走 /remote-api 面（本命令 --key）——不可互替；反代 SSO 域名 /remote-api 会被 302 登录页拦截（connect 会明确提示），CLI 接入改用 setup.sh（bash setup.sh host.example.com）。记忆只记录在主机端，本机模型自带；接好后跑 setup 写宿主 MCP 配置。",
        detail_en: "[Purpose] Connect this machine to a remote Shutong host and write ~/.shutong/client.json (0600).\n[Args] <pair-url|server-url> (pos 0, required); --key <identity-key>; --space <space>; --repin.\n[Semantics] Redeems one-time pairing links or verifies identity via /remote-api/v1/whoami; refuses role/space escalation unless `--repin` is passed.\n[Notes] Uses two credential pools: machine cli_token (/mcp) and identity key (/remote-api). Behind SSO proxies, use setup.sh.",
        example: "st-cli connect \"https://host.example.com/?pair=example\"",
        example_en: "st-cli connect \"https://host.example.com/?pair=example\"" },
    CmdDoc { name: "doctor", group: "接入与运维", group_en: "Setup & Ops",
        brief: "环境体检（本机/远程双形态）",
        brief_en: "Environment health check (local & remote)",
        detail: "【用途】链路健康体检。\n【参数】无参数。\n【语义定义】本机形态：GET /api/doctor 检查项 + 关键锁持有者探测（端点缺失软跳过）；远程薄客户端形态：远端可达/身份、MCP 工具面 /mcp（tools/list）、只读工具实调 kg_stats；反代 SSO 域名形态的身份探测降级为提示（CLI 通道不依赖它）；不健康退出码 1。\n【注意】远程体检不依赖 /remote-api 网页登录态。",
        detail_en: "[Purpose] Run end-to-end health checks.\n[Args] None.\n[Semantics] Local: GET /api/doctor + lock probes. Remote: reachability/whoami, /mcp tools/list, and live `kg_stats` call. Exits 1 if unhealthy.\n[Notes] Remote checks do not depend on /remote-api web login state.",
        example: "st-cli doctor",
        example_en: "st-cli doctor" },
    CmdDoc { name: "verify", group: "接入与运维", group_en: "Setup & Ops",
        brief: "主张核查（整段/句级管线，verdict 门）",
        brief_en: "Verify claims against memory (verdict gate)",
        detail: "【用途】发前核查：把结论文本对照记忆库核查是否被支撑。\n【参数】<结论文本>（位置 0，无 --file 时的整段核查）；--file <报告路径>（整篇报告句级核查）；--llm（句级 LLM 判定）；--json（原始 JSON 输出）。\n【语义定义】双通道：本机形态 POST /api/claims_check、远程薄客户端形态经 /mcp claims_check 工具（同端点代理，text/sentences/llm 同形，句级响应形状一致）；无 --file 走整段核查；--file 读全文后 sentences=true 句级管线（拆句→混合召回→裁定），汇总 OK/SUPERSEDED/CONTESTED/UNSUPPORTED；verdict 门：仅 pass 放行，block/缺 verdict（错误形态或旧内核）一律退出码 2，可被编排方捕获。\n【注意】文件为空直接报错；--file 与位置参数二选一，给 --file 优先。",
        detail_en: "[Purpose] Verify claims or a report against stored memories.\n[Args] <text> (pos 0); --file <report_path> (sentence-level pipeline); --llm; --json.\n[Semantics] Dual-channel: POST /api/claims_check or /mcp `claims_check`. Exits 2 unless verdict is `pass`.\n[Notes] Empty files fail immediately; `--file` takes precedence over positional text.",
        example: "st-cli verify \"api-gateway 限流阈值不可低于上游连接池上限\"\nst-cli verify --file report.md --llm",
        example_en: "st-cli verify \"api-gateway rate limit must not be below upstream pool size\"\nst-cli verify --file report.md --llm" },
    CmdDoc { name: "serve", group: "接入与运维", group_en: "Setup & Ops",
        brief: "已退役占位：内核即全服务",
        brief_en: "Retired placeholder: kernel serves all",
        detail: "【用途】历史命令占位，已退役。\n【参数】无参数，执行即报错退出。\n【语义定义】内核即全服务：App 启动即得 8431 端口；远程 MCP 走 /mcp 域名通道，无需独立 serve。\n【注意】保留命令名只为给老脚本明确报错指引。",
        detail_en: "[Purpose] Retired legacy command placeholder.\n[Args] None (always exits with error).\n[Semantics] Kernel serves port 8431 directly; remote MCP uses /mcp.\n[Notes] Kept only to give legacy scripts a clear migration error.",
        example: "st-cli serve（恒报错：见退役提示）",
        example_en: "st-cli serve (always exits with retirement notice)" },
    CmdDoc { name: "upgrade", group: "接入与运维", group_en: "Setup & Ops",
        brief: "本机升级、冷快照还原点与双回滚",
        brief_en: "Host upgrade, restore points & rollback",
        detail: "【用途】本机运维升级生命周期管理：版本一致性查看、通道检查、零副作用预检、原子升级与自动/手动双回滚。\n【参数】status [--json]；check [--channel stable|beta] [--feed <url-or-file>] [--json]；preflight --from-dir <dir> [--allow-downgrade] [--json]；apply --from-dir <dir> [--allow-downgrade] [--channel stable|beta] [--json]；list [--json]；rollback <id> [--mode bin-only|bin-and-data] [--yes] [--force] [--json]；prune [--keep 3] [--dry-run] [--json]。\n【语义定义】仅限本机主机形态使用（远程薄客户端预检拦截）；退出码 0=成功，2=预检拦截，10=失败已自动回滚，20=需人工介入。\n【注意】bin-and-data 手动回退必须传 --yes，且执行前会自动创建 pre-rollback 保护快照。",
        detail_en: "[Purpose] Manage host upgrade lifecycle: status, channel check, preflight, atomic apply, and rollback.\n[Args] status [--json]; check [--channel stable|beta] [--feed <url-or-file>] [--json]; preflight --from-dir <dir> [--allow-downgrade] [--json]; apply --from-dir <dir> [--allow-downgrade] [--channel stable|beta] [--json]; list [--json]; rollback <id> [--mode bin-only|bin-and-data] [--yes] [--force] [--json]; prune [--keep 3] [--dry-run] [--json].\n[Semantics] Host-only; exit codes: 0=ok, 2=preflight blocked, 10=rolled back, 20=needs intervention.\n[Notes] `bin-and-data` rollback requires `--yes` and creates a pre-rollback snapshot.",
        example: "st-cli upgrade status --json\nst-cli upgrade preflight --from-dir ./target/release\nst-cli upgrade list",
        example_en: "st-cli upgrade status --json\nst-cli upgrade preflight --from-dir ./target/release\nst-cli upgrade list" },
    CmdDoc { name: "skill", group: "接入与运维", group_en: "Setup & Ops",
        brief: "技能列表/新增/删除/同步 AGENTS.md",
        brief_en: "Skills: list/add/drop/discover/sync AGENTS.md",
        detail: "【用途】团队技能的增删查与同步到宿主指令文件。\n【参数】list；add <技能名> --file <正文文件>（正文非空校验）；drop <名|id>（按名自动解析 id）；sync [--agents PATH]。\n【语义定义】list 走 GET /api/skill_list（含启用态图符）；add/drop 写命令 ok:false 报错退出；sync 把启用技能写成 AGENTS.md 托管区块（SHUTONG:SKILLS 标记幂等替换），缺省宿主按 ST_HOME/cwd 推导 + openclaw 约定路径，--agents 显式指定。技能面属运维域（sync 写内核主机侧宿主文件，主机路径语义跨机不成立），远程薄客户端形态预检拦截（退出码 2），请在本机内核形态使用。\n【注意】sync 单宿主写失败会逐条列出原因。\n【测试】连测试内核须设 ST_CLI_BASE（如 http://127.0.0.1:8432）；ST_KERNEL_PORT 无效；默认直连生产",
        detail_en: "[Purpose] Manage team skills and sync them to host instruction files.\n[Args] list; add <name> --file <path>; drop <name|id>; discover [--enqueue]; sync [--agents PATH].\n[Semantics] Host-only; blocked in remote thin-client mode.\n[Notes] `sync` reports per-host write failures.\n[Testing] Set ST_CLI_BASE for test kernels; ST_KERNEL_PORT does not redirect st-cli.",
        example: "st-cli skill list\nst-cli skill add 评审七步法 --file ./skill.md",
        example_en: "st-cli skill list\nst-cli skill add review-checklist --file ./skill.md" },
    CmdDoc { name: "export", group: "接入与运维", group_en: "Setup & Ops",
        brief: "记忆/语料/会话 JSONL 导出",
        brief_en: "Export memories/corpus/sessions as JSONL",
        detail: "【用途】把库内数据导出为 JSONL 归档。\n【参数】--out 目录（默认 ./shutong-export）；--type 类型（默认 all）；--zip（布尔，未生效仅告警）。\n【语义定义】POST /api/export（out+types）；导出文件写在内核主机磁盘（--out 为主机路径），远程薄客户端形态预检拦截（客户端机器取不到产物，跨机落盘语义不成立，退出码 2），请在本机内核形态使用；--zip 打包留 Python exporter，本次仅 JSONL。\n【注意】与 wiki-export（Wiki 页导出）是两个命令。\n【测试】连测试内核须设 ST_CLI_BASE（如 http://127.0.0.1:8432）；ST_KERNEL_PORT 无效；默认直连生产",
        detail_en: "[Purpose] Export database records as JSONL archives.\n[Args] --out <dir> (default ./shutong-export); --type <types> (default all); --capsule <space>.\n[Semantics] Host-only POST /api/export; writes to kernel host disk; blocked in remote mode.\n[Notes] Distinct from `wiki-export`.\n[Testing] Set ST_CLI_BASE for test kernels; ST_KERNEL_PORT does not redirect st-cli.",
        example: "st-cli export --out ./export-2026-10",
        example_en: "st-cli export --out ./export-2026-10" },
    CmdDoc { name: "ingest", group: "接入与运维", group_en: "Setup & Ops",
        brief: "摄取语料目录入库（缺省 inbox）",
        brief_en: "Ingest corpus directory into knowledge store",
        detail: "【用途】把语料目录整批摄取入库（分块+嵌入）。\n【参数】--dir 路径（不传则由内核用缺省 inbox 目录，收口到数据根兄弟 corpus/inbox）。\n【语义定义】POST /api/ingest；--dir 与缺省 inbox 均按内核主机磁盘解析，远程薄客户端形态预检拦截（内核机路径运维，ingest_corpus 工具在身份面整面拒，退出码 2），请在本机内核形态使用；返回 files/chunks/failed 真实统计；目录不存在等错误 ok:false 报错退出。\n【注意】摄取后语料进检索面（chunks），与记忆（remember）是两条通道。\n【测试】连测试内核须设 ST_CLI_BASE（如 http://127.0.0.1:8432）；ST_KERNEL_PORT 无效；默认直连生产",
        detail_en: "[Purpose] Ingest a corpus directory (chunk + embed) into the knowledge store.\n[Args] --dir <path> (defaults to kernel inbox directory).\n[Semantics] Host-only POST /api/ingest; blocked in remote mode; exits 2 on ok:false.\n[Notes] Ingested corpus goes to chunks, separate from `remember`.\n[Testing] Set ST_CLI_BASE for test kernels; ST_KERNEL_PORT does not redirect st-cli.",
        example: "st-cli ingest --dir ./corpus/inbox",
        example_en: "st-cli ingest --dir ./corpus/inbox" },
    CmdDoc { name: "eval", group: "接入与运维", group_en: "Setup & Ops",
        brief: "评测集跑分（longmemeval 别名）",
        brief_en: "Run retrieval evaluation suite",
        detail: "【用途】对冻结评测题集跑检索回归（eval 引擎）。\n【参数】--set 50 使用内嵌题集（默认），--set 150 使用 ST_EVAL_FILE 指定的 JSONL 或通用示例；--search-kind <chunk|memory|all> 覆盖检索车道（也可在题集 JSONL 每行写 search_kind）。--file 用于 --trend 的趋势文件。\n【语义定义】本地评测执行器，产趋势 jsonl；检索执行直打 /api/search（评测引擎不走 MCP 通道），远程薄客户端形态预检拦截（退出码 2）；别名 longmemeval 等价。\n【注意】开发回归用，接入方日常用不到。",
        detail_en: "[Purpose] Run retrieval regression benchmarks against frozen eval sets.\n[Args] --set 50|150; --search-kind chunk|memory|all; --file <trend.jsonl>.\n[Semantics] Host-only local eval runner (alias: longmemeval); blocked in remote mode.\n[Notes] Developer regression tool.",
        example: "ST_EVAL_FILE=$HOME/evalset.jsonl st-cli eval --set 150",
        example_en: "ST_EVAL_FILE=$HOME/evalset.jsonl st-cli eval --set 150" },
    CmdDoc { name: "entities", group: "接入与运维", group_en: "Setup & Ops",
        brief: "实体详情/合并/删除（预演-执行两段式）",
        brief_en: "Entity details, merge, and delete (two-step)",
        detail: "【用途】知识图谱实体的详情查看与治理（合并/删除）。\n【参数】<name>（位置 0，必填）；--merge T（合并到目标实体，预演）；--merge T --execute（执行合并）；--delete（删除预览牵连）；--delete --apply（真删）。\n【语义定义】无旗标 GET /api/entity_detail（名称/关联数/关联 top 20）；--merge 预演走 /api/entity_merge_preview、--execute 走 /api/entity_merge_apply；--delete 走 /api/v2/entities/delete（apply 缺省 false 只预览）；预演后输出确认执行命令。无对应 MCP 工具面（entity_search/related_entities 是别的端点），远程薄客户端形态预检拦截（退出码 2），请在本机内核形态使用。\n【注意】合并/删除都是先预演后执行，防误操作。\n【测试】连测试内核须设 ST_CLI_BASE（如 http://127.0.0.1:8432）；ST_KERNEL_PORT 无效；默认直连生产",
        detail_en: "[Purpose] Inspect, merge, or delete knowledge graph entities.\n[Args] <name> (pos 0, required); --merge <target> [--execute]; --delete [--apply].\n[Semantics] Host-only; merge and delete default to dry-run preview before applying.\n[Notes] Always preview before `--execute` or `--apply`.\n[Testing] Set ST_CLI_BASE for test kernels; ST_KERNEL_PORT does not redirect st-cli.",
        example: "st-cli entities api-gateway\nst-cli entities 旧实体名 --merge 新实体名 --execute",
        example_en: "st-cli entities api-gateway\nst-cli entities old-entity --merge new-entity --execute" },
];

/// 全量 help 渲染（纯函数）——六域分组 name+brief 对齐排版，尾部详情指引
fn render_help_all_for(locale: Locale) -> String {
    let mut out = match locale {
        Locale::Zh => String::from("书童 st-cli（Rust 薄壳 → 内核 :8431，ST_CLI_BASE 可覆盖）\n\n"),
        Locale::En => String::from("Shutong st-cli (Rust thin CLI -> kernel :8431, override via ST_CLI_BASE)\n\n"),
    };
    let groups = match locale {
        Locale::Zh => GROUPS,
        Locale::En => GROUPS_EN,
    };
    for (idx, g) in groups.iter().enumerate() {
        let g_zh = GROUPS[idx];
        let entries: Vec<&CmdDoc> = COMMANDS.iter().filter(|c| c.group == g_zh).collect();
        let w = entries.iter().map(|c| c.name.len()).max().unwrap_or(0);
        out.push_str(&format!("── {g} ──\n"));
        for c in &entries {
            let brief = match locale {
                Locale::Zh => c.brief,
                Locale::En => c.brief_en,
            };
            out.push_str(&format!("  {:<w$}  {}\n", c.name, brief, w = w));
        }
        out.push('\n');
    }
    match locale {
        Locale::Zh => out.push_str("详情：st-cli help <命令>（如 st-cli help doc-new）\n"),
        Locale::En => out.push_str("Details: st-cli help <command> (e.g. st-cli help doc-new)\n"),
    }
    out
}

fn render_help_all() -> String {
    render_help_all_for(i18n::locale())
}

/// 单命令 help 渲染（纯函数）——brief+detail+example；未知名列出全部命令
fn render_help_one_for(name: &str, locale: Locale) -> String {
    let Some(c) = COMMANDS.iter().find(|c| c.name == name) else {
        let names: Vec<&str> = COMMANDS.iter().map(|c| c.name).collect();
        return match locale {
            Locale::Zh => format!(
                "未知命令: {name}——可用命令（{} 个）：{}\n详情：st-cli help <命令>（如 st-cli help doc-new）\n",
                COMMANDS.len(), names.join(" ")
            ),
            Locale::En => format!(
                "Unknown command: {name} — available commands ({}): {}\nDetails: st-cli help <command> (e.g. st-cli help doc-new)\n",
                COMMANDS.len(), names.join(" ")
            ),
        };
    };
    match locale {
        Locale::Zh => {
            let ex = c.example.lines().map(|l| format!("  {l}")).collect::<Vec<_>>().join("\n");
            format!("st-cli {} —— {}\n域：{}\n\n{}\n\n示例:\n{}\n", c.name, c.brief, c.group, c.detail, ex)
        }
        Locale::En => {
            let ex = c.example_en.lines().map(|l| format!("  {l}")).collect::<Vec<_>>().join("\n");
            format!("st-cli {} — {}\nGroup: {}\n\n{}\n\nExamples:\n{}\n", c.name, c.brief_en, c.group_en, c.detail_en, ex)
        }
    }
}

fn render_help_one(name: &str) -> String {
    render_help_one_for(name, i18n::locale())
}

/// Extract `--lang <val>` or `--lang=<val>` from argv (last occurrence wins),
/// stripping leading `--lang` tokens before the subcommand while keeping trailing
/// subcommand `--lang` flags intact for subcommands that inspect `a.opt("lang")`.
fn extract_cli_lang(argv: &[String]) -> (Option<String>, Vec<String>) {
    let mut lang: Option<String> = None;
    let mut out = Vec::with_capacity(argv.len());
    let mut seen_non_lang = false;
    let mut i = 0;
    while i < argv.len() {
        let arg = &argv[i];
        if let Some(val) = arg.strip_prefix("--lang=") {
            lang = Some(val.to_string());
            if seen_non_lang {
                out.push(arg.clone());
            }
            i += 1;
        } else if arg == "--lang" {
            let next_val = argv.get(i + 1).filter(|v| !v.starts_with("--"));
            if let Some(val) = next_val {
                lang = Some(val.clone());
                if seen_non_lang {
                    out.push(arg.clone());
                    out.push(val.clone());
                }
                i += 2;
            } else {
                if seen_non_lang {
                    out.push(arg.clone());
                }
                i += 1;
            }
        } else {
            seen_non_lang = true;
            out.push(arg.clone());
            i += 1;
        }
    }
    (lang, out)
}

fn main() {
    let raw_argv: Vec<String> = std::env::args().skip(1).collect();
    let (cli_lang, argv) = extract_cli_lang(&raw_argv);
    i18n::set_cli_lang(cli_lang.as_deref());
    if argv.len() == 1 && matches!(argv[0].as_str(), "--version" | "-V") {
        println!("st-cli {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    // help/-h 出现在任意位置都打帮助退出——此前仅识别首参，`setup --help`
    // 会落入 dispatch 真跑 setup（远程 PC 观测表明；想看帮助却执行全宿主接线，危险形态）。
    // help 升级为带参命令——`st-cli help <命令>` 出该命令四段式详情，
    // 无参/`st-cli help --help` 出六域分组全量（渲染唯一事实源=COMMANDS 注册表）。
    if argv.iter().any(|a| a == "--help" || a == "-h") {
        println!("{}", render_help_all());
        return;
    }
    if argv.is_empty() {
        println!("{}", render_help_all());
        return;
    }
    let cmd = argv[0].as_str();
    let a = parse(&argv[1..]);
    // 未知 flag 运行时告警（B10 插曲根因修复）——dispatch 前对收到的每个 flag 名
    // 查 KNOWN_FLAGS 注册表，未命中 stderr 一行警告。【警告不 die】：exit code 语义
    // 与既有解析行为保持一致（--help/-h 在 parse 前已早退，不受影响）。
    for w in unknown_flag_warnings(&a.flag_names()) {
        eprintln!("{w}");
    }
    // 远程薄客户端形态判定（client.rs canonical 判据：base 非回环即远端）——
    // 记忆管理族命令远端经 /mcp 工具面（网关白名单+身份 key 收口），本机直打 /api 零变化
    let remote = remote_client_mode();

    match cmd {
        "help" => {
            let name = a.pos(0);
            if name.is_empty() { println!("{}", render_help_all()); }
            else { println!("{}", render_help_one(name)); }
        }
        "search" => {
            let q = a.pos(0);
            if q.is_empty() {
                die(t(
                    "Usage: st-cli search <query> [-n N] [--mode hybrid] [--capsule <db>] [--kind all|memory|chunk|entity] [--json] [--rerank] [--timing] [--trim]",
                    "用法: st-cli search <query> [-n N] [--mode hybrid] [--capsule <db>] [--kind all|memory|chunk|entity] [--json] [--rerank 深重排] [--timing] [--trim 瘦身]",
                ));
            }
            let n: i64 = a.opt("n").and_then(|v| v.parse().ok()).unwrap_or(5);
            if let Some(cap_path) = a.opt("capsule") {
                let kind = a.opt("kind").unwrap_or("all");
                let v = shutong_session::search_capsule_db(std::path::Path::new(cap_path), &q, n.max(1) as usize, kind)
                    .unwrap_or_else(|e| die(&if is_zh() {
                        format!("离线胶囊检索失败: {e}")
                    } else {
                        format!("Offline capsule search failed: {e}")
                    }));
                if a.flag("json") { println!("{}", pretty(&v)); return; }
                let arr = v["results"].as_array().cloned().unwrap_or_default();
                if arr.is_empty() { println!("{}", t("(No results)", "（无结果）")); return; }
                for (i, r) in arr.iter().enumerate() {
                    let score = r["score"].as_f64().unwrap_or(0.0);
                    let kind_lbl = r["kind"].as_str().unwrap_or("");
                    let title = r["title"].as_str().or_else(|| r["file"].as_str()).or_else(|| r["name"].as_str()).unwrap_or("");
                    println!("[{}] {:.2} [{}] {}", i + 1, score, kind_lbl, title);
                    println!("    {}", snip(r["text"].as_str().unwrap_or(""), 200));
                }
                return;
            }
            let mode = a.opt("mode").unwrap_or("hybrid");
            // T0.1：--timing 取五段耗时（embed/load/scan/rerank/fuse）；响应为 {ok,results,timing}
            // rerank 发 deep_rerank（handler 真名，api_native 只读 deep_rerank——
            // 旧发 "rerank" 是死旗标，内核侧恒 false）
            // 远程薄客户端经 /mcp search_work_memory 工具（同端点代理，参数 schema
            // 同名同型：query/top_n 数值/mode/deep_rerank/timing/trim；kind 是工具面参数
            // CLI 旗标面未暴露故不发送，缺省 chunk 与本地同语义）；本机形态零变化
            let v = post_or_mcp(remote, "search_work_memory", "/api/search",
                search_request_body(&q, n, mode,
                    a.flag("rerank"), a.flag("timing"), a.flag("trim")));
            // 内核降级返回 200+{error,...}（如模型未安装）——原直接 as_array
            // 渲染成「（无结果）」exit 0，走查实测模型缺失场景全静默
            if let Some(e) = kernel_error_note(&v) {
                die(&if is_zh() {
                    format!("检索失败: {e}")
                } else {
                    format!("Search failed: {e}")
                });
            }
            if a.flag("json") { println!("{}", pretty(&v)); return; }
            if a.flag("timing") {
                let tm = &v["timing"];
                if is_zh() {
                    println!("⏱ 嵌入 {}ms · 载入 {}ms · 扫描 {}ms · 重排 {}ms · 融合 {}ms · 总计 {}ms",
                        tm["embed_ms"].as_f64().unwrap_or(0.0), tm["load_ms"].as_f64().unwrap_or(0.0),
                        tm["scan_ms"].as_f64().unwrap_or(0.0), tm["rerank_ms"].as_f64().unwrap_or(0.0),
                        tm["fuse_ms"].as_f64().unwrap_or(0.0), tm["total_ms"].as_f64().unwrap_or(0.0));
                } else {
                    println!("⏱ embed {}ms · load {}ms · scan {}ms · rerank {}ms · fuse {}ms · total {}ms",
                        tm["embed_ms"].as_f64().unwrap_or(0.0), tm["load_ms"].as_f64().unwrap_or(0.0),
                        tm["scan_ms"].as_f64().unwrap_or(0.0), tm["rerank_ms"].as_f64().unwrap_or(0.0),
                        tm["fuse_ms"].as_f64().unwrap_or(0.0), tm["total_ms"].as_f64().unwrap_or(0.0));
                }
            }
            let arr = v["results"].as_array().cloned().or_else(|| v.as_array().cloned()).unwrap_or_default();
            if arr.is_empty() { println!("{}", t("(No results)", "（无结果）")); return; }
            for (i, r) in arr.iter().enumerate() {
                let score = r["rrf"].as_f64().or_else(|| r["score"].as_f64()).unwrap_or(0.0);
                println!("[{}] {:.4} {} ({}|{})", i + 1, score,
                    r["file"].as_str().unwrap_or(""), r["type"].as_str().unwrap_or(""), r["date"].as_str().unwrap_or(""));
                let sec = r["section"].as_str().unwrap_or("");
                if !sec.is_empty() { println!("     § {sec}"); }
                println!("    {}", snip(r["text"].as_str().unwrap_or(""), 200));
            }
        }

        "remember" => {
            let content = a.pos(0);
            if content.is_empty() {
                die(t(
                    "Usage: st-cli remember <content> [--title t] [--type fact] [--importance 0.5]",
                    "用法: st-cli remember <content> [--title t] [--type fact] [--importance 0.5]",
                ));
            }
            let mtype = a.opt("type").unwrap_or("fact");
            // 补 context——setup 注入的 AGENTS.md 分类指南与内核认知映射都含
            // 第 7 类，内核 remember_api 不校验类型直透传，CLI 单方面拒收与文档口径不符
            const TYPES: &[&str] = &["fact", "decision", "lesson", "preference", "plan", "procedure", "context"];
            if !TYPES.contains(&mtype) {
                die(&if is_zh() {
                    format!("--type 须为 {}", TYPES.join("/"))
                } else {
                    format!("--type must be one of {}", TYPES.join("/"))
                });
            }
            let importance: f64 = a.opt("importance").and_then(|v| v.parse().ok()).unwrap_or(0.5);
            if a.opt("labels").is_some() || a.opt("source-ref").is_some() || a.opt("on-dup").is_some() {
                eprintln!(
                    "{}",
                    t(
                        "⚠️ /api/remember does not support labels/source-ref/on-dup yet; ignored",
                        "⚠️ 内核 /api/remember 暂不支持 labels/source-ref/on-dup，已忽略（复杂写入走 Python）",
                    )
                );
            }
            // 远程薄客户端经 /mcp remember 工具（CLI 参数 snake_case 直映射：
            // event-date→event_date、--importance→importance 数值；type/importance
            // 缺省语义与本地一致——CLI 补齐 fact/0.5 后同形透传）；本机形态零变化
            let v = post_or_mcp(remote, "remember", "/api/remember",
                json!({"content": content, "title": a.opt("title").unwrap_or(""),
                    "type": mtype, "importance": importance,
                    "event_date": a.opt("event-date").unwrap_or("")}));
            println!("{}", pretty(&v));
            if v.get("ok").and_then(|x| x.as_bool()) == Some(false) { exit(2); }
        }

        "wiki-export" => {
            let format = a.opt("format").unwrap_or("obsidian");
            if !["obsidian", "okf"].contains(&format) {
                die(t("--format must be obsidian or okf", "--format 须为 obsidian/okf"));
            }
            // 导出文件落内核主机磁盘（data/exports，export 同性质）——远程预检拦截
            //（替代网关裸 404），本机形态零变化
            if let Some(m) = remote_unavailable_note("wiki-export", remote) { die(&m); }
            let v = post("/api/v2/export/wiki", json!({"format": format}));
            println!("{}", pretty(&v));
            if v.get("ok").and_then(|x| x.as_bool()) == Some(false) { exit(2); }
        }

        "recall" => {
            let q = a.pos(0);
            if q.is_empty() {
                die(t("Usage: st-cli recall <query> [-n N]", "用法: st-cli recall <query> [-n N]"));
            }
            let n = a.opt("n").and_then(|v| v.parse().ok()).unwrap_or(5);
            // 远端经 recall_with_evidence 工具（同端点 GET /api/recall_evidence 代理，
            // 响应同形状——下方既有 error 检查对远端传输/端点错误形态同样生效）
            let v = get_or_mcp(remote, "recall_with_evidence",
                json!({"query": q, "top_n": n}),
                "/api/recall_evidence", &[("query", q.into()), ("top_n", n.to_string())]);
            if v.get("error").is_some() {
                die(&format!("{}", v["error"].as_str().unwrap_or(t("recall failed", "recall 失败"))));
            }
            let arr = v.as_array().cloned().unwrap_or_default();
            if arr.is_empty() { println!("{}", t("(No results)", "（无结果）")); return; }
            for r in &arr {
                println!("{}  {}", r["id"].as_str().unwrap_or(""), r["title"].as_str().unwrap_or(""));
                println!("    {}", snip(r["snippet"].as_str().unwrap_or(""), 160));
                let ev = r["evidence"].as_array().map(|e| e.len()).unwrap_or(0);
                if ev > 0 {
                    if is_zh() { println!("    证据块 ×{ev}"); }
                    else { println!("    evidence chunks x{ev}"); }
                }
            }
        }

        "briefing" => {
            let days = a.opt("days").unwrap_or("7");
            // 远端经 get_briefing 工具（GET /api/briefing 同机代理）；days 透传——
            // 分发层 GET 参数裸序列化不做 schema 裁剪，端点语义 days 暂未生效，远端
            // 查询串与本地逐字节同形；该工具在身份面 SPACE_UNSUPPORTED，CLI /mcp
            // 通道恒走机器 cli_token（root 轨）不受影响
            let v = get_or_mcp(remote, "get_briefing", json!({"days": days}),
                "/api/briefing", &[("days", days.into())]);
            println!("{}", v["briefing"].as_str().map(|s| s.to_string()).unwrap_or_else(|| pretty(&v)));
        }

        "graph" => {
            let q = a.pos(0);
            if q.is_empty() {
                die(t("Usage: st-cli graph <query> [-n N]", "用法: st-cli graph <query> [-n N]"));
            }
            let n = a.opt("n").and_then(|v| v.parse().ok()).unwrap_or(3);
            // 远端经 graph_search 工具（同端点代理，query/top_n 数值同形）；
            // 该工具身份面 SPACE_UNSUPPORTED，机器 cli_token（root 轨）可用
            let v = post_or_mcp(remote, "graph_search", "/api/graph_search", json!({"query": q, "top_n": n}));
            // 快照缺失/模型缺失等降级错误不再被吞成「（无结果）」
            if let Some(e) = kernel_error_note(&v) {
                die(&if is_zh() {
                    format!("图谱检索失败: {e}")
                } else {
                    format!("Graph search failed: {e}")
                });
            }
            let arr = v.as_array().cloned().unwrap_or_default();
            if arr.is_empty() { println!("{}", t("(No results)", "（无结果）")); return; }
            println!(
                "{}",
                t(
                    "(Graph-assisted search: supporting corpus chunks for matched entities)",
                    "（图谱辅助检索：实体命中后取支撑语料块）",
                )
            );
            for (i, r) in arr.iter().enumerate() {
                println!("[{}] {} ({})", i + 1, r["file"].as_str().unwrap_or(""), r["date"].as_str().unwrap_or(""));
                println!("    {}", snip(r["text"].as_str().unwrap_or(""), 160));
            }
        }

        "wiki" => match a.pos(0) {
            "list" => {
                // 远端经 wiki_list 工具（GET /api/wiki_list 同机代理，无参）
                let v = get_or_mcp(remote, "wiki_list", json!({}), "/api/wiki_list", &[]);
                let arr = v.as_array().cloned().unwrap_or_default();
                if arr.is_empty() { println!("{}", t("(No wiki pages yet)", "（尚无 Wiki 页）")); return; }
                for w in &arr {
                    println!("{}  ({}KB)", w["entity"].as_str().unwrap_or(""), w["size"].as_u64().unwrap_or(0) / 1024);
                }
            }
            "read" => {
                let e = a.pos(1);
                if e.is_empty() {
                    die(t("Usage: st-cli wiki read <entity>", "用法: st-cli wiki read <实体>"));
                }
                // 远端经 wiki_read 工具（POST /api/wiki_read 同机代理，entity 同形；
                // 未命中 found:false+hint 形状一致，wiki_read_out 渲染共用）
                let v = post_or_mcp(remote, "wiki_read", "/api/wiki_read", json!({"entity": e}));
                // 未命中 found:false 打 hint（原打印空行 exit 0，内核 hint 被丢弃）
                println!("{}", wiki_read_out(&v, &e));
            }
            "gen" => {
                let e = a.pos(1);
                if e.is_empty() {
                    die(t("Usage: st-cli wiki gen <entity> [--force]", "用法: st-cli wiki gen <实体> [--force]"));
                }
                // 远端经 wiki_gen 工具（POST /api/wiki_gen 同机代理，entity/force
                // 同名同形；已存在页 cached/force 判定在内核端点，响应形状一致）；
                // 本机形态零变化
                post_checked_or_mcp(remote, "wiki_gen", "/api/wiki_gen",
                    json!({"entity": e, "force": a.flag("force")}));
            }
            "batch" => {
                // 批量候选端点 /api/wiki_top_entities 无 MCP 工具面——远程预检拦截
                //（分支级：主路径 list/read/gen 已切，forget --restore 先例同款）
                if let Some(m) = remote_unavailable_note("wiki batch", remote) { die(&m); }
                let n = a.opt("n").and_then(|v| v.parse().ok()).unwrap_or(15);
                let v = get("/api/wiki_top_entities", &[("n", n.to_string())]);
                let tops = v.as_array().cloned().unwrap_or_default();
                if tops.is_empty() { println!("{}", t("(No candidate entities)", "（无候选实体）")); return; }
                let (mut done, mut fail) = (0, 0);
                for ent in &tops {
                    let name = ent["name"].as_str().unwrap_or("");
                    let r = post("/api/wiki_gen", json!({"entity": name, "force": a.flag("force")}));
                    if r.get("error").is_some() {
                        println!("[skip] {name}: {}", r["error"].as_str().unwrap_or("?")); fail += 1;
                    } else {
                        let cnt = ent["count"].as_i64().unwrap_or(0);
                        if is_zh() { println!("[ok] {name}（语料提及{cnt}次）"); }
                        else { println!("[ok] {name} (mentioned {cnt} times)"); }
                        done += 1;
                    }
                }
                if is_zh() { println!("\n批量生成完成：{done} 成功 / {fail} 跳过"); }
                else { println!("\nBatch generation complete: {done} succeeded / {fail} skipped"); }
            }
            "topics" => {
                // CLI 渲染器在 commands.rs（wiki_topics_cmd，此处红线外文件）——
                // 远程形态预检拦截并指路 MCP 工具面 wiki_topics（宿主 MCP 客户端可直用）；
                // 本机形态零变化
                if let Some(m) = remote_unavailable_note("wiki topics", remote) { die(&m); }
                wiki_topics_cmd(&a);
            }

            other => die(&if is_zh() {
                format!("未知 wiki 子命令: {other}（list/read/gen/batch/topics）")
            } else {
                format!("Unknown wiki subcommand: {other} (expected list/read/gen/batch/topics)")
            }),
        },

        "skill" => {
            // 技能面=运维域（skill_report 历史遗留面、add/drop 写 skills 表、sync 写
            // 内核主机侧宿主 AGENTS.md——主机路径语义跨机不成立）——远程预检拦截
            if let Some(m) = remote_unavailable_note("skill", remote) { die(&m); }
            match a.pos(0) {
            "list" => {
                let v = get("/api/skill_list", &[]);
                let arr = v.as_array().cloned().unwrap_or_default();
                if arr.is_empty() { println!("{}", t("(No skills)", "（无技能）")); return; }
                for s in &arr {
                    let on = commands::skill_is_enabled(s);
                    println!("{}  {} {}", s["id"].as_str().unwrap_or(""), if on { "✅" } else { "⛔" }, s["name"].as_str().unwrap_or(""));
                }
            }
            "discover" => {
                if a.flag("enqueue") {
                    let v = post("/api/skill_discover", json!({}));
                    if let Some(e) = kernel_error_note(&v) {
                        die(&if is_zh() {
                            format!("技能发现入队失败: {e}")
                        } else {
                            format!("Skill discovery enqueue failed: {e}")
                        });
                    }
                    println!("{}", pretty(&v));
                    if v["enqueued"].as_u64().unwrap_or(0) > 0 {
                        println!(
                            "{}",
                            t(
                                "Hint: list with `st-cli pending` and accept with `st-cli pending --accept <id>`",
                                "提示：用 st-cli pending 列队，st-cli pending resolve <id> --accept 转正",
                            )
                        );
                    }
                } else {
                    let v = get("/api/skill_discover", &[]);
                    if let Some(e) = kernel_error_note(&v) {
                        die(&if is_zh() {
                            format!("技能发现失败: {e}")
                        } else {
                            format!("Skill discovery failed: {e}")
                        });
                    }
                    println!("{}", pretty(&v));
                }
            }
            "add" => {
                let name = a.pos(1);
                let file = a.opt("file").unwrap_or("");
                if name.is_empty() || file.is_empty() {
                    die(t(
                        "Usage: st-cli skill add <name> --file <markdown-file>",
                        "用法: st-cli skill add <技能名> --file <正文文件>",
                    ));
                }
                let body = std::fs::read_to_string(file).unwrap_or_else(|e| die(&if is_zh() {
                    format!("读文件失败 {file}: {e}")
                } else {
                    format!("Failed to read {file}: {e}")
                }));
                if body.trim().is_empty() {
                    die(t("Skill body is empty", "技能正文为空"));
                }
                post_checked("/api/skill_add", json!({"name": name, "body": body}));
            }
            "drop" => {
                let key = a.pos(1);
                if key.is_empty() {
                    die(t("Usage: st-cli skill drop <name|id>", "用法: st-cli skill drop <名|id>"));
                }
                // 内核按 id 删除：先按名解析
                let list = get("/api/skill_list", &[]);
                let id = list.as_array().and_then(|arr| arr.iter()
                    .find(|s| s["name"].as_str() == Some(key) || s["id"].as_str() == Some(key))
                    .and_then(|s| s["id"].as_str().map(|s| s.to_string())))
                    .unwrap_or_else(|| key.to_string());
                post_checked("/api/skill_drop", json!({"id": id}));
            }
            "sync" => skill_sync_cmd(&a),

            other => die(&if is_zh() {
                format!("未知 skill 子命令: {other}（add/list/drop/sync/discover）")
            } else {
                format!("Unknown skill subcommand: {other} (expected add/list/drop/sync/discover)")
            }),
            }
        }

        "improve" => {
            let id = a.opt("id").unwrap_or_else(|| die(t(
                "Usage: st-cli improve --id <id> [--rating 1|-1] [--feedback text]",
                "用法: st-cli improve --id X [--rating 1|-1] [--feedback t]",
            )));
            let rating: i64 = a.opt("rating").and_then(|v| v.parse().ok()).unwrap_or(0);
            // 远端经 improve_memory 工具（id/rating/feedback 直映射）
            post_checked_or_mcp(remote, "improve_memory", "/api/improve",
                json!({"id": id, "rating": rating, "feedback": a.opt("feedback").unwrap_or("")}));
        }

        "forget" => {
            if let Some(id) = a.opt("restore") {
                // 归档恢复无 MCP 工具面——远程预检拦截（替代网关裸 404）
                if let Some(m) = remote_unavailable_note("forget --restore", remote) { die(&m); }
                // 归档恢复（重嵌入保持可检索）
                post_checked("/api/v2/memories/restore", json!({"id": id}));
                return;
            }
            if a.flag("archived") {
                // 归档清单无 MCP 工具面——远程预检拦截（替代网关裸 404）
                if let Some(m) = remote_unavailable_note("forget --archived", remote) { die(&m); }
                println!("{}", pretty(&get("/api/v2/memories/archive", &[])));
                return;
            }
            let execute = a.flag("execute");
            // 远端经 forget_stale_memories 工具（dry_run/execute 直映射）
            let v = post_or_mcp(remote, "forget_stale_memories", "/api/forget",
                json!({"dry_run": !execute, "execute": execute}));
            if !execute {
                if is_zh() {
                    println!("清理计划: {}", pretty(&v));
                    println!("\n执行: st-cli forget --execute");
                } else {
                    println!("Cleanup plan: {}", pretty(&v));
                    println!("\nApply: st-cli forget --execute");
                }
            } else {
                println!("{}", pretty(&v));
            }
        }

        "flags" => {
            // 内核业务失败返回 200+{ok:false,error}——原实现无条件打印成功，
            // 对不存在的 flag id 也输出「✅ 已解决」（与 remember 同口径补检）
            if let Some(id) = a.opt("resolve") {
                // 远端经 resolve_flag 工具（id/action 直映射）
                let v = post_or_mcp(remote, "resolve_flag", "/api/flag_resolve",
                    json!({"id": id, "action": "resolved"}));
                if v["ok"].as_bool() == Some(false) {
                    let err = v["error"].as_str().unwrap_or(t("unknown", "未知"));
                    die(&if is_zh() { format!("解决失败: {err}") } else { format!("Resolve failed: {err}") });
                }
                if is_zh() { println!("✅ 已解决 {id}"); } else { println!("✅ Resolved {id}"); }
                return;
            }
            if let Some(id) = a.opt("ignore") {
                let v = post_or_mcp(remote, "resolve_flag", "/api/flag_resolve",
                    json!({"id": id, "action": "ignored"}));
                if v["ok"].as_bool() == Some(false) {
                    let err = v["error"].as_str().unwrap_or(t("unknown", "未知"));
                    die(&if is_zh() { format!("忽略失败: {err}") } else { format!("Ignore failed: {err}") });
                }
                if is_zh() { println!("🗄️ 已忽略 {id}"); } else { println!("🗄️ Ignored {id}"); }
                return;
            }
            // 远端经 list_flags 工具；端点 error 形态不再吞成「（队列为空）」
            // （守卫仅 remote 臂新增，本地保持原有行为；传输失败已在 mcp_call_cli die）
            let v = get_or_mcp(remote, "list_flags", json!({}), "/api/flags", &[]);
            if remote {
                if let Some(e) = kernel_error_note(&v) {
                    die(&if is_zh() { format!("flags 拉取失败: {e}") } else { format!("Failed to fetch flags: {e}") });
                }
            }
            let arr = v.as_array().cloned().unwrap_or_default();
            if arr.is_empty() { println!("{}", t("(Queue empty)", "（队列为空）")); return; }
            for f in &arr {
                println!("{}  [{}]  {}", f["id"].as_str().unwrap_or(""),
                    f["kind"].as_str().unwrap_or(""), snip(f["reason"].as_str().unwrap_or(""), 60));
            }
            println!("\nst-cli flags --resolve <id> | --ignore <id>");
        }

        "pending" => {
            if let Some(id) = a.opt("accept") {
                // 远端经 resolve_pending_memory 工具（id/accept 直映射）
                post_checked_or_mcp(remote, "resolve_pending_memory", "/api/pending_resolve",
                    json!({"id": id, "accept": true})); return;
            }
            if let Some(id) = a.opt("reject") {
                post_checked_or_mcp(remote, "resolve_pending_memory", "/api/pending_resolve",
                    json!({"id": id, "accept": false})); return;
            }
            // 远端经 list_pending_memories 工具；error 形态守卫同 flags（仅 remote 臂）
            let v = get_or_mcp(remote, "list_pending_memories", json!({}), "/api/pending", &[]);
            if remote {
                if let Some(e) = kernel_error_note(&v) {
                    die(&if is_zh() { format!("pending 拉取失败: {e}") } else { format!("Failed to fetch pending queue: {e}") });
                }
            }
            let arr = v.as_array().cloned().unwrap_or_default();
            if arr.is_empty() { println!("{}", t("(Queue empty)", "（队列为空）")); return; }
            for i in &arr {
                println!("{}  [{}] {}", i["id"].as_str().unwrap_or(""),
                    i["type"].as_str().unwrap_or(""), snip(i["title"].as_str().unwrap_or(""), 40));
            }
            println!("\nst-cli pending --accept <id> | --reject <id>");
        }

        "sessions" => match a.pos(0) {
            "scan" => {
                let tool = a.opt("tool").unwrap_or("all");
                let limit_str = a.opt("limit").unwrap_or("10");
                let limit: usize = limit_str.parse().unwrap_or(10).clamp(1, 200);
                let local = a.flag("local");
                let arr = if local {
                    let home = std::env::var("HOME").unwrap_or_default();
                    session_scan::scan_tool_sessions(&home, tool, limit)
                } else {
                    // 远端经 scan_sessions 工具（GET /api/session_scan 同机代理，tool/limit 同名透传）
                    let v = get_or_mcp(remote, "scan_sessions",
                        json!({"tool": tool, "limit": limit_str}),
                        "/api/session_scan", &[("tool", tool.into()), ("limit", limit_str.into())]);
                    v.as_array().cloned().unwrap_or_default()
                };
                if arr.is_empty() { println!("{}", t("(No session files found)", "（未找到会话文件）")); return; }
                for s in &arr {
                    let sid = s["session_id"].as_str().unwrap_or("");
                    let cwd = s["cwd"].as_str().unwrap_or("");
                    let title = s["title"].as_str().unwrap_or("");
                    let mut extra = String::new();
                    if !sid.is_empty() { extra.push_str(&format!(" sid={sid}")); }
                    if !title.is_empty() { extra.push_str(&format!(" title={title:?}")); }
                    if !cwd.is_empty() { extra.push_str(&format!(" cwd={cwd}")); }
                    println!("  [{}] {} ({}KB{})", s["tool"].as_str().unwrap_or(""),
                        s["file"].as_str().unwrap_or(""), s["size"].as_u64().unwrap_or(0) / 1024, extra);
                }
                let has_sqlite = arr.iter().any(|s| s["file"].as_str().unwrap_or("").starts_with("sqlite://"));
                if local {
                    if is_zh() { println!("\n推送到书童: st-cli sessions push --tool {tool} --limit {limit}"); }
                    else { println!("\nPush to Shutong: st-cli sessions push --tool {tool} --limit {limit}"); }
                } else if has_sqlite {
                    println!(
                        "{}",
                        t(
                            "\nNote: sqlite:// entries are local SQLite sessions on the kernel host; run `st-cli sessions push` or `watch` on that host (or use `--local` to scan this machine)",
                            "\n说明: sqlite:// 为内核主机本地 SQLite 会话，请在该主机执行 `st-cli sessions push` 或 `watch`（或用 `--local` 扫本机）",
                        )
                    );
                } else if is_zh() {
                    println!("\n导入: st-cli sessions import --file <路径> --tool {tool}");
                } else {
                    println!("\nImport: st-cli sessions import --file <path> --tool {tool}");
                }
            }
            "import" => {
                // import_session 工具面虽在，但 --file 路径按内核主机磁盘解析——
                // 客户端机器上的会话文件跨机不可达，形似 1:1 语义不成立，预检拦截+指路
                if let Some(m) = remote_unavailable_note("sessions import", remote) { die(&m); }
                let file = a.opt("file").unwrap_or_else(|| die(t(
                    "Usage: st-cli sessions import --file <path> [--tool zcode|antigravity|gemini_cli|codex|cursor|cindy|claude_code|openclaw]",
                    "用法: st-cli sessions import --file <路径> [--tool zcode|antigravity|gemini_cli|codex|cursor|cindy|claude_code|openclaw]",
                )));
                let tool = a.opt("tool").unwrap_or("zcode");
                post_checked("/api/session_import", json!({"file": file, "tool": tool}));
            }
            "push" => {
                let full = a.flag("full");
                let space = a.opt("space").map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
                let items: Vec<LocalSessionTarget> = if let Some(fp) = a.opt("file") {
                    let p = std::path::PathBuf::from(fp);
                    let valid_sqlite = session_scan::parse_sqlite_uri(fp)
                        .map(|(db, _)| std::path::Path::new(db).is_file())
                        .unwrap_or(false);
                    if !p.is_file() && !valid_sqlite {
                        die(&if is_zh() {
                            format!("本机会话文件不存在: {fp}")
                        } else {
                            format!("Local session file not found: {fp}")
                        });
                    }
                    let tool = a.opt("tool").unwrap_or_else(|| infer_tool_from_path(&p)).to_string();
                    let home = std::env::var("HOME").unwrap_or_default();
                    let sid = session_scan::session_id_for_path(&tool, &p);
                    let cwd = session_scan::extract_session_cwd(&tool, &p).unwrap_or_default();
                    let title = session_scan::extract_session_title_for_path(&home, &tool, &p).unwrap_or_default();
                    vec![LocalSessionTarget { tool, path: p, sid, cwd, title }]
                } else {
                    let tool = a.opt("tool").unwrap_or("all");
                    let limit: usize = a.opt("limit").and_then(|v| v.parse().ok()).unwrap_or(5).clamp(1, 50);
                    let home = std::env::var("HOME").unwrap_or_default();
                    session_scan::scan_tool_sessions(&home, tool, limit)
                        .into_iter()
                        .filter_map(|e| {
                            let t = e["tool"].as_str()?.to_string();
                            let f = e["file"].as_str()?;
                            let path = std::path::PathBuf::from(f);
                            let raw_sid = e["session_id"].as_str().unwrap_or("").trim();
                            let sid = if raw_sid.is_empty() {
                                session_scan::session_id_for_path(&t, &path)
                            } else {
                                raw_sid.to_string()
                            };
                            let cwd = e["cwd"].as_str().unwrap_or("").trim().to_string();
                            let title = e["title"].as_str().unwrap_or("").trim().to_string();
                            Some(LocalSessionTarget { tool: t, path, sid, cwd, title })
                        })
                        .collect()
                };
                if items.is_empty() {
                    println!(
                        "{}",
                        t(
                            "(No local session files found to push)",
                            "（本机未扫描到可推送会话文件）",
                        )
                    );
                    return;
                }
                let use_full = full || a.opt("file").is_some();
                let mut pushed = 0usize;
                let mut total_chunks = 0usize;
                for LocalSessionTarget { tool, path, sid, cwd, title } in items {
                    let msgs = if use_full {
                        session_scan::parse_session_all_by_tool(&tool, &path)
                    } else {
                        session_scan::parse_session_by_tool(&tool, &path)
                    };
                    let batches = session_scan::split_session_batches(&msgs, 50);
                    if batches.is_empty() {
                        if is_zh() { println!("  跳过 [{tool}] {sid}（消息不足 3 条）"); }
                        else { println!("  Skipped [{tool}] {sid} (fewer than 3 messages)"); }
                        continue;
                    }
                    if batches.len() > MAX_BATCHES_PER_SESSION {
                        if is_zh() {
                            eprintln!(
                                "  ⚠ [{tool}] {sid}: 会话共 {} 批，超过内核单会话上限 {} 批（{} 条），已截断尾部",
                                batches.len(),
                                MAX_BATCHES_PER_SESSION,
                                MAX_BATCHES_PER_SESSION * 50
                            );
                        } else {
                            eprintln!(
                                "  ⚠ [{tool}] {sid}: {} batches exceed kernel cap of {} batches ({} msgs); tail truncated",
                                batches.len(),
                                MAX_BATCHES_PER_SESSION,
                                MAX_BATCHES_PER_SESSION * 50
                            );
                        }
                    }
                    let capped_len = batches.len().min(MAX_BATCHES_PER_SESSION);
                    let mut item_chunks = 0usize;
                    let mut last_file = String::new();
                    for (idx, batch) in batches.into_iter().take(MAX_BATCHES_PER_SESSION).enumerate() {
                        let part_sid = batch_part_sid(&sid, idx);
                        let mut md = json!({"session_id": part_sid, "source": "cli-push", "remote": remote});
                        if !cwd.is_empty() { md["cwd"] = json!(cwd); }
                        if !title.is_empty() { md["title"] = json!(title); }
                        let mut payload = json!({"tool": tool, "messages": batch, "metadata": md});
                        if !cwd.is_empty() { payload["cwd"] = json!(cwd); }
                        if let Some(sp) = &space { payload["space"] = json!(sp); }
                        let r = post_or_mcp(remote, "upload_session", "/api/session_upload", payload);
                        if r.get("ok").and_then(|x| x.as_bool()) == Some(false) {
                            let err = r["error"].as_str().unwrap_or(t("unknown error", "未知错误"));
                            die(&if is_zh() {
                                format!("推送失败 [{tool}] {part_sid}: {err}")
                            } else {
                                format!("Push failed [{tool}] {part_sid}: {err}")
                            });
                        }
                        last_file = r["file"].as_str().unwrap_or("").to_string();
                        item_chunks += r["chunks"].as_u64().unwrap_or(0) as usize;
                    }
                    pushed += 1;
                    total_chunks += item_chunks;
                    println!("  ✓ [{tool}] {sid} -> {last_file} ({} msgs, {} batches, {item_chunks} chunks)",
                        msgs.len(), capped_len);
                }
                if is_zh() { println!("完成：推送 {pushed} 个会话，新增 {total_chunks} 块"); }
                else { println!("Done: pushed {pushed} session(s), added {total_chunks} chunk(s)"); }
            }
            "search" => {
                let query = a.pos.get(1..).map(|s| s.join(" ")).unwrap_or_default();
                let query = query.trim().to_string();
                if query.is_empty() {
                    die(t(
                        "Usage: st-cli sessions search <query> [--tool ...] [--space ...] [--scope all|conversation|user] [--since 7d|YYYY-MM-DD] [--sort relevance|newest] [--limit N] [--cursor C] [--fresh] [--json]",
                        "用法: st-cli sessions search <关键词> [--tool ...] [--space ...] [--scope all|conversation|user] [--since 7d|YYYY-MM-DD] [--sort relevance|newest] [--limit N] [--cursor C] [--fresh] [--json]",
                    ));
                }
                let mut params: Vec<(&str, String)> = vec![("q", query.clone())];
                let mut tool_args = json!({"q": query});
                for key in ["tool", "space", "scope", "since", "sort", "cursor"] {
                    if let Some(val) = a.opt(key).filter(|s| !s.is_empty()) {
                        params.push((key, val.to_string()));
                        tool_args[key] = json!(val);
                    }
                }
                if let Some(lm) = a.opt("limit").and_then(|v| v.parse::<i64>().ok()) {
                    params.push(("limit", lm.to_string()));
                    tool_args["limit"] = json!(lm);
                }
                if a.flag("fresh") {
                    params.push(("fresh", "1".to_string()));
                    tool_args["fresh"] = json!(true);
                }
                let v = sessions_get_or_mcp(remote, "search_sessions", tool_args, "/api/v2/sessions/search", &params);
                if a.flag("json") {
                    println!("{}", pretty(&v));
                    return;
                }
                let items = v["items"].as_array().cloned().unwrap_or_default();
                let total_s = v["total_sessions"].as_u64().unwrap_or(0);
                let total_m = v["total_matches"].as_u64().unwrap_or(0);
                if v["indexing"]["phase"].as_str() == Some("backfilling") {
                    let done = v["indexing"]["indexed_parts"].as_u64().unwrap_or(0);
                    let all_p = v["indexing"]["total_parts"].as_u64().unwrap_or(0);
                    if is_zh() {
                        eprintln!("ℹ️  历史会话索引后台补齐中（{done}/{all_p} 分片已就绪），结果将随补齐逐步完整");
                    } else {
                        eprintln!("ℹ️  Historical session index backfilling in background ({done}/{all_p} parts ready)");
                    }
                }
                if items.is_empty() {
                    println!("{}", t("(No matching sessions)", "（未命中相关会话）"));
                    return;
                }
                if is_zh() { println!("命中 {total_s} 个会话（共 {total_m} 条匹配消息）："); }
                else { println!("Matched {total_s} session(s) ({total_m} matching messages):"); }
                for it in &items {
                    let sk = it["session_key"].as_str().unwrap_or("");
                    let tool = it["tool"].as_str().unwrap_or("");
                    let sp = it["space"].as_str().unwrap_or("default");
                    let date = it["latest_date"].as_str().unwrap_or("");
                    let title = it["title"].as_str().unwrap_or("");
                    let mc = it["match_count"].as_u64().unwrap_or(0);
                    if is_zh() {
                        println!("  [{tool}] ({sp}) {title}  [{sk} · {date} · {mc} 处命中]");
                    } else {
                        println!("  [{tool}] ({sp}) {title}  [{sk} · {date} · {mc} hits]");
                    }
                    if let Some(hits) = it["hits"].as_array() {
                        for h in hits.iter().take(2) {
                            let role = h["role"].as_str().unwrap_or("user");
                            let idx = h["file_index"].as_i64().unwrap_or(0);
                            let snippet: String = h["highlights"]
                                .as_array()
                                .map(|segs| {
                                    segs.iter()
                                        .filter_map(|s| s["text"].as_str())
                                        .collect::<Vec<_>>()
                                        .join("")
                                })
                                .unwrap_or_default()
                                .replace('\n', " ");
                            println!("      #{idx} [{role}]: {snippet}");
                        }
                    }
                }
                if let Some(nc) = v["next_cursor"].as_str() {
                    if is_zh() { println!("\n下一页: --cursor {nc}"); }
                    else { println!("\nNext page: --cursor {nc}"); }
                }
            }
            "status" => {
                let mut params: Vec<(&str, String)> = vec![];
                let mut tool_args = json!({"status": true});
                if let Some(sp) = a.opt("space").filter(|s| !s.is_empty()) {
                    params.push(("space", sp.to_string()));
                    tool_args["space"] = json!(sp);
                }
                let v = sessions_get_or_mcp(remote, "search_sessions", tool_args, "/api/v2/sessions/status", &params);
                if a.flag("json") {
                    println!("{}", pretty(&v));
                    return;
                }
                let total_p = v["total_parts"].as_u64().unwrap_or(0);
                let idx_p = v["indexed_parts"].as_u64().unwrap_or(0);
                let pend_p = v["pending_backfill_parts"].as_u64().unwrap_or(0);
                let msgs = v["total_messages"].as_u64().unwrap_or(0);
                let phase = v["phase"].as_str().unwrap_or("ready");
                if is_zh() {
                    println!("会话全文索引状态 [{phase}]: {idx_p}/{total_p} 分片已建索，待回填 {pend_p} 分片，共 {msgs} 条消息");
                } else {
                    println!("Session FTS status [{phase}]: {idx_p}/{total_p} parts indexed, {pend_p} pending backfill, {msgs} messages");
                }
            }
            "watch" => {
                let sub = a.pos(1);
                let default_interval = if sub == "install" { 120 } else { 60 };
                let opts = WatchOptions {
                    tool: a.opt("tool").unwrap_or("all").to_string(),
                    interval_secs: a
                        .opt("interval")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(default_interval),
                    quiet_secs: a.opt("quiet").and_then(|v| v.parse().ok()).unwrap_or(180),
                    max_age_days: a
                        .opt("max-age-days")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(7),
                    limit: a.opt("limit").and_then(|v| v.parse().ok()).unwrap_or(50),
                    space: a
                        .opt("space")
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty()),
                    once: a.flag("once"),
                    dry_run: a.flag("dry-run"),
                    verbose: a.flag("verbose"),
                    force: a.flag("force"),
                    ..Default::default()
                };
                match sub {
                    "" => watch_cmd(opts),
                    "install" => watch_install_cmd(opts),
                    "uninstall" => watch_uninstall_cmd(),
                    "status" => watch_status_cmd(a.flag("json")),
                    other => die(&if is_zh() {
                        format!("未知 sessions watch 子命令: {other}（支持 install | uninstall | status）")
                    } else {
                        format!("Unknown sessions watch subcommand: {other} (expected install | uninstall | status)")
                    }),
                }
            }
            "export" | "rename" | "delete" => {
                let require_key = |usage: &str| -> &str {
                    let pos_key = a.pos(1).trim();
                    if pos_key.is_empty() {
                        a.opt("key").unwrap_or_else(|| die(usage))
                    } else {
                        pos_key
                    }
                };
                match a.pos(0) {
                    "export" => {
                        let key = require_key(t(
                            "Usage: st-cli sessions export <session_key> [--format handoff|md|json] [--redact] [--recent N] [--out <path>] [--json]",
                            "用法: st-cli sessions export <session_key> [--format handoff|md|json] [--redact] [--recent N] [--out <路径>] [--json]",
                        ));
                        let fmt = a.opt("format").unwrap_or("handoff");
                        let redact = a.flag("redact");
                        let recent = a
                            .opt("recent")
                            .and_then(|v| v.parse::<usize>().ok())
                            .unwrap_or(12)
                            .clamp(1, 40);
                        let mut params = vec![
                            ("key", key.to_string()),
                            ("format", fmt.to_string()),
                            ("redact", if redact { "1" } else { "0" }.to_string()),
                            ("recent", recent.to_string()),
                        ];
                        let mut tool_args = json!({
                            "export_key": key,
                            "format": fmt,
                            "redact": redact,
                            "recent": recent,
                        });
                        if let Some(sp) = a.opt("space").filter(|s| !s.is_empty()) {
                            params.push(("space", sp.to_string()));
                            tool_args["space"] = json!(sp);
                        }
                        let v = sessions_get_or_mcp(remote, "search_sessions", tool_args, "/api/v2/sessions/export", &params);
                        if a.flag("json") {
                            println!("{}", pretty(&v));
                            return;
                        }
                        let text = v["content"].as_str().unwrap_or("");
                        if let Some(out_path) = a.opt("out") {
                            std::fs::write(out_path, text)
                                .unwrap_or_else(|e| die(&if is_zh() {
                                    format!("写入导出文件失败: {e}")
                                } else {
                                    format!("Failed to write export file: {e}")
                                }));
                            if is_zh() {
                                println!(
                                    "✅ 已导出会话 [{key}] ({fmt}{}) -> {out_path}",
                                    if redact { " · 已脱敏" } else { "" }
                                );
                            } else {
                                println!(
                                    "✅ Exported session [{key}] ({fmt}{}) -> {out_path}",
                                    if redact { " · redacted" } else { "" }
                                );
                            }
                        } else {
                            println!("{text}");
                        }
                    }
                    "rename" => {
                        if let Some(m) = remote_unavailable_note("sessions rename", remote) { die(&m); }
                        let key = require_key(t(
                            "Usage: st-cli sessions rename <session_key> --title <new-title> (pass empty string to reset)",
                            "用法: st-cli sessions rename <session_key> --title <新标题>（传空串恢复自动标题）",
                        ));
                        let title = a.opt("title").unwrap_or_else(|| die(t(
                            "Usage: st-cli sessions rename <session_key> --title <new-title>",
                            "用法: st-cli sessions rename <session_key> --title <新标题>",
                        )));
                        post_checked("/api/v2/sessions/rename", json!({"key": key, "title": title}));
                    }
                    "delete" => {
                        if let Some(m) = remote_unavailable_note("sessions delete", remote) { die(&m); }
                        let key = require_key(t(
                            "Usage: st-cli sessions delete <session_key> [--execute]",
                            "用法: st-cli sessions delete <session_key> [--execute]",
                        ));
                        if !a.flag("execute") {
                            if is_zh() {
                                println!("⚠️  安全预览：未传 --execute，未删除任何数据。\n若确认删除会话 [{key}]（将清理 inbox .md 原文件、chunks、会话索引与 FTS5；保留已提炼 L1 记忆），请执行：\n  st-cli sessions delete {key} --execute");
                            } else {
                                println!("⚠️  Safety preview: --execute not passed; nothing deleted.\nTo delete session [{key}] (removes inbox .md, chunks, session index & FTS5; preserves L1 memories), run:\n  st-cli sessions delete {key} --execute");
                            }
                            return;
                        }
                        post_checked("/api/v2/sessions/delete", json!({"key": key, "confirm": true}));
                    }
                    _ => unreachable!(),
                }
            }
            "sync-meta" => {
                if a.flag("export") {
                    let home = std::env::var("HOME").unwrap_or_default();
                    let out = session_scan::collect_local_session_meta(&home);
                    if let Some(out_file) = a.opt("out") {
                        std::fs::write(out_file, pretty(&out))
                            .unwrap_or_else(|e| die(&if is_zh() {
                                format!("写入 {out_file} 失败: {e}")
                            } else {
                                format!("Failed to write {out_file}: {e}")
                            }));
                        let titles_n = out["counts"]["titles"].as_u64().unwrap_or(0);
                        let del_n = out["counts"]["delete_keys"].as_u64().unwrap_or(0);
                        if is_zh() {
                            println!("已导出本机会话元数据 → {out_file}（原生标题 {titles_n} 条，待清理噪声 {del_n} 条）");
                        } else {
                            println!("Exported local session metadata -> {out_file} ({titles_n} titles, {del_n} noise keys)");
                        }
                    } else {
                        println!("{}", pretty(&out));
                    }
                    return;
                }
                if remote {
                    die(t(
                        "sessions sync-meta must run on the kernel host (run `st-cli sessions sync-meta --export --out meta.json` on the client and copy to host)",
                        "sessions sync-meta 需在内核本机执行（远程客户端请先运行 `st-cli sessions sync-meta --export --out meta.json` 导出元数据，再传至宿主执行）",
                    ));
                }
                let mut payload = if let Some(in_file) = a.opt("input") {
                    let raw = std::fs::read_to_string(in_file)
                        .unwrap_or_else(|e| die(&if is_zh() {
                            format!("读取 {in_file} 失败: {e}")
                        } else {
                            format!("Failed to read {in_file}: {e}")
                        }));
                    serde_json::from_str::<Value>(&raw)
                        .unwrap_or_else(|e| die(&if is_zh() {
                            format!("解析 {in_file} JSON 失败: {e}")
                        } else {
                            format!("Failed to parse {in_file} JSON: {e}")
                        }))
                } else {
                    let home = std::env::var("HOME").unwrap_or_default();
                    session_scan::collect_local_session_meta(&home)
                };
                payload["dry_run"] = json!(!a.flag("apply"));
                payload["cleanup_noise"] = json!(!a.flag("no-noise"));
                payload["cleanup_ghosts"] = json!(!a.flag("no-ghosts"));
                payload["retitle_dirty"] = json!(!a.flag("no-retitle"));
                post_checked("/api/v2/sessions/sync_meta", payload);
            }
            _ => die(t(
                "Usage: st-cli sessions scan [--local]|search|status|export|rename|delete|sync-meta|import|push|watch [install|uninstall|status]",
                "用法: st-cli sessions scan [--local]|search|status|export|rename|delete|sync-meta|import|push|watch [install|uninstall|status]",
            )),
        },

        "queue" => {
            // 任务队列=内核主机运维面（queue_add/queue_jobs 等在 MCP 身份面整面拒，
            // /api 队列端点亦非接入面）——远程预检拦截，替代网关裸 404
            if let Some(m) = remote_unavailable_note("queue", remote) { die(&m); }
            match a.pos(0) {
            "list" => {
                let v = get("/api/queue", &[]);
                let jobs = v["jobs"].as_array().cloned().unwrap_or_default();
                for j in &jobs {
                    let mark = match j["status"].as_str().unwrap_or("") {
                        "queued" => "⏳", "running" => "▶️", "done" => "✅",
                        "failed" => "❌", "killed" => "🛑", "cancelled" => "🚫", s => s,
                    };
                    println!("#{} {} {} [{}]", j["id"].as_i64().unwrap_or(0), mark,
                        j["kind"].as_str().unwrap_or(""), j["status"].as_str().unwrap_or(""));
                }
            }
            "add" => {
                let kind = a.pos(1);
                if kind.is_empty() {
                    die(t(
                        "Usage: st-cli queue add <kind> (allowed flags: review_auto --backlog/--dry-run; wiki_roll --dry-run; entities_rebuild --report; chunks_dedup --dry-run/--execute/--vacuum)",
                        "用法: st-cli queue add <kind>（旗标随 kind 白名单：review_auto --backlog/--dry-run；wiki_roll --dry-run；entities_rebuild --report；chunks_dedup --dry-run/--execute/--vacuum）",
                    ));
                }
                let mut body = json!({"kind": kind});
                let args: Vec<String> = ["backlog", "dry-run", "report", "execute", "vacuum"].iter()
                    .filter(|f| a.flag(f)).map(|f| format!("--{f}")).collect();
                if !args.is_empty() { body["args"] = json!(args); }
                post_checked("/api/queue/add", body);
            }
            "cancel" => {
                let id: i64 = a.pos(1).parse().unwrap_or_else(|_| die(t(
                    "Usage: st-cli queue cancel <job_id>",
                    "用法: st-cli queue cancel <任务id>",
                )));
                post_checked("/api/queue/cancel", json!({"id": id}));
            }
            "stats" => println!("{}", pretty(&get("/api/queue_status", &[]))),
            // 只有 run 是真未 Rust 化；笔误子命令（stats2 之类）误诊成
            // 「尚未 Rust 化」会误导排障方向
            "run" => py_only("queue run", t(
                "daemon replaced by kernel native queue",
                "run 守护进程已由内核原生队列替代",
            )),
            other => die(&if is_zh() {
                format!("未知 queue 子命令: {other}（支持 list/add/cancel/stats）")
            } else {
                format!("Unknown queue subcommand: {other} (expected list/add/cancel/stats)")
            }),
            }
        }

        "ingest" => {
            // corpus/inbox 批量摄取是内核机路径运维（ingest_corpus 在 MCP 身份面
            // 整面拒，--dir 亦按主机盘解析）——远程预检拦截
            if let Some(m) = remote_unavailable_note("ingest", remote) { die(&m); }
            let mut body = json!({});
            if let Some(d) = a.opt("dir") { body["dir"] = json!(d); }
            // R3-①（P1 假成功）：消费统计打印——旧实现裸 dump post_checked 原始 JSON；
            // 现在 ok:true 时人话汇总 files/chunks/failed，失败（ok:false，含目录不存在）
            // 沿 口径 die(2) 不吞成功码
            let v = post("/api/ingest", body);
            if v["ok"] == json!(true) {
                if is_zh() {
                    println!("摄取完成：新文件 {} 个，分块 {} 条，失败 {} 个",
                        v["files"], v["chunks"], v["failed"]);
                    if v["failed"].as_i64().unwrap_or(0) > 0 {
                        println!("（失败文件见 sources 面错误态；修复后可重跑摄取）");
                    }
                } else {
                    println!("Ingest complete: {} new file(s), {} chunk(s), {} failed",
                        v["files"], v["chunks"], v["failed"]);
                    if v["failed"].as_i64().unwrap_or(0) > 0 {
                        println!("(See failed files in sources status; fix and re-run ingest)");
                    }
                }
            } else {
                println!("{}", pretty(&v));
                match biz_fail_reason(&v) {
                    Some(e) => die(&if is_zh() {
                        format!("内核业务失败: {e}")
                    } else {
                        format!("Kernel business failure: {e}")
                    }),
                    None => die(t(
                        "Unexpected ingest response shape (missing `ok` field)",
                        "ingest 响应形态异常（无 ok 字段）",
                    )),
                }
            }
        }

        "crystal" => {
            if a.flag("run") {
                // 结晶管线入队端点（/api/v2/crystals/run）无 MCP 工具面——远程预检
                // 拦截（无参主路径已切 list_crystals，forget 分支先例同款）
                if let Some(m) = remote_unavailable_note("crystal --run", remote) { die(&m); }
                // 入队 kernel 原生结晶管线（crystal_native 消费）
                post_checked("/api/v2/crystals/run", json!({}));
                println!("{}", t(
                    "Progress: st-cli queue list | App Queue page",
                    "进度：st-cli queue list ｜ App 队列页",
                ));
                return;
            }
            // 远端经 list_crystals 工具（GET /api/crystals 同机代理，无参；该工具
            // 身份面 SPACE_UNSUPPORTED，机器 cli_token（root 轨）可用）
            let v = get_or_mcp(remote, "list_crystals", json!({}), "/api/crystals", &[]);
            let arr = v.as_array().cloned().unwrap_or_default();
            if arr.is_empty() { println!("{}", t("(No crystals)", "（无结晶）")); return; }
            for x in arr.iter().take(5) {
                println!("{}  {}", x["id"].as_str().unwrap_or(""), snip(x["content"].as_str().unwrap_or(""), 60));
            }
        }

        "verify" => {
            // 发前核查编排：--file 整篇报告句级核查；verdict=block 时退出码 2（可被编排方捕获）
            if let Some(f) = a.opt("file") {
                let text = std::fs::read_to_string(f)
                    .unwrap_or_else(|e| die(&if is_zh() {
                        format!("读不了 {f}: {e}")
                    } else {
                        format!("Cannot read {f}: {e}")
                    }));
                if text.trim().is_empty() { die(t("File is empty", "文件为空")); }
                // 远端经 claims_check 工具（POST /api/claims_check 同机代理，
                // text/sentences/llm 同形；句级响应形状一致，下方渲染与 verdict 门共用）
                let rep = post_or_mcp(remote, "claims_check", "/api/claims_check",
                    json!({"text": text, "sentences": true, "llm": a.flag("llm")}));
                if a.flag("json") {
                    println!("{}", pretty(&rep));
                } else {
                    for s in rep["sentences"].as_array().unwrap_or(&vec![]).iter() {
                        let v = s["verdict"].as_str().unwrap_or("?");
                        if is_zh() {
                            println!("句 {} [{}] {}", s["idx"], v, s["sentence"].as_str().unwrap_or(""));
                            println!("  判定: {}", s["reason"].as_str().unwrap_or(""));
                            for e in s["evidence"].as_array().unwrap_or(&vec![]).iter().take(2) {
                                println!("  证据: {} {} (claim={}, cos={:.2})",
                                    e["id"].as_str().unwrap_or(""), e["title"].as_str().unwrap_or(""),
                                    e["claim_status"].as_str().unwrap_or(""), e["cosine"].as_f64().unwrap_or(0.0));
                            }
                        } else {
                            println!("Sentence {} [{}] {}", s["idx"], v, s["sentence"].as_str().unwrap_or(""));
                            println!("  Reason: {}", s["reason"].as_str().unwrap_or(""));
                            for e in s["evidence"].as_array().unwrap_or(&vec![]).iter().take(2) {
                                println!("  Evidence: {} {} (claim={}, cos={:.2})",
                                    e["id"].as_str().unwrap_or(""), e["title"].as_str().unwrap_or(""),
                                    e["claim_status"].as_str().unwrap_or(""), e["cosine"].as_f64().unwrap_or(0.0));
                            }
                        }
                    }
                    let c = &rep["counts"];
                    if is_zh() {
                        println!("── 汇总：OK {}｜SUPERSEDED {}｜CONTESTED {}｜UNSUPPORTED {} → {}",
                            c["ok"], c["superseded"], c["contested"], c["unsupported"],
                            rep["verdict"].as_str().unwrap_or("?"));
                    } else {
                        println!("── Summary: OK {} | SUPERSEDED {} | CONTESTED {} | UNSUPPORTED {} -> {}",
                            c["ok"], c["superseded"], c["contested"], c["unsupported"],
                            rep["verdict"].as_str().unwrap_or("?"));
                    }
                }
                // 缺 verdict（错误形态/旧内核）与非 pass 一律按失败退出 2——
                // 旧实现仅认 "block"，其余形态静默放行
                if !verify_passed(&rep) { std::process::exit(2); }
            } else {
                let text = a.pos(0);
                if text.is_empty() {
                    die(t(
                        "Usage: st-cli verify <claim_text> | --file <report> [--json] [--llm]",
                        "用法: st-cli verify <结论文本> ｜ check-claims: --file <报告> [--json] [--llm]",
                    ));
                }
                // 远端经 claims_check 工具（同端点代理，text 同形）
                println!("{}", pretty(&post_or_mcp(remote, "claims_check", "/api/claims_check",
                    json!({"text": text}))));
            }
        }

        "extract" => {
            let tgt = a.pos(0);
            if tgt.is_empty() {
                die(t(
                    "Usage: st-cli extract <file-or-text>",
                    "用法: st-cli extract <文件路径或文本>",
                ));
            }
            // 文件读取发生在客户端本机（content 随体上行），跨机语义成立——
            // 远端经 extract_memories 工具（POST /api/extract_memories 同机代理，
            // content/doc_type 同形；doc_type 固定 design 与本地同语义）
            let content = std::fs::read_to_string(tgt).unwrap_or_else(|_| tgt.to_string());
            println!("{}", pretty(&post_or_mcp(remote, "extract_memories", "/api/extract_memories",
                json!({"content": content, "doc_type": "design"}))));
        }

        // 文档增补关系登记/解除——注册增补篇指向母卷（note 可选）；--note 不在
        // BOOL_FLAGS（值参：解析器默认非 BOOL 后随值即值参），无需动白名单
        "doc-link" => {
            let (child, parent) = (a.pos(0), a.pos(1));
            if child.is_empty() || parent.is_empty() {
                die(t(
                    "Usage: st-cli doc-link <supplement> <parent> [--note text]",
                    "用法: st-cli doc-link <增补篇> <母卷> [--note n]",
                ));
            }
            post_checked_or_mcp(remote, "doc_link_supplement", "/api/doc_supplement",
                json!({"action": "register", "child": child,
                    "parent": parent, "note": a.opt("note").unwrap_or("")}));
        }

        "doc-unlink" => {
            let child = a.pos(0);
            if child.is_empty() {
                die(t("Usage: st-cli doc-unlink <supplement>", "用法: st-cli doc-unlink <增补篇>"));
            }
            post_checked_or_mcp(remote, "doc_link_supplement", "/api/doc_supplement",
                json!({"action": "unregister", "child": child}));
        }

        "doc-sync" => {
            if let Some(m) = remote_unavailable_note("doc-sync", remote) { die(&m); }
            doc_sync_cmd(&a);
        }

        "doc-write" => {
            let file = a.pos(0);
            if file.is_empty() {
                die(t(
                    "Usage: st-cli doc-write <doc_file> (--file path|--text content)",
                    "用法: st-cli doc-write <知识库文档> (--file 路径|--text 内容)",
                ));
            }
            let content = match (a.opt("file"), a.opt("text")) {
                (Some(_), Some(_)) => die(t(
                    "--file and --text are mutually exclusive",
                    "--file 与 --text 二选一，不可同时提供",
                )),
                (Some(p), None) => std::fs::read_to_string(p)
                    .unwrap_or_else(|e| die(&if is_zh() {
                        format!("读文件失败 {p}: {e}")
                    } else {
                        format!("Failed to read {p}: {e}")
                    })),
                (None, Some(t)) => t.to_string(),
                (None, None) => die(t(
                    "Usage: st-cli doc-write <doc_file> (--file path|--text content) — one of --file or --text is required",
                    "用法: st-cli doc-write <知识库文档> (--file 路径|--text 内容)——content 来源 --file/--text 必给其一",
                )),
            };
            post_checked_or_mcp(remote, "write_document", "/api/write_document",
                json!({"file": file, "content": content}));
        }

        "doc-new" => {
            let title = a.pos(0);
            if title.is_empty() {
                die(t(
                    "Usage: st-cli doc-new <title> (--file path|--text content)",
                    "用法: st-cli doc-new <标题> (--file 路径|--text 内容)",
                ));
            }
            let content = match (a.opt("file"), a.opt("text")) {
                (Some(_), Some(_)) => die(t(
                    "--file and --text are mutually exclusive",
                    "--file 与 --text 二选一，不可同时提供",
                )),
                (Some(p), None) => std::fs::read_to_string(p)
                    .unwrap_or_else(|e| die(&if is_zh() {
                        format!("读文件失败 {p}: {e}")
                    } else {
                        format!("Failed to read {p}: {e}")
                    })),
                (None, Some(t)) => t.to_string(),
                (None, None) => die(t(
                    "Usage: st-cli doc-new <title> (--file path|--text content) — one of --file or --text is required",
                    "用法: st-cli doc-new <标题> (--file 路径|--text 内容)——content 来源 --file/--text 必给其一",
                )),
            };
            post_checked_or_mcp(remote, "add_document", "/api/add_document", json!({"title": title, "content": content,
                "type": "note", "kb": true}));
        }

        "entities" => {
            if let Some(m) = remote_unavailable_note("entities", remote) { die(&m); }
            let name = a.pos(0);
            if name.is_empty() {
                die(t(
                    "Usage: st-cli entities <name> [--merge T [--execute]]",
                    "用法: st-cli entities <name> [--merge T [--execute]]",
                ));
            }
            if a.flag("delete") {
                let apply = a.flag("apply");
                post_checked("/api/v2/entities/delete", json!({"name": name, "apply": apply}));
                if !apply {
                    if is_zh() { println!("\n执行: st-cli entities {name} --delete --apply"); }
                    else { println!("\nApply: st-cli entities {name} --delete --apply"); }
                }
                return;
            }
            if let Some(to) = a.opt("merge") {
                let ep = if a.flag("execute") { "/api/entity_merge_apply" } else { "/api/entity_merge_preview" };
                post_checked(ep, json!({"from": name, "to": to}));
                if !a.flag("execute") {
                    if is_zh() { println!("确认执行: st-cli entities {name} --merge {to} --execute"); }
                    else { println!("Confirm: st-cli entities {name} --merge {to} --execute"); }
                }
                return;
            }
            let v = get("/api/entity_detail", &[("name", name.into())]);
            if v.get("error").is_some() { die(&format!("{}", v["error"])); }
            if is_zh() {
                println!("{}  关联 ×{}", v["name"].as_str().unwrap_or(name), v["count"].as_i64().unwrap_or(0));
            } else {
                println!("{}  links x{}", v["name"].as_str().unwrap_or(name), v["count"].as_i64().unwrap_or(0));
            }
            if let Some(rel) = v["related"].as_array() {
                for r in rel.iter().take(20) {
                    println!("  {}", r.as_str().unwrap_or(&r.to_string()));
                }
            }
        }

        "evolve" => {
            if let Some(m) = remote_unavailable_note("evolve", remote) { die(&m); }
            match a.pos(0) {
            "chain" => {
                let id = a.pos(1);
                if id.is_empty() {
                    die(t("Usage: st-cli evolve chain <id>", "用法: st-cli evolve chain <id>"));
                }
                let g = get("/api/memory_graph", &[]);
                let edges = g["edges"].as_array().cloned().unwrap_or_default();
                let mut chain: Vec<String> = vec![id.to_string()];
                let mut i = 0;
                while i < chain.len() && chain.len() < 50 {
                    let cur = chain[i].clone();
                    for e in &edges {
                        if e["rel"].as_str() != Some("evolves") { continue; }
                        let (s, t) = (e["source"].as_str().unwrap_or(""), e["target"].as_str().unwrap_or(""));
                        let next = if s == cur { t } else if t == cur { s } else { "" };
                        if !next.is_empty() && !chain.contains(&next.to_string()) { chain.push(next.to_string()); }
                    }
                    i += 1;
                }
                for m in &chain {
                    let d = get_soft("/api/memory_detail", &[("id", m.clone())]);
                    if d["error"].is_string() {
                        println!("  {m}  {}", t("(deleted)", "（已删除）"));
                    } else {
                        println!("  {m}  {}", snip(d["title"].as_str().unwrap_or(""), 50));
                    }
                }
            }
            "adjudicate" => {
                let (ma, mb, act) = (a.pos(1), a.pos(2), a.pos(3));
                if act.is_empty() {
                    die(t(
                        "Usage: st-cli evolve adjudicate <a> <b> <action> [--keep id] [--note text]",
                        "用法: st-cli evolve adjudicate <a> <b> <action> [--keep id] [--note t]",
                    ));
                }
                let v = post_checked("/api/adjudicate", json!({"mem_a": ma, "mem_b": mb, "action": act,
                    "keep": a.opt("keep").unwrap_or(""), "note": a.opt("note").unwrap_or("")}));
                if let Some(pid) = v["plan_id"].as_str() {
                    if is_zh() { println!("确认执行: st-cli evolve apply {pid}"); }
                    else { println!("Confirm: st-cli evolve apply {pid}"); }
                }
            }
            "apply" => {
                let pid = a.pos(1);
                if pid.is_empty() {
                    die(t("Usage: st-cli evolve apply <plan_id>", "用法: st-cli evolve apply <plan_id>"));
                }
                post_checked("/api/adjudicate_apply", json!({"plan_id": pid}));
            }
            _ => die(t("Usage: st-cli evolve chain|adjudicate|apply", "用法: st-cli evolve chain|adjudicate|apply")),
            }
        },

        "kg" => match a.pos(0) {
            "stats" => println!("{}", pretty(&get_or_mcp(remote, "kg_stats", json!({}), "/api/stats", &[]))),
            "slim" => {
                if remote {
                    die(t(
                        "kg slim requires local/owner mode (no remote/MCP wrapper)",
                        "kg slim 仅限本机 owner 形态使用（无远程 MCP 通道）",
                    ));
                }
                let apply = a.flag("apply");
                let body = match kg_slim_request_body(apply, a.opt("space"), a.opt("limit")) {
                    Ok(v) => v,
                    Err(e) => die(&e),
                };
                let v = post("/api/v2/kg/slim", body);
                let show_json = a.flag("json");
                if show_json {
                    println!("{}", pretty(&v));
                }
                if let Some(e) = biz_fail_reason(&v) {
                    die(&if is_zh() {
                        format!("内核业务失败: {e}")
                    } else {
                        format!("kernel business failure: {e}")
                    });
                }
                if !show_json {
                    println!("{}", format_kg_slim_response(&v, apply));
                }
            }
            other => py_only(
                &format!("kg {}", if other.is_empty() { "<action>" } else { other }),
                t("LightRAG is Python-only", "LightRAG 为 Python 生态"),
            ),
        },

        "token" => token_cmd(&a),

        "connect" => connect_cmd(&a),

        "doctor" => {
            if remote_client_mode() {
                let b = base();
                let key = cli_token().unwrap_or_default();
                let mut ok_all = true;
                if is_zh() { println!("🧭 远程客户端形态 → {b}"); }
                else { println!("🧭 Remote thin-client mode -> {b}"); }
                let who = get_soft("/remote-api/v1/whoami", &[]);
                if who["ok"].as_bool() == Some(true) {
                    let u = who["user"].as_str().unwrap_or("?");
                    let r = who["role"].as_str().unwrap_or("?");
                    let sp_n = who["spaces"].as_array().map(|x| x.len().to_string()).unwrap_or_else(|| "0".into());
                    if is_zh() { println!("✅ 远端可达，身份 {u}（{r}） 空间: {sp_n}"); }
                    else { println!("✅ Remote reachable, identity {u} ({r}), spaces: {sp_n}"); }
                } else {
                    let localhost = b.contains("127.0.0.1") || b.contains("localhost");
                    if localhost { ok_all = false; }
                    if is_zh() {
                        let note = if localhost { "，检查 client.json / key 有效性" } else { "经反代 SSO，网页登录态专用" };
                        println!("{} 身份探测未过（/remote-api 面{}）——CLI 通道不依赖它",
                            if localhost { "❌" } else { "⚠️" }, note);
                    } else {
                        let note = if localhost { ", check client.json / key validity" } else { "behind reverse-proxy SSO, web login only" };
                        println!("{} Identity probe skipped (/remote-api {}) — CLI channel does not depend on it",
                            if localhost { "❌" } else { "⚠️" }, note);
                    }
                }
                let line = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
                let resp = mcp_tools::mcp_bridge_call(&b, if key.is_empty() { None } else { Some(&key) }, line);
                let parsed = serde_json::from_str::<Value>(&resp).ok();
                let tools_n = parsed.as_ref()
                    .and_then(|v| v["result"]["tools"].as_array().map(|a| a.len()));
                match tools_n {
                    Some(n) => {
                        if is_zh() { println!("✅ MCP 工具面 /mcp 可用（{n} 工具）"); }
                        else { println!("✅ MCP surface /mcp available ({n} tools)"); }
                    }
                    None => {
                        ok_all = false;
                        let hint = parsed.as_ref().and_then(bridge_err_detail)
                            .unwrap_or_else(|| t(
                                "/mcp bridge failed, unparseable response",
                                "/mcp 桥接失败，应答无法解析",
                            ).into());
                        if is_zh() {
                            println!("❌ MCP 工具面不可用（{hint}）——检查 client.json key 与远端服务状态");
                        } else {
                            println!("❌ MCP surface unavailable ({hint}) — check client.json key and remote service status");
                        }
                    }
                }
                let call = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"kg_stats","arguments":{}}}"#;
                let resp = mcp_tools::mcp_bridge_call(&b, if key.is_empty() { None } else { Some(&key) }, call);
                let parsed = serde_json::from_str::<Value>(&resp).ok();
                let good = parsed.as_ref()
                    .map(|v| v.get("result").is_some() && v.get("error").is_none()).unwrap_or(false);
                if good {
                    println!("{}", t("✅ Tool call `kg_stats` OK", "✅ 工具实调 kg_stats 正常"));
                } else {
                    ok_all = false;
                    let hint = parsed.as_ref().and_then(bridge_err_detail)
                        .unwrap_or_else(|| t(
                            "viewer write restriction or server error",
                            "viewer 写限制或服务端异常",
                        ).into());
                    if is_zh() { println!("❌ 工具实调失败（{hint}）"); }
                    else { println!("❌ Tool call failed ({hint})"); }
                }
                println!(
                    "\n{}",
                    if ok_all {
                        t("🟢 Remote link healthy", "🟢 远程链路健康")
                    } else {
                        t("🔴 Issues detected, follow hints above", "🔴 存在问题，按提示处理")
                    }
                );
                if !ok_all { exit(1) }
                return;
            }
            let v = get("/api/doctor", &[]);
            let checks = v["checks"].as_array().cloned().unwrap_or_default();
            for c in &checks {
                println!("{} {}", if c["ok"].as_bool().unwrap_or(false) { "✅" } else { "❌" },
                    c["msg"].as_str().unwrap_or(""));
            }
            let lp = get_soft("/api/admin/lock_probes", &[]);
            if lp["ok"].as_bool() == Some(true) {
                println!("\n{}", t("🔍 Key lock holders (I1-probe)", "🔍 关键锁持有者（I1-probe）"));
                for p in lp["probes"].as_array().cloned().unwrap_or_default() {
                    let name = p["lock"].as_str().unwrap_or("?");
                    if p["held"].as_bool() == Some(true) {
                        let who = p["thread_name"].as_str().map(str::to_string)
                            .unwrap_or_else(|| format!("#{}", p["thread_id"]));
                        let held_ms = p["held_ms"].as_u64().unwrap_or(0);
                        if is_zh() { println!("  🔒 {name} 已被 {who} 持有 {held_ms}ms"); }
                        else { println!("  🔒 {name} held by {who} for {held_ms}ms"); }
                    } else if is_zh() {
                        println!("  ✅ {name} 空闲");
                    } else {
                        println!("  ✅ {name} idle");
                    }
                }
            }
            println!(
                "\n{}",
                if v["ok"].as_bool().unwrap_or(false) {
                    t("🟢 Environment healthy", "🟢 环境健康")
                } else {
                    t("🔴 Issues detected, follow hints above", "🔴 存在问题，按提示处理")
                }
            );
            if !v["ok"].as_bool().unwrap_or(false) { exit(1); }
        }

        "review" => {
            if let Some(m) = remote_unavailable_note("review", remote) { die(&m); }
            if let Some(id) = a.opt("confirm") {
                let v = post("/api/review_confirm", json!({"id": id, "keep": true}));
                if v["ok"].as_bool() == Some(false) {
                    let err = v["error"].as_str().unwrap_or(t("unknown", "未知"));
                    die(&if is_zh() { format!("确认失败: {err}") } else { format!("Confirm failed: {err}") });
                }
                if is_zh() { println!("✅ 已确认 {id}"); } else { println!("✅ Confirmed {id}"); }
                return;
            }
            if let Some(id) = a.opt("archive") {
                let v = post("/api/review_confirm", json!({"id": id, "keep": false}));
                if v["ok"].as_bool() == Some(false) {
                    let err = v["error"].as_str().unwrap_or(t("unknown", "未知"));
                    die(&if is_zh() { format!("归档失败: {err}") } else { format!("Archive failed: {err}") });
                }
                if is_zh() { println!("🗄️ 已归档 {id}"); } else { println!("🗄️ Archived {id}"); }
                return;
            }
            let v = get("/api/review_queue", &[]);
            let arr = v.as_array().cloned().unwrap_or_default();
            if arr.is_empty() {
                println!("{}", t("(No memories pending review)", "（无待回顾记忆）"));
                return;
            }
            for m in &arr {
                let mid = m["id"].as_str().unwrap_or("");
                let dec = m["decayed"].as_f64().unwrap_or(0.0);
                let title = snip(m["title"].as_str().unwrap_or(""), 40);
                if is_zh() { println!("{mid}  衰减至{dec}  {title}"); }
                else { println!("{mid}  decayed={dec}  {title}"); }
            }
            println!(
                "\n{}",
                t(
                    "Confirm: st-cli review --confirm <id> | Archive: --archive <id>",
                    "确认: st-cli review --confirm <id> ｜ 遗忘: --archive <id>",
                )
            );
        }

        "export" => {
            if let Some(m) = remote_unavailable_note("export", remote) { die(&m); }
            if let Some(space) = a.opt("capsule") {
                let default_out = format!("./shutong-capsule-{space}.db");
                let out = a.opt("out").unwrap_or(&default_out);
                println!("{}", pretty(&post("/api/v2/export/capsule", json!({"space": space, "out": out}))));
                return;
            }
            let out = a.opt("out").unwrap_or("./shutong-export");
            let types = a.opt("type").unwrap_or("all");
            if a.flag("zip") {
                eprintln!(
                    "{}",
                    t(
                        "⚠️ --zip packaging is only in the Python exporter; exporting JSONL only",
                        "⚠️ zip 打包留 Python exporter，本次仅 JSONL",
                    )
                );
            }
            println!("{}", pretty(&post("/api/export", json!({"out": out, "types": types}))));
        }

        "serve" => die(t(
            "shutong.serve is retired: the kernel serves port 8431 directly; remote MCP uses /mcp",
            "shutong.serve 已退役：内核即全服务，App 启动即得 8431；远程 MCP 走 /mcp 域名通道",
        )),

        "audit" => {
            if let Some(m) = remote_unavailable_note("audit", remote) { die(&m); }
            audit_cmd(&a);
        }

        "longmemeval" | "eval" => {
            if let Some(m) = remote_unavailable_note("eval", remote) { die(&m); }
            eval_cmd(&a)
        }

        "setup" => setup_cmd(&a),

        "hook" => hook_cmd(&a),

        "upgrade" => upgrade::upgrade_cmd(&a),

        other => die(&if is_zh() {
            format!("未知命令: {other}——st-cli help 查看全部命令")
        } else {
            format!("Unknown command: {other} — run `st-cli help` to list all commands")
        }),
    }
}

// ═══ （CLI/MCP 契约评审）：写命令收口与 verify 门纯函数单测 ═══
#[cfg(test)]
mod t5_cli_contract_tests {
    use super::*;

    /// search/graph 渲染前须检 error 对象（内核降级 200+error 不再被吞成
    /// 「（无结果）」——走查实测模型缺失/快照缺失两场景旧实现全静默 exit 0）
    #[test]
    fn c1_kernel_error_note_detects_error_objects() {
        assert_eq!(kernel_error_note(&json!({"error": "模型未安装", "results": []})).as_deref(),
            Some("模型未安装"));
        assert!(kernel_error_note(&json!([{"file": "a.md"}])).is_none(), "数组正常命中不算错");
        assert!(kernel_error_note(&json!({"results": [{"id": 1}]})).is_none());
        assert!(kernel_error_note(&json!({"results": []})).is_none(), "真空结果不算错");
    }

    /// wiki read 未命中打 hint（旧实现打印空行）；旧内核无 found 键兼容
    #[test]
    fn c1_wiki_read_out_hint_and_legacy_compat() {
        let miss = json!({"content": "", "found": false, "hint": "无此 wiki 页，可先 wiki_list 查清单"});
        let out = wiki_read_out(&miss, "不存在的实体");
        assert!(out.contains("无此 wiki 页"), "未命中须有可读提示: {out}");
        assert!(out.contains("不存在的实体"), "须带上实体名: {out}");
        assert!(out.contains("wiki_list"), "须透出内核 hint 的下一步: {out}");
        // 旧内核形态（无 found 键）：content 直出
        assert_eq!(wiki_read_out(&json!({"content": "# 页正文"}), "x"), "# 页正文");
        // 命中形态
        assert_eq!(wiki_read_out(&json!({"content": "正文", "found": true}), "x"), "正文");
    }

    /// search 帮助须文档化 --trim（代码实发 trim 旗标，旧帮助/用法行未提）
    #[test]
    fn c1_help_search_documents_trim_flag() {
        let one = render_help_one("search");
        assert!(one.contains("--trim"), "search 详情须含 --trim 参数说明: {one}");
    }

    /// ok:false 判定只认显式布尔 false——普通响应/数组/字符串 false 不算业务失败
    #[test]
    fn biz_fail_reason_only_on_explicit_false() {
        assert_eq!(biz_fail_reason(&json!({"ok": false, "error": "不存在"})).as_deref(),
            Some("不存在"));
        assert!(biz_fail_reason(&json!({"ok": false})).is_some());
        assert!(biz_fail_reason(&json!({"ok": true})).is_none());
        assert!(biz_fail_reason(&json!({"id": "m1"})).is_none(), "无 ok 键的普通响应不算失败");
        assert!(biz_fail_reason(&json!([1, 2])).is_none(), "数组响应不算失败");
        assert!(biz_fail_reason(&json!({"ok": "false"})).is_none(), "字符串 false 非布尔语义");
    }

    /// verify verdict 门——内核仅 pass/block 两值；缺 verdict（错误形态/旧内核）
    /// 与未知值一律按失败，不得静默放行
    #[test]
    fn verify_verdict_gate_missing_is_failure() {
        assert!(verify_passed(&json!({"verdict": "pass"})));
        assert!(!verify_passed(&json!({"verdict": "block"})));
        assert!(!verify_passed(&json!({})), "缺 verdict 按失败");
        assert!(!verify_passed(&json!({"verdict": "PASS"})), "大小写敏感，白名单外按失败");
        assert!(!verify_passed(&json!({"error": "x"})), "错误形态响应无 verdict 按失败");
    }

    /// T4→ 迁移：帮助渲染须列出文档增补关系两命令（网络端到端不可测，
    /// 契约落在渲染与解析层——HELP 常量已由 COMMANDS 注册表渲染替代）
    #[test]
    fn help_lists_doc_supplement_commands() {
        assert!(render_help_all().contains("doc-link"), "帮助须含 doc-link");
        assert!(render_help_all().contains("doc-unlink"), "帮助须含 doc-unlink");
    }

    /// note 是值参（不在 BOOL_FLAGS）——doc-link 的两个位置参数与 note 值各归其位，
    /// 白名单机制保证 --note n 不会把 n 吞成独立位置参数
    #[test]
    fn note_flag_is_value_param_not_bool() {
        let a = parse(&["增补篇".to_string(), "母卷".to_string(), "--note".to_string(), "n".to_string()]);
        assert_eq!(a.pos(0), "增补篇");
        assert_eq!(a.pos(1), "母卷");
        assert_eq!(a.opt("note"), Some("n"));
    }

    /// F2→ 迁移：帮助须列出 doc-write；用法契约迁移到单命令详情
    /// （render_help_one，照 help_lists_doc_supplement_commands 模式）
    #[test]
    fn help_lists_doc_write_command() {
        assert!(render_help_all().contains("doc-write"), "帮助须含 doc-write");
        // 用法契约：--file/--text 两种 content 来源须在详情中示出
        let one = render_help_one("doc-write");
        assert!(one.contains("--file"), "详情须示出 --file 路径来源");
        assert!(one.contains("--text"), "详情须示出 --text 内容来源");
    }

    /// file/--text 是值参（不在 BOOL_FLAGS）——pos0 归文件名、flag 值归 opts，
    /// 不会把后随值吞成位置参数
    #[test]
    fn doc_write_file_text_are_value_params() {
        // 样例路径经 temp_dir 构造（去 /tmp 硬编码；parse 不触盘，纯字符串口径不变）
        let fp = std::env::temp_dir().join("new.md").to_string_lossy().into_owned();
        let a = parse(&["lib-vol.md".to_string(), "--file".to_string(), fp.clone()]);
        assert_eq!(a.pos(0), "lib-vol.md");
        assert_eq!(a.opt("file"), Some(fp.as_str()));
        assert_eq!(a.pos.len(), 1, "--file 的值不得落入位置参数");
        let b = parse(&["lib-vol.md".to_string(), "--text".to_string(), "新正文".to_string()]);
        assert_eq!(b.pos(0), "lib-vol.md");
        assert_eq!(b.opt("text"), Some("新正文"));
    }

    /// G2→ 迁移：帮助须列出 doc-new；标题位置参数与 --file/--text 契约迁移到详情
    #[test]
    fn help_lists_doc_new_command() {
        assert!(render_help_all_for(Locale::Zh).contains("doc-new"), "帮助须含 doc-new");
        // 用法契约：pos0 标题 + --file/--text 两种 content 来源
        let one = render_help_one_for("doc-new", Locale::Zh);
        assert!(one.contains("doc-new <标题>"), "详情须示出 doc-new 的标题位置参数");
        assert!(one.contains("--file"), "详情须示出 --file 路径来源");
        assert!(one.contains("--text"), "详情须示出 --text 内容来源");
        assert!(render_help_all_for(Locale::En).contains("doc-new"));
    }

    /// doc-new 解析——pos0 归标题、--text 值归 opts（--file/--text 复用 doc-write
    /// 的值参机制，同参形态不重复验证 --file 路，仅锁定标题位不受值参吞噬）
    #[test]
    fn doc_new_title_and_text_value_param() {
        let a = parse(&["新卷".to_string(), "--text".to_string(), "正文内容".to_string()]);
        assert_eq!(a.pos(0), "新卷");
        assert_eq!(a.opt("text"), Some("正文内容"));
        assert_eq!(a.pos.len(), 1, "--text 的值不得落入位置参数");
    }

    // ═══ ：命令文档注册表与 help 渲染契约 ═══

    /// 全量 help 渲染须含全部 34 个命令且按六域分组顺序（组间、组内均按序），
    /// 尾部有「st-cli help <命令>」详情指引
    #[test]
    fn help_all_lists_every_command() {
        let out = render_help_all_for(Locale::Zh);
        assert_eq!(COMMANDS.len(), 37, "注册表须 37 条全量");
        let expected: Vec<&str> = [
            "remember", "recall", "improve", "forget", "pending", "review", "flags", "evolve",
            "search", "graph", "kg", "wiki", "wiki-export", "crystal", "extract", "audit", "briefing",
            "doc-new", "doc-write", "doc-link", "doc-unlink", "doc-sync",
            "sessions", "hook",
            "queue",
            "setup", "token", "connect", "doctor", "verify", "serve", "upgrade", "skill", "export", "ingest", "eval", "entities",
        ].to_vec();
        // 命令行 = 恰好两空格缩进开头（组头「── 域 ──」/顶行/尾行均不匹配）
        let listed: Vec<&str> = out.lines()
            .filter_map(|l| l.strip_prefix("  "))
            .filter(|l| !l.starts_with(' '))
            .filter(|l| !l.is_empty())
            .map(|l| l.split_whitespace().next().unwrap_or(""))
            .collect();
        assert_eq!(listed, expected, "help 全量输出须恰好按六域分组顺序列出全部命令:\n{out}");
        // 六域组头按序出现
        let mut last_group = 0usize;
        for g in ["记忆管理", "检索与知识", "知识库卷宗", "会话", "队列与任务", "接入与运维"] {
            let p = out.find(g).unwrap_or_else(|| panic!("help 须含组头 {g}:\n{out}"));
            assert!(p >= last_group, "组头 {g} 须按序出现");
            last_group = p;
        }
        assert!(out.contains("详情：st-cli help <命令>"), "尾部须有详情指引");
        assert!(out.contains("st-cli help doc-new"), "指引须带示例命令");
    }

    /// 单命令详情——doc-new 须含同名覆写语义与 --file/--text 参数面
    #[test]
    fn help_one_doc_new() {
        let out = render_help_one_for("doc-new", Locale::Zh);
        assert!(out.contains("doc-new"), "详情须含命令名");
        assert!(out.contains("同名"), "详情须说明同名语义");
        assert!(out.contains("覆写"), "详情须说明覆写语义");
        assert!(out.contains("--file"), "详情须含 --file 参数");
        assert!(out.contains("--text"), "详情须含 --text 参数");
        assert!(out.contains("示例"), "详情须带示例段");
    }

    /// 未知名详情——输出提示并列出全部命令名
    #[test]
    fn help_one_unknown() {
        let out = render_help_one_for("no-such-cmd", Locale::Zh);
        assert!(out.contains("未知"), "未知名须有未知提示");
        assert!(out.contains("st-cli help"), "须提示用 help 查看");
        for c in COMMANDS {
            assert!(out.contains(c.name), "未知名输出须列出全部命令名: {}", c.name);
        }
    }

    // ═══ 票 S：CLI 接入面四缺陷（S4 doctor 透错/S5 令牌前缀/
    // S6 connect SSO 误报/S7 setup 验证头）——红先行，实现见各文件 ═══

    /// doctor ②③ 失败须透出桥接层真实错误——
    /// mcp_bridge_call 的 rpc_error 形态 {"error":{"code":-32000,"message":…}}，
    /// message 如「远端 401: {"error":"需要鉴权…"}」；旧实现只打猜测文案（「/mcp
    /// 桥接失败」「viewer 写限制或服务端异常」），401 未带 key 被误报成服务端异常。
    #[test]
    fn s4_bridge_error_detail_extracted() {
        // rpc_error 形态：可读 message 必须可提取
        let v: Value = serde_json::from_str(
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"远端 401: {\"error\":\"需要鉴权\"}"}}"#).unwrap();
        assert_eq!(bridge_err_detail(&v).as_deref(),
            Some(r#"远端 401: {"error":"需要鉴权"}"#));
        // 正常 tools/list 应答（无 error 键）不算错
        assert!(bridge_err_detail(&json!({"result": {"tools": [{}]}})).is_none());
        // error 无 message 字段（形态异常）不算——不得把 Null 渲染进提示
        assert!(bridge_err_detail(&json!({"error": {"code": -32000}})).is_none());
    }

    /// token 帮助文案与生成器对齐锚——详情声明 st_ 前缀（生成器真带前缀，
    /// 行为断言见 token.rs s5_token_generator_prefix_and_first_char）
    #[test]
    fn s5_token_help_claims_st_prefix() {
        let one = render_help_one_for("token", Locale::Zh);
        assert!(one.contains("st_ 前缀"), "token 详情须声明 st_ 前缀: {one}");
    }

    /// connect 帮助须声明双凭据池差异——机器
    /// cli_token 走 /mcp 通道、身份 key 走 /remote-api 面（SSO 域名下 connect 误报
    /// 「身份密钥无效」误导排障的根因之一：接入方分不清两池各走哪条通道）
    #[test]
    fn s6_connect_help_declares_dual_credential_pools() {
        let one = render_help_one_for("connect", Locale::Zh);
        assert!(one.contains("/mcp"), "connect 详情须提 /mcp 通道: {one}");
        assert!(one.contains("/remote-api"), "connect 详情须提 /remote-api 面: {one}");
        assert!(one.contains("cli_token"), "须点名机器令牌 cli_token: {one}");
        assert!(one.contains("身份 key"), "须点名身份 key: {one}");
        assert!(one.contains("setup.sh"), "须指引 SSO 域名改走 setup.sh: {one}");
    }

    /// 测试 CLI 必须单独指定目标，内核监听端口不改变客户端默认值。
    #[test]
    fn s2_write_command_help_declares_st_cli_base() {
        const WRITE_CMDS: &[&str] = &[
            "remember", "improve", "forget", "pending", "review", "flags", "evolve",
            "kg", "wiki", "wiki-export", "crystal", "extract",
            "doc-new", "doc-write", "doc-link", "doc-unlink", "doc-sync",
            "sessions", "queue",
            "skill", "export", "ingest", "entities",
        ];
        for name in WRITE_CMDS {
            assert!(COMMANDS.iter().any(|c| c.name == *name),
                "写命令清单须与注册表对齐（命令名不存在）: {name}");
            let one = render_help_one_for(name, Locale::Zh);
            assert!(one.contains("【测试】"), "{name} 详情须含【测试】段: {one}");
            assert!(one.contains("ST_CLI_BASE"), "{name} 须点名覆盖变量 ST_CLI_BASE: {one}");
            assert!(one.contains("ST_KERNEL_PORT 无效"), "{name} 须声明 ST_KERNEL_PORT 无效: {one}");
            assert!(one.contains("默认直连生产"), "{name} 须声明默认直连生产: {one}");
        }
        // 反向锚：只读/接入命令不得带写提示——防未来复制粘贴稀释「有提示=会写」信号
        for name in ["search", "recall", "graph", "audit", "briefing", "verify",
                     "doctor", "serve", "eval", "setup", "token", "connect", "hook"] {
            let one = render_help_one_for(name, Locale::Zh);
            assert!(!one.contains("【测试】连测试内核"), "{name} 非写命令，不得带写测试提示: {one}");
        }
    }

    #[test]
    fn kg_slim_payload_and_formatting() {
        // Default dry-run payload
        let body = kg_slim_request_body(false, None, None).unwrap();
        assert_eq!(body, json!({"dry_run": true, "confirm": false}));

        // Apply payload with space and limit
        let body = kg_slim_request_body(true, Some(" default "), Some("25")).unwrap();
        assert_eq!(body, json!({"dry_run": false, "confirm": true, "space": "default", "limit": 25}));

        // Invalid limit values
        assert!(kg_slim_request_body(false, None, Some("0")).is_err());
        assert!(kg_slim_request_body(false, None, Some("201")).is_err());
        assert!(kg_slim_request_body(false, None, Some("abc")).is_err());

        // Dry-run output formatting (falls back to count when total_candidates omitted)
        let dry_resp = json!({
            "ok": true,
            "dry_run": true,
            "count": 1,
            "candidates": [{"from": "Foo-Bar", "to": "foo_bar", "space_id": "default", "reason": "casefold_sep_dup"}]
        });
        let out = format_kg_slim_response(&dry_resp, false);
        assert!(out.contains("1 candidate(s) (total_candidates: 1)"));
        assert!(out.contains("Foo-Bar -> foo_bar (casefold_sep_dup)"));
        assert!(out.contains("--apply"));

        // Apply output formatting
        let apply_resp = json!({
            "ok": true,
            "dry_run": false,
            "merged": 1,
            "skipped": 0,
            "applied": [{"from": "Foo-Bar", "to": "foo_bar", "space_id": "default"}]
        });
        let out = format_kg_slim_response(&apply_resp, true);
        assert!(out.contains("merged=1, skipped=0"));
        assert!(out.contains("Foo-Bar -> foo_bar [space=default]"));

        // Help text documents both stats and slim
        let help = render_help_one("kg");
        assert!(help.contains("slim"));
        assert!(help.contains("--apply"));
        assert!(help.contains("POST /api/v2/kg/slim"));
    }

    /// 注册表自洽——name 无重复、group 都在六域集合内、detail 固定四段式
    /// （用途/参数/语义定义/注意，防未来加命令漏写文档）
    #[test]
    fn commands_registry_self_consistent() {
        let groups = ["记忆管理", "检索与知识", "知识库卷宗", "会话", "队列与任务", "接入与运维"];
        let mut seen = std::collections::HashSet::new();
        for c in COMMANDS {
            assert!(seen.insert(c.name), "命令名不得重复: {}", c.name);
            assert!(groups.contains(&c.group), "{} 的 group 须在六域集合内: {}", c.name, c.group);
            for sec in ["用途", "参数", "语义定义", "注意"] {
                assert!(c.detail.contains(sec), "{} 的 detail 须含「{sec}」段", c.name);
            }
            assert!(!c.brief.trim().is_empty(), "{} 的 brief 不得为空", c.name);
            assert!(!c.example.trim().is_empty(), "{} 的 example 不得为空", c.name);
            assert!(c.brief.chars().count() <= 30, "{} 的 brief 须 ≤30 字: {}", c.name, c.brief);
        }
        assert_eq!(COMMANDS.len(), 37);
    }
}

// ═══ ：远端命令通道分流 ═══
//
// 根因（owner 生产报障：远端机器 `st-cli remember` → 「内核错误 404 {"raw":"404
// page not found"}」）：交互命令直打 /api/*，远程薄客户端形态（base=域名网关）下
// 网关白名单仅 /mcp、/remote-api、/updater——/api/* 必撞 Go 网关 404，且远程身份
// /api 直打本就被防旁路拦截。修复：remote 形态经 /mcp tools/call（client.rs
// mcp_call，hook 先例同通道、身份 key 单点收口）；本机形态零变化。
//
// 测试注入惯例（mcp_tools 同款）：一次性 TCP 汇收 127.0.0.1:0，ST_CLI_BASE 指汇，
// 按请求路径双面应答（/mcp 回 JSON-RPC 包壳，/api 回端点 JSON 裸体）；串行测试
// 惯例 --test-threads=1（release_check 同款），env 用毕即除。
#[cfg(test)]
pub(crate) mod test_env {
    use std::ffi::OsString;
    use std::sync::{Mutex, MutexGuard};

    /// Crate-wide lock serializing `shutong-cli` tests that mutate or depend on
    /// process-global environment variables (`ST_CLI_BASE`, `ST_MCP_BASE`,
    /// `ST_KERNEL_PORT`, `ST_SHUTONG_TOKEN`, `ST_HOME`).
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// Holds `ENV_LOCK` for its lifetime and restores all recorded environment
    /// variables on drop (including unwind on panic).
    pub(crate) struct EnvGuard {
        _lock: MutexGuard<'static, ()>,
        saved: Vec<(&'static str, Option<OsString>)>,
    }

    impl EnvGuard {
        pub(crate) fn lock(keys: &[&'static str]) -> Self {
            let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let saved = keys.iter().map(|&k| (k, std::env::var_os(k))).collect();
            Self { _lock: lock, saved }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            // Rust runs `Drop::drop` before dropping struct fields, so `_lock`
            // remains held until every env var has been restored.
            for (k, v) in self.saved.drain(..).rev() {
                match v {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
        }
    }
}

#[cfg(test)]
mod t3_remote_channel_tests {
    use super::*;
    use std::io::{Read, Write};

    /// T3 处置表（切换通道面）：命令 → MCP 工具 → 内核端点。call site 直写同名
    /// 二元组，此处对 mcp_tools:TOOLS 对齐防漂移（工具改名/换端点即红）。
    const T3_MCP_CHANNEL: &[(&str, &str, &str)] = &[
        ("remember", "remember", "POST /api/remember"),
        ("recall", "recall_with_evidence", "GET /api/recall_evidence"),
        ("improve", "improve_memory", "POST /api/improve"),
        ("pending", "list_pending_memories", "GET /api/pending"),
        ("pending", "resolve_pending_memory", "POST /api/pending_resolve"),
        ("flags", "list_flags", "GET /api/flags"),
        ("flags", "resolve_flag", "POST /api/flag_resolve"),
        ("forget", "forget_stale_memories", "POST /api/forget"),
    ];

    /// T3 处置表（远程预检拦截面）：无 1:1 MCP 工具映射的命令/分支。分支级条目
    /// 以首词对齐命令注册表（forget 主路径有映射，--restore/--archived 两个分支无）。
    const T3_BLOCKED: &[&str] = &["review", "evolve", "forget --restore", "forget --archived"];

    /// 一次性 HTTP 汇：收 n 个请求原样捕获；/mcp 请求回 JSON-RPC 包壳
    /// （content[0].text=端点 JSON），其余回端点 JSON 裸体——模拟内核双面应答。
    /// 返回 (汇地址, 捕获结果句柄)——listener 于 spawn 前取址，随闭包移入线程。
    fn http_sink(n: usize) -> (std::net::SocketAddr, std::thread::JoinHandle<Vec<String>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let mut captured: Vec<String> = Vec::new();
            for _ in 0..n {
                let Ok((mut s, _)) = listener.accept() else { break };
                let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                let mut buf = String::new();
                let mut tmp = [0u8; 4096];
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
                        Ok(k) => buf.push_str(&String::from_utf8_lossy(&tmp[..k])),
                    }
                }
                let endpoint_json = r#"{"ok":true,"id":"mem_t3","duplicate":false}"#;
                let body = if buf.contains("POST /mcp ") {
                    format!(r#"{{"jsonrpc":"2.0","id":1,"result":{{"content":[{{"type":"text","text":{}}}]}}}}"#,
                        serde_json::to_string(endpoint_json).unwrap())
                } else {
                    endpoint_json.to_string()
                };
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                    Content-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
                let _ = s.write_all(resp.as_bytes());
                captured.push(buf);
            }
            captured
        });
        (addr, handle)
    }

    /// base/凭据指向汇（用毕即除——串行测试惯例下 env 进程级安全）。
    /// G3 扩面修正：env 窗口必须互斥——并行 cargo test 下两测试同时开窗会把对方
    /// 的请求导去自己的汇（transport 死亡→die→测试进程整体 exit 2）；T3 期 3 个
    /// env 测试窗口小未引爆，G3 加至 9 个后并行必撞。锁覆盖含 env 清除的整窗。
    fn with_test_base<T>(addr: &std::net::SocketAddr, f: impl FnOnce() -> T) -> T {
        let _guard = crate::test_env::EnvGuard::lock(&["ST_CLI_BASE", "ST_SHUTONG_TOKEN"]);
        std::env::set_var("ST_CLI_BASE", format!("http://{addr}"));
        std::env::set_var("ST_SHUTONG_TOKEN", "t3-unit-test-token");
        f()
    }

    fn remember_body() -> Value {
        json!({"content": "T3 远端写入验证", "title": "T3 标题", "type": "decision",
            "importance": 0.8, "event_date": "2026-10-27"})
    }

    /// 红→绿主证：remote=true 时 remember 须打 POST /mcp（网关白名单通道），
    /// JSON-RPC tools/call name=remember，CLI 参数 snake_case 直映射
    /// （--event-date→event_date / --importance→importance 数值 / type 透传）。
    /// 修复前现状红：remote 也直打 /api/remember（网关 404 形态）。
    #[test]
    fn t3_remote_remember_takes_mcp_channel_with_snake_case_args() {
        let (addr, sink) = http_sink(1);
        let v = with_test_base(&addr, || post_or_mcp(true, "remember", "/api/remember", remember_body()));
        assert_eq!(v["ok"], json!(true), "JSON-RPC 剥壳后应得端点 JSON: {v}");
        assert_eq!(v["id"], "mem_t3");
        let captured = sink.join().unwrap();
        let reqline = captured[0].lines().next().unwrap_or_default();
        assert!(reqline.contains("POST /mcp "), "remote 形态须打 /mcp，实际: {reqline}");
        let wire: Value = serde_json::from_str(captured[0].split("\r\n\r\n").nth(1).unwrap_or("")).unwrap();
        assert_eq!(wire["jsonrpc"], "2.0");
        assert_eq!(wire["method"], "tools/call");
        assert_eq!(wire["params"]["name"], "remember");
        let args = &wire["params"]["arguments"];
        assert_eq!(args["content"], "T3 远端写入验证");
        assert_eq!(args["title"], "T3 标题");
        assert_eq!(args["type"], "decision", "type 透传（缺省 fact 语义由 CLI 补齐后同形）");
        assert_eq!(args["importance"], json!(0.8), "--importance 须为数值映射");
        assert_eq!(args["event_date"], "2026-10-27", "--event-date 须映射 snake_case event_date");
    }

    /// 本地零变化锚：remote=false 时 remember 仍直打 POST /api/remember，
    /// 请求体为端点裸 JSON（无 JSON-RPC 包壳），字段同形。
    #[test]
    fn t3_local_remember_channel_unchanged_api_post() {
        let (addr, sink) = http_sink(1);
        let v = with_test_base(&addr, || post_or_mcp(false, "remember", "/api/remember", remember_body()));
        assert_eq!(v["id"], "mem_t3");
        let captured = sink.join().unwrap();
        let reqline = captured[0].lines().next().unwrap_or_default();
        assert!(reqline.contains("POST /api/remember "), "本机形态须保持直打 /api/remember，实际: {reqline}");
        let wire: Value = serde_json::from_str(captured[0].split("\r\n\r\n").nth(1).unwrap_or("")).unwrap();
        assert!(wire.get("jsonrpc").is_none(), "本机请求体不得被 JSON-RPC 包壳: {wire}");
        assert_eq!(wire["content"], "T3 远端写入验证");
        assert_eq!(wire["event_date"], "2026-10-27");
        assert_eq!(wire["importance"], json!(0.8));
    }

    /// GET 类工具同理：remote=true 时 recall 经 recall_with_evidence（query/top_n
    /// 同名直映射，数值型 top_n 保持数值）
    #[test]
    fn t3_remote_recall_takes_mcp_channel() {
        let (addr, sink) = http_sink(1);
        let v = with_test_base(&addr, || get_or_mcp(true, "recall_with_evidence",
            json!({"query": "限流策略", "top_n": 3}),
            "/api/recall_evidence", &[("query", "限流策略".into()), ("top_n", "3".into())]));
        assert_eq!(v["ok"], json!(true), "{v}");
        let captured = sink.join().unwrap();
        let reqline = captured[0].lines().next().unwrap_or_default();
        assert!(reqline.contains("POST /mcp "), "remote recall 须打 /mcp，实际: {reqline}");
        let wire: Value = serde_json::from_str(captured[0].split("\r\n\r\n").nth(1).unwrap_or("")).unwrap();
        assert_eq!(wire["params"]["name"], "recall_with_evidence");
        assert_eq!(wire["params"]["arguments"]["query"], "限流策略");
        assert_eq!(wire["params"]["arguments"]["top_n"], json!(3), "top_n 须数值型（工具 schema integer）");
    }

    /// 处置表对齐锚：通道面 (cmd,tool,endpoint) 须与 mcp_tools:TOOLS 及命令注册表
    /// 一致；拦截面首词须在注册表内且整命令拦截项不得出现在通道面（半支持防混淆）
    #[test]
    fn t3_disposition_tables_align_with_mcp_tools_and_registry() {
        for (cmd, tool, endpoint) in T3_MCP_CHANNEL {
            assert!(COMMANDS.iter().any(|c| c.name == *cmd), "通道面命令不在注册表: {cmd}");
            assert!(mcp_tools::TOOLS.iter().any(|(n, ep, _)| n == tool && ep == endpoint),
                "通道映射漂移: {cmd} → {tool} → {endpoint}");
        }
        for name in T3_BLOCKED {
            let cmd = name.split_whitespace().next().unwrap_or(name);
            assert!(COMMANDS.iter().any(|c| c.name == cmd), "拦截面命令不在注册表: {name}");
            if !name.contains(' ') {
                assert!(!T3_MCP_CHANNEL.iter().any(|(c, _, _)| c == name),
                    "整命令拦截项 {name} 不得同时出现在通道面（半支持混淆）");
            }
        }
    }

    /// 友好报错臂：远程形态下无映射命令须预检拦截（文案含设计短语），
    /// 本机形态不拦；分支级条目（forget --restore 等）同样拦截且文案带命令名。
    #[test]
    fn t3_remote_unavailable_note_blocks_only_remote() {
        for name in T3_BLOCKED {
            let note = remote_unavailable_note_for(name, true, Locale::Zh)
                .unwrap_or_else(|| panic!("{name} 远程形态须出拦截文案"));
            assert!(note.contains("在远程薄客户端暂不可用（/api 通道未开放）"), "{name}: {note}");
            let cmd = name.split_whitespace().next().unwrap_or(name);
            assert!(note.contains(cmd), "文案须带命令名便于定位: {note}");
            assert!(remote_unavailable_note_for(name, false, Locale::Zh).is_none(), "{name} 本机形态不得拦截");
        }
        // 未入表命令（已切通道面）不得误拦
        assert!(remote_unavailable_note_for("remember", true, Locale::Zh).is_none());
    }

    /// mcp_call 传输失败守卫（纯函数）：{"ok":false,"error":"mcp 无结果","raw":...}
    /// 形态须识别并带 raw 提示；端点业务失败 {ok:false,error:业务文案} 与成功形态
    /// 不得误判（业务口径留给 biz_fail_reason/各臂既有检查）
    #[test]
    fn t3_mcp_transport_fail_shapes() {
        let tf = json!({"ok": false, "error": "mcp 无结果", "raw": {"code": -32000}});
        let note = mcp_transport_fail_note(&tf).unwrap_or_else(|| panic!("传输失败形态须识别"));
        assert!(note.contains("-32000"), "须带 raw 提示: {note}");
        // 业务失败（duplicate 等）不是传输失败——须原样放行走业务文案
        assert!(mcp_transport_fail_note(&json!({"ok": false, "error": "duplicate"})).is_none());
        assert!(mcp_transport_fail_note(&json!({"ok": true, "id": "m1"})).is_none());
        assert!(mcp_transport_fail_note(&json!({"error": "需要鉴权"})).is_none(),
            "端点 error 形态交 kernel_error_note 口径，不在此误吞");
    }

    // ═══ ：T3 处置表批量扩面 ═══
    //
    // T3 速赢清单逐命令核 mcp_tools:TOOLS 1:1 映射后切通道；无 1:1 或跨机语义
    // 不成立者归预检拦截。测试注入惯例同上（http_sink+with_test_base）；映射测试
    // 的请求体逐字复刻调用点 json! 表达式（漂移在评审可见）。

    /// G3 处置表（切换通道面）增量：与 T3_MCP_CHANNEL 合并对 mcp_tools:TOOLS 对齐。
    /// 每条 (cmd, tool, endpoint) 与 dispatch 调用点直写同名二元组一致。
    /// sessions 随 import 分支拦截一并切 scan 主路径（scan_sessions 1:1：tool/limit
    /// 同名映射；分支拦截不变式=主路径已切仅拦分支，crystal --run 同款）。
    const G3_MCP_CHANNEL: &[(&str, &str, &str)] = &[
        ("search", "search_work_memory", "POST /api/search"),
        ("verify", "claims_check", "POST /api/claims_check"),
        ("graph", "graph_search", "POST /api/graph_search"),
        ("wiki", "wiki_list", "GET /api/wiki_list"),
        ("wiki", "wiki_read", "POST /api/wiki_read"),
        ("extract", "extract_memories", "POST /api/extract_memories"),
        ("crystal", "list_crystals", "GET /api/crystals"),
        ("kg", "kg_stats", "GET /api/stats"),
        ("briefing", "get_briefing", "GET /api/briefing"),
        ("sessions", "scan_sessions", "GET /api/session_scan"),
        ("doc-new", "add_document", "POST /api/add_document"),
        ("doc-write", "write_document", "POST /api/write_document"),
    ];

    /// G3 处置表（远程预检拦截面）增量：audit/entities 无对应工具面；export 落盘在
    /// 内核主机磁盘；sessions import 的 import_session 工具虽在但 --file 按主机盘
    /// 解析（跨机语义不成立）；queue/skill/ingest 运维面（queue_add/ingest_corpus
    /// 等身份面整面拒）；crystal --run 结晶入队端点无工具（沿 T3 forget 分支拦截
    /// 先例，无参主路径已切 list_crystals）。
    const G3_BLOCKED: &[&str] = &["audit", "export", "queue", "skill", "ingest", "entities",
        "doc-sync", "sessions import", "crystal --run"];

    /// 单请求捕获：起 n=1 汇，f 须恰好发一个请求；返回 (请求行, 请求体 JSON, 剥壳响应)。
    fn capture_one(f: impl FnOnce() -> Value) -> (String, Value, Value) {
        let (addr, sink) = http_sink(1);
        let v = with_test_base(&addr, f);
        let captured = sink.join().unwrap();
        let reqline = captured[0].lines().next().unwrap_or_default().to_string();
        let wire: Value = serde_json::from_str(captured[0].split("\r\n\r\n").nth(1).unwrap_or("")).unwrap();
        (reqline, wire, v)
    }

    /// G3 红→绿主证①：search 远端打 /mcp search_work_memory，参数与 schema 同名同型
    /// （top_n 数值、trim/timing/deep_rerank 布尔、mode 字符串）——请求体逐字复刻调用点。
    #[test]
    fn g3_remote_search_takes_mcp_channel_with_schema_args() {
        let q = "api-gateway 回调 schema";
        let (reqline, wire, v) = capture_one(|| post_or_mcp(true, "search_work_memory", "/api/search",
            json!({"query": q, "top_n": 3, "mode": "hybrid",
                "deep_rerank": false, "timing": true, "trim": true})));
        assert!(reqline.contains("POST /mcp "), "remote search 须打 /mcp，实际: {reqline}");
        assert_eq!(wire["method"], "tools/call");
        assert_eq!(wire["params"]["name"], "search_work_memory");
        let args = &wire["params"]["arguments"];
        assert_eq!(args["query"], q);
        assert_eq!(args["top_n"], json!(3), "top_n 须数值型（schema integer）");
        assert_eq!(args["mode"], "hybrid");
        assert_eq!(args["deep_rerank"], json!(false));
        assert_eq!(args["timing"], json!(true));
        assert_eq!(args["trim"], json!(true));
        assert_eq!(v["ok"], json!(true), "JSON-RPC 剥壳后应得端点 JSON: {v}");
    }

    /// G3 主证②：verify 双臂远端均打 claims_check——--file 臂 text+sentences+llm、
    /// 整段臂仅 text（schema：text 必填/sentences/llm 布尔）。
    #[test]
    fn g3_remote_verify_both_arms_take_claims_check() {
        let (reqline, wire, _) = capture_one(|| post_or_mcp(true, "claims_check", "/api/claims_check",
            json!({"text": "整篇报告文本", "sentences": true, "llm": true})));
        assert!(reqline.contains("POST /mcp "), "{reqline}");
        assert_eq!(wire["params"]["name"], "claims_check");
        assert_eq!(wire["params"]["arguments"]["text"], "整篇报告文本");
        assert_eq!(wire["params"]["arguments"]["sentences"], json!(true));
        assert_eq!(wire["params"]["arguments"]["llm"], json!(true));
        let (_, wire2, _) = capture_one(|| post_or_mcp(true, "claims_check", "/api/claims_check",
            json!({"text": "结论文本"})));
        assert_eq!(wire2["params"]["name"], "claims_check");
        assert_eq!(wire2["params"]["arguments"]["text"], "结论文本");
        assert!(wire2["params"]["arguments"].get("sentences").is_none(),
            "整段臂不得多发 sentences（与本地请求体同形）");
    }

    /// G3 主证③：graph/wiki read/wiki list/extract/kg/briefing/crystal 七命令远端通道
    /// 与参数映射——top_n 数值、entity 同名、doc_type 固定 design、days 透传（分发层
    /// GET 参数裸序列化不裁 schema 外参数，端点语义 days 暂未生效，远端同形）。
    #[test]
    fn g3_remote_graph_wiki_extract_kg_briefing_crystal_take_mcp() {
        let (_, wire, _) = capture_one(|| post_or_mcp(true, "graph_search", "/api/graph_search",
            json!({"query": "api-gateway", "top_n": 5})));
        assert_eq!(wire["params"]["name"], "graph_search");
        assert_eq!(wire["params"]["arguments"]["query"], "api-gateway");
        assert_eq!(wire["params"]["arguments"]["top_n"], json!(5), "top_n 须数值型");

        let (_, wire, _) = capture_one(|| get_or_mcp(true, "wiki_list", json!({}), "/api/wiki_list", &[]));
        assert_eq!(wire["params"]["name"], "wiki_list");
        assert_eq!(wire["params"]["arguments"], json!({}));

        let (_, wire, _) = capture_one(|| post_or_mcp(true, "wiki_read", "/api/wiki_read",
            json!({"entity": "api-gateway"})));
        assert_eq!(wire["params"]["name"], "wiki_read");
        assert_eq!(wire["params"]["arguments"]["entity"], "api-gateway");

        let (_, wire, _) = capture_one(|| post_or_mcp(true, "extract_memories", "/api/extract_memories",
            json!({"content": "萃取正文", "doc_type": "design"})));
        assert_eq!(wire["params"]["name"], "extract_memories");
        assert_eq!(wire["params"]["arguments"]["content"], "萃取正文");
        assert_eq!(wire["params"]["arguments"]["doc_type"], "design");

        let (_, wire, _) = capture_one(|| get_or_mcp(true, "kg_stats", json!({}), "/api/stats", &[]));
        assert_eq!(wire["params"]["name"], "kg_stats");
        assert_eq!(wire["params"]["arguments"], json!({}));

        let (_, wire, _) = capture_one(|| get_or_mcp(true, "get_briefing", json!({"days": "7"}),
            "/api/briefing", &[("days", "7".into())]));
        assert_eq!(wire["params"]["name"], "get_briefing");
        assert_eq!(wire["params"]["arguments"]["days"], "7", "days 透传（同本地查询串同形）");

        let (_, wire, _) = capture_one(|| get_or_mcp(true, "scan_sessions",
            json!({"tool": "zcode", "limit": "20"}), "/api/session_scan",
            &[("tool", "zcode".into()), ("limit", "20".into())]));
        assert_eq!(wire["params"]["name"], "scan_sessions");
        assert_eq!(wire["params"]["arguments"]["tool"], "zcode");
        assert_eq!(wire["params"]["arguments"]["limit"], "20",
            "limit 同名透传（GET 序列化后与本地查询串逐字节同形）");

        let (_, wire, _) = capture_one(|| get_or_mcp(true, "list_crystals", json!({}), "/api/crystals", &[]));
        assert_eq!(wire["params"]["name"], "list_crystals");
        assert_eq!(wire["params"]["arguments"], json!({}));
    }

    /// G3 主证④：doc-new/doc-write 远端打 add_document/write_document 知识库工具
    /// （规范条件核实：TOOLS 表确有二工具，参数 title/content/type/kb 与 file/content
    /// 同名同形；kb 模式 type=lib 判型仍在内核端点）。
    #[test]
    fn g3_remote_doc_new_write_take_kb_tools() {
        let (_, wire, _) = capture_one(|| post_or_mcp(true, "add_document", "/api/add_document",
            json!({"title": "评审规范", "content": "正文", "type": "note", "kb": true})));
        assert!(wire["params"]["name"] == "add_document");
        let args = &wire["params"]["arguments"];
        assert_eq!(args["title"], "评审规范");
        assert_eq!(args["content"], "正文");
        assert_eq!(args["type"], "note");
        assert_eq!(args["kb"], json!(true));
        let (_, wire2, _) = capture_one(|| post_or_mcp(true, "write_document", "/api/write_document",
            json!({"file": "lib-vol.md", "content": "新正文"})));
        assert_eq!(wire2["params"]["name"], "write_document");
        assert_eq!(wire2["params"]["arguments"]["file"], "lib-vol.md");
        assert_eq!(wire2["params"]["arguments"]["content"], "新正文");
    }

    /// G3 本地零变化锚（GET 类补齐）：remote=false 时 get_or_mcp 仍直打 GET /api/stats
    /// 裸查询（无 JSON-RPC 包壳）；POST 类本地锚见 t3_local_remember（同函数族）。
    #[test]
    fn g3_local_get_channel_unchanged_bare_api() {
        let (addr, sink) = http_sink(1);
        let v = with_test_base(&addr, || get_or_mcp(false, "kg_stats", json!({}), "/api/stats", &[]));
        assert_eq!(v["id"], "mem_t3");
        let captured = sink.join().unwrap();
        let reqline = captured[0].lines().next().unwrap_or_default();
        assert!(reqline.contains("GET /api/stats "), "本机形态须保持直打 GET /api/stats，实际: {reqline}");
        assert!(!captured[0].contains("POST /mcp"), "本机形态不得打 /mcp");
    }

    /// G3 处置表对齐锚（增量）：G3 通道面/拦截面与 mcp_tools:TOOLS 及命令注册表
    /// 一致；分支级拦截项（crystal --run）主词命令须同时出现在通道面（主路径已切、
    /// 仅分支拦截）；整命令拦截项不得出现在通道面。
    #[test]
    fn g3_disposition_tables_align_with_mcp_tools_and_registry() {
        for (cmd, tool, endpoint) in G3_MCP_CHANNEL {
            assert!(COMMANDS.iter().any(|c| c.name == *cmd), "通道面命令不在注册表: {cmd}");
            assert!(mcp_tools::TOOLS.iter().any(|(n, ep, _)| n == tool && ep == endpoint),
                "G3 通道映射漂移: {cmd} → {tool} → {endpoint}");
        }
        for name in G3_BLOCKED {
            let cmd = name.split_whitespace().next().unwrap_or(name);
            assert!(COMMANDS.iter().any(|c| c.name == cmd), "拦截面命令不在注册表: {name}");
            if !name.contains(' ') {
                assert!(!G3_MCP_CHANNEL.iter().any(|(c, _, _)| c == name),
                    "整命令拦截项 {name} 不得同时出现在通道面");
            } else {
                assert!(G3_MCP_CHANNEL.iter().any(|(c, _, _)| *c == cmd),
                    "分支级拦截项 {name} 的主词命令须在通道面（主路径已切仅分支拦）");
            }
        }
    }

    /// G3 拦截臂文案门：分型理由（跨机路径/主机落盘/运维面/无工具面）+ 已切通道命令
    /// 不得误拦 + crystal 主路径与 --run 分支处置分叉。
    #[test]
    fn g3_intercept_reasons_typed_and_channel_commands_not_blocked() {
        // 跨机语义不成立两例：文案须说明真实原因（不得谎称「无工具面」）
        let imp = remote_unavailable_note_for("sessions import", true, Locale::Zh)
            .unwrap_or_else(|| panic!("sessions import 远程须拦截"));
        assert!(imp.contains("主机"), "import 文案须点明 --file 按主机盘解析: {imp}");
        assert!(imp.contains("sessions"), "{imp}");
        let exp = remote_unavailable_note_for("export", true, Locale::Zh)
            .unwrap_or_else(|| panic!("export 远程须拦截"));
        assert!(exp.contains("主机"), "export 文案须点明落盘在主机: {exp}");
        // 无工具面/运维面四例
        for name in ["audit", "entities", "queue", "skill", "ingest"] {
            let note = remote_unavailable_note_for(name, true, Locale::Zh)
                .unwrap_or_else(|| panic!("{name} 远程须拦截"));
            assert!(note.contains("在远程薄客户端暂不可用（/api 通道未开放）"), "{name}: {note}");
            assert!(note.contains(name), "{name}: {note}");
            assert!(remote_unavailable_note_for(name, false, Locale::Zh).is_none(), "{name} 本机不得拦");
        }
        // crystal 分叉：--run 分支拦、无参主路径不拦
        assert!(remote_unavailable_note_for("crystal --run", true, Locale::Zh).is_some(), "crystal --run 远程须拦");
        assert!(remote_unavailable_note_for("crystal", true, Locale::Zh).is_none(), "crystal 主路径已切不拦");
        // G3+T3 已切通道命令全量不误拦
        for (cmd, _, _) in G3_MCP_CHANNEL {
            assert!(remote_unavailable_note_for(cmd, true, Locale::Zh).is_none(), "{cmd} 已切通道不得拦");
        }
    }

    /// G3 help 双通道描述同步：已切命令详情须点名 MCP 工具（语义行双通道）；
    /// 拦截命令详情须声明远程预检拦截；doc-new/doc-write 旧「仅本机可达」措辞须退役。
    #[test]
    fn g3_help_details_declare_dual_channel_and_blocks() {
        for (cmd, tool, _) in G3_MCP_CHANNEL {
            let one = render_help_one_for(cmd, Locale::Zh);
            assert!(one.contains(tool), "{cmd} 详情须点名工具 {tool}（双通道描述）: {one}");
        }
        for name in G3_BLOCKED {
            let cmd = name.split_whitespace().next().unwrap_or(name);
            let one = render_help_one_for(cmd, Locale::Zh);
            assert!(one.contains("远程薄客户端"), "{cmd} 详情须声明远程形态处置: {one}");
        }
        // 旧措辞退役：doc-new/doc-write 已切通道，不再声称「仅本机内核形态可达」
        for cmd in ["doc-new", "doc-write"] {
            let one = render_help_one_for(cmd, Locale::Zh);
            assert!(!one.contains("仅本机内核形态可达"), "{cmd} 已切通道，旧措辞须退役: {one}");
        }
    }

    // ═══ ：wiki gen/batch/topics、wiki-export、
    // doc-link/doc-unlink、eval 的处置表增量与通道测试（G3 同型）═══

    /// C6 处置表（切换通道面）增量：与 mcp_tools:TOOLS 对齐防漂移（工具改名/换端点
    /// 即红）。wiki_gen 为此处 mcp_tools 新挂工具；doc_link_supplement 既有工具，
    /// CLI doc-link/doc-unlink 与其端点/请求体本就 1:1（POST /api/doc_supplement）。
    const C6_MCP_CHANNEL: &[(&str, &str, &str)] = &[
        ("wiki", "wiki_gen", "POST /api/wiki_gen"),
        ("doc-link", "doc_link_supplement", "POST /api/doc_supplement"),
        ("doc-unlink", "doc_link_supplement", "POST /api/doc_supplement"),
    ];

    /// C6 处置表（远程预检拦截面）增量：wiki-export 导出落内核主机磁盘（export 同
    /// 性质）；wiki batch 候选端点 /api/wiki_top_entities 无工具面（分支级：wiki 主
    /// 路径 list/read/gen 已切）；wiki topics 的 MCP 工具面 wiki_topics 已开放但 CLI
    /// 渲染面在 commands.rs（此处红线外文件）未通道化（分支级）；eval 检索执行直打
    /// /api/search（评测引擎不走 MCP 通道，整命令拦——本机 release_check 走回环零影响）。
    const C6_BLOCKED: &[&str] = &["wiki-export", "wiki batch", "wiki topics", "eval"];

    /// C6 主证①：wiki gen 远端打 /mcp wiki_gen（entity/force 同名同形，force 布尔）；
    /// doc-link/doc-unlink 远端打 doc_link_supplement（action/child/parent/note 与
    /// 本地请求体逐字段同形——既有工具既有端点，CLI 侧只是换通道不换契约）。
    #[test]
    fn c6_remote_wiki_gen_and_doc_link_take_mcp_channel() {
        let (_, wire, v) = capture_one(|| post_or_mcp(true, "wiki_gen", "/api/wiki_gen",
            json!({"entity": "api-gateway", "force": true})));
        assert_eq!(wire["method"], "tools/call");
        assert_eq!(wire["params"]["name"], "wiki_gen");
        assert_eq!(wire["params"]["arguments"]["entity"], "api-gateway");
        assert_eq!(wire["params"]["arguments"]["force"], json!(true), "force 须布尔透传");
        assert_eq!(v["ok"], json!(true), "JSON-RPC 剥壳后应得端点 JSON: {v}");

        let (_, wire, _) = capture_one(|| post_or_mcp(true, "doc_link_supplement",
            "/api/doc_supplement",
            json!({"action": "register", "child": "增补篇.md", "parent": "母卷.md",
                "note": "v1.1 补充"})));
        assert_eq!(wire["params"]["name"], "doc_link_supplement");
        let args = &wire["params"]["arguments"];
        assert_eq!(args["action"], "register");
        assert_eq!(args["child"], "增补篇.md");
        assert_eq!(args["parent"], "母卷.md");
        assert_eq!(args["note"], "v1.1 补充");

        let (_, wire, _) = capture_one(|| post_or_mcp(true, "doc_link_supplement",
            "/api/doc_supplement", json!({"action": "unregister", "child": "增补篇.md"})));
        assert_eq!(wire["params"]["name"], "doc_link_supplement");
        assert_eq!(wire["params"]["arguments"]["action"], "unregister");
        assert_eq!(wire["params"]["arguments"]["child"], "增补篇.md");
    }

    /// C6 本地零变化锚：remote=false 时 wiki_gen/doc_link_supplement 通道函数本地分支
    /// 仍直打裸 /api（无 JSON-RPC 包壳、请求体逐字节同形）——切换清单里全部命令的
    /// 本地语义不变式。
    #[test]
    fn c6_local_wiki_gen_and_doc_link_unchanged_bare_api() {
        let (addr, sink) = http_sink(1);
        let v = with_test_base(&addr, || post_or_mcp(false, "wiki_gen", "/api/wiki_gen",
            json!({"entity": "api-gateway", "force": false})));
        assert_eq!(v["id"], "mem_t3");
        let captured = sink.join().unwrap();
        let reqline = captured[0].lines().next().unwrap_or_default();
        assert!(reqline.contains("POST /api/wiki_gen "), "本机形态须保持直打 /api/wiki_gen，实际: {reqline}");
        let wire: Value = serde_json::from_str(captured[0].split("\r\n\r\n").nth(1).unwrap_or("")).unwrap();
        assert!(wire.get("jsonrpc").is_none(), "本机请求体不得被 JSON-RPC 包壳: {wire}");
        assert_eq!(wire["entity"], "api-gateway");
        assert_eq!(wire["force"], json!(false));

        let (addr, sink) = http_sink(1);
        let v = with_test_base(&addr, || post_or_mcp(false, "doc_link_supplement",
            "/api/doc_supplement",
            json!({"action": "register", "child": "增补篇.md", "parent": "母卷.md", "note": ""})));
        assert_eq!(v["id"], "mem_t3");
        let captured = sink.join().unwrap();
        let reqline = captured[0].lines().next().unwrap_or_default();
        assert!(reqline.contains("POST /api/doc_supplement "), "本机形态须保持直打 /api/doc_supplement，实际: {reqline}");
        assert!(!captured[0].contains("POST /mcp"), "本机形态不得打 /mcp");
    }

    /// C6 处置表对齐锚（增量）：通道面 (cmd,tool,endpoint) ⊆ mcp_tools:TOOLS 且命令
    /// 在注册表；分支级拦截项（wiki batch/wiki topics）主词 wiki 须在通道面（主路径
    /// 已切仅分支拦）；整命令拦截项（wiki-export/eval）不得出现在通道面。
    #[test]
    fn c6_disposition_tables_align_with_mcp_tools_and_registry() {
        for (cmd, tool, endpoint) in C6_MCP_CHANNEL {
            assert!(COMMANDS.iter().any(|c| c.name == *cmd), "通道面命令不在注册表: {cmd}");
            assert!(mcp_tools::TOOLS.iter().any(|(n, ep, _)| n == tool && ep == endpoint),
                "C6 通道映射漂移: {cmd} → {tool} → {endpoint}");
        }
        for name in C6_BLOCKED {
            let cmd = name.split_whitespace().next().unwrap_or(name);
            assert!(COMMANDS.iter().any(|c| c.name == cmd), "拦截面命令不在注册表: {name}");
            if !name.contains(' ') {
                assert!(!C6_MCP_CHANNEL.iter().any(|(c, _, _)| c == name),
                    "整命令拦截项 {name} 不得出现在通道面");
            } else {
                assert!(C6_MCP_CHANNEL.iter().any(|(c, _, _)| *c == cmd),
                    "分支级拦截项 {name} 的主词命令须在通道面（主路径已切仅分支拦）");
            }
        }
    }

    /// C6 拦截臂文案门：分型理由如实（主机落盘/无工具面/工具面已开但 CLI 未通道化/
    /// 评测引擎不走 MCP）+ 仅远端拦 + 已切通道命令（wiki/doc-link/doc-unlink）不误拦。
    #[test]
    fn c6_intercept_reasons_typed_and_channel_commands_not_blocked() {
        let exp = remote_unavailable_note_for("wiki-export", true, Locale::Zh)
            .unwrap_or_else(|| panic!("wiki-export 远程须拦截"));
        assert!(exp.contains("主机"), "wiki-export 文案须点明导出落盘在主机: {exp}");
        let bat = remote_unavailable_note_for("wiki batch", true, Locale::Zh)
            .unwrap_or_else(|| panic!("wiki batch 远程须拦截"));
        assert!(bat.contains("wiki_top_entities") && bat.contains("无 MCP 工具面"),
            "wiki batch 文案须点明候选端点无工具面: {bat}");
        let top = remote_unavailable_note_for("wiki topics", true, Locale::Zh)
            .unwrap_or_else(|| panic!("wiki topics 远程须拦截"));
        assert!(top.contains("wiki_topics") && top.contains("已开放"),
            "wiki topics 文案须指路 MCP 工具面（不得谎称无工具面）: {top}");
        let ev = remote_unavailable_note_for("eval", true, Locale::Zh)
            .unwrap_or_else(|| panic!("eval 远程须拦截"));
        assert!(ev.contains("/api/search"), "eval 文案须点明检索直打 /api/search: {ev}");
        for name in C6_BLOCKED {
            let note = remote_unavailable_note_for(name, true, Locale::Zh).unwrap_or_else(|| panic!("{name} 须拦"));
            assert!(note.contains("在远程薄客户端暂不可用（/api 通道未开放）"), "{name}: {note}");
            assert!(remote_unavailable_note_for(name, false, Locale::Zh).is_none(), "{name} 本机形态不得拦截");
        }
        // 已切通道命令全量不误拦（整词匹配：拦的是 "wiki batch" 不是 "wiki"）
        for (cmd, _, _) in C6_MCP_CHANNEL {
            assert!(remote_unavailable_note_for(cmd, true, Locale::Zh).is_none(), "{cmd} 已切通道不得拦");
        }
        assert!(remote_unavailable_note_for("crystal --run", true, Locale::Zh).is_some(),
            "G3 分支拦截不因 C6 扩面回退");
    }

    /// C6 help 双通道描述同步：已切命令详情须点名 MCP 工具；拦截命令详情须声明远程
    /// 形态处置（wiki-export 整命令、wiki 分支级 batch/topics、eval）。
    #[test]
    fn c6_help_details_declare_dual_channel_and_blocks() {
        for (cmd, tool, _) in C6_MCP_CHANNEL {
            let one = render_help_one_for(cmd, Locale::Zh);
            assert!(one.contains(tool), "{cmd} 详情须点名工具 {tool}（双通道描述）: {one}");
        }
        for name in C6_BLOCKED {
            let cmd = name.split_whitespace().next().unwrap_or(name);
            let one = render_help_one_for(cmd, Locale::Zh);
            assert!(one.contains("远程薄客户端"), "{cmd} 详情须声明远程形态处置: {one}");
        }
        // wiki 详情旧措辞退役：gen 已切通道，不再声称 gen 走 /api 面暂未开放
        let wiki = render_help_one_for("wiki", Locale::Zh);
        assert!(wiki.contains("wiki_gen"), "wiki 详情须点名 wiki_gen 工具: {wiki}");
        assert!(!wiki.contains("gen/batch/topics 走 /api 面，远程薄客户端形态暂未开放"),
            "wiki 旧措辞（gen 暂未开放）须退役: {wiki}");
    }

    /// C6 --trim 吞值修复锚：`search --trim 查询词` 解析后 trim=true 且 query=查询词
    /// （旧行为 trim 吞值 → query 丢失只剩 usage 报错）；后置 --trim 不吞尾；布尔旗标
    /// 通道参数透传（search_request_body 组装 trim/query 同源消费解析结果）。
    #[test]
    fn c6_trim_bool_flag_does_not_eat_query() {
        // 前置形态：--trim 后随查询词——旧解析把查询词吞成 trim 的值
        let a = parse(&["--trim".to_string(), "查询词".to_string()]);
        assert!(a.flag("trim"), "--trim 须解析为布尔旗标");
        assert_eq!(a.opt("trim"), None, "布尔旗标不得携带吞来的值");
        assert_eq!(a.pos(0), "查询词", "查询词不得被 --trim 吞掉");
        // 后置形态：查询词在前、--trim 收尾（评测/脚本常用形态）
        let b = parse(&["路由匹配".to_string(), "--trim".to_string()]);
        assert!(b.flag("trim"));
        assert_eq!(b.pos(0), "路由匹配");
        // 通道参数透传：解析结果 → search_request_body 的 trim/query 同源接线
        //（dispatch 调用点即此形态：trim 布尔透传、query 用 pos(0)）
        let body = search_request_body(a.pos(0), 5, "hybrid", false, false, a.flag("trim"));
        assert_eq!(body["trim"], json!(true), "trim 须布尔透传进通道参数");
        assert_eq!(body["query"], "查询词", "query 须来自查询词（旧吞值行为下此处丢失）");
        assert_eq!(body["top_n"], json!(5));
        // 关闭形态：不带 --trim 时 body.trim=false（schema 缺省 false 同语义）
        let body2 = search_request_body("q", 3, "bm25", true, false, false);
        assert_eq!(body2["trim"], json!(false));
        assert_eq!(body2["deep_rerank"], json!(true));
    }
}

// ═══ ：CLI 未知 flag 运行时告警（B10 插曲根因修复）═══
//
// 三层防线：① unknown_flag_warnings 纯函数（2 未知+1 已知→恰 2 行；全已知→空）；
// ② parse→flag_names→警告的接线契约（不 die、不动 pos）；③ 防漂移 lint——
// include_str! 扫描各命令源文件的 .opt( / .flag( 字面量调用点，断言全部 ⊆
// KNOWN_FLAGS 注册表（新加 flag 忘记登记时测试红，提示去注册表补行）。
#[cfg(test)]
mod c2_unknown_flag_tests {
    use super::*;

    /// C2-①：2 个未知 flag + 1 个已知 → 警告恰好 2 行，各含旗标名与旧二进制提示语
    #[test]
    fn c2_unknown_flag_warnings_two_unknown_one_known() {
        let provided = ["totally-unknown".to_string(), "set".to_string(), "another-bogus".to_string()];
        let w = unknown_flag_warnings_for(&provided, Locale::Zh);
        assert_eq!(w.len(), 2, "恰好 2 行警告: {w:?}");
        assert!(w[0].contains("--totally-unknown") && w[0].contains("未知的参数"), "{:?}", w[0]);
        assert!(w[1].contains("--another-bogus") && w[1].contains("未知的参数"), "{:?}", w[1]);
        // B10 插曲场景文案锚：必须提示「旧二进制跑新参数」这一头号根因
        assert!(w[0].contains("旧二进制"), "警告须点名旧二进制误用场景: {:?}", w[0]);
        assert!(!w.iter().any(|l| l.contains("--set")), "已知旗标不得告警: {w:?}");
        let w_en = unknown_flag_warnings_for(&provided, Locale::En);
        assert_eq!(w_en.len(), 2);
        assert!(w_en[0].contains("--totally-unknown") && w_en[0].contains("Unknown flag"));
    }

    /// C2-①：全已知（KNOWN_FLAGS 全集 + BOOL_FLAGS 全集）→ 空
    /// （BOOL_FLAGS ⊆ KNOWN_FLAGS 顺带锚住 backlog/dry-run 两个间接消费旗标在册）
    #[test]
    fn c2_known_flags_yield_no_warnings() {
        let known: Vec<String> = KNOWN_FLAGS.iter().map(|s| s.to_string()).collect();
        assert!(unknown_flag_warnings(&known).is_empty(), "注册表全集零警告");
        let bools: Vec<String> = BOOL_FLAGS.iter().map(|s| s.to_string()).collect();
        assert!(unknown_flag_warnings(&bools).is_empty(),
            "BOOL_FLAGS 全集须 ⊆ KNOWN_FLAGS: {bools:?}");
        // 空输入与重复旗标：空→空；重复按收到次数逐条告警（对齐「对收到的每个」口径）
        assert!(unknown_flag_warnings(&[]).is_empty());
        let dup = ["no-such".to_string(), "no-such".to_string()];
        assert_eq!(unknown_flag_warnings(&dup).len(), 2);
    }

    /// C2-②：parse 接线契约——非 BOOL 未知旗标（吞值与否两种形态）与已知值参混排，
    /// flag_names 恰好收到 3 个键、警告恰好 2 行；位置参数不受影响（兼容锚：解析行为不变）
    #[test]
    fn c2_parse_wiring_collects_flag_names_for_warnings() {
        // eval lint --totally-unknown-flag 异常场景（旗标收尾，吞不到值）+ --set 150 值参
        let a = parse(&["lint".to_string(), "--totally-unknown".to_string(),
            "--set".to_string(), "150".to_string(), "--another-bogus".to_string()]);
        assert_eq!(a.pos(0), "lint");
        assert_eq!(a.opt("set"), Some("150"), "已知旗标解析行为逐字节不变");
        let fresh_case = parse(&["search".into(), "--fresh".into(), "ERR_RESET".into()]);
        assert!(fresh_case.flag("fresh"));
        assert_eq!(fresh_case.pos(1), "ERR_RESET", "--fresh 为布尔旗标，不得吞掉紧随查询词");
        let warns = unknown_flag_warnings(&a.flag_names());
        assert_eq!(warns.len(), 2, "{warns:?}");
        // 吞值形态：未知旗标后随非 -- 词被吞成值（既有解析行为），键仍进 opts 仍被告警
        // （经 flag_names 断言而非 .opt( 调用点——未登记名不得出现在字面量调用点，防 lint 误报）
        let b = parse(&["x".to_string(), "--mystery".to_string(), "value".to_string()]);
        assert!(b.flag_names().contains(&"mystery".to_string()), "{:?}", b.flag_names());
        assert_eq!(unknown_flag_warnings(&b.flag_names()).len(), 1);
        // 短参 -n 已知不告警；--k=v 形态按 = 前的 k 查表
        let c = parse(&["q".to_string(), "-n".to_string(), "3".to_string(),
            "--mode=vector".to_string(), "--bogus=1".to_string()]);
        let warns_c = unknown_flag_warnings(&c.flag_names());
        assert_eq!(warns_c.len(), 1, "仅 --bogus 告警（-n/--mode 已知）: {warns_c:?}");
        assert!(warns_c[0].contains("--bogus"), "{:?}", warns_c[0]);
    }

    /// C2-③ 防漂移 lint：include_str! 各命令源文件，扫描 .opt("…") / .flag("…") 字面量
    /// 调用点，断言全部 ⊆ KNOWN_FLAGS。新加 flag 忘记登记 → 本测试红，提示补行。
    /// （eval.rs 等是同目录平级模块（mod eval;），mcp_tools/session_scan 已迁至共享 crate，
    /// 不在 flag 扫描面；include_str! 路径相对本文件。）

    /// 扫描面：cli 模块树全部同目录源文件（client/questions 现无 flag，纳入防未来漏登记）
    const C2_FLAG_SOURCES: &[(&str, &str)] = &[
        ("main.rs", include_str!("main.rs")),
        ("client.rs", include_str!("client.rs")),
        ("commands.rs", include_str!("commands.rs")),
        ("connect.rs", include_str!("connect.rs")),
        ("eval.rs", include_str!("eval.rs")),
        ("hook.rs", include_str!("hook.rs")),
        ("questions.rs", include_str!("questions.rs")),
        ("setup.rs", include_str!("setup.rs")),
        ("token.rs", include_str!("token.rs")),
        ("upgrade.rs", include_str!("upgrade.rs")),
    ];

    /// 字面量调用点扫描（test-local：needle 经 format! 拼装，避免扫描器源码里的
    /// needle 字面量在扫描 main.rs 时自匹配出垃圾名）。扫描前剥离 // 行注释
    /// （含 ///、//!）——注释里提及 .opt( 形态的说明文字不算调用点，防文档措辞误报。
    fn c2_scan_flag_call_sites(src: &str) -> Vec<String> {
        let code: String = src.lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>().join("\n");
        let needles = [format!(".{}(\"", "opt"), format!(".{}(\"", "flag")];
        let mut names = vec![];
        for needle in needles {
            let mut from = 0usize;
            while let Some(rel) = code[from..].find(needle.as_str()) {
                let start = from + rel + needle.len();
                from = start; // 先推进再取值，防空串名死循环
                match code[start..].find('"') {
                    Some(end) if end > 0 => names.push(code[start..start + end].to_string()),
                    Some(_) => {} // 空串调用点跳过
                    None => break, // 引号不闭合（拼接形态），此 needle 收工
                }
            }
        }
        names
    }

    #[test]
    fn c2_all_source_flag_call_sites_registered_in_known_flags() {
        let mut all: Vec<String> = vec![];
        for (name, src) in C2_FLAG_SOURCES {
            let found = c2_scan_flag_call_sites(src);
            assert!(!found.is_empty() || *name == "client.rs" || *name == "questions.rs",
                "{name} 扫描到 0 个 flag 调用点——扫描器或文件内容异常");
            all.extend(found);
        }
        // 扫描器健全性锚：调用点总量足够多，且含各文件代表旗标（证明对应文件被实扫，
        // 防 include_str! 路径失效导致扫描静默空转、lint 沦为恒绿摆设）
        assert!(all.len() >= 60, "字面量 flag 调用点数量异常（{}）——扫描器失效?", all.len());
        for probe in ["register-expected", "trap-lenient", "top-n",   // eval.rs 专属
                      "repin",                                        // connect.rs 专属
                      "spaces", "viewer",                             // token.rs 专属
                      "rebuild",                                      // commands.rs 专属
                      "event",                                        // hook.rs 专属
                      "server",                                       // setup.rs 专属
                      "event-date", "on-dup"] {                       // main.rs 专属
            assert!(all.iter().any(|f| f == probe), "扫描结果须含 {probe}（证明代表文件被实扫）");
        }
        let unregistered: Vec<&String> = all.iter()
            .filter(|f| !KNOWN_FLAGS.contains(&f.as_str())).collect();
        assert!(unregistered.is_empty(),
            "发现未登记 KNOWN_FLAGS 的 flag 调用点 {unregistered:?}——请到 main.rs KNOWN_FLAGS 注册表补行（C2 防漂移）");
    }

    /// C2-③ 补充：注册表自身卫生——无重复、无空名（防手滑登记坏行稀释查表语义）
    #[test]
    fn c2_known_flags_registry_hygiene() {
        let mut seen = std::collections::HashSet::new();
        for f in KNOWN_FLAGS {
            assert!(!f.is_empty(), "注册表不得含空名");
            assert!(seen.insert(*f), "KNOWN_FLAGS 重复登记: {f}");
        }
    }

    #[test]
    fn infer_tool_from_path_cases() {
        use std::path::Path;
        assert_eq!(infer_tool_from_path(Path::new("/Users/x/.gemini/antigravity/brain/abc/.system_generated/logs/transcript.jsonl")), "antigravity");
        assert_eq!(infer_tool_from_path(Path::new("/Users/x/Library/Application Support/Cindy/pi-agent-home/sessions/s1.jsonl")), "cindy");
        assert_eq!(infer_tool_from_path(Path::new("/Users/x/Library/Application Support/CindyGlobal/codex-home/sessions/rollout-1.jsonl")), "cindy");
        assert_eq!(infer_tool_from_path(Path::new("/Users/x/.codex/sessions/2026/12/08/rollout-abc.jsonl")), "codex");
        assert_eq!(infer_tool_from_path(Path::new("/Users/x/.zcode/cli/rollout/model-io-sess_1.jsonl")), "zcode");
        assert_eq!(infer_tool_from_path(Path::new("sqlite:///Users/x/.zcode/cli/db/db.sqlite#sess_1")), "zcode");
        assert_eq!(infer_tool_from_path(Path::new("sqlite:///Users/x/.local/share/opencode/opencode.db#ses_1")), "opencode");
        assert_eq!(infer_tool_from_path(Path::new("/Users/x/.gemini/tmp/proj/chats/session-gem1.json")), "gemini_cli");
        assert_eq!(infer_tool_from_path(Path::new("/Users/x/.cursor/projects/proj/agent-transcripts/c1.jsonl")), "cursor");
        assert_eq!(infer_tool_from_path(Path::new("/tmp/other.jsonl")), "custom");
    }
}

fn infer_tool_from_path(path: &std::path::Path) -> &'static str {
    let s = path.to_string_lossy();
    let name = path.file_name().and_then(|x| x.to_str()).unwrap_or("");
    if name == "transcript.jsonl" || s.contains("/antigravity/") {
        "antigravity"
    } else if s.contains("/Cindy") || s.contains("/cindy") {
        "cindy"
    } else if s.contains("/opencode/") || s.contains("opencode.db") {
        "opencode"
    } else if s.contains("/.gemini/tmp/") {
        "gemini_cli"
    } else if s.contains("/.cursor/projects/") || s.contains("/agent-transcripts/") {
        "cursor"
    } else if name.starts_with("rollout-") || s.contains("/.codex/") {
        "codex"
    } else if name.starts_with("model-io-") || s.contains("/.zcode/") {
        "zcode"
    } else if s.contains("/.claude/") {
        "claude_code"
    } else if s.contains("/.openclaw/") {
        "openclaw"
    } else {
        "custom"
    }
}

struct LocalSessionTarget {
    tool: String,
    path: std::path::PathBuf,
    sid: String,
    cwd: String,
    title: String,
}

#[derive(Debug, PartialEq, Eq)]
enum DocSyncOp {
    Unchanged,
    PullFromServer,
    PushToServer,
    Conflict,
}

fn sha256_hex(text: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(text.as_bytes());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Three-way optimistic-lock sync planner for `type=lib` Markdown documents.
fn plan_doc_sync(
    local_docs: &std::collections::BTreeMap<String, String>,
    remote_docs: &std::collections::BTreeMap<String, String>,
    last_synced_hashes: &std::collections::BTreeMap<String, String>,
) -> std::collections::BTreeMap<String, DocSyncOp> {
    let mut keys = std::collections::BTreeSet::new();
    keys.extend(local_docs.keys().cloned());
    keys.extend(remote_docs.keys().cloned());
    let mut plan = std::collections::BTreeMap::new();
    for k in keys {
        let l_hash = local_docs.get(&k).map(|s| sha256_hex(s));
        let r_hash = remote_docs.get(&k).map(|s| sha256_hex(s));
        let base_hash = last_synced_hashes.get(&k).cloned();
        let op = match (l_hash, r_hash, base_hash) {
            (Some(lh), Some(rh), _) if lh == rh => DocSyncOp::Unchanged,
            (None, Some(_), _) => DocSyncOp::PullFromServer,
            (Some(_), None, _) => DocSyncOp::PushToServer,
            (Some(lh), Some(rh), Some(bh)) => {
                if lh == bh && rh != bh {
                    DocSyncOp::PullFromServer
                } else if rh == bh && lh != bh {
                    DocSyncOp::PushToServer
                } else {
                    DocSyncOp::Conflict
                }
            }
            (Some(_), Some(_), None) => DocSyncOp::Conflict,
            (None, None, _) => DocSyncOp::Unchanged,
        };
        plan.insert(k, op);
    }
    plan
}

fn is_safe_sync_filename(name: &str) -> bool {
    !name.is_empty()
        && name.ends_with(".md")
        && !name.starts_with('.')
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
}

fn fetch_remote_lib_docs() -> std::collections::BTreeMap<String, String> {
    let mut remote_docs = std::collections::BTreeMap::new();
    let mut offset = 0usize;
    for _ in 0..50 {
        let list = get(
            "/api/v2/sources",
            &[
                ("lib", "1".into()),
                ("limit", "200".into()),
                ("offset", offset.to_string()),
            ],
        );
        let Some(arr) = list["sources"].as_array() else {
            break;
        };
        if arr.is_empty() {
            break;
        }
        for item in arr {
            if item["lib"].as_bool() == Some(false) {
                continue;
            }
            if let Some(file) = item["file"].as_str().filter(|f| is_safe_sync_filename(f)) {
                let detail = get(&format!("/api/v2/sources/{}", client::urlencode(file)), &[]);
                if let Some(body) = detail["content"].as_str() {
                    remote_docs.insert(file.to_string(), body.to_string());
                }
            }
        }
        offset += arr.len();
        let total = list["total"].as_u64().unwrap_or(0) as usize;
        if offset >= total {
            break;
        }
    }
    remote_docs
}

fn is_safe_wiki_filename(entity: &str) -> bool {
    let e = entity.trim();
    !e.is_empty()
        && !e.starts_with('.')
        && !e.contains('/')
        && !e.contains('\\')
        && !e.contains("..")
        && !e.contains('\0')
}

/// Format a wiki Markdown page with escaped Obsidian-compatible YAML frontmatter and `[[WikiLinks]]`
/// for referenced entities outside fenced code blocks.
fn render_wiki_obsidian_md(entity: &str, content: &str, all_entities: &[String]) -> String {
    let escaped_title = entity
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', " ")
        .replace('\r', " ");
    let mut out = if content.trim_start().starts_with("---\n") {
        content.to_string()
    } else {
        format!("---\ntitle: \"{escaped_title}\"\nsource: shutong-wiki\n---\n\n{content}")
    };
    // Scan only prose lines outside fenced code blocks.
    let mut prose_lines: Vec<&str> = Vec::new();
    let mut in_fence = false;
    for line in content.lines() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if !in_fence {
            prose_lines.push(line);
        }
    }
    let prose_lower = prose_lines.join("\n").to_lowercase();
    let mut related: Vec<String> = Vec::new();
    for other in all_entities {
        let ot = other.trim();
        if ot.is_empty() || ot.eq_ignore_ascii_case(entity) || ot.chars().count() < 2 {
            continue;
        }
        let link = format!("[[{ot}]]");
        if out.contains(&link) {
            continue;
        }
        if prose_lower.contains(&ot.to_lowercase()) && related.len() < 12 {
            related.push(link);
        }
    }
    let has_related_heading = out.lines().any(|l| l.trim() == "## Related");
    if !related.is_empty() && !has_related_heading {
        out.push_str("\n\n## Related\n");
        for link in related {
            out.push_str(&format!("- {link}\n"));
        }
    }
    out
}

fn sync_wiki_dir(dir: &std::path::Path, dry_run: bool) -> Value {
    let wiki_dir = dir.join("wiki");
    if !dry_run {
        if let Err(e) = std::fs::create_dir_all(&wiki_dir) {
            die(&format!("create wiki sync dir failed: {e}"));
        }
    }
    let state_path = dir.join(".shutong-wiki-sync-state.json");
    let mut state: std::collections::BTreeMap<String, String> = std::fs::read_to_string(&state_path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();

    let list_val = get("/api/wiki_list", &[]);
    let entries = list_val.as_array().cloned().unwrap_or_default();
    let all_entities: Vec<String> = entries
        .iter()
        .filter_map(|e| e["entity"].as_str().map(str::to_string))
        .filter(|e| is_safe_wiki_filename(e))
        .collect();

    let mut remote_docs = std::collections::BTreeMap::new();
    for ent in &all_entities {
        let detail = post("/api/wiki_read", json!({"entity": ent}));
        if detail["found"].as_bool() == Some(true) {
            if let Some(body) = detail["content"].as_str() {
                let fname = format!("{ent}.md");
                if is_safe_sync_filename(&fname) {
                    remote_docs.insert(fname, render_wiki_obsidian_md(ent, body, &all_entities));
                }
            }
        }
    }

    let mut local_docs = std::collections::BTreeMap::new();
    if let Ok(rd) = std::fs::read_dir(&wiki_dir) {
        for ent in rd.flatten() {
            let p = ent.path();
            if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                if is_safe_sync_filename(name) {
                    if let Ok(body) = std::fs::read_to_string(&p) {
                        local_docs.insert(name.to_string(), body);
                    }
                }
            }
        }
    }

    let plan = plan_doc_sync(&local_docs, &remote_docs, &state);
    let mut pulled = 0usize;
    let mut skipped_local = 0usize;
    let mut conflicts = 0usize;
    let mut failed = 0usize;
    for (file, op) in &plan {
        match op {
            DocSyncOp::Unchanged => {}
            DocSyncOp::PullFromServer => {
                if let Some(body) = remote_docs.get(file) {
                    if !dry_run {
                        if let Err(e) = std::fs::write(wiki_dir.join(file), body) {
                            eprintln!("❌ write wiki failed ({file}): {e}");
                            failed += 1;
                            continue;
                        }
                        state.insert(file.clone(), sha256_hex(body));
                    }
                    pulled += 1;
                }
            }
            DocSyncOp::PushToServer => {
                // Wiki pages are derived projections on the server; preserve local edits without overwriting.
                skipped_local += 1;
            }
            DocSyncOp::Conflict => {
                eprintln!("⚠️ wiki sync conflict (skipped, never overwritten): {file}");
                conflicts += 1;
            }
        }
    }
    if !dry_run {
        let state_json = serde_json::to_string_pretty(&state).unwrap_or_default();
        if let Err(e) = std::fs::write(&state_path, state_json) {
            die(&format!("save wiki sync state failed: {e}"));
        }
    }
    json!({"pulled": pulled, "skipped_local": skipped_local, "conflicts": conflicts, "failed": failed})
}

fn doc_sync_cmd(a: &Args) {
    let dir = std::path::PathBuf::from(a.opt("dir").unwrap_or("./shutong-docs"));
    let dry_run = a.flag("dry-run");
    let sync_wiki = a.flag("wiki");
    if let Err(e) = std::fs::create_dir_all(&dir) {
        die(&format!("create sync dir failed: {e}"));
    }
    let state_path = dir.join(".shutong-sync-state.json");
    let mut state: std::collections::BTreeMap<String, String> = std::fs::read_to_string(&state_path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();

    let mut local_docs = std::collections::BTreeMap::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for ent in entries.flatten() {
            let p = ent.path();
            if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                if is_safe_sync_filename(name) {
                    if let Ok(body) = std::fs::read_to_string(&p) {
                        local_docs.insert(name.to_string(), body);
                    }
                }
            }
        }
    }

    let remote_docs = fetch_remote_lib_docs();
    let plan = plan_doc_sync(&local_docs, &remote_docs, &state);
    let mut pulled = 0usize;
    let mut pushed = 0usize;
    let mut conflicts = 0usize;
    let mut failed = 0usize;
    for (file, op) in &plan {
        match op {
            DocSyncOp::Unchanged => {}
            DocSyncOp::PullFromServer => {
                if !is_safe_sync_filename(file) {
                    continue;
                }
                if let Some(body) = remote_docs.get(file) {
                    if !dry_run {
                        if let Err(e) = std::fs::write(dir.join(file), body) {
                            eprintln!("❌ write failed ({file}): {e}");
                            failed += 1;
                            continue;
                        }
                        state.insert(file.clone(), sha256_hex(body));
                    }
                    pulled += 1;
                }
            }
            DocSyncOp::PushToServer => {
                if let Some(body) = local_docs.get(file) {
                    if !dry_run {
                        if remote_docs.contains_key(file) {
                            post_checked("/api/write_document", json!({"file": file, "content": body}));
                        } else {
                            let title = file.trim_end_matches(".md");
                            post_checked("/api/add_document", json!({"title": title, "content": body, "kb": true}));
                        }
                        state.insert(file.clone(), sha256_hex(body));
                    }
                    pushed += 1;
                }
            }
            DocSyncOp::Conflict => {
                eprintln!("⚠️ sync conflict (skipped, never overwritten): {file}");
                conflicts += 1;
            }
        }
    }
    if !dry_run {
        let state_json = serde_json::to_string_pretty(&state).unwrap_or_default();
        if let Err(e) = std::fs::write(&state_path, state_json) {
            die(&format!("save sync state failed: {e}"));
        }
    }
    let wiki_summary = if sync_wiki {
        Some(sync_wiki_dir(&dir, dry_run))
    } else {
        None
    };
    let mut out = json!({"ok": failed == 0, "dry_run": dry_run, "pulled": pulled, "pushed": pushed, "conflicts": conflicts, "failed": failed});
    if let Some(ws) = wiki_summary {
        out["wiki"] = ws;
    }
    println!("{}", pretty(&out));
}

#[cfg(test)]
mod t42_doc_sync_tests {
    use super::*;

    #[test]
    fn t71_render_wiki_obsidian_md_adds_frontmatter_and_wikilinks() {
        let md = render_wiki_obsidian_md(
            "Flat\"Index",
            "Uses SqliteWal for storage and mentions FlatIndex.\n```\nHiddenEnt\n```",
            &["Flat\"Index".to_string(), "SqliteWal".to_string(), "HiddenEnt".to_string()],
        );
        assert!(md.starts_with("---\ntitle: \"Flat\\\"Index\"\nsource: shutong-wiki\n---"), "{md}");
        assert!(md.contains("[[SqliteWal]]"));
        assert!(!md.contains("[[HiddenEnt]]"), "must ignore fenced code blocks: {md}");
        assert!(!md.contains("[[Flat\"Index]]"), "should not self-link");
    }

    #[test]
    fn sync_filename_guard_rejects_traversal_and_hidden_files() {
        assert!(is_safe_sync_filename("guide.md"));
        assert!(is_safe_sync_filename("架构说明.md"));
        assert!(!is_safe_sync_filename("../escape.md"));
        assert!(!is_safe_sync_filename("sub/doc.md"));
        assert!(!is_safe_sync_filename("sub\\doc.md"));
        assert!(!is_safe_sync_filename(".hidden.md"));
        assert!(!is_safe_sync_filename("notes.txt"));
        assert!(!is_safe_sync_filename(""));
    }

    #[test]
    fn plan_doc_sync_handles_pull_push_unchanged_and_three_way_conflict() {
        let mut local = std::collections::BTreeMap::new();
        let mut remote = std::collections::BTreeMap::new();
        let mut base = std::collections::BTreeMap::new();

        local.insert("same.md".into(), "v1".into());
        remote.insert("same.md".into(), "v1".into());
        base.insert("same.md".into(), sha256_hex("v1"));

        local.insert("pull.md".into(), "v1".into());
        remote.insert("pull.md".into(), "v2_remote".into());
        base.insert("pull.md".into(), sha256_hex("v1"));

        local.insert("push.md".into(), "v2_local".into());
        remote.insert("push.md".into(), "v1".into());
        base.insert("push.md".into(), sha256_hex("v1"));

        local.insert("conflict.md".into(), "v2_local".into());
        remote.insert("conflict.md".into(), "v2_remote".into());
        base.insert("conflict.md".into(), sha256_hex("v1"));

        let plan = plan_doc_sync(&local, &remote, &base);
        assert_eq!(plan["same.md"], DocSyncOp::Unchanged);
        assert_eq!(plan["pull.md"], DocSyncOp::PullFromServer);
        assert_eq!(plan["push.md"], DocSyncOp::PushToServer);
        assert_eq!(plan["conflict.md"], DocSyncOp::Conflict);
    }
}

#[cfg(test)]
mod i18n_flag_tests {
    use super::*;

    #[test]
    fn extract_cli_lang_handles_leading_and_trailing_forms() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();

        assert_eq!(
            extract_cli_lang(&s(&["--lang", "zh", "search", "foo"])),
            (Some("zh".into()), s(&["search", "foo"]))
        );
        assert_eq!(
            extract_cli_lang(&s(&["--lang=en-US", "--help"])),
            (Some("en-US".into()), s(&["--help"]))
        );
        assert_eq!(
            extract_cli_lang(&s(&["setup", "--lang", "zh-CN"])),
            (Some("zh-CN".into()), s(&["setup", "--lang", "zh-CN"]))
        );
        assert_eq!(
            extract_cli_lang(&s(&["search", "q", "--lang=zh"])),
            (Some("zh".into()), s(&["search", "q", "--lang=zh"]))
        );
        assert_eq!(
            extract_cli_lang(&s(&["--lang", "en", "search", "--lang=zh"])),
            (Some("zh".into()), s(&["search", "--lang=zh"]))
        );
        assert_eq!(
            extract_cli_lang(&s(&["search", "--lang"])),
            (None, s(&["search", "--lang"]))
        );
    }

    #[test]
    fn bilingual_help_en_has_zero_cjk() {
        let has_cjk = |s: &str| s.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c));
        let all_en = render_help_all_for(Locale::En);
        assert!(!has_cjk(&all_en), "English help_all must contain zero CJK:\n{all_en}");
        for c in COMMANDS {
            let one_en = render_help_one_for(c.name, Locale::En);
            assert!(!has_cjk(&one_en), "English help for `{}` must contain zero CJK:\n{one_en}", c.name);
        }
        let unknown_en = render_help_one_for("no-such-cmd", Locale::En);
        assert!(!has_cjk(&unknown_en), "English unknown help must contain zero CJK:\n{unknown_en}");
    }
}
