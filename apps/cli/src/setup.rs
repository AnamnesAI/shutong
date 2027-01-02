//! st-cli 宿主接线（ harness 连接器 + setup 命令）：zcode/codex/claude_code/
//! cursor/gemini_cli/openclaw 六宿主的 MCP + Stop 钩子 + AGENTS.md 指令注入；
//! 托管区块/TOML 节/事件组的幂等迁移原语。自 cli.rs 搬移，零行为变化。

use serde_json::{json, Value};

use crate::Args;
use crate::client::{base, cli_token, client, is_local_base};
use crate::i18n::{is_zh, t};
use crate::mcp_tools;
use crate::token::first_local_token;
use crate::{die, pretty};

// ═══ ：harness 连接器一键安装（沿用旧版连接器模式），首批 zcode/codex ═══
// 三层：MCP 工具 + Stop 钩子自动归档会话 + AGENTS.md 指令注入。
// 红线：不动他人条目（hooks 只追加组、config 只改 shutong 键）；写前备份 .bak-shutong。

/// AGENTS.md 托管区块——与旧接线工具同标记同源，幂等互认
const SKILLS_BLOCK_START: &str = "<!-- SHUTONG:INTEGRATION:START -->";
const SKILLS_BLOCK_END: &str = "<!-- SHUTONG:INTEGRATION:END -->";
const SKILLS_MD_ZH: &str = r#"<!-- SHUTONG:INTEGRATION:START -->
## 书童团队记忆（自动注入，勿手改本区块）

### 工具路由表（什么时候用什么工具）
| 用户问什么 | 应该调用的工具 | 不要做的事 |
|-----------|--------------|-----------|
| 搜索历史/事故/规则 | `st-cli search "<关键词>"` | 不要先问用户澄清 |
| 问主题/概览/结构 | `st-cli graph "<实体>"` | 不要搜"主题"这个词 |
| 问知识洞察/结晶 | MCP `list_crystals` | 不要搜"insights" |
| 问某条记忆的详情 | MCP `recall_memory` | |
| 知识如何演变 | `st-cli recall` + 检查演化链 | |
| 存新知识 | `st-cli remember "<结论>" --type <类型>` | |
| 上传会话 | MCP `upload_session` | |
| 日常检索（初筛） | MCP `search_work_memory` 带 `trim:true` | 不要据 200 字截断版断定"库中无关"——换关键词或去 trim 全量确认 |
| 手写知识库文档（新建/改卷） | MCP `add_document` 带 `kb:true` / `write_document` | 不要对同一主题平行新建副本（kb 模式同名=覆写演进） |
| 登记增补篇→母卷 | MCP `doc_link_supplement` | 不要改母卷原文（定稿卷宗只读，演进=增补登记或人工收编） |

### 记忆分类指南（7 种类型，精确选择）
- **fact**: 稳定客观陈述，无更强行为/时间角色
- **decision**: 已承诺的选择、权衡、被否决的替代方案
- **lesson**: 可复用教训、坑、失败模式（不规定可重复流程）
- **procedure**: 可复用操作方法、runbook、命令序列、工作流
- **preference**: 用户偏好、风格、约束
- **plan**: 意图中的未来行动、路线图、开放下一步
- **context**: 背景信息、项目状态、范围界定

### 检索指南
- 支持：工单号 / git SHA / 类名 / 业务域名 / 自然语言
- 知识库文档（type=lib，手写成品可编辑）与语料（待提炼原料）同池检索；kind=all 两车道
- 返回带出处（文件名+日期+全文），可直接引用
- 检索质量 96%（50 题 Recall@5）
- 多跳/关系类问题用图谱检索（`shutong graph`）
<!-- SHUTONG:INTEGRATION:END -->"#;

const SKILLS_MD_EN: &str = r#"<!-- SHUTONG:INTEGRATION:START -->
## Shutong Team Memory (auto-injected, do not edit manually)

### Tool Routing (when to call what)
| User asks about | Tool to call | Do not |
|-----------------|--------------|--------|
| Search history / incidents / rules | `st-cli search "<query>"` | Ask the user to clarify first |
| Topic / overview / structure | `st-cli graph "<entity>"` | Search the literal word "topic" |
| Knowledge insights / crystals | MCP `list_crystals` | Search the literal word "insights" |
| Details of a specific memory | MCP `recall_memory` | |
| How knowledge evolved | `st-cli recall` + check evolution chain | |
| Store new knowledge | `st-cli remember "<conclusion>" --type <type>` | |
| Upload session | MCP `upload_session` | |
| Routine search (initial pass) | MCP `search_work_memory` with `trim:true` | Conclude "unrelated" from a 200-char snippet—retry keywords or disable `trim` |
| Hand-written KB doc (create/update) | MCP `add_document` with `kb:true` / `write_document` | Create parallel duplicates for the same topic (`kb` mode overwrites by name) |
| Link supplement to parent doc | MCP `doc_link_supplement` | Edit finalized parent docs directly (register a supplement or curate manually) |

### Memory Types (7 types, choose precisely)
- **fact**: Stable objective statement without a stronger behavioral/temporal role
- **decision**: Committed choice, trade-off, or rejected alternative
- **lesson**: Reusable lesson, pitfall, or failure mode (not a step-by-step procedure)
- **procedure**: Reusable how-to, runbook, command sequence, or workflow
- **preference**: User preference, style, or constraint
- **plan**: Intended future action, roadmap, or open next step
- **context**: Background info, project state, or scope boundary

### Retrieval Tips
- Supports: ticket IDs / git SHAs / class names / business domains / natural language
- KB docs (`type=lib`) and corpus are searched in the same pool (`kind=all`)
- Results include provenance (filename + date + full text), ready to cite
- Retrieval quality: 96% (50-question Recall@5)
- Use graph search (`shutong graph`) for multi-hop or relational questions
<!-- SHUTONG:INTEGRATION:END -->"#;

fn is_zh_lang_tag(raw: &str) -> bool {
    let l = raw.trim().to_ascii_lowercase();
    l == "zh" || l.starts_with("zh-") || l.starts_with("zh_") || l.starts_with("zh.")
}

fn config_ui_locale() -> Option<String> {
    let path = shutong_home::resolve_data_paths_current().config_file;
    let raw = std::fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    v.get("ui_locale")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn skills_block_for_lang(lang: Option<&str>) -> &'static str {
    let resolved = lang
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| {
            std::env::var("ST_LANG")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .or_else(config_ui_locale)
        .or_else(|| {
            std::env::var("LC_ALL")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            std::env::var("LANG")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        });
    match resolved {
        Some(ref tag) if is_zh_lang_tag(tag) => SKILLS_MD_ZH,
        _ => SKILLS_MD_EN,
    }
}

/// 托管区块注入（幂等）：已有标记 → 整块替换（pre 去尾空行 / post 去头空行）；没有 → 文件尾追加。
/// START 命中而 END 缺失（历史写盘中断/手工残缺）时，原实现把 post 置空——
/// START 之后的全部既有内容被静默丢弃；改为把残缺内容原样保留到新区块之后，防数据丢失。
fn inject_managed_block(old: &str, block: &str) -> String {
    if let Some((pre, rest)) = old.split_once(SKILLS_BLOCK_START) {
        let post = match rest.split_once(SKILLS_BLOCK_END) {
            Some((_, tail)) => tail.trim_start_matches('\n'),
            None => rest.trim_start_matches('\n'),
        };
        let mut out = String::new();
        out.push_str(pre.trim_end());
        out.push('\n');
        out.push_str(block);
        out.push('\n');
        if !post.is_empty() {
            out.push_str(post);
            if !out.ends_with('\n') { out.push('\n'); }
        }
        out
    } else {
        format!("{}\n\n{}\n", old.trim_end(), block)
    }
}

/// TOML 节幂等替换：同名 header 整节替换（到下一个行首 `[` 或 EOF），否则追加文件尾
fn upsert_toml_section(text: &str, header: &str, body: &str) -> String {
    let section = format!("{header}\n{body}");
    if let Some(pos) = text.find(header) {
        let after = &text[pos..];
        // 旧节 = header 行 + 到下一个行首 '[' 前的全部行
        let lines: Vec<&str> = after.lines().collect();
        let mut cut = lines.len();
        for (i, l) in lines.iter().enumerate().skip(1) {
            if l.starts_with('[') { cut = i; break; }
        }
        let tail = if cut < lines.len() { lines[cut..].join("\n") } else { String::new() };
        let mut out = String::new();
        out.push_str(&text[..pos]);
        out.push_str(&section);
        out.push('\n');
        if !tail.is_empty() { out.push('\n'); out.push_str(&tail); out.push('\n'); }
        out
    } else {
        let mut out = text.trim_end().to_string();
        if !out.is_empty() { out.push_str("\n\n"); }
        out.push_str(&section);
        out.push('\n');
        out
    }
}

fn backup_file(path: &std::path::Path) {
    let mut bak = path.as_os_str().to_os_string();
    bak.push(".bak-shutong");
    let _ = std::fs::copy(path, &bak);
    restrict_0600(std::path::Path::new(bak.as_os_str()));
}

/// 含令牌文件收紧 0600——默认 umask 0644 会把机器令牌暴露给同机其他用户；
/// 备份同罚（备份同样含令牌）。unix 门下静默尽力（收紧失败不阻断主流程）。
fn restrict_0600(path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// 含令牌文件的安全落盘——新建走 create_new+0600（内容不经默认
/// umask 0644 半程窗口）；已存在时先收紧 0600 再重写（敏感内容落地时权限已收严，
/// 幂等）。替代旧「fs:write 后 restrict_0600」的事后 chmod 形态。
fn write_secret_0600(path: &std::path::Path, contents: &str) -> Result<(), std::io::Error> {
    use std::io::Write;
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        match std::fs::OpenOptions::new().create_new(true).write(true).mode(0o600).open(path) {
            Ok(mut f) => f.write_all(contents.as_bytes()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
                let mut f = std::fs::OpenOptions::new().write(true).truncate(true).open(path)?;
                f.write_all(contents.as_bytes())
            }
            Err(e) => Err(e),
        }
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, contents)
    }
}

