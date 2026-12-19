// ═══ ：模型目录——静态内置元数据表 + 用户 meta 覆盖合并 ═══
// 背景：llm.json 只有连接配置（base_url/model/api_key/format），零能力元数据。
// 此处只落数据与合并纯函数；消费侧（裁窗/thinking 开关按 ctx_window/reasoning 决策）
// 是调用方负责——llm_cfgs_id 等请求构造行为此处零改动。
// 结构先例：与 llm.rs llm_proto（:72-78 按 base_url/format 推断协议）同风格——
// 纯函数、无状态、按模型名（小写归一）匹配。
//
// ── 匹配规则（catalog_meta）──
// 1. 入参 trim + to_lowercase 归一后匹配（用户手填 GLM-5.3 / glm-5.3 等价）；
// 2. 精确表（EXACT）命中 → 直接采用，优先于一切前缀规则
// （例：glm-4.5v 精确命中视觉版，不会被 glm-4.5 前缀盖掉）；
// 3. 否则收集前缀表（PREFIX）全部命中项，取最长 pattern；
// 同长平局取表中靠后者（表内刻意不排同长重叠 pattern，此条为防御性口径）
// （例：claude-sonnet-4-20250514 同时命中 claude-sonnet-4 与 claude-，前者更长胜出）；
// 4. 全部未命中 → None（UI 据此不展示徽标；B12 消费侧回落保守行为）。
//
// ── 数值口径 ──
// 按各厂商公开资料口径整理（截至 2026-10）；拿不准/家族内分歧大的取保守值
//（ctx 宁小勿大：B12 裁窗按 ctx_window 截断，虚标会撑爆真实上限报 400 错；
// reasoning 宁假勿真：误开 thinking 只是少思考不报错），行尾注释「公开资料口径，
// 可被用户 meta 覆盖纠正」者即此类。所有条目均可被 llm.json provider 条目的
// "meta": {ctx_window, max_output, vision, reasoning}（任一子集）覆盖纠正（merged_meta）。

/// 模型能力元数据（静态目录条目与用户覆盖合并后的最终形态）
/// ctx_window/max_output 单位=token；vision=是否支持图像输入；reasoning=是否有思考/推理模式
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelMeta {
    pub ctx_window: u32,
    pub max_output: u32,
    pub vision: bool,
    pub reasoning: bool,
}

const fn meta(ctx: u32, out: u32, vision: bool, reasoning: bool) -> ModelMeta {
    ModelMeta { ctx_window: ctx, max_output: out, vision, reasoning }
}

/// 精确表：小写归一后全名匹配（优先于一切前缀）
pub(crate) const EXACT: &[(&str, ModelMeta)] = &[
    // ── OpenAI ──
    ("gpt-4o", meta(128_000, 16_384, true, false)),
    ("gpt-4o-mini", meta(128_000, 16_384, true, false)),
    ("gpt-4.1", meta(1_047_576, 32_768, true, false)),
    ("gpt-4.1-mini", meta(1_047_576, 32_768, true, false)),
    ("o3", meta(200_000, 100_000, true, true)),
    ("o4-mini", meta(200_000, 100_000, true, true)),
    // ── DeepSeek（官方文档 128K ctx 口径）──
    ("deepseek-chat", meta(131_072, 8_192, false, false)),
    ("deepseek-reasoner", meta(131_072, 8_192, false, true)),
    // ── Moonshot 旧系（ctx 按型号名分级，只能精确列）──
    ("moonshot-v1-8k", meta(8_192, 4_096, false, false)),
    ("moonshot-v1-128k", meta(131_072, 8_192, false, false)),
    // ── 智谱视觉版（精确列，避免被 glm-4.5 前缀按纯文本盖掉）──
    ("glm-4.5v", meta(131_072, 32_768, true, true)),
];

