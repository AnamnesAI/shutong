//! st-cli 远程薄客户端接入：connect 命令（配对链接/直连 → 兑换/whoami → 写 client.json）、
//! 角色钉住（抬升拒绝）、配对链接解析。自 cli.rs 搬移，零行为变化。

use serde_json::{json, Value};

use crate::Args;
use crate::client::{connect_get, urlencode};
use crate::i18n::{is_zh, t};
use crate::{die, snip};
use crate::mcp_tools;

/// 远程薄客户端接入——配对链接（?pair= 或 …/remote_pair/redeem?token=）或
/// 服务器 URL + 身份 key → 兑换/探测（whoami）→ 写 ~/.shutong/client.json（0600）。
/// 之后 st-cli/st-mcp/setup 全链路自动指向远端；记忆只记录在主机端，模型客户端自带。
pub(crate) fn connect_cmd(a: &Args) {
    let target = a.pos(0).trim();
    if target.is_empty() {
        die(t(
            "Usage: st-cli connect <pair-url|server-url> [--key identity-key] [--space space]",
            "用法: st-cli connect <配对链接|服务器URL> [--key 身份key] [--space 空间]",
        ))
    };
    let (base, key) = match parse_pair_url(target) {
        Some((b, token)) => {
            // 一次性配对兑换（免鉴权端点，UI 与 CLI 同一通道）
            let url = format!("{b}/api/v2/remote_pair/redeem?token={}", urlencode(&token));
            let err_prefix = if is_zh() {
                format!("兑换请求失败（{b}）")
            } else {
                format!("Pairing redeem request failed ({b})")
            };
            let r = connect_get(&err_prefix, &url, None);
            let v: Value = r.json().unwrap_or(Value::Null);
            if v["ok"].as_bool() != Some(true) {
                let err_msg = v["error"].as_str().unwrap_or(t("unknown error", "未知错误"));
                die(&if is_zh() {
                    format!("配对链接无效或已过期: {err_msg}")
                } else {
                    format!("Invalid or expired pairing link: {err_msg}")
                });
            }
            (b, v["key"].as_str().unwrap_or("").to_string())
        }
        None => {
            let b = target.trim_end_matches('/').to_string();
            if !b.starts_with("http") {
                die(t(
                    "Target must be a pairing link or http(s):// server URL",
                    "目标须为配对链接或 http(s):// 服务器地址",
                ))
            }
            let k = a.opt("key").unwrap_or_default().to_string();
            if k.is_empty() {
                die(t(
                    "Direct server connection requires --key <identity-key> (or use a pairing link)",
                    "直连服务器须提供 --key 身份密钥（或改用配对链接）",
                ))
            }
            (b, k)
        }
    };
    // 探测：身份有效性与档案（user/role/spaces）
    let req_url = format!("{base}/remote-api/v1/whoami");
    let unreachable_prefix = if is_zh() {
        format!("远端不可达（{base}）")
    } else {
        format!("Remote unreachable ({base})")
    };
    let r = connect_get(&unreachable_prefix, &req_url, Some(&key));
    let status = r.status().as_u16();
    let final_url = r.url().to_string();
    let who: Value = r.json().unwrap_or(Value::Null);
    // 反代 SSO（如 OIDC/SSO 网关）下 /remote-api 302 跳
    // 登录页，reqwest 跟随后拿 200 HTML → JSON 解析 Null → 旧实现误报「身份密钥
    // 无效（200）：校验失败」误导排障。识别重定向/非 JSON 形态，改报接入指引。
    if let Some(form) = sso_intercepted(&req_url, &final_url, &who) {
        die(&if is_zh() {
            format!("目标 /remote-api 经反代 SSO 拦截（{form}）——CLI 接入请用 setup.sh（bash setup.sh host.example.com，按提示输入机器令牌）；connect 直连形态仅适用于无 SSO 的裸域名/内网直连")
        } else {
            format!("Target /remote-api was intercepted by reverse-proxy SSO ({form}) — use setup.sh for CLI onboarding (bash setup.sh host.example.com and enter the machine token); `connect` only supports direct bare domains/intranet without SSO")
        });
    }
    if status != 200 || who["ok"].as_bool() != Some(true) {
        let err_msg = who["error"].as_str().unwrap_or(t("verification failed", "校验失败"));
        die(&if is_zh() {
            format!("身份密钥无效（{status}）：{err_msg}")
        } else {
            format!("Invalid identity key ({status}): {err_msg}")
        });
    }
    let user = who["user"].as_str().unwrap_or("?").to_string();
    let role = who["role"].as_str().unwrap_or("?").to_string();
    let spaces: Vec<String> = who["spaces"].as_array().map(|xs| xs.iter()
        .filter_map(|v| v.as_str()).map(str::to_string).collect()).unwrap_or_default();
    let space = a.opt("space").map(str::to_string)
        .unwrap_or_else(|| spaces.first().cloned().unwrap_or_default());
    let cfg = json!({
        "base": base, "key": key, "user": user, "role": role, "spaces": spaces,
        "space": space, "connected_at": chrono_now(),
    });
    let path = mcp_tools::client_config_path();
    // 角色钉住：同 base 的既有配置存在时，新声明不得抬升（恶意服务端纵深防御）
    if let Ok(prev) = std::fs::read_to_string(&path) {
        if let Ok(pc) = serde_json::from_str::<Value>(&prev) {
            // base 规范化比对——大小写/默认端口变体（https://Host.example.com、
            // https://host.example.com:443）不得绕过钉住检查。
            // （A/B 两席）：钉住基线只认 connect 自己写的形态（带 space 键）——
            // setup 持久化的裸寻址配置与 -128 曾捏造 role/spaces 的存量形态
            // 都不构成安全声明，重连时由本次 whoami 建立真实钉住值。
            if pc.get("space").is_some() && norm_base(pc["base"].as_str().unwrap_or("")) == norm_base(&base) {
                let pr = pc["role"].as_str().unwrap_or("viewer");
                let ps: Vec<String> = pc["spaces"].as_array().map(|xs| xs.iter()
                    .filter_map(|v| v.as_str()).map(str::to_string).collect()).unwrap_or_default();
                if detect_escalation(pr, &ps, &role, &spaces) && !a.flag("repin") {
                    die(&if is_zh() {
                        format!(
                            "⛔ 服务端声明抬升（钉住 {pr}/{} → 声明 {role}/{}）。已拒绝更新配置。\n\
                             若确为主人重新授权（服务端用户管理主动变更），用 --repin 显式重钉。",
                            ps.join(","), spaces.join(",")
                        )
                    } else {
                        format!(
                            "⛔ Server claim escalation detected (pinned {pr}/{} -> claimed {role}/{}). Refusing to update config.\n\
                             If the host owner intentionally re-authorized this identity, re-run with --repin.",
                            ps.join(","), spaces.join(",")
                        )
                    });
                }
            }
        }
    }
    if let Some(dir) = path.parent() { let _ = std::fs::create_dir_all(dir); }
    // 0.6.65先建文件即置 0600 再落内容（对齐内核 save_remote_access_at 惯例，
    // 防「先写后 chmod」半程窗口内明文 key 以默认权限可见）；重连覆盖走 truncate 保权限
    #[cfg(unix)]
    let written = {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path) {
            Ok(mut f) => f.write_all(serde_json::to_string_pretty(&cfg).unwrap_or_default().as_bytes()).is_ok(),
            Err(_) => match std::fs::OpenOptions::new().write(true).truncate(true).open(&path) {
                Ok(mut f) => f.write_all(serde_json::to_string_pretty(&cfg).unwrap_or_default().as_bytes()).is_ok(),
                Err(e) => die(&if is_zh() {
                    format!("写 {} 失败: {e}", path.display())
                } else {
                    format!("Failed to write {}: {e}", path.display())
                }),
            },
        }
    };
    #[cfg(not(unix))]
    let written = std::fs::write(&path, serde_json::to_string_pretty(&cfg).unwrap_or_default()).is_ok();
    if !written {
        die(&if is_zh() {
            format!("写 {} 失败", path.display())
        } else {
            format!("Failed to write {}", path.display())
        })
    }
    let masked = mask_token(&cfg["key"].as_str().unwrap_or(""));
    let space_disp = if space.is_empty() { "-" } else { &space };
    if is_zh() {
        println!("✅ 已连接 {base}");
        println!("   身份: {user}（{role}）  空间: {space_disp}  密钥: {masked}");
        println!("   配置: {}（0600）", path.display());
        println!("   记忆仅记录于主机端；本机模型自带，经 MCP 工具面读写。");
        println!("   下一步: st-cli setup --tool zcode（或其他宿主）自动写入远端 MCP 配置");
    } else {
        println!("✅ Connected to {base}");
        println!("   Identity: {user} ({role})  Space: {space_disp}  Key: {masked}");
        println!("   Config: {} (0600)", path.display());
        println!("   Memories are stored on the host; local models read/write via MCP tools.");
        println!("   Next: st-cli setup --tool zcode (or another host) to configure remote MCP");
    }
}

