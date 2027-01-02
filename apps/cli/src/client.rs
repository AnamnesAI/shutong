//! st-cli HTTP 客户端层：base/凭据解析 + 模块级单例连接池 + get/post（401 轮换自愈、
//! 瞬时网络错误重试）+ connect 专用 GET。自 cli.rs 搬移，零行为变化。

use serde_json::{json, Value};

use crate::die;
use crate::i18n::{is_zh, t};
use crate::mcp_tools;
use crate::snip;

/// 远端钩子通道——经 /mcp JSON-RPC tools/call 调工具（身份 key 单点收口，
/// /api/* 直打对远程身份被防旁路拦截）。返回工具结果 JSON；网络/协议失败返回
/// {"ok":false,"error":...}（钩子契约 ST_HOOK_SILENT 下由调用方静默吞）。
pub(crate) fn mcp_call(tool: &str, args: Value) -> Value {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": tool, "arguments": args}});
    let resp = post("/mcp", body);
    let text = resp["result"]["content"][0]["text"].as_str().unwrap_or_default();
    if text.is_empty() {
        json!({"ok": false, "error": "mcp 无结果",
            "raw": resp.get("error").cloned().unwrap_or(Value::Null)})
    } else {
        serde_json::from_str(text).unwrap_or_else(|_| json!({"ok": false, "raw_text": text}))
    }
}

pub(crate) fn base() -> String {
    std::env::var("ST_CLI_BASE")
        .or_else(|_| std::env::var("ST_MCP_BASE"))
        .ok()
        // 远程薄客户端——client.json 的远端 base 兜底（主机端无 client.json，
        // 本机内核形态不受影响；仅纯客户端机器 connect 后生效）
        .or_else(|| mcp_tools::client_config().map(|c| c.base))
        .unwrap_or_else(|| "http://127.0.0.1:8431".into())
}

pub(crate) fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 全链路鉴权——CLI 凭据：ST_SHUTONG_TOKEN 环境变量优先，回落 auth.json 的 cli_token。
/// /M11：auth.json 候选补 ../data 分支（内核 data_root 同口径——无 ST_HOME 的仓库
/// 开发形态 cwd=desktop 原先取不到，只能依赖镜像自愈）
pub(crate) fn cli_token() -> Option<String> {
    if let Ok(t) = std::env::var("ST_SHUTONG_TOKEN") { if !t.trim().is_empty() { return Some(t) } }
    // 复诊回归修：候选文件不存在/不可读/解析失败都必须**落到镜像**，
    // 绝不 `?` 提前返回 None——旧改写把 `?` 挪出了 ST_HOME 守卫，仓根 cwd 下
    // ../data/auth.json 不存在即整个函数 None，镜像兜底失效（发版门第 3 步拦获）。
    let auth_json = shutong_home::resolve_data_paths_current()
        .data_root
        .join("auth.json");
    if let Ok(text) = std::fs::read_to_string(&auth_json) {
        if let Ok(v) = serde_json::from_str::<Value>(&text) {
            // kc: 是钥匙串引用（本进程不解析）——落到机器级镜像
            if let Some(t) = v["cli_token"].as_str().filter(|t| !t.is_empty() && !t.starts_with("kc:")) {
                return Some(t.to_string())
            }
        }
    }
    // 机器级镜像（钩子环境无 ST_HOME 也能发现；内核 ensure 时写入）
    // HOME 缺失只跳过镜像段，继续走 client.json 兜底——原 `?` 会把整个函数
    // 提前返回 None（与上方 auth.json 段刚修过的断链同族）
    // 镜像路径经 token:cli_token_mirror_path 派生——隔离域（ST_HOME
    // 落系统临时目录）读 $ST_HOME/.cli_token.mirror（测试内核自写自读闭环，绝不误取
    // 真实 ~/.shutong 的生产令牌），默认部署形态 ~/.shutong/cli_token 保持一致
    if let Some(mirror) = crate::token::cli_token_mirror_path() {
        if let Some(t) = std::fs::read_to_string(mirror).ok().map(|t| t.trim().to_string()).filter(|t| !t.is_empty()) {
            return Some(t)
        }
    }
    // 远程薄客户端——纯客户端机器无本地凭据，回落 client.json 身份 key
    mcp_tools::client_config().and_then(|c| c.key)
}