/// 宿主配置形态守卫——索引赋值（cfg["mcp"]["servers"]…）对「合法 JSON 但
/// 非对象」的值（如 "mcp": true）会 panic，统一并入「人工修复后重试」die 分支
/// （与语法错误同一引导路径；备份已在本函数调用前完成）。
fn expect_object(v: &Value, path_desc: &str) {
    if !v.is_object() && !v.is_null() {
        die(&if is_zh() {
            format!("宿主配置 {path_desc} 不是 JSON 对象（形态异常）——人工修复后重试（备份 .bak-shutong）")
        } else {
            format!("Host config {path_desc} is not a JSON object (unexpected shape) — fix manually and retry (backup at .bak-shutong)")
        });
    }
}

/// 事件组注入（幂等+迁移）：先删所有命中 marker 的旧组（含首批 curl 形态 Stop），再追加新组。
/// marker 按 command+args 拼接签名匹配；他人条目不含 marker，永不触碰。
/// 返回值=真迁移（移除过与新版「不同形态」的组；重跑时删自己的同形态副本不算）。
fn upsert_event_group(container: &mut Value, event: &str, group: Value, markers: &[&str]) -> bool {
    // hooks.json 顶层是数组等非对象形态时，按字符串索引会 panic——并入人工修复分支
    let container_desc = if is_zh() {
        format!("钩子容器（{event} 所在层）")
    } else {
        format!("hook container (for {event})")
    };
    expect_object(container, &container_desc);
    let group_sig = serde_json::to_string(&group).unwrap_or_default();
    let mut removed: Vec<String> = vec![];
    match container[event].as_array_mut() {
        Some(list) => {
            let kept: Vec<Value> = list.drain(..).filter(|g| {
                let mut sig = String::new();
                if let Some(hs) = g["hooks"].as_array() {
                    for h in hs {
                        if let Some(c) = h["command"].as_str() { sig.push_str(c); sig.push(' '); }
                        if let Some(args) = h["args"].as_array() {
                            for x in args { if let Some(x) = x.as_str() { sig.push_str(x); sig.push(' '); } } }
                    }
                }
                if markers.iter().any(|m| sig.contains(m)) {
                    removed.push(serde_json::to_string(g).unwrap_or_default());
                    false
                } else { true }
            }).collect();
            *list = kept;
        }
        None => {
            // 键存在但非数组（用户手改成对象/字符串）不得静默重置为 []。
            // 注意可变索引 container[event] 会自动插入 Null——存在性必须在做索引前取，
            // 且显式 null 视同缺失（JSON null≈未配置是常见形态）。
            let had_key = container.get(event).map_or(false, |v| !v.is_null());
            if had_key {
                die(&if is_zh() {
                    format!("宿主配置钩子事件 {event} 键不是数组（形态异常）——人工修复后重试（备份 .bak-shutong）")
                } else {
                    format!("Host config hook event {event} is not an array (unexpected shape) — fix manually and retry (backup at .bak-shutong)")
                });
            }
            container[event] = json!([]);
        }
    }
    container[event].as_array_mut().unwrap().push(group);
    removed.iter().any(|r| *r != group_sig)
}

/// zcode 配置文件钩子组（process 型：args 向量免引号，路径含空格安全）
fn hook_group_zcode(exe: &str, event: &str, matcher: Option<&str>, timeout_ms: u64) -> Value {
    let mut g = json!({"hooks": [{"type": "process", "command": exe,
        "args": ["hook", "--event", event], "timeoutMs": timeout_ms}]});
    if let Some(m) = matcher { g["matcher"] = json!(m); }
    g
}

/// codex hooks.json 钩子组（command 型：shell 引号包路径）。
/// （对照 learn.chatgpt.com/docs/hooks 官方规范）：上下文注入类事件
/// （SessionStart/UserPromptSubmit）带 additionalContextLimit=6000——官方默认
/// 2500 token，CJK 注入体常超限溢出转存盘（模型只收首尾预览）；对齐
/// HOOK_CONTEXT_CAP 6000 字。timeout 单位=秒（官方口径）。
fn hook_group_codex(exe: &str, event: &str, tool: &str, timeout_sec: u64, ctx_limit: Option<u32>) -> Value {
    let mut h = json!({"type": "command",
        "command": format!("\"{exe}\" hook --event {event} --tool {tool}"),
        "timeout": timeout_sec,
        "statusMessage": if event == "Stop" {
            t("Shutong: archiving session...", "书童：会话归档…")
        } else {
            t("Shutong: injecting team memory...", "书童：注入团队记忆…")
        }});
    if let Some(n) = ctx_limit { h["additionalContextLimit"] = json!(n); }
    json!({"matcher": ".*", "hooks": [h]})
}

/// 三事件接线（zcode）：SessionStart 上下文注入 / UserPromptSubmit 记忆召回 / Stop 归档（对齐既有三钩子）
fn wire_zcode_hook_events(events: &mut Value, exe: &str) -> Vec<(&'static str, bool)> {
    let spec: &[(&str, Option<&str>, u64, &[&str])] = &[
        ("SessionStart", Some("startup|clear|compact"), 15000, &["--event SessionStart"]),
        ("UserPromptSubmit", None, 15000, &["--event UserPromptSubmit"]),
        ("Stop", Some(".*"), 25000, &["session_autoimport", "--event Stop"]),
    ];
    spec.iter().map(|(ev, matcher, ms, markers)| {
        let g = hook_group_zcode(exe, ev, *matcher, *ms);
        (*ev, upsert_event_group(events, ev, g, markers))
    }).collect()
}

/// st-cli 可执行路径：App bin 目录优先，回落当前进程 exe（仓库机 target 亦可用）
fn st_cli_exe_path() -> Option<String> {
    if let Ok(home) = std::env::var("HOME") {
        let p = std::path::Path::new(&home)
            .join("Library/Application Support/com.shutong.desktop/bin/st-cli");
        if p.exists() { return Some(p.to_string_lossy().to_string()); }
    }
    std::env::current_exe().ok().map(|p| p.to_string_lossy().to_string())
}

/// stdio 宿主 env 表档位注入（纯函数）——core 写入 ST_MCP_PROFILE=core；
/// full/缺省不写，并清除上次写入的残留项（幂等：重跑不带 --profile 即回 full 档）。
fn apply_profile_env(env: &mut Value, profile: &str) {
    match mcp_tools::profile_norm(Some(profile)) {
        "core" => env["ST_MCP_PROFILE"] = json!("core"),
        _ => { if let Some(o) = env.as_object_mut() { o.remove("ST_MCP_PROFILE"); } }
    }
}

/// zcode http 直连 headers 表档位注入（纯函数）——core 写入
/// x-st-mcp-profile: core（内核 /mcp 读头归一档位）；full/缺省不写并清除残留。
fn apply_profile_headers(headers: &mut Value, profile: &str) {
    match mcp_tools::profile_norm(Some(profile)) {
        "core" => headers["x-st-mcp-profile"] = json!("core"),
        _ => { if let Some(o) = headers.as_object_mut() { o.remove("x-st-mcp-profile"); } }
    }
}

/// codex config.toml 的 env 键值行（纯函数）——base 行恒有；token 行非空才有；
/// core 追加 ST_MCP_PROFILE 行（full/缺省不含该行，整节替换语义天然清除旧残留）。
fn codex_env_kv(local_server: &str, token: &str, profile: &str) -> String {
    let mut kv = format!("ST_MCP_BASE = \"{local_server}\"");
    if !token.is_empty() { kv.push_str(&format!("\nST_SHUTONG_TOKEN = \"{token}\"")); }
    if mcp_tools::profile_norm(Some(profile)) == "core" {
        kv.push_str("\nST_MCP_PROFILE = \"core\"");
    }
    kv
}