/// /remote-api whoami 的 SSO 拦截判定（纯函数）。
/// 命中即返回拦截形态描述（供报错透出落地页线索）：
/// ① 应答非 JSON（who 为 Null——reqwest 跟随 302 登录页后拿 200 HTML，JSON 解析
/// 即 Null；或代理直出 HTML 错误页）；
/// ② 跟随过重定向（最终 URL ≠ 请求 URL——反代 SSO 网关把 /remote-api 踢去
/// 登录页）且应答非合法 whoami（ok 非 true）。
/// 重定向后仍拿回合法 whoami 的同主机规范化跳转不误判；真 401 JSON 错误体（身份
/// 密钥本身无效）不在此列，仍走「身份密钥无效」原报错。
fn sso_intercepted(request_url: &str, final_url: &str, who: &Value) -> Option<String> {
    let redirected = !final_url.is_empty() && final_url != request_url;
    if who.is_null() {
        return Some(if redirected {
            if is_zh() {
                format!("302 跳转→{}", snip(final_url, 100))
            } else {
                format!("302 redirect -> {}", snip(final_url, 100))
            }
        } else {
            t(
                "non-JSON response (HTML login/proxy page)",
                "非 JSON 应答（HTML 登录页/代理页）",
            )
            .into()
        });
    }
    if redirected && who["ok"].as_bool() != Some(true) {
        return Some(if is_zh() {
            format!("302 跳转→{}", snip(final_url, 100))
        } else {
            format!("302 redirect -> {}", snip(final_url, 100))
        });
    }
    None
}

