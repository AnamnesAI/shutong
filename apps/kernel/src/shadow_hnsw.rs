//! 影子 HNSW 实验退役存根（向量路默认使用 flat 索引）。
//! 已移除影子状态与双跑 diff 实现，仅保留本开关读取占位用于配置兼容。
//!
//! 已删除影子实现全族（ShadowState/shadow_prebuild/hnsw_lane/
//! shadow_compare/双跑 diff 记录/shadow_hnsw.jsonl 对账消费/rearm 后台线程/F4 skip
//! 观测桶），仅保留本开关读取占位：
//! 关（现状）=零开销语义不变——影子路已不存在，本函数仅作配置回显（诊断面可读）；
//! 开=本版本无效果（影子路已删），**回退锚=git**（影子全族实现完好在 及
//! 之前版本，`git checkout -- apps/kernel/src/shadow_hnsw.rs` + retrieval 调用
//! 点随版回退即可重启实验；历史对账数据 data/shadow_hnsw.jsonl /
//! data/shadow_daily.jsonl 保留不删，只读）。
//! 注意：retrieval.engine=hnsw 配置自本版本起同样被忽略（向量路恒 flat）。
//! 常驻 flat 生产路径（F2 stale-serve 重装/flat 装载/启动预热/常驻观测桶）已迁驻
//! resident_flat.rs，保持原有行为。
use crate::*;

/// 影子开关读取占位（T2.4 原样签名）。仅剩消费点：/api/governance/shadow-report
/// 退役回显。翻 true 不再有任何效果（影子路已删），保留读取仅为配置兼容与回退指路。
pub(crate) fn shadow_hnsw_enabled() -> bool {
    read_config()["retrieval"]["shadow_hnsw"].as_bool().unwrap_or(true)
}