/// 前缀表：小写归一后 starts_with 匹配，最长 pattern 优先（家族系列名+日期尾缀通吃）
pub(crate) const PREFIX: &[(&str, ModelMeta)] = &[
    // ── OpenAI ──
    ("gpt-5", meta(400_000, 128_000, true, true)), // 公开资料口径，可被用户 meta 覆盖纠正
    // ── Anthropic（200k ctx 全系一致；thinking 仅 4 代系与 3-7 支持）──
    ("claude-sonnet-4", meta(200_000, 64_000, true, true)),
    ("claude-opus-4", meta(200_000, 32_000, true, true)),
    ("claude-3-7-sonnet", meta(200_000, 64_000, true, true)),
    ("claude-3-5-sonnet", meta(200_000, 8_192, true, false)),
    ("claude-haiku", meta(200_000, 8_192, true, false)), // 公开资料口径，可被用户 meta 覆盖纠正（haiku-4.5 输出上限更高）
    ("claude-", meta(200_000, 8_192, true, false)), // claude 家族兜底（3 代系旧款），保守口径，可被用户 meta 覆盖纠正
    // ── 智谱 GLM（本项目在用 glm-5.3）──
    ("glm-4.5", meta(131_072, 32_768, false, true)),
    ("glm-4.6", meta(200_000, 65_536, false, true)), // 公开资料口径，可被用户 meta 覆盖纠正
    ("glm-5", meta(131_072, 16_384, false, true)), // 公开资料口径，可被用户 meta 覆盖纠正（glm-5.3/glm-5.3-flash 同前缀）
    // ── DeepSeek ──
    ("deepseek-v3", meta(131_072, 8_192, false, false)),
    ("deepseek-r1", meta(131_072, 8_192, false, true)),
    // ── 阿里 Qwen ──
    ("qwen3-vl", meta(131_072, 8_192, true, true)), // 视觉版：前缀更长，胜过 qwen3
    ("qwen3", meta(131_072, 8_192, false, true)), // qwen3 系 hybrid thinking，保守记支持
    ("qwen-max", meta(32_768, 8_192, false, false)), // 公开资料口径，可被用户 meta 覆盖纠正（latest 版差异大）
    // ── Moonshot Kimi（kimi-k2 系 + Kimi Coding Plan 在用 k2.6 型号）──
    ("kimi-k2", meta(131_072, 8_192, false, false)), // 公开资料口径，可被用户 meta 覆盖纠正（thinking 变体需单独覆盖 reasoning）
    ("k2.6", meta(131_072, 8_192, false, false)), // 公开资料口径，可被用户 meta 覆盖纠正（UI 预设 Kimi Coding Plan 型号 K2.6-code-preview）
    // ── Google Gemini ──
    ("gemini-2.5", meta(1_047_576, 65_536, true, true)),
    ("gemini-2.0", meta(1_047_576, 8_192, true, false)),
    // ── Meta Llama（ctx 宁小勿大：3 原生 8k，3.1/3.3 才 128k，未逐条单列）──
    ("llama-4", meta(131_072, 4_096, true, false)), // 公开资料口径，可被用户 meta 覆盖纠正（原生多模态）
    ("llama-3", meta(8_192, 4_096, false, false)), // 公开资料口径，可被用户 meta 覆盖纠正（3.1/3.3 实为 128k，保守记基础款）
    // ── Mistral / xAI ──
    ("mistral", meta(131_072, 8_192, false, false)),
    ("grok-4", meta(262_144, 8_192, false, true)),
    ("grok-", meta(131_072, 8_192, false, false)),
];

/// 目录匹配：精确优先 → 最长前缀优先 → 未命中 None（规则详见文件头）
pub fn catalog_meta(model: &str) -> Option<ModelMeta> {
    let name = model.trim().to_lowercase();
    if name.is_empty() { return None; }
    if let Some((_, meta)) = EXACT.iter().find(|(p, _)| *p == name) {
        return Some(*meta);
    }
    // 最长前缀胜出：max_by_key 平局取靠后者——表内刻意不排同长重叠 pattern，
    // 此条仅为防御性口径（真出现同长重叠即表数据问题）
    PREFIX.iter()
        .filter(|(p, _)| name.starts_with(p))
        .max_by_key(|(p, _)| p.len())
        .map(|(_, meta)| *meta)
}