// ═══ ：客户端模式角色钉住 ═══
// 威胁模型：恶意/被攻陷的服务端在后续 connect 的 whoami 里抬升声明（viewer→admin、
// 空间集扩张），客户端若照单全收即被诱导以更高权限视角操作。纵深防御：connect 时
// 与既有 client.json 的钉住值比对，任何抬升拒绝更新（--repin 显式重钉才放行）。
fn role_rank(r: &str) -> u8 {
    // owner 是内核真实角色（主人身份 whoami 会返回）——原实现落 _ => 0 比
    // viewer 还低，owner→admin 的真实降级会被漏判、admin→owner 的合法主人重连反而误报
    match r { "viewer" => 0, "member" => 1, "admin" => 2, "owner" => 3, _ => 0 }
}

/// 抬升判定：角色秩升高，或空间集出现钉住值没有的新空间（严格增量即拦）。
fn detect_escalation(old_role: &str, old_spaces: &[String], new_role: &str, new_spaces: &[String]) -> bool {
    if role_rank(new_role) > role_rank(old_role) { return true; }
    new_spaces.iter().any(|s| !old_spaces.contains(s))
}

/// base 规范化（钉住比对用）——scheme/host 小写、剥默认端口（https:443/
/// http:80）、剥尾斜杠；IPv6 字面量按 `]` 定界。https://Host.example.com/ 与 https://host.example.com
/// 必须命中同一钉住值，变体 URL 不得绕过抬升拦截。
fn norm_base(b: &str) -> String {
    let b = b.trim_end_matches('/');
    let (scheme, rest) = match b.split_once("://") {
        Some((s, r)) => (s.to_ascii_lowercase(), r),
        None => return b.to_string(),
    };
    let (host, port) = if rest.starts_with('[') {
        match rest.split_once(']') {
            Some((h, p)) => (h.to_ascii_lowercase(), p.trim_start_matches(':')),
            None => (rest.to_ascii_lowercase(), ""),
        }
    } else {
        match rest.rsplit_once(':') {
            Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) =>
                (h.to_ascii_lowercase(), p),
            _ => (rest.to_ascii_lowercase(), ""),
        }
    };
    let is_default = (scheme == "https" && port == "443") || (scheme == "http" && port == "80");
    // IPv6 字面量：split_once(']') 吃掉了闭合括号，host 仍带 '[' 前缀——重组时补回
    let host_display = if host.starts_with('[') { format!("{host}]") } else { host };
    if port.is_empty() || is_default { format!("{scheme}://{host_display}") } else { format!("{scheme}://{host_display}:{port}") }
}