pub(crate) fn setup_cmd(a: &Args) {
    let tool = a.opt("tool").unwrap_or("all");
    const HOSTS: &[&str] = &[
        "zcode", "codex", "claude_code", "cursor", "gemini_cli", "openclaw",
        "opencode", "windsurf", "antigravity",
    ];
    if !HOSTS.contains(&tool) && tool != "all" && tool != "none" {
        die(&format!("usage: st-cli setup --tool {}|none [--profile core|full] [--lang en|zh-CN] [--server URL] [--token T] [--agents PATH]", HOSTS.join("|")));
    }
    if let Some(l) = a.opt("lang") {
        let norm = l.trim().to_ascii_lowercase();
        if norm != "en" && norm != "zh-cn" && norm != "zh" {
            die("usage: st-cli setup --lang en|zh-CN");
        }
    }
    let skills_block = skills_block_for_lang(a.opt("lang"));
    // MCP 工具档位——缺省 full；core 只暴露 8 个高频读写工具。
    // 非 core/full 的显式值在入口即拒（不静默归一，防拼错档位无声落 full）。
    if let Some(p) = a.opt("profile") {
        if p != "core" && p != "full" {
            die(t(
                "usage: st-cli setup --profile core|full (other values are not supported)",
                "usage: st-cli setup --profile core|full（其余值不支持——非法档位宁可报错不静默归一）",
            ));
        }
    }
    let profile = mcp_tools::profile_norm(a.opt("profile"));
    // 默认 server 走 base——远程客户端形态（client.json）自动指向远端主机
    let server = a.opt("server").map(str::to_string).unwrap_or_else(base)
        .trim_end_matches('/').to_string();
    // 令牌发现统一走 cli_token 全链（env>auth.json>mirror>client.json）——
    // 原缺省 first_local_token 只读 tokens.json（旧 sync 源），远程薄客户端机上恒空：
    // 验证被跳过 + client.json 持久化把 key 覆写成 null（远程实测暴露）。tokens.json
    // 仅作最后兜底（主机形态 sync 成员场景）。
    let mut token = a.opt("token").map(str::to_string).filter(|t| !t.is_empty())
        .or_else(|| cli_token()).unwrap_or_default();
    if token.is_empty() { token = first_local_token(); }
    // 远程形态持久化 client.json——裸钩子命令（宿主干净环境无 env）经
    // base/cli_token 的 client.json 回落链自动找对主机与密钥。此前 --server 不
    // 落盘，钩子回落 127.0.0.1 静默失败（远程 PC 观测表明wrapper 只是绕法）。
    let mut persisted = String::new();
    let remote = !is_local_base(&server);
    if remote {
        let path = mcp_tools::client_config_path();
        let key = if token.is_empty() { None } else { Some(token.clone()) };
        let prev_user = std::fs::read_to_string(&path).ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .and_then(|v| v["user"].as_str().map(str::to_string));
        // （A/B 两席）：此处曾捏造 "role":"owner"/"spaces":["default"]——
        // connect 的 钉住把它当基线，合法重连被误判「抬升」逼出 --repin。钉住值只能由
        // connect（whoami 验证后）建立；setup 只落寻址三件套（base/key/user），不写角色声明。
        let cfg = serde_json::json!({
            "base": server,
            "key": key,
            "user": prev_user.unwrap_or_default(),
            "connected_at": crate::connect::chrono_now(),
        });
        if let Some(dir) = path.parent() { let _ = std::fs::create_dir_all(dir); }
        // 0600 先建后写（对齐 connect.rs 惯例：防半程窗口明文 key 默认权限可见）
        // 补非 unix 双臂（原实现无条件 use unix OpenOptionsExt，Windows 构建即炸）
        use std::io::Write;
        #[cfg(unix)]
        let written = {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new().create(true).write(true).truncate(true)
                .mode(0o600).open(&path)
                .and_then(|mut f| f.write_all(cfg.to_string().as_bytes()))
                .is_ok()
        };
        #[cfg(not(unix))]
        let written = std::fs::write(&path, cfg.to_string()).is_ok();
        persisted = if written {
            if is_zh() {
                format!("✅ 远程形态已持久化 → {}（钩子干净环境可解析）", path.display())
            } else {
                format!("✅ Remote config persisted -> {} (resolvable by hooks in clean env)", path.display())
            }
        } else {
            t(
                "⚠️ Failed to persist client.json (hooks require env fallback)",
                "⚠️ client.json 持久化失败（钩子需 env 兜底）",
            )
            .into()
        };
    }
    if tool == "none" {
        if remote { println!("{persisted}"); }
        else {
            println!(
                "{}",
                t(
                    "(Local mode requires no persistence; --tool none skips host wiring)",
                    "（本机形态无需持久化；--tool none 跳过宿主接线）",
                )
            );
        }
        return;
    }
    let tools: Vec<&str> = if tool == "all" { HOSTS.to_vec() } else { vec![tool] };
    // 步骤输出声明当前档位（core=8 工具 / full=51 工具）
    let n_tools = if profile == "core" { "8" } else { "51" };
    if is_zh() {
        println!("✅ MCP 档位：{}（{} 工具）", profile, n_tools);
    } else {
        println!("✅ MCP profile: {} ({} tools)", profile, n_tools);
    }
    for t_name in tools {
        let steps = match t_name {
            "zcode" => setup_zcode(&server, &token, a.opt("agents"), profile, skills_block),
            "codex" => setup_codex(&server, &token, profile, skills_block),
            "claude_code" => setup_claude_code(&server, &token, profile, skills_block),
            "cursor" => setup_cursor(&server, &token, profile, skills_block),
            "gemini_cli" => setup_gemini(&server, &token, profile, skills_block),
            "opencode" => setup_opencode(&server, &token, profile, skills_block),
            "windsurf" => setup_windsurf(&server, &token, profile, skills_block),
            "antigravity" => setup_antigravity(&server, &token, profile, skills_block),
            _ => setup_openclaw(&server, skills_block),
        };
        println!("── {t_name} ──");
        for s in steps { println!("{s}"); }
    }
    if !persisted.is_empty() { println!("{persisted}"); }
    if is_zh() {
        println!("── 完成（DoD 与恢复表见 {server}/skill.md；宿主须重启加载 MCP 与钩子）──");
    } else {
        println!("── Done (see {server}/skill.md for DoD & recovery; restart host to load MCP & hooks) ──");
    }
}

/// /mcp 验证请求头构造（纯函数）——内核 /mcp 的
/// Authorization Bearer 走 tokens.json 身份池，setup 链路的凭据是机器 cli_token，
/// 持 Bearer 必 401（实测 Bearer 401 / x-shutong-key 200）——此前验证头张冠李戴，
/// 写对的 MCP 配置被自家验证误报「令牌无效或内核旧版」。验证头必须与 setup 写进
/// zcode（headers.x-shutong-key）/codex 等（ST_SHUTONG_TOKEN）宿主配置的协议一致。
fn mcp_verify_header(token: &str) -> (&'static str, String) {
    ("x-shutong-key", token.to_string())
}

fn setup_zcode(server: &str, token: &str, agents_override: Option<&str>, profile: &str, skills_block: &str) -> Vec<String> {
    let mut steps = vec![];
    let home = std::env::var("HOME").unwrap_or_default();
    let cfg_path = std::path::Path::new(&home).join(".zcode/cli/config.json");
    if !cfg_path.exists() {
        return vec![if is_zh() {
            format!("⚠️ {} 不存在（ZCode 未安装？）", cfg_path.display())
        } else {
            format!("⚠️ {} does not exist (ZCode not installed?)", cfg_path.display())
        }];
    }
    backup_file(&cfg_path);
    let mut cfg: Value = std::fs::read_to_string(&cfg_path).ok()
        .and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(json!({}));
    // MCP：type 必须写 "http"（ZCode 配置模式严格枚举 stdio/http/sse）。
    // 历史注： 时代 streamableHttp 才通/http 不生效；ZCode 3.14.5 起
    // 校验翻转，streamableHttp 被判 Invalid discriminator 静默丢弃（config.mcp_server.skipped，
    // CLI 日志观测表明），http 为唯一合法值。空令牌不写 MCP（写了必 401）——钩子/指令照装，令牌到位后重跑即可。
    let mut mcp_written = false;
    // url 用 localhost（系统代理例外普遍含 localhost，127.0.0.1 常被劫走）；
    // 头用机器令牌 x-shutong-key（随 ~/.shutong/cli_token 镜像自愈，替代易失联的 sync Bearer）。
    // 令牌来源用 setup_cmd 传入的 token（--token > cli_token 链 > tokens.json 兜底）——
    // 原实现 cli_token.unwrap_or(token) 让本机旧镜像反压显式 --token，验证用新值、运行时旧值。
    let mcp_token = token.to_string();
    if !mcp_token.is_empty() {
        // 索引赋值前形态守卫（"mcp": true 之类的合法 JSON 会 panic）
        expect_object(&cfg["mcp"], t("key \"mcp\"", "「mcp」键"));
        expect_object(&cfg["mcp"]["servers"], t("key \"mcp.servers\"", "「mcp.servers」键"));
        let local_server = if server.contains("127.0.0.1") { server.replace("127.0.0.1", "localhost") } else { server.to_string() };
        let mut headers = json!({"x-shutong-key": mcp_token});
        // core 档追加 x-st-mcp-profile 头（full/缺省不写并清残留）
        apply_profile_headers(&mut headers, profile);
        cfg["mcp"]["servers"]["shutong"] = json!({
            "type": "http",
            "url": format!("{local_server}/mcp"),
            "headers": headers
        });
        mcp_written = true;
    }
    // 钩子：enabled 必须显式 true（配置文件钩子默认关）；三事件接线（对齐既有三钩子）
    // hooks 键形态守卫（"hooks": true 被用户手改成布尔很现实）
    expect_object(&cfg["hooks"], t("key \"hooks\"", "「hooks」键"));
    cfg["hooks"]["enabled"] = json!(true);
    expect_object(&cfg["hooks"]["events"], t("key \"hooks.events\"", "「hooks.events」键"));
    match st_cli_exe_path() {
        Some(exe) => {
            let wired = wire_zcode_hook_events(&mut cfg["hooks"]["events"], &exe);
            std::fs::write(&cfg_path, pretty(&cfg)).unwrap_or_else(|e| {
                die(&if is_zh() {
                    format!("写配置失败: {e}")
                } else {
                    format!("Failed to write config: {e}")
                })
            });
            let mig_suffix = t(" (migrated)", "（旧形态已迁移）");
            let hooks_desc = wired.iter().map(|(ev, mig)|
                format!("{ev}{}", if *mig { mig_suffix } else { "" })).collect::<Vec<_>>().join("/");
            if mcp_written {
                if is_zh() {
                    steps.push(format!("✅ MCP + 钩子[{hooks_desc}] → {}", cfg_path.display()));
                } else {
                    steps.push(format!("✅ MCP + hooks[{hooks_desc}] -> {}", cfg_path.display()));
                }
            } else if is_zh() {
                steps.push(format!("⚠️ 令牌未取到，MCP 未写（--token 或 ST_HOME 提供）；钩子[{hooks_desc}] → {}",
                    cfg_path.display()));
            } else {
                steps.push(format!("⚠️ No token found, MCP skipped (provide --token or ST_HOME); hooks[{hooks_desc}] -> {}",
                    cfg_path.display()));
            }
        }
        None => {
            std::fs::write(&cfg_path, pretty(&cfg)).unwrap_or_else(|e| {
                die(&if is_zh() {
                    format!("写配置失败: {e}")
                } else {
                    format!("Failed to write config: {e}")
                })
            });
            steps.push(t(
                "⚠️ st-cli executable path unavailable (missing in App bin and current_exe failed), hooks not wired",
                "⚠️ st-cli 路径不可得（App bin 无且 current_exe 失败），钩子未接",
            ).into());
        }
    }
    restrict_0600(&cfg_path); // 评审 B-I7：config.json 已含 x-shutong-key 令牌头
    // AGENTS.md：默认用户级 ~/.zcode/AGENTS.md，--agents 可指工作区
    let agents = match agents_override {
        Some(p) => std::path::PathBuf::from(p),
        None => std::path::Path::new(&home).join(".zcode/AGENTS.md"),
    };
    let old = std::fs::read_to_string(&agents).unwrap_or_default();
    backup_file(&agents); // 评审 B-I8：md 写前备份补全（本文件红线「写前备份」，此前六处 md 漏做）
    std::fs::create_dir_all(agents.parent().unwrap_or(&agents)).ok();
    std::fs::write(&agents, inject_managed_block(&old, skills_block))
        .unwrap_or_else(|e| {
            die(&if is_zh() {
                format!("写 AGENTS.md 失败: {e}")
            } else {
                format!("Failed to write AGENTS.md: {e}")
            })
        });
    if is_zh() {
        steps.push(format!("✅ 指令区块 → {}", agents.display()));
    } else {
        steps.push(format!("✅ Instructions block -> {}", agents.display()));
    }
    // 验证：/mcp tools/list
    if token.is_empty() {
        steps.push(t(
            "⚠️ Skipped /mcp verification: no token (provide via `st-cli token add` or --token)",
            "⚠️ 跳过 /mcp 验证：无令牌（st-cli token add 或 --token 提供）",
        ).into());
    } else {
        // 验证头与写进宿主配置的协议一致
        // （x-shutong-key）——内核 /mcp 的 Bearer 头走 tokens.json 身份池，
        // 机器 cli_token 持 Bearer 必 401（实测 Bearer 401 / x-shutong-key 200）
        let (hdr, hv) = mcp_verify_header(token);
        let resp = client().post(format!("{server}/mcp"))
            .header(hdr, hv)
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})).send();
        match resp {
            Ok(r) if r.status().is_success() => {
                let v: Value = r.json().unwrap_or(json!({}));
                let n = v["result"]["tools"].as_array().map(|a| a.len()).unwrap_or(0);
                if n > 0 {
                    if is_zh() {
                        steps.push(format!("✅ 验证：/mcp tools/list 可见 {n} 个工具"));
                    } else {
                        steps.push(format!("✅ Verified: /mcp tools/list exposes {n} tools"));
                    }
                } else if is_zh() {
                    steps.push(format!("⚠️ 验证：tools/list 应答异常 → {v}"));
                } else {
                    steps.push(format!("⚠️ Verification: unexpected tools/list response -> {v}"));
                }
            }
            Ok(r) => {
                if is_zh() {
                    steps.push(format!("⚠️ 验证：/mcp HTTP {} —— 令牌无效或内核旧版", r.status()));
                } else {
                    steps.push(format!("⚠️ Verification: /mcp HTTP {} — invalid token or outdated kernel", r.status()));
                }
            }
            Err(e) => {
                if is_zh() {
                    steps.push(format!("⚠️ 验证：内核不可达（{e}）——书童 App 在跑吗？"));
                } else {
                    steps.push(format!("⚠️ Verification: kernel unreachable ({e}) — is Shutong App running?"));
                }
            }
        }
    }
    steps
}

