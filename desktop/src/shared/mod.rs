//! 跨编译入口（st-kernel / st-mcp / st-cli）共享的纯 std 基础模块。
//! 本目录严禁引用 `crate:*` 或重型运行时依赖（模型/数据库/HTTP/异步运行时），
//! 保证独立二进制 via `#[path]` 复用时保持最小依赖树。

pub mod home_policy;