pub(crate) fn chrono_now() -> String {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs().to_string()).unwrap_or_default()
}

fn mask_token(t: &str) -> String {
    // chars 语义切片——key 来自服务端应答/--key 入参，非 ASCII 时按字节切
    // 会 panic（byte index not a char boundary），且发生在配置已写盘之后
    let head: String = t.chars().take(4).collect();
    let tail: String = t.chars().rev().take(4).collect::<Vec<_>>().into_iter().rev().collect();
    if t.chars().count() <= 8 { "***".into() } else { format!("{head}…{tail}") }
}

/// 配对链接解析：浏览器版 `{base}?pair=T`（含 hash 内 query 变体）与
/// 直连版 `{base}/api/v2/remote_pair/redeem?token=T` → (base, token)。
fn parse_pair_url(s: &str) -> Option<(String, String)> {
    // 直连版
    if let Some(idx) = s.find("/api/v2/remote_pair/redeem") {
        let base = &s[..idx];
        if base.starts_with("http") {
            if let Some(t) = query_param(s, "token") { return Some((base.to_string(), t)) }
        }
    }
    // 浏览器版：?pair= 或 hash 内 ?pair=
    let pair = query_param(s, "pair").or_else(|| {
        let h = s.split('#').nth(1)?;
        let qi = h.find('?')?;
        query_param(&format!("?{}", &h[qi+1..]), "pair")
    })?;
    let base = s.split('?').next().unwrap_or("").split('#').next().unwrap_or("").trim_end_matches('/');
    // G-6（，回归）：内核无 public_url 时默认产物形态即
    // `http://{host}/ui?pair=`（auth.rs remote_pair_create）——/ui 是页面壳路径而非
    // API 前缀，base 留 /ui 会让 redeem 打 `{base}/ui/api/v2/...` 拿 200 空体，误报
    // 「配对链接无效或已过期」。base 路径以 /ui 结尾即剥（内核产物形态收口；子路径
    // 部署 API 前缀随子路径，非 /ui 结尾不受影响）；纯主机名恰为 ui 的病态输入
    //（剥后不再是 scheme:// 形态）不剥。
    let base = match base.strip_suffix("/ui") {
        Some(b) if b.contains("://") => b,
        _ => base,
    };
    if base.starts_with("http") { Some((base.to_string(), pair)) } else { None }
}

fn query_param(url: &str, name: &str) -> Option<String> {
    let q = url.split_once('?')?.1.split('#').next().unwrap_or("");
    for kv in q.split('&') {
        if let Some((k, v)) = kv.split_once('=') {
            if k == name && !v.is_empty() { return Some(v.to_string()) }
        }
    }
    None
}

#[cfg(test)]
mod r0_6_64_connect_tests {
    use super::*;

    #[test]
    fn pair_url_direct_redeem_form() {
        let (b, t) = parse_pair_url("https://remote.example.com/api/v2/remote_pair/redeem?token=abc123").unwrap();
        assert_eq!(b, "https://remote.example.com");
        assert_eq!(t, "abc123");
    }