/// 回环判定统一口径——base/setup 两处共用（原 setup 漏 [:1]，
/// http://[:1]:8431 被当远程形态持久化 client.json）
pub(crate) fn is_local_base(b: &str) -> bool {
    b.contains("127.0.0.1") || b.contains("localhost") || b.contains("[::1]")
}

/// 是否处于远程薄客户端形态（base 指向非本机）——doctor/提示分流用。
pub(crate) fn remote_client_mode() -> bool {
    !is_local_base(&base())
}

/// 模块级单例复用连接池——原先每次调用新建 Client（连接随 drop 关闭），
/// 高频 CLI/钩子调用在 macOS 上堆积临时端口 TIME_WAIT，connect 偶发失败 ~1/6
/// （重试即恢复）。单例后进程内 keep-alive 复用，端口压力消失。
/// 令牌不烘焙进 default_headers：401 轮换自愈依赖每次请求现读 cli_token
/// （get/post_retry 逐请求附 header，语义与旧的「重建 client 重读镜像」等价且更新鲜）。
pub(crate) fn client() -> &'static reqwest::blocking::Client {
    static CLIENT: std::sync::OnceLock<reqwest::blocking::Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(120))
            .build()
            .unwrap_or_else(|e| die(&format!("{}: {e}", t("Failed to initialize HTTP client", "HTTP 客户端初始化失败"))))
    })
}


/// 钩子态请求超时——宿主 timeoutMs（15/25s）先于全局 120s 杀进程，
/// 改为钩子进程内 12s 优雅超时（die→ST_HOOK_SILENT→exit 0），不再被宿主硬杀。
fn req_timeout() -> Option<std::time::Duration> {
    if std::env::var("ST_HOOK_SILENT").is_ok() { Some(std::time::Duration::from_secs(12)) }
    else { None }
}

pub(crate) fn get(path: &str, params: &[(&str, String)]) -> Value {
    get_impl(path, params, true).1
}

/// 探测专用 GET——不因 HTTP ≥400 die（doctor 的旧内核 404 软跳过、
/// 反代 SSO 形态须交上层按 JSON 内容判定），错误体原样返回。
pub(crate) fn get_soft(path: &str, params: &[(&str, String)]) -> Value {
    get_impl(path, params, false).1
}

/// 返回 HTTP 状态码与解析后的 JSON（仅 401/传输不可达 die），便于识别 404 旧内核等兼容降级。
pub(crate) fn get_status(path: &str, params: &[(&str, String)]) -> (u16, Value) {
    get_impl(path, params, false)
}

fn get_impl(path: &str, params: &[(&str, String)], strict: bool) -> (u16, Value) {
    let qs: Vec<String> = params.iter().map(|(k, v)| format!("{k}={}", urlencode(v))).collect();
    let url = if qs.is_empty() { format!("{}{path}", base()) } else { format!("{}{path}?{}", base(), qs.join("&")) };
    let mut attempt = 0;
    let mut net_retried = false;
    loop {
        // 令牌逐请求现读（单例 client 不再每次重建）
        let token = cli_token();
        let req = client().get(&url);
        let req = if let Some(d) = req_timeout() { req.timeout(d) } else { req };
        let req = if let Some(t) = token { req.header("x-shutong-key", t) } else { req };
        match req.send() {
            Ok(r) => {
                let status = r.status().as_u16();
                let text = r.text().unwrap_or_default();
                if status == 401 && attempt == 0 {
                    attempt += 1;
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    continue; // 令牌轮换窗口自愈：重读镜像重发
                }
                if status == 401 {
                    die(t(
                        "Authentication failed (401): machine token may have rotated — open Shutong App Settings -> Root account & credentials -> Reset machine token, or set ST_SHUTONG_TOKEN.",
                        "鉴权失败（401）：机器令牌可能刚轮换——请打开书童 App 设置→root 账号与凭据→重置机器令牌，或设 ST_SHUTONG_TOKEN。",
                    ));
                }
                // 对齐 post 的 ≥400 die——原实现把错误体（含内核 5xx JSON、
                // 反代 SSO 302 落地页）当「空结果」渲染，列表类命令静默打印「（无结果）」。
                if strict && status >= 400 {
                    let v: Value = serde_json::from_str(&text).unwrap_or(json!({"raw": text}));
                    die(&format!("{} {status}: {v}", t("Kernel error", "内核错误")));
                }
                // strict 模式 2xx 非 JSON 即 die（带状态码+前 200 字符）
                // 旧实现吞成 {"error":"响应非 JSON"}，列表命令把 HTML 错误页渲染成
                // 「（无结果）」、verify 门被静默放行。soft（探测面）保持原样交上层判。
                let parsed = match serde_json::from_str::<Value>(&text) {
                    Ok(v) => v,
                    Err(_) if strict => die(&format!(
                        "{}: {}",
                        if is_zh() {
                            format!("内核响应非 JSON（HTTP {status}）")
                        } else {
                            format!("Kernel returned non-JSON response (HTTP {status})")
                        },
                        snip(&text, 200)
                    )),
                    Err(_) => json!({"error": t("Non-JSON response", "响应非 JSON"), "raw": snip(&text, 200)}),
                };
                return (status, parsed);
            }
            // 瞬时网络错误重试一次（仅传输层 Err，非 HTTP 状态码；
            // TIME_WAIT 挤压类 connect 失败重试即恢复）。
            // 钩子态不重试——快败让位宿主 timeoutMs，重试只是白白翻倍耗时
            Err(e) => {
                if !net_retried && req_timeout().is_none() {
                    net_retried = true;
                    std::thread::sleep(std::time::Duration::from_millis(300));
                    continue;
                }
                if is_zh() {
                    die(&format!("内核不可达（{url}）: {e}"));
                } else {
                    die(&format!("Kernel unreachable ({url}): {e}"));
                }
            }
        }
    }
}

