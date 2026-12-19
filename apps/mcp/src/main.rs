//! st-mcp——MCP stdio 薄壳（A 案，同步阻塞版）
//! stdio JSON-RPC → 内核 HTTP（127.0.0.1:8431，ST_MCP_BASE 可覆盖）。
//! 工具表与分发在 mcp_tools.rs（与 kernel /mcp HTTP 端点共享）。
//! 内核未启动时明确报错不挂起。
//! 远程薄客户端——base 非本机（client.json / 显式 URL）时进入桥接模式：
//! stdio JSON-RPC 原样转发远端 {base}/mcp（工具表/鉴权/空间强制全在主机端），
//! 本地零状态：不记录记忆、不跑模型。

use shutong_client::mcp_tools;

use serde_json::Value;
use std::io::{BufRead, Write};

/// 畸形 JSON 行的 JSON-RPC 解析错误应答——code -32700，id=null
/// （规范口径：解析失败取不到请求 id）。旧实现静默 continue，客户端等不到应答只能超时。
fn parse_error_resp() -> String {
    serde_json::json!({"jsonrpc":"2.0","id":null,
        "error":{"code":-32700,"message":"Parse error：请求行非合法 JSON"}}).to_string()
}

fn main() {
    if matches!(std::env::args().nth(1).as_deref(), Some("--version" | "-V")) {
        println!("st-mcp {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    let env_base = std::env::var("ST_MCP_BASE").unwrap_or_default();
    let (base, remote) = if env_base.is_empty() {
        // client.json 一律视为远程薄客户端形态（主机端自身无 client.json）
        match mcp_tools::client_config() {
            Some(c) => (c.base.clone(), true),
            None => ("http://127.0.0.1:8431".into(), false),
        }
    } else {
        let remote = !(env_base.contains("127.0.0.1") || env_base.contains("localhost") || env_base.contains("[::1]"));
        (env_base.trim_end_matches('/').to_string(), remote)
    };
    let key = std::env::var("ST_SHUTONG_TOKEN").ok()
        .or_else(|| std::env::var("ST_MCP_KEY").ok())
        .or_else(|| mcp_tools::client_config().and_then(|c| c.key));
    // 档位解析一次（环境变量 ST_MCP_PROFILE；core/full 归一在 profile_norm——
    // 缺失或非法值一律 full）。本机模式套 ProfileGuard 守卫分发全程（tools/list 与
    // tools/call 双面生效）；远程桥接模式档位随 x-st-mcp-profile 转发头传给主机端。
    let profile = mcp_tools::profile_norm(std::env::var("ST_MCP_PROFILE").ok().as_deref());
    let _profile_guard = if remote { None } else { Some(mcp_tools::ProfileGuard::new(profile)) };
    let stdin = std::io::stdin();
    let reader = stdin.lock();
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    for line in reader.lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() { continue }
        if remote {
            // 桥接：原样 JSON-RPC → {base}/mcp，应答原样回写（notifications 空应答跳过）
            let resp = mcp_tools::mcp_bridge_call_with_profile(&base, key.as_deref(), profile, &line);
            if !resp.is_empty() {
                let _ = writeln!(out, "{resp}");
                let _ = out.flush();
            }
            continue;
        }
        let Ok(req) = serde_json::from_str::<Value>(&line) else {
            // 畸形 JSON 行回 -32700/id=null，不再静默吞掉
            let _ = writeln!(out, "{}", parse_error_resp());
            let _ = out.flush();
            continue;
        };
        if let Some(resp) = mcp_tools::mcp_dispatch(&base, &req) {
            let _ = writeln!(out, "{resp}");
            let _ = out.flush();
        }
    }
}

/// 畸形行应答契约——JSON-RPC 2.0 解析错误 code -32700、id=null（解析失败
/// 取不到 id 的规范口径）
#[cfg(test)]
mod t5_parse_error_tests {
    use super::*;

    #[test]
    fn parse_error_resp_shape() {
        let v: Value = serde_json::from_str(&parse_error_resp()).unwrap();
        assert_eq!(v["jsonrpc"], "2.0");
        assert!(v["id"].is_null(), "解析失败取不到 id，规范口径 id=null");
        assert_eq!(v["error"]["code"], -32700);
        assert!(v["error"]["message"].as_str().unwrap().contains("JSON"));
    }
}
