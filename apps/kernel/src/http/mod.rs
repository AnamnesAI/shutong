//! 内核 HTTP 处理函数模块（按职责拆分，路由表与中间件仍保留在 `lib.rs`）。

pub(crate) mod model_test;
pub(crate) mod sessions;
pub(crate) mod upgrade;
pub(crate) mod wiki_gen;