pub(crate) fn post(path: &str, body: Value) -> Value {
    post_retry(path, body, true, &[])
}

/// 带额外请求头的 post 变体——本机钩子在 /api/search 上盖 x-st-caller 调用方
/// 标签（hook:*），服务端 query_log.user 按它归因。泛化自 post_retry：extra 为空时
/// 请求与 post 完全等价（同一函数、同一头序，token 头在前、extra 追加在后）。
pub(crate) fn post_with_headers(path: &str, body: Value, extra: &[(&str, String)]) -> Value {
    post_retry(path, body, true, extra)
}

/// 401 时重读令牌镜像重试一次（令牌轮换窗口自愈），仍败给修复指引。
/// 单例 client + 令牌逐请求现读；瞬时网络错误额外重试一次（仅传输层 Err）。
/// extra=额外请求头（x-shutong-key 之外；401 重试轮次原样携带）。
fn post_retry(path: &str, body: Value, retry: bool, extra: &[(&str, String)]) -> Value {
    let url = format!("{}{path}", base());
    let mut net_retried = false;
    loop {
        let token = cli_token();
        let req = client().post(&url).json(&body);
        let req = if let Some(d) = req_timeout() { req.timeout(d) } else { req };
        let req = if let Some(t) = token { req.header("x-shutong-key", t) } else { req };
        let req = extra.iter().fold(req, |r, (k, v)| r.header(*k, v));
        match req.send() {
            Ok(r) => {
                let status = r.status().as_u16();
                let text = r.text().unwrap_or_default();
                // 解析结果延后判定——401/≥400 的非 JSON 错误体仍走各自 die 分支
                // （HTML 登录页不得误报成「响应非 JSON」掩盖真实状态码）
                let parsed = serde_json::from_str::<Value>(&text);
                if status == 401 && retry {
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    return post_retry(path, body, false, extra);
                }
                if status == 401 {
                    die(t(
                        "Authentication failed (401): machine token may have rotated — retry after re-reading also failed. Open Shutong App Settings -> Root account & credentials -> Reset machine token (mirror syncs automatically), or set ST_SHUTONG_TOKEN.",
                        "鉴权失败（401）：机器令牌可能刚轮换——已重读重试仍失败。请打开书童 App 设置→root 账号与凭据→重置机器令牌（镜像会自动同步），或设 ST_SHUTONG_TOKEN 环境变量。",
                    ));
                }
                if status >= 400 {
                    let v = parsed.unwrap_or(json!({"raw": text}));
                    die(&format!("{} {status}: {v}", t("Kernel error", "内核错误")));
                }
                // post 全 strict——2xx 非 JSON 即 die（带状态码+前 200
                // 字符），旧实现吞成 {"raw": ...} 继续渲染
                match parsed {
                    Ok(v) => return v,
                    Err(_) => die(&format!(
                        "{}: {}",
                        if is_zh() {
                            format!("内核响应非 JSON（HTTP {status}）")
                        } else {
                            format!("Kernel returned non-JSON response (HTTP {status})")
                        },
                        snip(&text, 200)
                    )),
                }
            }
            Err(e) => {
                if !net_retried && req_timeout().is_none() {
                    net_retried = true;
                    std::thread::sleep(std::time::Duration::from_millis(300));
                    continue;
                }
                if is_zh() {
                    die(&format!("内核不可达（{url}）: {e}"));
                } else {
                    die(&format!("Kernel unreachable ({url}): {e}"));
                }
            }
        }
    }
}

