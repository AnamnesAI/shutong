import { intlLocale, t } from '../../i18n'
import type { Row } from '../../shared/workspaceHelpers'

export const HARNESS_TOOLS = ['all', 'antigravity', 'codex', 'zcode', 'cindy', 'claude_code', 'openclaw'] as const

export const TOOL_PROPER: Record<string, string> = {
  antigravity: 'Antigravity',
  codex: 'Codex',
  zcode: 'ZCode',
  cindy: 'Cindy',
  claude_code: 'Claude Code',
  openclaw: 'OpenClaw',
}

export function toolLabel(k: string): string {
  if (k === 'all') return t('common.all')
  if (k === 'nmem') return t('sessions.tool.nmem')
  if (k === 'custom') return t('sessions.tool.custom')
  return TOOL_PROPER[k] || k || t('sessions.toolFallback')
}

export function formatMtime(ts: number, fallbackDate: string): string {
  if (ts > 0) return new Date(ts * 1000).toLocaleString(intlLocale())
  return fallbackDate
}

export type SessionPartInfo = {
  file: string
  part_num: number
  msg_count: number
  date: string
}

export type SessionListItem = {
  session_key: string
  tool: string
  base_sid: string
  space: string
  title: string
  summary: string
  msg_count: number
  part_count: number
  total_size: number
  latest_date: string
  latest_file: string
  latest_mtime: number
  parts?: SessionPartInfo[]
}

export type SessionCursor = {
  before_mtime: number
  before_key: string
}

export type HighlightSegment = {
  text: string
  match: boolean
}

export type SessionSearchHit = {
  file: string
  part_num: number
  file_index: number
  role: string
  highlights: HighlightSegment[]
}

export type SessionSearchItem = {
  session_key: string
  tool: string
  base_sid: string
  space: string
  title: string
  summary: string
  msg_count: number
  part_count: number
  total_size?: number
  latest_date: string
  latest_file?: string
  latest_mtime: number
  distilled_count?: number
  rank_score: number
  match_count: number
  hits: SessionSearchHit[]
}

export type SessionIndexingStatus = {
  total_parts: number
  indexed_parts: number
  pending_backfill_parts: number
  total_messages: number
  ready: boolean
  phase?: string
}

export type SessionSearchPayload = {
  query: string
  scope: string
  sort: string
  total_sessions: number
  total_matches: number
  items: SessionSearchItem[]
  next_cursor?: string | null
  indexing?: SessionIndexingStatus
}

export type OpenSessionTarget = {
  sessionKey: string
  focusFile?: string | null
  focusFileIndex?: number | null
  highlightQuery?: string | null
}

export type SessionListPayload = {
  total: number
  tool_counts: Record<string, number>
  spaces: string[]
  items: SessionListItem[]
  next_cursor?: SessionCursor | null
}

export type MergedMessage = {
  global_index: number
  part_num: number
  file: string
  file_index: number
  role: string
  chars: number
  hash: string
  text: string
}

export type SessionDetailPayload = {
  session_key: string
  tool: string
  base_sid: string
  space: string
  title: string
  summary: string
  msg_count: number
  part_count: number
  total_size: number
  latest_date: string
  latest_file: string
  latest_mtime: number
  chunks: number
  distilled: number
  memories: Row[]
  parts: SessionPartInfo[]
  messages: MergedMessage[]
}

export const PREVIEW_CHAR_LIMIT = 1800

export function cleanPromptPreview(raw: string): string {
  return raw
    .replace(/<\/?(USER_REQUEST|ADDITIONAL_METADATA)>/g, ' ')
    .replace(/\s+/g, ' ')
    .trim()
}


export function buildExcerptSegments(content: string, query: string): HighlightSegment[] {
  const q = query.trim()
  if (!content || !q) return []
  const baseTokens = [q, ...q.split(/\s+/).filter(t => t.length >= 2)]
  const cjkBigrams: string[] = []
  for (const part of q.split(/\s+/)) {
    const chars = Array.from(part)
    if (chars.some(c => c.charCodeAt(0) > 127) && chars.length > 2) {
      for (let i = 0; i <= chars.length - 2 && cjkBigrams.length < 16; i += 1) {
        cjkBigrams.push(chars.slice(i, i + 2).join(''))
      }
    }
  }
  const collectSpans = (tokens: string[]) => {
    const sorted = Array.from(new Set(tokens)).sort((a, b) => b.length - a.length)
    const lower = content.toLowerCase()
    const spans: [number, number][] = []
    for (const tok of sorted) {
      const tl = tok.toLowerCase()
      if (!tl) continue
      let pos = 0
      while (pos <= lower.length - tl.length) {
        const idx = lower.indexOf(tl, pos)
        if (idx < 0) break
        spans.push([idx, idx + tl.length])
        pos = idx + tl.length
        if (spans.length >= 24) break
      }
      if (spans.length >= 24) break
    }
    return spans
  }
  const primary = collectSpans(baseTokens)
  const spans = primary.length ? primary : collectSpans(cjkBigrams)
  if (!spans.length) return []
  spans.sort((a, b) => a[0] - b[0] || b[1] - a[1])
  const merged: [number, number][] = []
  for (const [s, e] of spans) {
    const last = merged[merged.length - 1]
    if (last && s <= last[1]) {
      last[1] = Math.max(last[1], e)
    } else {
      merged.push([s, e])
    }
  }
  const winStart = Math.max(0, merged[0][0] - 80)
  const winEnd = Math.min(content.length, winStart + 240)
  const out: HighlightSegment[] = []
  if (winStart > 0) out.push({ text: '…', match: false })
  let cur = winStart
  for (const [s, e] of merged) {
    if (e <= winStart || s >= winEnd) continue
    const cs = Math.max(s, winStart)
    const ce = Math.min(e, winEnd)
    if (cs > cur) out.push({ text: content.slice(cur, cs), match: false })
    if (ce > cs) {
      out.push({ text: content.slice(cs, ce), match: true })
      cur = ce
    }
  }
  if (cur < winEnd) out.push({ text: content.slice(cur, winEnd), match: false })
  if (winEnd < content.length) out.push({ text: '…', match: false })
  return out
}