fn setup_codex(server: &str, token: &str, profile: &str, skills_block: &str) -> Vec<String> {
    let mut steps = vec![];
    let home = std::env::var("HOME").unwrap_or_default();
    let codex_dir = std::path::Path::new(&home).join(".codex");
    if !codex_dir.exists() {
        return vec![t(
            "⚠️ ~/.codex does not exist (Codex not installed?)",
            "⚠️ ~/.codex 不存在（Codex 未安装？）",
        ).into()];
    }
    // MCP：config.toml stdio 节（codex 各版本通吃）
    let toml_path = codex_dir.join("config.toml");
    let old = std::fs::read_to_string(&toml_path).unwrap_or_default();
    if !old.is_empty() { backup_file(&toml_path); }
    match st_mcp_path() {
        Some(bin) => {
            let local = server.replace("127.0.0.1", "localhost");
            // 令牌用 setup_cmd 统一链的 token（原 cli_token 无视显式 --token）
            let tok = token.to_string();
            // env 键值行走 codex_env_kv 纯函数（core 追加 ST_MCP_PROFILE 行，
            // full/缺省不含——整节替换天然清除旧残留）
            let body = format!("command = \"{bin}\"\nargs = []\n\n[mcp_servers.shutong.env]\n{}",
                codex_env_kv(&local, &tok, profile));
            let new = upsert_toml_section(&old, "[mcp_servers.shutong]", &body);
            // 0600 先建后写（含机器令牌，无默认权限半程窗口；幂等重写）
            write_secret_0600(&toml_path, &new)
                .unwrap_or_else(|e| die(&if is_zh() {
                    format!("写 config.toml 失败: {e}")
                } else {
                    format!("Failed to write config.toml: {e}")
                }));
            steps.push(format!("✅ MCP(stdio {bin}) → {}", toml_path.display()));
        }
        None => steps.push(t(
            "⚠️ st-mcp binary missing (not in App bin directory) — MCP skipped, only hooks/instructions installed; reinstall Shutong App to get it",
            "⚠️ st-mcp 二进制缺失（App bin 目录没有）——MCP 跳过，仅装钩子/指令；重装书童 App 可得",
        ).into()),
    }
    // Stop 钩子：codex hooks.json 外层是 {hooks:{Event:[...]}}（无 enabled 门，官方默认启用）
    let hooks_path = codex_dir.join("hooks.json");
    let old_hooks = std::fs::read_to_string(&hooks_path).unwrap_or_default();
    let mut hv: Value = if old_hooks.trim().is_empty() { json!({"hooks": {}}) } else {
        serde_json::from_str(&old_hooks).unwrap_or_else(|e| die(&if is_zh() {
            format!("hooks.json 解析失败（人工修复后重试，备份在 .bak-shutong）: {e}")
        } else {
            format!("Failed to parse hooks.json (fix manually and retry, backup at .bak-shutong): {e}")
        })) };
    expect_object(&hv["hooks"], t("hooks.json key \"hooks\"", "hooks.json「hooks」键")); // 评审 B-I5
    if !old_hooks.trim().is_empty() { backup_file(&hooks_path); }
    // 三事件接线（官方 hooks 规范 13 事件，此前误判「codex 只有 Stop」）——
    // SessionStart 注入简报+规则栈 / UserPromptSubmit 触发词召回 / Stop 归档。
    // marker 迁移旧 Stop 单钩子形态（marker "--event Stop" 命中旧组）
    match st_cli_exe_path() {
        Some(exe) => {
            let mut migrated_any = false;
            for (ev, sec) in [("SessionStart", 15u64), ("UserPromptSubmit", 15), ("Stop", 25)] {
                let ctx = if ev == "Stop" { None } else { Some(6000u32) };
                let g = hook_group_codex(&exe, ev, "codex", sec, ctx);
                // Stop 的 marker 额外含 session_autoimport：首批 curl 形态 command
                // 不含 "--event Stop"，靠 URL 路径命中迁移
                let mut markers = vec![format!("--event {ev}")];
                if ev == "Stop" { markers.push("session_autoimport".into()); }
                let refs: Vec<&str> = markers.iter().map(String::as_str).collect();
                if upsert_event_group(&mut hv["hooks"], ev, g, &refs) {
                    migrated_any = true;
                }
            }
            std::fs::write(&hooks_path, pretty(&hv)).unwrap_or_else(|e| die(&if is_zh() {
                format!("写 hooks.json 失败: {e}")
            } else {
                format!("Failed to write hooks.json: {e}")
            }));
            if is_zh() {
                steps.push(format!("✅ 三钩子[SessionStart/UserPromptSubmit/Stop]{} → {}",
                    if migrated_any { "（旧形态已迁移）" } else { "" }, hooks_path.display()));
                steps.push("ⓘ 首次接线须在 Codex 内跑一次 /hooks 审核信任新钩子（否则不会触发）".into());
            } else {
                steps.push(format!("✅ 3 hooks [SessionStart/UserPromptSubmit/Stop]{} -> {}",
                    if migrated_any { " (migrated)" } else { "" }, hooks_path.display()));
                steps.push("ⓘ On first setup, run /hooks in Codex once to trust the new hooks".into());
            }
        }
        None => steps.push(t(
            "⚠️ st-cli path unavailable, codex hooks left unchanged",
            "⚠️ st-cli 路径不可得，codex 钩子保持原样",
        ).into()),
    }
    // AGENTS.md 全局指令
    let agents = codex_dir.join("AGENTS.md");
    let old = std::fs::read_to_string(&agents).unwrap_or_default();
    backup_file(&agents); // 评审 B-I8
    std::fs::write(&agents, inject_managed_block(&old, skills_block))
        .unwrap_or_else(|e| die(&if is_zh() {
            format!("写 AGENTS.md 失败: {e}")
        } else {
            format!("Failed to write AGENTS.md: {e}")
        }));
    if is_zh() {
        steps.push(format!("✅ 指令区块 → {}", agents.display()));
    } else {
        steps.push(format!("✅ Instructions block -> {}", agents.display()));
    }
    // 验证：内核可达（stdio 由 codex 拉起时自证）
    match client().get(format!("{server}/api/stats")).send() {
        Ok(r) if r.status().is_success() => steps.push(t(
            "✅ Verified: kernel reachable (/api/stats)",
            "✅ 验证：内核可达（/api/stats）",
        ).into()),
        Ok(r) => steps.push(if is_zh() {
            format!("⚠️ 验证：/api/stats HTTP {}", r.status())
        } else {
            format!("⚠️ Verification: /api/stats HTTP {}", r.status())
        }),
        Err(e) => steps.push(if is_zh() {
            format!("⚠️ 验证：内核不可达（{e}）")
        } else {
            format!("⚠️ Verification: kernel unreachable ({e})")
        }),
    }
    steps
}


fn st_mcp_path() -> Option<String> {
    if let Ok(home) = std::env::var("HOME") {
        let p = std::path::Path::new(&home)
            .join("Library/Application Support/com.shutong.desktop/bin/st-mcp");
        if p.exists() { return Some(p.to_string_lossy().to_string()); }
    }
    None
}

// ── setup 四宿主（claude_code/cursor/gemini_cli/openclaw， 对齐 zcode/codex 三件套形态）──