/// connect 专用 GET——复用模块级单例 client（连接池：配对兑换+whoami 探测
/// 两请求走同一条 keep-alive 连接，替代原先每次新建 client 在 macOS 上撞临时端口
/// TIME_WAIT 的 ~1/6 偶发失败）；20s 探测超时改逐请求覆盖；瞬时网络错误重试一次
/// （仅传输层 Err，非 HTTP 状态码——身份无效等业务响应原样交上层判）。
pub(crate) fn connect_get(err_prefix: &str, url: &str, key: Option<&str>) -> reqwest::blocking::Response {
    let mut net_retried = false;
    loop {
        let req = client().get(url).timeout(std::time::Duration::from_secs(20));
        let req = if let Some(k) = key { req.header("x-shutong-key", k) } else { req };
        match req.send() {
            Ok(r) => return r,
            Err(e) => {
                if !net_retried {
                    net_retried = true;
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    continue;
                }
                // reqwest Err 的 Display 会附带完整 URL（含 ?token=… 查询串）——
                // 一次性配对令牌不得随报错落终端，剥 URL 只留错误本体
                die(&format!("{err_prefix}: {}", e.without_url()));
            }
        }
    }
}

/// 面向后台定时守护进程的非致命 POST：网络断开、401、5xx 或非 JSON 一律返回 `Err`，
/// 绝不调用 `die` / `exit`，保障 LaunchAgent 常驻/周期任务稳定。
pub(crate) fn post_soft(path: &str, body: Value) -> Result<Value, String> {
    let url = format!("{}{path}", base());
    let mut auth_retried = false;
    let mut net_retried = false;
    loop {
        let token = cli_token();
        let req = client()
            .post(&url)
            .timeout(std::time::Duration::from_secs(30))
            .json(&body);
        let req = if let Some(t) = token {
            req.header("x-shutong-key", t)
        } else {
            req
        };
        match req.send() {
            Ok(r) => {
                let status = r.status().as_u16();
                let text = r.text().unwrap_or_default();
                if status == 401 && !auth_retried {
                    auth_retried = true;
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    continue;
                }
                if status == 401 {
                    return Err(t("Authentication failed (401)", "鉴权失败（401）").into());
                }
                if status >= 400 {
                    return Err(format!("HTTP {status}: {}", snip(&text, 200)));
                }
                return serde_json::from_str::<Value>(&text)
                    .map_err(|_| format!(
                        "{}: {}",
                        if is_zh() {
                            format!("响应非 JSON（HTTP {status}）")
                        } else {
                            format!("Non-JSON response (HTTP {status})")
                        },
                        snip(&text, 200)
                    ));
            }
            Err(e) => {
                if !net_retried {
                    net_retried = true;
                    std::thread::sleep(std::time::Duration::from_millis(300));
                    continue;
                }
                return Err(format!("{}: {}", t("Kernel unreachable", "内核不可达"), e.without_url()));
            }
        }
    }
}

/// 面向后台定时守护进程的非致命 `/mcp tools/call`：远端不可达或工具协议报错时返回 `Err`。
pub(crate) fn mcp_call_soft(tool: &str, args: Value) -> Result<Value, String> {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": tool, "arguments": args}
    });
    let resp = post_soft("/mcp", body)?;
    if let Some(err) = resp.get("error").filter(|v| !v.is_null()) {
        return Err(format!("{}: {err}", t("MCP error", "MCP 错误")));
    }
    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    if text.is_empty() {
        return Err(t("MCP returned no result", "mcp 无结果").into());
    }
    serde_json::from_str::<Value>(text).map_err(|e| format!("{}: {e}", t("MCP returned non-JSON response", "MCP 响应非 JSON")))
}
