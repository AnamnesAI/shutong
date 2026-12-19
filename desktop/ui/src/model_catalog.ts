// ═══ ：模型目录前端镜像常量（只读展示用）═══
// 同源同值镜像：本表与 Rust 侧 apps/kernel/src/model_catalog.rs 的 EXACT/PREFIX 静态目录
// 一一对应（数值/顺序/大小写口径完全一致）。⚠ 双向同步纪律：任何一侧增删改条目，
// 必须同步另一侧并在两侧提交说明注明——选镜像常量而非加只读端点的理由：
// 徽标是纯展示零配置写入，静态数据前端内置可离线渲染、免一次网络往返与端点维护；
// B12 消费票如需目录进内核决策，以 Rust 表为权威，本镜像仅服务 UI 徽标。
//
// 匹配规则与 Rust 侧一致：trim+小写归一 → 精确表优先 → 前缀表最长 pattern 胜出 →
// 全部未命中返回 null（UI 据此不展示徽标）。
// 数值口径：各厂商公开资料（截至 2026-10），保守值条目行注见 Rust 侧；用户可在
// llm.json provider 条目加 "meta": {ctx_window, max_output, vision, reasoning} 覆盖纠正
// （覆盖合并走内核 model_catalog:merged_meta，本票 UI 不做 meta 编辑入口）。

import { t } from './i18n'

export type ModelMeta = { ctx_window: number; max_output: number; vision: boolean; reasoning: boolean }

const EXACT: Record<string, ModelMeta> = {
  'gpt-4o': { ctx_window: 128000, max_output: 16384, vision: true, reasoning: false },
  'gpt-4o-mini': { ctx_window: 128000, max_output: 16384, vision: true, reasoning: false },
  'gpt-4.1': { ctx_window: 1047576, max_output: 32768, vision: true, reasoning: false },
  'gpt-4.1-mini': { ctx_window: 1047576, max_output: 32768, vision: true, reasoning: false },
  o3: { ctx_window: 200000, max_output: 100000, vision: true, reasoning: true },
  'o4-mini': { ctx_window: 200000, max_output: 100000, vision: true, reasoning: true },
  'deepseek-chat': { ctx_window: 131072, max_output: 8192, vision: false, reasoning: false },
  'deepseek-reasoner': { ctx_window: 131072, max_output: 8192, vision: false, reasoning: true },
  'moonshot-v1-8k': { ctx_window: 8192, max_output: 4096, vision: false, reasoning: false },
  'moonshot-v1-128k': { ctx_window: 131072, max_output: 8192, vision: false, reasoning: false },
  'glm-4.5v': { ctx_window: 131072, max_output: 32768, vision: true, reasoning: true },
}

// 前缀表：与 Rust 侧同序（最长 pattern 胜出；两侧均无同长重叠 pattern）
const PREFIX: [string, ModelMeta][] = [
  ['gpt-5', { ctx_window: 400000, max_output: 128000, vision: true, reasoning: true }],
  ['claude-sonnet-4', { ctx_window: 200000, max_output: 64000, vision: true, reasoning: true }],
  ['claude-opus-4', { ctx_window: 200000, max_output: 32000, vision: true, reasoning: true }],
  ['claude-3-7-sonnet', { ctx_window: 200000, max_output: 64000, vision: true, reasoning: true }],
  ['claude-3-5-sonnet', { ctx_window: 200000, max_output: 8192, vision: true, reasoning: false }],
  ['claude-haiku', { ctx_window: 200000, max_output: 8192, vision: true, reasoning: false }],
  ['claude-', { ctx_window: 200000, max_output: 8192, vision: true, reasoning: false }],
  ['glm-4.5', { ctx_window: 131072, max_output: 32768, vision: false, reasoning: true }],
  ['glm-4.6', { ctx_window: 200000, max_output: 65536, vision: false, reasoning: true }],
  ['glm-5', { ctx_window: 131072, max_output: 16384, vision: false, reasoning: true }],
  ['deepseek-v3', { ctx_window: 131072, max_output: 8192, vision: false, reasoning: false }],
  ['deepseek-r1', { ctx_window: 131072, max_output: 8192, vision: false, reasoning: true }],
  ['qwen3-vl', { ctx_window: 131072, max_output: 8192, vision: true, reasoning: true }],
  ['qwen3', { ctx_window: 131072, max_output: 8192, vision: false, reasoning: true }],
  ['qwen-max', { ctx_window: 32768, max_output: 8192, vision: false, reasoning: false }],
  ['kimi-k2', { ctx_window: 131072, max_output: 8192, vision: false, reasoning: false }],
  ['k2.6', { ctx_window: 131072, max_output: 8192, vision: false, reasoning: false }],
  ['gemini-2.5', { ctx_window: 1047576, max_output: 65536, vision: true, reasoning: true }],
  ['gemini-2.0', { ctx_window: 1047576, max_output: 8192, vision: true, reasoning: false }],
  ['llama-4', { ctx_window: 131072, max_output: 4096, vision: true, reasoning: false }],
  ['llama-3', { ctx_window: 8192, max_output: 4096, vision: false, reasoning: false }],
  ['mistral', { ctx_window: 131072, max_output: 8192, vision: false, reasoning: false }],
  ['grok-4', { ctx_window: 262144, max_output: 8192, vision: false, reasoning: true }],
  ['grok-', { ctx_window: 131072, max_output: 8192, vision: false, reasoning: false }],
]

/// 目录匹配：与 Rust catalog_meta 同规则（精确优先 → 最长前缀 → 未命中 null）
export function catalogMeta(model: string): ModelMeta | null {
  const name = model.trim().toLowerCase()
  if (!name) return null
  if (EXACT[name]) return EXACT[name]
  let best: [string, ModelMeta] | null = null
  for (const p of PREFIX) if (name.startsWith(p[0]) && (!best || p[0].length > best[0].length)) best = p
  return best ? best[1] : null
}

/// 徽标紧凑文案：「128k · 视觉 · 推理」/「128k · 8k out」；ctx 未知（0）则只列能力词。
/// 语义：vision/reasoning 都无时补 max_output（k 口径）避免徽标只剩一个干巴巴的 ctx。
export function metaBadge(m: ModelMeta): string {
  const ctx = m.ctx_window >= 1048576
    ? `${Math.round((m.ctx_window / 1048576) * 10) / 10}m`.replace('.0m', 'm')
    : m.ctx_window > 0 ? `${Math.round(m.ctx_window / 1024)}k` : ''
  const parts = [ctx, m.vision ? t('model.vision') : '', m.reasoning ? t('model.reasoning') : ''].filter(Boolean)
  if (parts.length === 1 && m.max_output > 0) parts.push(t('model.outUnit', { n: Math.round(m.max_output / 1024) }))
  return parts.join(' · ')
}