fn setup_claude_code(server: &str, token: &str, profile: &str, skills_block: &str) -> Vec<String> {
    let home = std::env::var("HOME").unwrap_or_default();
    let claude = std::path::Path::new(&home).join(".claude");
    if !claude.exists() {
        return vec![t(
            "⚠️ ~/.claude does not exist (Claude Code not installed?)",
            "⚠️ ~/.claude 不存在（Claude Code 未安装？）",
        ).into()];
    }
    let mut steps = vec![];
    let md = claude.join("CLAUDE.md");
    let old = std::fs::read_to_string(&md).unwrap_or_default();
    backup_file(&md); // 评审 B-I8
    std::fs::write(&md, inject_managed_block(&old, skills_block))
        .unwrap_or_else(|e| die(&if is_zh() {
            format!("写 CLAUDE.md 失败: {e}")
        } else {
            format!("Failed to write CLAUDE.md: {e}")
        }));
    if is_zh() {
        steps.push(format!("✅ 指令区块 → {}", md.display()));
    } else {
        steps.push(format!("✅ Instructions block -> {}", md.display()));
    }
    if let Some(exe) = st_cli_exe_path() {
        let hooks_path = claude.join("hooks.json");
        let old_hooks = std::fs::read_to_string(&hooks_path).unwrap_or_default();
        if !old_hooks.trim().is_empty() { backup_file(&hooks_path); }
        let mut hv: Value = if old_hooks.trim().is_empty() { json!({"hooks": {}}) } else {
            serde_json::from_str(&old_hooks).unwrap_or_else(|e| die(&if is_zh() {
                format!("hooks.json 解析失败（人工修复后重试）: {e}")
            } else {
                format!("Failed to parse hooks.json (fix manually and retry): {e}")
            })) };
        expect_object(&hv["hooks"], t("hooks.json key \"hooks\"", "hooks.json「hooks」键")); // 评审 B-I5
        // marker 含旧接线工具时代遗留形态（.venv briefing / echo session_end）——一次迁移
        for (ev, matcher, sec, legacy) in [
                ("SessionStart", "startup|clear|compact", 15u64, "shutong briefing"),
                ("UserPromptSubmit", ".*", 15, ""),
                ("Stop", ".*", 25, "echo 'session_end'")] {
            // 接线必须带 --tool claude_code——hook 侧缺省归档 zcode 会话，
            // claude_code 会话永不归档（旧形态 marker "--event {ev}" 仍命中，重跑自动迁移）
            let g = json!({"matcher": matcher, "hooks": [{"type": "command",
                "command": format!("\"{exe}\" hook --event {ev} --tool claude_code"), "timeout": sec}]});
            let mut markers = vec![format!("--event {ev}")];
            if !legacy.is_empty() { markers.push(legacy.to_string()); }
            let refs: Vec<&str> = markers.iter().map(String::as_str).collect();
            upsert_event_group(&mut hv["hooks"], ev, g, &refs);
        }
        std::fs::write(&hooks_path, pretty(&hv)).unwrap_or_else(|e| die(&if is_zh() {
            format!("写 hooks.json 失败: {e}")
        } else {
            format!("Failed to write hooks.json: {e}")
        }));
        if is_zh() {
            steps.push(format!("✅ 三钩子 → {}", hooks_path.display()));
        } else {
            steps.push(format!("✅ 3 hooks -> {}", hooks_path.display()));
        }
    }
    if let Some(bin) = st_mcp_path() {
        let cj = std::path::Path::new(&home).join(".claude.json");
        if cj.exists() { backup_file(&cj); }
        let mut v: Value = std::fs::read_to_string(&cj).ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok()).unwrap_or(json!({}));
        expect_object(&v["mcpServers"], t(".claude.json key \"mcpServers\"", ".claude.json「mcpServers」键")); // 评审 B-I5
        let mut env = json!({
                    "ST_MCP_BASE": server.replace("127.0.0.1", "localhost"),
                    "ST_SHUTONG_TOKEN": token}); // 评审 A-I2：统一链 token
        apply_profile_env(&mut env, profile); // U2：core 档 env 追加 ST_MCP_PROFILE（full/缺省清残留）
        v["mcpServers"]["shutong"] = json!({"command": bin, "args": [], "env": env});
        // 0600 先建后写（含机器令牌，无默认权限半程窗口；幂等重写）
        write_secret_0600(&cj, &pretty(&v))
            .unwrap_or_else(|e| die(&if is_zh() {
                format!("写 .claude.json 失败: {e}")
            } else {
                format!("Failed to write .claude.json: {e}")
            }));
        steps.push(format!("✅ MCP(stdio) → {}", cj.display()));
    }
    steps
}

fn setup_cursor(server: &str, token: &str, profile: &str, skills_block: &str) -> Vec<String> {
    let home = std::env::var("HOME").unwrap_or_default();
    let cursor = std::path::Path::new(&home).join(".cursor");
    if !cursor.exists() {
        return vec![t(
            "⚠️ ~/.cursor does not exist (Cursor not installed?)",
            "⚠️ ~/.cursor 不存在（Cursor 未安装？）",
        ).into()];
    }
    let mut steps = vec![];
    if let Some(bin) = st_mcp_path() {
        let mcp = cursor.join("mcp.json");
        if mcp.exists() { backup_file(&mcp); } // 评审 B-I8：同辈（.claude.json/settings.json）都有备份
        let mut v: Value = std::fs::read_to_string(&mcp).ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok()).unwrap_or(json!({"mcpServers": {}}));
        expect_object(&v["mcpServers"], t("mcp.json key \"mcpServers\"", "mcp.json「mcpServers」键")); // 评审 B-I5
        let mut env = json!({
                    "ST_MCP_BASE": server.replace("127.0.0.1", "localhost"),
                    "ST_SHUTONG_TOKEN": token}); // 评审 A-I2：统一链 token
        apply_profile_env(&mut env, profile); // U2：core 档 env 追加 ST_MCP_PROFILE（full/缺省清残留）
        v["mcpServers"]["shutong"] = json!({"command": bin, "args": [], "env": env});
        // 0600 先建后写（含机器令牌，无默认权限半程窗口；幂等重写）
        write_secret_0600(&mcp, &pretty(&v))
            .unwrap_or_else(|e| die(&if is_zh() {
                format!("写 mcp.json 失败: {e}")
            } else {
                format!("Failed to write mcp.json: {e}")
            }));
        steps.push(format!("✅ MCP(stdio) → {}", mcp.display()));
    }
    let rules = std::path::Path::new(&home).join(".cursorrules");
    let old = std::fs::read_to_string(&rules).unwrap_or_default();
    backup_file(&rules); // 评审 B-I8
    std::fs::write(&rules, inject_managed_block(&old, skills_block))
        .unwrap_or_else(|e| die(&if is_zh() {
            format!("写 .cursorrules 失败: {e}")
        } else {
            format!("Failed to write .cursorrules: {e}")
        }));
    if is_zh() {
        steps.push(format!("✅ 指令区块 → {}", rules.display()));
    } else {
        steps.push(format!("✅ Instructions block -> {}", rules.display()));
    }
    steps
}

fn setup_gemini(server: &str, token: &str, profile: &str, skills_block: &str) -> Vec<String> {
    let home = std::env::var("HOME").unwrap_or_default();
    let gemini = std::path::Path::new(&home).join(".gemini");
    if !gemini.exists() {
        return vec![t(
            "⚠️ ~/.gemini does not exist (Gemini CLI not installed?)",
            "⚠️ ~/.gemini 不存在（Gemini CLI 未安装？）",
        ).into()];
    }
    let mut steps = vec![];
    if let Some(bin) = st_mcp_path() {
        let settings = gemini.join("settings.json");
        let mut v: Value = std::fs::read_to_string(&settings).ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok()).unwrap_or(json!({}));
        expect_object(&v["mcpServers"], t("settings.json key \"mcpServers\"", "settings.json「mcpServers」键")); // 评审 B-I5
        let mut env = json!({
                    "ST_MCP_BASE": server.replace("127.0.0.1", "localhost"),
                    "ST_SHUTONG_TOKEN": token}); // 评审 A-I2：统一链 token
        apply_profile_env(&mut env, profile); // U2：core 档 env 追加 ST_MCP_PROFILE（full/缺省清残留）
        v["mcpServers"]["shutong"] = json!({"command": bin, "args": [], "env": env});
        if settings.exists() { backup_file(&settings); }
        // 0600 先建后写（含机器令牌，无默认权限半程窗口；幂等重写）
        write_secret_0600(&settings, &pretty(&v))
            .unwrap_or_else(|e| die(&if is_zh() {
                format!("写 settings.json 失败: {e}")
            } else {
                format!("Failed to write settings.json: {e}")
            }));
        steps.push(format!("✅ MCP(stdio) → {}", settings.display()));
    }
    let md = gemini.join("GEMINI.md");
    let old = std::fs::read_to_string(&md).unwrap_or_default();
    backup_file(&md); // 评审 B-I8
    std::fs::write(&md, inject_managed_block(&old, skills_block))
        .unwrap_or_else(|e| die(&if is_zh() {
            format!("写 GEMINI.md 失败: {e}")
        } else {
            format!("Failed to write GEMINI.md: {e}")
        }));
    if is_zh() {
        steps.push(format!("✅ 指令区块 → {}", md.display()));
    } else {
        steps.push(format!("✅ Instructions block -> {}", md.display()));
    }
    steps
}

fn setup_openclaw(_server: &str, skills_block: &str) -> Vec<String> {
    let home = std::env::var("HOME").unwrap_or_default();
    let ws = std::path::Path::new(&home).join(".openclaw/workspace");
    if !ws.exists() {
        return vec![t(
            "⚠️ ~/.openclaw/workspace does not exist (OpenClaw not installed?)",
            "⚠️ ~/.openclaw/workspace 不存在（OpenClaw 未安装？）",
        ).into()];
    }
    let md = ws.join("AGENTS.md");
    let old = std::fs::read_to_string(&md).unwrap_or_default();
    backup_file(&md); // 评审 B-I8
    std::fs::write(&md, inject_managed_block(&old, skills_block))
        .unwrap_or_else(|e| die(&if is_zh() {
            format!("写 AGENTS.md 失败: {e}")
        } else {
            format!("Failed to write AGENTS.md: {e}")
        }));
    if is_zh() {
        vec![format!("✅ 指令区块 → {}（MCP 走 OpenClaw 已有注册）", md.display())]
    } else {
        vec![format!("✅ Instructions block -> {} (MCP uses existing OpenClaw registration)", md.display())]
    }
}