    #[test]
    fn pair_url_browser_form() {
        let (b, t) = parse_pair_url("https://xx.example.com/?pair=tok9").unwrap();
        assert_eq!(b, "https://xx.example.com");
        assert_eq!(t, "tok9");
    }

    #[test]
    fn pair_url_hash_query_variant() {
        // UI hash 路由内 ?pair=（api.ts redeemPairFromUrl 双位置之一）
        let (b, t) = parse_pair_url("https://xx.example.com/#/connect?pair=hash7").unwrap();
        assert_eq!(b, "https://xx.example.com");
        assert_eq!(t, "hash7");
    }

    #[test]
    fn pair_url_plain_server_rejected() {
        assert!(parse_pair_url("https://xx.example.com").is_none());
        assert!(parse_pair_url("not-a-url?pair=x").is_none());
    }

    #[test]
    fn pair_url_browser_ui_path_stripped_kernel_form() {
        // G-6（，回归）：内核无 public_url 的默认产物形态即
        // `http://{host}/ui?pair=`（auth.rs remote_pair_create）——/ui 是页面壳路径
        // 不是 API 前缀，base 留 /ui 时 redeem 打 `{base}/ui/api/v2/...` 拿 200 空体，
        // 误报「配对链接无效或已过期」。base 路径以 /ui 结尾即剥为 API 根。
        let (b, t) = parse_pair_url("http://127.0.0.1:8431/ui?pair=ktok").unwrap();
        assert_eq!(b, "http://127.0.0.1:8431", "内核产物形态：/ui 剥为根");
        assert_eq!(t, "ktok");
        let (b, t) = parse_pair_url("https://host.example.com/ui?pair=tk2").unwrap();
        assert_eq!(b, "https://host.example.com", "域名形态同样剥 /ui");
        assert_eq!(t, "tk2");
        // 尾斜杠变体同剥
        let (b, _) = parse_pair_url("http://127.0.0.1:8431/ui/?pair=tk4").unwrap();
        assert_eq!(b, "http://127.0.0.1:8431");
        // 子路径部署以 /ui 结尾同剥（API 前缀随子路径，非 /ui 结尾的子路径不误伤）
        let (b, _) = parse_pair_url("https://example.com/console/ui?pair=tk3").unwrap();
        assert_eq!(b, "https://example.com/console");
        let (b, _) = parse_pair_url("https://example.com/console?pair=tk5").unwrap();
        assert_eq!(b, "https://example.com/console", "非 /ui 结尾子路径保持");
        // hash 路由与 /ui 组合形态
        let (b, t) = parse_pair_url("http://127.0.0.1:8431/ui/#/connect?pair=tk6").unwrap();
        assert_eq!(b, "http://127.0.0.1:8431");
        assert_eq!(t, "tk6");
        // 防误剥：纯主机名恰为 ui 的病态输入不得剥坏 scheme（剥后非 scheme:// 形态回退）
        let (b, _) = parse_pair_url("http://ui?pair=tk7").unwrap();
        assert_eq!(b, "http://ui");
    }

    #[test]
    fn query_param_basics() {
        assert_eq!(query_param("http://h/p?a=1&token=zz", "token").as_deref(), Some("zz"));
        assert_eq!(query_param("http://h/p?a=1", "token"), None);
        assert_eq!(query_param("http://h/p?empty=", "empty"), None);
    }

    #[test]
    fn mask_token_never_leaks_middle() {
        assert_eq!(mask_token("12345678"), "***");
        let m = mask_token("abcdefgh12345678");
        assert!(m.starts_with("abcd") && m.ends_with("5678") && !m.contains("efgh"));
        // 回归：非 ASCII key（chars 边界）不得 panic
        let m = mask_token("你好世界你好世界好");
        assert!(m.contains('…'));
    }

    #[test]
    fn norm_base_variants_collapse() {
        // 回归：大小写/默认端口/尾斜杠变体归一
        assert_eq!(norm_base("https://Host.example.com"), norm_base("https://host.example.com"));
        assert_eq!(norm_base("https://host.example.com:443"), norm_base("https://host.example.com"));
        assert_eq!(norm_base("http://host.example.com:80/"), norm_base("http://host.example.com"));
        assert_eq!(norm_base("http://[::1]:8431"), "http://[::1]:8431", "IPv6 字面量保持");
        assert_ne!(norm_base("https://host.example.com:8443"), norm_base("https://host.example.com"), "非默认端口不归一");
    }
}

