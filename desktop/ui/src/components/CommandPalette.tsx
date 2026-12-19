import { useEffect, useRef, useState } from 'react'
import { Search, X } from 'lucide-react'
import { apiGet, apiPost } from '@/api'
import { ObjectLink, openObject } from '@/object'
import { Markdown } from '@/markdown'
import { RelatedList } from '@/tree'
import { Button } from '@/components/ui/button'
import { Badge } from '@/components/ui/badge'
import { useI18n, type MessageKey } from '@/i18n'

type Row = Record<string, any>
const text = (v: unknown) => String(v ?? '')

const KIND_KEYS: Record<string, MessageKey> = {
  memory: 'cmd.kind.memory',
  entity: 'cmd.kind.entity',
  source: 'cmd.kind.source',
  thread: 'cmd.kind.thread',
  crystals: 'cmd.kind.crystals',
  crystal: 'cmd.kind.crystal',
  skills: 'cmd.kind.skills',
  sources: 'cmd.kind.sources',
  memories: 'cmd.kind.memories',
  entities: 'cmd.kind.entities',
  chunk: 'cmd.kind.chunk',
}

export function CommandPalette() {
  const { t } = useI18n()
  const kindLabel = (k: string) => (KIND_KEYS[k] ? t(KIND_KEYS[k]) : k)
  const [open, setOpen] = useState(false)
  const [q, setQ] = useState('')
  const [items, setItems] = useState<Row[]>([])
  const [sel, setSel] = useState(0)
  const [recent, setRecent] = useState<Row[]>([])
  const [detail, setDetail] = useState<Row | null>(null)
  const inputRef = useRef<HTMLInputElement>(null)
  const listRef = useRef<HTMLDivElement>(null)

  useEffect(() => {
    const on = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') {
        e.preventDefault()
        setOpen(o => !o)
      }
      if (e.key === 'Escape') {
        setOpen(false)
        setDetail(null)
      }
    }
    addEventListener('keydown', on)
    const onOpen = () => setOpen(true)
    addEventListener('shutong-open-search', onOpen)
    return () => {
      removeEventListener('keydown', on)
      removeEventListener('shutong-open-search', onOpen)
    }
  }, [])

  useEffect(() => {
    if (open) setTimeout(() => inputRef.current?.focus(), 40)
  }, [open])

  useEffect(() => {
    try {
      setRecent(JSON.parse(localStorage.getItem('shutong_recent') || '[]'))
    } catch {
      setRecent([])
    }
  }, [open])

  useEffect(() => {
    if (!open || !q.trim()) {
      setItems([])
      return
    }
    const t = setTimeout(async () => {
      try {
        const r = await apiPost<Row[]>('/api/search', { query: q.trim(), kind: 'all', top_n: 10 })
        setItems(Array.isArray(r) ? r : [])
        setSel(0)
      } catch {
        setItems([])
      }
    }, 220)
    return () => clearTimeout(t)
  }, [q, open])

  useEffect(() => {
    if (!open || !listRef.current) return
    const el = listRef.current.querySelector<HTMLElement>(`[data-cmdk-idx="${sel}"]`)
    el?.scrollIntoView({ block: 'nearest' })
  }, [sel, open])

  const list = q.trim() ? items : recent
  const rememberRecent = (it: Row) => {
    const next = [it, ...recent.filter(r => r.uri !== it.uri)].slice(0, 8)
    setRecent(next)
    localStorage.setItem('shutong_recent', JSON.stringify(next))
  }

  function uriOf(it: Row): string {
    if (text(it.uri)) return text(it.uri)
    if (it.kind === 'memory') return `mem://memory/${text(it.id)}`
    if (it.kind === 'crystal') return `mem://crystal/${text(it.id)}`
    if (it.kind === 'chunk') return `mem://source/${text(it.file)}`
    if (it.kind === 'entity') return `mem://entity/${encodeURIComponent(text(it.id))}`
    return ''
  }

  const openItem = async (it: Row) => {
    const rec = { ...it, uri: uriOf(it) }
    rememberRecent(rec)
    setDetail(rec)
    try {
      if (it.kind === 'memory') {
        const d = await apiGet<Row>(`/api/memory_detail?id=${encodeURIComponent(text(it.id))}`)
        setDetail({ ...rec, body: text((d.memory as Row)?.content), related: (d.related as Row[]) ?? [] })
      } else if (it.kind === 'entity') {
        const d = await apiGet<Row>(`/api/entity_detail?name=${encodeURIComponent(text(it.id))}`)
        setDetail({ ...rec, body: text((d as Row).wiki) || t('cmd.entityFallback', { id: text(it.id), count: text((d as Row).count ?? '') }) })
      } else if (it.kind === 'chunk') {
        const uri = uriOf(it)
        if (uri) {
          setOpen(false)
          openObject(uri)
          return
        }
      }
    } catch {
      /* 详情失败不影响浮层可用 */
    }
  }

  if (!open) return null

  const KIND_ORDER: [string, string][] = [
    ['memory', t('cmd.kind.memory')],
    ['crystal', t('cmd.kind.crystal')],
    ['entity', t('cmd.kind.entity')],
    ['chunk', t('cmd.kind.chunk')],
  ]
  const sections: { label: string; rows: { it: Row; gi: number }[] }[] = []
  {
    let gi = 0
    for (const [k, label] of KIND_ORDER) {
      const rows = list.filter(it => text(it.kind) === k).map(it => ({ it, gi: gi++ }))
      if (rows.length) sections.push({ label, rows })
    }
    const rest = list.filter(it => !KIND_ORDER.some(([k]) => text(it.kind) === k)).map(it => ({ it, gi: gi++ }))
    if (rest.length) sections.push({ label: t('common.other'), rows: rest })
  }

  return (
    <div
      className="fixed inset-0 z-50 flex items-start justify-center bg-black/60 px-4 pt-[8vh] backdrop-blur-[2px] sm:pt-[10vh]"
      onClick={() => { setOpen(false); setDetail(null) }}
    >
      <div
        role="dialog"
        aria-modal="true"
        aria-label={t('cmd.dialogAria')}
        className="w-full max-w-2xl overflow-hidden rounded-[8px] border border-border bg-card shadow-2xl"
        onClick={e => e.stopPropagation()}
      >
        <div className="flex items-center gap-2.5 border-b border-border px-3.5">
          <Search className="size-4 shrink-0 text-subtle" aria-hidden="true" />
          <input
            ref={inputRef}
            data-cmdk="true"
            value={q}
            onChange={e => setQ(e.target.value)}
            onKeyDown={e => {
              if (e.key === 'ArrowDown') { e.preventDefault(); setSel(s => Math.min(s + 1, Math.max(0, list.length - 1))) }
              if (e.key === 'ArrowUp') { e.preventDefault(); setSel(s => Math.max(0, s - 1)) }
              if (e.key === 'Enter' && list[sel]) openItem(list[sel])
            }}
            placeholder={t('cmd.placeholder')}
            className="h-11 flex-1 border-0 bg-transparent p-0 text-[13.5px] text-ink shadow-none outline-none placeholder:text-subtle"
            autoFocus
          />
          <kbd className="hidden items-center rounded-[4px] border border-border bg-card2 px-1.5 py-0.5 font-mono text-[10px] text-subtle sm:inline-flex">
            Esc
          </kbd>
          <Button
            size="icon-sm"
            variant="ghost"
            aria-label={t('cmd.closeAria')}
            onClick={() => { setOpen(false); setDetail(null) }}
          >
            <X className="size-3.5" />
          </Button>
        </div>

        {detail && (
          <div className="max-h-44 space-y-2 overflow-y-auto border-b border-border bg-side-bg/60 px-4 py-3 text-xs">
            <div className="flex items-center justify-between gap-2">
              <div className="flex min-w-0 items-center gap-2">
                <Badge variant="outline" className="shrink-0">{kindLabel(text(detail.kind))}</Badge>
                <b className="truncate text-[13px] font-medium text-ink">{text(detail.title)}</b>
              </div>
              <Button size="xs" variant="ghost" onClick={() => setDetail(null)}>
                {t('cmd.hidePreview')}
              </Button>
            </div>
            {detail.body ? <div className="text-ink2"><Markdown text={text(detail.body).slice(0, 600)} /></div> : null}
            <RelatedList items={detail.related as Row[] | undefined} />
            <div><ObjectLink uri={text(detail.uri)} label={t('common.openObjectDetail')} /></div>
          </div>
        )}

        <div ref={listRef} role="listbox" className="max-h-[46vh] overflow-y-auto divide-y divide-border">
          {!q.trim() && !list.length && (
            <div className="px-4 py-10 text-center text-xs text-subtle">{t('cmd.emptyPrompt')}</div>
          )}
          {sections.map(sec => (
            <div key={sec.label}>
              <div className="flex items-center justify-between bg-side-bg/70 px-3.5 py-1.5 text-[10.5px] font-medium uppercase tracking-wider text-subtle">
                <span>{sec.label}</span>
                <span className="font-mono tabular-nums">{sec.rows.length}</span>
              </div>
              <div className="divide-y divide-border">
                {sec.rows.map(({ it, gi }) => {
                  const active = gi === sel
                  return (
                    <div
                      key={`${it.uri}-${gi}`}
                      role="option"
                      aria-selected={active}
                      data-cmdk-idx={gi}
                      onClick={() => openItem(it)}
                      title={text(it.relevance_reason) || undefined}
                      className={`cursor-pointer border-l-2 px-3.5 py-2 transition-colors ${active ? 'border-l-primary bg-primary/10' : 'border-l-transparent hover:bg-card2/40'}`}
                    >
                      <div className="flex items-baseline gap-2">
                        <span className="shrink-0 font-mono text-[10.5px] text-primary">{kindLabel(text(it.kind))}</span>
                        <span className="flex-1 text-[13px] font-medium text-ink [overflow-wrap:anywhere]">
                          {text(it.title) || text(it.section) || text(it.file) || text(it.id)}
                        </span>
                        <small className="shrink-0 font-mono text-[10.5px] tabular-nums text-subtle">
                          {text(it.date).slice(0, 10)}
                        </small>
                      </div>
                      {text(it.content) && (
                        <div className="mt-0.5 line-clamp-2 text-[11.5px] text-ink2 [overflow-wrap:anywhere]">
                          {text(it.content).slice(0, 120)}
                        </div>
                      )}
                    </div>
                  )
                })}
              </div>
            </div>
          ))}
          {q.trim() && list.length === 0 && (
            <div className="px-4 py-10 text-center text-xs text-subtle">{t('cmd.noMatches')}</div>
          )}
        </div>

        <div className="flex items-center justify-between border-t border-border bg-side-bg/60 px-3.5 py-2 text-[11px] text-subtle">
          <span className="font-mono">{t('cmd.footerHint')}</span>
          <span className="font-mono tabular-nums">{q.trim() ? t('cmd.resultCount', { n: list.length }) : t('cmd.recent')}</span>
        </div>
      </div>
    </div>
  )
}
