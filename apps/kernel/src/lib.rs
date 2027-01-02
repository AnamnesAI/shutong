//! Shutong v7 内核（V7-1）：读 shutong export 产物，提供三条检索链
//!
//! 子命令（在仓库任意目录运行，支持 ST_HOME / ST_KERNEL_DB 覆盖）：
//! st-kernel import <export_dir> 一次性迁移：memories/kg JSONL → kernel.db
//! （标题+内容用 gguf 现场嵌入，向量存 BLOB）
//! st-kernel search <查询> L0 块检索：gguf 查询向量 × kernel.db chunks 活表余弦 top-5
//! st-kernel recall <查询> L1 记忆检索：查询向量 × memories 向量 BLOB 余弦 top-5
//! st-kernel kg <查询> 图谱检索：实体语义 top-5 + 各自 1 跳邻居（kg_relations）
//! st-kernel stats kernel.db 计数
//!
//! 数据源（PLAN 红线：不发明新数据格式）：
//! memories.jsonl / kg_entities.jsonl / kg_relations.jsonl（shutong export）
//! models/Qwen3-Embedding-0.6B-Q4_K_M-imat.gguf（mmap）
//! kernel.db（本程序生成的 Rust 侧缓存库：BLOB 向量为 f32 LE ×1024）
pub(crate) use rusqlite::Connection;
pub(crate) use std::path::Path;
pub(crate) mod http;
pub(crate) mod memory;
#[path = "bin/governance/mod.rs"]
pub(crate) mod governance;
pub(crate) use shutong_client::mcp_tools;

// ═══ 结构重构：单体拆分模块树（骨架）═══
// 纪律：模块文件头 `use crate:*;` + 根部 glob 重导出 = 保持单文件时代「全可见」语义；
// 搬移纯结构零行为变化；可见性收紧（去 glob）留 。serve 与路由表永久驻留本文件（组合根）。
pub(crate) mod api_err;
pub(crate) mod prompts;
pub(crate) mod conn; mod obs; mod engine_log; mod log; mod auth; mod api_native; mod retrieval; mod ingest;
pub(crate) mod kg; mod agent; mod sync; mod rules_api; mod queue; mod alias; mod util;
pub(crate) mod session_index;
// 实体主题归一期 1——确定性规则 + entity_canon 映射表
pub(crate) mod canon;
// device_id 自 agent.rs 迁出 → bootstrap.rs（机器身份/启动引导种子；G4d 将并入
// 模型下载+会话扫描+real_main）
pub(crate) mod bootstrap;
// serve 内嵌 llm 三件套迁出 → llm.rs。刻意不做根部 glob 重导出：
// agent.rs 同名同步版 llm_chat 已占根命名空间（use agent:*），重导出 async 版会在根
// 产生同名二义并劫持 queue.rs 等处裸调用解析——消歧与理由详见 llm.rs 文件头注释。
// LLM 配置族并入；经根部显式清单重导出（三件套仍不重导出）
pub(crate) mod llm;
// 模型目录——静态内置元数据表（ctx_window/max_output/vision/reasoning，
// 精确+最长前缀匹配）+ llm.json provider 条目可选 meta 用户覆盖合并。纯函数无状态
//（llm_proto 先例）；此处只落数据与持久化通道（model_slots_save_core 写/留 provider meta）
// + UI 只读徽标（前端镜像常量 desktop/ui/src/model_catalog.ts 与 Rust 表同源同值，改动须双向同步）；
// 消费侧（裁窗/thinking 开关）B12 接入——llm_cfgs_id 等请求构造行为此处零改动。
// allow(dead_code)：数据表先落、消费后接——非测试构建下目录纯函数暂无生产调用方。
#[allow(dead_code)]
pub(crate) mod model_catalog;
pub(crate) mod api_mem; mod api_sync; mod api_rules; mod api_kg; mod api_remote;
pub(crate) mod timewin; mod shadow_hnsw; mod resident_flat; mod related;
pub(crate) mod adjudicate; pub(crate) mod memhealth;
pub(crate) mod docsupp;
// M1告警清理：docsupp/timewin/shadow_hnsw/related 四 glob 重导出零消费删除
pub(crate) use shutong_session as session_scan;
pub(crate) use session_scan::*;
// 存量重复会话块清洗通道：kind=chunks_dedup 干跑默认/--execute 备份守卫
// 事务删。不进根部 glob（消费面仅 queue dispatch 一处，统一 crate:chunks_dedup: 限定路径，
// shutdown.rs 同款纪律——避免根命名空间二义）。
pub(crate) mod chunks_dedup;
// 退出竞态根治——静默化退出模块（SHUTTING_DOWN 闸+在飞计数+
// 限时等待；lib.rs 信号 task/看门狗与 obs.rs/queue.rs 登记点共用）。不进根部 glob
// （无裸调用消费，统一 crate:shutdown: 限定路径，避免根命名空间二义）。
pub(crate) mod shutdown;
pub(crate) use api_mem::*; pub(crate) use api_sync::*; pub(crate) use api_rules::*; pub(crate) use api_kg::*; pub(crate) use api_remote::*;
pub(crate) use conn::*; pub(crate) use obs::*; pub(crate) use log::*; pub(crate) use auth::*;
pub(crate) use api_native::*; pub(crate) use retrieval::*; pub(crate) use ingest::*; pub(crate) use kg::*;
pub(crate) use agent::*; pub(crate) use sync::*; pub(crate) use rules_api::*; pub(crate) use queue::*;
pub(crate) use alias::*;
// bootstrap 种子模块（device_id）根部 glob 供给恢复（agent/rules_api/lib 裸调用方零改动）
pub(crate) use bootstrap::*;
// util 通用助手集中（row_ok/qr_noise/mem_db/mem_db_raw/now_utc/fnv1a64 自
// sync/alias/queue 原样迁入）；llm.rs 维持不重导出现状（同名 llm_chat 消歧纪律见其头注释）
pub(crate) use util::*;
// llm_chat 三件套仍不重导出（同名消歧纪律不变），仅配置族经显式清单恢复根部供给
// （G4b 归因：引用方已全部直指 crate:llm:，根部清单此刻仅 llm_cfg/llm_is_anthropic 有
// serve 裸调用消费——余项为保根部供给语义预留，lib 画像误报，先例）
#[allow(unused_imports)]
pub(crate) use llm::{CD_SECS, CD_THRESHOLD, CooldownState, provider_cooldown, llm_cfg, llm_is_anthropic, llm_cfgs, llm_proto, llm_cfgs_id, BACKGROUND_PURPOSES, llm_background_model, reorder_background_first, llm_chat_as, llm_chat_as_reason, LlmSendError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MemObjectKind {
    Memory,
    Thread,
    Source,
    Entity,
    Crystal,
    Wiki,
    Skill,
    Artifact,
    /// P 演化计划（agent_plans 行，驻 kernel.db）——
    /// 审阅中心/自动化链路下发 mem://plan/<id>，此前 parse 返回 None → 400。
    Plan,
    /// 待确认记忆（pending 表行，驻 kernel.db——与
    /// list_pending/pending_resolve 同源真相；任务面写 memory.db 系笔误，按实表落位）——
    /// review_feed 卡片下发 mem://pending/<id>（api_mem.rs），此前 parse None → 400。
    /// 身份可达性=第三形态：行级空间校验（行 space_id ∈ 授权集）后放行。
    Pending,
}

impl MemObjectKind {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "memory" => Self::Memory,
            "thread" => Self::Thread,
            "source" => Self::Source,
            "entity" => Self::Entity,
            "crystal" => Self::Crystal,
            "wiki" => Self::Wiki,
            "skill" => Self::Skill,
            "artifact" => Self::Artifact,
            "plan" => Self::Plan,
            "pending" => Self::Pending,
            _ => return None,
        })
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::Thread => "thread",
            Self::Source => "source",
            Self::Entity => "entity",
            Self::Crystal => "crystal",
            Self::Wiki => "wiki",
            Self::Skill => "skill",
            Self::Artifact => "artifact",
            Self::Plan => "plan",
            Self::Pending => "pending",
        }
    }
}

/// B2 受控 fragment 锚（仅 Source 类 URI）：块级寻址两形态。
/// Chunk=「#c{十进制数字}」chunk rowid 快路径（重灌后可能漂移，resolve 未命中降级）；
/// Section=「#sec-{百分号编码 section 标题路径}」稳定锚（file+section 寻址，
/// 重灌 rowid 漂移后仍可按 section 重挂）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MemFragment {
    Chunk(i64),
    Section(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MemUri {
    pub(crate) kind: MemObjectKind,
    pub(crate) id: String,
    pub(crate) message_id: Option<String>,
    /// 受控 fragment（当前仅 Source 类放行）；其余 scheme 恒 None
    pub(crate) fragment: Option<MemFragment>,
}

pub(crate) fn percent_decode_segment(value: &str) -> Result<String, String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err("URI 百分号编码不完整".into());
            }
            let hi = (bytes[i + 1] as char)
                .to_digit(16)
                .ok_or_else(|| "URI 百分号编码无效".to_string())?;
            let lo = (bytes[i + 2] as char)
                .to_digit(16)
                .ok_or_else(|| "URI 百分号编码无效".to_string())?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| "URI 不是有效 UTF-8".into())
}

pub(crate) fn validate_mem_segment(value: &str) -> Result<String, String> {
    let decoded = percent_decode_segment(value)?;
    if decoded.is_empty()
        || decoded == "."
        || decoded == ".."
        || decoded.contains('/')
        || decoded.contains('\\')
        || decoded.chars().any(char::is_control)
    {
        return Err("URI 对象标识无效".into());
    }
    Ok(decoded)
}

/// fragment 段单独校验——section 标题是自由文本（"H1 > H2"、CJK、空格均常见），
/// 只拒空串/控制字符/内嵌第二个 '#'；值仅进参数化 SQL 与回显，不入文件路径，
/// 故不套 validate_mem_segment 的路径段规则（'/' 在 section 标题里合法）。
fn parse_mem_fragment(raw: &str) -> Result<MemFragment, String> {
    if raw.contains('#') {
        return Err("URI fragment 至多一个 '#'".into());
    }
    if let Some(num) = raw.strip_prefix('c') {
        let id: i64 = num.parse().map_err(|_| "块锚须为 #c{十进制数字}".to_string())?;
        if id <= 0 {
            return Err("块锚 rowid 须为正整数".into());
        }
        Ok(MemFragment::Chunk(id))
    } else if let Some(sec) = raw.strip_prefix("sec-") {
        let decoded = percent_decode_segment(sec)?;
        if decoded.is_empty() || decoded.chars().any(char::is_control) {
            return Err("section 锚不得为空或含控制字符".into());
        }
        Ok(MemFragment::Section(decoded))
    } else {
        Err("仅支持 #c{rowid} 或 #sec-{section} 两种锚形态".into())
    }
}

pub(crate) fn parse_mem_uri(raw: &str) -> Result<MemUri, String> {
    let path = raw
        .strip_prefix("mem://")
        .ok_or_else(|| "URI 必须以 mem:// 开头".to_string())?;
    if raw.contains('?') {
        return Err("mem:// URI 不支持查询参数".into());
    }
    // fragment 在路径拆分前按首个 '#' 剥出；能否放行取决于对象类型
    // （仅 Source），故先解析形态、再于 kind 判定后做 scheme 校验。
    let (path, fragment) = match path.split_once('#') {
        Some((p, f)) => (p, Some(parse_mem_fragment(f)?)),
        None => (path, None),
    };
    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() < 2 {
        return Err("URI 缺少对象类型或标识".into());
    }
    let kind = MemObjectKind::parse(parts[0]).ok_or_else(|| "未知 mem:// 对象类型".to_string())?;
    if fragment.is_some() && kind != MemObjectKind::Source {
        return Err("仅 source 类 URI 支持片段锚".into());
    }
    let id = validate_mem_segment(parts[1])?;
    let message_id = match (kind, parts.as_slice()) {
        (MemObjectKind::Thread, [_, _, "message", message_id]) => {
            Some(validate_mem_segment(message_id)?)
        }
        (_, [_, _]) => None,
        _ => return Err("mem:// URI 路径结构无效".into()),
    };
    Ok(MemUri { kind, id, message_id, fragment })
}

#[derive(Clone, Debug)]
pub(crate) struct RemotePrincipal {
    pub(crate) user: String,
    pub(crate) role: String,
    pub(crate) spaces: Vec<String>,
    /// 检索模式：merged（默认）并入 shared/observed；personal 仅当前空间
    pub(crate) retrieval_mode: String,
}

pub(crate) static REMOTE_RATE: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, (i64, u32)>>,
> = std::sync::OnceLock::new();

pub(crate) const ROOT: &str = "..";            // 兼容保留常量（历史 desktop/ → 仓库根口径；新路径解析统一走 shutong_home::data_paths）
pub(crate) fn export_dir() -> String { data_file("export/v7") }
pub(crate) fn gguf_path() -> String { data_file("models/Qwen3-Embedding-0.6B-Q4_K_M-imat.gguf") }

/// R3-④（P2 文案统一）：检索模型缺失的统一中文错误文案——裸 "model_not_installed"
/// 对使用者零指引（须知道内部代号才知道去哪修）。三处守卫（search_api/graph_search/
/// recall_evidence_api/wiki 生成）统一引本常量；api_mem.rs 域两处不在此处改面。
pub(crate) const MODEL_NOT_INSTALLED: &str = "模型未安装：请先在书童设置页下载本地检索模型";

/// AC-REV-03 保护类型：这些类型的记忆不得被遗忘/清理任务无人确认自动删除。
pub(crate) const PROTECTED_MEMORY_TYPES: &[&str] = &["decision", "preference", "plan", "procedure", "lesson", "rule"];

/// 从遗忘候选中剔除保护类型，返回被保护对象的 id 清单（供响应与审计）。
pub(crate) fn filter_protected_plan(plan: &mut Vec<serde_json::Value>) -> Vec<String> {
    let protected: Vec<String> = plan.iter()
        .filter(|p| PROTECTED_MEMORY_TYPES.contains(&p["type"].as_str().unwrap_or_default()))
        .filter_map(|p| p["id"].as_str().map(String::from))
        .collect();
    plan.retain(|p| !PROTECTED_MEMORY_TYPES.contains(&p["type"].as_str().unwrap_or_default()));
    protected
}

/// AC：显式工具授权目录——任务只可声明目录内的能力（最小权限；扩权需改目录+任务版本）
pub(crate) const AGENT_TOOL_CATALOG: &[&str] = &[
    "search", "graph", "remember", "wiki", "threads", "sources", "queue", "review", "backup", "files",
];

pub(crate) fn init_agent_schema(conn: &Connection) {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS agent_tasks(
           id TEXT PRIMARY KEY, title TEXT NOT NULL, goal TEXT NOT NULL,
           space_id TEXT NOT NULL DEFAULT 'default', model_slot TEXT NOT NULL DEFAULT 'local',
           tools_json TEXT NOT NULL DEFAULT '[]', workspace_dir TEXT NOT NULL DEFAULT '',
           budget_1h_tokens INTEGER NOT NULL DEFAULT 0, budget_24h_tokens INTEGER NOT NULL DEFAULT 0,
           max_steps INTEGER NOT NULL DEFAULT 50, status TEXT NOT NULL DEFAULT 'draft',
           created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS agent_plans(
           id TEXT PRIMARY KEY, task_id TEXT NOT NULL, version INTEGER NOT NULL,
           schedule TEXT NOT NULL DEFAULT '', context_recipe_json TEXT NOT NULL DEFAULT '[]',
           authority_snapshot TEXT NOT NULL DEFAULT '{}', status TEXT NOT NULL DEFAULT 'ready',
           next_run_at TEXT NOT NULL DEFAULT '', created_at TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS agent_runs(
           id TEXT PRIMARY KEY, task_id TEXT NOT NULL, plan_id TEXT NOT NULL DEFAULT '',
           plan_version INTEGER NOT NULL DEFAULT 0, status TEXT NOT NULL DEFAULT 'queued',
           phase TEXT NOT NULL DEFAULT '', tokens INTEGER NOT NULL DEFAULT 0,
           steps INTEGER NOT NULL DEFAULT 0, tool_calls_json TEXT NOT NULL DEFAULT '[]',
           stop_reason TEXT NOT NULL DEFAULT '', started_at TEXT NOT NULL DEFAULT '',
           finished_at TEXT NOT NULL DEFAULT '', origin TEXT NOT NULL DEFAULT '');
         CREATE INDEX IF NOT EXISTS idx_agent_runs_task ON agent_runs(task_id, rowid DESC);",
    ).ok();
    // 旧库补 origin 列（v2 调度触发引入：manual/scheduler 归因）。
    // 守卫必须真探测列：SELECT 1 的 column_names 是结果集元数据（恒 ["1"]），
    // 旧写法每次误判缺列 → 每次 ALTER 都报 duplicate column（09-13 日志 3306 条）
    if !conn.prepare("SELECT origin FROM agent_runs LIMIT 0").is_ok() {
        conn.execute("ALTER TABLE agent_runs ADD COLUMN origin TEXT NOT NULL DEFAULT ''", [])
            .inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
    }
}

/// ═══ BE-CONN-01：连接中心 ═══
// 状态机：detected(发现未装) → installed(装了没用) → connected(正常) ；异常态 auth_expired/degraded/needs_upgrade
pub(crate) fn init_integration_schema(conn: &Connection) {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS integration_instances(
           id TEXT PRIMARY KEY, client TEXT NOT NULL, kind TEXT NOT NULL,
           status TEXT NOT NULL, detail TEXT NOT NULL DEFAULT '',
           version TEXT NOT NULL DEFAULT '',
           last_heartbeat_at TEXT NOT NULL DEFAULT '', last_success_at TEXT NOT NULL DEFAULT '',
           backlog INTEGER NOT NULL DEFAULT 0, error_code TEXT NOT NULL DEFAULT '',
           updated_at TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS integration_capabilities(
           instance_id TEXT NOT NULL, capability TEXT NOT NULL,
           enabled INTEGER NOT NULL DEFAULT 1, PRIMARY KEY(instance_id, capability));
         CREATE TABLE IF NOT EXISTS integration_events(
           id INTEGER PRIMARY KEY AUTOINCREMENT, instance_id TEXT NOT NULL, ts TEXT NOT NULL,
           event TEXT NOT NULL, detail TEXT NOT NULL DEFAULT '');",
    ).ok();
}

/// 从真实运行信号盘点集成面并落库；状态变化时追加事件（只追加）。
pub(crate) fn integrations_refresh(conn: &Connection) -> Vec<serde_json::Value> {
    let now = now_utc();
    let today = &now[..10];
    let mut rows: Vec<serde_json::Value> = vec![];

    // 1) 桌面壳/内核本体：能应答本请求即 connected；S6 附加升级检测
    let (upd, cur_v, lat_v) = update_available_check();
    rows.push(serde_json::json!({"id": "kernel", "client": "Shutong 内核", "kind": "shell",
        "status": "connected", "version": runtime_build_id()[..8].to_string(),
        "capabilities": if upd { vec!["serve", "ui", "mcp_http", "queue_runner", "updater"] }
                        else { vec!["serve", "ui", "mcp_http", "queue_runner"] },
        "update_available": upd, "current_version": cur_v, "latest_version": lat_v,
        "detail": if upd { format!("可升级 {cur_v} → {lat_v}（重启 App 自动更新）") } else { "本机内核正常应答".to_string() }}));

    // 2) MCP 入口：tokens.json 非空 = connected，否则 auth_expired
    let mcp_tokens: i64 = std::fs::read_to_string(data_file("tokens.json")).ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v.as_object().map(|o| o.len() as i64)).unwrap_or(0);
    rows.push(serde_json::json!({"id": "mcp", "client": "MCP 接入", "kind": "mcp",
        "status": if mcp_tokens > 0 { "connected" } else { "auth_expired" },
        "capabilities": ["mcp_http", "mcp_stdio"],
        "detail": if mcp_tokens > 0 { format!("已配置 {mcp_tokens} 个访问令牌") } else { "未配置访问令牌".to_string() },
        "error_code": if mcp_tokens > 0 { "" } else { "no_tokens" }}));

    // 3) 会话采集器：目录存在与否 + 是否真的导入过会话
    let collectors: &[(&str, &str, &str)] = &[
        ("zcode", "ZCode", ".zcode"),
        ("codex", "Codex", ".codex/sessions"),
        ("claude", "Claude Code", ".claude/projects"),
        ("openclaw", "OpenClaw", ".openclaw"),
    ];
    for (tool, label, dir) in collectors {
        let home = std::env::var("HOME").unwrap_or_default();
        let path = format!("{home}/{}", dir);
        let exists = std::path::Path::new(&path).exists();
        let imported: i64 = conn.query_row(
            "SELECT COUNT(DISTINCT file) FROM chunks WHERE file LIKE ?",
            [format!("%session-{tool}-%")], |r| r.get(0)).unwrap_or(0);
        let last: String = conn.query_row(
            "SELECT MAX(substr(file,1,10)) FROM chunks WHERE file LIKE ?",
            [format!("%session-{tool}-%")], |r| r.get(0)).unwrap_or_default();
        let status = if !exists { "detected" }
            else if imported > 0 { "connected" } else { "installed" };
        // 钩子/MCP 注册探测（真实读取宿主配置；无数据不影响连接态）
        let (mcp_ok, hooks_ok) = host_integration_state(&home, tool);
        let mut caps = vec!["session_import"];
        if mcp_ok { caps.push("mcp"); }
        if hooks_ok { caps.push("hooks"); }
        let integ = match (mcp_ok, hooks_ok) {
            (true, true) => "；MCP+三钩子已注册".to_string(),
            (false, true) => "；钩子已注册，MCP 未配置".to_string(),
            (true, false) => "；MCP 已配置，钩子未注册".to_string(),
            (false, false) => "；MCP/钩子未注册（st-cli setup --tool ".to_string() + tool + "）",
        };
        rows.push(serde_json::json!({"id": format!("collector:{tool}"), "client": label, "kind": "collector",
            "status": status,
            "capabilities": caps,
            "detail": format!("{}{}", if exists {
                if imported > 0 { format!("已导入 {imported} 个会话文件，最近 {last}") }
                else { "客户端目录存在，但尚未导入过会话".to_string() }
            } else { format!("未检测到会话目录 {path}") }, integ),
            "last_success_at": if last.len() >= 10 { format!("{last}T00:00:00+00:00") } else { String::new() },
            "error_code": if exists { "" } else { "dir_missing" }}));
    }

    // 4) 队列执行器：最近 26h 有任务收尾 = connected，否则 degraded
    let qconn = Connection::open(kernel_db()).ok();
    let (last_finish, done_total) = qconn.as_ref().map(|c| (
        c.query_row("SELECT COALESCE(MAX(finished_at),'') FROM jobs WHERE status='done'", [], |r| r.get::<_, String>(0)).unwrap_or_default(),
        c.query_row("SELECT COUNT(*) FROM jobs WHERE status='done'", [], |r| r.get::<_, i64>(0)).inspect_err(qr_noise).unwrap_or(0),
    )).unwrap_or_default();
    let heartbeat_recent = last_finish.len() >= 10 && last_finish[..10] >= *today.min(&{
        let yest = (chrono::Utc::now() - chrono::Duration::hours(26)).to_rfc3339();
        yest[..10].to_string()
    });
    rows.push(serde_json::json!({"id": "queue-runner", "client": "队列执行器", "kind": "runner",
        "status": if done_total == 0 { "installed" } else if heartbeat_recent { "connected" } else { "degraded" },
        "capabilities": ["daily_refresh", "eval"],
        "detail": if done_total == 0 { "队列尚无执行记录".to_string() }
            else if heartbeat_recent { format!("累计完成 {done_total} 个任务，最近 {last_finish}") }
            else { format!("最近完成 {last_finish}，超过 26h 无新收尾") },
        "last_heartbeat_at": last_finish,
        "error_code": if done_total > 0 && !heartbeat_recent { "stale_heartbeat" } else { "" }}));

    // 落库：upsert instances + capabilities；状态变化追加事件
    for r in &rows {
        let id = r["id"].as_str().unwrap_or_default();
        let old: Option<String> = conn.query_row(
            "SELECT status FROM integration_instances WHERE id=?", [id], |r| r.get(0)).inspect_err(qr_noise).ok();
        let status = r["status"].as_str().unwrap_or_default();
        match &old {
            None => {
                let _ = conn.execute(
                    "INSERT INTO integration_events(instance_id,ts,event,detail) VALUES(?,?,?,?)",
                    rusqlite::params![id, now, "registered", format!("首次登记：{status}")]);
            }
            Some(prev) => {
                if prev != status {
                    let _ = conn.execute(
                        "INSERT INTO integration_events(instance_id,ts,event,detail) VALUES(?,?,?,?)",
                        rusqlite::params![id, now, if status == "connected" { "recover" } else { "degrade" },
                            format!("{prev} → {status}")]);
                }
            }
        }
        let _ = conn.execute(
            "INSERT INTO integration_instances(id,client,kind,status,detail,version,last_heartbeat_at,last_success_at,backlog,error_code,updated_at)
             VALUES(?,?,?,?,?,?,?,?,?,?,?)
             ON CONFLICT(id) DO UPDATE SET client=excluded.client,kind=excluded.kind,status=excluded.status,
               detail=excluded.detail,version=excluded.version,last_heartbeat_at=excluded.last_heartbeat_at,
               last_success_at=excluded.last_success_at,backlog=excluded.backlog,error_code=excluded.error_code,
               updated_at=excluded.updated_at",
            rusqlite::params![id, r["client"].as_str().unwrap_or_default(), r["kind"].as_str().unwrap_or_default(),
                status, r["detail"].as_str().unwrap_or_default(), r["version"].as_str().unwrap_or(""),
                r["last_heartbeat_at"].as_str().unwrap_or(""), r["last_success_at"].as_str().unwrap_or(""),
                r["backlog"].as_i64().unwrap_or(0), r["error_code"].as_str().unwrap_or(""), now],
        );
        for cap in r["capabilities"].as_array().map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>()).unwrap_or_default() {
            let _ = conn.execute(
                "INSERT OR IGNORE INTO integration_capabilities(instance_id,capability,enabled) VALUES(?,?,1)",
                rusqlite::params![id, cap]);
        }
        // 补心跳事件（每天一条，避免刷屏）
        let hb: i64 = conn.query_row(
            "SELECT COUNT(*) FROM integration_events WHERE instance_id=? AND event='heartbeat' AND ts>=?",
            rusqlite::params![id, format!("{today}T00:00:00")], |r| r.get(0)).unwrap_or(0);
        if hb == 0 {
            let _ = conn.execute("INSERT INTO integration_events(instance_id,ts,event,detail) VALUES(?,?,'heartbeat','')",
                rusqlite::params![id, now]);
        }
    }

    let mut out = vec![];
    if let Ok(mut st) = conn.prepare(
        "SELECT id,client,kind,status,detail,version,last_heartbeat_at,last_success_at,backlog,error_code,updated_at \
         FROM integration_instances ORDER BY id") {
        for r in st.query_map([], |r| Ok(serde_json::json!({
            "id": r.get::<_,String>(0)?, "client": r.get::<_,String>(1)?, "kind": r.get::<_,String>(2)?,
            "status": r.get::<_,String>(3)?, "detail": r.get::<_,String>(4)?, "version": r.get::<_,String>(5)?,
            "last_heartbeat_at": r.get::<_,String>(6)?, "last_success_at": r.get::<_,String>(7)?,
            "backlog": r.get::<_,i64>(8)?, "error_code": r.get::<_,String>(9)?, "updated_at": r.get::<_,String>(10)?,
        }))).unwrap().flatten() { out.push(r); }
    }
    // 升级字段回填 kernel 行（DB 固定列不承载，实时计算注入）
    let (upd, cur_v, lat_v) = update_available_check();
    for r in out.iter_mut() {
        if r["id"] == "kernel" {
            r["update_available"] = serde_json::json!(upd);
            r["current_version"] = serde_json::json!(cur_v);
            r["latest_version"] = serde_json::json!(lat_v);
        }
    }
    out
}


// ═══ ：本地 LLM——candle Qwen3 GGUF（B 路线，全面 Rust）═══
pub(crate) mod local_llm;

pub fn kernel_main() {
    if matches!(std::env::args().nth(1).as_deref(), Some("--version" | "-V")) {
        let bid = runtime_build_id();
        println!("st-kernel {} (build {})", env!("CARGO_PKG_VERSION"), bid);
        return;
    }
    if let Err(msg) = check_data_path_ambiguity() {
        eprintln!("⛔ {msg}");
        std::process::exit(2);
    }
    init_empty_storage();
    // V7-4 崩溃日志（opt-in）：config.json crash_log:true 或 ST_CRASH_LOG 环境变量
    let crash_on = std::env::var("ST_CRASH_LOG").is_ok() || {
        std::fs::read_to_string(data_file("config.json")).ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .and_then(|v| v["crash_log"].as_bool()).unwrap_or(false)
    };
    // LOG-AUDIT L1：panic 捕获 → kernel.log（error/panic，含 location+payload）。
    // crash_on 时沿用旧 crash.log+stderr 文案；否则回落原 hook（保留默认 stderr 行为）。
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let loc = info.location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown".into());
        let payload = info.payload_as_str().map(|s| s.to_string())
            .unwrap_or_else(|| "非字面量 panic payload".into());
        log_event("error", "panic", &format!("{payload} @ {loc}"));
        if crash_on {
            let line = format!("[{}] panic: {info}\n",
                chrono::Local::now().format("%Y-%m-%d %H:%M:%S"));
            eprint!("{line}");
            let dir = data_root() + "/logs";
            if std::fs::create_dir_all(&dir).is_ok() {
                use std::io::Write;
                if let Ok(mut f) = std::fs::OpenOptions::new()
                    .create(true).append(true).open(format!("{dir}/crash.log")) {
                    let _ = f.write_all(line.as_bytes());
                }
            }
        } else {
            prev_hook(info);
        }
    }));
    real_main()
}

/// 会话导入/语料摄取的路径闸——editor 身份经 /mcp 可达这两端点，
/// 原实现只查 exists（任意绝对路径可读入）。约束：仅数据根（data_root）子树内
/// 的文件可导入；root/本机全权形态同样收窄（会话文件本就应放数据目录，功能性无损）。
pub(crate) fn path_within_data_root(p: &std::path::Path) -> Result<std::path::PathBuf, String> {
    let canon = p.canonicalize().map_err(|e| format!("路径不可达: {e}"))?;
    let root = std::path::PathBuf::from(crate::conn::data_root()).canonicalize()
        .unwrap_or_else(|_| std::path::PathBuf::from(crate::conn::data_root()));
    if canon.starts_with(&root) { Ok(canon) }
    else { Err(format!("路径须在数据目录内（{}…）：导入文件请先拷入数据目录", root.display())) }
}

/// （兼容行为）：session_import 路径闸核心（可测，queue_add_insert 抽核先例）。
/// 两态可区分：先报「文件不存在」（原与目录外混同——canonicalize 对缺失文件必
/// 失败，path_within_data_root 统一报「路径不可达」，handler 里 file-not-found
/// 分支排在 canonicalize 之后永不可达）；再过数据根闸，子树外收口为固定文案
/// 「路径在数据根之外被拒」（闸函数原文案含数据根路径细节，session_import 消费
/// 面契约取固定文案；ingest_api 共用闸函数不走本核心，其文案不受影响）。
pub(crate) fn session_import_path_gate(filepath: &str) -> Result<std::path::PathBuf, String> {
    if !std::path::Path::new(filepath).exists() {
        return Err(format!("文件不存在: {filepath}"));
    }
    match path_within_data_root(std::path::Path::new(filepath)) {
        Ok(p) => Ok(p),
        // exists 已过：闸内 canonicalize 失败仅剩竞态删除等罕见态，如实透出可诊断
        Err(e) if e.starts_with("路径不可达") => Err(e),
        Err(_) => Err("路径在数据根之外被拒".to_string()),
    }
}

/// 扩展路径闸：保留 session_import_path_gate 既有行为，同时在 root 身份下允许读取
/// 本机 harness 会话根目录白名单内（zcode/antigravity/codex/cindy/claude_code/openclaw）的 `.jsonl` 文件。
pub(crate) fn session_import_allowed_path(
    filepath: &str,
    home: &str,
    is_root: bool,
) -> Result<std::path::PathBuf, String> {
    if filepath.trim().starts_with("sqlite://") {
        return Err("sqlite:// 虚拟会话不支持服务端本地文件导入，请使用 st-cli sessions push 或 watch".into());
    }
    match session_import_path_gate(filepath) {
        Ok(in_root) => Ok(in_root),
        Err(e) if e == "路径在数据根之外被拒" && is_root => {
            let p = std::path::Path::new(filepath);
            let ext = p.extension().and_then(|x| x.to_str()).unwrap_or("");
            if !home.is_empty() && (ext.eq_ignore_ascii_case("jsonl") || ext.eq_ignore_ascii_case("json")) {
                if let Ok(canon) = std::fs::canonicalize(p) {
                    if ext.eq_ignore_ascii_case("jsonl")
                        && harness_session_roots(home)
                            .into_iter()
                            .filter_map(|r| std::fs::canonicalize(r).ok())
                            .any(|rc| canon.starts_with(rc))
                    {
                        return Ok(canon);
                    }
                    if ext.eq_ignore_ascii_case("json") {
                        let gemini_root = std::path::Path::new(home).join(".gemini/tmp");
                        let under_gemini = std::fs::canonicalize(gemini_root)
                            .ok()
                            .is_some_and(|rc| canon.starts_with(rc));
                        let in_chats = canon
                            .parent()
                            .and_then(|d| d.file_name())
                            .and_then(|n| n.to_str())
                            == Some("chats");
                        let is_session = canon
                            .file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.starts_with("session-"));
                        if under_gemini && in_chats && is_session {
                            return Ok(canon);
                        }
                    }
                }
            }
            Err(e)
        }
        Err(e) => Err(e),
    }
}

/// R3-①（P1 假成功）：POST /api/ingest 真实回报——ingest_with_stat 返
/// Result<IngestStat,String>，Err 译 {"ok":false,"error":…}（目录不存在/模型缺失
/// 不再无条件 ok:true）、Ok 带真实 files/chunks/failed。目录闸与
/// spawn_blocking自 api_mem 原实现逐字保留。
/// 落点说明：原 handler 位于 api_mem.rs（根部 glob 重导出），此处文件边界不含
/// api_mem.rs——本文件就地同名定义遮蔽 glob 导入（本地项优先于 glob 导入），
/// serve 路由表 post(ingest_api) 按名字就近绑定本函数。
/// ingest_api（MCP ingest_corpus）身份定性拒——内核机
/// 路径摄取属 root 运维域：批量扫描宿主文件系统目录（corpus/inbox）跨空间入库，
/// 与 autoimport 扫宿主同定性（I4 先例）；/mcp 面由 ingest_corpus 移入
/// SPACE_UNSUPPORTED_TOOLS 拒；/api/ingest 不在 identity_api_allowed POST 白名单，
/// 本守卫为纵深防御。root/本机保持原有行为（语料摄取链路照常）。
pub(crate) async fn ingest_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    axum::Json(body): axum::Json<serde_json::Value>)
    -> axum::Json<serde_json::Value> {
    if identity_principal_of(&headers, &uri).is_some() {
        return axum::Json(serde_json::json!({"ok": false, "error":
            "语料目录摄取是内核机路径运维动作（批量入库无空间归属），身份 key 不可用，请用本机/root 形态"}));
    }
    let dir = body["dir"].as_str().unwrap_or("inbox").to_string();
    // #5（实际环境观测表明）：绝对路径判定原为 starts_with('/')——Windows 上 C:\、
    // \\UNC、\有根无盘符形态都不以 / 开头，目录闸被整类绕过（H- 收窄失效；实际环境
    // /etc 先死于 canonicalize「路径不可达」暴露判定缺陷）。改 Path:is_absolute
    // （Unix 上与 starts_with('/') 逐字等价，macOS 零回归）；Windows 侧另认 / 与 \
    // 前缀有根无盘符形态（/ 前缀今日本就入闸，\ 前缀同属盘符外绝对语义一并收口）。
    #[cfg(unix)]
    let is_abs = std::path::Path::new(&dir).is_absolute();
    #[cfg(windows)]
    let is_abs = std::path::Path::new(&dir).is_absolute()
        || dir.starts_with('/') || dir.starts_with('\\');
    if is_abs {
        if let Err(e) = path_within_data_root(std::path::Path::new(&dir)) {
            return axum::Json(serde_json::json!({"ok": false, "error": e}));
        }
    }
    let r = tokio::task::spawn_blocking(move || ingest(dir)).await
        .unwrap_or_else(|e| Err(format!("ingest 工作线程 panic 或异常退出: {e}")));
    match r {
        Ok(stat) => axum::Json(serde_json::json!(
            {"ok": true, "files": stat.files, "chunks": stat.chunks, "failed": stat.failed})),
        Err(e) => axum::Json(serde_json::json!({"ok": false, "error": e})),
    }
}

/// R3-③（ 纪律）：queue_add 的 INSERT 核心（可测）——jobs 表写入失败返回 Err
/// 由调用方译 {"ok":false,"error":…}，不再 unwrap panic 断连；成功返自增 jid
/// （成功响应形状 {"id":jid} 与旧实现一致）。created_at 在此生成（调用方原绑定
/// 随收口移入，行为等价）。
pub(crate) fn queue_add_insert(conn: &Connection, kind: &str, label: &str, argv: &str)
    -> Result<i64, String> {
    let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S+00:00").to_string();
    conn.execute("INSERT INTO jobs(kind,label,argv,created_at) VALUES(?,?,?,?)",
        rusqlite::params![kind, label, argv, now])
        .map_err(|e| format!("任务入队失败（jobs 表写入）: {e}"))?;
    Ok(conn.last_insert_rowid())
}

/// queue_add_api 迁出（/ 纯结构搬移
/// 先例）升至 crate 级可测。身份定性拒（session_autoimport 先例口径）：全局队列运维
/// 属 root 运维域——jobs 表为实例级（无空间归属列，queue_jobs I2 已整面拒），入队
/// 触发的任务（摄取/重建/整理等）作用于全库跨空间数据；/mcp 面由 queue_add 移入
/// SPACE_UNSUPPORTED_TOOLS 拒；/api/queue/add 不在 identity_api_allowed POST 白名单，
/// 本守卫为纵深防御。root/本机保持原有行为（队列定时器/UI 入队链路照常）。
pub(crate) async fn queue_add_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    axum::Json(body): axum::Json<serde_json::Value>) -> axum::Json<serde_json::Value> {
    if identity_principal_of(&headers, &uri).is_some() {
        return axum::Json(serde_json::json!({"ok": false, "error":
            "任务入队是全局队列运维动作（实例级无空间归属），身份 key 不可用，请用本机/root 形态"}));
    }
    // job 类型注册表对齐 taskqueue.JOBS + 内核扩展；argv 由类型推导（runner 侧 job_argv）
    let kind = body["kind"].as_str().unwrap_or_default().to_string();
    let Some((_, label)) = AUTOMATION_KINDS.iter().find(|(k, _)| *k == kind) else {
        return axum::Json(serde_json::json!({"error": format!("未知任务类型: {kind}（可选: {}）",
            AUTOMATION_KINDS.iter().map(|j| j.0).collect::<Vec<_>>().join(", "))})) };
    let mut argv = format!("[\"{kind}\"]");
    // review_auto 手动触发参数（--backlog 清积压 / --dry-run 预演）——白名单
    // token 防 argv 注入（argv 是执行期 JSON，非白名单一律丢弃）
    if let Some(args) = body["args"].as_array() {
        let extra: Vec<String> = args.iter().filter_map(|v| v.as_str().map(String::from))
            .filter(|s| matches!(s.as_str(), "--backlog" | "--dry-run" | "--report"
                | "--execute" | "--vacuum")).collect();
        if !extra.is_empty() {
            // wiki_roll 手动触发支持 --dry-run（只出选型报告零重生，
            // 供验证/提前跑）；review_auto 参数面不变（--backlog/--dry-run）；
            // entities_rebuild 支持 --report（只读机器名
            // 分布报告零写入，owner 盘点面；清理另立票）；
            // 存量清洗chunks_dedup 支持 --dry-run（缺省即干跑）/
            // execute（真删，删前备份守卫）/--vacuum（随 execute 物理回收）
            let allowed: Vec<&str> = match kind.as_str() {
                "review_auto" => vec!["--backlog", "--dry-run"],
                "wiki_roll" => vec!["--dry-run"],
                "entities_rebuild" => vec!["--report"],
                "chunks_dedup" => vec!["--dry-run", "--execute", "--vacuum"],
                _ => vec![],
            };
            if allowed.is_empty() {
                return axum::Json(serde_json::json!(
                    {"error": "args 参数仅支持 review_auto/wiki_roll/entities_rebuild/chunks_dedup"}));
            }
            if extra.iter().any(|s| !allowed.contains(&s.as_str())) {
                return axum::Json(serde_json::json!(
                    {"error": format!("args 仅支持 {kind}: {}", allowed.join("/"))}));
            }
            argv = format!("[\"{}\"]",
                std::iter::once(kind.clone()).chain(extra).collect::<Vec<_>>().join("\",\""));
        }
    }
    // R3-③（ 纪律）：INSERT 失败降级 ok:false——旧实现 .unwrap 在 jobs 表
    // 写入失败（锁/磁盘/-schema 异常）时 panic 断连；收口 queue_add_insert 可测核心
    // 入队写段（queue_conn 开库+DDL+INSERT）入 spawn_blocking
    // 。事务边界：无显式事务——jobs 单条 INSERT 自动提交（kernel.db，
    // v10 后队列表在 kernel.db）；闭包内纯同步无 await。
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        let Some(conn) = queue_conn() else {
            return serde_json::json!({"error":"queue.db unavailable"});
        };
        match queue_add_insert(&conn, &kind, label, &argv) {
            Ok(jid) => serde_json::json!({"id": jid}),
            Err(e) => {
                log_event("warn", "db-write", &format!("queue_add 入队失败 kind={kind}: {e}"));
                serde_json::json!({"ok": false, "error": e})
            }
        }
    }).await
    .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("入队工作线程异常: {e}")}));
    axum::Json(v)
}

/// recall_evidence 迁出（ 纯结构搬移先例）+
/// 检索段入 spawn_blocking——嵌入装载与双库扫描
/// 不再占 tokio worker。守卫次序（模型守卫 → query 必填）与响应形状逐字保留。
/// 返回类型 Json→Response（graph_search S4 先例）承载降级
/// 状态码——模型缺失守卫 200→503，error 体与 results:[] 兼容形状逐字保持。
pub(crate) async fn recall_evidence_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String,String>>) -> axum::response::Response {
    use axum::response::IntoResponse;
    if !Path::new(&gguf_path()).exists() {
        return (axum::http::StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(serde_json::json!({"error": MODEL_NOT_INSTALLED, "results": []}))).into_response();
    }
    let query = q.get("query").cloned().unwrap_or_default();
    let top_n: usize = q.get("top_n").and_then(|v| v.parse().ok()).unwrap_or(3);
    if query.trim().is_empty() {
        return axum::Json(serde_json::json!({"error": "query 必填", "results": []})).into_response();
    }
    let scope = crate::identity_principal_of(&headers, &uri);
    let principal_user = scope.as_ref()
        .map(|p| p.user.clone()).filter(|u| !u.is_empty());
    let caller_body = q.get("scope_caller")
        .map(|s| serde_json::json!({"scope_caller": s}))
        .unwrap_or_else(|| serde_json::json!({}));
    let caller = crate::api_native::search_caller_of(principal_user.as_deref(), &caller_body,
        headers.get("x-st-caller").and_then(|v| v.to_str().ok()));
    let do_log = q.get("log").map(|v| v != "false" && v != "0").unwrap_or(true);
    let out = tokio::task::spawn_blocking(move || -> Vec<serde_json::Value> {
        // 第一步：记忆向量召回（对齐 evolution.recall_with_evidence 的 recall 入口）
        let qv = embed_query_shared(&query);
        let conn = Connection::open(&kernel_db()).unwrap();
        let mconn = crate::mem_db();
        let mut stmt = conn.prepare(
            "SELECT id,title,content,vector FROM memories WHERE status='active'").unwrap();
        let mut scored: Vec<(f32, String, String, String)> = stmt.query_map([], |r| {
            Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?,
                r.get::<_,String>(2)?, r.get::<_,Vec<u8>>(3)?))
        }).unwrap().flatten()
          .map(|(id, title, content, blob)| {
              let v = blob_to_vec(&blob);
              (cosine(&qv, &v), id, title, content)
          }).collect();
        scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        let allowed_spaces: Option<std::collections::HashSet<String>> = scope.as_ref().map(|p| {
            let mut set: std::collections::HashSet<String> = p.spaces.iter().cloned().collect();
            if let Ok(mut st) = mconn.prepare("SELECT id FROM spaces WHERE sharing='shared'") {
                if let Ok(rows) = st.query_map([], |r| r.get::<_, String>(0)) {
                    for sp in rows.flatten() { set.insert(sp); }
                }
            }
            set
        });
        let mem_cols: std::collections::HashSet<String> = mconn
            .prepare("PRAGMA table_info(memories)")
            .ok()
            .and_then(|mut st| st.query_map([], |r| r.get::<_, String>(1)).ok().map(|rows| rows.flatten().collect()))
            .unwrap_or_default();
        let mut mem_meta: std::collections::HashMap<String, (String, String)> = std::collections::HashMap::new();
        if mem_cols.contains("id") {
            let sref_expr = if mem_cols.contains("source_ref") { "COALESCE(source_ref,'')" } else { "''" };
            let sp_expr = if mem_cols.contains("space_id") { "COALESCE(space_id,'default')" } else { "'default'" };
            let sql = format!("SELECT id, {sref_expr}, {sp_expr} FROM memories");
            if let Ok(mut st) = mconn.prepare(&sql) {
                if let Ok(rows) = st.query_map([], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
                }) {
                    for (mid, sref, sp) in rows.flatten() {
                        mem_meta.insert(mid, (sref, sp));
                    }
                }
            }
        }
        let mut selected: Vec<(String, String, String, String)> = Vec::new();
        for (_, id, title, content) in scored {
            let source_ref = match (mem_meta.get(&id), &allowed_spaces) {
                (Some((sref, sp)), Some(allowed)) => {
                    if !allowed.contains(sp) { continue; }
                    sref.clone()
                }
                (Some((sref, _)), None) => sref.clone(),
                (None, Some(_)) => continue,
                (None, None) => String::new(),
            };
            selected.push((id, title, content, source_ref));
            if selected.len() >= top_n { break; }
        }
        // 第二步：两级证据下钻——优先 source_ref 精确回溯（exact_source），未命中且未越权时回退标题 LIKE（title_fallback）
        let mut out = vec![];
        let mut mem_ids = vec![];
        for (id, title, content, source_ref) in selected {
            mem_ids.push(id.clone());
            let (mut evidence, scope_denied) = crate::api_kg::resolve_memory_evidence(
                &conn, &mconn, &source_ref, &title, 2, scope.as_ref(), false);
            if evidence.is_empty() && !scope_denied {
                let sub = title.chars().take(20).collect::<String>();
                if !sub.is_empty() {
                    if let Ok(mut st) = conn.prepare(
                        // Python 直译防御守卫：剔除 file 占位为 '?' 的证据块（当前写入口
                        // 不产生该占位形态，保留 parity；S4 注释固化，行为不改）
                        // 证据新鲜度修复（， wiki_gen
                        // 素材段同根因同修法）：LIMIT 无 ORDER BY 恒按入库序取最旧块——
                        // 补 ORDER BY date DESC；LIMIT 20 避免最新两块属于他空间时被后过滤成空
                        "SELECT file,text,type,date FROM chunks WHERE text LIKE ? AND file!='?' \
                         ORDER BY date DESC LIMIT 20") {
                        let pat = format!("%{sub}%");
                        if let Ok(rows) = st.query_map([&pat], |r| {
                            Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?,
                                r.get::<_,String>(2)?, r.get::<_,String>(3)?))
                        }) {
                            for (file, text, ctype, date) in rows.filter_map(row_ok) {
                                if !crate::api_kg::chunk_file_visible_to_scope(&conn, &mconn, &file, scope.as_ref()) {
                                    continue;
                                }
                                let snip: String = text.chars().take(150).collect();
                                evidence.push(serde_json::json!({
                                    "file": file,
                                    "snippet": snip,
                                    "type": ctype,
                                    "date": date,
                                    "match_kind": "title_fallback",
                                    "uri": format!("mem://source/{}", crate::mem_uri_encode(&file)),
                                }));
                                if evidence.len() >= 2 { break; }
                            }
                        }
                    }
                }
            }
            let snip: String = content.chars().take(160).collect();
            out.push(serde_json::json!({"id": id, "title": title, "snippet": snip,
                "evidence": evidence}));
        }
        if do_log { crate::related::log_search_hits("recall_evidence", &query, &mem_ids, &[], &caller); }
        out
    }).await
    .unwrap_or_else(|e| vec![serde_json::json!({"error": format!("证据检索工作线程异常: {e}")})]);
    axum::Json(serde_json::Value::Array(out)).into_response()
}

/// adjudicate_plans 迁出（ 先例）+ 查询段入
/// spawn_blocking。响应形状（含 applied_result
/// 解析为对象）逐字保留。
/// 身份下仅返回 mem_a/mem_b 均落在授权空间集的计划
/// （受限身份实测泄漏面：跨空间计划含 note 备注外泄）。scope 双通道（flags_api 同款）：
/// /api 直连身份 key 经 identity_principal_of（缺省=授权集整集，显式 space 经
/// api_space_gate 校验）；/mcp dispatch 对 SCOPED GET 工具注入 ?space=（单空间）；
/// root/本机无 space=全库（兼容旧调用）。计划行记忆已删（查不到 space_id）时身份下
/// 隐藏整行（宁少勿泄，flags_api mem_ids 可达性同口径）。
pub(crate) async fn adjudicate_plans_api(headers: axum::http::HeaderMap, uri: axum::http::Uri,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>)
    -> axum::Json<serde_json::Value> {
    // scope 双通道（flags_api 同款）——身份缺省=授权集整集；显式 space 经
    // api_space_gate 校验白名单（越权拒）；root/本机 space 参数有则按单空间过滤、
    // 无则全库（兼容旧调用）
    // 多空间闸/收口（flags_api 同款）——身份缺省=授权集整集
    // （现行已对）；显式经 api_space_gate_multi 逐段校验（单值零变化，逗号多空间
    // 新入口）；None 分支（/mcp dispatch 注入通道+root 直连）逗号拆段收口。
    let scope: Option<Vec<String>> = match identity_principal_of(&headers, &uri) {
        Some(pr) => match api_space_gate_multi(
            q.get("space").map(|s| s.trim()).unwrap_or(""), &pr.spaces) {
            Ok(v) => Some(v),
            Err(e) => return axum::Json(serde_json::json!({"error": e})),
        },
        None => q.get("space").map(|s| s.trim()).filter(|s| !s.is_empty())
            .map(|s| s.split(',').map(str::trim).filter(|x| !x.is_empty())
                .map(str::to_string).collect::<Vec<String>>()),
    };
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        let conn = mem_db();
        let mut st = match conn.prepare(
            "SELECT plan_id, mem_a, mem_b, action, note, created_at, status, applied_result
             FROM adjudication_plans ORDER BY created_at DESC LIMIT 30") {
            Ok(s) => s, Err(_) => return serde_json::json!([]),
        };
        let rows: Vec<serde_json::Value> = st.query_map([], |r| {
            Ok((serde_json::json!({
                "plan_id": r.get::<_,String>(0)?, "mem_a": r.get::<_,String>(1)?,
                "mem_b": r.get::<_,String>(2)?, "action": r.get::<_,String>(3)?,
                "note": r.get::<_,String>(4)?, "created_at": r.get::<_,String>(5)?,
                "status": r.get::<_,String>(6)?,
                "applied_result": serde_json::from_str::<serde_json::Value>(&r.get::<_,String>(7)?).unwrap_or(serde_json::json!({}))}),
                r.get::<_,String>(1)?, r.get::<_,String>(2)?))
        }).unwrap().flatten()
            .filter_map(|(row, mem_a, mem_b)| {
                // 身份下 mem_a/mem_b 均落在授权集才返回（查无行=记忆已删，无法证明
                // 归属 → 隐藏整行，宁少勿泄）；root 无 scope 全量
                if let Some(allowed) = &scope {
                    let space_of = |id: &str| conn.query_row(
                        "SELECT COALESCE(space_id,'default') FROM memories WHERE id=?", [id],
                        |r| r.get::<_, String>(0)).ok();
                    let (Some(sa), Some(sb)) = (space_of(&mem_a), space_of(&mem_b)) else {
                        return None;
                    };
                    if !allowed.iter().any(|s| s == &sa) || !allowed.iter().any(|s| s == &sb) {
                        return None;
                    }
                }
                Some(row)
            })
            .collect();
        serde_json::Value::Array(rows)
    }).await
    .unwrap_or_else(|e| serde_json::json!({"error": format!("审裁计划工作线程异常: {e}")}));
    axum::Json(v)
}

/// spaces_list 迁出（ 先例）+ 查询段入
/// spawn_blocking。身份解析留在闭包外
/// （纯读身份配置无检索语义），授权空间值随闭包进 blocking 线程——过滤语义不变。
pub(crate) async fn spaces_list_api(headers: axum::http::HeaderMap, uri: axum::http::Uri) -> axum::Json<serde_json::Value> {
    // 身份 key 只见授权空间+shared（与 /remote-api spaces 同口径）；root 全量
    let scope_spaces: Option<Vec<String>> = identity_principal_of(&headers, &uri)
        .map(|p| p.spaces.clone());
    let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
        let conn = mem_db();
        spaces_ensure_sharing(&conn);
        let has_lang = conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('spaces') WHERE name='language'",
            [], |r| r.get::<_, i64>(0),
        ).unwrap_or(0) > 0;
        let lang_expr = if has_lang { "COALESCE(s.language,'')" } else { "''" };
        let sql = format!(
            "SELECT s.id,s.name,s.created_at,COALESCE(s.sharing,'strict'),COALESCE(s.archived,0), \
                    {lang_expr}, \
                    (SELECT COUNT(*) FROM memories m WHERE m.space_id=s.id AND m.status='active') \
             FROM spaces s ORDER BY s.created_at"
        );
        let mut st = match conn.prepare(&sql) {
            Ok(s) => s, Err(_) => return serde_json::json!([]),
        };
        let rows: Vec<serde_json::Value> = st.query_map([], |r| {
            Ok(serde_json::json!({"id": r.get::<_,String>(0)?, "name": r.get::<_,String>(1)?,
                "created_at": r.get::<_,String>(2)?, "sharing": r.get::<_,String>(3)?,
                "archived": r.get::<_,i64>(4)?, "language": r.get::<_,String>(5)?,
                "memories_active": r.get::<_,i64>(6)?}))
        }).unwrap().flatten().filter(|v| {
            scope_spaces.as_ref().map(|allowed| {
                let sid = v["id"].as_str().unwrap_or("");
                allowed.iter().any(|s| s == sid) || v["sharing"].as_str() == Some("shared")
            }).unwrap_or(true)
        }).collect();
        serde_json::Value::Array(rows)
    }).await
    .unwrap_or_else(|e| serde_json::json!({"error": format!("空间列表工作线程异常: {e}")}));
    axum::Json(v)
}

pub(crate) async fn briefing_route_api(
    headers: axum::http::HeaderMap,
    uri: axum::http::Uri,
) -> axum::Json<serde_json::Value> {
    if identity_principal_of(&headers, &uri).is_some() {
        return api_mem::briefing_api(headers, uri).await;
    }
    let lang_param = uri
        .query()
        .unwrap_or("")
        .split('&')
        .find_map(|kv| kv.strip_prefix("lang="))
        .map(|raw| percent_decode_segment(raw).unwrap_or_else(|_| raw.to_string()));
    let locale = match lang_param.as_deref().and_then(auth::parse_ui_locale) {
        Some(l) if l != auth::UiLocale::Auto => l,
        _ => auth::read_ui_locale(),
    };
    let (b, snapshot, metrics) = tokio::task::spawn_blocking(move || {
        let mconn = mem_db();
        let kdb = conn::kernel_db();
        let (snap, tm) = if Path::new(&kdb).exists() {
            match Connection::open_with_flags(
                &kdb,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            ) {
                Ok(kc) => (
                    auth::briefing_snapshot(&mconn, &kc),
                    memhealth::compute_task_metrics(&kc),
                ),
                Err(_) => {
                    let empty_k = Connection::open_in_memory().expect("in-memory kernel");
                    (auth::briefing_snapshot(&mconn, &empty_k), serde_json::json!({}))
                }
            }
        } else {
            let empty_k = Connection::open_in_memory().expect("in-memory kernel");
            (auth::briefing_snapshot(&mconn, &empty_k), serde_json::json!({}))
        };
        let rendered = auth::briefing_render_from_snapshot(&snap, locale);
        (rendered, snap.to_json(), tm)
    })
    .await
    .unwrap_or_else(|e| {
        (
            format!("# Briefing Error\n\nWorker error: {e}"),
            serde_json::json!({}),
            serde_json::json!({}),
        )
    });
    axum::Json(serde_json::json!({
        "briefing": b,
        "markdown": b,
        "snapshot": snapshot,
        "task_metrics": metrics,
    }))
}

/// spaces_stats 迁出（ 纯结构搬移先例，
/// recall_evidence/adjudicate_plans/spaces_list 同款）+ 双库聚合段入 spawn_blocking
/// mem_db + kernel.db 开库与聚合查询不占
/// tokio worker。被调 spaces_stats_core 同步函数本体不动；响应形状逐字保留。
pub(crate) async fn spaces_stats_api() -> axum::Json<serde_json::Value> {
    let v = tokio::task::spawn_blocking(|| -> serde_json::Value {
        let mem = mem_db();
        let kernel = Connection::open(&kernel_db()).unwrap_or_else(|_| mem_db());
        serde_json::json!({"spaces": spaces_stats_core(&mem, &kernel)})
    }).await
    .unwrap_or_else(|e| serde_json::json!({"error": format!("空间统计工作线程异常: {e}")}));
    axum::Json(v)
}

/// 会话写入落库空间解析（add_document_api 双通道同款，
/// 抽出纯核心可测）：
/// 身份 key 直连（write_scope_spaces 第一通道）→ principal.spaces 经 api_space_gate
/// （未指定=注入首个授权空间，非 default 硬编码；指定越权=拒）；
/// /mcp 身份经 SCOPED 分发注入 body.space+body.scope_spaces（第二通道，机器令牌
/// 到达端点 identity_principal_of=None）同校验；
/// root/本机（None）→ body.space 显式指定则用之（新能力），缺省 default
/// （既有保持原有行为）。会话文件名含日期+会话 id（非用户稳定锚点、无跨空间覆写
/// 先例卷面），故无需返回 scope 授权集。
// 会话处理函数已迁至 apps/kernel/src/http/sessions.rs；保留下列测试期转出兼容既有单测引用，
// session_write_space 保留 pub(crate) 兼容其它内核模块调用。
pub(crate) use http::sessions::session_write_space;
#[cfg(test)]
pub(crate) use http::sessions::{
    resolve_session_route_space, session_autoimport_api, session_import_api,
    session_upload_api, session_upload_meta_summary, sessions_import_batch_api,
};

/// model_slots_save 的文件读写核——自 serve 内嵌处理器原样迁出（纯结构搬移零行为变化；
/// 迁出原因：闭包内嵌 serve 单测不可达，provider meta 写入/保留语义需要直测）。
/// 读 model_slots.json/llm.json → api_key 保留合并 → 双写 → 审计，与迁出前逐行同口径。
pub(crate) fn model_slots_save_core(mut body: serde_json::Value) -> serde_json::Value {
    let path = data_file("model_slots.json");
    let old_slots: serde_json::Value = std::fs::read_to_string(&path).ok()
        .and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(serde_json::json!({}));
    let old_llm: serde_json::Value = std::fs::read_to_string(data_file("llm.json")).ok()
        .and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(serde_json::json!({}));
    // API 永不回传明文；前端留空代表保留已有 key，而不是清空。
    if let Some(opts) = body["llm_cloud"]["options"].as_object_mut() {
        for (id, opt) in opts.iter_mut() {
            let empty = opt["api_key"].as_str().unwrap_or_default().is_empty();
            if empty {
                let preserved = old_slots["llm_cloud"]["options"][id]["api_key"].as_str()
                    .or_else(|| if old_slots["llm_cloud"]["current"].as_str() == Some(id.as_str()) {
                        old_llm["api_key"].as_str()
                    } else { None });
                if let Some(key) = preserved { opt["api_key"] = key.into(); }
            }
        }
    }
    if let Err(e) = std::fs::write(&path, serde_json::to_string_pretty(&body).unwrap_or_default()) {
        return serde_json::json!({"ok": false, "error": e.to_string()});
    }
    let cloud = &body["llm_cloud"];
    let mut providers = serde_json::Map::new();
    if let Some(opts) = cloud["options"].as_object() {
        for (id, opt) in opts { providers.insert(id.clone(), opt.clone()); }
    }
    // provider 条目可选 meta（模型目录用户覆盖，形状 {ctx_window,max_output,vision,reasoning}
    // 任一子集；合并语义见 model_catalog:merged_meta）。请求带非空 meta → 原样写入 llm.json
    // 对应 provider；不带/null/空对象 → 保留旧值（llm.json providers 优先，model_slots 兜底）——
    // 防未带 meta 的常规重写把既有覆盖静默抹掉。形状校验不做（merged_meta 容错消费）。
    if let Some(opts) = cloud["options"].as_object() {
        for (id, opt) in opts {
            let has_meta = opt.get("meta").map(|m|
                m.as_object().map(|o| !o.is_empty()).unwrap_or(false)).unwrap_or(false);
            if has_meta { continue; }
            let preserved = old_llm["providers"].get(id.as_str()).and_then(|p| p.get("meta"))
                .filter(|m| !m.is_null())
                .or_else(|| old_slots["llm_cloud"]["options"].get(id.as_str())
                    .and_then(|o| o.get("meta")).filter(|m| !m.is_null()));
            if let (Some(p), Some(m)) = (providers.get_mut(id), preserved) {
                if let Some(po) = p.as_object_mut() { po.insert("meta".into(), m.clone()); }
            }
        }
    }
    let current = cloud["current"].as_str().unwrap_or_default();
    let mut order: Vec<String> = cloud["cloud_order"].as_array().map(|a| a.iter()
        .filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
    order.retain(|id| providers.contains_key(id));
    if !current.is_empty() { order.retain(|id| id != current); order.insert(0, current.into()); }
    // 后台专用模型：llm_cloud.background_model（按 model 名匹配）透传进 llm.json。
    // 修正：键存在且为空串=明确「不启用」（UI 下拉可撤）；仅旧客户端未带该键时
    // 保留旧值——旧口径把空串也当「留空」保留，导致「不启用」保存永远清不掉。
    let bg_model = match cloud.get("background_model").and_then(|v| v.as_str()) {
        Some(s) => s.trim().to_string(),
        None => old_llm["background_model"].as_str().unwrap_or_default().to_string(),
    };
    let mut next = serde_json::json!({
        "route_mode": cloud["route_mode"].as_str().unwrap_or("cloud"),
        "failover_enabled": cloud["failover_enabled"].as_bool().unwrap_or(false),
        "cloud_order": order,
        "providers": providers,
        "background_model": bg_model,
        "monthly_token_limit": old_llm["monthly_token_limit"].as_i64().unwrap_or(20_000_000),
        "daily_token_limit": old_llm["daily_token_limit"].as_i64().unwrap_or(0)
    });
    // 旧消费者仍能读取主提供商；新消费者使用 providers/cloud_order。
    if let Some(primary) = next["cloud_order"].as_array().and_then(|a| a.first())
        .and_then(|v| v.as_str()).and_then(|id| next["providers"][id].as_object()).cloned() {
        for (k, v) in primary { next[k] = v; }
    }
    if let Err(e) = std::fs::write(data_file("llm.json"), serde_json::to_string_pretty(&next).unwrap_or_default()) {
        return serde_json::json!({"ok": false, "error": e.to_string()});
    }
    // L2 操作审计：模型槽位保存（只记槽位结构摘要，绝不记 api_key）
    audit("config.model_slots", &current, &serde_json::json!({
        "route_mode": next["route_mode"], "failover_enabled": next["failover_enabled"],
        "providers": next["providers"].as_object().map(|o| o.len()).unwrap_or(0),
        "order": next["cloud_order"]}).to_string());
    serde_json::json!({"ok": true})
}

// ═══ ：model_test 可选视觉能力探测（opt-in）═══
// 背景：model_test_api 原本只测连通（64 token「回复OK」），无能力探测。此处加
// probe:"vision" 请求参数：向被测模型发一条 1x1 红色 PNG 视觉消息问颜色，以真实
// 推理结果验证 vision 能力（比目录静态标志更可信——目录只是公开资料口径）。
// 探测与主连通测试互相独立：探测失败（HTTP 错/超时/无文本）只在 probe 字段里报
// ok:false 带原因，绝不影响主测结果；不带 probe 参数 → 响应与现状完全兼容。

// model_test_api / vision probe 已迁至 apps/kernel/src/http/model_test.rs；
// wiki_gen_api / corpus_listing_line 已迁至 apps/kernel/src/http/wiki_gen.rs。
#[cfg(test)]
pub(crate) use http::model_test::{
    attach_probe_response, vision_probe_body_anthropic, vision_probe_body_openai,
    vision_probe_requested, vision_probe_send, VISION_PROBE_PNG_B64, VISION_PROBE_PROMPT,
};
pub(crate) use http::wiki_gen::corpus_listing_line;

pub(crate) async fn serve() {
    // V7-4 孤儿看门狗：壳拉起时 stdin 是管道；父进程退出（含被杀）→ EOF → 内核自杀。
    // 裸终端运行时 stdin 是 tty，read 返回 Err，不影响。
    if std::env::var_os("ST_SHELL_CHILD").is_some() {
        std::thread::spawn(|| {
            use std::io::Read;
            let mut buf = [0u8; 64];
            loop {
        match std::io::stdin().read(&mut buf) {
                Ok(0) | Err(_) => {
                    // 随处访问：退出前回收 cloudflared 子进程
                    kill_tunnel_process();
                    // 静默退出（置闸→限时等在飞 Metal/任务归零→exit 0/_exit 兜底）
                    // 裸 exit(0) 的 C++ 静态析构与在飞 Metal 工作竞态 SIGSEGV（G5 实锤）
                    crate::shutdown::quiet_exit("孤儿看门狗：stdin EOF（父壳已退）")
                }
                Ok(_) => {}
            }
            }
        });
    }
    use axum::routing::{any, delete, get, post};
    use axum::Json;
    // 三件套迁出至 llm.rs 后，显式引入压过根部 glob（use agent:*）里的
    // 同名同步版 llm_chat——serve 及其内嵌处理器体内所有 llm_chat*/extract_json
    // 裸调用点名字不变、解析结果与迁出前完全一致。
    use crate::llm::{llm_chat, extract_json};


    // provider 冷却健康快照（FE 徽章）

    // 模型发现——OpenAI 兼容 /models，600s 缓存，refresh=1 强制

    /// 进程内下载运行标志——state 文件「读-判-写」存在 TOCTOU 窗口，
    /// 双端/双击同时触发会起两个下载线程同抢 .part；compare_exchange 原子裁决，输者拒绝。
    /// state 文件仅作重启恢复（进程重启后本标志归零，由心跳新鲜度兜底判旧运行态）。

    /// 下载线程退出守卫：done/failed/panic 任何路径退出都复位运行标志（防泄漏 true 卡死重试）


    /// 流式下载 Qwen3-4B GGUF：优先使用 HF_ENDPOINT（若配置）与 huggingface.co，hf-mirror 回退；分块落盘 + 心跳进度



    /// T3.1：向量路引擎切换（flat|hnsw，合并写 config 持久化，立即生效）

    /// T2.5：影子对账视图——日报历史（近 14 天）+实时影子状态（供治理面板卡）

    /// T2.1：存量 int8 回填——分批读 f32→量化→UPDATE；幂等（只补 vector_i8 IS NULL 行）。
    /// 旧库先 ALTER 加列（列已存在报错吞掉）；完成后检索自动切 i8 路（i8_ready 全非 NULL）。





    // 二批·as-of 时间旅行：at 时点的现行记忆（supersedes 链回放+valid 窗口；later=当时之后才生效的替代版）

    // 二批：联合 as-of——记忆链回放 × 边时点有效性


    // v0.3.3：活动热力图数据——近 91 天每日 检索/新增记忆/入库 三计数 + 近 3 条洞察

    // v0.3.4：叙事统计——增长句式 + 记忆健康分类计数

    /// 任务台账——近 14 天 job_runs + 今日 LLM 预算用量

    /// 维护治理——限额按积压+增速动态定（公式见注释；量级对齐旧版基础36/上限216）

    /// W1a：查询嵌入重复率统计（只读）——W1b 查询缓存容量决策的数据前置。
    /// 只回传聚合计数与固定种子哈希，绝不回传 query 原文（隐私红线）。
    /// 对齐 stats_jobs 先例：运维观测类端点不入身份 key GET 白名单（主 key/loopback 可见）。



    // ── V7-3c+ 端点补真 ──


    // ═══ 原生化（旧代理层 → 直读本机库；响应形状沿旧版）═══
    /// 运行日志查看（kernel.log JSONL 尾读，level/scope 过滤，新→旧）


    // ═══ LOG-AUDIT L1：运行日志查看 + 前端错误上报 ═══
















    // ═══ ontology 版本化：词表 + 校验 + 待映射标记═══

    /// 关系校验（导入与人工编辑同一入口）→ kg.rs:validate_relation（迁出）

    /// ontology 三路由处理器（GET/POST /api/ontology、POST /api/ontology_validate）→ kg.rs（迁出）

    // ontology_save_api → kg.rs（迁出，纯结构搬移）

    // ontology_validate_api → kg.rs（迁出，纯结构搬移）



// LLM：内核云 LLM 客户端（读 llm.json；GLM thinking 模型 content 兼容）
// async llm_chat / llm_chat_with / extract_json 三件套迁出 → llm.rs
// （本函数体内经头部 `use crate:llm:{…}` 消歧，调用点名字不变；同名同步版在 agent.rs）

    // ═══ 证据链召回 + 认知标注原生化 ═══
    async fn cognitive_tag_api() -> Json<serde_json::Value> {
        // 规则标注（对齐 sleep.tag_all_memories 的 COGNITIVE_MAP）：source 含 session→episodic，
        // procedure→procedural，其余按映射默认 semantic
        const MAP: &[(&str, &str)] = &[
            ("fact","semantic"),("decision","semantic"),("lesson","semantic"),
            ("context","semantic"),("preference","semantic"),("plan","episodic"),
            ("procedure","procedural"),("session","episodic"),("crystal","semantic"),
            ("rule","semantic")];
        // 批量 UPDATE 写段（全表 SELECT + 逐行 UPDATE）入
        // spawn_blocking。事务边界：无显式事务——逐条 UPDATE 各自
        // 自动提交（memory.db）；闭包内纯同步无 await。
        let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
            let conn = mem_db();
            let mut rows = conn.prepare(
                "SELECT id,type,source_ref FROM memories WHERE status='active'").unwrap();
            let items: Vec<(String,String,String)> = rows.query_map([], |r| {
                Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?, r.get::<_,String>(2)?))
            }).unwrap().flatten().collect();
            let mut tagged = 0i64;
            for (id, mtype, source) in &items {
                let ct = if source.contains("session") { "episodic" }
                    else if mtype == "procedure" { "procedural" }
                    else { MAP.iter().find(|(k, _)| *k == mtype).map(|(_, v)| *v).unwrap_or("semantic") };
                tagged += conn.execute("UPDATE memories SET cognitive_type=? WHERE id=?",
                    rusqlite::params![ct, id]).unwrap() as i64;
            }
            serde_json::json!({"total": items.len(), "tagged": tagged})
        }).await
        .unwrap_or_else(|e| serde_json::json!({"error": format!("认知标注工作线程异常: {e}")}));
        Json(v)
    }

    // ═══ 队列写 + 槽位配置原生化 ═══
    // queue_add_api 迁出（/ 纯结构搬移
    // 先例——I4 session_autoimport_api 同款）升至 crate 级可测：身份定性拒需编排级
    // 回归测试，serve 内嵌函数不可直达。函数体与路由表绑定零变化（见下方 crate 级定义）。

    async fn queue_cancel_api(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
        let jid: i64 = body["id"].as_str().and_then(|v| v.parse().ok())
            .unwrap_or(body["id"].as_i64().unwrap_or(0));
        // 取消写段（SELECT 状态 + kill -9 子进程 + UPDATE + 遗留
        // run 对账）整体入 spawn_blocking——kill 子进程 status 等待同为
        // 阻塞点。事务边界：无显式事务——SELECT 与 UPDATE 各自自动提交（kernel.db jobs
        // 表）；闭包内纯同步无 await。
        let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
            let conn = Connection::open(kernel_db()).unwrap();
            let row: Option<(String, Option<i64>)> = conn.query_row(
                "SELECT status,pid FROM jobs WHERE id=?", [jid], |r| {
                    Ok((r.get::<_,String>(0)?, r.get::<_,Option<i64>>(1)?)) }).ok();
            let Some((status, pid)) = row else {
                return serde_json::json!({"error": format!("任务 {jid} 不存在")}) };
            let final_st = if status == "queued" {
                conn.execute("UPDATE jobs SET status='cancelled' WHERE id=?", [jid]).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
                "cancelled".to_string()
            } else {
                if let Some(p) = pid {
                    // 门控：kill -9（SIGKILL 强杀）↔ Windows taskkill /F 等价
                    #[cfg(unix)]
                    let _ = std::process::Command::new("kill").args(["-9", &p.to_string()]).status();
                    #[cfg(windows)]
                    let _ = std::process::Command::new("taskkill")
                        .args(["/PID", &p.to_string(), "/F"]).status();
                }
                conn.execute("UPDATE jobs SET status='killed',finished_at=datetime('now') WHERE id=?",
                             [jid]).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
                "killed".to_string()
            };
            sync_legacy_runs(&conn).ok();
            serde_json::json!({"status": final_st})
        }).await
        .unwrap_or_else(|e| serde_json::json!({"error": format!("取消任务工作线程异常: {e}")}));
        Json(v)
    }

    async fn queue_retry_api(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
        let jid = body["id"].as_str().and_then(|v| v.parse().ok())
            .unwrap_or(body["id"].as_i64().unwrap_or(0));
        // 补跑入队写段（queue_conn 开库+DDL+enqueue_job_retry 读改
        // 写）入 spawn_blocking。事务边界：无显式事务——enqueue_job_retry
        // 内部语句各自自动提交（kernel.db）；闭包内纯同步无 await。
        let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
            let Some(conn) = queue_conn() else {
                return serde_json::json!({"ok":false,"error":"queue.db unavailable"});
            };
            match enqueue_job_retry(&conn, jid, true, false) {
                Ok(new_id) => serde_json::json!({"ok":true,"id":new_id,"retry_of":jid}),
                Err(error) => serde_json::json!({"ok":false,"error":error}),
            }
        }).await
        .unwrap_or_else(|e| serde_json::json!({"ok":false,"error": format!("补跑入队工作线程异常: {e}")}));
        Json(v)
    }

    async fn automation_run_retry_api(
        axum::extract::Path(run_id): axum::extract::Path<String>,
    ) -> Json<serde_json::Value> {
        // 补跑读写段（run 查验 + enqueue_job_retry/新 jobs INSERT +
        // automation_runs INSERT + 失败补偿 UPDATE）整体入 spawn_blocking。
        // 事务边界：无显式跨语句事务——各语句各自自动提交（kernel.db jobs/automation_runs
        // 表）；失败补偿（jobs 标 cancelled）为补偿写非回滚，语义保持；闭包内纯同步无 await。
        let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
            let Some(conn) = queue_conn() else {
                return serde_json::json!({"ok":false,"error":"queue.db unavailable"});
            };
            let old: Option<(String, String, Option<i64>, String)> = conn.query_row(
                "SELECT r.definition_id,r.status,r.legacy_job_id,d.kind FROM automation_runs r
                 JOIN automation_definitions d ON d.id=r.definition_id WHERE r.id=?",
                [&run_id], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)),
            ).inspect_err(qr_noise).ok();
            let Some((definition_id, status, job_id, kind)) = old else {
                return serde_json::json!({"ok":false,"error":"运行记录不存在"});
            };
            if !["failed","stopped","skipped","degraded"].contains(&status.as_str()) {
                return serde_json::json!({"ok":false,"error":format!("当前状态 {status} 无需补跑")});
            }
            if let Some(jid) = job_id {
                if let Ok(new_id) = enqueue_job_retry(&conn, jid, true, false) {
                    return serde_json::json!({"ok":true,"id":new_id,"retry_of":run_id});
                }
            }
            let label: String = conn.query_row("SELECT label FROM automation_definitions WHERE id=?", [&definition_id], |r| r.get(0))
                .unwrap_or_else(|_| kind.clone());
            let argv = format!("[\"{kind}\"]");
            if conn.execute("INSERT INTO jobs(kind,label,argv,status,created_at) VALUES(?,?,?,'queued',?)",
                rusqlite::params![kind,label,argv,now_utc()]).is_err() {
                return serde_json::json!({"ok":false,"error":"创建补跑任务失败"});
            }
            let new_jid = conn.last_insert_rowid();
            let new_run_id = format!("run:{}", uuid_v4());
            if let Err(error) = conn.execute(
                "INSERT INTO automation_runs(id,definition_id,legacy_job_id,trigger_kind,status,idempotency_key,phase,created_at)
                 VALUES(?,?,?,'retry','queued',?,'人工补跑',?)",
                rusqlite::params![new_run_id,definition_id,new_jid,format!("catch-up:{run_id}:{}",uuid_v4()),now_utc()],
            ) {
                conn.execute("UPDATE jobs SET status='cancelled',progress='补跑 run 创建失败' WHERE id=?", [new_jid]).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
                return serde_json::json!({"ok":false,"error":error.to_string()});
            }
            serde_json::json!({"ok":true,"id":new_jid,"run_id":new_run_id,"retry_of":run_id})
        }).await
        .unwrap_or_else(|e| serde_json::json!({"ok":false,"error": format!("补跑工作线程异常: {e}")}));
        Json(v)
    }

    async fn model_slots_save_api(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
        // 槽位配置写 data/model_slots.json；云 LLM 支持多提供商有序故障转移。
        if body.as_object().map(|o| o.is_empty()).unwrap_or(true) {
            return Json(serde_json::json!({"ok": false, "error": "slots 为空，拒绝写入"}));
        }
        // 文件读写段（model_slots.json/llm.json 双读+key 保留合并+
        // 双写+审计）入 spawn_blocking（ 模式；异步并发约束「async 上下文不做
        // 磁盘 IO」）。事务边界：无事务——纯文件写（两文件先后覆写，非原子对，旧实现
        // 即此口径，迁移零变化）；闭包内纯同步无 await。
        // 读写核迁出为 model_slots_save_core（纯结构搬移零行为变化，含 provider 条目
        // 可选 meta 写入/保留），迁出原因与搬移口径见该函数头注。
        let v = tokio::task::spawn_blocking(move || model_slots_save_core(body))
            .await
            .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("槽位保存工作线程异常: {e}")}));
        Json(v)
    }

    /// Format a structured skill candidate JSON into Markdown with Triggers, Preconditions, Steps, and Verification.
    pub(crate) fn format_structured_skill_md(cand: &serde_json::Value) -> Option<String> {
        let name = cand["name"].as_str()?.trim();
        if name.is_empty() {
            return None;
        }
        let triggers = cand["triggers"]
            .as_str()
            .or_else(|| cand["trigger"].as_str())
            .unwrap_or("")
            .trim();
        let preconditions = cand["preconditions"].as_str().unwrap_or("").trim();
        let steps: Vec<&str> = cand["steps"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()))
            .collect();
        if steps.is_empty() {
            return None;
        }
        let verification = cand["verification"].as_str().unwrap_or("").trim();
        let mut lines = vec![format!("# {name}"), String::new()];
        if !triggers.is_empty() {
            lines.push("## Triggers".to_string());
            lines.push(triggers.to_string());
            lines.push(String::new());
        }
        if !preconditions.is_empty() {
            lines.push("## Preconditions".to_string());
            lines.push(preconditions.to_string());
            lines.push(String::new());
        }
        lines.push("## Steps".to_string());
        for (i, s) in steps.iter().enumerate() {
            lines.push(format!("{}. {s}", i + 1));
        }
        lines.push(String::new());
        if !verification.is_empty() {
            lines.push("## Verification".to_string());
            lines.push(verification.to_string());
            lines.push(String::new());
        }
        Some(lines.join("\n"))
    }

    // model_test_api 已迁至 apps/kernel/src/http/model_test.rs
    // ═══ skill_discover + wiki_gen（LLM 管线收尾）═══
    async fn skill_discover_api() -> Json<serde_json::Value> {
        // 素材：近期记忆 + 结晶（社区主题簇检测属旧栈，降级省略并注明）
        // 素材读取段（memory.db 三查询：memories/crystals/skills）
        // 入 spawn_blocking；llm_chat.await 留闭包外（段间无事务——
        // 纯读零写入，无「事务跨 await」问题）。闭包内纯同步无 await。
        let (mems, existing) = tokio::task::spawn_blocking(|| -> (Vec<String>, Vec<String>) {
            let mconn = mem_db();
            let mut mems: Vec<String> = vec![];
            if let Ok(mut st) = mconn.prepare(
                "SELECT type,title,content FROM memories WHERE status='active' \
                 ORDER BY importance DESC, created_at DESC LIMIT 20") {
                if let Ok(rows) = st.query_map([], |r| {
                    let t: String = r.get(1)?;
                    let c: String = r.get::<_,String>(2)?.chars().take(120).collect();
                    Ok(format!("- [{}] {t}: {c}", r.get::<_,String>(0)?))
                }) { for x in rows.filter_map(row_ok) { mems.push(x); } }
            }
            if let Ok(mut st) = mconn.prepare(
                "SELECT title,content FROM crystals WHERE COALESCE(archived,0)=0 ORDER BY created_at DESC LIMIT 5") {
                if let Ok(rows) = st.query_map([], |r| {
                    let t: String = r.get(0)?;
                    let c: String = r.get::<_,String>(1)?.chars().take(120).collect();
                    Ok(format!("- [结晶] {t}: {c}"))
                }) { for x in rows.filter_map(row_ok) { mems.push(x); } }
            }
            let mut existing = vec![];
            if let Ok(mut st) = mconn.prepare("SELECT name FROM skills") {
                if let Ok(rows) = st.query_map([], |r| r.get::<_,String>(0)) {
                    for x in rows.filter_map(row_ok) { existing.push(x); }
                }
            }
            (mems, existing)
        }).await
        .unwrap_or_else(|e| (vec![format!("素材读取工作线程异常: {e}")], vec![]));
        if mems.is_empty() { return Json(serde_json::json!([])); }
        let listing = mems.join("\n");
        let existing_str = if existing.is_empty() { "（无）".to_string() } else { existing.join("；") };
        let prompt = format!(
            "你是流程发现器。从工作记忆中识别出团队反复执行但从未写成文档的操作流程/方法论，\n\
             提炼为可复用技能候选。要求：①步骤化（3-8步）②有明确触发场景③是可教的流程而非一条知识点。\n\
             已有技能（不要重复）：{existing_str}\n\
             输出JSON数组：[{{\"name\": \"技能名\", \"triggers\": \"什么时候用\", \"preconditions\": \"前置条件\", \"steps\": [\"步骤1\"], \"verification\": \"验收标准\", \"confidence\": 0.8}}]。\n\
             没有值得提炼的就返回空数组——宁缺毋滥。");
        let listing_t: String = listing.chars().take(3500).collect();
        let sys = crate::prompts::prompt_for_space(crate::prompts::SKILL_DISCOVER_SYS, None, None);
        let r = llm_chat(&sys, &format!("近期工作记忆与知识结晶：\n{listing_t}\n\n{prompt}"), 1600).await;
        match r {
            Err(e) => Json(serde_json::json!({"error": e})),
            Ok(text) => {
                let arr = extract_json(&text)
                    .as_ref().and_then(|v| v.as_array()).cloned().unwrap_or_default();
                let out: Vec<serde_json::Value> = arr.into_iter()
                    .filter(|c| c["name"].as_str().map(|n| !existing.contains(&n.to_string())).unwrap_or(false))
                    .map(|mut c| {
                        if c.get("trigger").and_then(|v| v.as_str()).unwrap_or("").is_empty() {
                            if let Some(t) = c.get("triggers").cloned() {
                                c["trigger"] = t;
                            }
                        } else if c.get("triggers").and_then(|v| v.as_str()).unwrap_or("").is_empty() {
                            if let Some(t) = c.get("trigger").cloned() {
                                c["triggers"] = t;
                            }
                        }
                        if let Some(md) = format_structured_skill_md(&c) {
                            c["markdown"] = serde_json::json!(md);
                        }
                        c
                    })
                    .collect();
                Json(serde_json::Value::Array(out))
            }
        }
    }

    /// Stage validated skill discovery candidates into `kernel.db:pending` with `type='skill'`.
    /// Idempotent across both `memory.db:skills` and existing pending skill candidates.
    fn enqueue_skill_candidates_on(
        kconn: &Connection,
        mconn: &Connection,
        candidates: &[serde_json::Value],
    ) -> serde_json::Value {
        ensure_pending(kconn);
        let existing_skills: std::collections::HashSet<String> = mconn
            .prepare("SELECT name FROM skills")
            .and_then(|mut st| {
                st.query_map([], |r| r.get::<_, String>(0))
                    .map(|it| it.filter_map(row_ok).map(|s| s.trim().to_lowercase()).collect())
            })
            .unwrap_or_default();
        let mut existing_pending: std::collections::HashSet<String> = kconn
            .prepare("SELECT title FROM pending WHERE type='skill'")
            .and_then(|mut st| {
                st.query_map([], |r| r.get::<_, String>(0))
                    .map(|it| it.filter_map(row_ok).map(|s| s.trim().to_lowercase()).collect())
            })
            .unwrap_or_default();
        let mut enqueued = Vec::new();
        let mut skipped = 0usize;
        for c in candidates.iter().take(20) {
            let name: String = c["name"].as_str().unwrap_or("").trim().chars().take(40).collect();
            if name.is_empty() {
                skipped += 1;
                continue;
            }
            let key = name.to_lowercase();
            if existing_skills.contains(&key) || existing_pending.contains(&key) {
                skipped += 1;
                continue;
            }
            let md = c["markdown"]
                .as_str()
                .map(str::to_string)
                .or_else(|| format_structured_skill_md(c))
                .or_else(|| c["body"].as_str().map(str::to_string))
                .unwrap_or_default();
            if md.trim().is_empty() {
                skipped += 1;
                continue;
            }
            let conf = c["confidence"].as_f64().unwrap_or(0.8).clamp(0.0, 1.0);
            let pid = format!("pend_sk_{}", &uuid_v4()[..10]);
            if kconn
                .execute(
                    "INSERT INTO pending(id,title,content,type,importance,confidence,source_ref,created_at,space_id) \
                     VALUES(?,?,?,'skill',0.7,?,'skill_discover',?,'default')",
                    rusqlite::params![pid, name, md, conf, now_utc()],
                )
                .is_ok()
            {
                existing_pending.insert(key);
                enqueued.push(serde_json::json!({"id": pid, "name": name}));
            } else {
                skipped += 1;
            }
        }
        serde_json::json!({
            "ok": true,
            "enqueued": enqueued.len(),
            "skipped": skipped,
            "items": enqueued,
        })
    }

    async fn skill_discover_enqueue_api(
        headers: axum::http::HeaderMap,
        uri: axum::http::Uri,
        Json(body): Json<serde_json::Value>,
    ) -> axum::response::Response {
        use axum::response::IntoResponse;
        if identity_principal_of(&headers, &uri).is_some() {
            return (
                axum::http::StatusCode::FORBIDDEN,
                Json(serde_json::json!({"ok": false, "error": "skill discovery enqueue requires owner/root privileges"})),
            )
                .into_response();
        }
        let candidates = match body.get("candidates").and_then(|v| v.as_array()).cloned() {
            Some(list) => list,
            None => {
                let Json(discovered) = skill_discover_api().await;
                if let Some(err) = discovered.get("error") {
                    return (
                        axum::http::StatusCode::BAD_GATEWAY,
                        Json(serde_json::json!({"ok": false, "error": err})),
                    )
                        .into_response();
                }
                discovered.as_array().cloned().unwrap_or_default()
            }
        };
        let res = tokio::task::spawn_blocking(move || -> serde_json::Value {
            let Ok(kconn) = Connection::open(&kernel_db()) else {
                return serde_json::json!({"ok": false, "error": "kernel.db unavailable"});
            };
            let _ = kconn.busy_timeout(std::time::Duration::from_millis(5000));
            let mconn = match mem_db_raw() {
                Ok(c) => c,
                Err(e) => return serde_json::json!({"ok": false, "error": format!("memory.db unavailable: {e}")}),
            };
            enqueue_skill_candidates_on(&kconn, &mconn, &candidates)
        })
        .await
        .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("skill enqueue worker failed: {e}")}));
        Json(res).into_response()
    }

    // wiki_gen_api 已迁至 apps/kernel/src/http/wiki_gen.rs
    // ═══ / 配套：审裁计划列表（历史与状态可查询）═══
    // ═══ ：空间列表/创建 ═══
    // spaces_list_api 已迁出（ 先例）+ spawn_blocking 迁移
    // spaces_stats_api 已迁出（ 先例，纯结构搬移行为
    // 零变化）+ spawn_blocking 迁移——详见模块级定义处注释

    /// 空间重命名（双库镜像同步；name UNIQUE 撞名报错）
    async fn spaces_rename_api(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
        let sid = body["space_id"].as_str().unwrap_or_default().trim().to_string();
        let name = body["name"].as_str().unwrap_or_default().trim().to_string();
        if sid.is_empty() || name.is_empty() {
            return Json(serde_json::json!({"ok": false, "error": "space_id 与 name 必填"}));
        }
        if sid == "default" {
            return Json(serde_json::json!({"ok": false, "error": "默认空间不可重命名"}));
        }
        // 改名写段入 spawn_blocking。
        // 事务边界：无显式跨库事务——memory.db spaces UPDATE 与 kernel.db 镜像 UPDATE
        // 两库各自自动提交（镜像失败仅留痕容忍，实现口径不变）；闭包内纯同步无 await。
        let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
            let conn = mem_db();
            spaces_ensure_sharing(&conn);
            let n = conn.execute("UPDATE spaces SET name=? WHERE id=?", rusqlite::params![name, sid]).unwrap_or(0);
            if n == 0 { return serde_json::json!({"ok": false, "error": "空间不存在"}); }
            let _ = Connection::open(&kernel_db()).map(|k| k.execute(
                "UPDATE spaces SET name=? WHERE id=?", rusqlite::params![name, sid]));
            audit("spaces.rename", &sid, &name);
            serde_json::json!({"ok": true})
        }).await
        .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("空间改名工作线程异常: {e}")}));
        Json(v)
    }

    /// 空间归档/恢复（归档=不进检索并入与切换器，数据全保留）
    async fn spaces_archive_api(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
        let sid = body["space_id"].as_str().unwrap_or_default().trim().to_string();
        let archived = body["archived"].as_bool().unwrap_or(true);
        if sid.is_empty() { return Json(serde_json::json!({"ok": false, "error": "space_id 必填"})); }
        if sid == "default" {
            return Json(serde_json::json!({"ok": false, "error": "默认空间不可归档"}));
        }
        // 归档写段入 spawn_blocking。
        // 事务边界：无显式事务——spaces 单条 UPDATE + L2 audit 单行 INSERT（memory.db
        // 各自自动提交）；闭包内纯同步无 await。
        let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
            let conn = mem_db();
            spaces_ensure_sharing(&conn);
            let n = conn.execute("UPDATE spaces SET archived=? WHERE id=?",
                rusqlite::params![i64::from(archived), sid]).unwrap_or(0);
            if n == 0 { return serde_json::json!({"ok": false, "error": "空间不存在"}); }
            audit("spaces.archive", &sid, if archived { "1" } else { "0" });
            serde_json::json!({"ok": true, "archived": archived})
        }).await
        .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("空间归档工作线程异常: {e}")}));
        Json(v)
    }

    /// 空间删除（仅空空间：记忆/语料/实体全零才允许，双库同删）
    async fn spaces_delete_api(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
        let sid = body["space_id"].as_str().unwrap_or_default().trim().to_string();
        if sid.is_empty() { return Json(serde_json::json!({"ok": false, "error": "space_id 必填"})); }
        if sid == "default" {
            return Json(serde_json::json!({"ok": false, "error": "默认空间不可删除"}));
        }
        // 删除段（双库计数守卫 + 双 DELETE + 审计）入
        // spawn_blocking。事务边界：无显式跨库事务——memory.db/kernel.db
        // 各自 DELETE 自动提交（守卫先行，空空间才删，实现口径不变）；闭包内纯同步无 await。
        let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
            let mem = mem_db();
            spaces_ensure_sharing(&mem);
            let exists: i64 = mem.query_row("SELECT COUNT(*) FROM spaces WHERE id=?", [&sid],
                |r| r.get(0)).unwrap_or(0);
            if exists == 0 { return serde_json::json!({"ok": false, "error": "空间不存在"}); }
            let m: i64 = mem.query_row("SELECT COUNT(*) FROM memories WHERE space_id=?", [&sid],
                |r| r.get(0)).unwrap_or(0);
            let kernel = Connection::open(&kernel_db()).unwrap_or_else(|_| mem_db());
            let (chunks, entities): (i64, i64) = kernel.query_row(
                "SELECT (SELECT COUNT(*) FROM chunks WHERE space_id=?), (SELECT COUNT(*) FROM kg_entities WHERE space_id=?)",
                rusqlite::params![sid, sid], |r| Ok((r.get(0)?, r.get(1)?))).unwrap_or((0, 0));
            if m + chunks + entities > 0 {
                return serde_json::json!({"ok": false,
                    "error": format!("空间非空（记忆 {m} · 语料块 {chunks} · 实体 {entities}），请先清空或归档")});
            }
            let _ = mem.execute("DELETE FROM spaces WHERE id=?", [&sid]);
            let _ = kernel.execute("DELETE FROM spaces WHERE id=?", [&sid]);
            audit("spaces.delete", &sid, "empty-removed");
            serde_json::json!({"ok": true})
        }).await
        .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("空间删除工作线程异常: {e}")}));
        Json(v)
    }

    async fn spaces_create_api(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
        let name = body["name"].as_str().unwrap_or_default().trim().to_string();
        if name.is_empty() {
            return Json(serde_json::json!({"ok": false, "error": "name 必填"}));
        }
        // 创建时可指定共享语义（缺省 strict 防误写）
        let sharing = body["sharing"].as_str().unwrap_or("strict").trim().to_string();
        if !["strict", "shared", "observed"].contains(&sharing.as_str()) {
            return Json(serde_json::json!({"ok": false, "error": "sharing 须为 strict/shared/observed"}));
        }
        let raw_lang = body["language"].as_str().unwrap_or("").trim();
        let language = if raw_lang.is_empty() {
            String::new()
        } else {
            match parse_content_language(raw_lang) {
                Some(ContentLanguage::Auto) => "auto".to_string(),
                Some(ContentLanguage::En) => "en".to_string(),
                Some(ContentLanguage::ZhCn) => "zh-CN".to_string(),
                None => return Json(serde_json::json!({"ok": false, "error": "invalid language"})),
            }
        };
        let sid = format!("sp_{}", &uuid_v4()[..8]);
        let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S+00:00").to_string();
        // 创建写段入 spawn_blocking。
        // 事务边界：无显式跨库事务——memory.db spaces INSERT 与 kernel.db 镜像 INSERT
        // （ 修复口径）两库各自自动提交（镜像失败仅留痕）；闭包内纯同步无 await。
        let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
            let conn = mem_db();
            spaces_ensure_sharing(&conn);
            spaces_ensure_language(&conn);
            let n = conn.execute("INSERT OR IGNORE INTO spaces(id,name,created_at,sharing,language) VALUES(?,?,?,?,?)",
                rusqlite::params![sid, name, now, sharing, language]).unwrap();
            if n == 0 { return serde_json::json!({"ok": false, "error": "空间名已存在"}); }
            // 修复：kernel.db 镜像同步登记（sync 事件校验曾只查 kernel.db——非 default 空间一律被拒）
            if let Ok(k) = Connection::open(&kernel_db()) {
                spaces_ensure_language(&k);
                k.execute(
                    "INSERT OR IGNORE INTO spaces(id,name,created_at,language) VALUES(?,?,?,?)",
                    rusqlite::params![sid, name, now, language]).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
            }
            serde_json::json!({"ok": true, "id": sid, "name": name, "language": language})
        }).await
        .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("空间创建工作线程异常: {e}")}));
        Json(v)
    }

    // 空间共享语义切换（乐观锁+审计——语义变更影响全员可见性）
    async fn spaces_sharing_api(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
        let sid = body["space_id"].as_str().unwrap_or_default().trim().to_string();
        let sharing = body["sharing"].as_str().unwrap_or_default().trim().to_string();
        let expected = body["expected_sharing"].as_str().unwrap_or_default().trim().to_string();
        if sid.is_empty() || expected.is_empty() || !["strict", "shared", "observed"].contains(&sharing.as_str()) {
            return Json(serde_json::json!({"error": "space_id/expected_sharing 必填；sharing 须为 strict/shared/observed"}));
        }
        // 共享语义切换写段（乐观锁 UPDATE + audit_log INSERT）入
        // spawn_blocking。事务边界：无显式事务——UPDATE 与审计 INSERT
        // 各自自动提交（memory.db）；乐观锁由 WHERE COALESCE(sharing,'strict')=? 承载，
        // 实现口径不变；闭包内纯同步无 await。
        let v = tokio::task::spawn_blocking(move || -> serde_json::Value {
            let conn = mem_db();
            spaces_ensure_sharing(&conn);
            let n = conn.execute(
                "UPDATE spaces SET sharing=? WHERE id=? AND COALESCE(sharing,'strict')=?",
                rusqlite::params![sharing, sid, expected]).unwrap_or(0);
            if n == 0 { return serde_json::json!({"error": "空间不存在或共享语义已变（可能已被修改）"}); }
            let _ = conn.execute(
                "INSERT INTO audit_log(ts,user,action,target_id,details) VALUES(datetime('now'),'app','spaces.sharing',?,?)",
                rusqlite::params![sid, serde_json::json!({"sharing": sharing, "expected": expected}).to_string()]);
            serde_json::json!({"ok": true, "space_id": sid, "sharing": sharing})
        }).await
        .unwrap_or_else(|e| serde_json::json!({"error": format!("共享语义切换工作线程异常: {e}")}));
        Json(v)
    }

    let empty_gets_arr = ["activity", "charts", "graph", "graph_bridges", "graph_insight",
        "memory_graph", "pending", "queue_status", "usage_stats"];
    let empty_gets_obj = ["audit_log", "config", "intelligence", "model_slots", "quota",
        "wiki_read"];
    let _ = (empty_gets_arr, empty_gets_obj);
    let app = axum::Router::new()
        .route("/", get(|| async { axum::response::Redirect::permanent("/ui") }))
        .route("/api/runtime", get(runtime_api))
        .route("/docs", get(docs_page))
        .route("/docs/", get(docs_page))
        .route("/skill.md", get(skill_md_page))
        .route("/mcp", post(mcp_http_api).get(mcp_get_reject))
        // 更新下载站（data/updater，经 traefik 按 Host+PathPrefix 公开；只读静态文件）
        .route("/updater/latest.json", get(updater_latest))
        .route("/updater/{file}", get(updater_file))
        // 公网代理唯一允许转发的业务白名单；本机 /api/* 不在公网路由中。
        .route("/remote-api/v1/capabilities", get(remote_capabilities))
        .route("/remote-api/v1/whoami", get(remote_whoami))
        .route("/remote-api/v1/spaces", get(remote_spaces))
        .route("/remote-api/v1/search", post(remote_search))
        .route("/remote-api/v1/memories", get(remote_memories))
        .route("/remote-api/v1/memory", get(remote_memory))
        .route("/remote-api/v1/graph", get(remote_graph))
        .route("/remote-api/v1/drafts", post(remote_drafts))
        .route("/remote-api/v1/sync-status", get(remote_sync_status))
        .route("/remote-api/{*rest}", any(remote_not_found))
        .route("/remote", get(remote_ui_index))
        .route("/remote/", get(remote_ui_index))
        .route("/remote/{file}", get(remote_ui_file))
        .route("/api/search", post(search_api))
        .route("/api/graph_search", post(graph_search))
        .route("/api/memories", get(memories_list))
        .route("/api/v2/objects/resolve", get(object_resolve_api))
        .route("/api/v2/automations", get(automation_definitions_api).post(automation_definition_create_api))
        .route("/api/v2/automations/{id}/confirm", post(automation_definition_confirm_api))
        .route("/api/v2/automations/{id}/pause", post(automation_definition_pause_api))
        .route("/api/v2/automations/{id}/resume", post(automation_definition_resume_api))
        .route("/api/v2/automations/{id}/schedule", post(automation_schedule_update_api))
        .route("/api/v2/automations/{id}/schedule/preview", get(automation_schedule_preview_api))
        .route("/api/v2/automations/{id}/budget", get(automation_budget_api))
        .route("/api/v2/automations/{id}/run", post(automation_run_start_api))
        .route("/api/v2/automation-runs", get(automation_runs_api))
        .route("/api/v2/automation-runs/{id}/stop", post(automation_run_stop_api))
        .route("/api/v2/automation-runs/{id}/retry", post(automation_run_retry_api))
        .route("/api/v2/automation-usage", get(automation_usage_api))
        .route("/api/v2/memories/asof", get(memories_asof_api))
        .route("/api/v2/asof/joint", get(asof_joint_api))
        .route("/api/v2/graph/neighborhood", get(graph_neighborhood_api))
        .route("/api/v2/graph/path", get(graph_path_v2_api))
        .route("/api/v2/graph/interpret", post(graph_interpret_api))
        .route("/api/v2/graph/interpret/{run_id}", get(graph_interpret_run_api))
        .route("/api/v2/index/status", get(index_status_api))
        .route("/api/v2/index/optimize", post(index_optimize_api))
        .route("/api/v2/index/checkup", get(index_checkup_api))
        .route("/api/v2/review/feed", get(review_feed_api))
        .route("/api/v2/review/act", post(review_act_api))
        .route("/api/v2/review/duplicate_clusters", get(review_duplicate_clusters_api))
        .route("/api/v2/review/duplicate_clusters/act", post(review_duplicate_cluster_act_api))
        // 增强项：未验证的已归类记忆列表（按类型/模块筛）与整批确认（带一句依据，可按批回滚）。
        .route("/api/v2/review/unverified", get(review_unverified_api))
        .route("/api/v2/review/confirm_batch", post(review_confirm_batch_api))
        .route("/api/v2/health/metrics", get(health_metrics_api))
        .route("/api/v2/upgrade/status", get(http::upgrade::upgrade_status_api))
        .route("/api/v2/integrations", get(integrations_api))
        .route("/api/v2/integrations/doctor", get(integrations_doctor_api))
        .route("/api/v2/threads/{file}/messages", get(thread_messages_api))
        .route("/api/v2/threads/{file}/derivations", get(thread_derivations_api))
        .route("/api/v2/sessions", get(session_index::sessions_v2_list_api))
        .route("/api/v2/sessions/search", get(session_index::sessions_v2_search_api))
        .route("/api/v2/sessions/status", get(session_index::sessions_v2_status_api))
        .route("/api/v2/sessions/detail", get(session_index::session_v2_detail_query_api))
        .route("/api/v2/sessions/export", get(session_index::session_v2_export_api))
        .route("/api/v2/sessions/rename", post(session_index::session_v2_rename_api))
        .route("/api/v2/sessions/delete", post(session_index::session_v2_delete_api))
        .route("/api/v2/sessions/sync_meta", post(session_index::sessions_v2_sync_meta_api))
        .route("/api/v2/handoffs", get(http::sessions::handoffs_list_api))
        .route("/api/v2/handoffs/emit", post(http::sessions::handoff_emit_api))
        .route("/api/v2/handoffs/claim", post(http::sessions::handoff_claim_api))
        .route("/api/v2/sessions/{key}", get(session_index::session_v2_detail_api))
        .route("/api/v2/thread-messages/distill/preview", post(thread_distill_preview_api))
        .route("/api/v2/thread-messages/distill/apply", post(thread_distill_apply_api))
        .route("/api/v2/sources", get(sources_list_api))
        .route("/api/v2/sources/{file}", get(source_detail_api))
        .route("/api/v2/sources/{file}/reparse", post(source_reparse_api))
        .route("/api/v2/sources/{file}/distill", post(source_distill_api))
        .route("/api/v2/sources/url", post(source_url_ingest_api))
        .route("/api/v2/sources/{file}/ask", post(source_ask_api))
        .route("/api/v2/sources/{file}/extract/preview", get(source_extract_preview_api))
        .route("/api/v2/sources/{file}/extract/apply", post(source_extract_apply_api))
        .route("/api/v2/agent-tasks", get(agent_tasks_api).post(agent_task_create_api))
        .route("/api/v2/agent-tasks/{id}/activate", post(agent_task_activate_api))
        .route("/api/v2/agent-tasks/{id}/run", post(agent_task_run_api))
        .route("/api/v2/agent-tasks/{id}/update", post(crate::agent::agent_task_update_api))
        .route("/api/v2/agent-tasks/{id}/plans", get(agent_plans_api).post(agent_plan_create_api))
        .route("/api/v2/agent-tasks/{id}/runs", get(agent_runs_api))
        .route("/api/v2/agent/runs/{run_id}/export", get(agent_run_export_api))
        .route("/api/v2/agent/runs/{run_id}/files", get(agent_run_files_api))
        .route("/api/v2/search/suggest", get(search_suggest_api))
        .route("/api/v2/fs", get(fs_api).post(fs_write_api))
        // 块覆写编辑层——GET 预填读（原块全文+当前覆写）/POST UPSERT；DELETE 撤销
        // 走 delete 端点。写侧两枚过 fs_write 同款写闸（关闸 403）；读侧只读无闸
        .route("/api/v2/chunk_override", get(chunk_override_get_api).post(chunk_override_api))
        .route("/api/v2/chunk_override_delete", post(chunk_override_delete_api))
        .route("/api/v2/fs_write_status", get(fs_write_status_api))
        .route("/api/v2/search", post(search_v2_api))
        .route("/api/v2/tree", get(tree_api))
        .route("/api/v2/wiki/topics", get(wiki_topics_list_api).post(wiki_topics_rebuild_api))
        .route("/api/v2/wiki/topics/summarize", post(wiki_topics_summarize_api))
        .route("/api/v2/wiki/overview", get(http::wiki_gen::wiki_overview_api))
        .route("/api/v2/kg/slim", post(kg::kg_entity_slim_api))
        .route("/api/v2/labels", get(labels_list_api))
        .route("/api/v2/labels/rename", post(labels_rename_api))
        .route("/api/stats", get(stats_api))
        .route("/api/query_stats", get(query_stats_api)) // U3：查询调用方三维统计（身份白名单外，默认拒）
        .route("/api/maint/i8-backfill", post(i8_backfill_api))
        .route("/api/governance/shadow-report", get(shadow_report_api))
        .route("/api/retrieval/engine", post(retrieval_engine_post))
        .route("/api/v2/stats/activity", get(stats_activity_api))
        .route("/api/v2/stats/ledger", get(stats_ledger_api))
        .route("/api/v2/stats/jobs", get(stats_jobs_api))
        .route("/api/v2/stats/governance", get(stats_governance_api))
        .route("/api/v2/stats/embed_cache", get(stats_embed_cache_api)) // 0.6.87 W1a
        .route("/api/ontology", get(ontology_api).post(ontology_save_api))
        .route("/api/entity_merge_restore", post(entity_merge_restore_api))
        .route("/ui", get(ui_index))
        .route("/ui/", get(ui_index))
        .route("/ui/favicon.svg", get(|| async {
            ([(axum::http::header::CONTENT_TYPE, "image/svg+xml")],
             read_ui_file("favicon.svg").map(|(b, _)| b).unwrap_or_default())
        }))
        .route("/ui/manifest.webmanifest", get(|| async {
            ([(axum::http::header::CONTENT_TYPE, "application/manifest+json")],
             read_ui_file("manifest.webmanifest").map(|(b, _)| b).unwrap_or_default())
        }))
        .route("/api/spaces", get(spaces_list_api).post(spaces_create_api))
        .route("/api/sync/push", post(sync_push_api))
        .route("/api/sync/pull", get(sync_pull_api))
        .route("/api/sync/status", get(sync_status_api))
        .route("/api/sync/capabilities", get(sync_capabilities_api))
        .route("/api/extract_memories", post(extract_memories_api))
        .route("/api/claims_check", post(claims_check_api))
        // GUI 卡死claims_check 异步任务面（start=立即返回句柄，
        // task=只读进度/结果快照查询；句柄/进度仅存内存，进程重启失效）
        .route("/api/claims_check/start", post(claims_check_start_api))
        .route("/api/claims_check/task", get(claims_check_task_api))
        .route("/api/backup/create", get(backup_create_api))
        .route("/api/backup/history", get(backup_history_api))
        .route("/api/ingest", post(ingest_api))
        // 零产出修复（owner 凭据；body {doc_id|source}）——取 corpus 原文幂等重灌
        .route("/api/admin/reprocess", post(admin_reprocess_api))
        // 双时间轴存量回填（幂等，occurred 有值跳过）——admin_reprocess 同权限面
        .route("/api/admin/backfill_occurred", post(admin_backfill_occurred_api))
        // I1-probe：四把关键锁持有者登记查询（只读无锁原子表；楔死复发诊断降为查表）
        .route("/api/admin/lock_probes", get(lock_probes_api))
        .route("/api/restore/preview", get(restore_preview_api))
        .route("/api/backup/restore", post(backup_restore_api))
        .route("/api/backup/settings/create", get(settings_backup_create_api))
        .route("/api/backup/settings/history", get(settings_backup_history_api))
        .route("/api/backup/settings/restore", post(settings_backup_restore_api))
        .route("/api/sync/blob/{id}/init", post(sync_blob_init_api))
        .route("/api/sync/blob/{id}/chunk", post(sync_blob_chunk_api))
        .route("/api/sync/blob/{id}/complete", post(sync_blob_complete_api))
        .route("/api/sync/blob/{id}/status", get(sync_blob_status_api))
        .route("/ui/assets/{file}", get(ui_asset))
        .route("/api/entity_merge_candidates", get(entity_merge_candidates_api))
        .route("/api/entity_merge_preview", post(entity_merge_preview_api))
        .route("/api/entity_merge_apply", post(entity_merge_apply_api))
        .route("/api/ontology_validate", post(ontology_validate_api))
        .route("/api/briefing", get(briefing_route_api))
        .route("/api/v2/spaces/sharing", post(spaces_sharing_api))
        .route("/api/v2/storage", get(storage_stats_api))
        .route("/api/v2/spaces/stats", get(spaces_stats_api))
        .route("/api/v2/spaces/rename", post(spaces_rename_api))
        .route("/api/v2/spaces/archive", post(spaces_archive_api))
        .route("/api/v2/spaces/delete", post(spaces_delete_api))
        .route("/api/v2/rules", get(rules_api).post(rules_post))
        .route("/api/v2/rules/propose-auto", post(rules_propose_auto_api))
        .route("/api/v2/rules/act", post(rules_act_api))
        .route("/api/v2/rules/{id}/outcome", post(rule_outcome_api))
        .route("/api/v2/context/bundle", get(context_bundle_api))
        .route("/api/v2/context/pack", post(context_pack_api))
        // 变更→影响面——从 diff 抽代码锚点，反查引用了被改代码的
        // 现行记忆与规则，可挂 impact 复核票（diff 正文只作输入，绝不落库）
        .route("/api/v2/impact/scan", post(impact_scan_api))
        .route("/api/v2/views", get(views_api).post(views_post_api))
        .route("/api/v2/views/{id}", delete(views_delete_api))
        .route("/api/intelligence", get(intelligence_api).post(intelligence_post))
        .route("/api/config", get(config_api).post(config_post))
        .route("/api/flags", get(flags_api))
        .route("/api/flag_resolve", post(flag_resolve_api))
        .route("/api/follow_ups", get(follow_ups_api))
        .route("/api/follow_up", post(follow_up_api))
        .route("/api/crystals", get(crystals_api))
        .route("/api/crystal_detail", get(crystal_detail_api))
        .route("/api/threads", get(threads_api))
        .route("/api/thread_detail", get(thread_detail_api))
        .route("/api/artifacts", get(artifacts_api))
        .route("/api/artifact_detail", get(artifact_detail_api))
        .route("/api/artifact_save", post(artifact_save_api))
        .route("/api/skill_list", get(skill_list_api))
        .route("/api/charts", get(charts_api))
        .route("/api/graph", get(graph_api))
        .route("/api/kg/invalidate", post(kg_invalidate_api))
        .route("/api/kg/edges", get(kg_edges_api))
        .route("/api/graph_bridges", get(graph_bridges_api))
        .route("/api/graph_path", get(graph_path_api))
        .route("/api/graph_rank", post(graph_rank_api))
        .route("/api/v2/graph/ask", post(graph_ask_api))
        .route("/api/v2/export/wiki", post(wiki_export_api))
        .route("/api/v2/import/nmem", post(nmem_import_api))
        .route("/api/v2/sources/report", post(source_report_api))
        .route("/api/v2/objects/browse", get(objects_browse_api))
        .route("/api/artifact_append", post(artifact_append_api))
        .route("/api/memory_detail", get(memory_detail_api))
        .route("/api/memory_graph", get(memory_graph_api))
        .route("/api/v2/lineage", get(lineage_v2_api))
        .route("/api/activity", get(activity_api))
        .route("/api/queue", get(queue_api))
        .route("/api/model_slots", get(model_slots_api))
        .route("/api/wiki_list", get(wiki_list_api))
        .route("/api/entity_detail", get(entity_detail_api))
        .route("/api/pending", get(pending_api))
        .route("/api/llm_config", get(llm_config_get).post(llm_config_post))
        .route("/api/v2/llm/health", get(llm_health_api))
        .route("/api/v2/llm/models", get(llm_models_api))
        .route("/api/v2/token_budget", get(token_budget_api))
        .route("/api/model_status", get(model_status_api))
        .route("/api/model_download", post(model_download_api))
        .route("/api/local_llm/status", get(local_llm_status_api))
        .route("/api/local_llm/download", post(local_llm_download_api))
        // 基础写操作原生化：全新安装零旧生产线依赖。
        .route("/api/remember", post(remember_api))
        .route("/api/wiki_gen", post(http::wiki_gen::wiki_gen_api))
        // wiki 页修订历史回滚（复用 artifacts 版本链；本机写面与 wiki_gen 同性质，
        // 不进 identity_api_allowed 白名单，handler 无另设守卫）
        .route("/api/wiki_rollback", post(wiki_rollback_api))
        .route("/api/pending_resolve", post(pending_resolve_api))
        .route("/api/add_document", post(add_document_api))
        .route("/api/adjudicate", post(adjudicate_preview_api))
        .route("/api/adjudicate_apply", post(adjudicate_apply_api))
        .route("/api/adjudicate_plans", get(adjudicate_plans_api))
        .route("/api/claim_review", post(claim_review_api))
        .route("/api/v2/links/suggest", post(links_suggest_api))
        .route("/api/v2/graph/centrality", get(graph_centrality_api))
        .route("/api/v2/links/normalize", post(links_normalize_api))
        .route("/api/memory_link", post(memory_link_api))
        .route("/api/queue/add", post(queue_add_api))
        .route("/api/queue/cancel", post(queue_cancel_api))
        .route("/api/queue/retry", post(queue_retry_api))
        .route("/api/queue_log", get(queue_log_api))
        // 任务重跑/执行日志 v2 端点——实例级运维面（身份 key 拒，
        // handler 守卫纵深防御）；旧 /api/queue/retry 与 /api/queue_log 保持不动（兼容锚）
        .route("/api/v2/queue/retry", post(queue_retry_v2_api))
        .route("/api/v2/queue/log/{id}", get(queue_log_v2_api))
        .route("/api/queue_status", get(queue_status_api))
        .route("/api/graph_insight", get(graph_insight_api))
        .route("/api/graph_insight_hist", get(graph_insight_hist_api))
        .route("/api/model_test", post(http::model_test::model_test_api))
        .route("/api/model_slots_save", post(model_slots_save_api))
        .route("/api/skill_add", post(skill_add_api))
        .route("/api/skill_drop", post(skill_drop_api))
        .route("/api/skill_discover", get(skill_discover_api).post(skill_discover_enqueue_api))
        .route("/api/v2/skills/proposals", get(skill_proposals_api))
        .route("/api/v2/skills/propose", post(skill_propose_api))
        .route("/api/v2/skills/bench", post(skill_bench_api))
        .route("/api/v2/skills/apply", post(skill_apply_api))
        .route("/api/v2/skills/outcome", post(skill_outcome_api))
        .route("/api/wiki_read", post(wiki_read_api))
        .route("/api/audit_log", get(audit_log_api))
        .route("/api/v2/logs/runtime", get(runtime_log_api))
        .route("/api/v2/kernel_log", get(kernel_log_api))
        .route("/api/v2/client_log", post(client_log_api))
        .route("/api/session_scan", get(session_scan_api))
        .route("/api/session_autoimport", post(http::sessions::session_autoimport_api))
        .route("/api/session_import", post(http::sessions::session_import_api))
        .route("/api/v2/sessions/import_batch", post(http::sessions::sessions_import_batch_api))
        .route("/api/session_upload", post(http::sessions::session_upload_api))
        .route("/api/doc_supplement", post(doc_supplement_api))
        .route("/api/write_document", post(write_document_api))
.route("/api/improve", post(improve_api))
        .route("/api/recall_evidence", get(recall_evidence_api))
        .route("/api/sleep_stats", get(sleep_stats_api))
.route("/api/forget", post(forget_stale_api))
        .route("/api/v2/memories/archive", get(memories_archive_api))
        .route("/api/v2/memories/restore", post(memories_restore_api))
        // Phase E2：显式编辑快照与安全回滚（仅本机/管理员，不入身份白名单）
        .route("/api/v2/memories/edit", post(memory_edit_api))
        .route("/api/v2/memories/rollback", post(memory_rollback_api))
        // 记忆有效期——设置/清除 valid_to，到期由夜间链挂 expired 复核票
        .route("/api/v2/memories/validity", post(memory_validity_api))
        // 增强项：分类演练——只读，量分类吻合率（不落账本、不建不改类型）
        .route("/api/v2/memories/classify_dry_run", post(classify_dry_run_api))
        // 增强项 / ：存量同来源合并（缺省干跑）与合并回滚；元数据修改与回滚的薄接口。
        // 四条都只对本机与 root 开放（不进身份密钥白名单：会写库或花模型额度）
        .route("/api/v2/memories/merge_dups", post(merge_dups_api))
        .route("/api/v2/memories/merge_dups_rollback", post(merge_dups_rollback_api))
        .route("/api/v2/memories/meta_update", post(meta_update_api))
        .route("/api/v2/memories/meta_rollback", post(meta_rollback_api))
        // 增强项：存量回填类型（缺省干跑）与规则法模块归属（缺省干跑）。
        // 两条都只对本机与 root 开放（不进身份密钥白名单：会写库或花模型额度）
        .route("/api/v2/memories/backfill_types", post(backfill_types_api))
        .route("/api/v2/modules/attribute", post(module_attribute_api))
        .route("/api/v2/entities/delete", post(entities_delete_api))
        .route("/api/v2/crystals/run", post(crystals_run_api))
        // 增强项：结晶分桶重建（缺省只算不写）与旧结晶归档/恢复（缺省只清点）。
        .route("/api/v2/crystals/buckets/rebuild", post(crystal_buckets_rebuild_api))
        .route("/api/v2/crystals/legacy", post(crystal_legacy_api))
        .route("/api/cognitive_tag", get(cognitive_tag_api))
        .route("/api/bg_features", get(bg_features_api))
        // ── doctor / review / export / wiki 批量候选 ──
        .route("/api/doctor", get(doctor_api))
        .route("/api/review_queue", get(review_queue_api))
        .route("/api/review_confirm", post(review_confirm_api))
        .route("/api/export", post(export_api))
        .route("/api/v2/export/capsule", post(export_capsule_api))
        .route("/api/wiki_top_entities", get(wiki_top_entities_api))
        // ── 随处访问：管理端点（owner 级凭据：本机或远程登录会话/CLI 均可；Bearer/身份 key 拒）──
        .route("/api/auth/status", get(auth_status_api))
        .route("/api/auth/init", post(auth_init_api))
        .route("/api/auth/login", post(auth_login_api))
        .route("/api/auth/logout", post(auth_logout_api))
        .route("/api/auth/password", post(auth_password_api))
        .route("/api/auth/sessions", get(auth_sessions_api))
        .route("/api/auth/session_revoke", post(auth_session_revoke_api))
        .route("/api/auth/cli_token", get(auth_cli_token_api).post(auth_cli_token_api))
        .route("/api/v2/remote/users", get(remote_users_api).post(remote_users_upsert_api))
        .route("/api/v2/remote/users/delete", post(remote_users_delete_api))
        .route("/api/v2/remote/key", get(remote_key_api))
        .route("/api/v2/remote/key/rotate", post(remote_key_rotate_api))
        .route("/api/v2/remote/start", post(remote_start_api))
        .route("/api/v2/remote/stop", post(remote_stop_api))
        .route("/api/v2/remote/status", get(remote_status_api))
        .route("/api/v2/remote/public_url", post(remote_public_url_api))
        // 一次性配对链接：生成与管理端点同级（owner 级凭据，远程登录会话可用—— 语义）；
        // 兑换是引导入口，middleware 按 /ui 同区豁免免密钥，handler 自带 10 次/60s 限频
        .route(REMOTE_PAIR_GENERATE_PATH, post(remote_pair_api))
        .route(REMOTE_PAIR_REDEEM_PATH, get(remote_pair_redeem_api))
        .fallback(fallback_empty)
        // LOG-AUDIT L1：请求日志（写操作 info / 状态≥400 warn / 慢请求>1s warn）
        .layer(axum::middleware::from_fn(http_log_mw))
        // 随处访问安全门（最外层）：外部流量须持有效凭据；/api/v2/remote/* 要求 owner 级
        // （远程登录会话/CLI 可用， 单用户语义；Bearer/身份 key/无凭据拒）。判定规则见 remote_auth_mw 注释。
        .layer(axum::middleware::from_fn(remote_auth_mw));

    // 客户端 pump——outbox 未推送事件 → ST_SYNC_PUSH（30s 间隔）
    if let Ok(push_to) = std::env::var("ST_SYNC_PUSH") {
        std::thread::spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_secs(30));
            let Ok(conn) = Connection::open(&kernel_db()) else { continue };
            // 原 query_map.unwrap——泵线程 panic 后 outbox 推送
            // 整条静默死亡无重启（agent 调度器同款问题 C-I5 已修，此处遗漏项）。改 match
            // 失败留痕跳过本轮，30s 后自愈
            let rows: Vec<(i64, String)> = match conn.prepare(
                "SELECT id,event_id FROM outbox WHERE pushed_at IS NULL ORDER BY id LIMIT 100") {
                Ok(mut st) => st.query_map([], |r| {
                    Ok((r.get::<_,i64>(0)?, r.get::<_,String>(1)?))
                }).map(|it| it.filter_map(crate::row_ok).collect()).unwrap_or_default(),
                Err(e) => { log_event("warn", "sync", &format!("outbox 泵查询失败，本轮跳过（30s 自愈）: {e}")); vec![] },
            };
            if rows.is_empty() { continue; }
            let mut events = vec![];
            let mut ids = vec![];
            for (id, event_id) in rows {
                if let Ok((sp, ot, oid, op, br, rev, pl)) = conn.query_row(
                    "SELECT space_id,object_type,object_id,op,base_revision,revision,payload
                     FROM outbox WHERE id=?", [id],
                    |r| Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?, r.get::<_,String>(2)?,
                            r.get::<_,String>(3)?, r.get::<_,i64>(4)?, r.get::<_,i64>(5)?,
                            r.get::<_,String>(6)?))) {
                    // 增强项：存量 outbox 里记忆的 update 事件发送时规整成 upsert
                    //（对端只认 upsert 与 delete，update 不写库却回已接收）
                    let op = crate::api_sync::sync_outbox_op(&ot, &op).to_string();
                    events.push(serde_json::json!({"event_id": event_id, "space_id": sp,
                        "object_type": ot, "object_id": oid, "op": op,
                        "base_revision": br, "revision": rev,
                        "payload": serde_json::from_str::<serde_json::Value>(&pl)
                            .unwrap_or(serde_json::json!({}))}));
                    ids.push(event_id);
                }
            }
            if events.is_empty() { continue; }
            // 统一收口（30s 键；helper 恒有实例，push 逻辑体保持不变）
            let client = crate::util::sync_http_client(30, None);
            {
                let mut req = client.post(format!("{push_to}/api/sync/push"))
                    .json(&serde_json::json!({"events": events}));
                // 通道定型：对端 push 需 Bearer（ST_SYNC_TOKEN 专用令牌，回落本地 tokens 首个）
                if let Some(t) = sync_push_token() {
                    req = req.header("Authorization", format!("Bearer {t}"));
                }
                if let Ok(resp) = req.send() {
                    if resp.status().is_success() {
                        // 2xx 不再整批落账——逐条解析 results[]，仅 accepted 确认；
                        // rejected/conflict/响应体不可解析一律不标 pushed_at（保留 outbox 待重推），
                        // 否则服务端拒收的事件被客户端当成已推送而永久丢失
                        let confirmed = resp.json::<serde_json::Value>()
                            .map(|v| push_accepted_ids(&v)).unwrap_or_default();
                        let mut kept: Vec<&String> = vec![];
                        for eid in &ids {
                            if confirmed.contains(eid) {
                                conn.execute("UPDATE outbox SET pushed_at=datetime('now') WHERE event_id=?",
                                             [eid]).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
                            } else {
                                kept.push(eid);
                            }
                        }
                        // #3 毒丸退役：未确认计数（reject_count 列启动幂等补齐），累计
                        // ≥5 判永久性拒绝（空间已删/权限收紧/类型未知——重推不会好转），
                        // 标 dead_lettered 出队（行保留审计），防队头阻塞把后面事件全部饿死。
                        const PUSH_DEAD_LIMIT: i64 = 5;
                        let mut dead = 0i64;
                        for eid in &kept {
                            let n: i64 = conn.query_row(
                                "SELECT COALESCE(reject_count,0)+1 FROM outbox WHERE event_id=?",
                                [eid], |r| r.get(0)).inspect_err(qr_noise).unwrap_or(PUSH_DEAD_LIMIT);
                            if n >= PUSH_DEAD_LIMIT {
                                conn.execute("UPDATE outbox SET pushed_at=datetime('now'), dead_lettered=1, reject_count=? WHERE event_id=?",
                                             rusqlite::params![n, eid]).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
                                dead += 1;
                            } else {
                                conn.execute("UPDATE outbox SET reject_count=? WHERE event_id=?",
                                             rusqlite::params![n, eid]).inspect_err(|e| log_event("warn", "db-write", &e.to_string())).ok();
                            }
                        }
                        let alive = kept.len() as i64 - dead;
                        // 可观测：整批未确认=重推风暴前兆报 error，部分未确认报 warn
                        if kept.len() == ids.len() && alive > 0 {
                            log_event("error", "sync", &format!(
                                "push 整批 {} 条未确认（rejected/conflict/响应不可解析），保留待重推", ids.len()));
                        } else if !kept.is_empty() {
                            if alive == 0 {
                                log_event("error", "sync", &format!(
                                    "push 未确认 {}/{}（死信退役 {}，全部出队待人工核查）: {}",
                                    kept.len(), ids.len(), dead,
                                    kept.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(",")));
                            } else {
                                log_event("warn", "sync", &format!(
                                    "push 未确认 {}/{}（重推 {} · 死信退役 {}）: {}",
                                    kept.len(), ids.len(), alive, dead,
                                    kept.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(",")));
                            }
                        }
                    }
                }
            }
        });
    }
    // 队列执行器 + 每日刷新链合并进内核（替代 launchd shutong.queue / kernel-refresh）
    if std::env::var_os("ST_NO_QUEUE_RUNNER").is_none() {
        std::thread::spawn(queue_runner_loop);
    }
    if std::env::var_os("ST_NO_REFRESH_TIMER").is_none() {
        std::thread::spawn(refresh_timer_loop);
    }
    // Agent 执行器 v2：计划调度触发（30s 轮询，到点 ready 计划自动开跑）
    if std::env::var_os("ST_NO_AGENT_SCHEDULER").is_none() {
        std::thread::spawn(agent_scheduler_loop);
    }
    if std::env::var_os("ST_NO_AUTOMATION_DISPATCHER").is_none() {
        std::thread::spawn(automation_dispatcher_loop);
    }
    // I1-probe：关键锁持锁超时告警扫描（1s 轮，无锁原子读；ST_NO_LOCK_PROBE=1 消融同款纪律）
    if std::env::var_os("ST_NO_LOCK_PROBE").is_none() {
        lock_probe_alert_spawn();
    }

    let port = std::env::var("ST_KERNEL_PORT").ok()
        .and_then(|v| v.parse::<u16>().ok()).unwrap_or(8431);
    // 默认仅本机回环；显式 ST_KERNEL_BIND（0.0.0.0/LAN IP）才对外——远程 MCP 走
    // traefik host.docker.internal 桥接或本绑定，鉴权一律内核 Bearer（tokens.json）
    secrets_migrate(); // 0.6.52：密钥入库（幂等）——须在任何请求消费密钥前
    sanitize_leaked_brain(); // 0.6.77 审计 E2 善后：清洗历史泄漏进 extraction_queue 的云 key（幂等）
    agent_runs_reap_stale(); // 0.6.77 审计 C-C2：收割僵尸 running 的 agent_runs（panic/重启遗留，堵死调度）
    // 启动镜像自愈——cli_token 三态（钥匙串/文件引用/镜像）强制对齐，
    // 令牌轮换或异常后无需等 UI 打开 status 才同步（钩子立即可用）。
    // 未初始化环境（auth.json 不存在/未完成 root 初始化）跳过——错误 CWD 或
    // 全新目录跑 serve 时，原逻辑会生成新 token 并经 vault 化覆盖钥匙串共享 account
    // （shutong.cli_token），连坐轮换生产凭据（宿主 MCP 配置全部 401）。未初始化=无凭据
    // 可自愈，安静跳过；root 初始化（auth/init）时 ensure 补生成，链路不变
    if auth_initialized_at(&auth_file()) {
        // 指纹漂移探测：ensure 解析出
        // 当前令牌（Ok）才探测归档；Err= 隔离域（钥匙串不可读）——不探测不归档
        // （零误报跳过）。报警不阻断不自愈，详见 auth:cli_token_drift_probe_at。
        if let Ok(tok) = auth_cli_token_ensure_at(&auth_file()) {
            cli_token_drift_probe_at(&auth_file(), &tok);
        }
    }
    let bind_host = std::env::var("ST_KERNEL_BIND").unwrap_or_else(|_| "127.0.0.1".into());
    let listener = match tokio::net::TcpListener::bind((bind_host.as_str(), port)).await {
        Ok(l) => l,
        Err(e) => {
            // 端口已被占（App 子内核/另一实例先起）——健康则让位退出，防 KeepAlive 僵尸双实例
            // 收口（3s 键）+ 包 spawn_blocking——serve async 体内一次性
            // 探测，helper 首建自防御 + 移交阻塞线程双保险
            let probe = format!("http://{bind_host}:{port}/api/auth/status");
            let taken = tokio::task::spawn_blocking(move || crate::util::sync_http_client(3, None)
                .get(&probe).send().ok().map(|r| r.status().is_success()).unwrap_or(false))
                .await.unwrap_or(false);
            if taken {
                println!("ℹ️ 端口 {bind_host}:{port} 已由健康内核服务，本实例退出（{e}）");
                std::process::exit(0);
            }
            panic!("绑定内核端口 {bind_host}:{port} 失败: {e}");
        }
    };
    println!("🦀 st-kernel serve → http://{bind_host}:{port}（前端=v6 webui，后端=Rust）");
    // 随处访问：Ctrl-C / SIGTERM 时回收 cloudflared 子进程再退出
    tokio::spawn(async {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            if let Ok(mut term) = signal(SignalKind::terminate()) {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {},
                    _ = term.recv() => {},
                }
            } else {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
        kill_tunnel_process();
        // 静默退出（置闸→限时等在飞 Metal/任务归零→exit 0/_exit 兜底）——
        // 裸 exit(0) 的 C++ 静态析构（ggml-metal-device.cpp:21 释放 MTLDevice）与
        // 在飞 embed-warmup/查询/native-job Metal 工作竞态 SIGSEGV（G5 两份崩溃
        // 报告同签名实锤）。阻塞 ≤5s（ST_QUIET_EXIT_BUDGET_MS 可调）：tokio 任务
        // 内同步等待，进程将亡时无碍。
        crate::shutdown::quiet_exit("SIGTERM/Ctrl-C");
    });
    // jieba 词典预热（OnceLock 懒加载首调约 1-2s——挪到启动后台，首个影响面包请求不再付这笔）
    std::thread::spawn(|| {
        let _ = extract_pack_keywords("预热", "", "");
        log_event("info", "pack", "jieba 词典预热完成");
    });
    // 随处访问：期望态恢复——上次显式开启的隧道在 kernel 重启后自动拉起；
    // 延迟 2s 等端口就绪，失败只记日志不重试（防网络抖动下的无脑循环）
    let _ = std::thread::Builder::new().name("remote-autostart".into()).spawn(|| {
        std::thread::sleep(std::time::Duration::from_secs(2));
        remote_autostart_restore();
    });
    // L2a：embedder 后台预热——冷首查 4.38s（装载+metal 初始化+首推理）vs 热查 0.19s，
    // 4.2s 惩罚全砸第一个用户查询上；listener 就绪后挪到启动后台做掉。ST_NO_EMBED_WARMUP=1
    // 可关（与 ST_NO_* 四件套同款纪律，沙箱消融/无模型环境）。走 embed_query_shared（生产
    // 查询同路径：缓存→shared_embedder 锁→装载→首推理），预热线程与并发首查天然经锁串行；
    // EMBEDDER OnceLock 常驻永不 Drop 的既有先例不受影响。Embedder:load 已于
    // X2 Result 化（缺失/损坏返回 Err 不再 panic）——embed_query_shared 装载
    // 失败降级空向量走下方 Ok(空) 分支；catch_unwind 兜底保留（embed/decode 层其余
    // panic 面仍在，agent execute_run_guarded 同款），失败只 warn 不殉职主流程。
    // L2b①：同线程串行追加索引三件套预热（常驻 flat 首载 / KG 实体首载 / 影子 HNSW 按
    // 戳预建），新开关 ST_NO_INDEX_WARMUP=1 可关（同款 var_os 门控纪律）；embed 段与
    // index 段分别受各自开关控制，两开关都关时线程整个不起。index 段整体 catch_unwind
    // （L2a 同款，panic 只 warn 不殉职）；锁纪律见 retrieval:index_warmup 头注（三步
    // 串行拿锁→干活→释放，绝不嵌套两把常驻锁）。
    let embed_warm_on = std::env::var_os("ST_NO_EMBED_WARMUP").is_none();
    let index_warm_on = std::env::var_os("ST_NO_INDEX_WARMUP").is_none();
    if embed_warm_on || index_warm_on {
        let _ = std::thread::Builder::new().name("embed-warmup".into()).spawn(move || {
            if embed_warm_on {
                let t0 = std::time::Instant::now();
                let warmed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    embed_query_shared("warmup")
                }));
                match warmed {
                    Ok(v) if !v.is_empty() => log_event("info", "embed-warmup",
                        &format!("预热完成（模型装载+首推理）{}ms", t0.elapsed().as_millis())),
                    Ok(_) => log_event("warn", "embed-warmup", "预热异常：嵌入返回空向量"),
                    Err(p) => {
                        let detail = p.downcast_ref::<&str>().map(|s| s.to_string())
                            .or_else(|| p.downcast_ref::<String>().cloned())
                            .unwrap_or_else(|| "未知 panic".into());
                        let brief: String = detail.chars().take(200).collect();
                        log_event("warn", "embed-warmup",
                            &format!("预热失败（不影响服务）: {brief}"));
                    }
                }
            }
            if index_warm_on {
                let warmed = std::panic::catch_unwind(
                    std::panic::AssertUnwindSafe(index_warmup));
                if let Err(p) = warmed {
                    let detail = p.downcast_ref::<&str>().map(|s| s.to_string())
                        .or_else(|| p.downcast_ref::<String>().cloned())
                        .unwrap_or_else(|| "未知 panic".into());
                    let brief: String = detail.chars().take(200).collect();
                    log_event("warn", "index-warmup",
                        &format!("预热失败（不影响服务，首查惰性兜底）: {brief}"));
                }
            }
        });
        // 影子索引后台重建线程已随影子 HNSW 实验退役移除。
        // 常驻 flat 索引后台重装线程（stale-serve）——同点同开关（ST_NO_INDEX_WARMUP）
        // 启动；关=失配分支回退既有同步重装（旧行为，绝不静默陈旧）。原与影子 rearm
        // 双链同点启动，影子链退役后本链独跑，见 resident_flat:resident_reload_spawn 头注。
        if index_warm_on {
            resident_reload_spawn();
            let _ = std::thread::Builder::new().name("session-fts-backfill".into()).spawn(|| {
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    let Ok(mut conn) = Connection::open(kernel_db()) else {
                        return;
                    };
                    let _ = conn.execute_batch("PRAGMA busy_timeout=5000;");
                    let inbox = crate::queue::corpus_inbox_dir();
                    let _ = crate::session_index::sync_session_index_from_inbox(&mut conn, &inbox, false)
                        .inspect_err(|e| log_event("warn", "session-fts-backfill", e));
                    for _ in 0..500 {
                        match crate::session_index::backfill_session_messages_batch(&mut conn, &inbox, 25) {
                            Ok(0) => break,
                            Ok(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
                            Err(e) => {
                                log_event("warn", "session-fts-backfill", &e);
                                break;
                            }
                        }
                    }
                }));
                if let Err(p) = res {
                    let detail = p.downcast_ref::<&str>().map(|s| s.to_string())
                        .or_else(|| p.downcast_ref::<String>().cloned())
                        .unwrap_or_else(|| "未知 panic".into());
                    let brief: String = detail.chars().take(200).collect();
                    log_event("warn", "session-fts-backfill", &format!("后台回填异常: {brief}"));
                }
            });
        }
    }
    axum::serve(listener, app.into_make_service_with_connect_info::<std::net::SocketAddr>())
        .await.expect("axum 服务");
}

/// 会话 markdown 写 inbox + 原生分块入库（origin=desktop，刷新安全）。
/// 迁出并拆二——编排核心 ingest_session_core
/// 收 embed 注入（ingest.rs reprocess_file_with 同款纪律：生产走共享 Embedder，测试注
/// 假向量免真模型依赖），嵌入器装载留本包装层。
/// 旧实现 guard 贯穿 core 全程（含 DB 写段）——
/// session 导入 40+ 块逐块嵌入 ~90ms/块整批占 shared_embedder 锁，查询嵌入排队等锁
/// （C5 实测块嵌入期间查询 wall 57ms→168ms，2.9x）。改走 embed_batch_shared：每
/// EMBED_YIELD_EVERY 块取锁-嵌-放锁+冷却，查询侧（embed_query_shared）零改动插队；
/// 块间独立、放锁安全（见 embed_batch_shared 头注）。装载失败 Err 上抛口径不变
/// （ensure 统一入口——闭包签名传不出 Err，外层 ensure 是坏 gguf → ok:false 的
/// 守门人；其后 embed_batch_shared 实际不再 Err，unwrap_or_default 仅防御性兜底）。
/// 增 space 参（透传 core → chunks.space_id）——身份
/// 作用域写入落授权空间（原 INSERT 不带该列恒落列缺省 default，黑盒实锤）；root
/// 调用方显式传 "default"（与列缺省等值，保持原有行为）。
pub(crate) fn ingest_session_markdown(tool: &str, session_id: &str, meta: &serde_json::Value,
                           messages: &[serde_json::Value], space: &str)
                           -> Result<(String, usize), String> {
    // 坏 gguf → Err 可读错误上抛（upload_session 等三 handler 转
    // ok:false；原 load panic 断连且毒化全局嵌入器锁）。shared 保持 None 下次重试
    shared_embedder_ensure()?;
    ingest_session_core(tool, session_id, meta, messages, space, |texts| {
        // Err 不再静默吞——落错误日志留痕；空产出由 session_chunks_rewrite
        // 前置闸拒写兜底（旧块保留），不再走「DELETE 后 0 写入」的静默清空路径
        embed_batch_shared(texts).unwrap_or_else(|e| {
            eprintln!("[embed] 会话块嵌入失败（空产出闸将拒写，旧块保留）: {e}");
            Vec::new()
        })
    })
}

/// ingest_session_markdown 的编排核心（T13 抽出可测内核）：md 装配 → 量控闸（账本/上限）
/// → 写真 inbox（corpus_inbox_dir，P3③ 口径）→ frontmatter/H6 有效时间/时间锚定 →
/// chunk_markdown → embed（注入）→ T4 单事务替换式落库 → 量控落账 → P3① 零产出守卫
/// → 常驻增量通知。
/// 导入账本使用工具、完整会话 ID 和空间作为键，避免长 ID 的前缀碰撞。
/// 内容哈希不含日期，跨天重试同一内容时跳过重嵌。提交成功后才更新账本。
/// ② per-source 每日块数上限 session_import_daily（键=day,tool）：config
/// session_import.daily_cap_chunks（缺省 0=不限量，现状语义零变化，不替 owner 做
/// 产品决定）；当日已入块数 ≥ cap → 当日跳过 + log warn + 审计一行
/// （audit action=session_import.cap_skip）。闸在嵌入之前（触顶批次零嵌入成本）；
/// 单批可越过 cap（先查后写，软上限语义：宁少量超不半批截断）。
/// 生成会话文件名中的 sid 片段，消除 sid12 盲截导致的多会话/跨空间互覆碰撞。
/// 长度 ≤ 12 字符：原样保留（兼容既有短 sid 测试锚）。
/// 14 位纯数字时间戳缺省 sid（%Y%m%d%H%M%S）：保留分钟级 12 位截断（兼容 chunks_dedup 判定与观测锚）。
/// 其余 > 12 字符（如 ZCode model-io-sess_<uuid> / Codex rollout-2026-...）：前 12 字符 + `-{fnv1a64:08x}`，
/// 既保留可读前缀又按全文 sid 确定性防撞。
pub(crate) fn session_filename_sid(session_id: &str) -> String {
    if session_id.chars().count() <= 12 {
        return session_id.to_string();
    }
    if session_id.len() == 14 && session_id.bytes().all(|b| b.is_ascii_digit()) {
        return session_id[..12].to_string();
    }
    let prefix: String = session_id.chars().take(12).collect();
    format!("{prefix}-{:08x}", fnv1a64(session_id))
}

pub(crate) fn ingest_session_core<F>(tool: &str, session_id: &str, meta: &serde_json::Value,
    messages: &[serde_json::Value], space: &str, embed: F) -> Result<(String, usize), String>
where F: FnOnce(&[String]) -> Vec<Vec<f32>> {
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let sid = session_filename_sid(session_id);
    let mut lines = vec![
        format!("# {tool} 会话 {sid}"), String::new()];
    if let Some(pj) = meta["project"].as_str() {
        lines.push(format!("**项目**: {pj}"));
    }
    if let Some(st) = meta["start_time"].as_str() {
        lines.push(format!("**时间**: {st}"));
    }
    lines.push(format!("**消息数**: {}", messages.len()));
    lines.push(String::new());
    for msg in messages {
        let role = msg["role"].as_str().unwrap_or("unknown");
        // （G-7，）：截断阈值 2000→3000 与工具描述「单条截 3000 字」、
        // session_scan 解析侧三解析器（parse_jsonl_session/parse_zcode_model_io/
        // parse_codex_rollout）的 3000 截断统一——原 take(2000) 使 import_session 解析侧
        // 的 3000 截断被本核二次压缩到 2000（描述三重不符之一）。本核为 upload/import/
        // autoimport 三 handler 共享路径，一处改三面对齐。
        let content: String = msg["content"].as_str().unwrap_or_default().chars().take(3000).collect();
        let icon = match role { "user" => "👤", "assistant" => "🤖", "system" => "⚙️", _ => "❓" };
        lines.push(format!("## {icon} {role}"));
        lines.push(content);
        lines.push(String::new());
    }
    let body = lines.join("\n");
    let inbox = crate::queue::corpus_inbox_dir();
    let mut conn = Connection::open(kernel_db()).map_err(|e| e.to_string())?;
    conn.execute_batch("PRAGMA busy_timeout=5000;").map_err(|e| e.to_string())?;

    // 2B-：跨天续写优先锚定同 (tool, base_sid, part_num, space) 原文件与首创日期；
    // 次取合法 meta["session_date"]；兜底今日日期。保证跨天续写原地覆盖零分裂。
    let (date, filename) = if let Some((existing_file, existing_date)) =
        crate::session_index::find_existing_part_file(&conn, &inbox, tool, session_id, space)
    {
        let eff_date = if crate::session_index::is_valid_ymd(&existing_date) {
            existing_date
        } else {
            today.clone()
        };
        (eff_date, existing_file)
    } else {
        let meta_date = meta["session_date"]
            .as_str()
            .map(str::trim)
            .filter(|s| crate::session_index::is_valid_ymd(s));
        let eff_date = meta_date.map(str::to_string).unwrap_or_else(|| today.clone());
        let fname = format!("{eff_date}-session-{tool}-{sid}.md");
        (eff_date, fname)
    };
    let meta_title = meta["title"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(crate::session_index::sanitize_session_title);
    let sid_esc = session_id.trim().replace('"', "'");
    let title_fm = if let Some(ref t) = meta_title {
        let esc = t.replace('"', "'");
        format!("title: \"{esc}\"\n")
    } else {
        String::new()
    };
    let space_fm = if space != "default" { format!("space: {space}\n") } else { String::new() };
    let content = format!(
        "---\nsource: session_{tool}\ntype: session\ndate: {date}\n{space_fm}confidential: internal\norigin: \"{tool}:{sid}\"\nsession_id: \"{sid_esc}\"\n{title_fm}---\n\n{body}\n");
    // 量控①②前置闸（见函数头注）：库连接提前到 inbox 落盘之前——跳过路径连 inbox
    // 都不写（旧日期文件保留，不产孤儿重复快照）。哈希取 body（不含当日日期
    // frontmatter）——同一会话快照跨天重导才命中账本（本次量控票主病灶）。
    let content_hash = session_content_hash(&body);
    // 账本键用全文 session_id（禁用 sid12 截断）——sid12 双工具全量碰撞
    // （codex 恒 rollout-2026 / zcode 恒 model-io-ses，主会话与 subagent 同槽），
    // 交错场景账本保护坍缩（严格 A/B 交替命中 0%）；全文键各会话独立，A,B,A 交错中
    // A 再传即命中跳过。新表现网零行，零迁移成本。文件名仍用 sid12（残留维持）。
    let ledger_key = format!("{tool}:{session_id}:{space}");
    conn.execute_batch(SESSION_IMPORT_LEDGER_DDL).map_err(|e| e.to_string())?;
    conn.execute_batch(SESSION_IMPORT_DAILY_DDL).map_err(|e| e.to_string())?;
    if session_import_ledger_hit(&conn, &ledger_key, &content_hash) {
        log_event("info", "session_import",
            &format!("内容未变整导跳过（账本命中）: {ledger_key}"));
        return Ok((filename, 0));
    }
    let cap = session_import_daily_cap();
    if cap > 0 {
        let today_cnt = session_import_daily_count(&conn, &today, tool);
        if today_cnt >= cap as i64 {
            log_event("warn", "session_import",
                &format!("会话导入每日上限触顶跳过: tool={tool} day={today} cap={cap} 当日已入={today_cnt}"));
            audit("session_import.cap_skip", &ledger_key, &serde_json::json!(
                {"tool": tool, "day": today.as_str(), "cap": cap, "today_chunks": today_cnt,
                 "session_id": session_id, "file": filename.as_str()}).to_string());
            return Ok((filename, 0));
        }
    }
    static SESSION_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    std::fs::create_dir_all(&inbox).map_err(|e| e.to_string())?;
    let inbox_file = inbox.join(&filename);
    let tmp_seq = SESSION_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp_file = inbox.join(format!(".tmp.{filename}.{}.{tmp_seq}", std::process::id()));
    std::fs::write(&tmp_file, &content).map_err(|e| {
        let _ = std::fs::remove_file(&tmp_file);
        e.to_string()
    })?;
    std::fs::rename(&tmp_file, &inbox_file).map_err(|e| {
        let _ = std::fs::remove_file(&tmp_file);
        e.to_string()
    })?;
    // 原生分块入索引（与 add_document 同口径）
    let (meta_map, text) = parse_frontmatter(&content);
    let dtype = meta_map.get("type").cloned().unwrap_or_else(|| "session".into());
    // H6 双时间轴：文档级有效时间提取一次（frontmatter date > 会话正文落款），全块继承
    let (h6_os, h6_oe) = extract_occurred_from_doc(&meta_map, &text);
    let anchored = anchor_body(&text, &date);
    let pieces = chunk_markdown(&anchored, &filename, &dtype);
    // （WeKnora 吸收 ）：嵌入输入带「文件名 > 章节」面包屑前缀，text 列仍存
    // 原文本（助手见 ingest.rs；与下方 session_chunks_rewrite 的 pieces zip 对齐）
    let texts = embed_input_with_breadcrumb(&filename, &pieces);
    let vectors = embed(&texts);
    // （，评审 ）：并发写窗口三补——
    // ①busy_timeout 5s（同 mem_db_raw/queue.rs 先例）：autoimport（Stop 钩子）/upload
    // 与队列 ingest、add_document 并发写 kernel.db（WAL 单写者），无超时连接立即
    // BUSY；②DELETE+INSERT 全链包单事务（照抄 queue.rs:3102-3113 纪律）——旧实现
    // auto-commit 分离，某条 INSERT 失败时 DELETE 已提交=该文件索引残缺；③INSERT
    // unwrap 改 map_err 上抛（spawn_blocking 的 Err 通道已有 500 兜底，不再 panic）。
    let written = session_chunks_rewrite(&mut conn, &filename, &pieces, &vectors,
        &dtype, &date, space, &h6_os, &h6_oe)?;
    // 量控落账（见函数头注①）：仅在真写入后记账，失败只告警不阻断（块已落库，
    // 账本缺行=下次重导 replace 幂等，保守向安全）
    if written > 0 {
        session_import_bookkeeping(&mut conn, &ledger_key, &content_hash,
            &filename, tool, &today, written);
        // 同步登记 ingest_ledger，防止凌晨 03:07 ingest_inbox_native_jid
        // 把已入库的非 default 会话再重嵌一份（双保险第一道）。
        let sig = crate::queue::file_content_sig(&inbox_file)
            .or_else(|| crate::queue::file_legacy_sig(&inbox_file))
            .unwrap_or_default();
        if !sig.is_empty() {
            let _ = conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS ingest_ledger(file TEXT PRIMARY KEY, sig TEXT, updated_at TEXT);");
            let _ = conn.execute(
                "INSERT OR REPLACE INTO ingest_ledger VALUES(?,?,datetime('now'))",
                rusqlite::params![filename, sig],
            ).inspect_err(|e| log_event("warn", "db-write", &e.to_string()));
        }
        let inbox_mtime = std::fs::metadata(&inbox_file)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let idx_title = meta_title
            .clone()
            .unwrap_or_else(|| crate::session_index::extract_session_title(messages, &sid));
        let idx_summary = meta["summary"].as_str().unwrap_or("");
        let _ = crate::session_index::upsert_session_part_with_messages(
            &mut conn,
            &crate::session_index::SessionPartUpsert {
                file: &filename,
                tool,
                session_id,
                space,
                date: &date,
                title: &idx_title,
                summary: idx_summary,
                msg_count: messages.len(),
                size_bytes: content.len() as u64,
                mtime: inbox_mtime,
            },
            Some(messages),
        )
        .inspect_err(|e| log_event("warn", "session-index", e));
    }
    // 零产出断言——会话消息非空（上游守卫）却产零=解析/分块吞文，告警+审计。
    // 修正：ingest_zero_stage 对「可见正文非空」恒返回 Some（chunk/write 分阶是
    // inbox 调用方 n==0 守卫下的语义），此处必须先守 pieces 为空再调——旧实现
    // 裸调导致每小时重导入必报「产出 0 块」假告警（100 次/六天，实际块在库）。
    if pieces.is_empty() {
        if let Some(stage) = ingest_zero_stage(content.len() as u64, &body, 0) {
            ingest_anomaly_record(&conn, &format!("session_{tool}"), &filename,
                &format!("会话 {} 条消息但产出 0 块", messages.len()), stage);
        }
    }
    resident_notify_file(&conn, &filename); // T2.3/F2：常驻快照后台重装通知（立即返回，陈旧窗由后台收敛）
    Ok((filename, written))
}

/// 重复导入同一会话时替换旧块，避免累积。
pub(crate) fn session_chunks_rewrite(conn: &mut Connection, filename: &str,
    pieces: &[(String, String)], vectors: &[Vec<f32>], dtype: &str, date: &str,
    space: &str, h6_os: &str, h6_oe: &str) -> Result<usize, String> {
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    // 加固：vectors 空而 pieces 非空、且该文件已有旧块=上游嵌入 Err 被 Vec
    // 签名兜底吞掉的数据破坏形态——必须在下方 DELETE 之前拦截（否则旧块全删 0 写入
    // =静默清空索引）。无旧块的全新文件不拦（保持 0 产出审计语义，与 ingest M15 对齐）
    let existing: i64 = tx.query_row(
        "SELECT COUNT(*) FROM chunks WHERE file = ? AND space_id = ?",
        rusqlite::params![filename, space], |r| r.get(0)).unwrap_or(0);
    if vectors.is_empty() && !pieces.is_empty() && existing > 0 {
        return Err("嵌入产出为空（模型不可用？）——拒绝覆写，旧块保留".to_string());
    }
    // （G-15，）：DELETE 补 space_id 谓词——两空间上传同 session_id
    //（同分钟）得同名文件，旧实现按 file 整删：后写空间把先写空间已入库块连坐清空
    //（跨空间覆写）。谓词后各删各的，同空间幂等替换语义不变（t4 既有锚把关）；
    // space_id 列 NOT NULL DEFAULT 'default'（ v5），无 NULL 兼容包袱。
    tx.execute("DELETE FROM chunks WHERE file = ? AND space_id = ?",
        rusqlite::params![filename, space])
        .map_err(|e| e.to_string())?;
    let mut seen_text: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut written = 0usize;
    for ((section, seg), v) in pieces.iter().zip(vectors.iter()) {
        if !seen_text.insert(seg.clone()) { continue; }
        tx.execute(
            // space_id 显式落列——身份作用域内会话块落注入的授权空间
            //（root 传 default 与列缺省等值，行为不变）
            "INSERT INTO chunks(file,section,type,date,occurred_start,occurred_end,text,vector,vector_i8,origin,space_id) VALUES(?,?,?,?,?,?,?,?,?, 'desktop', ?)",
            rusqlite::params![filename, section, dtype, date, occ_opt(h6_os), occ_opt(h6_oe),
                seg, vec_to_blob(v), vec_to_i8_blob_prefix(v, MRL_DIM), space],
        ).map_err(|e| e.to_string())?;
        written += 1;
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(written)
}

// ════ 会话导入量控：内容账本 + per-source 每日上限 ════
// 调查结论与数字见 ingest_session_core 头注；两表均惰性建表（audit_on 先例），
// 内核级直测免迁移依赖（t13/量控测模块 fixture 不须预建）。

/// 账本表：键=tool:全sid:space（禁用 sid12 截断键——codex 恒 rollout-2026/
/// zcode 恒 model-io-ses 双工具全量碰撞致交错保护坍缩；全文键新表现网零行零迁移。
/// 空间入键=保守口径：同内容两空间各入一次，身份空间写入不被其他空间预跳）；
/// file 列留可观测锚（owner 手查账本可见当时落盘文件，sid12 形态）。
const SESSION_IMPORT_LEDGER_DDL: &str =
    "CREATE TABLE IF NOT EXISTS session_import_ledger(
       session_key TEXT PRIMARY KEY, content_hash TEXT NOT NULL, file TEXT NOT NULL,
       imported_at TEXT NOT NULL, chunks INTEGER NOT NULL)";

/// 每日计数轻表：键=(day,tool)——cap 口径=「该 tool 当日已入 chunks 数」，跨空间累计
///（量控目标是总量增长，空间维度不豁免）；旧行次日自然失效（新 day 新行，无清理需求）。
const SESSION_IMPORT_DAILY_DDL: &str =
    "CREATE TABLE IF NOT EXISTS session_import_daily(
       day TEXT NOT NULL, tool TEXT NOT NULL, chunks INTEGER NOT NULL DEFAULT 0,
       PRIMARY KEY(day, tool))";

/// 会话正文内容哈希（sha256 前 16 位十六进制，file_content_sig 同口径）。
/// 入参=frontmatter 拼装前的 body——不含当日日期，跨天同内容快照哈希稳定（账本跨天
/// 命中的前提）；含消息数头行，消息增删即换哈希（账本不误跳）。
fn session_content_hash(body: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut d = Sha256::new();
    d.update(body.as_bytes());
    let bytes = d.finalize();
    bytes.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join("")[..16].to_string()
}

/// 账本命中判定：键存在且哈希一致才算命中（哈希不一致=内容已变，照常重导换血）。
fn session_import_ledger_hit(conn: &Connection, key: &str, hash: &str) -> bool {
    conn.query_row("SELECT content_hash FROM session_import_ledger WHERE session_key=?",
        [key], |r| r.get::<_, String>(0)).map(|h| h == hash).unwrap_or(false)
}

/// 每日上限（config session_import.daily_cap_chunks，缺省 0=不限量保持现状语义）。
fn session_import_daily_cap() -> u64 {
    read_config()["session_import"]["daily_cap_chunks"].as_u64().unwrap_or(0)
}

/// 当日该 tool 已入块数（无行=0）。
fn session_import_daily_count(conn: &Connection, day: &str, tool: &str) -> i64 {
    conn.query_row("SELECT chunks FROM session_import_daily WHERE day=? AND tool=?",
        rusqlite::params![day, tool], |r| r.get(0)).unwrap_or(0)
}

/// 量控落账（session_chunks_rewrite 提交后补一笔）：账本行 UPSERT + 当日计数累加，
/// 单事务；任一步失败整体放弃并告警（块已落库，账本缺行=下次重导 replace 幂等，
/// 重导方向安全，无半账本毒化——见 ingest_session_core 头注①）。
fn session_import_bookkeeping(conn: &mut Connection, key: &str, hash: &str,
    file: &str, tool: &str, day: &str, written: usize) {
    let tx = match conn.transaction() {
        Ok(t) => t,
        Err(e) => { log_event("warn", "session_import",
            &format!("量控落账开事务失败（块已入库，账本缺行无害）: {e}")); return; }
    };
    let r1 = tx.execute(
        "INSERT INTO session_import_ledger(session_key, content_hash, file, imported_at, chunks)
         VALUES(?,?,?,datetime('now'),?)
         ON CONFLICT(session_key) DO UPDATE SET
           content_hash=excluded.content_hash, file=excluded.file,
           imported_at=excluded.imported_at, chunks=excluded.chunks",
        rusqlite::params![key, hash, file, written as i64]);
    let r2 = tx.execute(
        "INSERT INTO session_import_daily(day, tool, chunks) VALUES(?,?,?)
         ON CONFLICT(day, tool) DO UPDATE SET chunks=chunks+excluded.chunks",
        rusqlite::params![day, tool, written as i64]);
    match (r1, r2) {
        (Ok(_), Ok(_)) => { if let Err(e) = tx.commit() { log_event("warn", "session_import",
            &format!("量控落账提交失败（块已入库，账本缺行无害）: {e}")); } }
        (a, b) => { let _ = tx.rollback(); log_event("warn", "session_import",
            &format!("量控落账失败（块已入库，账本缺行无害）: ledger={a:?} daily={b:?}")); }
    }
}

/// flag 空间可达性——mem_ids（JSON 数组串）里每个可解析到 memories 的 id
/// 都须落在授权空间（或 shared 全员可读， 口径）才可见；任一引用越权即整行隐藏。
/// 解析不到的伪 id（"report" 等）不阻断（无记忆正文可泄）；mem_ids 非法 JSON 拒显示
/// （保守向：root 无 scope 不经本函数，不受影响）。
pub(crate) fn flag_in_space_scope(conn: &Connection, mem_ids: &str, allowed: &[String]) -> bool {
    let Ok(ids) = serde_json::from_str::<Vec<String>>(mem_ids) else { return false };
    for id in ids {
        if let Ok(sid) = conn.query_row("SELECT space_id FROM memories WHERE id=?", [&id],
            |r| r.get::<_,String>(0)) {
            if !allowed.iter().any(|s| s == &sid) && space_sharing(conn, &sid) != "shared" {
                return false;
            }
        }
    }
    true
}

// ════ /：会话导入事务纪律 + flags 空间可达性单测 ════
// session_chunks_rewrite 直收 Connection——事务/幂等/并发可免模型与 ST_HOME 环境独立
// 验证（嵌入器装载与 kernel_db 解析都在 handler 层，不在被测函数内）。
#[cfg(test)]
pub(crate) mod t4_session_import_tests {
    use super::*;

    /// 临时库（WAL+chunks 表）：镜像生产 kernel.db 形态（WAL 单写者并发）
    fn t4_db(tag: &str) -> String {
        let dir = std::env::temp_dir().join(format!("st_t4_{}_{}", tag, &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("kernel.db");
        let c = Connection::open(&p).unwrap();
        c.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE chunks(
               id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT,
               occurred_start TEXT, occurred_end TEXT, text TEXT, vector BLOB, vector_i8 BLOB,
               origin TEXT NOT NULL DEFAULT 'python',
               space_id TEXT NOT NULL DEFAULT 'default');").unwrap();
        p.to_string_lossy().to_string()
    }

    fn open_busy(db: &str) -> Connection {
        let c = Connection::open(db).unwrap();
        c.execute_batch("PRAGMA busy_timeout=5000;").unwrap();
        c
    }

    fn vecs_for(pieces: &[(String, String)], fill: f32) -> Vec<Vec<f32>> {
        pieces.iter().map(|_| vec![fill, 1.0]).collect()
    }

    /// 连续导入块数恒定（P3 幂等锚）+同文本去重+换血语义（旧块退出）
    #[test]
    fn t4_rewrite_idempotent_dedup_and_replace() {
        let db = t4_db("idem");
        let mut conn = open_busy(&db);
        let pieces = vec![
            ("s1".to_string(), "文本甲一二三四五六七八九十".to_string()),
            ("s2".to_string(), "文本乙一二三四五六七八九十".to_string()),
            // P3②：追加式快照同文本重复段——只入一份
            ("s2".to_string(), "文本甲一二三四五六七八九十".to_string()),
        ];
        let vecs = vecs_for(&pieces, 0.1);
        let n = session_chunks_rewrite(&mut conn, "a.md", &pieces, &vecs,
            "session", "2026-10-11", "default", "", "").unwrap();
        assert_eq!(n, 2, "同文本段须去重后只写 2 块");
        // 连续重灌 3 次：块数恒定，不按导入次数堆积（旧实现 847/130=6.5× 病灶锚）
        for _ in 0..3 {
            let n = session_chunks_rewrite(&mut conn, "a.md", &pieces, &vecs,
                "session", "2026-10-11", "default", "", "").unwrap();
            assert_eq!(n, 2);
        }
        let cnt: i64 = conn.query_row("SELECT COUNT(*) FROM chunks WHERE file='a.md'",
            [], |r| r.get(0)).unwrap();
        assert_eq!(cnt, 2, "连续导入块数恒定");
        // 换血：内容变更重灌后旧文本整体退出（DELETE+INSERT 替换式）
        let pieces2 = vec![("s1".to_string(), "全新文本一二三四五六七八九十".to_string())];
        let n2 = session_chunks_rewrite(&mut conn, "a.md", &pieces2, &vecs_for(&pieces2, 0.3),
            "session", "2026-10-11", "default", "", "").unwrap();
        assert_eq!(n2, 1);
        let (cnt, txt): (i64, String) = conn.query_row(
            "SELECT COUNT(*), MAX(text) FROM chunks WHERE file='a.md'",
            [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((cnt, txt.as_str()), (1, "全新文本一二三四五六七八九十"), "旧块须换血退出");
    }

    /// 空向量防护闸——pieces 非空而 vectors 空（嵌入 Err 被 Vec 签名兜底
    /// 吞掉的形态）必须 Err 拒写且旧块原样保留，不得走「DELETE 后 0 写入」静默清空
    #[test]
    fn r_low2_empty_vectors_refused_and_old_blocks_kept() {
        let db = t4_db("low2");
        let mut conn = open_busy(&db);
        let pieces = vec![("s1".to_string(), "旧文本一二三四五六七八九十".to_string())];
        let vecs = vecs_for(&pieces, 0.1);
        let n = session_chunks_rewrite(&mut conn, "g.md", &pieces, &vecs,
            "session", "2026-10-11", "default", "", "").unwrap();
        assert_eq!(n, 1);
        // 嵌入空产出（模型不可用形态）：拒绝换血
        let empty: Vec<Vec<f32>> = Vec::new();
        let err = session_chunks_rewrite(&mut conn, "g.md", &pieces, &empty,
            "session", "2026-10-11", "default", "", "").unwrap_err();
        assert!(err.contains("嵌入产出为空"), "拒写原因须可读：{err}");
        let cnt: i64 = conn.query_row("SELECT COUNT(*) FROM chunks WHERE file='g.md'",
            [], |r| r.get(0)).unwrap();
        assert_eq!(cnt, 1, "旧块必须原样保留，不得静默清空");
    }

    /// 单事务原子性——中途 INSERT 失败必须整体回滚（DELETE 不得单独提交=索引残缺）
    /// 测试库对 chunks.text 注入 CHECK 约束（生产无此约束，纯为制造第二条 INSERT 失败）
    #[test]
    fn t4_rewrite_tx_atomic_rollback_on_midway_failure() {
        let dir = std::env::temp_dir().join(format!("st_t4_atomic_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("kernel.db");
        let mut conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;
             CREATE TABLE chunks(
               id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT,
               occurred_start TEXT, occurred_end TEXT, text TEXT CHECK(length(text)<=10),
               vector BLOB, vector_i8 BLOB, origin TEXT NOT NULL DEFAULT 'python',
               space_id TEXT NOT NULL DEFAULT 'default');").unwrap();
        // 预置旧块：事务失败后必须原样保留（证明 DELETE 参与回滚）
        conn.execute("INSERT INTO chunks(file,section,type,date,text) \
                      VALUES('b.md','旧','session','2026-10-11','旧块残留')", []).unwrap();
        let pieces = vec![
            ("s".to_string(), "短文可过".to_string()),          // 首条可写入
            ("s".to_string(), "长".repeat(20)),                // 次条撞 CHECK 中途失败
        ];
        let err = session_chunks_rewrite(&mut conn, "b.md", &pieces, &vecs_for(&pieces, 0.5),
            "session", "2026-10-11", "default", "", "").unwrap_err();
        assert!(err.contains("CHECK"), "须为约束失败而非其他错: {err}");
        let rows: Vec<String> = {
            let mut st = conn.prepare("SELECT text FROM chunks WHERE file='b.md' ORDER BY id").unwrap();
            st.query_map([], |r| r.get::<_,String>(0)).unwrap()
                .flatten().collect()
        };
        assert_eq!(rows, vec!["旧块残留".to_string()],
            "回滚后只余旧块：无半提交（首条 INSERT 与 DELETE 均回滚）");
    }

    /// 并发交错重灌同一文件——无 panic、终态块数恒定且同质（单一写入方完整集，
    /// 无跨方交错半提交）。BUSY 竞争下允许 Err 上抛（500 通道），但绝不 panic/残缺。
    #[test]
    fn t4_rewrite_concurrent_no_panic_homogeneous_final_state() {
        let db = t4_db("conc");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let mut handles = vec![];
        for (i, mark) in ["甲侧内容", "乙侧内容"].into_iter().enumerate() {
            let db = db.clone();
            let barrier = barrier.clone();
            let set = vec![
                (format!("s{i}"), format!("{mark}第一段文本")),
                (format!("s{i}"), format!("{mark}第二段文本")),
            ];
            handles.push(std::thread::spawn(move || {
                let mut c = open_busy(&db);
                barrier.wait(); // 两线程同时开写，制造 DELETE/INSERT 交错窗口
                for _ in 0..5 {
                    let _ = session_chunks_rewrite(&mut c, "c.md", &set, &vecs_for(&set, i as f32),
                        "session", "2026-10-11", "default", "", "");
                }
            }));
        }
        for h in handles {
            h.join().expect("并发重灌不得 panic（旧 INSERT unwrap 即 BUSY panic 点）");
        }
        let rows: Vec<String> = {
            let conn = open_busy(&db);
            let mut st = conn.prepare("SELECT text FROM chunks WHERE file='c.md'").unwrap();
            st.query_map([], |r| r.get::<_,String>(0)).unwrap().flatten().collect()
        };
        assert_eq!(rows.len(), 2, "终态块数恒定=一个写入方的完整集: {rows:?}");
        let all_a = rows.iter().all(|t| t.contains("甲侧"));
        let all_b = rows.iter().all(|t| t.contains("乙侧"));
        assert!(all_a || all_b, "终态同质（无跨方交错半提交）: {rows:?}");
    }

    /// G-15：会话同分钟碰撞跨空间互不清（红=DELETE 无 space_id 谓词整文件清空）。
    /// 两空间上传同 session_id → 同名文件（{date}-session-{tool}-{sid}.md）→ 重写时
    /// 旧实现按 file 全删，alpha 已入库块被 beta 重写连坐清除。补谓词后各删各的；
    /// 同空间幂等替换语义不回归（existing t4_rewrite_idempotent 锚）。
    #[test]
    fn fix5_g15_same_file_two_spaces_rewrite_mutual_preserve() {
        let db = t4_db("g15");
        let mut conn = open_busy(&db);
        // alpha 空间先落同名文件
        let p_a = vec![("s1".to_string(), "alpha 空间会话块文本".to_string())];
        let n_a = session_chunks_rewrite(&mut conn, "same.md", &p_a, &vecs_for(&p_a, 0.1),
            "session", "2026-10-26", "alpha", "", "").unwrap();
        assert_eq!(n_a, 1);
        // beta 空间同分钟同 session_id → 同名文件重写
        let p_b = vec![("s1".to_string(), "beta 空间会话块文本".to_string())];
        let n_b = session_chunks_rewrite(&mut conn, "same.md", &p_b, &vecs_for(&p_b, 0.2),
            "session", "2026-10-26", "beta", "", "").unwrap();
        assert_eq!(n_b, 1);
        let cnt = |conn: &Connection, space: &str| -> i64 {
            conn.query_row(
                "SELECT COUNT(*) FROM chunks WHERE file='same.md' AND space_id=?",
                [space], |r| r.get(0)).unwrap()
        };
        assert_eq!(cnt(&conn, "alpha"), 1, "alpha 块须保留（红=被 beta 重写整文件清空）");
        assert_eq!(cnt(&conn, "beta"), 1, "beta 块照常入库");
        // beta 再重灌（内容换血）：只替换 beta 自己的旧块，alpha 不受牵连
        let p_b2 = vec![("s1".to_string(), "beta 第二版会话块文本".to_string())];
        let n_b2 = session_chunks_rewrite(&mut conn, "same.md", &p_b2, &vecs_for(&p_b2, 0.3),
            "session", "2026-10-26", "beta", "", "").unwrap();
        assert_eq!(n_b2, 1);
        assert_eq!(cnt(&conn, "alpha"), 1, "beta 幂等重灌不牵连 alpha");
        let txt: String = conn.query_row(
            "SELECT text FROM chunks WHERE file='same.md' AND space_id='beta'",
            [], |r| r.get(0)).unwrap();
        assert_eq!(txt, "beta 第二版会话块文本", "beta 同空间替换语义不回归");
    }

    /// flags 空间可达性——任一可解析引用越权即整行隐藏；伪 id 不阻断；
    /// 非法 JSON 保守拒；shared 空间不拦（ 口径）
    #[test]
    fn t5_flag_in_space_scope_cross_space_hidden() {
        let m = Connection::open_in_memory().unwrap();
        m.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, space_id TEXT);
             CREATE TABLE spaces(id TEXT PRIMARY KEY, sharing TEXT);").unwrap();
        for (id, sp) in [("mem_a", "default"), ("mem_b", "secret"), ("mem_s", "pub")] {
            m.execute("INSERT INTO memories VALUES(?,?)", rusqlite::params![id, sp]).unwrap();
        }
        m.execute("INSERT INTO spaces VALUES('pub','shared')", []).unwrap();
        let allowed = vec!["default".to_string()];
        assert!(flag_in_space_scope(&m, r#"["mem_a"]"#, &allowed), "授权空间引用可见");
        assert!(!flag_in_space_scope(&m, r#"["mem_a","mem_b"]"#, &allowed),
            "矛盾对另一侧越权 → 整行隐藏");
        assert!(!flag_in_space_scope(&m, r#"["mem_b"]"#, &allowed), "越权单引用隐藏");
        assert!(flag_in_space_scope(&m, r#"["report"]"#, &allowed),
            "解析不到的伪 id 不阻断（无记忆正文可泄）");
        assert!(flag_in_space_scope(&m, r#"["mem_s"]"#, &allowed), "shared 空间全员可读");
        assert!(!flag_in_space_scope(&m, "not-json", &allowed), "非法 JSON 保守拒");
        assert!(flag_in_space_scope(&m, r#"[]"#, &allowed), "空引用不拦");
    }
}

// ════ ：session 导入编排测试锚 ════
// session_autoimport/upload/import（serve 内 :867/:980/:1038 区）三 handler 零测试——
// /16 的 P3 幂等与 事务修复此前无编排级锚。T13 抽出可测内核 ingest_session_core
// （embed 注入免真模型依赖，reprocess_file_with 同款纪律），本模块经内核直调覆盖编排面：
// 连续导入块数恒定+ 同文本去重 + 成功导入异常零新增（P3① 假告警病灶）。
// 并发纪律：全模块单测试单次换钉 ST_HOME——三断言族并做
// 一个锁窗，最小化「换钉时刻」暴露面：钉定-释放-裸奔形态的邻居测试（如 m5_storage_
// stats）在无锁窗口内重复读 env，任何换钉落窗内即视图撕裂；锁前 150ms 让位短眠错开
// 测试起步同点（其窗口为毫秒级）。RESIDENT_FLAT 未初始化时 resident_notify_file 走
// 早退分支（他测初始化后为 f32 模式增量，见其夹具 vector_i8 NULL）。
#[cfg(test)]
pub(crate) mod t13_session_orchestration_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 钉 ST_HOME=<root>/home 并返回私有根（inbox=<root>/corpus/inbox、库=<root>/home/kernel.db）。
    /// 须在持 ST_HOME_TEST_LOCK 期间调用。
    fn pin_root(tag: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("st_t13_{tag}_{}", &uuid_v4()[..8]));
        let home = root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("ST_HOME", home.to_str().unwrap());
        root
    }

    /// 预建 kernel.db 编排所需最小 schema（chunks 全列 + ingest_anomalies）
    fn kernel_schema(home: &std::path::Path) {
        let conn = Connection::open(home.join("kernel.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS chunks(
               id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT,
               occurred_start TEXT, occurred_end TEXT, text TEXT, vector BLOB, vector_i8 BLOB,
               origin TEXT NOT NULL DEFAULT 'python', alias_tokens TEXT,
               space_id TEXT NOT NULL DEFAULT 'default');
             CREATE TABLE IF NOT EXISTS ingest_anomalies(
               id INTEGER PRIMARY KEY AUTOINCREMENT, time TEXT, source TEXT, path TEXT,
               reason TEXT, stage TEXT, resolved_at TEXT NOT NULL DEFAULT '');").unwrap();
    }

    /// 假嵌入器：每文本一个 2 维向量（维度无关紧要，落库只取 i8 前缀）
    fn fake_embed(texts: &[String]) -> Vec<Vec<f32>> {
        texts.iter().map(|_| vec![0.25, 0.5]).collect()
    }

    fn msgs(pairs: &[(&str, &str)]) -> Vec<serde_json::Value> {
        pairs.iter().map(|(r, c)| serde_json::json!({"role": r, "content": c})).collect()
    }

    fn open_home(home: &std::path::Path) -> Connection {
        Connection::open(home.join("kernel.db")).unwrap()
    }

    /// 编排三断言族（单锁窗，见模块头注并发纪律）：
    /// ① /：连续导入 N 次库内块数恒定（量控票演进：重灌申报从 n1 恒定改为账本
    /// 命中零新增——整文件重嵌重灌被跳过取代）+ inbox 落真 corpus/inbox +
    /// origin=desktop + 成功导入（含反复重灌）ingest_anomalies 零新增（P3① 假告警
    /// 病灶：旧裸调 ingest_zero_stage 致每小时重导入必报「产出 0 块」）；
    /// ② 同文本去重：两条同文消息只入一份块；
    /// ③ 换血：同会话内容变更重灌 → 旧块整体退出、新块完整入场（DELETE+INSERT 替换式）。
    #[test]
    fn t13_session_core_orchestration_anchors() {
        // 锁前让位：错开与同期起步的钉定-释放-裸奔邻居测试的无锁窗口（模块头注）。
        // 300ms 覆盖重载下线程池起步错峰（m5 形态窗口为毫秒级，10 并发全量 ~7s）。
        std::thread::sleep(std::time::Duration::from_millis(300));
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        // ── ① 幂等 + 零假告警 + inbox 口径 ──
        let root = pin_root("idem");
        let home = root.join("home");
        kernel_schema(&home);
        let meta = serde_json::json!({"session_id": "abc123456789def", "project": "T13"});
        let messages = msgs(&[
            ("user", "第一段会话内容：讨论书童内核的会话导入幂等语义，正文足够成块"),
            ("assistant", "回复：连续重灌同一文件块数恒定，不随导入次数线性堆积"),
            ("user", "追问：重灌后旧块会换血退出吗"),
        ]);
        let (file1, n1) = ingest_session_core("zcode", "abc123456789def", &meta,
            &messages, "default", fake_embed).unwrap();
        assert!(n1 > 0, "正常会话须产出块");
        for _ in 0..3 {  // 连续重灌 3 次（autoimport 小时级同名重灌形态）
            let (f, n) = ingest_session_core("zcode", "abc123456789def", &meta,
                &messages, "default", fake_embed).unwrap();
            assert_eq!(f, file1, "同会话同日 → 同名文件（幂等键）");
            // 量控内容未变 → 账本命中整导跳过（零新增块）。
            // 旧口径「重灌申报块数恒定 n1」的整文件重嵌重灌被账本级跳过取代。
            assert_eq!(n, 0, "内容未变 → 二次导入零新增块（账本命中）");
        }
        let conn = open_home(&home);
        let cnt: i64 = conn.query_row("SELECT COUNT(*) FROM chunks WHERE file=?",
            [&file1], |r| r.get(0)).unwrap();
        assert_eq!(cnt, n1 as i64, "库内块数恒定（P3：不按导入次数堆积）");
        let origins: Vec<String> = {
            let mut st = conn.prepare("SELECT DISTINCT origin FROM chunks WHERE file=?").unwrap();
            st.query_map([&file1], |r| r.get::<_, String>(0)).unwrap()
                .flatten().collect()
        };
        assert_eq!(origins, vec!["desktop".to_string()], "会话管线 origin=desktop");
        assert!(root.join("corpus/inbox").join(&file1).exists(),
            "会话 md 须落 corpus/inbox（P3③ reprocess 回补通道）: {}",
            root.join("corpus/inbox").join(&file1).display());
        let anom: i64 = conn.query_row("SELECT COUNT(*) FROM ingest_anomalies",
            [], |r| r.get(0)).unwrap();
        assert_eq!(anom, 0, "成功导入零异常（旧「产出 0 块」假告警病灶锚）");
        drop(conn);

        // ── ② 同文本去重 ──
        let root2 = pin_root("dedup");
        let home2 = root2.join("home");
        kernel_schema(&home2);
        let meta2 = serde_json::json!({"session_id": "dedup001"});
        let dup = "重复段落：同一段会话文本只应入库一份，哪怕出现两次";
        let messages2 = msgs(&[
            ("user", dup),
            ("user", dup),                     // 同文本第二段
            ("assistant", "不同内容的回复占位段落，确保非全同导入"),
        ]);
        let (file2, written2) = ingest_session_core("custom", "dedup001", &meta2,
            &messages2, "default", fake_embed).unwrap();
        let conn2 = open_home(&home2);
        let (cnt2, distinct2): (i64, i64) = conn2.query_row(
            "SELECT COUNT(*), COUNT(DISTINCT text) FROM chunks WHERE file=?",
            [&file2], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(cnt2, written2 as i64, "库内块数=申报数");
        assert_eq!(cnt2, distinct2, "同文本去重后库内无重复文本");
        let dup_rows: i64 = conn2.query_row(
            "SELECT COUNT(*) FROM chunks WHERE file=? AND text LIKE '%重复段落%'",
            [&file2], |r| r.get(0)).unwrap();
        assert_eq!(dup_rows, 1, "同文两条消息只入一份块");
        drop(conn2);

        // ── ③ 换血（内容变更重灌）──
        let root3 = pin_root("refresh");
        let home3 = root3.join("home");
        kernel_schema(&home3);
        let sid = "refresh001";
        let meta3 = serde_json::json!({"session_id": sid});
        let v1 = msgs(&[
            ("user", "旧版本第一段：讨论换血语义前的内容甲"),
            ("assistant", "旧版本回复：内容乙占位"),
        ]);
        let (file3, n_v1) = ingest_session_core("zcode", sid, &meta3, &v1, "default", fake_embed).unwrap();
        let v2 = msgs(&[
            ("user", "新版本第一段：内容变更后完全不同的文本丙"),
            ("assistant", "新版本回复：文本丁占位"),
            ("user", "新版本追加第三段：文本戊"),
        ]);
        let (file3b, n_v2) = ingest_session_core("zcode", sid, &meta3, &v2, "default", fake_embed).unwrap();
        assert_eq!(file3b, file3, "同会话同日 → 同名文件（换血目标）");
        assert_ne!(n_v1, n_v2, "断言前置：两版内容块数应不同（防夹具退化静默）");
        let conn3 = open_home(&home3);
        let (cnt3, old_residue): (i64, i64) = conn3.query_row(
            "SELECT COUNT(*), SUM(CASE WHEN text LIKE '%内容甲%' OR text LIKE '%内容乙%' THEN 1 ELSE 0 END) \
             FROM chunks WHERE file=?", [&file3], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(cnt3, n_v2 as i64, "换血后块数=新版本申报数");
        assert_eq!(old_residue, 0, "旧版本块须整体退出（无半提交残留）");
    }
}

// ════ 会话导入量控：账本跳过 + per-source 每日上限 ════
// 当调用方缺少稳定 session_id 时，多次增量同步会重复写入同一会话快照。
// 本模块锁定两道闸的行为边界：
// ①账本命中=零新增块+零重嵌（调用方计数锚）；②cap 触顶=当日跳过+warn+审计一行，
// 缺省不限量。夹具同 t13（ST_HOME_TEST_LOCK
// 单锁窗 + 临时 ST_HOME + 最小 kernel schema；config.json/memdb 审计按需落钉定目录）。
#[cfg(test)]
pub(crate) mod tsv_session_volume_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;
    use std::cell::Cell;

    /// 钉 ST_HOME=<root>/home（t13 pin_root 同款）+ 预建 kernel 最小 schema
    fn tsv_pin(tag: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("st_tsv_{tag}_{}", &uuid_v4()[..8]));
        let home = root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("ST_HOME", home.to_str().unwrap());
        Connection::open(home.join("kernel.db")).unwrap().execute_batch(
            "CREATE TABLE IF NOT EXISTS chunks(
               id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT,
               occurred_start TEXT, occurred_end TEXT, text TEXT, vector BLOB, vector_i8 BLOB,
               origin TEXT NOT NULL DEFAULT 'python', alias_tokens TEXT,
               space_id TEXT NOT NULL DEFAULT 'default');
             CREATE TABLE IF NOT EXISTS ingest_anomalies(
               id INTEGER PRIMARY KEY AUTOINCREMENT, time TEXT, source TEXT, path TEXT,
               reason TEXT, stage TEXT, resolved_at TEXT NOT NULL DEFAULT '');").unwrap();
        root
    }

    fn tsv_msgs(mark: &str) -> Vec<serde_json::Value> {
        vec![
            serde_json::json!({"role": "user", "content": format!("{mark}：第一段正文，内容足够成块用")}),
            serde_json::json!({"role": "assistant", "content": format!("{mark}：回复段占位正文")}),
            serde_json::json!({"role": "user", "content": format!("{mark}：追问段占位正文")}),
        ]
    }

    /// ①账本命中：二次导入零新增块 + 零重嵌（embed 调用计数不变）+ 库内块数不变；
    /// 内容变更 → 照常换血重导 + 账本更新（再次同内容又跳过）。
    #[test]
    fn tsv_ledger_second_import_zero_blocks_zero_reembed() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = tsv_pin("ledger");
        let home = root.join("home");
        let meta = serde_json::json!({"session_id": "ledger001"});
        let calls = Cell::new(0usize);
        let embed = |texts: &[String]| -> Vec<Vec<f32>> {
            calls.set(calls.get() + 1);
            texts.iter().map(|_| vec![0.25, 0.5]).collect()
        };
        let v1 = tsv_msgs("账本一版");
        let (f1, n1) = ingest_session_core("zcode", "ledger001", &meta, &v1,
            "default", embed).unwrap();
        assert!(n1 > 0, "首导产出块: n1={n1}");
        assert_eq!(calls.get(), 1, "首导恰好嵌入一次");
        // 二次导入同内容：整导跳过——零新增块、零重嵌、库内块数不变
        let (f2, n2) = ingest_session_core("zcode", "ledger001", &meta, &v1,
            "default", embed).unwrap();
        assert_eq!(n2, 0, "二次导入同文件零新增块（工单锁定语义）");
        assert_eq!(calls.get(), 1, "账本命中不重嵌（嵌入成本零重复）");
        assert_eq!(f2, f1, "申报文件名=当日幂等键（形状稳定）");
        // 库内块数不变 + 账本行恰一条
        let conn = Connection::open(home.join("kernel.db")).unwrap();
        let cnt: i64 = conn.query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0)).unwrap();
        assert_eq!(cnt, n1 as i64, "库内块数不随重导增长");
        let ledger: i64 = conn.query_row(
            "SELECT COUNT(*) FROM session_import_ledger", [], |r| r.get(0)).unwrap();
        assert_eq!(ledger, 1, "账本行恰一条（键=tool:全sid:space）");
        drop(conn);
        // 内容变更 → 照常重导换血（账本不误跳）+ 账本更新
        let v2 = tsv_msgs("账本二版");
        let (f3, n3) = ingest_session_core("zcode", "ledger001", &meta, &v2,
            "default", embed).unwrap();
        assert!(n3 > 0, "内容变更须照常导入");
        assert_eq!(calls.get(), 2, "内容变更恰好再嵌一次");
        assert_eq!(f3, f1, "同会话同日 → 同名文件（替换式换血）");
        let (_, n4) = ingest_session_core("zcode", "ledger001", &meta, &v2,
            "default", embed).unwrap();
        assert_eq!(n4, 0, "新版内容再次导入同样跳过");
        assert_eq!(calls.get(), 2, "账本更新后命中照常零重嵌");
        let conn = Connection::open(home.join("kernel.db")).unwrap();
        let cnt2: i64 = conn.query_row(
            "SELECT COUNT(*) FROM chunks WHERE text LIKE '%账本一版%'", [], |r| r.get(0)).unwrap();
        assert_eq!(cnt2, 0, "旧版块随换血退出");
    }

    /// ①c 全文 sid 键交错锚（sid12 键双工具全量碰撞——zcode 主会话
    /// model-io-session_<uuid> 与 subagent sess_subagent_agent_<uuid> 前 12 字符同为
    /// model-io-ses，codex 同理恒 rollout-2026；旧键下 m 会话交错期望命中 ≈1/m、
    /// 严格 A/B 交替 0%）。复刻默认部署形态：A=model-io-session_aaa / B=model-io-session_
    /// bbb 全文不同、sid12 同槽，A,B,A 序列断言第三次命中零新增。
    #[test]
    fn tsv_ledger_full_sid_interleaved_zcode_sessions() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = tsv_pin("interleave");
        let home = root.join("home");
        // 夹具前置：两 sid 全文不同但 sid12 碰撞同槽（防夹具退化静默）
        let sid_a = "model-io-session_aaa";
        let sid_b = "model-io-session_bbb";
        let sid12 = |s: &str| -> String { s.chars().take(12).collect() };
        assert_eq!(sid12(sid_a), sid12(sid_b), "夹具须复刻 sid12 同槽碰撞形态");
        assert_ne!(sid_a, sid_b, "全文 sid 须不同（全文键区分的载体）");
        let calls = Cell::new(0usize);
        let embed = |texts: &[String]| -> Vec<Vec<f32>> {
            calls.set(calls.get() + 1);
            texts.iter().map(|_| vec![0.6, 0.9]).collect()
        };
        let meta_a = serde_json::json!({"session_id": sid_a});
        let meta_b = serde_json::json!({"session_id": sid_b});
        // A 首导入：入库 + 落账（calls=1）
        let (file_a, n_a1) = ingest_session_core("zcode", sid_a, &meta_a,
            &tsv_msgs("交错甲"), "default", embed).unwrap();
        assert!(n_a1 > 0, "A 首导入产出块");
        assert_eq!(calls.get(), 1);
        // B 首导入：入库 + 落账（calls=2）——文件名带全文哈希，不再覆写 A 文件
        let (file_b, n_b1) = ingest_session_core("zcode", sid_b, &meta_b,
            &tsv_msgs("交错乙"), "default", embed).unwrap();
        assert!(n_b1 > 0, "B 首导入产出块（旧 sid12 键下此处已换血 A 的账本）");
        assert_ne!(file_a, file_b, "0.6.207：同日同工具不同全文 sid 必须生成不同文件名，防互覆");
        assert_eq!(calls.get(), 2);
        // A 再传（同内容）：全文键命中 → 零新增零重嵌——旧 sid12 键此处必 miss 重导
        let (_, n_a2) = ingest_session_core("zcode", sid_a, &meta_a,
            &tsv_msgs("交错甲"), "default", embed).unwrap();
        assert_eq!(n_a2, 0, "A,B,A 交错中 A 再传须命中跳过（全文键整改锚）");
        assert_eq!(calls.get(), 2, "A 命中不重嵌");
        // B 再传同内容：同样命中
        let (_, n_b2) = ingest_session_core("zcode", sid_b, &meta_b,
            &tsv_msgs("交错乙"), "default", embed).unwrap();
        assert_eq!(n_b2, 0, "B 再传同内容同样命中跳过");
        assert_eq!(calls.get(), 2, "四导恰嵌两次（A/B 各一次，重复全拦）");
        let conn = Connection::open(home.join("kernel.db")).unwrap();
        let ledger: i64 = conn.query_row(
            "SELECT COUNT(*) FROM session_import_ledger", [], |r| r.get(0)).unwrap();
        assert_eq!(ledger, 2, "账本行=2（全文键按会话区分，不互相覆盖）");
        // A/B 各自独立落文件，库内双份正文均完好保留
        let cnt: i64 = conn.query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0)).unwrap();
        assert_eq!(cnt, (n_a1 + n_b1) as i64, "独立文件名后 A/B 块均保留不互覆");
        let b_residue: i64 = conn.query_row(
            "SELECT COUNT(*) FROM chunks WHERE text LIKE '%交错乙%'", [], |r| r.get(0)).unwrap();
        let a_residue: i64 = conn.query_row(
            "SELECT COUNT(*) FROM chunks WHERE text LIKE '%交错甲%'", [], |r| r.get(0)).unwrap();
        assert!(b_residue > 0 && a_residue > 0, "独立文件名后 A 与 B 内容共存，互不覆写");
        drop(conn);
    }

    /// ①b 账本键含空间：同会话同内容两空间各入一次（身份空间写入不被他空间预跳，
    /// I4 空间收口语义不回退）；同空间二次才跳过。
    #[test]
    fn tsv_ledger_space_scoped_each_space_lands_once() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = tsv_pin("space");
        let home = root.join("home");
        let meta = serde_json::json!({"session_id": "space001"});
        let fake = |texts: &[String]| -> Vec<Vec<f32>> {
            texts.iter().map(|_| vec![0.3, 0.6]).collect() };
        let v = tsv_msgs("空间隔离");
        let (fa, na) = ingest_session_core("zcode", "space001", &meta, &v,
            "alpha", fake).unwrap();
        assert!(na > 0, "alpha 首导入块");
        let (fb, nb) = ingest_session_core("zcode", "space001", &meta, &v,
            "beta", fake).unwrap();
        assert!(nb > 0, "同内容他空间照常入（键含 space，保守口径）");
        assert_eq!(fa, fb, "同 sid 同日 → 同名文件（文件名不含 space）——\
            两空间落库互不覆盖由 rewrite 按 (file, space_id) 各删各的保证");
        let (_, n_a2) = ingest_session_core("zcode", "space001", &meta, &v,
            "alpha", fake).unwrap();
        assert_eq!(n_a2, 0, "同空间二次导入才账本命中跳过");
        let conn = Connection::open(home.join("kernel.db")).unwrap();
        let (ca, cb): (i64, i64) = conn.query_row(
            "SELECT SUM(CASE WHEN space_id='alpha' THEN 1 ELSE 0 END), \
                    SUM(CASE WHEN space_id='beta' THEN 1 ELSE 0 END) FROM chunks",
            [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(ca, na as i64, "alpha 空间块数=申报（不被 beta 连坐）");
        assert_eq!(cb, nb as i64, "beta 空间块数=申报");
    }

    /// ②cap 触顶：当日该 tool 已入块数 ≥ cap → 后续导入当日跳过（零新增）+ warn 日志
    /// 一行 + 审计一行；其他 tool 不受牵连（per-source 计数隔离）。
    #[test]
    fn tsv_daily_cap_skips_with_warn_and_audit() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = tsv_pin("cap");
        let home = root.join("home");
        // 线程级日志覆写：warn 行落可断言的临时文件，测毕清除
        let logf = root.join("cap.log");
        log_path_override_set(Some(logf.to_string_lossy().to_string()));
        std::fs::write(home.join("config.json"),
            r#"{"session_import": {"daily_cap_chunks": 1}}"#).unwrap();
        let m1 = serde_json::json!({"session_id": "cap001"});
        let m2 = serde_json::json!({"session_id": "cap002"});
        let fake = |texts: &[String]| -> Vec<Vec<f32>> {
            texts.iter().map(|_| vec![0.4, 0.7]).collect() };
        let (f1, n1) = ingest_session_core("codex", "cap001", &m1, &tsv_msgs("上限一"),
            "default", fake).unwrap();
        assert!(n1 > 0, "首导在 cap 内（计数 0 < 1）");
        // 同 tool 第二导：计数 n1 ≥ cap=1 → 当日跳过 + warn + 审计
        let (f2, n2) = ingest_session_core("codex", "cap002", &m2, &tsv_msgs("上限二"),
            "default", fake).unwrap();
        assert_eq!(n2, 0, "触顶后同 tool 当日跳过（零新增块）");
        assert_eq!(f2, f1.replace("cap001", "cap002"), "申报文件名仍按各自 sid 形状");
        let conn = Connection::open(home.join("kernel.db")).unwrap();
        let cnt: i64 = conn.query_row(
            "SELECT COUNT(*) FROM chunks WHERE file LIKE '%cap002%'", [], |r| r.get(0)).unwrap();
        assert_eq!(cnt, 0, "触顶批次零落库");
        drop(conn);
        // 审计一行（memory.db audit_log，audit_on 惰性建表）
        let mem = Connection::open(home.join("memory.db")).unwrap();
        let audits: i64 = mem.query_row(
            "SELECT COUNT(*) FROM audit_log WHERE action='session_import.cap_skip' AND target_id='codex:cap002:default'",
            [], |r| r.get(0)).unwrap();
        assert_eq!(audits, 1, "触顶审计恰一行（action+target_id 可定位）");
        drop(mem);
        // warn 日志一行（G3 线程级覆写文件）
        let logtxt = std::fs::read_to_string(&logf).unwrap_or_default();
        assert!(logtxt.contains("每日上限触顶跳过") && logtxt.contains("tool=codex"),
            "warn 行落日志: {logtxt}");
        // per-source 隔离：zcode 计数独立，不受 codex 触顶牵连
        let (f3, n3) = ingest_session_core("zcode", "cap003", &m2, &tsv_msgs("上限三"),
            "default", fake).unwrap();
        assert!(n3 > 0, "他 tool 计数独立不牵连");
        assert!(f1.contains("codex") && f3.contains("zcode"),
            "两 tool 文件名各带工具名（per-source 可分辨）");
        log_path_override_set(None);
    }

    /// ②b 缺省不限量：无 config（或 daily_cap_chunks 缺省 0）→ 连续多导零拦截，
    /// 现状语义零变化（不替 owner 做产品决定的锚面）。
    #[test]
    fn tsv_daily_cap_default_unlimited() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = tsv_pin("nocap"); // 钉定目录无 config.json → read_config()={}
        let home = root.join("home");
        assert!(!home.join("config.json").exists(), "夹具前置：无 config.json");
        let fake = |texts: &[String]| -> Vec<Vec<f32>> {
            texts.iter().map(|_| vec![0.5, 0.8]).collect() };
        for i in 0..3u32 {
            let sid = format!("nocap{i:03}");
            let meta = serde_json::json!({"session_id": sid});
            let msgs = tsv_msgs(&format!("不限量第{i}轮"));
            let (_, n) = ingest_session_core("codex", &sid, &meta, &msgs,
                "default", fake).unwrap();
            assert!(n > 0, "缺省不限量：第 {i} 轮照常导入");
        }
        let conn = Connection::open(home.join("kernel.db")).unwrap();
        let total: i64 = conn.query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0)).unwrap();
        assert!(total >= 3, "三导全部落库: total={total}");
    }
}

// ════ ：三 handler 身份分支回归测试 ═══
// 审计背景：upload_session/import_session/session_autoimport 身份写入落 default 空间
//（ingest_session_core 无 space 参数）；autoimport 扫宿主 $HOME 属运维动作（bot_demo
// 观测表明身份 key 可触发）；scan 面路径外泄在 mcp_tools.rs i4 模块锚。夹具照 crit23/i3
// 模式（ST_HOME_TEST_LOCK 串行 + 临时 ST_HOME + 身份 key ed1/editor/[alpha]）。
// 通道双覆盖：身份 key 直连（headers → identity_principal_of→write_scope_spaces
// 第一通道）与 /mcp dispatch 注入（body.space+body.scope_spaces 第二通道）。
// 嵌入器约束：钉定 ST_HOME 无 gguf → handler 成功路径不可达（Embedder:load Err），
// 空间闸断言取「闸错误先于模型错误」形态（crit3_write_document 先例），落库空间
// 断言在 ingest_session_core 内核级（fake_embed 注入免模型）。
#[cfg(test)]
mod i4_session_scope_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 钉 ST_HOME + kernel.db 最小 schema（chunks 含 space_id——镜像生产 v5 迁移后
    /// 形态）+ 身份 key（ed1/editor/[alpha]，crit23 夹具同款）
    fn fx(tag: &str) -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_i4ses_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        Connection::open(dir.join("kernel.db")).unwrap().execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;
             CREATE TABLE chunks(
               id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT,
               occurred_start TEXT, occurred_end TEXT, text TEXT, vector BLOB, vector_i8 BLOB,
               origin TEXT NOT NULL DEFAULT 'python', alias_tokens TEXT NOT NULL DEFAULT '',
               space_id TEXT NOT NULL DEFAULT 'default');
             CREATE TABLE ingest_anomalies(
               id INTEGER PRIMARY KEY AUTOINCREMENT, time TEXT, source TEXT, path TEXT,
               reason TEXT, stage TEXT, resolved_at TEXT NOT NULL DEFAULT '');").unwrap();
        std::fs::write(dir.join("remote_access.json"),
            r#"{"enabled":true,"users":{"ed1":{"key":"k_i4_ed","role":"editor","spaces":["alpha"],"enabled":true}}}"#
        ).unwrap();
        (lock, dir)
    }

    /// 身份 key 直连通道（/api 形态；write_scope_spaces 第一通道）
    fn id_headers() -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", axum::http::HeaderValue::from_static("k_i4_ed"));
        h
    }

    fn q_tool(tool: &str) -> axum::extract::Query<std::collections::HashMap<String, String>> {
        let mut m = std::collections::HashMap::new();
        m.insert("tool".to_string(), tool.to_string());
        axum::extract::Query(m)
    }

    /// HOME 钉定守卫（Drop 还原）：autoimport 扫 $HOME 会话目录——测试钉临时空壳
    /// HOME，防误扫/误导真实宿主会话（红线：测试不碰生产数据）
    struct HomePin(String);
    impl HomePin {
        fn pin(home: &std::path::Path) -> Self {
            let old = std::env::var("HOME").unwrap_or_default();
            std::env::set_var("HOME", home.to_str().unwrap_or("/nonexistent"));
            HomePin(old)
        }
    }
    impl Drop for HomePin {
        fn drop(&mut self) { std::env::set_var("HOME", &self.0); }
    }

    /// 面 autoimport（红=现状身份可达，扫宿主目录+触发入库编排）：身份 key → 定性拒
    ///（可读中文+指引 upload_session）；root 对照：同请求照常进扫描+解析（锚=解析阈值
    /// 错误「no messages parsed」，证明未受新闸影响）
    #[tokio::test]
    async fn i4_autoimport_identity_denied_root_scans_unchanged() {
        let (_g, dir) = fx("autoimport");
        // 钉临时 HOME + 植入 1 条消息的 zcode rollout（<3 条解析阈值 → 确定性
        // 「no messages parsed」，root 通道锚既不误触真实会话也不依赖嵌入模型）
        let home = dir.join("fakehome");
        let rollout_dir = home.join(".zcode/cli/rollout");
        std::fs::create_dir_all(&rollout_dir).unwrap();
        std::fs::write(rollout_dir.join("sess-i4.jsonl"), concat!(
            r#"{"request":{"messagesKind":"full","messages":[{"role":"user","content":"仅一条消息不足解析阈值需要超过十个字"}]},"response":{}}"#,
            "\n")).unwrap();
        let _hp = HomePin::pin(&home);
        // 身份 key：拒（红=现状放行进扫描，返回 no messages parsed 而非身份拒绝）
        let axum::Json(r) = session_autoimport_api(id_headers(),
            axum::http::Uri::default(), q_tool("zcode")).await;
        assert_eq!(r["ok"], serde_json::json!(false), "身份 key 须被拒: {r}");
        assert!(r["error"].as_str().unwrap_or_default().contains("身份"),
            "拒绝文案须明示身份语义（运维动作最小暴露）: {r}");
        // root 对照（零变化锚）：无身份头照常扫描+解析（解析阈值错误即证明编排未被拦）
        let axum::Json(r2) = session_autoimport_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(), q_tool("zcode")).await;
        assert_eq!(r2["error"].as_str().unwrap_or_default(), "no messages parsed",
            "root 照常进扫描+解析（零变化锚）: {r2}");
    }

    /// 面 upload 空间闸（红=现状无闸直落模型错误）：身份直连通道显式 space 越权 →
    /// 闸错误先于嵌入模型错误（crit3_write_document 先例）
    #[tokio::test]
    async fn i4_upload_identity_denies_foreign_space() {
        let (_g, _dir) = fx("updeny");
        let body = serde_json::json!({"tool": "zcode", "space": "beta", "messages": [
            {"role": "user", "content": "消息内容超过十个字"},
            {"role": "assistant", "content": "回复内容超过十个字"}]});
        let axum::Json(r) = session_upload_api(id_headers(),
            axum::http::Uri::default(), axum::Json(body)).await;
        assert_eq!(r["ok"], serde_json::json!(false), "越权 space 须拒: {r}");
        assert!(r["error"].as_str().unwrap_or_default().contains("不在该身份可访问范围"),
            "可读越权文案（api_space_gate 同款）: {r}");
    }

    /// 面 upload root 零变化锚：无身份+无 space → 不经新闸直进编排（钉定环境
    /// 无 gguf → 首错=模型缺失，证明闸不拦 root 缺省路径）。 后消息数取
    /// 3（≥3 条数闸既有，1 条会被条数闸先拦——本测锚的是空间闸不拦 root 缺省，
    /// 条数语义由 fix3_upload_gates_tests 另锚）
    #[tokio::test]
    async fn i4_upload_root_default_proceeds_to_pipeline() {
        let (_g, _dir) = fx("uproot");
        let body = serde_json::json!({"tool": "zcode", "messages": [
            {"role": "user", "content": "消息内容超过十个字"},
            {"role": "assistant", "content": "回复内容超过十个字"},
            {"role": "user", "content": "第三条消息内容超过十个字"}]});
        let axum::Json(r) = session_upload_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(), axum::Json(body)).await;
        assert!(r["error"].as_str().unwrap_or_default().contains("模型未安装"),
            "root 缺省路径不经空间闸，首错=模型缺失（零变化锚）: {r}");
    }

    /// 面 import 空间闸（红=现状无闸；dispatch 注入通道：body.space+scope_spaces）：
    /// 显式 space 越权 → 拒。文件植于数据根内（H-H3 路径闸放行）+ ≥3 条消息
    ///（编排可进），确保断言对象是空间闸而非路径闸/解析阈值
    #[tokio::test]
    async fn i4_import_dispatch_scope_denies_foreign_space() {
        let (_g, dir) = fx("impdeny");
        let sess = dir.join("sessions");
        std::fs::create_dir_all(&sess).unwrap();
        let f = sess.join("import-me.jsonl");
        std::fs::write(&f, concat!(
            r#"{"role":"user","content":"第一条消息内容超过十个字"}"#, "\n",
            r#"{"role":"assistant","content":"第二条回复内容超过十个字"}"#, "\n",
            r#"{"role":"user","content":"第三条消息内容超过十个字"}"#, "\n")).unwrap();
        let body = serde_json::json!({"file": f.to_str().unwrap(), "tool": "custom",
            "space": "beta", "scope_spaces": ["alpha"]});
        let axum::Json(r) = session_import_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(), axum::Json(body)).await;
        assert_eq!(r["ok"], serde_json::json!(false), "越权 space 须拒: {r}");
        assert!(r["error"].as_str().unwrap_or_default().contains("不在该身份可访问范围"),
            "可读越权文案: {r}");
    }

    /// 面 内核级（I4 落库管道锚）：ingest_session_core 显式 space → chunks.space_id
    /// 逐块落注入空间（红=修复前 INSERT 无 space_id 列恒 default）；root 缺省
    /// default 行为锚同函数对照
    #[test]
    fn i4_ingest_session_core_lands_space() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("st_i4core_{}", &uuid_v4()[..8]));
        let home = root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("ST_HOME", home.to_str().unwrap());
        Connection::open(home.join("kernel.db")).unwrap().execute_batch(
            "CREATE TABLE chunks(
               id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT,
               occurred_start TEXT, occurred_end TEXT, text TEXT, vector BLOB, vector_i8 BLOB,
               origin TEXT NOT NULL DEFAULT 'python', alias_tokens TEXT NOT NULL DEFAULT '',
               space_id TEXT NOT NULL DEFAULT 'default');
             CREATE TABLE ingest_anomalies(
               id INTEGER PRIMARY KEY AUTOINCREMENT, time TEXT, source TEXT, path TEXT,
               reason TEXT, stage TEXT, resolved_at TEXT NOT NULL DEFAULT '');").unwrap();
        let fake_embed = |texts: &[String]| -> Vec<Vec<f32>> {
            texts.iter().map(|_| vec![0.25, 0.5]).collect() };
        let msgs = vec![serde_json::json!({"role": "user", "content": "会话正文一足够成块的长度内容"}),
            serde_json::json!({"role": "assistant", "content": "会话回复正文二足够成块的长度"})];
        let meta = serde_json::json!({"session_id": "i4core"});
        // 身份作用域形态：space=alpha → 块落 alpha
        let (fa, na) = ingest_session_core("zcode", "i4core", &meta, &msgs,
            "alpha", fake_embed).unwrap();
        assert!(na > 0, "须产块");
        let conn = Connection::open(home.join("kernel.db")).unwrap();
        let (cnt, sp): (i64, String) = conn.query_row(
            "SELECT COUNT(*), MAX(space_id) FROM chunks WHERE file=?", [&fa],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((cnt > 0, sp.as_str()), (true, "alpha"),
            "身份作用域会话块落注入空间 alpha（原恒 default）: cnt={cnt} sp={sp}");
        // root 缺省形态：space=default → 与列缺省等值（零变化锚）
        let (fd, _) = ingest_session_core("zcode", "i4core2", &meta, &msgs,
            "default", fake_embed).unwrap();
        let spd: String = conn.query_row(
            "SELECT MAX(space_id) FROM chunks WHERE file=?", [&fd],
            |r| r.get(0)).unwrap();
        assert_eq!(spd, "default", "root 缺省 default 不变");
    }

    /// 面 内核级（替换式落库原语）：session_chunks_rewrite 显式 space → 逐块落列
    ///（t4 事务/幂等/并发锚族不动，本测单锁 space 维度）
    #[test]
    fn i4_session_chunks_rewrite_lands_space() {
        let dir = std::env::temp_dir().join(format!("st_i4rw_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        let mut conn = Connection::open(dir.join("kernel.db")).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;
             CREATE TABLE chunks(
               id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT,
               occurred_start TEXT, occurred_end TEXT, text TEXT, vector BLOB, vector_i8 BLOB,
               origin TEXT NOT NULL DEFAULT 'python',
               space_id TEXT NOT NULL DEFAULT 'default');").unwrap();
        let pieces = vec![
            ("s1".to_string(), "文本甲一二三四五六七八九十".to_string()),
            ("s2".to_string(), "文本乙一二三四五六七八九十".to_string())];
        let vecs: Vec<Vec<f32>> = pieces.iter().map(|_| vec![0.1, 1.0]).collect();
        let n = session_chunks_rewrite(&mut conn, "sp.md", &pieces, &vecs,
            "session", "2026-10-24", "beta", "", "").unwrap();
        assert_eq!(n, 2);
        let sps: Vec<String> = {
            let mut st = conn.prepare("SELECT DISTINCT space_id FROM chunks WHERE file='sp.md'").unwrap();
            st.query_map([], |r| r.get::<_, String>(0)).unwrap().flatten().collect()
        };
        assert_eq!(sps, vec!["beta".to_string()],
            "替换式落库原语逐块落显式空间（原 INSERT 无 space_id 列恒 default）: {sps:?}");
    }

    /// 面 闸解析单元（双通道矩阵）：身份直连缺省=注入首个授权空间；显式授权内=原样；
    /// 越权=拒；dispatch 注入（scope_spaces）同校验；root 显式=透传；root 缺省=default
    #[test]
    fn i4_session_write_space_channels() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_i4gate_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        std::fs::write(dir.join("remote_access.json"),
            r#"{"enabled":true,"users":{"ed1":{"key":"k_i4_ed","role":"editor","spaces":["alpha","work"],"enabled":true}}}"#
        ).unwrap();
        // 身份直连：缺省 → 首个授权空间（非 default 硬编码）
        assert_eq!(session_write_space(&id_headers(), &axum::http::Uri::default(),
            &serde_json::json!({})).unwrap(), "alpha");
        // 身份直连：显式授权内 → 原样
        assert_eq!(session_write_space(&id_headers(), &axum::http::Uri::default(),
            &serde_json::json!({"space": "work"})).unwrap(), "work");
        // 身份直连：越权 → 拒（可读文案）
        let err = session_write_space(&id_headers(), &axum::http::Uri::default(),
            &serde_json::json!({"space": "beta"})).unwrap_err();
        assert!(err.contains("不在该身份可访问范围"), "{err}");
        // dispatch 注入通道（机器令牌+scope_spaces）：缺省 → 首个授权空间
        assert_eq!(session_write_space(&axum::http::HeaderMap::new(),
            &axum::http::Uri::default(),
            &serde_json::json!({"scope_spaces": ["alpha", "work"]})).unwrap(), "alpha");
        // dispatch 注入通道：显式授权内 → 原样；越权 → 拒
        assert_eq!(session_write_space(&axum::http::HeaderMap::new(),
            &axum::http::Uri::default(),
            &serde_json::json!({"space": "work", "scope_spaces": ["alpha", "work"]})).unwrap(), "work");
        assert!(session_write_space(&axum::http::HeaderMap::new(),
            &axum::http::Uri::default(),
            &serde_json::json!({"space": "beta", "scope_spaces": ["alpha"]})).is_err());
        // root：缺省 → default（零变化锚）；显式 → 透传（新能力）
        assert_eq!(session_write_space(&axum::http::HeaderMap::new(),
            &axum::http::Uri::default(), &serde_json::json!({})).unwrap(), "default");
        assert_eq!(session_write_space(&axum::http::HeaderMap::new(),
            &axum::http::Uri::default(),
            &serde_json::json!({"space": "anyroot"})).unwrap(), "anyroot");
    }
}

// ════ SESSION-ROUTET2/：会话按 cwd 路由空间 + 03:07 防回流测试 ════
#[cfg(test)]
mod session_route_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    struct StHomeGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        old: Option<String>,
        root: std::path::PathBuf,
    }
    impl StHomeGuard {
        fn new(tag: &str) -> Self {
            let _lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let old = std::env::var("ST_HOME").ok();
            let root = std::env::temp_dir().join(format!("st_sroute_{tag}_{}", &uuid_v4()[..8]));
            let home = root.join("home");
            std::fs::create_dir_all(&home).unwrap();
            std::env::set_var("ST_HOME", home.to_str().unwrap());
            Self { _lock, old, root }
        }
        fn home(&self) -> std::path::PathBuf { self.root.join("home") }
    }
    impl Drop for StHomeGuard {
        fn drop(&mut self) {
            match &self.old {
                Some(v) => std::env::set_var("ST_HOME", v),
                None => std::env::remove_var("ST_HOME"),
            }
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn seed_routes(home: &std::path::Path) {
        let mem = Connection::open(home.join("memory.db")).unwrap();
        mem.execute_batch(
            "CREATE TABLE IF NOT EXISTS spaces(id TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE, created_at TEXT NOT NULL);
             INSERT OR IGNORE INTO spaces(id,name,created_at) VALUES('default','默认空间','2026-12-07T00:00:00Z');
             INSERT OR IGNORE INTO spaces(id,name,created_at) VALUES('sp_ws','工作空间','2026-12-07T00:00:00Z');
             INSERT OR IGNORE INTO spaces(id,name,created_at) VALUES('sp_secret','秘境','2026-12-07T00:00:00Z');").unwrap();
        crate::rules_api::routes_ensure(&mem);
        mem.execute("INSERT INTO guidance_rule_routes(prefix,space_id,created_at) VALUES('/ws/team','sp_ws','2026-12-07T00:00:00Z')", []).unwrap();
        mem.execute("INSERT INTO guidance_rule_routes(prefix,space_id,created_at) VALUES('/secret/dir','sp_secret','2026-12-07T00:00:00Z')", []).unwrap();
        std::fs::write(home.join("remote_access.json"),
            r#"{"enabled":true,"users":{"ed1":{"key":"k_sr_ed","role":"editor","spaces":["alpha","sp_ws"],"enabled":true}}}"#).unwrap();
    }

    #[test]
    fn session_route_resolve_and_write_space_precedence() {
        let g = StHomeGuard::new("prec");
        seed_routes(&g.home());

        // 1. resolve_session_route_space：root 命中 / 未命中 / 越权静默丢弃
        assert_eq!(resolve_session_route_space(Some("/ws/team/sub"), None).as_deref(), Some("sp_ws"));
        assert_eq!(resolve_session_route_space(Some("/other"), None), None);
        let allowed = vec!["alpha".to_string(), "sp_ws".to_string()];
        assert_eq!(resolve_session_route_space(Some("/ws/team"), Some(&allowed)).as_deref(), Some("sp_ws"));
        assert_eq!(resolve_session_route_space(Some("/secret/dir"), Some(&allowed)), None,
            "未授权路由空间必须静默返回 None，不泄露空间存在");

        // 2. root session_write_space：cwd 命中 → sp_ws；未命中 → default；显式 space 覆盖 cwd
        assert_eq!(session_write_space(&axum::http::HeaderMap::new(), &axum::http::Uri::default(),
            &serde_json::json!({"cwd": "/ws/team/repo"})).unwrap(), "sp_ws");
        assert_eq!(session_write_space(&axum::http::HeaderMap::new(), &axum::http::Uri::default(),
            &serde_json::json!({"cwd": "/unrouted"})).unwrap(), "default");
        assert_eq!(session_write_space(&axum::http::HeaderMap::new(), &axum::http::Uri::default(),
            &serde_json::json!({"space": "manual_sp", "cwd": "/ws/team/repo"})).unwrap(), "manual_sp");

        // 3. 身份直连 & dispatch SCOPED：授权命中 → sp_ws；越权 cwd → 静默回落 allowed[0] (alpha)；显式 space 优先
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", axum::http::HeaderValue::from_static("k_sr_ed"));
        assert_eq!(session_write_space(&h, &axum::http::Uri::default(),
            &serde_json::json!({"cwd": "/ws/team"})).unwrap(), "sp_ws");
        assert_eq!(session_write_space(&h, &axum::http::Uri::default(),
            &serde_json::json!({"cwd": "/secret/dir"})).unwrap(), "alpha",
            "身份命中未授权空间时静默回落首个授权空间");
        assert_eq!(session_write_space(&h, &axum::http::Uri::default(),
            &serde_json::json!({"space": "alpha", "cwd": "/ws/team"})).unwrap(), "alpha",
            "显式 space 优先于 cwd");
        assert_eq!(session_write_space(&axum::http::HeaderMap::new(), &axum::http::Uri::default(),
            &serde_json::json!({"cwd": "/ws/team", "scope_spaces": ["alpha", "sp_ws"]})).unwrap(), "sp_ws");
        assert_eq!(session_write_space(&axum::http::HeaderMap::new(), &axum::http::Uri::default(),
            &serde_json::json!({"cwd": "/secret/dir", "scope_spaces": ["alpha", "sp_ws"]})).unwrap(), "alpha");

        // 4. 红线：meta_summary 绝不展开 cwd
        let summary = session_upload_meta_summary(&serde_json::json!({
            "cwd": "/secret/dir",
            "metadata": {"source": "stop-hook", "remote": true, "cwd": "/secret/dir"}
        }));
        assert!(!summary.contains("/secret/dir") && !summary.contains("cwd"), "{summary}");
    }

    #[test]
    fn session_route_ingest_writes_frontmatter_space_and_ledger() {
        let g = StHomeGuard::new("fm");
        Connection::open(g.home().join("kernel.db")).unwrap().execute_batch(
            "CREATE TABLE chunks(
               id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT,
               occurred_start TEXT, occurred_end TEXT, text TEXT, vector BLOB, vector_i8 BLOB,
               origin TEXT NOT NULL DEFAULT 'python', alias_tokens TEXT NOT NULL DEFAULT '',
               space_id TEXT NOT NULL DEFAULT 'default');
             CREATE TABLE ingest_anomalies(
               id INTEGER PRIMARY KEY AUTOINCREMENT, time TEXT, source TEXT, path TEXT,
               reason TEXT, stage TEXT, resolved_at TEXT NOT NULL DEFAULT '');").unwrap();
        let fake_embed = |texts: &[String]| -> Vec<Vec<f32>> {
            texts.iter().map(|_| vec![0.25, 0.5]).collect() };
        let msgs = vec![
            serde_json::json!({"role": "user", "content": "测试会话写入非默认空间第一句正文内容"}),
            serde_json::json!({"role": "assistant", "content": "测试会话写入非默认空间回复正文内容"}),
        ];
        let meta = serde_json::json!({"session_id": "sroute01"});
        let (f_ws, n_ws) = ingest_session_core("zcode", "sroute01", &meta, &msgs, "sp_ws", fake_embed).unwrap();
        assert!(n_ws > 0);
        let md_ws = std::fs::read_to_string(crate::queue::corpus_inbox_dir().join(&f_ws)).unwrap();
        assert!(md_ws.contains("space: sp_ws\n"), "非 default 空间须写 frontmatter space: {md_ws}");
        assert!(!md_ws.contains("cwd"), "frontmatter 绝不落 cwd");

        let conn = Connection::open(g.home().join("kernel.db")).unwrap();
        let led: Option<String> = conn.query_row(
            "SELECT sig FROM ingest_ledger WHERE file=?", [&f_ws], |r| r.get(0)).ok();
        assert!(led.as_deref().map_or(false, |s| !s.is_empty()), "须同步登记 ingest_ledger 防 03:07 重嵌");

        // default 空间不新增 space: frontmatter 行（ 锚）
        let (f_def, n_def) = ingest_session_core("zcode", "sroute02", &meta, &msgs, "default", fake_embed).unwrap();
        assert!(n_def > 0);
        let md_def = std::fs::read_to_string(crate::queue::corpus_inbox_dir().join(&f_def)).unwrap();
        assert!(!md_def.contains("space:"), "default 空间保持原 frontmatter 不含 space: {md_def}");
    }

    #[test]
    fn session_filename_sid_prevents_zcode_cross_space_collision() {
        assert_eq!(session_filename_sid("short12"), "short12");
        assert_eq!(session_filename_sid("exact12chars"), "exact12chars");
        assert_eq!(session_filename_sid("20261208115022"), "202612081150");
        let sid_def = "model-io-sess_00000000-0000-4000-8000-000000000001";
        let sid_ws = "model-io-sess_00000000-0000-4000-8000-000000000002";
        let fn_def = session_filename_sid(sid_def);
        let fn_ws = session_filename_sid(sid_ws);
        assert!(fn_def.starts_with("model-io-ses-") && fn_ws.starts_with("model-io-ses-"));
        assert_ne!(fn_def, fn_ws, "同前缀 UUID 会话必须区分文件名");
        assert_eq!(fn_def, session_filename_sid(sid_def), "同一 session_id 保持确定性");

        let g = StHomeGuard::new("nocollide");
        Connection::open(g.home().join("kernel.db")).unwrap().execute_batch(
            "CREATE TABLE chunks(
               id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT,
               occurred_start TEXT, occurred_end TEXT, text TEXT, vector BLOB, vector_i8 BLOB,
               origin TEXT NOT NULL DEFAULT 'python', alias_tokens TEXT NOT NULL DEFAULT '',
               space_id TEXT NOT NULL DEFAULT 'default');
             CREATE TABLE ingest_anomalies(
               id INTEGER PRIMARY KEY AUTOINCREMENT, time TEXT, source TEXT, path TEXT,
               reason TEXT, stage TEXT, resolved_at TEXT NOT NULL DEFAULT '');").unwrap();
        let fake_embed = |texts: &[String]| -> Vec<Vec<f32>> {
            texts.iter().map(|_| vec![0.25, 0.5]).collect() };
        let m_def = vec![
            serde_json::json!({"role": "user", "content": "默认空间会话消息正文甲"}),
            serde_json::json!({"role": "assistant", "content": "默认空间会话回复正文乙"}),
        ];
        let m_ws = vec![
            serde_json::json!({"role": "user", "content": "工作空间会话消息正文丙"}),
            serde_json::json!({"role": "assistant", "content": "工作空间会话回复正文丁"}),
        ];
        let (f1, n1) = ingest_session_core("zcode", sid_def, &serde_json::json!({"session_id": sid_def}),
            &m_def, "default", fake_embed).unwrap();
        let (f2, n2) = ingest_session_core("zcode", sid_ws, &serde_json::json!({"session_id": sid_ws}),
            &m_ws, "sp_demo0001", fake_embed).unwrap();
        assert!(n1 > 0 && n2 > 0);
        assert_ne!(f1, f2, "不同空间同日 zcode 会话必须落不同文件名");
        let inbox = crate::queue::corpus_inbox_dir();
        assert!(inbox.join(&f1).exists() && inbox.join(&f2).exists(), "两份会话原件互不覆盖");
        let conn = Connection::open(g.home().join("kernel.db")).unwrap();
        let cross: i64 = conn.query_row(
            "SELECT COUNT(*) FROM (SELECT file FROM chunks WHERE type='session' GROUP BY file \
             HAVING COUNT(DISTINCT space_id) > 1)", [], |r| r.get(0)).unwrap();
        assert_eq!(cross, 0, "库内不得出现同一文件跨越多个空间的分裂块");
    }

    #[test]
    fn phase2b_cross_day_continuation_anchors_original_file_atomically() {
        let g = StHomeGuard::new("phase2b_cross_day");
        let conn = Connection::open(g.home().join("kernel.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE chunks(
               id INTEGER PRIMARY KEY AUTOINCREMENT, file TEXT, section TEXT, type TEXT, date TEXT,
               occurred_start TEXT, occurred_end TEXT, text TEXT, vector BLOB, vector_i8 BLOB,
               origin TEXT NOT NULL DEFAULT 'python', alias_tokens TEXT NOT NULL DEFAULT '',
               space_id TEXT NOT NULL DEFAULT 'default');
             CREATE TABLE ingest_anomalies(
               id INTEGER PRIMARY KEY AUTOINCREMENT, time TEXT, source TEXT, path TEXT,
               reason TEXT, stage TEXT, resolved_at TEXT NOT NULL DEFAULT '');",
        )
        .unwrap();
        drop(conn);
        let fake_embed = |texts: &[String]| -> Vec<Vec<f32>> {
            texts.iter().map(|_| vec![0.25, 0.5]).collect()
        };

        let sid = "sess_cross_day_001";
        let m1 = vec![
            serde_json::json!({"role": "user", "content": "第一天提问：搭建跨天原子锚定架构"}),
            serde_json::json!({"role": "assistant", "content": "第一天回复：使用 session_date 与已有分片锚定。"}),
        ];
        let (f_day1, n1) = ingest_session_core(
            "zcode",
            sid,
            &serde_json::json!({"session_id": sid, "session_date": "2026-12-10", "cwd": "/repo/should_not_leak"}),
            &m1,
            "default",
            fake_embed,
        )
        .unwrap();
        assert!(n1 > 0);
        assert!(f_day1.starts_with("2026-12-10-session-zcode-"), "{f_day1}");

        // 模拟跨天后无 session_date 续写同一 sid（即使当日已是另一天，仍必须命中 原文件）
        let m2 = vec![
            serde_json::json!({"role": "user", "content": "第一天提问：搭建跨天原子锚定架构"}),
            serde_json::json!({"role": "assistant", "content": "第一天回复：使用 session_date 与已有分片锚定。"}),
            serde_json::json!({"role": "user", "content": "第二天继续追加第三轮消息，验证零分裂覆盖"}),
        ];
        let (f_day2, n2) = ingest_session_core(
            "zcode",
            sid,
            &serde_json::json!({"session_id": sid, "cwd": "/repo/should_not_leak"}),
            &m2,
            "default",
            fake_embed,
        )
        .unwrap();
        assert!(n2 > 0);
        assert_eq!(f_day1, f_day2, "跨天续写必须原地覆盖原文件名: {f_day1} vs {f_day2}");

        let inbox = crate::queue::corpus_inbox_dir();
        let md_files: Vec<_> = std::fs::read_dir(&inbox)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(md_files, vec![f_day1.clone()], "inbox 不得残余多日重复或 .tmp 临时文件: {md_files:?}");

        let disk_text = std::fs::read_to_string(inbox.join(&f_day1)).unwrap();
        assert!(disk_text.contains("date: 2026-12-10\n"));
        assert!(!disk_text.contains("space:"), "default 空间 frontmatter 不得多余写 space");
        assert!(!disk_text.contains("cwd:"), "SESSION-ROUTE T4: frontmatter 绝不得写 cwd");
        assert!(disk_text.contains("第二天继续追加第三轮消息"));

        let conn = Connection::open(g.home().join("kernel.db")).unwrap();
        let distinct_files: i64 = conn
            .query_row("SELECT COUNT(DISTINCT file) FROM chunks WHERE type='session'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(distinct_files, 1, "chunks 表不得遗留旧日孤儿文件块");
    }

    #[test]
    fn phase2b_sync_from_inbox_long_sid_and_daily_cap_and_non_default() {
        assert!(crate::session_index::is_valid_ymd("2026-12-15"));
        assert!(!crate::session_index::is_valid_ymd("2026-+5-+1"));
        assert!(!crate::session_index::is_valid_ymd("2026-00-10"));

        let g = StHomeGuard::new("phase2b_sync_long_sid");
        let inbox = crate::queue::corpus_inbox_dir();
        std::fs::create_dir_all(&inbox).unwrap();

        let long_sid = "model-io-sess_long_crossday_999999";
        let long_sid_p2 = format!("{long_sid}-p2");
        let sid1 = session_filename_sid(long_sid);
        let sid2 = session_filename_sid(&long_sid_p2);

        let f_def = format!("2026-12-10-session-zcode-{sid1}.md");
        let f_p2 = format!("2026-12-10-session-zcode-{sid2}.md");
        let f_sp = format!("2026-12-09-session-codex-{sid1}.md");
        std::fs::write(
            inbox.join(&f_def),
            format!("---\nsource: session_zcode\ntype: session\ndate: 2026-12-10\nconfidential: internal\norigin: \"zcode:{sid1}\"\n---\n\n# zcode 会话 {sid1}\n\n## 👤 user\n第一天长 ID 问题甲\n"),
        ).unwrap();
        std::fs::write(
            inbox.join(&f_p2),
            format!("---\nsource: session_zcode\ntype: session\ndate: 2026-12-10\nconfidential: internal\norigin: \"zcode:{sid2}\"\n---\n\n# zcode 会话 {sid2}\n\n## 👤 user\n第一天分片 p2 问题乙\n"),
        ).unwrap();
        std::fs::write(
            inbox.join(&f_sp),
            format!("---\nsource: session_codex\ntype: session\ndate: 2026-12-09\nspace: sp_demo0001\nconfidential: internal\norigin: \"codex:{sid1}\"\n---\n\n# codex 会话 {sid1}\n\n## 👤 user\n工作空间旧日问题丙\n"),
        ).unwrap();

        {
            let mut conn = Connection::open(g.home().join("kernel.db")).unwrap();
            conn.execute_batch(
                "CREATE TABLE chunks(
                   id INTEGER PRIMARY KEY AUTOINCREMENT, file TEXT, section TEXT, type TEXT, date TEXT,
                   occurred_start TEXT, occurred_end TEXT, text TEXT, vector BLOB, vector_i8 BLOB,
                   origin TEXT NOT NULL DEFAULT 'python', alias_tokens TEXT NOT NULL DEFAULT '',
                   space_id TEXT NOT NULL DEFAULT 'default');
                 CREATE TABLE ingest_anomalies(
                   id INTEGER PRIMARY KEY AUTOINCREMENT, time TEXT, source TEXT, path TEXT,
                   reason TEXT, stage TEXT, resolved_at TEXT NOT NULL DEFAULT '');",
            ).unwrap();
            crate::session_index::sync_session_index_from_inbox(&mut conn, &inbox, true).unwrap();
        }

        let fake_embed = |texts: &[String]| -> Vec<Vec<f32>> {
            texts.iter().map(|_| vec![0.25, 0.5]).collect()
        };
        let msgs = vec![serde_json::json!({"role": "user", "content": "跨日从盘同步索引续写消息正文"})];

        // 从盘同步的长 sid（主片 + -p2 + 非 default 空间）均须命中原日期文件名
        let (out_def, n_def) = ingest_session_core(
            "zcode", long_sid, &serde_json::json!({"session_id": long_sid, "cwd": "/repo/leak"}), &msgs, "default", fake_embed,
        ).unwrap();
        assert!(n_def > 0);
        assert_eq!(out_def, f_def, "sync_from_inbox 建索引后的长 sid 必须原地覆写旧日文件");
        let txt_def = std::fs::read_to_string(inbox.join(&f_def)).unwrap();
        assert!(txt_def.contains("date: 2026-12-10\n"));
        assert!(!txt_def.contains("space:") && !txt_def.contains("cwd:"));

        let (out_p2, n_p2) = ingest_session_core(
            "zcode", &long_sid_p2, &serde_json::json!({"session_id": long_sid_p2}), &msgs, "default", fake_embed,
        ).unwrap();
        assert!(n_p2 > 0);
        assert_eq!(out_p2, f_p2, "-p2 分片必须命中 -p2 旧日文件");

        let (out_sp, n_sp) = ingest_session_core(
            "codex", long_sid, &serde_json::json!({"session_id": long_sid}), &msgs, "sp_demo0001", fake_embed,
        ).unwrap();
        assert!(n_sp > 0);
        assert_eq!(out_sp, f_sp, "非 default 空间须命中本空间旧日文件");
        let txt_sp = std::fs::read_to_string(inbox.join(&f_sp)).unwrap();
        assert!(txt_sp.contains("space: sp_demo0001\n") && txt_sp.contains("date: 2026-12-09\n"));

        // 每日上限必须按 today 计账（而非历史 ），当 zcode 今日累计达到上限后必须触发 cap_skip
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        std::fs::write(
            g.home().join("config.json"),
            serde_json::json!({"session_import": {"daily_cap_chunks": (n_def + n_p2) as u64}}).to_string(),
        ).unwrap();
        let cap_conn = Connection::open(g.home().join("kernel.db")).unwrap();
        assert_eq!(session_import_daily_count(&cap_conn, &today, "zcode"), (n_def + n_p2) as i64);
        drop(cap_conn);
        let (_, n_capped) = ingest_session_core(
            "zcode", "sess_after_cap", &serde_json::json!({"session_id": "sess_after_cap"}), &msgs, "default", fake_embed,
        ).unwrap();
        assert_eq!(n_capped, 0, "今日额度已满时新增会话必须被 daily_cap 拦截");
    }
}

// ════ ：ST_PAUSE_SESSION_AUTOIMPORT 开关回归测试 ════
// 注入点=session_autoimport_api 入口（自动链唯一收口，理由见该函数 F5 注）。
// 纪律同 i4 模块：ST_HOME_TEST_LOCK 全程锁（env 是进程全局——置位/还原必须同锁窗
// 内完成，Drop 守卫兜底防中途 panic 泄漏开关污染并行测试）+ 临时 ST_HOME + 假 HOME
// 钉定（红线：测试不碰生产会话目录）。可判两态：夹具植入 ≥3 条消息的合法 rollout
// 开关失效时请求会穿过扫描/解析到达「模型未安装」（钉定环境无 gguf）；开关生效
// 时在入口即被拦（paused 响应 + inbox 零落盘），三态互斥可断言。
#[cfg(test)]
mod f5_pause_switch_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 开关环境守卫：置位 + Drop 还原进值（进程全局 env 的 panic 安全还原）
    struct PauseSwitch(Option<String>);
    impl PauseSwitch {
        fn set() -> Self {
            let old = std::env::var("ST_PAUSE_SESSION_AUTOIMPORT").ok();
            std::env::set_var("ST_PAUSE_SESSION_AUTOIMPORT", "1");
            PauseSwitch(old)
        }
    }
    impl Drop for PauseSwitch {
        fn drop(&mut self) {
            match &self.0 {
                Some(v) => std::env::set_var("ST_PAUSE_SESSION_AUTOIMPORT", v),
                None => std::env::remove_var("ST_PAUSE_SESSION_AUTOIMPORT"),
            }
        }
    }

    /// HOME 钉定守卫（i4 模块 HomePin 同款，模块私有不可跨引）：autoimport 扫 $HOME
    /// 会话目录——钉临时空壳 HOME 防误扫真实宿主会话（红线：测试不碰生产数据）
    struct HomePin(String);
    impl HomePin {
        fn pin(home: &std::path::Path) -> Self {
            let old = std::env::var("HOME").unwrap_or_default();
            std::env::set_var("HOME", home.to_str().unwrap_or("/nonexistent"));
            HomePin(old)
        }
    }
    impl Drop for HomePin {
        fn drop(&mut self) { std::env::set_var("HOME", &self.0); }
    }

    /// 夹具：钉 ST_HOME=<root>/home + kernel.db 最小 schema + 假 HOME 植入 2 行
    /// zcode model-io rollout（解析出 4 条消息 ≥3 阈值，穿得过分块/嵌入段）。
    /// 返回（假 HOME 根, inbox 目录）——inbox 供「跳过=零落盘」计数断言。
    fn fx(tag: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("st_f5pause_{tag}_{}", &uuid_v4()[..8]));
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("ST_HOME", home.to_str().unwrap());
        Connection::open(home.join("kernel.db")).unwrap().execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;
             CREATE TABLE chunks(
               id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT,
               occurred_start TEXT, occurred_end TEXT, text TEXT, vector BLOB, vector_i8 BLOB,
               origin TEXT NOT NULL DEFAULT 'python', alias_tokens TEXT NOT NULL DEFAULT '',
               space_id TEXT NOT NULL DEFAULT 'default');
             CREATE TABLE ingest_anomalies(
               id INTEGER PRIMARY KEY AUTOINCREMENT, time TEXT, source TEXT, path TEXT,
               reason TEXT, stage TEXT, resolved_at TEXT NOT NULL DEFAULT '');").unwrap();
        let fakehome = dir.join("fakehome");
        let rollout = fakehome.join(".zcode/cli/rollout");
        std::fs::create_dir_all(&rollout).unwrap();
        std::fs::write(rollout.join("f5-sess.jsonl"), concat!(
            r#"{"request":{"messagesKind":"full","messages":[{"role":"user","content":"F5 静默窗第一段用户提问内容足够长"}]},"response":{"text":"F5 第一段助手答复内容也足够长"}}"#, "\n",
            r#"{"request":{"messagesKind":"full","messages":[{"role":"user","content":"F5 静默窗第二段用户提问内容足够长"}]},"response":{"text":"F5 第二段助手答复内容也足够长"}}"#, "\n")).unwrap();
        let inbox = std::path::PathBuf::from(crate::conn::data_root()).parent()
            .map(|p| p.join("corpus/inbox")).unwrap();
        (fakehome, inbox)
    }

    fn inbox_count(inbox: &std::path::Path) -> usize {
        std::fs::read_dir(inbox).map(|rd| rd.flatten().count()).unwrap_or(0)
    }

    /// 红绿主锚：①未置位 → 自动导入照常走全程（到「模型未安装」，且会话 md 落 inbox
    /// 证明扫描/解析/装配链原样）；②置位 → 入口即拦（paused 响应 + inbox 零新增）；
    /// ③置位状态下手动导入两通道（session_import_api=st-cli sessions import 同端点、
    /// session_upload_api=upload_session MCP 同端点）均**不受开关影响**照常进编排
    ///（同样到「模型未安装」，非 paused 拦截）。
    #[tokio::test]
    async fn f5_pause_switch_gates_autoimport_only() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (fakehome, inbox) = fx("main");
        let _hp = HomePin::pin(&fakehome);

        // ── ① 未置位：自动链照常（红=开关不存在时的现状行为）──
        // F3 重构后模型 ensure 前置（先于 inbox 落盘）——钉定环境无 gguf 时链路首错
        // =「模型未安装」，该错误本身即证请求穿过扫描/解析/装配段（paused 拦截到不了这里）
        let axum::Json(r1) = session_autoimport_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(), q_tool_f5("zcode")).await;
        assert_eq!(r1["paused"], serde_json::Value::Null, "未置位不得带 paused 标记: {r1}");
        assert!(r1["error"].as_str().unwrap_or_default().contains("模型"),
            "未置位须穿过扫描/解析/装配到模型检查（编排零变化）: {r1}");

        // ── ② 置位：自动导入入口即拦，跳过本轮（零扫描零落盘）──
        let _sw = PauseSwitch::set();
        let before = inbox_count(&inbox);
        let axum::Json(r2) = session_autoimport_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(), q_tool_f5("zcode")).await;
        assert_eq!(r2["ok"], serde_json::json!(false), "置位须 ok:false: {r2}");
        assert_eq!(r2["paused"], serde_json::json!(true), "置位须带 paused 标记: {r2}");
        assert!(r2["error"].as_str().unwrap_or_default().contains("静默窗"),
            "置位文案须明示静默窗语义: {r2}");
        assert_ne!(r2["error"].as_str().unwrap_or_default(),
            r1["error"].as_str().unwrap_or_default(), "两态错误须可区分: r1={r1} r2={r2}");
        assert_eq!(inbox_count(&inbox), before, "置位：跳过本轮自动导入，inbox 零落盘");

        // ── ③ 手动导入不受开关影响（开关仍置位）──
        // st-cli sessions import 同端点：数据根内合法文件 + 3 条消息 → 穿过路径闸/
        // 解析/空间闸到模型检查（错误=模型缺失，非 paused 拦截）
        let sess = std::path::PathBuf::from(crate::conn::data_root()).join("f5manual");
        std::fs::create_dir_all(&sess).unwrap();
        let f = sess.join("manual.jsonl");
        std::fs::write(&f, concat!(
            r#"{"role":"user","content":"手动导入第一条消息内容超过十个字"}"#, "\n",
            r#"{"role":"assistant","content":"手动导入第二条回复内容超过十个字"}"#, "\n",
            r#"{"role":"user","content":"手动导入第三条消息内容超过十个字"}"#, "\n")).unwrap();
        let body = serde_json::json!({"file": f.to_str().unwrap(), "tool": "custom"});
        let axum::Json(r3) = session_import_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(), axum::Json(body)).await;
        assert_ne!(r3["paused"], serde_json::json!(true), "手动 import 不得被开关拦: {r3}");
        assert!(r3["error"].as_str().unwrap_or_default().contains("模型"),
            "开关置位下手动 import 照常进编排（到模型检查）: {r3}");
        // upload_session MCP 同端点（远端 Stop 钩子回流通道）：≥3 条 → 同样不受影响
        let up = serde_json::json!({"tool": "zcode", "messages": [
            {"role": "user", "content": "上传第一条消息内容超过十个字"},
            {"role": "assistant", "content": "上传第二条回复内容超过十个字"},
            {"role": "user", "content": "上传第三条消息内容超过十个字"}]});
        let axum::Json(r4) = session_upload_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(), axum::Json(up)).await;
        assert_ne!(r4["paused"], serde_json::json!(true), "手动 upload 不得被开关拦: {r4}");
        assert!(r4["error"].as_str().unwrap_or_default().contains("模型"),
            "开关置位下 upload_session 照常进编排（到模型检查）: {r4}");
    }

    /// q_tool 的模块内复刻（i4 模块私有，不跨模块引用）
    fn q_tool_f5(tool: &str) -> axum::extract::Query<std::collections::HashMap<String, String>> {
        let mut m = std::collections::HashMap::new();
        m.insert("tool".to_string(), tool.to_string());
        axum::extract::Query(m)
    }
}

// ════ 审计修复单测（lib 侧）：ingest_with_stat 统计/Err/缺省目录收口 +
// ingest_api 遮蔽版真实回报 + queue_add_insert 降级 ═══
// 夹具纪律同 t156/r3（api_native）：ST_HOME_TEST_LOCK 全程锁 + ST_HOME 钉临时目录。
// ST_HOME 钉定下 gguf 必缺失 → 成功路径（Embedder 装载）不可达，测 Err 面 + 收口
// 归因（错误文案区分「目录不存在」与「模型缺失」即证目录已解析到 corpus/inbox）。
#[cfg(test)]
pub(crate) mod r3_ingest_api_tests {
    use super::*;

    fn fx() -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let lock = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_r3l_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        (lock, dir)
    }

    /// 目录不存在 → Err（不再 stdout 假成功后静默返回）
    #[test]
    fn r3_ingest_missing_dir_returns_err() {
        let (_g, _dir) = fx();
        let e = ingest("r3-绝不存在的目录".into()).unwrap_err();
        assert!(e.contains("目录不存在"), "Err 须明示目录不存在: {e}");
    }

    /// 缺省目录收口："inbox" 哨兵解析到 corpus_inbox_dir（ST_HOME 兄弟 corpus/inbox）
    /// 钉定环境无 gguf，目录已建则错误应为「模型缺失」而非「目录不存在」，
    /// 证明不再按进程 CWD 解析。ST_HOME 钉 <dir>/home（h4 夹具同款）：corpus 兄弟
    /// 落在本测试专属目录内，不受并行邻居/共享 temp 根历史残留的 corpus/ 干扰。
    #[test]
    fn r3_ingest_default_dir_collapses_to_corpus_inbox() {
        // 全程持锁（fx 其余测试同款）：ingest_with_stat 解析 corpus_inbox_dir 走
        // data_root→ST_HOME，中途被并行邻居重钉会串台
        let _g = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_r3c_{}", &uuid_v4()[..8]));
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("ST_HOME", home.to_str().unwrap());
        let e = ingest("inbox".into()).unwrap_err();
        assert!(e.contains("目录不存在"), "corpus/inbox 未建时哨兵仍报目录不存在: {e}");
        assert!(e.contains(dir.to_string_lossy().as_ref()),
            "错误应指向收口后的 corpus/inbox 路径（非 CWD）: {e}");
        std::fs::create_dir_all(dir.join("corpus/inbox")).unwrap();
        let e2 = ingest("inbox".into()).unwrap_err();
        assert!(e2.contains("模型"), "目录命中后进入模型守卫（证明收口生效）: {e2}");
        assert!(!e2.contains("目录不存在"), "{e2}");
    }

    /// 兼容壳：ingest 返回 （bootstrap/api_mem 旧调用点编译与行为等价的锚）
    #[test]
    fn r3_ingest_compat_shell_returns_unit() {
        let unit = ingest("r3-绝不存在的目录".into());
        let _ = unit;
    }

    /// /api/ingest 遮蔽版：目录不存在 → ok:false + error（旧实现无条件 ok:true）
    #[tokio::test]
    async fn r3_ingest_api_missing_dir_ok_false() {
        // api_mem 侧被遮蔽的死副本已删（原此处人工 `let _`
        // 引用专为压其 test 构建 dead 告警，存在理由消失随之移除；本测试断言对象
        // 为 lib 根遮蔽版不变）。
        let (_g, _dir) = fx();
        let v = ingest_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            axum::Json(serde_json::json!({"dir": "r3-绝不存在的目录"}))).await.0;
        assert_eq!(v["ok"], serde_json::json!(false), "假成功修复: {v}");
        assert!(v["error"].as_str().unwrap_or("").contains("目录不存在"), "{v}");
        assert!(v.get("files").is_none(), "失败不带统计字段: {v}");
    }

    /// /api/ingest 目录闸：绝对路径须落数据根子树（api_mem 原实现语义保持）
    #[tokio::test]
    async fn r3_ingest_api_absolute_outside_root_rejected() {
        let (_g, _dir) = fx();
        // #5：/etc 是 Unix 形态绝对路径——Windows 上既非本机合法绝对形态
        // （实际环境死于 canonicalize「路径不可达: os error 2」，断言不到目录闸文案）。
        // 夹具改 temp_dir 构造真实存在、必在数据根（fx 钉定的 ST_HOME 专属目录）之外
        // 的绝对路径，两平台同语义直达闸分支。
        let outside = std::env::temp_dir().join(format!("st_r3gate_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&outside).unwrap();
        let v = ingest_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            axum::Json(serde_json::json!(
            {"dir": outside.to_string_lossy()}))).await.0;
        assert_eq!(v["ok"], serde_json::json!(false), "{v}");
        assert!(v["error"].as_str().unwrap_or("").contains("数据目录"), "目录闸保持: {v}");
        let _ = std::fs::remove_dir_all(&outside);
    }

    /// queue_add_insert：jobs 表在 → Ok(jid)；表缺失 → Err（旧 unwrap panic 断连）
    #[test]
    fn r3_queue_add_insert_degrades_on_failure() {
        let ok_db = Connection::open_in_memory().unwrap();
        ok_db.execute_batch("CREATE TABLE jobs(id INTEGER PRIMARY KEY AUTOINCREMENT, \
            kind TEXT, label TEXT, argv TEXT, created_at TEXT)").unwrap();
        let jid = queue_add_insert(&ok_db, "ingest", "语料摄取", "[\"ingest\"]").unwrap();
        assert!(jid >= 1, "成功返自增 jid: {jid}");
        let (kind, argv): (String, String) = ok_db.query_row(
            "SELECT kind,argv FROM jobs WHERE id=?", [jid], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((kind.as_str(), argv.as_str()), ("ingest", "[\"ingest\"]"));

        let bad_db = Connection::open_in_memory().unwrap(); // 无 jobs 表
        let e = queue_add_insert(&bad_db, "ingest", "语料摄取", "[\"ingest\"]").unwrap_err();
        assert!(e.contains("任务入队失败"), "写入失败须译可读错误（不 panic）: {e}");
    }

    /// 静态检查（ 防回退检查）：/api/ingest 路由须绑定本文件遮蔽版 ingest_api
    ///（本地项优先于 api_mem glob 导入），且遮蔽版消费 ingest_with_stat 统计。
    #[test]
    fn r3_ingest_api_shadow_wired() {
        let src = include_str!("lib.rs");
        assert!(src.contains(".route(\"/api/ingest\", post(ingest_api))"),
            "路由表须挂 /api/ingest");
        assert!(src.contains("pub(crate) async fn ingest_api"),
            "遮蔽版 handler 定义在 lib 根（本地项压过 api_mem glob）");
        assert!(src.contains("spawn_blocking(move || ingest(dir))"),
            "遮蔽版须消费统计版实现");
    }
}

// ═══ （兼容行为）：session_import 路径闸两态可区分 ═══
// 原「文件不存在」与「目录外」两态混同：canonicalize 对缺失文件必失败，统一报
// 「路径不可达」，handler 的 file-not-found 分支排在 canonicalize 之后永不可达。
// 核心抽 session_import_path_gate（queue_add_insert 抽核先例），两态各得其所。
#[cfg(test)]
mod s4_session_import_gate_tests {
    use super::*;

    fn fx() -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let lock = crate::rules_api::ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_s4imp_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        (lock, dir)
    }

    /// 路径不存在 → 「文件不存在: {path}」（原混同为「路径不可达」）
    #[test]
    fn s4_missing_file_reports_not_exist_with_path() {
        let (_g, dir) = fx();
        let miss = dir.join("gone.jsonl");
        let e = session_import_path_gate(miss.to_str().unwrap()).unwrap_err();
        assert!(e.starts_with("文件不存在"), "两态可区分: {e}");
        assert!(e.contains("gone.jsonl"), "文案带原始路径可定位: {e}");
    }

    /// 存在但在数据根之外 → 固定文案「路径在数据根之外被拒」（原报闸函数细节文案）
    #[test]
    fn s4_outside_root_reports_fixed_reject_message() {
        let (_g, _dir) = fx();
        // 文件放 temp 根（ST_HOME 钉的临时 home 之外）——确保落在数据根子树外
        let outside = std::env::temp_dir().join(format!("st_s4out_{}.txt", &uuid_v4()[..8]));
        std::fs::write(&outside, b"x").unwrap();
        let e = session_import_path_gate(outside.to_str().unwrap()).unwrap_err();
        assert_eq!(e, "路径在数据根之外被拒", "固定文案（消费方可 grep/可断言）: {e}");
        let _ = std::fs::remove_file(&outside);
    }

    /// 数据根内存在文件 → 放行（闸行为不回归）
    #[test]
    fn s4_inside_root_passes() {
        let (_g, _dir) = fx();
        let inside = data_file("s4-inside.jsonl");
        std::fs::create_dir_all(std::path::Path::new(&inside).parent().unwrap()).unwrap();
        std::fs::write(&inside, b"x").unwrap();
        assert!(session_import_path_gate(&inside).is_ok(), "根内存在文件须放行");
    }
}

// ═══ ：lib.rs 侧迁移 handler 的形状锚 + 包裹锚 ═══
// 本文件三 handler 原为 serve 内嵌（无法直测），按 「迁出」先例迁出为
// 模块级 + spawn_blocking 迁移后可直测。迁出前本模块编译红（函数不可达=迁移缺口观测表明），
// 迁出迁移后须全绿（api_native.rs x1_spawn_blocking_tests 同款双锚纪律）。
#[cfg(test)]
mod x1_lib_spawn_blocking_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 异步并发约束：持锁全程 + Drop 清临时目录（票 H 改粘性口径：ST_KERNEL_DB 照摘、
    /// ST_HOME 不摘——摘了开「未钉窗口」毒化并行，见 Drop 注）
    struct X1Env {
        _g: std::sync::MutexGuard<'static, ()>,
        dir: std::path::PathBuf,
    }
    impl Drop for X1Env {
        fn drop(&mut self) {
            // ST_KERNEL_DB 须摘（坏路径是毒值）；ST_HOME 保持钉定（粘性）——Drop 内摘
            // ST_HOME 开「未钉窗口」，并行无锁测试撞 G6 守卫 panic（X2 教训，rules_api
            // t3 观测表明）；下一夹具自会重钉
            std::env::remove_var("ST_KERNEL_DB");
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
    fn fx(tag: &str) -> X1Env {
        let g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_x1l_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        X1Env { _g: g, dir }
    }
    fn mem_at(e: &X1Env) -> Connection {
        Connection::open(e.dir.join("memory.db")).unwrap()
    }
    fn qmap(pairs: &[(&str, &str)]) -> std::collections::HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    /// recall_evidence：模型守卫分支形状（无 gguf 环境走守卫，不触模型）
    /// 返回类型 Json→Response（承载 503），本测改经 to_bytes
    /// 取体+断状态码（S4 graph_search 同款适配）；error 体逐字锚不变
    #[tokio::test]
    async fn x1_recall_evidence_guard_shape() {
        let _e = fx("re");
        let r = recall_evidence_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            axum::extract::Query(qmap(&[("query", "任意"), ("top_n", "3")]))).await;
        let st = r.status();
        let v: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(st, axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "模型缺失=服务降级态 503（K 票契约）: {v}");
        assert_eq!(v["error"].as_str().unwrap_or(""), crate::MODEL_NOT_INSTALLED, "{v}");
        assert_eq!(v["results"], serde_json::json!([]), "results 兼容形状保留: {v}");
    }

    /// adjudicate_plans：行形状（造 1 条计划，applied_result 解析为对象）
    #[tokio::test]
    async fn x1_adjudicate_plans_shape() {
        let e = fx("adj");
        mem_at(&e).execute_batch(
            "CREATE TABLE adjudication_plans(plan_id TEXT, mem_a TEXT, mem_b TEXT, action TEXT, \
             note TEXT, created_at TEXT, status TEXT, applied_result TEXT);
             INSERT INTO adjudication_plans VALUES('plan-1','ma','mb','keep_newer', \
             '理由','2026-10-01T00:00:00+00:00','applied','{\"rows\":1}');").unwrap();
        // 签名加身份/查询参数（root 形态锚——无身份头+无 space=全库）
        let v = adjudicate_plans_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            axum::extract::Query(std::collections::HashMap::<String, String>::new())).await.0;
        let rows = v.as_array().cloned().unwrap_or_default();
        assert_eq!(rows.len(), 1, "{v}");
        assert_eq!(rows[0]["plan_id"], serde_json::json!("plan-1"), "{v}");
        assert_eq!(rows[0]["status"], serde_json::json!("applied"), "{v}");
        assert_eq!(rows[0]["applied_result"]["rows"], serde_json::json!(1),
            "applied_result 须解析为对象（非裸串）: {v}");
    }

    /// spaces_list：root 全量行形状（六字段；memories_active 子查询真读）
    #[tokio::test]
    async fn x1_spaces_list_shape() {
        let e = fx("spl");
        mem_at(&e).execute_batch(
            "CREATE TABLE spaces(id TEXT PRIMARY KEY, name TEXT, created_at TEXT, \
             sharing TEXT NOT NULL DEFAULT 'strict', archived INTEGER NOT NULL DEFAULT 0);
             INSERT INTO spaces(id,name,created_at) VALUES('default','默认空间','2026-10-01');
             CREATE TABLE memories(id TEXT PRIMARY KEY, space_id TEXT, status TEXT);
             INSERT INTO memories(id,space_id,status) VALUES('m1','default','active'),('m2','default','archived');").unwrap();
        let v = spaces_list_api(axum::http::HeaderMap::new(), axum::http::Uri::default()).await.0;
        let rows = v.as_array().cloned().unwrap_or_default();
        assert_eq!(rows.len(), 1, "{v}");
        let r0 = &rows[0];
        assert_eq!(r0["id"], serde_json::json!("default"), "{r0}");
        assert_eq!(r0["sharing"], serde_json::json!("strict"), "{r0}");
        assert_eq!(r0["archived"], serde_json::json!(0), "{r0}");
        assert_eq!(r0["memories_active"], serde_json::json!(1),
            "active 计数真读（archived 不计）: {r0}");
        for k in ["id", "name", "created_at", "sharing", "archived", "memories_active"] {
            assert!(r0.get(k).is_some(), "空间行缺键 {k}: {r0}");
        }
    }

    /// 包裹锚：三个迁出 handler 函数体内必须含 spawn_blocking（迁移前红，迁移后防回退）
    #[test]
    fn x1_lib_blocking_wrap_anchored() {
        let src = include_str!("lib.rs");
        for fn_name in ["recall_evidence_api", "adjudicate_plans_api", "spaces_list_api"] {
            let seg = src.split(&format!("pub(crate) async fn {fn_name}")).nth(1)
                .unwrap_or_else(|| panic!("{fn_name} 须已按 E1a 先例出壳为模块级"));
            let body = &seg[..seg.find("\n}").unwrap_or(seg.len())];
            assert!(body.contains("spawn_blocking"),
                "{fn_name} 同步 SQLite 段须在 spawn_blocking 内执行（X1 批一迁移不得回退）");
        }
    }

    #[tokio::test]
    async fn u3_recall_evidence_logs_query_log_and_respects_log_false() {
        let e = fx("re_log");
        let gpath = gguf_path();
        std::fs::create_dir_all(std::path::Path::new(&gpath).parent().unwrap()).unwrap();
        std::fs::write(&gpath, b"").unwrap();
        let kc = Connection::open(e.dir.join("kernel.db")).unwrap();
        kc.execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT, vector BLOB, status TEXT DEFAULT 'active');
             CREATE TABLE chunks(file TEXT, text TEXT, type TEXT, date TEXT, space_id TEXT DEFAULT 'default');
             CREATE TABLE query_log(
               id INTEGER PRIMARY KEY AUTOINCREMENT, ts TEXT, query TEXT DEFAULT '',
               user TEXT DEFAULT '', top1_file TEXT DEFAULT '', top1_type TEXT DEFAULT '',
               top_ids TEXT DEFAULT '', kind TEXT DEFAULT '', query_id TEXT DEFAULT '');").unwrap();
        kc.execute(
            "INSERT INTO memories(id,title,content,vector,status) VALUES('mem_re1','证据标题甲','内容',X'','active')",
            []).unwrap();
        drop(kc);

        let r1 = recall_evidence_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            axum::extract::Query(qmap(&[("query", "证据标题甲"), ("scope_caller", "mcp:root")]))).await;
        assert_eq!(r1.status(), axum::http::StatusCode::OK);
        let r2 = recall_evidence_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            axum::extract::Query(qmap(&[("query", "跳过日志"), ("log", "false")]))).await;
        assert_eq!(r2.status(), axum::http::StatusCode::OK);

        let mut rows: Vec<(String, String, String, String)> = vec![];
        for _ in 0..200 {
            let c = Connection::open(e.dir.join("kernel.db")).unwrap();
            rows = c.prepare("SELECT kind, user, query, top_ids FROM query_log ORDER BY id")
                .and_then(|mut st| st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                    .map(|it| it.filter_map(Result::ok).collect()))
                .unwrap_or_default();
            if !rows.is_empty() { break; }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        std::thread::sleep(std::time::Duration::from_millis(60));
        let c = Connection::open(e.dir.join("kernel.db")).unwrap();
        rows = c.prepare("SELECT kind, user, query, top_ids FROM query_log ORDER BY id")
            .and_then(|mut st| st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .map(|it| it.filter_map(Result::ok).collect()))
            .unwrap_or_default();
        assert_eq!(rows.len(), 1, "log=false 不应落库: {rows:?}");
        assert_eq!(rows[0].0, "recall_evidence");
        assert_eq!(rows[0].1, "mcp:root");
        assert_eq!(rows[0].2, "证据标题甲");
        assert!(rows[0].3.contains("mem_re1"), "top_ids 须记入命中记忆: {:?}", rows[0].3);
    }
}

// ═══ 面3：queue_add / ingest_corpus 身份定性拒 ═══
// 定性（autoimport 先例文案口径）：全局队列运维（jobs 表实例级无空间归属）与内核
// 机路径摄取（corpus/inbox 宿主文件系统批量入库）均属 root 运维域——身份 key
//（viewer/editor）一律定性拒；/mcp 面由两工具移入 SPACE_UNSUPPORTED_TOOLS 拒，
// handler 守卫覆盖身份 key 直连纵深（/api/queue/add 与 /api/ingest 均不在
// identity_api_allowed POST 白名单，守卫为纵深防御）。root/本机保持原有行为。
#[cfg(test)]
mod w_queue_ingest_scope_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 钉 ST_HOME + kernel.db（jobs 表由 queue_conn 自建，此处预建省依赖）+ 身份 key
    fn fx(tag: &str) -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_wq_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        Connection::open(dir.join("kernel.db")).unwrap().execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;
             CREATE TABLE IF NOT EXISTS jobs(id INTEGER PRIMARY KEY AUTOINCREMENT,
               kind TEXT,label TEXT,argv TEXT,status TEXT DEFAULT 'queued',progress TEXT,
               pid INTEGER,exit_code INTEGER,created_at TEXT,started_at TEXT,finished_at TEXT,
               log TEXT DEFAULT '',retry_of INTEGER,attempt INTEGER NOT NULL DEFAULT 1,
               max_attempts INTEGER NOT NULL DEFAULT 1,next_attempt_at TEXT NOT NULL DEFAULT '');").unwrap();
        std::fs::write(dir.join("remote_access.json"),
            r#"{"enabled":true,"users":{"ed1":{"key":"k_wq_ed","role":"editor","spaces":["alpha"],"enabled":true}}}"#
        ).unwrap();
        (lock, dir)
    }

    fn id_headers() -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", axum::http::HeaderValue::from_static("k_wq_ed"));
        h
    }

    /// 回归测试（红=现状身份入队成功拿 jid）：身份 key 入队 → 拒（可读文案+运维域
    /// 指引），jobs 表零写入
    #[tokio::test]
    async fn w3_queue_add_identity_denied_root_enqueues() {
        let (_g, dir) = fx("qdeny");
        let axum::Json(r) = queue_add_api(id_headers(), axum::http::Uri::default(),
            axum::Json(serde_json::json!({"kind": "review_detect"}))).await;
        assert!(r["error"].as_str().unwrap_or_default().contains("身份"),
            "身份入队须拒（全局队列运维属 root 运维域）: {r}");
        let n: i64 = Connection::open(dir.join("kernel.db")).unwrap()
            .query_row("SELECT COUNT(*) FROM jobs WHERE kind='review_detect'", [], |x| x.get(0)).unwrap();
        assert_eq!(n, 0, "拒收不得入队");
        // root 对照（零变化锚）：无身份头照常入队拿 jid
        let axum::Json(r2) = queue_add_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            axum::Json(serde_json::json!({"kind": "review_detect"}))).await;
        assert!(r2.get("id").is_some(), "root 入队零变化（返 jid）: {r2}");
        assert!(r2["error"].is_null(), "root 不得被新守卫拦: {r2}");
    }

    /// 迭代：entities_rebuild --report 白名单（root 入队）——
    /// 报告 token 落库；无 args 零变化锚；白名单外 token/不支持 args 的 kind 照旧拒
    #[tokio::test]
    async fn w3_queue_add_entities_rebuild_report_whitelist() {
        let (_g, dir) = fx("qreport");
        // root + entities_rebuild --report → 入队拿 jid，argv 落库带报告 token
        let axum::Json(r) = queue_add_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            axum::Json(serde_json::json!({"kind": "entities_rebuild", "args": ["--report"]}))).await;
        assert!(r.get("id").is_some(), "--report 白名单入队: {r}");
        let argv: String = Connection::open(dir.join("kernel.db")).unwrap()
            .query_row("SELECT argv FROM jobs WHERE kind='entities_rebuild' ORDER BY id DESC LIMIT 1",
                [], |x| x.get(0)).unwrap();
        assert!(argv.contains("--report"), "报告 token 落库: {argv}");
        // 无 args 照旧（全量重建形态零变化锚）
        let axum::Json(r2) = queue_add_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            axum::Json(serde_json::json!({"kind": "entities_rebuild"}))).await;
        assert!(r2.get("id").is_some(), "无 argv 零变化: {r2}");
        // 白名单外 token 对该 kind 非法 → 拒（--backlog 只属 review_auto）
        let axum::Json(r3) = queue_add_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            axum::Json(serde_json::json!({"kind": "entities_rebuild", "args": ["--backlog"]}))).await;
        assert!(r3["error"].as_str().unwrap_or_default().contains("args 仅支持"),
            "白名单外 token 拒: {r3}");
        // 不支持 args 的 kind 携 args → 拒（文案更新锚：三 kind 并列）
        let axum::Json(r4) = queue_add_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            axum::Json(serde_json::json!({"kind": "ingest", "args": ["--report"]}))).await;
        assert!(r4["error"].as_str().unwrap_or_default().contains("entities_rebuild"),
            "不支持 args 的 kind 拒（文案含 entities_rebuild）: {r4}");
    }

    /// 存量清洗chunks_dedup 旗标白名单（root 入队）——--dry-run（缺省
    /// 干跑形态零变化锚）/--execute+--vacuum 落库；白名单外 token（--backlog 只属
    /// review_auto）与不支持 args 的 kind 照旧拒
    #[tokio::test]
    async fn w3_queue_add_chunks_dedup_whitelist() {
        let (_g, dir) = fx("qdedup");
        // 无 args = 缺省干跑（零变化锚：argv 占位 ["chunks_dedup"]，dispatch 侧 execute=false）
        let axum::Json(r) = queue_add_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            axum::Json(serde_json::json!({"kind": "chunks_dedup"}))).await;
        assert!(r.get("id").is_some(), "无 args 缺省干跑入队: {r}");
        // 显式 --dry-run 落库
        let axum::Json(r1) = queue_add_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            axum::Json(serde_json::json!({"kind": "chunks_dedup", "args": ["--dry-run"]}))).await;
        assert!(r1.get("id").is_some(), "--dry-run 白名单入队: {r1}");
        // execute + --vacuum 落库（执行形态）
        let axum::Json(r2) = queue_add_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            axum::Json(serde_json::json!({"kind": "chunks_dedup", "args": ["--execute", "--vacuum"]}))).await;
        assert!(r2.get("id").is_some(), "--execute/--vacuum 白名单入队: {r2}");
        let argv: String = Connection::open(dir.join("kernel.db")).unwrap()
            .query_row("SELECT argv FROM jobs WHERE kind='chunks_dedup' ORDER BY id DESC LIMIT 1",
                [], |x| x.get(0)).unwrap();
        assert!(argv.contains("--execute") && argv.contains("--vacuum"), "执行旗标落库: {argv}");
        // 白名单外 token 对该 kind 非法 → 拒（--backlog 只属 review_auto）
        let axum::Json(r3) = queue_add_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            axum::Json(serde_json::json!({"kind": "chunks_dedup", "args": ["--backlog"]}))).await;
        assert!(r3["error"].as_str().unwrap_or_default().contains("args 仅支持"),
            "白名单外 token 拒: {r3}");
    }

    /// 回归测试（红=现状身份可达目录闸/摄取编排）：身份 key 摄取 → 拒（内核机路径
    /// 摄取属 root 运维域）；root 对照：照常进编排（目录不存在错误即证未被拦）
    #[tokio::test]
    async fn w3_ingest_corpus_identity_denied_root_proceeds() {
        let (_g, _dir) = fx("ingdeny");
        let axum::Json(r) = ingest_api(id_headers(), axum::http::Uri::default(),
            axum::Json(serde_json::json!({"dir": "w3-绝不存在的目录"}))).await;
        assert_eq!(r["ok"], serde_json::json!(false), "{r}");
        assert!(r["error"].as_str().unwrap_or_default().contains("身份"),
            "身份摄取须拒（内核机路径摄取属 root 运维域）: {r}");
        // root 对照（零变化锚）：同请求照常进编排（首错=目录不存在，非身份拒绝）
        let axum::Json(r2) = ingest_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            axum::Json(serde_json::json!({"dir": "w3-绝不存在的目录"}))).await;
        assert_eq!(r2["ok"], serde_json::json!(false), "{r2}");
        assert!(r2["error"].as_str().unwrap_or_default().contains("目录不存在"),
            "root 照常进摄取编排（零变化锚）: {r2}");
    }
}

// ════ M2 一致性修正项3：client.json 黑盒隔离收口（G1 观察修复）════
// 现状（红）：黑盒形态（ST_HOME 落临时树）下 mcp_tools:client_config_path 仍解析到
// 真实 $HOME/.shutong/client.json——隔离测试/黑盒进程可误读宿主真实凭据配置（G1 家族：
// cli_token 镜像已于 按「隔离域跟随 ST_HOME」收口，client.json 是同族遗漏项）。
// 修复判据与 auth.rs st_home_is_isolated 同源（词法前缀 + canonicalize 双通道；
// mcp_tools.rs 现已收归共享 crate shutong-client（复用 shutong-home 隔离判据），判据正源统一。
// 生产三形态零变化锚：未设 ST_HOME / 仓库 data / App Support 均在临时树外 →
// $HOME/.shutong/client.json 保持一致。
#[cfg(test)]
mod m2_g1_client_config_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 隔离态（ST_HOME 落临时树）client_config_path 必须派生到 $ST_HOME 内——
    /// 红测试（红=现状解析到 $HOME/.shutong/client.json）。长持锁窗口内仅 env 读 +
    /// fs canonicalize（零业务锁），无 G6 死锁环；夹具照 i4 fx 模式。
    #[test]
    fn m2g1_isolated_client_json_follows_st_home() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_m2g1_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        let p = mcp_tools::client_config_path();
        assert_eq!(p, dir.join(".client.json"),
            "隔离态（ST_HOME 落临时树）client.json 须派生到 $ST_HOME 内，实际: {}", p.display());
        let home = std::env::var("HOME").unwrap_or_default();
        assert!(home.is_empty() || !p.starts_with(&home),
            "隔离态不得解析到真实 HOME 下: {}", p.display());
    }

    /// 生产三形态零变化锚：非隔离 ST_HOME（仓库 data 先例，临时树外）→ 路径仍是
    /// $HOME/.shutong/client.json（保持一致）。
    #[test]
    fn m2g1_production_forms_anchor_unchanged() {
        // 纯函数核直测（无 env 依赖，并行安全）：生产三形态在 mcp_tools.rs 纯测试锚
        // （m2g1_client_config_derived_tests）逐形态钉死；本锚钉 env 包装面对默认部署形态
        // （ST_HOME 在临时树外）不翻转——若隔离判定误伤默认部署形态（判据放宽），此处先红。
        let home = std::env::var("HOME").unwrap_or_default();
        if home.is_empty() { return; } // 无 HOME 环境（罕见容器）跳过（部署包形态）
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved = std::env::var("ST_HOME").unwrap_or_default();
        // 仓库 data 形态（临时树外）—— 判据外默认部署形态
        let repo_data = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data");
        std::env::set_var("ST_HOME", repo_data.to_str().unwrap());
        let p = mcp_tools::client_config_path();
        assert_eq!(p, std::path::Path::new(&home).join(".shutong").join("client.json"),
            "生产形态（ST_HOME 在临时树外）client.json 路径零变化，实际: {}", p.display());
        if saved.is_empty() { std::env::remove_var("ST_HOME"); } else { std::env::set_var("ST_HOME", &saved); }
    }
}

// ═══ （G-7，回归回顾：）：upload_session 契约三重不符 ═══
// 描述（mcp_tools.rs）「≥3 条消息入库、≤50 条、单条截 3000 字」，实际三处脱节：
// ① session_upload_api 仅查空数组（2/51 条均入库）；② ingest_session_core 单条
// take(2000)（描述与 session_scan 文件解析侧均 3000——upload/import/autoimport 三
// handler 共享本核，2000 使 import 的解析侧 3000 截断被二次压缩）。修复基准方案
//（统筹已定）：补条数闸（纯参数校验，置于空间闸后、模型检查前——空间闸注释同款
// 「闸错误先于模型错误」语义；闸序不动既有 i4 空间闸锚）+ 统一 3000。
// 夹具照 i4 模式（ST_HOME_TEST_LOCK 串行 + 临时 ST_HOME）。
#[cfg(test)]
mod fix3_upload_gates_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 钉 ST_HOME + kernel.db 最小 schema（chunks 含 space_id + ingest_anomalies）
    fn fx(tag: &str) -> (std::sync::MutexGuard<'static, ()>, std::path::PathBuf) {
        let lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_fix3c_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        Connection::open(dir.join("kernel.db")).unwrap().execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;
             CREATE TABLE chunks(
               id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT,
               occurred_start TEXT, occurred_end TEXT, text TEXT, vector BLOB, vector_i8 BLOB,
               origin TEXT NOT NULL DEFAULT 'python', alias_tokens TEXT NOT NULL DEFAULT '',
               space_id TEXT NOT NULL DEFAULT 'default');
             CREATE TABLE ingest_anomalies(
               id INTEGER PRIMARY KEY AUTOINCREMENT, time TEXT, source TEXT, path TEXT,
               reason TEXT, stage TEXT, resolved_at TEXT NOT NULL DEFAULT '');").unwrap();
        (lock, dir)
    }

    fn msgs(n: usize) -> Vec<serde_json::Value> {
        (0..n).map(|i| serde_json::json!({"role": if i % 2 == 0 {"user"} else {"assistant"},
            "content": format!("第{i}条消息内容足够长可以入库使用")})).collect()
    }

    /// 红测（红=2 条照常进编排→模型错误）：不足 3 条拒，中文报错与描述「≥3 条消息入库」一致
    #[tokio::test]
    async fn fix3_upload_rejects_below_three() {
        let (_g, _dir) = fx("lt3");
        let body = serde_json::json!({"tool": "custom", "messages": msgs(2)});
        let axum::Json(r) = session_upload_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(), axum::Json(body)).await;
        assert_eq!(r["ok"], serde_json::json!(false), "2 条须拒: {r}");
        let err = r["error"].as_str().unwrap_or_default();
        assert!(err.contains("3") && !err.contains("模型"),
            "报错须是条数闸（≥3 条）而非下游模型错误（红=模型未安装）: {err}");
    }

    /// 红测（红=51 条照常入库）：超 50 条上限拒，中文报错与描述「≤50 条」一致
    #[tokio::test]
    async fn fix3_upload_rejects_above_fifty() {
        let (_g, _dir) = fx("gt50");
        let body = serde_json::json!({"tool": "custom", "messages": msgs(51)});
        let axum::Json(r) = session_upload_api(axum::http::HeaderMap::new(),
            axum::http::Uri::default(), axum::Json(body)).await;
        assert_eq!(r["ok"], serde_json::json!(false), "51 条须拒: {r}");
        let err = r["error"].as_str().unwrap_or_default();
        assert!(err.contains("50") && !err.contains("模型"),
            "报错须是条数闸（≤50 条上限）而非下游模型错误: {err}");
    }

    /// 红测（红=单条 take(2000)）：3500 字消息入库，落盘 md 正文须保留至 3000 字
    ///（中段标记在）且 3000 字外尾部不再保留（描述「单条截 3000 字」）。
    /// 内核级锚（ingest_session_core 为 upload/import/autoimport 三 handler 共享路径）。
    /// 布局：HEADMARK00(10) + 甲×990 + MIDMARK1000(11) + 乙×1939 + MIDMARK2950(11) + 丙×540
    /// MIDMARK2950 只有截断 ≥2961 才在（红=take(2000) 缺）；丙×100 整段在=完全未截断
    ///（绿守卫上界：3000 处截断只余丙×39）。
    #[test]
    fn fix3_single_message_truncated_at_3000() {
        let (_g, _dir) = fx("trunc3000");
        let mut content = String::new();
        content.push_str("HEADMARK00");
        content.push_str(&"甲".repeat(990));
        content.push_str("MIDMARK1000");
        content.push_str(&"乙".repeat(1939));  // 至 2950
        content.push_str("MIDMARK2950");
        content.push_str(&"丙".repeat(539));   // 至 3500
        assert_eq!(content.chars().count(), 3500);
        let fake_embed = |texts: &[String]| -> Vec<Vec<f32>> {
            texts.iter().map(|_| vec![0.25, 0.5]).collect() };
        let msgs = vec![serde_json::json!({"role": "user", "content": content}),
            serde_json::json!({"role": "assistant", "content": "回复一条凑成可入库消息"}),
            serde_json::json!({"role": "user", "content": "再补一条凑成可入库消息"})];
        let meta = serde_json::json!({"session_id": "fix3trunc"});
        let (file, _n) = ingest_session_core("zcode", "fix3trunc", &meta, &msgs,
            "default", fake_embed).unwrap();
        let md = std::fs::read_to_string(crate::queue::corpus_inbox_dir().join(&file)).unwrap();
        assert!(md.contains("HEADMARK00"), "头部保留（任何截断都在，夹具自检）");
        assert!(md.contains("MIDMARK2950"),
            "单条须截 3000 字（红=take(2000) 位置 2950 的中段标记缺失）");
        assert!(!md.contains(&"丙".repeat(100)),
            "3000 字之外不再保留（若 540 丙整段在=完全未截断）");
    }
}

// ═══ 来源观测：session_upload_api UA/metadata/sid 观测留痕 ═══
// 四形态日志断言（带 UA/无 UA × 有 sid/无 sid，log_path_override 惯例）+ 脱敏红线
//（token/key 类头与 metadata 白名单外键不落日志）。夹具照 fix3 模式（ST_HOME_TEST_LOCK
// 串行 + 临时 ST_HOME 钉定无 gguf → 编排首错「模型未安装」确定性终态；观测行在闸后、
// 入库前落日志，不受编排结果影响——恰可锚「入库失败也留来源痕」）。
#[cfg(test)]
mod session_upload_source_obs_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 夹具：临时 ST_HOME + 本线程日志 override（G3 线程级隔离惯例）。不建 kernel.db
    /// 观测断言不依赖编排成败，编排首错在 embedder ensure（先于任何 DB 访问）。
    fn fx_obs(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("st_obs_up_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(dir.join("logs")).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        crate::log::log_path_override_set(
            Some(dir.join("logs/kernel.log").to_str().unwrap().to_string()));
        dir
    }

    /// 三条消息 body（过条数闸；metadata.source/remote 照 stop-hook 载荷形态，sid 可选）
    fn obs_body(sid: Option<&str>) -> serde_json::Value {
        let mut md = serde_json::json!({"source": "stop-hook", "remote": true});
        if let Some(s) = sid { md["session_id"] = serde_json::json!(s); }
        serde_json::json!({"tool": "zcode", "metadata": md, "messages": [
            {"role": "user", "content": "第一条消息内容需要超过十个字"},
            {"role": "assistant", "content": "第二条回复内容需要超过十个字"},
            {"role": "user", "content": "第三条消息内容需要超过十个字"}]})
    }

    /// UA 头构造（None=不带 UA 头）
    fn ua_headers(ua: Option<&str>) -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        if let Some(u) = ua {
            h.insert("user-agent", axum::http::HeaderValue::from_str(u).unwrap());
        }
        h
    }

    /// 跑一次 upload + 冲刷日志，返回 (夹具目录, 响应)
    async fn run_upload(tag: &str, ua: Option<&str>, sid: Option<&str>)
        -> (std::path::PathBuf, serde_json::Value) {
        let dir = fx_obs(tag);
        let axum::Json(r) = session_upload_api(ua_headers(ua), axum::http::Uri::default(),
            axum::Json(obs_body(sid))).await;
        crate::log::log_flush_wait(2000);
        (dir, r)
    }

    /// 读本线程钉定的日志并解析成 JSONL 行（auth.rs obs_log_lines 惯例）
    fn log_lines(dir: &std::path::Path) -> Vec<serde_json::Value> {
        std::fs::read_to_string(dir.join("logs/kernel.log")).unwrap_or_default().lines()
            .filter_map(|l| serde_json::from_str(l).ok()).collect()
    }

    /// 本 scope（session_upload）观测行
    fn up_lines<'a>(lines: &'a [serde_json::Value]) -> Vec<&'a serde_json::Value> {
        lines.iter().filter(|v| v["scope"].as_str() == Some("session_upload")).collect()
    }

    /// 期望文件名（用于脱敏负向断言校验）
    #[allow(dead_code)]
    fn expected_file(tool: &str, sid: &str) -> String {
        let sid_seg = session_filename_sid(sid);
        format!("{}-session-{tool}-{sid_seg}.md", chrono::Local::now().format("%Y-%m-%d"))
    }

    /// 带 UA + 无 sid：WARN 一行 + info 一行，均为脱敏安全标记且绝不包含原始 UA
    #[tokio::test]
    async fn obs_no_sid_with_ua_warns_and_infos() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (dir, r) = run_upload("nosid_ua", Some("ua-obs-test/1.0"), None).await;
        assert_eq!(r["ok"], serde_json::json!(false));
        assert!(r["error"].as_str().unwrap_or_default().contains(crate::MODEL_NOT_INSTALLED),
            "闸全过、编排进到嵌入器（观测行已先行落日志）: {r}");
        let raw = std::fs::read_to_string(dir.join("logs/kernel.log")).unwrap_or_default();
        assert!(!raw.contains("ua-obs-test/1.0"), "原始 User-Agent 不得落日志: {raw}");
        assert!(!raw.contains("file="), "预生成文件名不得落日志: {raw}");
        let lines = log_lines(&dir);
        let ups = up_lines(&lines);
        assert_eq!(ups.len(), 2, "无 sid 形态=1 info + 1 warn 两行: {:?}",
            ups.iter().map(|v| v["level"].clone()).collect::<Vec<_>>());
        let info = ups.iter().find(|v| v["level"].as_str() == Some("info")).unwrap();
        let msg = info["msg"].as_str().unwrap();
        assert!(msg.contains("ua=present"), "info 行仅记录 UA 存在状态: {msg}");
        assert!(msg.contains("tool=zcode"), "info 行含安全 tool 标识: {msg}");
        assert!(msg.contains("meta.source=stop-hook") && msg.contains("meta.remote=true"),
            "info 行含白名单 metadata 摘要: {msg}");
        assert!(msg.contains("sid=missing_default"), "无 sid 使用安全标记: {msg}");
        assert!(msg.contains("messages=3"), "info 行记录消息数: {msg}");
        let warn = ups.iter().find(|v| v["level"].as_str() == Some("warn")).unwrap();
        let wmsg = warn["msg"].as_str().unwrap();
        assert!(wmsg.contains("missing session_id") && wmsg.contains("ua=present"),
            "WARN 行仅含脱敏标记: {wmsg}");
    }

    /// 带 UA + 有 sid：仅 info 一行（脱敏标记），绝不落原始 UA、原始 sid 或文件名
    #[tokio::test]
    async fn obs_with_sid_with_ua_single_info_no_warn() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let sid = "sess-abcdef123456789";
        let (dir, _r) = run_upload("sid_ua", Some("ua-obs-test/2.0"), Some(sid)).await;
        let raw = std::fs::read_to_string(dir.join("logs/kernel.log")).unwrap_or_default();
        assert!(!raw.contains("ua-obs-test/2.0"), "原始 User-Agent 不得落日志: {raw}");
        assert!(!raw.contains(sid), "原始 session_id 不得落日志: {raw}");
        assert!(!raw.contains(&session_filename_sid(sid)), "会话 ID 派生文件名片段不得落日志: {raw}");
        assert!(!raw.contains("file="), "文件名不得落日志: {raw}");
        let lines = log_lines(&dir);
        let ups = up_lines(&lines);
        assert_eq!(ups.len(), 1, "有 sid 形态=仅 1 条 info（无 WARN）: {:?}",
            ups.iter().map(|v| v["level"].clone()).collect::<Vec<_>>());
        let msg = ups[0]["msg"].as_str().unwrap();
        assert_eq!(ups[0]["level"].as_str(), Some("info"));
        assert!(msg.contains("ua=present"), "info 行仅记录 UA 存在状态: {msg}");
        assert!(msg.contains("sid=present"), "有 sid 安全标记: {msg}");
        assert!(msg.contains("messages=3"), "info 行记录消息数: {msg}");
        assert!(!msg.contains("missing_default"), "有 sid 不带缺省标记: {msg}");
    }

    /// 无 UA + 无 sid：两行均标 ua=absent
    #[tokio::test]
    async fn obs_no_sid_no_ua_marks_missing_ua() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (dir, _r) = run_upload("nosid_noua", None, None).await;
        let lines = log_lines(&dir);
        let ups = up_lines(&lines);
        assert_eq!(ups.len(), 2, "无 sid 形态两行");
        for l in &ups {
            let msg = l["msg"].as_str().unwrap();
            assert!(msg.contains("ua=absent"), "缺 UA 头标 ua=absent: {msg}");
            assert!(msg.contains("sid=missing_default") || msg.contains("missing session_id"),
                "无 sid 标记在两行都在: {msg}");
        }
        assert!(ups.iter().any(|v| v["level"].as_str() == Some("warn")), "缺 sid 仍出 WARN");
    }

    /// 无 UA + 有 sid：仅 info 一行标 ua=absent + sid=present，零 WARN
    #[tokio::test]
    async fn obs_with_sid_no_ua_single_info_no_warn() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let sid = "stable-sid-0001";
        let (dir, _r) = run_upload("sid_noua", None, Some(sid)).await;
        let raw = std::fs::read_to_string(dir.join("logs/kernel.log")).unwrap_or_default();
        assert!(!raw.contains(sid), "原始 session_id 不得落日志: {raw}");
        let lines = log_lines(&dir);
        let ups = up_lines(&lines);
        assert_eq!(ups.len(), 1, "有 sid 形态仅 1 条 info");
        let msg = ups[0]["msg"].as_str().unwrap();
        assert!(msg.contains("ua=absent") && msg.contains("sid=present"), "缺头标记+有 sid: {msg}");
        assert!(ups[0]["level"].as_str() == Some("info"));
    }

    /// 脱敏边界：不可打印 UA 标 ua=invalid；原始客户端、session_id、私人路径、
    /// 敏感头与非白名单 metadata 键一律不得落日志
    #[tokio::test]
    async fn obs_sanitize_skips_sensitive_headers_and_meta_keys() {
        let _g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = fx_obs("san");
        let mut body = obs_body(Some("sess-san-0001"));
        body["tool"] = serde_json::json!("/Users/alice/custom_tool");
        body["metadata"]["source"] = serde_json::json!("/Users/alice/secret/hook.sh");
        body["metadata"]["tool"] = serde_json::json!("C:\\SyntheticHome\\tool.exe");
        body["metadata"]["token"] = serde_json::json!("sk-secret-token-value");
        body["metadata"]["api_key"] = serde_json::json!("k-123456");
        body["metadata"]["password"] = serde_json::json!("p-plaintext");
        let mut h = ua_headers(Some("CustomClient/9.9"));
        h.insert("x-api-key", axum::http::HeaderValue::from_static("hdr-secret-key"));
        h.insert("authorization", axum::http::HeaderValue::from_static("Bearer hdr-secret-bearer"));
        let axum::Json(_r) = session_upload_api(h, axum::http::Uri::default(),
            axum::Json(body)).await;
        crate::log::log_flush_wait(2000);
        let raw = std::fs::read_to_string(dir.join("logs/kernel.log")).unwrap_or_default();
        for secret in [
            "sk-secret-token-value", "k-123456", "p-plaintext",
            "hdr-secret-key", "hdr-secret-bearer", "Bearer",
            "CustomClient/9.9", "sess-san-0001",
            "/Users/alice/custom_tool", "/Users/alice/secret/hook.sh",
            "C:\\SyntheticHome\\tool.exe",
        ] {
            assert!(!raw.contains(secret), "敏感或私人信息不得落日志: {secret} in {raw}");
        }
        let lines = log_lines(&dir);
        let ups = up_lines(&lines);
        assert_eq!(ups.len(), 1, "白名单外 metadata 键不展开（仍仅 1 条 info）");
        let msg = ups[0]["msg"].as_str().unwrap();
        assert!(msg.contains("ua=present"), "UA 仅记状态: {msg}");
        assert!(msg.contains("tool=unknown"), "含路径 tool 须脱敏: {msg}");
        assert!(msg.contains("meta.source=unknown") && msg.contains("meta.tool=unknown"),
            "含路径 metadata 须脱敏: {msg}");
        // 不可打印 UA（to_str 失败）→ 标 ua=invalid 不 panic
        let dir2 = fx_obs("san_bin");
        let mut h2 = axum::http::HeaderMap::new();
        h2.insert("user-agent", axum::http::HeaderValue::from_bytes(&[0xFFu8, b'a']).unwrap());
        let axum::Json(_r2) = session_upload_api(h2, axum::http::Uri::default(),
            axum::Json(obs_body(Some("sess-san-0002")))).await;
        crate::log::log_flush_wait(2000);
        let raw2 = std::fs::read_to_string(dir2.join("logs/kernel.log")).unwrap_or_default();
        assert!(raw2.contains("ua=invalid"), "非可见 ASCII UA 降级标记: {raw2}");
        assert!(!raw2.contains("sess-san-0002"), "原始 session_id 不得落日志: {raw2}");
    }

    /// 纯函数单元锚：无 metadata/无摘要字段 → 摘要空串；未知标识统一归类
    #[test]
    fn obs_meta_summary_empty_when_fields_absent() {
        let b = serde_json::json!({"tool": "zcode", "messages": []});
        assert_eq!(session_upload_meta_summary(&b), "");
        let b2 = serde_json::json!({"metadata": {"session_id": "x"}});
        assert_eq!(session_upload_meta_summary(&b2), "");
        // 未知来源不保留任何前缀；remote 非布尔（str 形态）不落
        let long = "x".repeat(200);
        let b3 = serde_json::json!({"metadata": {"source": long, "remote": "yes-str"}});
        let s = session_upload_meta_summary(&b3);
        assert_eq!(s, "meta.source=unknown");
        let custom = serde_json::json!({"metadata":{"source":"team-42","tool":"foo_bar.dev"}});
        assert_eq!(session_upload_meta_summary(&custom), "meta.source=unknown meta.tool=unknown");
        for tool in ["claude","claude_code","codex","cursor","opencode","gemini_cli",
                     "antigravity","zcode","cindy","openclaw"] {
            let body = serde_json::json!({"metadata":{"tool":tool}});
            assert_eq!(session_upload_meta_summary(&body), format!("meta.tool={tool}"));
        }
        let b4 = serde_json::json!({"metadata": {"source": "/Users/bob/app", "tool": "a@b.com"}});
        assert_eq!(session_upload_meta_summary(&b4), "meta.source=unknown meta.tool=unknown");
    }
}

// ═══ ：GET 通道多空间注入——/api/adjudicate_plans 消费端 ═══
// 红=现状：None 分支（/mcp dispatch 注入通道+root 直连）?space=alpha,beta 按字面
// 单值过滤零命中；身份分支显式逗号串 gate 字面拒。目标：逗号多空间逐段校验/收口，
// 单空间与 root 缺省零变化（x1/I3 既有测试兼任锚）。
#[cfg(test)]
mod g4_plans_multi_space_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    struct G4Env { _g: std::sync::MutexGuard<'static, ()>, dir: std::path::PathBuf }
    fn fx(tag: &str) -> G4Env {
        let g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_g4l_{tag}_{}", &uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        std::fs::write(dir.join("remote_access.json"),
            r#"{"enabled":true,"users":{
                 "ida":{"key":"k_g4la","role":"editor","spaces":["alpha"],"enabled":true},
                 "idb":{"key":"k_g4lab","role":"editor","spaces":["alpha","beta"],"enabled":true}}}"#
        ).unwrap();
        G4Env { _g: g, dir }
    }
    fn mem_at(e: &G4Env) -> Connection {
        Connection::open(e.dir.join("memory.db")).unwrap()
    }
    fn qmap(pairs: &[(&str, &str)]) -> std::collections::HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }
    fn key_h(k: &str) -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", axum::http::HeaderValue::from_str(k).unwrap());
        h
    }
    fn seed(e: &G4Env) {
        mem_at(e).execute_batch(
            "CREATE TABLE memories(id TEXT PRIMARY KEY, title TEXT, content TEXT,
               type TEXT DEFAULT 'fact', importance REAL DEFAULT 0.5, labels TEXT DEFAULT '',
               created_at TEXT DEFAULT '', status TEXT DEFAULT 'active',
               space_id TEXT DEFAULT 'default');
             CREATE TABLE adjudication_plans(plan_id TEXT, mem_a TEXT, mem_b TEXT, action TEXT, \
             note TEXT, created_at TEXT, status TEXT, applied_result TEXT);
             INSERT INTO memories(id,title,content,created_at,space_id) VALUES
               ('m_a','a','x','2026-10-01T00:00:00+00:00','alpha'),
               ('m_b','b','x','2026-10-01T00:00:00+00:00','beta');
             INSERT INTO adjudication_plans VALUES('plan-a','m_a','m_a','keep_newer', \
             'a','2026-10-01T00:00:00+00:00','applied','{}');
             INSERT INTO adjudication_plans VALUES('plan-b','m_b','m_b','keep_newer', \
             'b','2026-10-02T00:00:00+00:00','applied','{}');").unwrap();
    }
    fn plan_ids(v: &serde_json::Value) -> Vec<String> {
        v.as_array().cloned().unwrap_or_default().iter()
            .filter_map(|r| r["plan_id"].as_str()).map(String::from).collect()
    }

    /// dispatch/root 通道显式双空间：两空间计划均可见（红=字面串零命中空集）。
    #[tokio::test]
    async fn g4_plans_dispatch_channel_explicit_multi() {
        let e = fx("pdsp");
        seed(&e);
        let v = adjudicate_plans_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            axum::extract::Query(qmap(&[("space", "alpha,beta")]))).await.0;
        let ids = plan_ids(&v);
        assert!(ids.contains(&"plan-a".to_string()) && ids.contains(&"plan-b".to_string()),
            "逗号双空间均命中（红=字面串零命中）: {ids:?}");
        // root 缺省零变化：全库
        let v2 = adjudicate_plans_api(axum::http::HeaderMap::new(), axum::http::Uri::default(),
            axum::extract::Query(qmap(&[]))).await.0;
        assert_eq!(plan_ids(&v2).len(), 2, "root 缺省全库零变化: {v2}");
    }

    /// 身份分支：idb 显式双空间放行、越权段整体拒、缺省整集（现行锚）、
    /// ida 单空间身份零变化。
    #[tokio::test]
    async fn g4_plans_identity_multi_and_default() {
        let e = fx("pidn");
        seed(&e);
        let idb = key_h("k_g4lab");
        let v = adjudicate_plans_api(idb, axum::http::Uri::default(),
            axum::extract::Query(qmap(&[("space", "alpha,beta")]))).await.0;
        assert!(v.get("error").is_none(), "显式双空间授权内须放行（红=gate 字面拒）: {v}");
        let ids = plan_ids(&v);
        assert!(ids.contains(&"plan-a".to_string()) && ids.contains(&"plan-b".to_string()), "{ids:?}");
        // 越权段整体拒
        let v2 = adjudicate_plans_api(key_h("k_g4lab"), axum::http::Uri::default(),
            axum::extract::Query(qmap(&[("space", "alpha,secret")]))).await.0;
        assert_eq!(v2["error"].as_str().unwrap_or_default(),
            "空间 secret 不在该身份可访问范围", "{v2}");
        // idb 缺省=授权集整集（现行已对，锚）
        let v3 = adjudicate_plans_api(key_h("k_g4lab"), axum::http::Uri::default(),
            axum::extract::Query(qmap(&[]))).await.0;
        assert_eq!(plan_ids(&v3).len(), 2, "双空间身份缺省全授权（现行锚）: {v3}");
        // ida 单空间身份缺省零变化
        let v4 = adjudicate_plans_api(key_h("k_g4la"), axum::http::Uri::default(),
            axum::extract::Query(qmap(&[]))).await.0;
        assert_eq!(plan_ids(&v4), vec!["plan-a".to_string()], "单空间身份缺省零变化: {v4}");
    }
}

// ═══ B2 块级寻址协议：受控 fragment（仅 Source 类）parse 契约 ═══
// 放开面：mem://source/…#c{rowid}（快路径）与 …#sec-{百分号编码 section 路径}
// （稳定锚）。不放开面：'?' query 一律拒；非 Source scheme 的 fragment 一律拒；
// 旧 UI 死链形态（#message-{n}）在锚形态白名单外，维持拒。
#[cfg(test)]
pub(crate) mod b2_mem_fragment_tests {
    use super::*;

    #[test]
    fn b2_source_chunk_and_section_anchors_parse() {
        let uri = parse_mem_uri("mem://source/a.md#c123").unwrap();
        assert_eq!(uri.kind, MemObjectKind::Source);
        assert_eq!(uri.id, "a.md");
        assert_eq!(uri.fragment, Some(MemFragment::Chunk(123)));
        // 编码 "标题 > 子"：section 稳定锚解码还原（CJK/空格/'>' 均 section 常见字符）
        let uri = parse_mem_uri("mem://source/a.md#sec-%E6%A0%87%E9%A2%98%20%3E%20%E5%AD%90").unwrap();
        assert_eq!(uri.fragment, Some(MemFragment::Section("标题 > 子".into())));
        // 前导零按十进制归一（c007=7）；B1 裸形态不带 fragment 语义不变
        assert_eq!(parse_mem_uri("mem://source/a.md#c007").unwrap().fragment,
            Some(MemFragment::Chunk(7)));
        assert_eq!(parse_mem_uri("mem://source/a.md").unwrap().fragment, None);
    }

    #[test]
    fn b2_query_and_non_source_fragment_still_rejected() {
        // '?' 维持硬拒（Source 也不例外）
        assert!(parse_mem_uri("mem://source/a.md?x=1").is_err());
        // 非 Source scheme 的 fragment 拒（memory/thread/wiki 各抽一）
        assert!(parse_mem_uri("mem://memory/x#c1").is_err());
        assert!(parse_mem_uri("mem://thread/f/message/1#c1").is_err());
        assert!(parse_mem_uri("mem://wiki/x#sec-a").is_err());
        // 锚形态白名单外一律拒：旧 UI 死链形态/空 fragment/未知形态/非正 rowid/双 '#'
        assert!(parse_mem_uri("mem://source/a.md#message-3").is_err());
        assert!(parse_mem_uri("mem://source/a.md#").is_err());
        assert!(parse_mem_uri("mem://source/a.md#chunk-42").is_err());
        assert!(parse_mem_uri("mem://source/a.md#c").is_err());
        assert!(parse_mem_uri("mem://source/a.md#c1x").is_err());
        assert!(parse_mem_uri("mem://source/a.md#c0").is_err());
        assert!(parse_mem_uri("mem://source/a.md#c-1").is_err());
        assert!(parse_mem_uri("mem://source/a.md#sec-%20#c1").is_err());
        assert!(parse_mem_uri("mem://source/a.md#sec-").is_err());
    }

    #[test]
    fn b2_thread_message_form_unchanged() {
        // 已知例外原行为锚：thread 两段形态不吃本次改动
        let uri = parse_mem_uri("mem://thread/f/message/1").unwrap();
        assert_eq!(uri.kind, MemObjectKind::Thread);
        assert_eq!(uri.id, "f");
        assert_eq!(uri.message_id.as_deref(), Some("1"));
        assert_eq!(uri.fragment, None);
    }
}

// ═══ ：model_slots_save_core provider meta 写入/保留 ═══
// 夹具纪律：fix7 先例——ST_HOME_TEST_LOCK 全程短持（本组测试经 data_file 反复读写
// llm.json，不耐受并行邻居重钉 ST_HOME，不能用 g6_pin_home 短持锁口径）+ 每测试专属
// 临时目录。save 核内 audit→mem_db 自动建表，无需预置 schema。断言双写面：
// llm.json providers[id].meta（消费面）与 model_slots.json（请求体原样落盘面）。
#[cfg(test)]
mod b11_slots_meta_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    /// 夹具：全程持锁（守卫随测试存续，防并行邻居重钉 ST_HOME——fix7 同款纪律）+
    /// ST_HOME 钉专属临时目录。返回 (锁守卫, 目录路径)。
    fn pin_home(tag: &str) -> (std::sync::MutexGuard<'static, ()>, String) {
        let g = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_b11_{tag}_{}", &crate::uuid_v4()[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("ST_HOME", dir.to_str().unwrap());
        (g, dir.to_str().unwrap().to_string())
    }

    /// 云槽请求体夹具：p1（带/不带 meta 由调用方拼）
    fn slots_body(providers: serde_json::Value) -> serde_json::Value {
        serde_json::json!({"llm_cloud": {
            "current": "p1", "route_mode": "cloud", "failover_enabled": false,
            "background_model": "", "cloud_order": ["p1"], "options": providers}})
    }

    #[test]
    fn save_with_meta_persists_meta_into_llm_json_provider() {
        let (_g, _dir) = pin_home("meta");
        let body = slots_body(serde_json::json!({"p1": {"label": "GLM", "provider": "openai_compat",
            "base_url": "https://example.test", "model": "glm-5.3", "api_key": "k-b11", "enabled": true,
            "meta": {"ctx_window": 65536, "reasoning": true}}}));
        let v = model_slots_save_core(body);
        assert_eq!(v["ok"], true, "带 meta 保存须成功: {v}");
        let llm: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(data_file("llm.json")).unwrap()).unwrap();
        let meta = &llm["providers"]["p1"]["meta"];
        assert_eq!(meta["ctx_window"], 65536, "meta 须写入 llm.json 对应 provider: {llm}");
        assert_eq!(meta["reasoning"], true, "meta 子集字段按请求原样落: {llm}");
        // 双写面：model_slots.json 请求体原样携带 meta
        let slots: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(data_file("model_slots.json")).unwrap()).unwrap();
        assert_eq!(slots["llm_cloud"]["options"]["p1"]["meta"]["ctx_window"], 65536);
    }

    #[test]
    fn save_without_meta_preserves_existing_meta() {
        let (_g, _dir) = pin_home("keep");
        // 预置旧 llm.json：p1 已带 meta（模拟上一轮带 meta 保存的产物）
        std::fs::write(data_file("llm.json"),
            r#"{"providers":{"p1":{"model":"glm-5.3","meta":{"ctx_window":65536,"vision":true}}}}"#).unwrap();
        // 不带 meta 再保存（常规重写路径）——既有 meta 不得被静默抹掉
        let v = model_slots_save_core(slots_body(serde_json::json!({"p1": {"label": "GLM",
            "base_url": "https://example.test", "model": "glm-5.3", "api_key": "k-b11", "enabled": true}})));
        assert_eq!(v["ok"], true, "保存须成功: {v}");
        let llm: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(data_file("llm.json")).unwrap()).unwrap();
        assert_eq!(llm["providers"]["p1"]["meta"]["ctx_window"], 65536, "不带 meta 重写须保留既有 meta: {llm}");
        assert_eq!(llm["providers"]["p1"]["meta"]["vision"], true, "保留须整对象原样（子集字段不丢）: {llm}");
    }

    #[test]
    fn empty_meta_object_preserves_old_but_new_meta_overwrites() {
        let (_g, _dir) = pin_home("mix");
        std::fs::write(data_file("llm.json"),
            r#"{"providers":{"p1":{"meta":{"ctx_window":65536}},"p2":{"meta":{"ctx_window":8192}}}}"#).unwrap();
        // p1 带 meta:{}（空对象=无有效字段→保留旧）；p2 带新 meta（非空→覆盖旧）
        let v = model_slots_save_core(slots_body(serde_json::json!({
            "p1": {"model": "glm-5.3", "api_key": "k1",
                "meta": {}},
            "p2": {"model": "deepseek-chat", "api_key": "k2",
                "meta": {"ctx_window": 131072, "max_output": 8192}}})));
        assert_eq!(v["ok"], true, "保存须成功: {v}");
        let llm: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(data_file("llm.json")).unwrap()).unwrap();
        assert_eq!(llm["providers"]["p1"]["meta"]["ctx_window"], 65536, "空 meta 对象视同不带→保留旧值: {llm}");
        assert_eq!(llm["providers"]["p2"]["meta"]["ctx_window"], 131072, "非空新 meta 须覆盖旧值: {llm}");
        assert_eq!(llm["providers"]["p2"]["meta"]["max_output"], 8192, "非空新 meta 子集字段原样落: {llm}");
    }
}

// ═══ ：vision 探测——两协议请求体构造纯函数 + opt-in 门槛 + 兼容挂载 ═══
// 零真网络：请求体构造/探测开关/挂载全为纯函数直测；发送路径仅用本机必拒端口
//（127.0.0.1:1 连接拒绝，fix7 先例口径——请求已发起但失败，不触外网）。
#[cfg(test)]
mod b13_vision_probe_tests {
    use super::*;

    /// std-only base64 解码（标准字母表；本仓无 base64 依赖，测试自给）。
    /// 输入不含空白/= 之外的字符照常处理（填充剥离，残组按位截取）。
    fn b64_decode(s: &str) -> Vec<u8> {
        const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let val = |c: u8| T.iter().position(|&t| t == c).unwrap() as u32;
        let bytes: Vec<u8> = s.bytes().filter(|b| !b" \n\r\t=".contains(b)).collect();
        bytes.chunks(4).flat_map(|q| {
            let n = q.iter().fold(0u32, |acc, &c| (acc << 6) | val(c));
            match q.len() {
                4 => vec![(n >> 16) as u8, (n >> 8) as u8, n as u8],
                3 => vec![(n >> 10) as u8, (n >> 4) as u8],
                2 => vec![(n >> 4) as u8],
                _ => vec![],
            }
        }).collect()
    }

    #[test]
    fn vision_probe_body_openai_shape() {
        // openai 格式：content 数组 text + image_url（data URI 内联）；max_tokens=32
        let b = vision_probe_body_openai("glm-5.3");
        assert_eq!(b["model"], "glm-5.3");
        assert_eq!(b["max_tokens"], 32, "视觉短答 32（一个词足够，防截断）");
        let msgs = b["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["role"], "user");
        let content = msgs[0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[0]["text"], VISION_PROBE_PROMPT);
        assert_eq!(content[1]["type"], "image_url");
        let url = content[1]["image_url"]["url"].as_str().unwrap();
        assert!(url.starts_with("data:image/png;base64,"), "须 data URI 内联: {url}");
        assert!(url.ends_with(VISION_PROBE_PNG_B64), "载荷须为红色 PNG 常量");
    }

    #[test]
    fn vision_probe_body_anthropic_shape() {
        // anthropic 格式：content 数组 image source block（base64）+ text；max_tokens=32
        let b = vision_probe_body_anthropic("glm-5.3");
        assert_eq!(b["model"], "glm-5.3");
        assert_eq!(b["max_tokens"], 32);
        let content = b["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"], "image");
        let src = &content[0]["source"];
        assert_eq!(src["type"], "base64");
        assert_eq!(src["media_type"], "image/png");
        assert_eq!(src["data"], VISION_PROBE_PNG_B64);
        assert_eq!(content[1]["type"], "text");
        assert_eq!(content[1]["text"], VISION_PROBE_PROMPT);
        // 两协议载荷一致：图像字节相同（同一测试向量）
        let openai_body = vision_probe_body_openai("m");
        let openai_b64 = openai_body["messages"][0]["content"][1]["image_url"]["url"]
            .as_str().unwrap().trim_start_matches("data:image/png;base64,");
        assert_eq!(openai_b64, src["data"].as_str().unwrap(), "两协议图像载荷须同源");
    }

    #[test]
    fn png_constant_is_valid_1x1_truecolor_png() {
        // 常量本体验真：签名 + IHDR(1x1, 位深 8, 颜色类型 2 truecolor RGB) + IEND 收尾
        //（像素值 RGB(255,0,0) 由生成脚本回读验证——Rust 侧无 zlib 依赖不做解压）
        let png = b64_decode(VISION_PROBE_PNG_B64);
        assert_eq!(&png[..8], &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A], "PNG 签名");
        assert_eq!(&png[12..16], b"IHDR");
        let width = u32::from_be_bytes([png[16], png[17], png[18], png[19]]);
        let height = u32::from_be_bytes([png[20], png[21], png[22], png[23]]);
        assert_eq!((width, height), (1, 1), "1x1 像素");
        assert_eq!(png[24], 8, "位深 8");
        assert_eq!(png[25], 2, "颜色类型 2（truecolor RGB）——红色像素口径");
        assert_eq!(&png[png.len()-8..png.len()-4], b"IEND", "IEND 收尾");
        assert_eq!(png.len(), 69, "最小 PNG 字节数锚（防止常量被误改成大图）");
    }

    #[test]
    fn probe_requested_opt_in_strict() {
        // opt-in 严格匹配：仅 probe:"vision" 触发；缺省/其他值/null/非字符串一律不探测
        assert!(vision_probe_requested(&serde_json::json!({"probe": "vision"})));
        assert!(!vision_probe_requested(&serde_json::json!({})), "缺省兼容（现状锚）");
        assert!(!vision_probe_requested(&serde_json::json!({"probe": "smell"})), "未知类型不猜");
        assert!(!vision_probe_requested(&serde_json::json!({"probe": null})));
        assert!(!vision_probe_requested(&serde_json::json!({"probe": 1})), "非字符串不探测");
    }

    #[test]
    fn attach_probe_none_is_zero_change() {
        // 兼容：不带 probe 时序列化结果保持不变
        let base = serde_json::json!({"ok": true, "reply": "OK"});
        let out = attach_probe_response(base.clone(), None);
        assert_eq!(serde_json::to_string(&out).unwrap(),
            serde_json::to_string(&base).unwrap(), "None 挂载零变化");
        // Some 挂载：probe 字段附加、既有字段不动
        let out2 = attach_probe_response(base.clone(), Some(
            serde_json::json!({"type": "vision", "ok": false, "error": "HTTP 400: x"})));
        assert_eq!(out2["ok"], true, "主测字段不被改写");
        assert_eq!(out2["reply"], "OK");
        assert_eq!(out2["probe"]["type"], "vision");
        assert_eq!(out2["probe"]["ok"], false);
        assert_eq!(out2["probe"]["error"], "HTTP 400: x");
    }

    #[tokio::test]
    async fn vision_probe_send_unreachable_is_err_not_panic() {
        // 本机必拒端口（fix7 先例口径）：连接拒绝=请求已发起但失败 → Err(不可达)，
        // 两协议各一（Err 文案带原因，model_test_api 侧据此填 probe.ok=false）
        let e1 = vision_probe_send("http://127.0.0.1:1", "k", "m", false).await.unwrap_err();
        assert!(e1.contains("不可达"), "openai 格式失败须带原因: {e1}");
        let e2 = vision_probe_send("http://127.0.0.1:1", "k", "m", true).await.unwrap_err();
        assert!(e2.contains("不可达"), "anthropic 格式失败须带原因: {e2}");
    }
}

// ═══ Wiki 素材新鲜度修复（， 根因：素材段 chunks LIKE 无 ORDER BY
// 恒按入库序取最旧块）双锁测试：①SQL 语义锁（同实体新旧两块断言选新）；
// ②静态检查（防 SQL 回退；x1_lib_blocking_wrap_anchored 同款 include_str! 先例；
// 加固：计数+函数体锚定+拼接绕自指，
// 堵自指空转盲区）═══
#[cfg(test)]
mod wiki_gen_freshness_tests {
    use super::*;

    /// 语义锁：与 wiki_gen_api 素材段同一 SQL 字面量，同实体构造旧/中/新三块
    ///（故意按旧→新入库序插入，旧行为下 LIMIT 15 先取入库序头部=最旧块），
    /// 断言修复后最新在前、最旧在尾
    #[test]
    fn wiki_chunks_query_picks_newest_first() {
        let c = Connection::open_in_memory().unwrap();
        // schema 与 kernel.db chunks 对齐（本测只触 file/date/text 三列，其余走缺省）
        c.execute_batch(
            "CREATE TABLE chunks(
               id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT,
               occurred_start TEXT, occurred_end TEXT, text TEXT, vector BLOB, vector_i8 BLOB,
               origin TEXT NOT NULL DEFAULT 'python', alias_tokens TEXT NOT NULL DEFAULT '',
               space_id TEXT NOT NULL DEFAULT 'default');
             INSERT INTO chunks(file,date,text) VALUES
               ('2026-01-01-old.md','2026-01-01','实体X 旧口径：一次性下发'),
               ('2026-06-15-mid.md','2026-06-15','实体X 中期口径：分批下发'),
               ('2026-10-26-new.md','2026-10-26','实体X 新口径：增量下发');").unwrap();
        let pat = format!("%{}%", "实体X");
        // 与 wiki_gen_api 素材段同一 SQL 字面量（源码改动须两处同步）
        let sql = "SELECT file,text FROM chunks WHERE text LIKE ? AND file!='?' \
                   ORDER BY date DESC LIMIT 15";
        let mut st = c.prepare(sql).unwrap();
        let got: Vec<String> = st.query_map([&pat], |r| r.get::<_, String>(0))
            .unwrap().flatten().collect();
        assert_eq!(got.len(), 3, "LIKE 三块全命中: {got:?}");
        assert_eq!(got[0], "2026-10-26-new.md", "素材查询必须最新块在前: {got:?}");
        assert_eq!(got[1], "2026-06-15-mid.md", "次新块居中: {got:?}");
        assert_eq!(got.last().unwrap(), "2026-01-01-old.md", "最旧块排尾: {got:?}");
    }

 /// 静态检查（加固版，低-1）：旧锚 `split(查询字面量).nth(1)` 有自指
    /// 空转盲区——若生产 SQL 列序/字面量被改（首匹配让位给测试自身字面量），锚读到
    /// 测试自身字面量照样变绿。加固三件套：
    /// ①全文件查询字面量计数恰 2（生产素材段+语义锁测试；任一漂移即红，两处失同步
    /// 先暴露）；
    /// ②先锚定生产函数体（wiki_gen_api 全文件唯一定义，以下一个 async fn 为界）再
    /// 段内找查询——结构上不可能读到测试段；
    /// ③锚字面量以 concat! 拼接构造——本测试源码不含裸查询字面量，计数与定位均不被
    /// 测试自身污染（自指盲区根除）。
    #[test]
    fn wiki_gen_chunks_query_anchored_freshness() {
        let prod_src = include_str!("http/wiki_gen.rs");
        let test_src = include_str!("lib.rs");
        let pat_sel = concat!("SELECT file", ",text", " FROM chunks");
        let pat_order = concat!("ORDER BY ", "date", " DESC");
        // ①生产模块与语义锁测试各恰 1 处（共 2 处），防迁移漏检或查询漂移
        assert_eq!(prod_src.matches(pat_sel).count(), 1,
            "http/wiki_gen.rs 生产素材段须恰 1 处 chunks 查询");
        assert_eq!(test_src.matches(pat_sel).count(), 1,
            "lib.rs 语义锁测试须恰 1 处 chunks 查询");
        // ②生产函数体锚定（http/wiki_gen.rs 顶层 pub(crate) async fn）
        let pat_fn = concat!("pub(crate) async fn ", "wiki_gen", "_api");
        assert_eq!(prod_src.matches(pat_fn).count(), 1,
            "wiki_gen_api 定义须唯一（锚前提）");
        let body = prod_src.split(pat_fn).nth(1)
            .unwrap_or_else(|| panic!("wiki_gen_api 函数消失"));
        let body = &body[..body.find("async fn ").unwrap_or(body.len())];
        let seg = body.split(pat_sel).nth(1)
            .unwrap_or_else(|| panic!("wiki_gen_api 素材段 chunks 查询消失"));
        let head = &seg[..seg.find('"').unwrap_or(seg.len())];
        assert!(head.contains(pat_order),
            "wiki_gen 素材查询须 ORDER BY date DESC（陈旧根因修复不得回退）");
    }
}

// ═══ recall_evidence 证据新鲜度修复（，
// wiki_gen 素材段同根因：LIMIT 无 ORDER BY 恒按入库序取最旧块）双锁测试，
// 加固范式与 wiki_gen_freshness_tests 同款（①计数恰 2 ②函数体锚定 ③拼接绕自指）═══
#[cfg(test)]
mod recall_evidence_freshness_tests {
    use super::*;

    /// 语义锁：与 recall_evidence_api 证据段同一 SQL 字面量，同实体构造旧/新两块
    ///（故意按旧→新入库序插入，旧行为下 LIMIT 2 先取入库序头部=最旧块），
    /// 断言修复后最新在前、最旧在尾
    #[test]
    fn recall_chunks_query_picks_newest_first() {
        let c = Connection::open_in_memory().unwrap();
        // schema 与 kernel.db chunks 对齐（本测只触 file/date/text 三列，其余走缺省）
        c.execute_batch(
            "CREATE TABLE chunks(
               id INTEGER PRIMARY KEY, file TEXT, section TEXT, type TEXT, date TEXT,
               occurred_start TEXT, occurred_end TEXT, text TEXT, vector BLOB, vector_i8 BLOB,
               origin TEXT NOT NULL DEFAULT 'python', alias_tokens TEXT NOT NULL DEFAULT '',
               space_id TEXT NOT NULL DEFAULT 'default');
             INSERT INTO chunks(file,date,text) VALUES
               ('2026-01-01-old.md','2026-01-01','实体X 旧口径：一次性下发'),
               ('2026-10-26-new.md','2026-10-26','实体X 新口径：增量下发');").unwrap();
        let pat = format!("%{}%", "实体X");
        // 与 recall_evidence_api 证据段同一 SQL 字面量（源码改动须两处同步；
        // recall_chunks_query_anchored_freshness 计数断言依赖本字面量恰 2 处）
        let sql = "SELECT file,text,type,date FROM chunks WHERE text LIKE ? AND file!='?' \
                   ORDER BY date DESC LIMIT 2";
        let mut st = c.prepare(sql).unwrap();
        let got: Vec<String> = st.query_map([&pat], |r| r.get::<_, String>(0))
            .unwrap().flatten().collect();
        assert_eq!(got.len(), 2, "LIKE 两块全命中: {got:?}");
        assert_eq!(got[0], "2026-10-26-new.md",
            "证据查询必须最新块在前（无 ORDER BY 恒取入库序最旧块，不得回退）: {got:?}");
        assert_eq!(got.last().unwrap(), "2026-01-01-old.md", "最旧块排尾: {got:?}");
    }

    /// 静态检查（加固范式同 wiki_gen_chunks_query_anchored_freshness，逐字说明见彼处）：
    /// ①全文件查询字面量计数恰 2（生产证据段+上方语义锁）；
    /// ②锚定 recall_evidence_api 函数体（全文件唯一定义，以下一个 async fn 为界）；
    /// ③锚字面量 concat! 拼接构造，本测试源码不含裸字面量，杜绝自指空转。
    #[test]
    fn recall_chunks_query_anchored_freshness() {
        let src = include_str!("lib.rs");
        let pat_sel = concat!("SELECT file", ",text", ",type", ",date", " FROM chunks");
        let pat_order = concat!("ORDER BY ", "date", " DESC");
        assert_eq!(src.matches(pat_sel).count(), 2,
            "recall_evidence chunks 查询字面量全文件须恰 2 处（生产+语义锁）——计数漂移=两处失同步或查询被改");
        let pat_fn = concat!("async fn ", "recall_", "evidence", "_api");
        assert_eq!(src.matches(pat_fn).count(), 1,
            "recall_evidence_api 定义须唯一（锚前提）");
        let body = src.split(pat_fn).nth(1)
            .unwrap_or_else(|| panic!("recall_evidence_api 函数消失"));
        let body = &body[..body.find("async fn ").unwrap_or(body.len())];
        let seg = body.split(pat_sel).nth(1)
            .unwrap_or_else(|| panic!("recall_evidence_api 证据段 chunks 查询消失"));
        let head = &seg[..seg.find('"').unwrap_or(seg.len())];
        assert!(head.contains(pat_order),
            "recall_evidence 证据查询须 ORDER BY date DESC（陈旧根因修复不得回退）");
    }
}

// ═══ 素材清单来源名 30 字截断修复（，落地
// 「改存全名」）长度语义锁：独立纯函数
// corpus_listing_line（lib.rs serve 前）供本测试组，wiki_gen_api 素材段
// 「语料」行拼装已改调之 ═══
#[cfg(test)]
mod corpus_listing_tests {
    use super::*;

    /// >30 字符来源名必须完整保留（旧「尾 30 字符」截断使 LLM 照抄尾片段生成
    /// 「未解析」引用）：fixture 自身须超过旧截断阈值，
    /// [语料:] 标签逐字等于全名
    #[test]
    fn corpus_source_name_over_30_chars_fully_preserved() {
        let long = "2000-01-01-session-codex-demo-long-filename-sample.md";
        assert!(long.chars().count() > 30,
            "fixture 本身须超过旧 30 字截断阈值: {}", long.chars().count());
        let line = corpus_listing_line(long, "正文样本");
        // 提取 [语料:...] 标签，必须逐字等于来源全名（不截断）
        let label = line.split("[语料:").nth(1).unwrap_or_default();
        let label = &label[..label.find(']').unwrap_or_default()];
        assert_eq!(label, long,
            "[语料] 标签必须等于来源全名（不得尾截断）: {line}");
    }

    /// 正文仍 400 字截断不变（修来源名不得动正文口径）
    #[test]
    fn corpus_text_still_capped_at_400() {
        let text = "字".repeat(500);
        let line = corpus_listing_line("a.md", &text);
        let body = line.split("] ").nth(1).unwrap_or_default();
        assert_eq!(body.chars().count(), 400, "正文 400 字口径不变");
    }

    /// 行格式锁：与 wiki_gen_api 素材段拼装同形（\n[语料:file] text）
    #[test]
    fn corpus_line_format_locked() {
        assert_eq!(corpus_listing_line("a.md", "你好"), "\n[语料:a.md] 你好");
    }
}

#[cfg(test)]
mod harness_session_import_tests {
    use super::*;
    use crate::rules_api::ST_HOME_TEST_LOCK;

    struct Guard {
        dir: std::path::PathBuf,
        st: Option<std::ffi::OsString>,
        home: Option<std::ffi::OsString>,
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            match &self.st {
                Some(v) => std::env::set_var("ST_HOME", v),
                None => std::env::remove_var("ST_HOME"),
            }
            match &self.home {
                Some(v) => std::env::set_var("HOME", v),
                None => std::env::remove_var("HOME"),
            }
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn session_import_allowed_path_permits_harness_roots_for_root_only() {
        let _lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_imp_path_{}", &uuid_v4()[..8]));
        let fake_home = dir.join("home");
        let st_home = dir.join("st");
        let ag_dir = fake_home.join(".gemini/antigravity/brain/cid1/.system_generated/logs");
        let cindy_dir = fake_home.join("Library/Application Support/Cindy/pi-agent-home/sessions");
        let outside_dir = dir.join("outside");
        for d in [&st_home, &ag_dir, &cindy_dir, &outside_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        let _g = Guard {
            dir: dir.clone(),
            st: std::env::var_os("ST_HOME"),
            home: std::env::var_os("HOME"),
        };
        std::env::set_var("ST_HOME", &st_home);
        std::env::set_var("HOME", &fake_home);

        let ag_file = ag_dir.join("transcript.jsonl");
        let cindy_file = cindy_dir.join("s1.jsonl");
        let bad_ext = ag_dir.join("notes.txt");
        let outside_file = outside_dir.join("secret.jsonl");
        for f in [&ag_file, &cindy_file, &bad_ext, &outside_file] {
            std::fs::write(f, "{}\n").unwrap();
        }
        let hstr = fake_home.to_string_lossy().to_string();

        assert!(session_import_allowed_path(ag_file.to_str().unwrap(), &hstr, true).is_ok());
        assert!(session_import_allowed_path(cindy_file.to_str().unwrap(), &hstr, true).is_ok());
        assert!(session_import_allowed_path(bad_ext.to_str().unwrap(), &hstr, true).is_err());
        assert!(session_import_allowed_path(outside_file.to_str().unwrap(), &hstr, true).is_err());
        // 非 root（身份请求）不得读取数据根之外任何路径
        assert!(session_import_allowed_path(ag_file.to_str().unwrap(), &hstr, false).is_err());
        assert!(session_import_allowed_path("sqlite:///tmp/db.sqlite#sess_1", &hstr, true).is_err());

        // Gemini CLI .json 仅限 .gemini/tmp/*/chats/session-*.json 放行
        let gchat = fake_home.join(".gemini/tmp/proj1/chats");
        std::fs::create_dir_all(&gchat).unwrap();
        let g_ok = gchat.join("session-gem1.json");
        let g_bad_name = gchat.join("other.json");
        let g_bad_dir = fake_home.join(".gemini/tmp/proj1/session-gem2.json");
        for f in [&g_ok, &g_bad_name, &g_bad_dir] {
            std::fs::write(f, "{}\n").unwrap();
        }
        assert!(session_import_allowed_path(g_ok.to_str().unwrap(), &hstr, true).is_ok());
        assert!(session_import_allowed_path(g_bad_name.to_str().unwrap(), &hstr, true).is_err());
        assert!(session_import_allowed_path(g_bad_dir.to_str().unwrap(), &hstr, true).is_err());
    }

    #[tokio::test]
    async fn sessions_import_batch_validates_scope_and_skips_short_sessions() {
        let _lock = ST_HOME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("st_imp_batch_{}", &uuid_v4()[..8]));
        let fake_home = dir.join("home");
        let st_home = dir.join("st");
        let ag_dir = fake_home.join(".gemini/antigravity/brain/cid2/.system_generated/logs");
        for d in [&st_home, &ag_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        let _g = Guard {
            dir: dir.clone(),
            st: std::env::var_os("ST_HOME"),
            home: std::env::var_os("HOME"),
        };
        std::env::set_var("ST_HOME", &st_home);
        std::env::set_var("HOME", &fake_home);
        std::fs::write(
            st_home.join("remote_access.json"),
            r#"{"enabled":true,"users":{"ed":{"key":"k_imp","role":"editor","spaces":["default"],"enabled":true}}}"#,
        )
        .unwrap();

        let short_ag = ag_dir.join("transcript.jsonl");
        std::fs::write(
            &short_ag,
            r#"{"type":"USER_INPUT","content":"只有一句话"}"#,
        )
        .unwrap();

        // 1) 非 root 身份拒绝
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-shutong-key", axum::http::HeaderValue::from_static("k_imp"));
        let axum::Json(rej) = sessions_import_batch_api(
            h,
            axum::http::Uri::default(),
            axum::Json(serde_json::json!({"items": [{"file": short_ag, "tool": "antigravity"}]})),
        )
        .await;
        assert_eq!(rej["ok"], serde_json::json!(false), "{rej}");

        // 2) 空 items 拒绝
        let axum::Json(empty) = sessions_import_batch_api(
            axum::http::HeaderMap::new(),
            axum::http::Uri::default(),
            axum::Json(serde_json::json!({"items": []})),
        )
        .await;
        assert_eq!(empty["ok"], serde_json::json!(false), "{empty}");

        // 3) root 批量导入消息不足 3 条的合法 harness 会话 → 干净 skipped（不触模型）
        let axum::Json(ok) = sessions_import_batch_api(
            axum::http::HeaderMap::new(),
            axum::http::Uri::default(),
            axum::Json(serde_json::json!({"items": [{"file": short_ag, "tool": "antigravity"}]})),
        )
        .await;
        assert_eq!(ok["ok"], serde_json::json!(true), "{ok}");
        assert_eq!(ok["skipped"], serde_json::json!(1), "{ok}");
        assert_eq!(ok["failed"], serde_json::json!(0), "{ok}");
    }
}