/// 覆盖合并：用户 meta（llm.json provider 条目可选 "meta" 对象，
/// {ctx_window, max_output, vision, reasoning} 任一子集，null 视同缺省）非空字段
/// 覆盖静态值，缺省字段回落静态值。规则：
/// 静态命中 + 用户给 0 个字段（含 None/空对象/全 null）→ 纯静态值；
/// 静态命中 + 用户给部分字段 → 逐字段覆盖；
/// 静态未命中 + 用户给了至少一个有效字段 → 按用户值构造（未给字段记 0/false=未知，
/// B12 消费侧对 0 应视作「不限/未知」处理，不得当 0 容量裁窗）；
/// 静态未命中 + 用户无有效字段 → None。
pub fn merged_meta(model: &str, user: Option<&serde_json::Value>) -> Option<ModelMeta> {
    let base = catalog_meta(model);
    let obj = user.and_then(|v| v.as_object());
    // 提取用户有效字段（类型不符/null 一律视同缺省，静默回落静态——容错优先）
    let uctx = obj.and_then(|o| o.get("ctx_window")).and_then(|v| v.as_u64());
    let uout = obj.and_then(|o| o.get("max_output")).and_then(|v| v.as_u64());
    let uvis = obj.and_then(|o| o.get("vision")).and_then(|v| v.as_bool());
    let urea = obj.and_then(|o| o.get("reasoning")).and_then(|v| v.as_bool());
    let any_user = uctx.is_some() || uout.is_some() || uvis.is_some() || urea.is_some();
    if base.is_none() && !any_user { return None; }
    let (mut ctx, mut out, mut vis, mut rea) = match base {
        Some(m) => (m.ctx_window, m.max_output, m.vision, m.reasoning),
        // 静态未知：0/false=未知占位（语义见函数头注）
        None => (0, 0, false, false),
    };
    if let Some(n) = uctx { ctx = u32::try_from(n).unwrap_or(u32::MAX); }
    if let Some(n) = uout { out = u32::try_from(n).unwrap_or(u32::MAX); }
    if let Some(b) = uvis { vis = b; }
    if let Some(b) = urea { rea = b; }
    Some(ModelMeta { ctx_window: ctx, max_output: out, vision: vis, reasoning: rea })
}

/// /models 实时元数据 × 静态目录按字段合并（展示视图，禁止落盘——
/// llm.json meta 持久化是用户显式行为，走 model_slots_save 通道，自动通道一律不写）。
/// 规则与 merged_meta 同语义（厂商实时值对应用户 meta 的地位）：
/// 厂商实时值优先，缺字段逐项回落静态目录值；
/// 静态未命中 + 厂商至少给一字段 → 按厂商值构造（未给字段 0/false=未知占位，
/// 消费侧对 0 应视作「不限/未知」，不得当 0 容量裁窗——merged_meta 同口径）；
/// 两边全无 → None（不造伪元数据，/models 条目保持无 meta 字段）。
/// vision/reasoning 只来自静态目录（/models 元数据无此二字段的多厂商口径）。
pub fn merge_vendor_meta(model: &str, vendor_ctx: Option<u64>, vendor_out: Option<u64>)
    -> Option<ModelMeta> {
    let base = catalog_meta(model);
    if base.is_none() && vendor_ctx.is_none() && vendor_out.is_none() { return None; }
    let (mut ctx, mut out, vis, rea) = match base {
        Some(m) => (m.ctx_window, m.max_output, m.vision, m.reasoning),
        None => (0, 0, false, false),
    };
    if let Some(n) = vendor_ctx { ctx = u32::try_from(n).unwrap_or(u32::MAX); }
    if let Some(n) = vendor_out { out = u32::try_from(n).unwrap_or(u32::MAX); }
    Some(ModelMeta { ctx_window: ctx, max_output: out, vision: vis, reasoning: rea })
}

// ═══ 单测：目录匹配（精确/前缀/归一/未知/最长优先）+ 覆盖合并（全/部分/空/未知+用户）═══
#[cfg(test)]
mod b11_catalog_tests {
    use super::*;

    // ── 目录匹配 ──

