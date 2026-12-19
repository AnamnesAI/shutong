import { useEffect, useMemo, useRef, useState } from 'react'
import { apiDelete, apiPost } from '../../api'
import { useApi, useArm } from '../../shared'
import { Markdown } from '../../markdown'
import { ObjectLink } from '../../object'
import { RelatedList } from '../../tree'
import { t, useI18n, type MessageKey } from '../../i18n'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Badge } from '@/components/ui/badge'
import { InlineAlert } from '@/components/ui/alert'
import { cn } from '@/lib/utils'
import { ChevronLeft, Search, X } from 'lucide-react'
import { FlushRow, PageToolbar, SegmentedTabs, SplitWorkbench } from '@/components/layout/PageShell'
import { Sel } from '../../sel'
import { chunkTypeLabel, supplementLines, text, type Row } from '../../shared/workspaceHelpers'

function searchUriOf(it: Row): string {
  if (text(it.uri)) return text(it.uri)
  if (it.kind === 'memory' || it.kind === 'crystal') return `mem://memory/${text(it.id)}`
  if (it.kind === 'chunk') return `mem://source/${text(it.file)}`
  if (it.kind === 'entity') return `mem://entity/${encodeURIComponent(text(it.id))}`
  return ''
}

type PackItem = { id?: unknown; title?: unknown; name?: unknown; a?: unknown; b?: unknown; type?: unknown; uri?: unknown; reason?: unknown }
type PackMeta = { took_ms?: number; sources?: { search?: number; graph?: number; rules?: number; skills?: number } }
type ContextPack = { must_read?: PackItem[]; related?: PackItem[]; background?: PackItem[]; meta?: PackMeta }
type ViewFilter = { types?: string[]; labels?: string[]; space?: string; kind?: string }
type SavedView = { id: string | number; name: string; filter?: ViewFilter; created_at?: string }
type SearchMode = 'search' | 'graph_search' | 'context_pack'

const MEM_TYPES = ['fact', 'decision', 'lesson', 'procedure', 'preference', 'plan', 'context']

function classifyPackInput(s: string): { query?: string; diff_text?: string; ticket?: string } {
  const val = s.trim()
  if (/^(diff --git|@@ -)/m.test(val) || (val.includes('\n') && val.length > 400)) return { diff_text: val }
  if (/^\d{4,}$/.test(val) || /^(ticket|issue|task|gh)[-_]?\d+$/i.test(val)) return { ticket: val }
  return { query: val }
}

function packMetaText(p: ContextPack): string {
  const m = p.meta
  if (!m) return ''
  const parts: string[] = []
  if (typeof m.took_ms === 'number') parts.push(`⏱ ${m.took_ms}ms`)
  const s = m.sources ?? {}
  if (s.search != null) parts.push(t('search.metaQueries', { n: s.search }))
  if (s.graph != null) parts.push(t('search.metaGraph', { n: s.graph }))
  if (s.rules != null) parts.push(t('search.metaRules', { n: s.rules }))
  if (s.skills != null) parts.push(t('search.metaSkills', { n: s.skills }))
  return parts.join(' · ')
}

type FlatPackEntry = {
  key: string
  bucketKey: 'must_read' | 'related' | 'background'
  variant: 'destructive' | 'default' | 'outline'
  title: string
  item: PackItem
}

function packItemTitle(it: PackItem): string {
  return text(it.title) || text(it.name) || (text(it.a) && text(it.b) ? `${text(it.a)} → ${text(it.b)}` : '') || text(it.id) || t('common.untitled')
}

function searchRowKey(row: Row, idx: number): string {
  return text(row.id || row.file || row.entity || `${text(row.kind)}-${idx}`)
}