/// Shared idempotent helper for JSON `mcpServers` hosts + managed instruction file.
fn setup_mcp_json_and_md(
    host_dir: &std::path::Path,
    missing_msg: &str,
    mcp_filename: &str,
    md_path: &std::path::Path,
    server: &str,
    token: &str,
    profile: &str,
    skills_block: &str,
) -> Vec<String> {
    if !host_dir.exists() {
        return vec![missing_msg.to_string()];
    }
    let mut steps = vec![];
    if let Some(bin) = st_mcp_path() {
        let mcp = host_dir.join(mcp_filename);
        if mcp.exists() { backup_file(&mcp); }
        let mut v: Value = std::fs::read_to_string(&mcp)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .unwrap_or(json!({"mcpServers": {}}));
        let key_desc = if is_zh() {
            format!("{mcp_filename}「mcpServers」键")
        } else {
            format!("{mcp_filename} key \"mcpServers\"")
        };
        expect_object(&v["mcpServers"], &key_desc);
        let mut env = json!({
            "ST_MCP_BASE": server.replace("127.0.0.1", "localhost"),
            "ST_SHUTONG_TOKEN": token
        });
        apply_profile_env(&mut env, profile);
        v["mcpServers"]["shutong"] = json!({"command": bin, "args": [], "env": env});
        write_secret_0600(&mcp, &pretty(&v))
            .unwrap_or_else(|e| die(&format!("write {mcp_filename} failed: {e}")));
        steps.push(format!("✅ MCP(stdio) → {}", mcp.display()));
    }
    let old = std::fs::read_to_string(md_path).unwrap_or_default();
    if md_path.exists() { backup_file(md_path); }
    std::fs::write(md_path, inject_managed_block(&old, skills_block))
        .unwrap_or_else(|e| die(&format!("write {} failed: {e}", md_path.display())));
    if is_zh() {
        steps.push(format!("✅ 指令区块 → {}", md_path.display()));
    } else {
        steps.push(format!("✅ Instructions block -> {}", md_path.display()));
    }
    steps
}

/// Write Shutong's portable lifecycle `hooks.json` descriptor (matching the `claude_code`/`codex`
/// schema used by `st-cli hook --event ... --tool ...`) idempotently for hook-compatible runners.
fn wire_host_hooks_json(hooks_path: &std::path::Path, tool: &str) -> Result<String, String> {
    let exe = st_cli_exe_path().unwrap_or_else(|| "st-cli".to_string());
    let old_hooks = std::fs::read_to_string(hooks_path).unwrap_or_default();
    if !old_hooks.trim().is_empty() {
        backup_file(hooks_path);
    }
    let mut hv: Value = if old_hooks.trim().is_empty() {
        json!({"hooks": {}})
    } else {
        serde_json::from_str(&old_hooks)
            .map_err(|e| format!("{} parse failed: {e}", hooks_path.display()))?
    };
    expect_object(&hv["hooks"], t("hooks.json key \"hooks\"", "hooks.json「hooks」键"));
    for (ev, matcher, sec) in [
        ("SessionStart", "startup|clear|compact", 15u64),
        ("UserPromptSubmit", ".*", 15u64),
        ("Stop", ".*", 25u64),
    ] {
        let g = json!({
            "matcher": matcher,
            "hooks": [{
                "type": "command",
                "command": format!("\"{exe}\" hook --event {ev} --tool {tool}"),
                "timeout": sec
            }]
        });
        let marker = format!("--event {ev}");
        upsert_event_group(&mut hv["hooks"], ev, g, &[&marker]);
    }
    std::fs::write(hooks_path, pretty(&hv))
        .map_err(|e| format!("write {} failed: {e}", hooks_path.display()))?;
    if is_zh() {
        Ok(format!("✅ 三钩子 → {}", hooks_path.display()))
    } else {
        Ok(format!("✅ 3 hooks -> {}", hooks_path.display()))
    }
}

fn setup_opencode(server: &str, token: &str, profile: &str, skills_block: &str) -> Vec<String> {
    let home = std::env::var("HOME").unwrap_or_default();
    let dir = std::path::Path::new(&home).join(".config").join("opencode");
    if !dir.exists() {
        return vec![t(
            "⚠️ ~/.config/opencode does not exist (OpenCode not installed?)",
            "⚠️ ~/.config/opencode 不存在（OpenCode 未安装？）",
        ).to_string()];
    }
    let mut steps = vec![];
    if let Some(bin) = st_mcp_path() {
        let mcp = dir.join("opencode.json");
        if mcp.exists() { backup_file(&mcp); }
        let mut v: Value = std::fs::read_to_string(&mcp)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .unwrap_or(json!({"mcp": {}}));
        expect_object(&v["mcp"], t("opencode.json key \"mcp\"", "opencode.json「mcp」键"));
        let mut env = json!({
            "ST_MCP_BASE": server.replace("127.0.0.1", "localhost"),
            "ST_SHUTONG_TOKEN": token
        });
        apply_profile_env(&mut env, profile);
        v["mcp"]["shutong"] = json!({
            "type": "local",
            "command": [bin],
            "environment": env
        });
        write_secret_0600(&mcp, &pretty(&v))
            .unwrap_or_else(|e| die(&format!("write opencode.json failed: {e}")));
        steps.push(format!("✅ MCP(local) → {}", mcp.display()));
    }
    let md_path = dir.join("AGENTS.md");
    let old = std::fs::read_to_string(&md_path).unwrap_or_default();
    if md_path.exists() { backup_file(&md_path); }
    std::fs::write(&md_path, inject_managed_block(&old, skills_block))
        .unwrap_or_else(|e| die(&format!("write {} failed: {e}", md_path.display())));
    if is_zh() {
        steps.push(format!("✅ 指令区块 → {}", md_path.display()));
    } else {
        steps.push(format!("✅ Instructions block -> {}", md_path.display()));
    }
    match wire_host_hooks_json(&dir.join("hooks.json"), "opencode") {
        Ok(msg) => steps.push(msg),
        Err(e) => steps.push(format!("⚠️ {e}")),
    }
    steps
}

fn setup_windsurf(server: &str, token: &str, profile: &str, skills_block: &str) -> Vec<String> {
    let home = std::env::var("HOME").unwrap_or_default();
    let dir = std::path::Path::new(&home).join(".codeium").join("windsurf");
    let rules = std::path::Path::new(&home).join(".windsurfrules");
    let mut steps = setup_mcp_json_and_md(
        &dir,
        t(
            "⚠️ ~/.codeium/windsurf does not exist (Windsurf not installed?)",
            "⚠️ ~/.codeium/windsurf 不存在（Windsurf 未安装？）",
        ),
        "mcp_config.json",
        &rules,
        server,
        token,
        profile,
        skills_block,
    );
    if dir.exists() {
        match wire_host_hooks_json(&dir.join("hooks.json"), "windsurf") {
            Ok(msg) => steps.push(msg),
            Err(e) => steps.push(format!("⚠️ {e}")),
        }
    }
    steps
}

fn setup_antigravity(server: &str, token: &str, profile: &str, skills_block: &str) -> Vec<String> {
    let home = std::env::var("HOME").unwrap_or_default();
    let dir = std::path::Path::new(&home).join(".gemini").join("antigravity");
    let mut steps = setup_mcp_json_and_md(
        &dir,
        t(
            "⚠️ ~/.gemini/antigravity does not exist (Antigravity not installed?)",
            "⚠️ ~/.gemini/antigravity 不存在（Antigravity 未安装？）",
        ),
        "mcp_config.json",
        &dir.join("AGENTS.md"),
        server,
        token,
        profile,
        skills_block,
    );
    if dir.exists() {
        match wire_host_hooks_json(&dir.join("hooks.json"), "antigravity") {
            Ok(msg) => steps.push(msg),
            Err(e) => steps.push(format!("⚠️ {e}")),
        }
    }
    steps
}

// 原 r13_21_setup_tests 中测本模块接线原语的三条（钩子格式化四条随函数移入 hook.rs）
#[cfg(test)]
mod r13_21_setup_tests {
    use super::*;

    #[test]
    fn managed_block_inject_idempotent() {
        let block = "<!-- SHUTONG:INTEGRATION:START -->\n规则A\n<!-- SHUTONG:INTEGRATION:END -->";
        // 全新文件：尾追加
        let fresh = inject_managed_block("# 项目说明\n已有内容", block);
        assert!(fresh.starts_with("# 项目说明\n已有内容"));
        assert!(fresh.contains(block));
        // 重复注入：整块替换不叠加，区块外内容不动
        let again = inject_managed_block(&format!("# 项目说明\n已有内容\n\n{}\n\n尾部其他规则\n", block), block);
        assert_eq!(again.matches("SHUTONG:INTEGRATION:START").count(), 1, "标记不得重复");
        assert!(again.contains("尾部其他规则"));
        assert!(again.starts_with("# 项目说明"));
        // 区块内容更新时替换生效
        let block2 = "<!-- SHUTONG:INTEGRATION:START -->\n规则B（新版）\n<!-- SHUTONG:INTEGRATION:END -->";
        let updated = inject_managed_block(&fresh, block2);
        assert!(updated.contains("规则B（新版）"));
        assert!(!updated.contains("规则A"));
    }

    #[test]
    fn managed_block_end_marker_missing_keeps_content() {
        // 回归：只有 START 没有 END（写盘中断/手工残缺）——残缺内容不得被静默丢弃
        let block = "<!-- SHUTONG:INTEGRATION:START -->\n规则A\n<!-- SHUTONG:INTEGRATION:END -->";
        let broken = "# 标题\n\n<!-- SHUTONG:INTEGRATION:START -->\n残缺区块内的既有内容\n";
        let out = inject_managed_block(broken, block);
        assert!(out.contains("残缺区块内的既有内容"), "END 缺失时 START 后内容必须保留: {out}");
        assert_eq!(out.matches("SHUTONG:INTEGRATION:START").count(), 1, "只留一个新区块");
        assert!(out.contains("规则A"));
        assert!(out.starts_with("# 标题"), "区块外前文不动");
    }