#[cfg(test)]
mod e3b_role_pin_tests {
    use super::*;

    #[test]
    fn e3b_escalation_detection_matrix() {
        let v = vec!["default".to_string()];
        let wide = vec!["default".to_string(), "team".to_string()];
        assert!(detect_escalation("viewer", &v, "member", &v), "角色升秩=抬升");
        assert!(detect_escalation("member", &v, "admin", &v), "→admin=抬升");
        assert!(detect_escalation("viewer", &v, "viewer", &wide), "空间集增量=抬升");
        assert!(!detect_escalation("admin", &wide, "viewer", &v), "降级/收缩不是抬升");
        assert!(!detect_escalation("member", &v, "member", &v), "原样重连零扰动");
        assert!(!detect_escalation("admin", &wide, "member", &v), "同秩+空间子集放行");
        assert!(role_rank("viewer") < role_rank("member") && role_rank("member") < role_rank("admin"));
        // 回归：owner 是最高秩——owner→admin 是真实降级不拦，admin→owner 才是抬升
        assert!(role_rank("owner") > role_rank("admin"));
        assert!(!detect_escalation("owner", &wide, "admin", &v), "owner 声明 admin 不是抬升");
        assert!(detect_escalation("admin", &v, "owner", &v), "admin 声明 owner 是抬升");
    }
}

// ═══ connect 对 SSO 302 误报 ═══
// 反代 SSO 域名下 /remote-api 302 跳登录页，reqwest 跟随后拿 200 HTML
// → JSON 解析 Null → 旧实现报「身份密钥无效（200）：校验失败」误导（curl 实测
// whoami 得 302 Location: sso.example.com）。收口：识别重定向/非 JSON 形态，
// 改报接入指引（setup.sh 路径），真 401 JSON 错误体仍走原「身份密钥无效」报错。
#[cfg(test)]
mod s6_sso_intercept_tests {
    use super::*;

    #[test]
    fn s6_sso_intercept_detection_matrix() {
        let req = "https://host.example.com/remote-api/v1/whoami";
        // ① 跟随过重定向 + 非 JSON（302 → 登录页 200 HTML）→ 拦截，
        // 描述须带落地页线索（排障直击反代域名）
        let hit = sso_intercepted(req, "https://sso.example.com/?rd=x", &Value::Null);
        assert!(hit.is_some(), "重定向+非 JSON 必判 SSO 拦截");
        assert!(hit.unwrap().contains("sso.example.com"), "拦截描述须含落地页线索");
        // ② 未重定向但应答非 JSON（登录页/代理错误页直出）→ 拦截
        assert!(sso_intercepted(req, req, &Value::Null).is_some(), "非 JSON 应答判拦截");
        // ③ 正常 200 JSON whoami → 非拦截（正常链路）
        assert!(sso_intercepted(req, req, &json!({"ok": true, "user": "u", "role": "member"})).is_none());
        // ④ 401 JSON 错误体（真身份密钥问题）→ 非拦截，走「身份密钥无效」原报错
        assert!(sso_intercepted(req, req, &json!({"ok": false, "error": "身份密钥无效"})).is_none(),
            "JSON 错误体是密钥问题不是 SSO 拦截");
        // ⑤ 重定向后仍拿回合法 whoami（同主机规范化跳转等）→ 不误判拦截不阻断接入
        assert!(sso_intercepted(req, "https://host.example.com/remote-api/v1/whoami/",
            &json!({"ok": true})).is_none(), "重定向后合法 whoami 不算 SSO 拦截");
        // ⑥ 重定向后 JSON 但非合法 whoami（ok:false）→ 拦截（SSO 落地页 JSON 变体）
        assert!(sso_intercepted(req, "https://sso.example.com/", &json!({"ok": false})).is_some());
    }
}