export function SearchPage() {
  const { t } = useI18n()
  const [query, setQuery] = useState(''), [mode, setMode] = useState<SearchMode>('search')
  const [rows, setRows] = useState<Row[]>([]), [state, setState] = useState(''), [bad, setBad] = useState(false)
  const [timing, setTiming] = useState('')
  const [pack, setPack] = useState<ContextPack | null>(null)
  const [selKey, setSelKey] = useState<string | null>(null)
  const [packSelKey, setPackSelKey] = useState<string | null>(null)
  // T4 视图：下拉应用（kind→检索模式、types→类型过滤、pack 模式下视图名作 query 预设）、内联保存、两段式删除
  const views = useApi<SavedView[]>('/api/v2/views')
  const viewList = Array.isArray(views.data) ? views.data : []
  const [activeViewId, setActiveViewId] = useState(''), [types, setTypes] = useState<string[]>([])
  const [saveOpen, setSaveOpen] = useState(false), [saveName, setSaveName] = useState('')
  const [delArm, armDel, disarmDel] = useArm()
  const activeView = viewList.find(v => String(v.id) === activeViewId)
  const viewLabels = activeView?.filter && Array.isArray(activeView.filter.labels) ? activeView.filter.labels.map(text) : []
  const viewSpace = activeView ? text(activeView.filter?.space) : ''
  const chipTypes = [...MEM_TYPES, ...types.filter(t => !MEM_TYPES.includes(t))]
  const shown = useMemo(
    () => rows.filter(r => !types.length || types.includes(text(r.type)) || types.includes(text(r.kind))),
    [rows, types],
  )
  const shownKeys = useMemo(() => shown.map((r, i) => searchRowKey(r, i)), [shown])
  const selIdx = selKey ? shownKeys.indexOf(selKey) : -1
  const sel = selIdx >= 0 ? shown[selIdx] : null

  const packEntries = useMemo<FlatPackEntry[]>(() => {
    if (!pack) return []
    const mapBucket = (bucketKey: 'must_read' | 'related' | 'background', variant: 'destructive' | 'default' | 'outline', list?: PackItem[]) =>
      (list ?? []).map((item, i) => ({
        key: `${bucketKey}:${text(item.id) || i}`,
        bucketKey,
        variant,
        title: packItemTitle(item),
        item,
      }))
    return [
      ...mapBucket('must_read', 'destructive', pack.must_read),
      ...mapBucket('related', 'default', pack.related),
      ...mapBucket('background', 'outline', pack.background),
    ]
  }, [pack])
  const packSel = useMemo(() => packEntries.find(e => e.key === packSelKey) ?? null, [packEntries, packSelKey])

  const seqRef = useRef(0)
  const run = async (q?: string) => {
    const query0 = (q ?? query).trim()
    if (!query0) return
    setBad(false)
    const seq = ++seqRef.current
    if (mode === 'context_pack') {
      setState(t('search.analyzingPack')); setPack(null); setPackSelKey(null)
      try {
        const r = await apiPost<ContextPack>('/api/v2/context/pack', { ...classifyPackInput(query0), depth: 2 })
        if (seq !== seqRef.current) return
        setPack(r); setTiming(packMetaText(r)); setState('')
      } catch (e) { if (seq === seqRef.current) { setBad(true); setTiming(''); setState(t('search.packUnavailable', { err: e instanceof Error ? e.message : String(e) })) } }
      return
    }
    setState(t('search.searching'))
    try {
      const r = await apiPost<Row[] | { results?: Row[]; timing?: Row }>(`/api/${mode}`, { query: query0, top_n: 8, timing: mode === 'search' })
      if (seq !== seqRef.current) return
      if (Array.isArray(r)) { setRows(r); setTiming('') }
      else {
        setRows(r.results ?? [])
        const tm = r.timing
        setTiming(tm ? t('search.timing', { embed: text(tm.embed_ms), load: text(tm.load_ms), scan: text(tm.scan_ms), rerank: text(tm.rerank_ms), fuse: text(tm.fuse_ms), total: text(tm.total_ms) }) : '')
      }
      setState('')
    } catch (e) { if (seq === seqRef.current) { setBad(true); setState(String(e)) } }
  }
  const switchMode = (m: SearchMode) => { seqRef.current++; setMode(m); setRows([]); setPack(null); setTiming(''); setState(''); setSelKey(null); setPackSelKey(null) }
  const toggleType = (ty: string) => setTypes(cur => cur.includes(ty) ? cur.filter(x => x !== ty) : [...cur, ty])
  const applyView = (id: string) => {
    setActiveViewId(id); disarmDel()
    const v = viewList.find(x => String(x.id) === id)
    if (!v) return
    const f = v.filter ?? {}
    const k = text(f.kind)
    const effMode: SearchMode = k === 'search' || k === 'graph_search' || k === 'context_pack' ? k : mode
    if (effMode !== mode) switchMode(effMode)
    setTypes(Array.isArray(f.types) ? f.types.map(text).filter(Boolean) : [])
    if (effMode === 'context_pack' && text(v.name)) setQuery(text(v.name))
  }
  const saveView = async () => {
    const name = saveName.trim(); if (!name) return
    setBad(false); setState(t('search.savingView'))
    try {
      await apiPost('/api/v2/views', { name, filter: { types, labels: [], space: '', kind: mode } })
      setSaveOpen(false); setSaveName(''); setState(''); views.reload()
    } catch (e) { setBad(true); setState(t('search.saveViewErr', { err: e instanceof Error ? e.message : String(e) })) }
  }
  const deleteView = async () => {
    if (!activeView) return
    if (delArm !== 'view') { armDel('view'); return }
    disarmDel(); setBad(false); setState(t('search.deletingView'))
    try {
      await apiDelete(`/api/v2/views/${encodeURIComponent(String(activeView.id))}`)
      setActiveViewId(''); setState(''); views.reload()
    } catch (e) { setBad(true); setState(t('search.deleteViewErr', { err: e instanceof Error ? e.message : String(e) })) }
  }
  useEffect(() => {
    const pre = sessionStorage.getItem('shutong_prefill')
    if (pre) { sessionStorage.removeItem('shutong_prefill'); setQuery(pre); void run(pre) }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [])

  const isPack = mode === 'context_pack'

  // 桌面分栏态自动选中首条；结果清空时清理陈旧右侧详情
  useEffect(() => {
    if (isPack) {
      if (!packEntries.length) { if (packSelKey) setPackSelKey(null); return }
      if (typeof window !== 'undefined' && window.innerWidth < 768) return
      if (!packSelKey || !packEntries.some(e => e.key === packSelKey)) setPackSelKey(packEntries[0].key)
      return
    }
    if (!shownKeys.length) { if (selKey) setSelKey(null); return }
    if (typeof window !== 'undefined' && window.innerWidth < 768) return
    if (!selKey || !shownKeys.includes(selKey)) setSelKey(shownKeys[0])
  }, [isPack, shownKeys, selKey, packEntries, packSelKey])

  // ↑/↓ 键盘快速切换命中条目
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== 'ArrowDown' && e.key !== 'ArrowUp') return
      if (document.querySelector('[role="dialog"]')) return
      const tag = (e.target as HTMLElement | null)?.tagName
      if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT' || (e.target as HTMLElement | null)?.isContentEditable) return
      const keys = isPack ? packEntries.map(x => x.key) : shownKeys
      if (!keys.length) return
      e.preventDefault()
      const cur = isPack ? packSelKey : selKey
      const idx = cur ? keys.indexOf(cur) : -1
      const nextIdx = e.key === 'ArrowDown' ? Math.min(keys.length - 1, idx + 1) : Math.max(0, idx <= 0 ? 0 : idx - 1)
      const next = keys[nextIdx]
      if (!next || next === cur) return
      if (isPack) setPackSelKey(next)
      else setSelKey(next)
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [isPack, shownKeys, selKey, packEntries, packSelKey])

  return (
    <div className="flex min-h-0 flex-1 flex-col overflow-hidden">
      <PageToolbar className="gap-2">
        <div className="relative min-w-[180px] flex-1">
          <Search className="pointer-events-none absolute left-2.5 top-[7px] h-3.5 w-3.5 text-subtle" />
          <Input
            uiSize="sm"
            className="!pl-8 !pr-6"
            value={query}
            onChange={e => setQuery(e.target.value)}
            onKeyDown={e => e.key === 'Enter' && run()}
            placeholder={isPack ? t('search.packPlaceholder') : t('search.queryPlaceholder')}
          />
          {query && (
            <button type="button" aria-label={t('common.clearSearch')} onClick={() => setQuery('')}
              className="absolute right-1.5 top-1.5 rounded-[4px] p-0.5 text-subtle hover:bg-card2 hover:text-ink">
              <X size={12} />
            </button>
          )}
        </div>
        <SegmentedTabs<SearchMode>
          size="xs"
          value={mode}
          onChange={switchMode}
          options={[['search', t('search.mode.hybrid')], ['graph_search', t('search.mode.graph')], ['context_pack', t('search.mode.pack')]]}
        />
        <Button size="sm" className="gap-1" onClick={() => run()}>
          <Search size={12.5} /><span>{isPack ? t('search.analyzeBtn') : t('search.searchBtn')}</span>
        </Button>
        <div className="flex flex-wrap items-center gap-1.5">
          <Sel size="sm" ariaLabel={t('search.viewAria')} className="max-w-[150px]" value={activeViewId} onChange={e => applyView(e.target.value)}>
            <option value="">{t('search.defaultView')}</option>
            {viewList.map(v => <option key={String(v.id)} value={String(v.id)}>{text(v.name)}</option>)}
          </Sel>
          {activeView && (
            <Button size="sm" variant={delArm === 'view' ? 'destructive' : 'ghost'} aria-label={t('search.deleteViewAria')} onClick={deleteView}>
              {delArm === 'view' ? t('common.confirmDelete') : t('search.deleteViewBtn')}
            </Button>
          )}
          {saveOpen
            ? (
              <div className="flex items-center gap-1">
                <Input uiSize="sm" aria-label={t('search.viewNameAria')} className="w-32 sm:w-40" placeholder={t('search.viewNamePh')} value={saveName}
                  onChange={e => setSaveName(e.target.value)} onKeyDown={e => e.key === 'Enter' && saveView()} />
                <Button size="sm" disabled={!saveName.trim()} onClick={saveView}>{t('common.save')}</Button>
                <Button size="sm" variant="ghost" onClick={() => { setSaveOpen(false); setSaveName('') }}>{t('common.cancel')}</Button>
              </div>
            )
            : <Button size="sm" variant="outline" onClick={() => setSaveOpen(true)}>{t('search.saveViewBtn')}</Button>}
        </div>
      </PageToolbar>

      {state && (
        <div className="shrink-0 border-b border-border px-3.5 py-2 md:px-5">
          <InlineAlert variant={bad ? 'error' : 'info'} onDismiss={() => setState('')}>{state}</InlineAlert>
        </div>
      )}

      <SplitWorkbench
        hasSelection={isPack ? !!packSel : !!sel}
        list={
          <>
            <div className="shrink-0 space-y-1.5 border-b border-border p-3 text-xs">
              {!isPack && (
                <div className="flex flex-wrap items-center gap-1">
                  {chipTypes.map(t => {
                    const on = types.includes(t)
                    return (
                      <button key={t} type="button" aria-pressed={on} onClick={() => toggleType(t)}
                        className={cn(
                          'rounded-[4px] px-1.5 py-0.5 text-[11px] transition-colors',
                          on ? 'bg-primary/15 font-medium text-primary ring-1 ring-primary/40' : 'text-subtle hover:bg-card2/60 hover:text-ink2',
                        )}>
                        {t}
                      </button>
                    )
                  })}
                </div>
              )}
              {(viewLabels.length > 0 || viewSpace || views.err) && (
                <div className="flex flex-wrap items-center gap-1">
                  {viewLabels.length > 0 && <Badge variant="outline">{t('search.viewLabels', { labels: viewLabels.join(' / ') })}</Badge>}
                  {viewSpace && <Badge variant="outline">{t('search.viewSpace', { space: viewSpace })}</Badge>}
                  {views.err && !viewList.length && <span className="text-[11px] text-subtle">{t('search.viewsUnavailable')}</span>}
                </div>
              )}
              <div className="flex items-center justify-between gap-2 font-mono text-[10.5px] text-subtle">
                <span className="shrink-0 whitespace-nowrap">{isPack ? t('search.packCount', { n: packEntries.length }) : t('search.hitCount', { n: shown.length })}</span>
                <span className="min-w-0 truncate">{timing || (isPack ? 'Context Pack' : '↑/↓')}</span>
              </div>
            </div>
            <div className="min-h-0 flex-1 overflow-y-auto">
              {isPack ? (
                !pack ? (
                  <div className="p-6 text-center text-xs text-subtle">
                    {t('search.packEmptyPrompt')}
                  </div>
                ) : !packEntries.length ? (
                  <div className="p-6 text-center text-xs text-subtle">{t('search.packEmpty')}</div>
                ) : (
                  <div className="divide-y divide-border">
                    {packEntries.map(entry => (
                      <FlushRow key={entry.key} selected={packSel?.key === entry.key} onSelect={() => setPackSelKey(entry.key)}>
                        <div className="flex items-center justify-between gap-2">
                          <span className="truncate text-[13px] font-medium text-ink">{entry.title}</span>
                          <Badge variant={entry.variant} className="shrink-0">{t(`search.bucket.${entry.bucketKey}` as MessageKey)}</Badge>
                        </div>
                        {text(entry.item.reason) && (
                          <p className="mt-0.5 line-clamp-2 text-[11.5px] text-ink2">{text(entry.item.reason)}</p>
                        )}
                        {text(entry.item.type) && (
                          <div className="mt-1 font-mono text-[10px] text-subtle">{text(entry.item.type)}</div>
                        )}
                      </FlushRow>
                    ))}
                  </div>
                )
              ) : !shown.length ? (
                <div className="p-6 text-center text-xs text-subtle">
                  {rows.length > 0 ? t('search.emptyFiltered') : t('search.emptyPrompt')}
                </div>
              ) : (
                <div className="divide-y divide-border">
                  {shown.map((row, idx) => {
                    const key = searchRowKey(row, idx)
                    const badge = chunkTypeLabel(row)
                    const title = text(row.title || row.name || row.display || row.entity || row.file || row.action || `#${row.id}`)
                    const meta = [text(row.type || row.kind || row.tool || row.status), text(row.created_at || row.updated_at || row.ts || row.date).slice(0, 10)].filter(Boolean).join(' · ')
                    return (
                      <FlushRow key={key} selected={selKey === key} onSelect={() => setSelKey(key)}>
                        <div className="flex items-center justify-between gap-2">
                          <span className="truncate text-[13px] font-medium text-ink" title={title}>{title}</span>
                          {badge && <Badge variant="secondary" className="shrink-0">{badge}</Badge>}
                        </div>
                        <p className="mt-0.5 line-clamp-2 text-[11.5px] text-ink2">
                          {text(row.content || row.text || row.body || row.snippet || row.reason || row.details)}
                        </p>
                        {meta && <div className="mt-1 font-mono text-[10.5px] text-subtle">{meta}</div>}
                      </FlushRow>
                    )
                  })}
                </div>
              )}
            </div>
          </>
        }
        emptyDetail={
          <div className="flex flex-1 flex-col items-center justify-center p-8 text-center text-subtle">
            <div className="max-w-sm rounded-[8px] border border-border bg-card/60 px-6 py-5">
              <p className="m-0 text-[13px] font-medium text-ink">
                {t('search.emptyDetailTitle')}
              </p>
              <p className="mt-1.5 text-xs text-subtle">{t('search.emptyDetailDesc')}</p>
            </div>
          </div>
        }
        detail={isPack ? (
          packSel && (
            <div className="flex min-h-0 flex-1 flex-col overflow-hidden">
              <div className="shrink-0 border-b border-border bg-card/35 px-3.5 py-3 md:px-5">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div className="flex min-w-0 items-center gap-2">
                    <Button variant="ghost" size="icon-sm" className="md:hidden" onClick={() => setPackSelKey(null)} aria-label={t('common.backToList')}>
                      <ChevronLeft size={16} />
                    </Button>
                    <Badge variant={packSel.variant}>{t(`search.bucket.${packSel.bucketKey}` as MessageKey)}</Badge>
                    {text(packSel.item.type) && <Badge variant="secondary" className="font-mono">{text(packSel.item.type)}</Badge>}
                    <b className="truncate text-[14px] font-semibold text-ink">{packSel.title}</b>
                  </div>
                  {text(packSel.item.uri).startsWith('mem://') && <ObjectLink uri={text(packSel.item.uri)} label={t('common.openObjectDetail')} />}
                </div>
              </div>
              <div className="min-h-0 flex-1 overflow-y-auto px-4 py-4 md:px-6">
                <div className="mx-auto max-w-3xl space-y-3 text-[13px]">
                  {text(packSel.item.reason) && (
                    <div className="rounded-[6px] border border-border bg-card2/50 px-3.5 py-2.5 leading-relaxed text-ink">
                      {text(packSel.item.reason)}
                    </div>
                  )}
                  {text(packSel.item.uri) && (
                    <div className="font-mono text-[11px] text-subtle [overflow-wrap:anywhere]">
                      URI: {text(packSel.item.uri)}
                    </div>
                  )}
                </div>
              </div>
            </div>
          )
        ) : (
          sel && (
            <div className="flex min-h-0 flex-1 flex-col overflow-hidden">
              <div className="shrink-0 border-b border-border bg-card/35 px-3.5 py-3 md:px-5">
                <div className="flex flex-wrap items-start justify-between gap-2">
                  <div className="min-w-0 flex-1">
                    <div className="flex flex-wrap items-center gap-1.5">
                      <Button variant="ghost" size="icon-sm" className="md:hidden" onClick={() => setSelKey(null)} aria-label={t('common.backToList')}>
                        <ChevronLeft size={16} />
                      </Button>
                      <Badge variant="secondary">{chunkTypeLabel(sel) || text(sel.kind) || t('search.defaultResultKind')}</Badge>
                      {text(sel.type) && <Badge variant="outline" className="font-mono">{text(sel.type)}</Badge>}
                      {(text(sel.date) || text(sel.created_at)) && (
                        <span className="font-mono text-[11px] text-subtle">{(text(sel.date) || text(sel.created_at)).slice(0, 10)}</span>
                      )}
                    </div>
                    <h2 className="mt-1.5 mb-0 text-[15px] font-semibold tracking-tight text-ink">
                      {text(sel.title) || text(sel.section) || text(sel.file) || text(sel.id)}
                    </h2>
                    {supplementLines(sel).map((l, j) => (
                      <div key={j} className="mt-1 text-[11.5px] text-subtle">{l}</div>
                    ))}
                  </div>
                  {searchUriOf(sel) && <ObjectLink uri={searchUriOf(sel)} label={t('common.openObjectDetail')} />}
                </div>
              </div>
              <div className="min-h-0 flex-1 overflow-y-auto px-4 py-4 md:px-6">
                <div className="mx-auto max-w-3xl space-y-4">
                  <Markdown text={text(sel.content || sel.text || sel.body || sel.snippet || sel.reason || sel.details) || t('search.noPreviewBody')} />
                  <RelatedList items={Array.isArray(sel.related) ? sel.related as Row[] : undefined} parentFile={text(sel.file)} />
                </div>
              </div>
            </div>
          )
        )}
      />
    </div>
  )
}