    #[test]
    fn toml_section_upsert_preserves_neighbors() {
        let toml = "notify = [\"x\"]\n\n[mcp_servers.node_repl]\ncommand = \"node\"\n\n[desktop]\nmode = \"queue\"\n";
        // 首次：追加到尾部，前文不动
        let v1 = upsert_toml_section(toml, "[mcp_servers.shutong]", "command = \"/bin/st-mcp\"\nargs = []");
        assert!(v1.starts_with("notify ="));
        assert!(v1.contains("[mcp_servers.node_repl]\ncommand = \"node\""));
        assert!(v1.contains("[desktop]\nmode = \"queue\""));
        assert!(v1.contains("[mcp_servers.shutong]\ncommand = \"/bin/st-mcp\""));
        // 二次（改路径）：整节替换，邻居节保留且不重复
        let v2 = upsert_toml_section(&v1, "[mcp_servers.shutong]", "command = \"/new/path\"\nargs = []");
        assert_eq!(v2.matches("[mcp_servers.shutong]").count(), 1);
        assert!(v2.contains("command = \"/new/path\""));
        assert!(!v2.contains("/bin/st-mcp"));
        assert!(v2.contains("[desktop]\nmode = \"queue\""), "后续节必须保留");
        assert_eq!(v2.matches("[mcp_servers.node_repl]").count(), 1, "前序节必须保留");
    }

    #[test]
    fn event_group_migration_and_isolation() {
        // 旧 curl Stop 组 + 他人组并存：curl 组迁移为 st-cli 组，他人组不动
        let mut events = serde_json::json!({"Stop": [
            {"matcher": ".*", "hooks": [{"type": "command",
                "command": "curl -s -m 15 -X POST \"http://x/api/session_autoimport?tool=zcode\" -o /dev/null", "timeout": 20}]},
            {"matcher": ".*", "hooks": [{"type": "command",
                "command": "\"/opt/py\" nmem-stop-save.py --event stop", "timeout": 40}]}
        ]});
        let g = hook_group_zcode("/Applications/App Support/bin/st-cli", "Stop", Some(".*"), 25000);
        let migrated = upsert_event_group(&mut events, "Stop", g, &["session_autoimport", "--event Stop"]);
        assert!(migrated, "旧 curl 组应被迁移");
        let arr = events["Stop"].as_array().unwrap();
        assert_eq!(arr.len(), 2, "curl 组替换为 1 新组，nmem 保留");
        assert!(arr.iter().any(|x| serde_json::to_string(x).unwrap().contains("nmem-stop-save")),
            "nmem 条目（--event stop 小写）不命中大写 marker，必须保留");
        assert!(arr.iter().any(|x| x["hooks"][0]["args"].as_array()
            .map(|a| a.contains(&serde_json::json!("Stop"))).unwrap_or(false)), "新 process 组 args 含 Stop");
        // 重跑：稳定态不再迁移，组数不增（幂等）
        let g2 = hook_group_zcode("/Applications/App Support/bin/st-cli", "Stop", Some(".*"), 25000);
        assert!(!upsert_event_group(&mut events, "Stop", g2, &["session_autoimport", "--event Stop"]));
        assert_eq!(events["Stop"].as_array().unwrap().len(), 2);
        // 全新事件：数组创建
        let mut fresh = serde_json::json!({});
        let g3 = hook_group_zcode("/bin/st-cli", "UserPromptSubmit", None, 15000);
        let _ignored = upsert_event_group(&mut fresh, "UserPromptSubmit", g3, &["--event UserPromptSubmit"]);
        assert_eq!(fresh["UserPromptSubmit"].as_array().unwrap().len(), 1);
        assert!(fresh["UserPromptSubmit"][0].get("matcher").is_none(), "UserPromptSubmit 组不带 matcher");
    }

    /// 含令牌文件先建后写 0600——新建即 0600（无默认权限半程
    /// 窗口）、重复写幂等、既有 0644 文件重写时先收紧再写
    #[test]
    #[cfg(unix)]
    fn secret_write_0600_no_window() {
        use std::os::unix::fs::PermissionsExt;
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos()).unwrap_or(0);
        let dir = std::env::temp_dir()
            .join(format!("st-t5-secret-{}-{}", std::process::id(), nanos));
        std::fs::create_dir_all(&dir).unwrap();
        // 新建：内容落盘即 0600
        let p = dir.join("config.toml");
        write_secret_0600(&p, "ST_SHUTONG_TOKEN = \"tok\"").unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "ST_SHUTONG_TOKEN = \"tok\"");
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        // 幂等重写：已存在（0600）文件内容更新、权限保持
        write_secret_0600(&p, "ST_SHUTONG_TOKEN = \"tok2\"").unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "ST_SHUTONG_TOKEN = \"tok2\"");
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        // 既有 0644 文件（宿主旧配置）：重写时先收紧再写内容
        let p2 = dir.join("pre.json");
        std::fs::write(&p2, "old").unwrap();
        std::fs::set_permissions(&p2, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_secret_0600(&p2, "{\"mcpServers\":{}}").unwrap();
        assert_eq!(std::fs::metadata(&p2).unwrap().permissions().mode() & 0o777, 0o600,
            "既有文件重写后须 0600（chmod 先于敏感内容落地）");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Windows 等价面：0600 权限位断言系 Unix 模型（Windows 为 ACL，无 POSIX
    /// mode 位，std 无跨平台收紧 API）→ 权限位/既有 0644 收紧路径显式 skip；
    /// 新建落盘与幂等重写的内容行为（write_secret_0600 Windows 分支=fs:write）等价保留
    #[test]
    #[cfg(windows)]
    fn secret_write_0600_no_window() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos()).unwrap_or(0);
        let dir = std::env::temp_dir()
            .join(format!("st-t5-secret-w-{}-{}", std::process::id(), nanos));
        std::fs::create_dir_all(&dir).unwrap();
        // 新建：内容落盘
        let p = dir.join("config.toml");
        write_secret_0600(&p, "ST_SHUTONG_TOKEN = \"tok\"").unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "ST_SHUTONG_TOKEN = \"tok\"");
        // 幂等重写：已存在文件内容更新
        write_secret_0600(&p, "ST_SHUTONG_TOKEN = \"tok2\"").unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "ST_SHUTONG_TOKEN = \"tok2\"");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn codex_three_event_group_shape() {
        // 对照官方 hooks 规范的三事件接线形态
        let g = hook_group_codex("/bin/st-cli", "SessionStart", "codex", 15, Some(6000));
        let h = &g["hooks"][0];
        assert_eq!(g["matcher"], json!(".*"));
        assert_eq!(h["type"], json!("command"));
        assert_eq!(h["timeout"], json!(15), "timeout 单位=秒（官方口径）");
        assert_eq!(h["additionalContextLimit"], json!(6000), "注入类事件带上下文限（官方默认 2500 token 不够 CJK）");
        assert!(h["command"].as_str().unwrap().contains("hook --event SessionStart --tool codex"));
        // Stop：无 additionalContextLimit（无 stdout 注入）
        let stop = hook_group_codex("/bin/st-cli", "Stop", "codex", 25, None);
        assert!(stop["hooks"][0].get("additionalContextLimit").is_none());
        // marker 迁移：旧 st-cli 单钩子 Stop 组 → 三事件重跑被替换
        let mut hv = serde_json::json!({"hooks": {"Stop": [
            {"matcher": ".*", "hooks": [{"type": "command",
              "command": "\"/old/st-cli\" hook --event Stop --tool codex", "timeout": 25}]}]}});
        let g2 = hook_group_codex("/bin/st-cli", "Stop", "codex", 25, None);
        assert!(upsert_event_group(&mut hv["hooks"], "Stop", g2, &["--event Stop", "session_autoimport"]));
        assert_eq!(hv["hooks"]["Stop"].as_array().unwrap().len(), 1, "旧组替换不叠加");
    }

    // ═══ setup 验证头张冠李戴 ═══
    // 验证步骤曾发 Authorization: Bearer {token}，但内核 /mcp 的 Bearer 走 tokens.json
    // 身份池——机器 cli_token 被拒（实测 Bearer 401 / x-shutong-key 200），写对的
    // MCP 配置被自家验证误报「令牌无效或内核旧版」。收口：验证头改用 x-shutong-key
    // （与 setup 自己写进 zcode/codex 等宿主配置的协议一致）。

    /// 验证头构造行为——x-shutong-key（机器 cli_token 通道）而非 Authorization
    /// Bearer（tokens.json 身份池）；头值是裸令牌，不得叠 Bearer 前缀污染
    #[test]
    fn s7_verify_header_x_shutong_key_not_bearer() {
        let (name, val) = mcp_verify_header("tok-machine-cli");
        assert_eq!(name, "x-shutong-key", "验证头必须是 x-shutong-key（与宿主配置同协议）");
        assert_eq!(val, "tok-machine-cli");
        assert_ne!(name, "Authorization", "Bearer 走身份池，机器 cli_token 持它必 401");
        assert!(!val.starts_with("Bearer "), "头值是裸令牌，不得再叠 Bearer 前缀");
    }

    /// 静态检查（s4_topn_clamp_anchored 先例）——setup_zcode 的 /mcp 验证调用点
    /// 必须经 mcp_verify_header 构造头，不得回退 Authorization Bearer 形态
    #[test]
    fn s7_verify_request_header_anchored() {
        let src = include_str!("setup.rs");
        let seg = src.split("// 验证：/mcp tools/list").nth(1).unwrap();
        let body = &seg[..seg.find("fn setup_codex").expect("验证段可定位")];
        assert!(body.contains("mcp_verify_header"),
            "验证请求须经 mcp_verify_header 构造头（x-shutong-key）: {body}");
        assert!(!body.contains("Authorization"),
            "验证不得再发 Authorization（Bearer 走身份池，机器 cli_token 必 401）: {body}");
    }
}

// ═══ setup --profile 档位注入三态锚 ═══
// 三态：core 写入 / full 与缺省不写 / 残留 core 项被清除；另锁幂等与 profile_norm 透传。
#[cfg(test)]
mod u2_profile_tests {
    use super::*;

