import { t, type MessageKey } from '../i18n'

export type Row = Record<string, unknown>
export const text = (v: unknown) => String(v ?? '')

const CHUNK_TYPE_KEYS: Record<string, MessageKey> = {
  lib: 'chunk.type.lib', rule: 'chunk.type.rule', review: 'chunk.type.review', retro: 'chunk.type.retro', session: 'chunk.type.session',
}

export function chunkTypeLabel(row: Row): string {
  if (row.kind !== 'chunk') return ''
  const key = CHUNK_TYPE_KEYS[text(row.type)]
  return key ? t(key) : ''
}

type SuppRef = { file?: unknown; date?: unknown }

export function supplementLines(row: Row): string[] {
  const lines: string[] = []
  const so = row.supplement_of as SuppRef | undefined
  if (so && text(so.file)) {
    const d = text(so.date)
    lines.push(t('search.suppOf', { file: text(so.file), date: d ? t('search.suppDate', { d }) : '' }))
  }
  const hs = row.has_supplements as SuppRef[] | undefined
  const valid = Array.isArray(hs) ? hs.filter(s => s && text(s.file)) : []
  if (valid.length) {
    const parts = valid.slice(0, 2).map(s => { const d = text(s.date); return `${text(s.file)}${d ? ` (${d})` : ''}` })
    const more = valid.length > 2 ? ` +${valid.length - 2}` : ''
    lines.push(t('search.hasSupps', { list: parts.join('; '), more }))
  }
  return lines
}