    #[test]
    fn exact_match_hits_full_name() {
        // 精确表：全名命中，数值逐字段到位
        assert_eq!(catalog_meta("gpt-4o"), Some(meta(128_000, 16_384, true, false)));
        assert_eq!(catalog_meta("deepseek-chat"), Some(meta(131_072, 8_192, false, false)));
        assert_eq!(catalog_meta("moonshot-v1-8k"), Some(meta(8_192, 4_096, false, false)));
    }

    #[test]
    fn prefix_family_match_hits() {
        // 前缀家族：系列名+日期/变体尾缀通吃（本项目在用型号 glm-5.3 必须命中）
        let glm = catalog_meta("glm-5.3").unwrap();
        assert!(glm.reasoning, "glm-5.3（本项目主用）须命中 glm-5 前缀且 reasoning=true");
        assert_eq!(catalog_meta("claude-sonnet-4-20250514"), catalog_meta("claude-sonnet-4"));
        assert_eq!(catalog_meta("deepseek-v3.1"), catalog_meta("deepseek-v3"));
        assert_eq!(catalog_meta("K2.6-code-preview"), catalog_meta("k2.6"), "Kimi Coding Plan 预设型号须命中");
    }

    #[test]
    fn case_and_whitespace_normalized() {
        // 大小写/首尾空白归一：GLM-5.3 与 glm-5.3 等价
        assert_eq!(catalog_meta("GLM-5.3"), catalog_meta("glm-5.3"));
        assert_eq!(catalog_meta("  DeepSeek-Chat  "), catalog_meta("deepseek-chat"));
        assert_eq!(catalog_meta("Claude-Sonnet-4-5"), catalog_meta("claude-sonnet-4"));
    }

    #[test]
    fn unknown_model_returns_none() {
        assert_eq!(catalog_meta("my-private-model-xx"), None);
        assert_eq!(catalog_meta(""), None);
        assert_eq!(catalog_meta("   "), None);
    }

    #[test]
    fn exact_beats_prefix() {
        // 精确优先：glm-4.5v（视觉版）不被更短前缀 glm-4.5（纯文本）盖掉
        assert_eq!(catalog_meta("glm-4.5v"), Some(meta(131_072, 32_768, true, true)));
        assert_ne!(catalog_meta("glm-4.5v"), catalog_meta("glm-4.5"));
    }

    #[test]
    fn longest_prefix_wins_on_overlap() {
        // 两条前缀规则重叠：claude-sonnet-4-20250514 同时命中 claude-sonnet-4（15 字符）
        // 与 claude-（7 字符）→ 最长者胜（输出 64000 而非兜底 8192）
        assert_eq!(catalog_meta("claude-sonnet-4-20250514").unwrap().max_output, 64_000);
        // qwen3-vl（视觉）对 qwen3-2-vl… 规则重叠同理：qwen3-vl 前缀长于 qwen3
        assert!(catalog_meta("qwen3-vl-plus").unwrap().vision, "qwen3-vl 长前缀须胜出（vision=true）");
    }

    // ── 覆盖合并 ──

    #[test]
    fn user_full_override_wins_all_fields() {
        let user = serde_json::json!({"ctx_window": 4096, "max_output": 1024, "vision": false, "reasoning": false});
        let got = merged_meta("gpt-4o", Some(&user)).unwrap();
        assert_eq!(got, meta(4_096, 1_024, false, false), "用户全字段须整体压过静态值");
    }

    #[test]
    fn user_partial_override_rest_falls_back_to_static() {
        // 部分覆盖：只给 ctx_window，其余三字段回落静态（deepseek-chat 静态口径）
        let user = serde_json::json!({"ctx_window": 65536});
        assert_eq!(merged_meta("deepseek-chat", Some(&user)).unwrap(),
            meta(65_536, 8_192, false, false));
        // 只给布尔字段同理
        let user2 = serde_json::json!({"reasoning": false});
        let got = merged_meta("deepseek-reasoner", Some(&user2)).unwrap();
        assert!(!got.reasoning && got.ctx_window == 131_072, "布尔覆盖+数值回落静态");
    }