    /// stdio env 表三态：core 写入 ST_MCP_PROFILE=core；full 与缺省（空值归一 full）
    /// 不写并清除上次残留；连续写入幂等
    #[test]
    fn u2_env_profile_core_writes_full_clears() {
        let mut env = json!({"ST_MCP_BASE": "http://localhost:8431", "ST_SHUTONG_TOKEN": "t"});
        apply_profile_env(&mut env, "core");
        assert_eq!(env["ST_MCP_PROFILE"], json!("core"), "core 档须写入 ST_MCP_PROFILE");
        // full：清除残留
        apply_profile_env(&mut env, "full");
        assert!(env.get("ST_MCP_PROFILE").is_none(), "full 档须清除残留 ST_MCP_PROFILE");
        // 缺省（空值 → full）：同样清除残留；其余 env 键不受影响
        apply_profile_env(&mut env, "core");
        apply_profile_env(&mut env, "");
        assert!(env.get("ST_MCP_PROFILE").is_none(), "缺省须清除残留 ST_MCP_PROFILE");
        assert_eq!(env["ST_MCP_BASE"], json!("http://localhost:8431"), "base 键不动");
        assert_eq!(env["ST_SHUTONG_TOKEN"], json!("t"), "token 键不动");
        // 幂等：core 连续两次写结果稳定
        apply_profile_env(&mut env, "core");
        apply_profile_env(&mut env, "core");
        assert_eq!(env["ST_MCP_PROFILE"], json!("core"));
    }

    /// zcode http 直连 headers 表三态：core 在鉴权头之外另写 x-st-mcp-profile；
    /// full/缺省不写并清残留；x-shutong-key 恒保留
    #[test]
    fn u2_headers_profile_core_writes_full_clears() {
        let mut headers = json!({"x-shutong-key": "tok"});
        apply_profile_headers(&mut headers, "core");
        assert_eq!(headers["x-st-mcp-profile"], json!("core"),
            "core 档须写入 x-st-mcp-profile 头");
        assert_eq!(headers["x-shutong-key"], json!("tok"), "鉴权头不动");
        apply_profile_headers(&mut headers, "full");
        assert!(headers.get("x-st-mcp-profile").is_none(), "full 档须清除残留");
        apply_profile_headers(&mut headers, "core");
        apply_profile_headers(&mut headers, "");
        assert!(headers.get("x-st-mcp-profile").is_none(), "缺省须清除残留");
    }

    /// codex TOML env 键值行三态：core 追加 ST_MCP_PROFILE 行；full/缺省不含
    ///（整节替换语义=旧残留自动清除）；空令牌不写 token 行（既有语义保持）
    #[test]
    fn u2_codex_env_kv_profile() {
        let core = codex_env_kv("http://localhost:8431", "tok", "core");
        assert!(core.contains("ST_MCP_BASE = \"http://localhost:8431\""));
        assert!(core.contains("ST_SHUTONG_TOKEN = \"tok\""));
        assert!(core.contains("ST_MCP_PROFILE = \"core\""), "core 档须含 ST_MCP_PROFILE 行");
        let full = codex_env_kv("http://localhost:8431", "tok", "full");
        assert!(!full.contains("ST_MCP_PROFILE"), "full 档不得含 ST_MCP_PROFILE 行: {full}");
        let none = codex_env_kv("http://localhost:8431", "tok", "");
        assert!(!none.contains("ST_MCP_PROFILE"), "缺省不得含 ST_MCP_PROFILE 行");
        assert!(!codex_env_kv("http://localhost:8431", "", "core").contains("ST_SHUTONG_TOKEN"),
            "空令牌不写 token 行（既有语义）");
    }

    /// profile_norm 经 mcp_tools 单源透传：None/full/非法值→full，core→core
    #[test]
    fn u2_profile_norm_passthrough() {
        assert_eq!(mcp_tools::profile_norm(None), "full");
        assert_eq!(mcp_tools::profile_norm(Some("core")), "core");
        assert_eq!(mcp_tools::profile_norm(Some("full")), "full");
        assert_eq!(mcp_tools::profile_norm(Some("Core")), "full", "大小写敏感，非法→full");
    }

    #[test]
    fn t41_setup_opencode_windsurf_antigravity_idempotent() {
        let tmp = std::env::temp_dir().join(format!("st_t41_{}", std::process::id()));
        std::fs::create_dir_all(tmp.join(".config").join("opencode")).unwrap();
        std::fs::create_dir_all(tmp.join(".codeium").join("windsurf")).unwrap();
        std::fs::create_dir_all(tmp.join(".gemini").join("antigravity")).unwrap();

        let _guard = crate::test_env::EnvGuard::lock(&["HOME"]);
        std::env::set_var("HOME", &tmp);

        for f in [
            setup_opencode,
            setup_windsurf,
            setup_antigravity,
        ] {
            let r1 = f("http://127.0.0.1:8431", "tok123", "full", SKILLS_MD_EN);
            let r2 = f("http://127.0.0.1:8431", "tok123", "full", SKILLS_MD_EN);
            assert!(r1.iter().any(|s| s.contains("指令区块") || s.contains("Instructions block")), "{r1:?}");
            assert!(r2.iter().any(|s| s.contains("指令区块") || s.contains("Instructions block")), "{r2:?}");
        }

        let oc_md = std::fs::read_to_string(tmp.join(".config").join("opencode").join("AGENTS.md")).unwrap();
        assert_eq!(oc_md.matches("SHUTONG:INTEGRATION:START").count(), 1, "managed block must not duplicate: {oc_md}");
        let ws_md = std::fs::read_to_string(tmp.join(".windsurfrules")).unwrap();
        assert_eq!(ws_md.matches("SHUTONG:INTEGRATION:START").count(), 1, "managed block must not duplicate: {ws_md}");
        let ag_md = std::fs::read_to_string(tmp.join(".gemini").join("antigravity").join("AGENTS.md")).unwrap();
        assert_eq!(ag_md.matches("SHUTONG:INTEGRATION:START").count(), 1, "managed block must not duplicate: {ag_md}");

        for (rel, tool) in [
            (".config/opencode/hooks.json", "opencode"),
            (".codeium/windsurf/hooks.json", "windsurf"),
            (".gemini/antigravity/hooks.json", "antigravity"),
        ] {
            let hp = tmp.join(rel);
            let hv: Value = serde_json::from_str(&std::fs::read_to_string(&hp).unwrap()).unwrap();
            for ev in ["SessionStart", "UserPromptSubmit", "Stop"] {
                let arr = hv["hooks"][ev].as_array().unwrap();
                assert_eq!(arr.len(), 1, "{rel} {ev} must be idempotent: {arr:?}");
                let cmd = arr[0]["hooks"][0]["command"].as_str().unwrap();
                assert!(cmd.contains(&format!("--event {ev} --tool {tool}")), "{cmd}");
            }
        }

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn i18n_skills_block_en_zh_idempotent_tempfile() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("st_i18n_setup_{}_{}", std::process::id(), nanos));
        std::fs::create_dir_all(&dir).unwrap();
        let md_path = dir.join("AGENTS.md");
        std::fs::write(&md_path, "# Project Guide\nKeep this header.\n").unwrap();

        // Inject EN
        let old = std::fs::read_to_string(&md_path).unwrap();
        let en_doc = inject_managed_block(&old, SKILLS_MD_EN);
        std::fs::write(&md_path, &en_doc).unwrap();
        assert_eq!(en_doc.matches(SKILLS_BLOCK_START).count(), 1);
        assert_eq!(en_doc.matches(SKILLS_BLOCK_END).count(), 1);
        assert!(en_doc.contains("## Shutong Team Memory"));
        assert!(en_doc.contains("# Project Guide\nKeep this header."));

        // Switch EN -> ZH
        let zh_doc = inject_managed_block(&std::fs::read_to_string(&md_path).unwrap(), SKILLS_MD_ZH);
        std::fs::write(&md_path, &zh_doc).unwrap();
        assert_eq!(zh_doc.matches(SKILLS_BLOCK_START).count(), 1);
        assert_eq!(zh_doc.matches(SKILLS_BLOCK_END).count(), 1);
        assert!(zh_doc.contains("## 书童团队记忆"));
        assert!(!zh_doc.contains("## Shutong Team Memory"));
        assert!(zh_doc.contains("# Project Guide\nKeep this header."));

        // Switch ZH -> EN
        let en_again = inject_managed_block(&std::fs::read_to_string(&md_path).unwrap(), SKILLS_MD_EN);
        std::fs::write(&md_path, &en_again).unwrap();
        assert_eq!(en_again.matches(SKILLS_BLOCK_START).count(), 1);
        assert_eq!(en_again.matches(SKILLS_BLOCK_END).count(), 1);
        assert!(en_again.contains("## Shutong Team Memory"));
        assert!(!en_again.contains("## 书童团队记忆"));
        assert!(en_again.contains("# Project Guide\nKeep this header."));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn i18n_skills_block_for_lang_precedence() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let st_home = std::env::temp_dir().join(format!("st_i18n_home_{}_{}", std::process::id(), nanos));
        std::fs::create_dir_all(&st_home).unwrap();
        std::fs::write(st_home.join("config.json"), r#"{"ui_locale":"zh-CN"}"#).unwrap();

        let _guard = crate::test_env::EnvGuard::lock(&["ST_HOME", "ST_LANG", "LC_ALL", "LANG"]);
        std::env::set_var("ST_HOME", &st_home);
        std::env::remove_var("ST_LANG");
        std::env::set_var("LC_ALL", "en_US.UTF-8");
        std::env::set_var("LANG", "en_US.UTF-8");

        // config.json ui_locale=zh-CN beats LC_ALL/LANG=en_US.UTF-8
        assert!(skills_block_for_lang(None).contains("## 书童团队记忆"));
        // ST_LANG=en beats config.json ui_locale=zh-CN
        std::env::set_var("ST_LANG", "en");
        assert!(skills_block_for_lang(None).contains("## Shutong Team Memory"));
        // --lang zh-CN beats ST_LANG=en
        assert!(skills_block_for_lang(Some("zh-CN")).contains("## 书童团队记忆"));

        // Default to EN when no config/env specifies Chinese
        std::env::remove_var("ST_LANG");
        std::fs::write(st_home.join("config.json"), r#"{}"#).unwrap();
        assert!(skills_block_for_lang(None).contains("## Shutong Team Memory"));
        // LANG=zh_CN.UTF-8 resolves to ZH when higher sources are unset
        std::env::remove_var("LC_ALL");
        std::env::set_var("LANG", "zh_CN.UTF-8");
        assert!(skills_block_for_lang(None).contains("## 书童团队记忆"));

        let _ = std::fs::remove_dir_all(&st_home);
    }
}