    #[test]
    fn empty_or_absent_user_meta_falls_back_to_static() {
        // None / 空对象 / 全 null：三种「无有效字段」形态一律纯静态
        let static_meta = catalog_meta("gpt-4o").unwrap();
        assert_eq!(merged_meta("gpt-4o", None).unwrap(), static_meta);
        assert_eq!(merged_meta("gpt-4o", Some(&serde_json::json!({}))).unwrap(), static_meta);
        assert_eq!(merged_meta("gpt-4o", Some(&serde_json::json!({"ctx_window": null, "vision": null}))).unwrap(), static_meta);
    }

    #[test]
    fn unknown_model_with_user_meta_returns_user_values() {
        // 静态未知 + 用户给了 meta → 按用户值构造（未给字段 0/false=未知占位）
        let user = serde_json::json!({"ctx_window": 32768});
        assert_eq!(merged_meta("my-private-model", Some(&user)).unwrap(),
            meta(32_768, 0, false, false));
        // 静态未知 + 用户无有效字段 → None（不造全零伪元数据）
        assert_eq!(merged_meta("my-private-model", None), None);
        assert_eq!(merged_meta("my-private-model", Some(&serde_json::json!({"vision": null}))), None);
    }

    #[test]
    fn user_meta_wrong_types_are_tolerated() {
        // meta 形状怪异（字符串/错型）：容错视同缺省，回落静态，绝不 panic
        assert_eq!(merged_meta("gpt-4o", Some(&serde_json::json!("oops"))).unwrap(),
            catalog_meta("gpt-4o").unwrap());
        assert_eq!(merged_meta("gpt-4o", Some(&serde_json::json!({"ctx_window": "big"}))).unwrap(),
            catalog_meta("gpt-4o").unwrap());
    }
}

// ═══ B13单测：merge_vendor_meta（/models 实时值 × 静态目录按字段合并）═══
#[cfg(test)]
mod b13_merge_vendor_tests {
    use super::*;

    #[test]
    fn vendor_value_wins_and_catalog_fills_missing_fields() {
        // 厂商实时 ctx 压过静态值；厂商未给的 max_output 回落静态目录
        let got = merge_vendor_meta("gpt-4o", Some(64_000), None).unwrap();
        assert_eq!(got.ctx_window, 64_000, "厂商实时 ctx 优先");
        assert_eq!(got.max_output, 16_384, "厂商缺字段回落静态目录");
    }

    #[test]
    fn vendor_output_only_catalog_fills_ctx() {
        // 只给厂商输出上限：ctx 回落静态、max_output 用厂商值
        let got = merge_vendor_meta("deepseek-chat", None, Some(4_096)).unwrap();
        assert_eq!(got.ctx_window, 131_072);
        assert_eq!(got.max_output, 4_096);
    }

    #[test]
    fn unknown_model_with_vendor_values_constructs_placeholder() {
        // 静态未知 + 厂商给 ctx → 按厂商值构造，未给字段 0/false=未知占位
        let got = merge_vendor_meta("my-private-model", Some(32_768), None).unwrap();
        assert_eq!(got, meta(32_768, 0, false, false));
        // 只给输出上限同理
        let got2 = merge_vendor_meta("my-private-model", None, Some(8_192)).unwrap();
        assert_eq!(got2, meta(0, 8_192, false, false));
    }

    #[test]
    fn both_sides_silent_returns_none() {
        // 静态未知 + 厂商无任何字段 → None（不造伪元数据）
        assert_eq!(merge_vendor_meta("my-private-model", None, None), None);
    }

    #[test]
    fn oversized_vendor_number_clamps_to_u32_max() {
        // 厂商异常巨值（u64 超 u32）：钳到 u32:MAX 不 panic 不回绕（merged_meta 同口径）
        let got = merge_vendor_meta("my-private-model", Some(u64::MAX), None).unwrap();
        assert_eq!(got.ctx_window, u32::MAX);
    }

    #[test]
    fn vision_reasoning_only_from_catalog() {
        // /models 元数据无 vision/reasoning 字段口径：布尔能力只来自静态目录
        let got = merge_vendor_meta("glm-4.5v", Some(100_000), Some(16_384)).unwrap();
        assert!(got.vision && got.reasoning, "视觉/推理标志须来自静态目录");
        assert_eq!(got.ctx_window, 100_000);
        assert_eq!(got.max_output, 16_384);
    }
}
