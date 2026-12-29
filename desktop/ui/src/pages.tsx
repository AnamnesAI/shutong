import { useEffect, useMemo, useState } from 'react'
import { Archive, Check, ChevronDown, ChevronLeft, ChevronRight, Clock, FileText, GitBranch, History, Pencil, RotateCcw, Search, ThumbsDown, ThumbsUp, X } from 'lucide-react'
import { apiGet, apiPost } from './api'
import { Clamp, States, useApi } from './shared'
import { ObjectLink, openObject } from './object'
import { Markdown } from './markdown'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { InlineAlert } from '@/components/ui/alert'
import { Input, Textarea } from '@/components/ui/input'
import { FlushRow, PageToolbar, SectionBlock, SplitWorkbench } from '@/components/layout/PageShell'
import { Sel } from './sel'
import { cn } from '@/lib/utils'
import { useI18n, type MessageKey } from './i18n'

interface ChainStep {
  id: string; title: string; status: string; created_at: string; is_current?: boolean; step: number
}
interface RevisionItem {
  rev_num: number; op: 'baseline' | 'edit' | 'rollback' | string
  title: string; content: string; labels: string; actor: string; reason: string; created_at: string
}
interface DiffLine {
  kind: 'same' | 'del' | 'add'; text: string
}
function computeLineDiff(oldText: string, newText: string): DiffLine[] {
  const a = oldText.split('\n')
  const b = newText.split('\n')
  if (a.length > 200 || b.length > 200) {
    return [...a.map(text => ({ kind: 'del' as const, text })), ...b.map(text => ({ kind: 'add' as const, text }))]
  }
  const m = a.length, n = b.length
  const dp: number[][] = Array.from({ length: m + 1 }, () => Array(n + 1).fill(0))
  for (let i = m - 1; i >= 0; i--) {
    for (let j = n - 1; j >= 0; j--) {
      dp[i][j] = a[i] === b[j] ? 1 + dp[i + 1][j + 1] : Math.max(dp[i + 1][j], dp[i][j + 1])
    }
  }
  const out: DiffLine[] = []
  let i = 0, j = 0
  while (i < m && j < n) {
    if (a[i] === b[j]) { out.push({ kind: 'same', text: a[i] }); i++; j++ }
    else if (dp[i + 1][j] >= dp[i][j + 1]) { out.push({ kind: 'del', text: a[i] }); i++ }
    else { out.push({ kind: 'add', text: b[j] }); j++ }
  }
  while (i < m) out.push({ kind: 'del', text: a[i++] })
  while (j < n) out.push({ kind: 'add', text: b[j++] })
  return out
}
interface EvidenceContextItem {
  file_index: number; role: string; position: 'prev' | 'next'; snippet: string
}
interface EvidenceItem {
  match_kind?: 'exact_source' | 'title_fallback' | string
  source_ref?: string
  uri?: string
  session_key?: string
  file?: string
  part_num?: number
  file_index?: number
  role?: string
  section?: string
  type?: string
  date?: string
  snippet?: string
  context?: EvidenceContextItem[]
}
interface Act { kind: string; text: string; ts: string }
interface Mem {
  id: string; title: string; content: string; type: string; importance: number
  claim_status: string; status: string; links?: number; labels?: string; owner?: string
  source_ref?: string; source_grounding?: string; scope?: string
  source_kind?: string; source_trust_rank?: number
}

function sourceKindLabelKey(kind?: string): MessageKey | null {
  switch (kind) {
    case 'human_explicit': return 'mem.sourceKindHuman'
    case 'agent_experience': return 'mem.sourceKindAgent'
    case 'tool_trace': return 'mem.sourceKindTool'
    case 'llm_inferred': return 'mem.sourceKindLlm'
    default: return null
  }
}

export function Timeline() {
  const { t } = useI18n()
  const [page, setPage] = useState(0)
  const [kindFilter, setKindFilter] = useState('all')
  const { data, err, loading } = useApi<Act[]>(`/api/activity?offset=${page * 20}&limit=20`)
  const rows = data ?? []
  const kinds = useMemo(() => {
    const seen = new Set<string>()
    for (const r of rows) if (r.kind) seen.add(r.kind)
    return ['all', ...seen]
  }, [rows])
  const shown = useMemo(
    () => (kindFilter === 'all' ? rows : rows.filter(r => r.kind === kindFilter)),
    [rows, kindFilter],
  )
  return (
    <div className="mx-auto max-w-4xl space-y-4">
      <SectionBlock
        title={t('timeline.title')}
        description={
          <div className="flex flex-wrap items-center gap-1.5 pt-0.5">
            <span>{t('timeline.desc')}</span>
            {kinds.length > 2 && (
              <div className="flex flex-wrap items-center gap-1">
                {kinds.map(k => (
                  <button
                    key={k}
                    type="button"
                    onClick={() => setKindFilter(k)}
                    className={cn(
                      'rounded-[4px] px-1.5 py-px text-[11px] transition-colors',
                      kindFilter === k
                        ? 'bg-card2 font-medium text-ink ring-1 ring-line-strong'
                        : 'text-subtle hover:bg-card2/60 hover:text-ink2',
                    )}
                  >
                    {k === 'all' ? t('common.all') : k}
                  </button>
                ))}
              </div>
            )}
          </div>
        }
        actions={
          <div className="flex items-center gap-1.5">
            <Button variant="outline" size="xs" disabled={page === 0} onClick={() => { setPage(p => p - 1); setKindFilter('all') }}>{t('common.prevPage')}</Button>
            <span className="font-mono text-[11px] text-subtle">{t('timeline.page', { n: page + 1 })}</span>
            <Button variant="outline" size="xs" disabled={rows.length < 20} onClick={() => { setPage(p => p + 1); setKindFilter('all') }}>{t('common.nextPage')}</Button>
          </div>
        }
      >
        <States loading={loading} err={err} empty={shown.length === 0}>
          {shown.map((a, i) => {
            const dateStr = (a.ts || '').slice(0, 10) || t('timeline.unknownDate')
            const prevDate = i > 0 ? ((shown[i - 1]?.ts || '').slice(0, 10) || t('timeline.unknownDate')) : ''
            const showDate = i === 0 || dateStr !== prevDate
            return (
              <div key={i}>
                {showDate && (
                  <div className="border-b border-border bg-side-bg/60 px-4 py-1.5 font-mono text-[11px] font-semibold tracking-wider text-subtle">
                    {dateStr}
                  </div>
                )}
                <div className="flex flex-wrap items-start gap-2 px-4 py-2.5 text-xs transition-colors hover:bg-card2/40">
                  <Badge variant="outline" className="shrink-0">{a.kind}</Badge>
                  <div className="min-w-0 flex-1 text-ink2">
                    <Clamp text={a.text} n={180} />
                  </div>
                  <span className="shrink-0 font-mono text-[11px] text-subtle">{(a.ts || '').slice(11, 16) || (a.ts || '').slice(0, 16)}</span>
                </div>
              </div>
            )
          })}
        </States>
      </SectionBlock>
    </div>
  )
}

interface AsOfMem {
  id: string; title: string; content: string; created_at: string
  valid_from: string; valid_to: string; labels: string
  later: { id: string; title: string } | null
}

function AsOfTravelPanel({ onClose }: { onClose: () => void }) {
  const { t } = useI18n()
  const [at, setAt] = useState(''), [q, setQ] = useState('')
  const [rows, setRows] = useState<AsOfMem[] | null>(null), [msg, setMsg] = useState(''), [bad, setBad] = useState(false)
  const run = async () => {
    if (!at) { setBad(true); setMsg(t('mem.asofPickDate')); return }
    setBad(false); setMsg(t('mem.asofReplaying'))
    try {
      const r = await apiGet<{ at: string; count: number; memories: AsOfMem[] }>(`/api/v2/memories/asof?at=${at}${q.trim() ? `&q=${encodeURIComponent(q.trim())}` : ''}`)
      setRows(r.memories); setMsg(t('mem.asofResult', { n: r.count, at }))
    } catch (e) { setBad(true); setMsg(String(e)) }
  }
  return (
    <div className="shrink-0 space-y-2 border-b border-border bg-card/60 px-3.5 py-2.5 text-xs md:px-5">
      <div className="flex flex-wrap items-center gap-2">
        <span className="font-medium text-ink">{t('mem.asofTitle')}</span>
        <Input uiSize="sm" type="date" value={at} onChange={e => setAt(e.target.value)} aria-label={t('mem.asofDateAria')} className="w-full sm:w-36" />
        <Input uiSize="sm" value={q} onChange={e => setQ(e.target.value)} placeholder={t('mem.asofQueryPlaceholder')} className="w-full sm:w-48" />
        <Button size="sm" onClick={run}>{t('mem.asofReplayBtn')}</Button>
        {rows && <Button size="sm" variant="ghost" onClick={() => { setRows(null); setMsg(''); setBad(false) }}>{t('common.clear')}</Button>}
        <Button size="sm" variant="ghost" className="ml-auto" onClick={onClose}>{t('common.collapse')}</Button>
      </div>
      {msg && <InlineAlert variant={bad ? 'error' : 'info'} onDismiss={() => setMsg('')}>{msg}</InlineAlert>}
      {rows && (
        <div className="max-h-56 overflow-y-auto rounded-[6px] border border-border bg-background divide-y divide-border">
          {rows.length === 0
            ? <div className="p-3 text-center text-subtle">{t('mem.asofEmpty')}</div>
            : rows.map(m => (
              <div key={m.id} className="px-3 py-2">
                <div className="font-medium text-ink">{m.title}</div>
                <div className="font-mono text-[10.5px] text-subtle">
                  {t('mem.asofCreated', { ts: (m.created_at || '').slice(0, 16) })}
                  {m.valid_from ? t('mem.asofValidFrom', { d: m.valid_from.slice(0, 10) }) : ''}
                  {m.valid_to ? t('mem.asofValidTo', { d: m.valid_to.slice(0, 10) }) : ''}
                </div>
                <Clamp text={m.content} n={110} />
                {m.later && <div className="mt-0.5 text-[11px] text-warning">{t('mem.asofSupersededLater', { title: m.later.title })}</div>}
              </div>
            ))}
        </div>
      )}
    </div>
  )
}

function ArchiveRestorePanel({
  data,
  loading,
  reload,
  onClose,
}: {
  data?: { archived: number; items: { id: string; title: string; reason: string; archived_at: string }[] }
  loading: boolean
  reload: () => void
  onClose: () => void
}) {
  const { t } = useI18n()
  const [msg, setMsg] = useState(''), [bad, setBad] = useState(false)
  const restore = async (id: string) => {
    setBad(false); setMsg('')
    try {
      const r = await apiPost<{ ok?: boolean; error?: string; title?: string }>('/api/v2/memories/restore', { id })
      if (r.error) { setBad(true); setMsg(r.error) }
      else { setMsg(t('mem.archiveRestored', { title: r.title ?? id })); reload() }
    } catch (e) { setBad(true); setMsg(String(e)) }
  }
  return (
    <div className="shrink-0 space-y-2 border-b border-border bg-card/60 px-3.5 py-2.5 text-xs md:px-5">
      <div className="flex items-center justify-between gap-2">
        <span className="font-medium text-ink">{t('mem.archiveTitle', { n: data?.archived ?? 0 })}</span>
        <Button size="sm" variant="ghost" onClick={onClose}>{t('common.collapse')}</Button>
      </div>
      {msg && <InlineAlert variant={bad ? 'error' : 'success'} onDismiss={() => setMsg('')}>{msg}</InlineAlert>}
      {loading && <p className="text-subtle">{t('common.loading')}</p>}
      <div className="max-h-48 overflow-y-auto rounded-[6px] border border-border bg-background divide-y divide-border">
        {(data?.items || []).map(it => (
          <div key={it.id} className="flex items-center justify-between gap-2 px-3 py-1.5">
            <div className="min-w-0 flex-1">
              <div className="truncate font-medium text-ink">{it.title || it.id}</div>
              <div className="font-mono text-[10.5px] text-subtle">{it.reason} · {String(it.archived_at).slice(0, 10)}</div>
            </div>
            <Button size="xs" variant="outline" onClick={() => restore(it.id)}>{t('common.restore')}</Button>
          </div>
        ))}
      </div>
    </div>
  )
}

// 评审修复：claim_status 空串/未知值不得渲染空 chip——已知态仅 asserted/superseded/corroborated；compact 列表行隐藏未标注噪音
function ClaimBadge({ cs, compact = false }: { cs: string; compact?: boolean }) {
  const { t } = useI18n()
  if (cs === 'asserted') return <Badge variant="success">asserted</Badge>
  if (cs === 'corroborated') return <Badge variant="default">{t('mem.claimCorroborated')}</Badge>
  if (cs === 'superseded') return <Badge variant="outline" className="line-through">superseded</Badge>
  if (compact) return null
  return <Badge variant="outline">{t('mem.claimUnmarked')}</Badge>
}

export function Memories() {
  const { t } = useI18n()
  const space = localStorage.getItem('shutong_space')
  const { data, err, loading, reload } = useApi<Mem[]>(space && space !== 'default' ? `/api/memories?space=${encodeURIComponent(space)}` : '/api/memories')
  const labelsMeta = useApi<{ labels: { label: string; count: number }[] }>('/api/v2/labels')
  const archiveApi = useApi<{ archived: number; items: { id: string; title: string; reason: string; archived_at: string }[] }>('/api/v2/memories/archive')

  const [labelFilter, setLabelFilter] = useState('')
  const [typeFilter, setTypeFilter] = useState('all')
  const [query, setQuery] = useState('')
  const [toolPanel, setToolPanel] = useState<'none' | 'asof' | 'archive'>('none')
  const [selectedId, setSelectedId] = useState<string | null>(null)
  const [armClaim, setArmClaim] = useState(false), [grounding, setGrounding] = useState('')
  const [msg, setMsg] = useState(''), [bad, setBad] = useState(false)
  const [chain, setChain] = useState<ChainStep[]>([])
  const [revisions, setRevisions] = useState<RevisionItem[]>([])
  const [detailTick, setDetailTick] = useState(0)
  const [evidence, setEvidence] = useState<EvidenceItem[]>([])
  const [detailMeta, setDetailMeta] = useState<{ source_ref?: string; source_grounding?: string; scope?: string; source_trust?: string; source_kind?: string; source_trust_rank?: number }>({})
  const [showEvidence, setShowEvidence] = useState(true)
  const [showHistory, setShowHistory] = useState(true)
  const [expandedCtx, setExpandedCtx] = useState<Record<number, boolean>>({})
  const [editing, setEditing] = useState(false)
  const [editTitle, setEditTitle] = useState('')
  const [editLabels, setEditLabels] = useState('')
  const [editScope, setEditScope] = useState('')
  const [editBody, setEditBody] = useState('')
  const [editReason, setEditReason] = useState('')
  const [editBusy, setEditBusy] = useState(false)
  const [diffRev, setDiffRev] = useState<number | null>(null)
  const [armRollback, setArmRollback] = useState<number | null>(null)
  const [rbBusy, setRbBusy] = useState(false)

  const all = useMemo(() => data ?? [], [data])
  const typeCounts = useMemo(() => {
    const counts: Record<string, number> = { all: all.length }
    for (const m of all) {
      const t = m.type || 'fact'
      counts[t] = (counts[t] || 0) + 1
    }
    return counts
  }, [all])

  const shown = useMemo(() => {
    const kw = query.trim().toLowerCase()
    return all.filter(m => {
      if (labelFilter && !String(m.labels ?? '').split(',').map(x => x.trim()).includes(labelFilter)) return false
      if (typeFilter !== 'all' && (m.type || 'fact') !== typeFilter) return false
      if (kw) {
        const hay = `${m.title}\n${m.content}\n${m.id}\n${m.labels ?? ''}\n${m.scope ?? ''}`.toLowerCase()
        if (!hay.includes(kw)) return false
      }
      return true
    })
  }, [all, labelFilter, typeFilter, query])

  const sel = useMemo(() => shown.find(m => m.id === selectedId) ?? null, [shown, selectedId])

  useEffect(() => {
    if (loading) return
    if (!shown.length) {
      if (selectedId) setSelectedId(null)
      return
    }
    if (typeof window !== 'undefined' && window.innerWidth < 768) return
    if (!selectedId || !shown.some(m => m.id === selectedId)) {
      setSelectedId(shown[0].id)
    }
  }, [loading, shown, selectedId])

  useEffect(() => {
    setArmClaim(false); setGrounding(''); setMsg(''); setBad(false)
    setEditing(false); setDiffRev(null); setArmRollback(null)
    setChain([])
    setRevisions([])
    setEvidence([])
    setDetailMeta({})
    setExpandedCtx({})
  }, [selectedId])

  useEffect(() => {
    if (!selectedId) return
    let alive = true
    apiGet<{
      chain?: ChainStep[]
      revisions?: RevisionItem[]
      evidence?: EvidenceItem[]
      memory?: { source_ref?: string; source_grounding?: string; scope?: string; source_trust?: string; source_kind?: string; source_trust_rank?: number }
    }>(`/api/memory_detail?id=${encodeURIComponent(selectedId)}`)
      .then(d => {
        if (!alive) return
        if (Array.isArray(d?.chain)) setChain(d.chain)
        if (Array.isArray(d?.revisions)) setRevisions(d.revisions)
        if (Array.isArray(d?.evidence)) setEvidence(d.evidence)
        if (d?.memory) {
          setDetailMeta({
            source_ref: d.memory.source_ref ?? '',
            source_grounding: d.memory.source_grounding ?? '',
            scope: d.memory.scope ?? '',
            source_trust: d.memory.source_trust ?? '',
            source_kind: d.memory.source_kind ?? '',
            source_trust_rank: d.memory.source_trust_rank,
          })
        }
      })
      .catch(() => {})
    return () => { alive = false }
  }, [selectedId, detailTick])

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== 'ArrowDown' && e.key !== 'ArrowUp') return
      if (document.querySelector('[role="dialog"]')) return
      const tag = (e.target as HTMLElement | null)?.tagName
      if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT' || (e.target as HTMLElement | null)?.isContentEditable) return
      if (!shown.length) return
      e.preventDefault()
      const idx = selectedId ? shown.findIndex(m => m.id === selectedId) : -1
      const nextIdx = e.key === 'ArrowDown'
        ? Math.min(shown.length - 1, idx + 1)
        : Math.max(0, idx <= 0 ? 0 : idx - 1)
      const next = shown[nextIdx]
      if (next && next.id !== selectedId) setSelectedId(next.id)
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [shown, selectedId])

  const act = (path: string, body: unknown, okText = t('common.executed')) =>
    apiPost<{ ok?: boolean; error?: string; claim_status?: string }>(path, body)
      .then(r => {
        if (r.error) { setBad(true); setMsg(r.error) }
        else { setBad(false); setMsg(okText); reload(); setDetailTick(t0 => t0 + 1) }
      })
      .catch(e => { setBad(true); setMsg(String(e)) })

  const openEditor = () => {
    if (!sel) return
    if (editing) { setEditing(false); return }
    setEditTitle(sel.title ?? '')
    setEditLabels(sel.labels ?? '')
    setEditScope(detailMeta.scope || sel.scope || '')
    setEditBody(sel.content ?? '')
    setEditReason('')
    setArmClaim(false)
    setEditing(true)
  }

  const submitEdit = async () => {
    if (!sel || editBusy) return
    setEditBusy(true)
    try {
      const r = await apiPost<{ ok?: boolean; error?: string; rev_num?: number; unchanged?: boolean }>('/api/v2/memories/edit', {
        id: sel.id,
        title: editTitle,
        labels: editLabels,
        scope: editScope.trim(),
        body: editBody,
        reason: editReason.trim(),
      })
      if (r.error) { setBad(true); setMsg(r.error); return }
      setEditing(false)
      setBad(false)
      setMsg(r.unchanged ? t('mem.revUnchanged') : r.rev_num != null ? t('mem.revSaved', { v: r.rev_num }) : t('mem.revScopeUpdated'))
      reload()
      setDetailTick(t0 => t0 + 1)
    } catch (e) {
      setBad(true); setMsg(String(e))
    } finally {
      setEditBusy(false)
    }
  }

  const confirmRollback = async (targetRev: number) => {
    if (!sel || rbBusy) return
    setRbBusy(true)
    try {
      const r = await apiPost<{ ok?: boolean; error?: string; rev_num?: number; unchanged?: boolean }>('/api/v2/memories/rollback', {
        id: sel.id,
        target_rev: targetRev,
      })
      if (r.error) { setBad(true); setMsg(r.error); return }
      setArmRollback(null)
      setDiffRev(null)
      setBad(false)
      setMsg(r.unchanged ? t('mem.rbUnchanged', { v: targetRev }) : t('mem.rbDone', { v: targetRev, nv: r.rev_num ?? '' }))
      reload()
      setDetailTick(t0 => t0 + 1)
    } catch (e) {
      setBad(true); setMsg(String(e))
    } finally {
      setRbBusy(false)
    }
  }

  const typeKeys = useMemo(() => ['all', ...Object.keys(typeCounts).filter(k => k !== 'all')], [typeCounts])
  const archivedCount = archiveApi.data?.archived ?? 0
  const activeScope = detailMeta.scope ?? sel?.scope ?? ''
  const provenanceGrounding = detailMeta.source_grounding || sel?.source_grounding || ''
  const provenanceRef = detailMeta.source_ref || sel?.source_ref || ''
  const hasProvenance = evidence.length > 0 || !!provenanceGrounding || !!provenanceRef

  return (
    <div className="flex min-h-0 flex-1 flex-col overflow-hidden">
      <PageToolbar className="justify-between">
        <div className="flex flex-wrap items-center gap-1.5">
          <Button
            size="sm"
            variant={toolPanel === 'asof' ? 'secondary' : 'outline'}
            className="gap-1"
            onClick={() => setToolPanel(p => (p === 'asof' ? 'none' : 'asof'))}
          >
            <Clock size={12.5} /><span>{t('mem.asofBtn')}</span>
          </Button>
          {archivedCount > 0 && (
            <Button
              size="sm"
              variant={toolPanel === 'archive' ? 'secondary' : 'outline'}
              className="gap-1"
              onClick={() => setToolPanel(p => (p === 'archive' ? 'none' : 'archive'))}
            >
              <Archive size={12.5} /><span>{t('mem.archiveBtn', { n: archivedCount })}</span>
            </Button>
          )}
        </div>
        <span className="font-mono text-[11px] text-subtle">
          {t('mem.count', { shown: shown.length, all: all.length })} <span className="hidden md:inline">{t('mem.arrowHint')}</span>
        </span>
      </PageToolbar>

      {toolPanel === 'asof' && <AsOfTravelPanel onClose={() => setToolPanel('none')} />}
      {toolPanel === 'archive' && (
        <ArchiveRestorePanel
          data={archiveApi.data ?? undefined}
          loading={archiveApi.loading}
          reload={() => { archiveApi.reload(); reload() }}
          onClose={() => setToolPanel('none')}
        />
      )}

      <SplitWorkbench
        hasSelection={!!sel}
        list={
          <>
            <div className="shrink-0 space-y-2 border-b border-border p-3 text-xs">
              <div className="flex items-center gap-1.5">
                <div className="relative min-w-0 flex-1">
                  <Search className="pointer-events-none absolute left-2.5 top-[7px] h-3.5 w-3.5 text-subtle" />
                  <Input
                    uiSize="sm"
                    className="!pl-8 !pr-6"
                    placeholder={t('mem.filterPlaceholder')}
                    value={query}
                    onChange={e => setQuery(e.target.value)}
                  />
                  {query && (
                    <button type="button" aria-label={t('common.clearFilter')} onClick={() => setQuery('')}
                      className="absolute right-1.5 top-1.5 rounded-[4px] p-0.5 text-subtle hover:bg-card2 hover:text-ink">
                      <X size={12} />
                    </button>
                  )}
                </div>
                <Sel size="sm" value={labelFilter} onChange={e => setLabelFilter(e.target.value)} className="max-w-[130px]" ariaLabel={t('mem.labelFilterAria')}>
                  <option value="">{t('mem.allLabels')}</option>
                  {(labelsMeta.data?.labels ?? []).map(l => (
                    <option key={l.label} value={l.label}>{l.label} ({l.count})</option>
                  ))}
                </Sel>
              </div>
              <div className="flex flex-wrap items-center gap-1">
                {typeKeys.map(k => (
                  <button
                    key={k}
                    type="button"
                    onClick={() => setTypeFilter(k)}
                    className={cn(
                      'inline-flex items-center gap-1 rounded-[4px] px-1.5 py-0.5 text-[11px] transition-colors',
                      typeFilter === k
                        ? 'bg-card2 font-medium text-ink ring-1 ring-line-strong'
                        : 'text-subtle hover:bg-card2/60 hover:text-ink2',
                    )}
                  >
                    <span>{k === 'all' ? t('common.all') : k}</span>
                    <span className="font-mono text-[10px] opacity-70">{typeCounts[k] ?? 0}</span>
                  </button>
                ))}
              </div>
            </div>
            <div className="min-h-0 flex-1 overflow-y-auto">
              <States loading={loading} err={err} empty={shown.length === 0}>
                <div className="divide-y divide-border">
                  {shown.map(m => (
                    <FlushRow key={m.id} selected={sel?.id === m.id} onSelect={() => setSelectedId(m.id)}>
                      <div className="flex items-center justify-between gap-2">
                        <span className="min-w-0 flex-1 truncate text-[13px] font-medium text-ink" title={m.title}>{m.title}</span>
                        <span className="shrink-0 font-mono text-[10.5px] text-subtle">imp {m.importance?.toFixed?.(2) ?? '—'}</span>
                      </div>
                      <p className="mt-0.5 line-clamp-1 text-[11.5px] text-ink2 [overflow-wrap:anywhere]">{m.content}</p>
                      <div className="mt-1 flex flex-wrap items-center gap-1.5 font-mono text-[10.5px] text-subtle">
                        <span className="rounded-[4px] bg-card2 px-1 py-px text-ink2">{m.type}</span>
                        <ClaimBadge cs={m.claim_status} compact />
                        {(() => {
                          const skKey = sourceKindLabelKey(m.source_kind)
                          return skKey ? (
                            <span className="rounded-sm border border-border bg-card2/70 px-1 py-px text-ink2">
                              {t(skKey)}
                            </span>
                          ) : null
                        })()}
                        {m.scope && (
                          <span className="max-w-full truncate rounded-[4px] border border-primary/30 bg-primary/5 px-1 py-px text-primary">
                            scope: {m.scope}
                          </span>
                        )}
                        {m.labels && <span className="max-w-full truncate">· {m.labels}</span>}
                      </div>
                    </FlushRow>
                  ))}
                </div>
              </States>
            </div>
          </>
        }
        emptyDetail={
          <div className="flex flex-1 flex-col items-center justify-center p-8 text-center text-subtle">
            <div className="max-w-sm rounded-[8px] border border-border bg-card/60 px-6 py-5">
              <p className="m-0 text-[13px] font-medium text-ink">{t('mem.emptyDetailTitle')}</p>
              <p className="mt-1.5 text-xs text-subtle">{t('mem.emptyDetailDesc')}</p>
            </div>
          </div>
        }
        detail={sel && (
          <div className="flex min-h-0 flex-1 flex-col overflow-hidden">
            <div className="shrink-0 border-b border-border bg-card/35 px-3.5 py-3 md:px-5">
              <div className="flex flex-wrap items-start justify-between gap-2.5">
                <div className="min-w-0 flex-1">
                  <div className="flex flex-wrap items-center gap-1.5">
                    <Button variant="ghost" size="icon-sm" className="md:hidden" onClick={() => setSelectedId(null)} aria-label={t('common.backToList')}>
                      <ChevronLeft size={16} />
                    </Button>
                    <Badge variant="secondary" className="font-mono">{sel.type}</Badge>
                    <ClaimBadge cs={sel.claim_status} />
                    {activeScope && (
                      <Badge variant="outline" className="border-primary/40 bg-primary/5 font-mono text-primary">
                        scope: {activeScope}
                      </Badge>
                    )}
                    {detailMeta.source_trust === 'restricted' && (
                      <Badge variant="warning">{t('mem.restrictedSource')}</Badge>
                    )}
                    {(() => {
                      const skKey = sourceKindLabelKey(detailMeta.source_kind || sel.source_kind)
                      return skKey ? (
                        <Badge variant="outline" className="font-mono text-[10.5px]">
                          {t(skKey)}
                        </Badge>
                      ) : null
                    })()}
                    <span className="font-mono text-[11px] text-subtle">imp {sel.importance?.toFixed?.(2) ?? '—'}</span>
                  </div>
                  <h2 className="mt-1.5 mb-0 text-[15px] font-semibold tracking-tight text-ink [overflow-wrap:anywhere]">{sel.title}</h2>
                  <div className="mt-1 flex flex-wrap items-center gap-2 font-mono text-[11px] text-subtle [overflow-wrap:anywhere]">
                    <span>{sel.id}</span>
                    {sel.owner && <span>{t('mem.author', { owner: sel.owner })}</span>}
                    {sel.labels && <span>· {sel.labels}</span>}
                  </div>
                </div>
                <div className="flex shrink-0 flex-wrap items-center gap-1.5">
                  <Button size="sm" variant={editing ? 'secondary' : 'outline'} className="gap-1"
                    onClick={openEditor}>
                    <Pencil size={12.5} /><span>{t('common.edit')}</span>
                  </Button>
                  <Button size="sm" variant={armClaim ? 'secondary' : 'outline'} className="gap-1"
                    onClick={() => setArmClaim(v => !v)}>
                    <Check size={12.5} /><span>{t('mem.assertClaim')}</span>
                  </Button>
                  <Button size="sm" variant="outline" className="gap-1"
                    onClick={() => act('/api/improve', { id: sel.id, rating: 1 }, t('mem.usefulDone'))}>
                    <ThumbsUp size={12} /><span>{t('mem.useful')}</span>
                  </Button>
                  <Button size="sm" variant="ghost" className="gap-1"
                    onClick={() => act('/api/improve', { id: sel.id, rating: -1, feedback: t('mem.uselessPayload') }, t('mem.uselessDone'))}>
                    <ThumbsDown size={12} /><span>{t('mem.useless')}</span>
                  </Button>
                  <ObjectLink uri={`mem://memory/${encodeURIComponent(sel.id)}`} label={t('common.objectDetailsShort')} />
                </div>
              </div>
              {armClaim && (
                <div className="mt-2.5 flex flex-wrap items-center gap-2 rounded-[6px] border border-border bg-card p-2 text-xs">
                  <Input
                    uiSize="sm"
                    autoFocus
                    className="min-w-0 flex-1"
                    placeholder={t('mem.groundingPlaceholder')}
                    value={grounding}
                    onChange={e => setGrounding(e.target.value)}
                    onKeyDown={e => {
                      if (e.key === 'Enter' && grounding.trim()) {
                        void act('/api/claim_review', { id: sel.id, status: 'asserted', grounding: grounding.trim() }, t('mem.assertDone'))
                        setArmClaim(false); setGrounding('')
                      }
                      if (e.key === 'Escape') { setArmClaim(false); setGrounding('') }
                    }}
                  />
                  <Button size="sm" disabled={!grounding.trim()} onClick={() => {
                    void act('/api/claim_review', { id: sel.id, status: 'asserted', grounding: grounding.trim() }, t('mem.assertDone'))
                    setArmClaim(false); setGrounding('')
                  }}>{t('mem.confirmSubmit')}</Button>
                  <Button size="sm" variant="ghost" onClick={() => { setArmClaim(false); setGrounding(''); setMsg(t('mem.assertCancelled')); setBad(false) }}>{t('common.cancel')}</Button>
                </div>
              )}
              {msg && (
                <div className="mt-2.5">
                  <InlineAlert variant={bad ? 'error' : 'success'} onDismiss={() => setMsg('')}>{msg}</InlineAlert>
                </div>
              )}
            </div>
            <div className="min-h-0 flex-1 overflow-y-auto px-4 py-4 md:px-6">
              <div className="mx-auto max-w-3xl space-y-5">
                {editing && (
                  <div className="space-y-2.5 rounded-[8px] border border-primary/40 bg-card/75 p-3.5 text-xs">
                    <div className="flex items-center justify-between gap-2">
                      <span className="font-medium text-ink">{t('mem.revTitle')}</span>
                      <span className="font-mono text-[10.5px] text-subtle">{t('mem.revHint')}</span>
                    </div>
                    <div className="grid gap-2 sm:grid-cols-3">
                      <Input uiSize="sm" placeholder={t('mem.revTitlePh')} value={editTitle} onChange={e => setEditTitle(e.target.value)} />
                      <Input uiSize="sm" placeholder={t('mem.revLabelsPh')} value={editLabels} onChange={e => setEditLabels(e.target.value)} />
                      <Input uiSize="sm" className="font-mono" placeholder={t('mem.revScopePh')} value={editScope} onChange={e => setEditScope(e.target.value)} />
                    </div>
                    <Textarea rows={6} className="font-mono text-xs leading-relaxed" placeholder={t('mem.revBodyPh')}
                      value={editBody} onChange={e => setEditBody(e.target.value)} />
                    <div className="flex flex-wrap items-center gap-2">
                      <Input uiSize="sm" className="min-w-0 flex-1" placeholder={t('mem.revReasonPh')}
                        value={editReason} onChange={e => setEditReason(e.target.value)} />
                      <Button size="sm" disabled={editBusy || !editBody.trim()} onClick={submitEdit}>
                        {editBusy ? t('common.saving') : t('mem.revSave')}
                      </Button>
                      <Button size="sm" variant="ghost" disabled={editBusy} onClick={() => setEditing(false)}>{t('common.cancel')}</Button>
                    </div>
                  </div>
                )}

                <Markdown text={sel.content} />

                {(chain.length > 1 || revisions.length > 0) && (
                  <section className="border-t border-border pt-3.5 text-xs">
                    <div className="flex items-center justify-between gap-2">
                      <button
                        type="button"
                        onClick={() => setShowHistory(v => !v)}
                        className="inline-flex items-center gap-1.5 text-left font-medium text-ink"
                      >
                        {showHistory ? <ChevronDown size={13} className="text-subtle" /> : <ChevronRight size={13} className="text-subtle" />}
                        <History size={13} className="text-primary" />
                        <span>{t('mem.historyTitle')}</span>
                        {chain.length > 1 && <span className="font-mono text-[11px] text-subtle">{t('mem.historyChainCount', { n: chain.length })}</span>}
                        {revisions.length > 0 && <span className="font-mono text-[11px] text-subtle">{t('mem.historySnapCount', { n: revisions.length })}</span>}
                      </button>
                      {chain.length > 1 && (
                        <a href={`#/lineage?focus=${encodeURIComponent(sel.id)}`} className="text-[11px] text-primary hover:underline">
                          {t('mem.viewInLineage')}
                        </a>
                      )}
                    </div>
                    {showHistory && (
                      <div className="mt-2.5 space-y-3">
                        {chain.length > 1 && (
                          <div>
                            <div className="mb-1.5 flex items-center gap-1 font-mono text-[10.5px] text-subtle">
                              <GitBranch size={11} /><span>{t('mem.supersedesChain')}</span>
                            </div>
                            <div className="flex flex-wrap items-center gap-1.5">
                              {chain.map((step, i) => (
                                <span key={step.id} className="inline-flex items-center gap-1.5">
                                  {i > 0 && <span className="text-subtle">→</span>}
                                  <button
                                    type="button"
                                    onClick={() => {
                                      if (all.some(m => m.id === step.id)) setSelectedId(step.id)
                                      else openObject(`mem://memory/${encodeURIComponent(step.id)}`)
                                    }}
                                    title={`${step.title} (${step.status})`}
                                    className={cn(
                                      'inline-flex items-center gap-1 rounded-[4px] border px-2 py-0.5 text-[11px] transition-colors',
                                      step.is_current
                                        ? 'border-primary/50 bg-primary/10 font-medium text-ink'
                                        : 'border-border bg-card2/50 text-ink2 hover:border-line-strong',
                                    )}
                                  >
                                    <span className="font-mono text-[10px] text-subtle">v{step.step}</span>
                                    <span className="max-w-[160px] truncate">{step.title}</span>
                                  </button>
                                </span>
                              ))}
                            </div>
                          </div>
                        )}
                        {revisions.length > 0 && (
                          <div className="space-y-1.5">
                            <div className="font-mono text-[10.5px] text-subtle">{t('mem.revisionsLabel')}</div>
                            <div className="divide-y divide-border overflow-hidden rounded-[6px] border border-border bg-card/50">
                              {[...revisions].reverse().map((rev, idx) => {
                                const opLabel = rev.op === 'baseline' ? t('mem.revOpBaseline') : rev.op === 'rollback' ? t('mem.revOpRollback') : t('mem.revOpEdit')
                                const isLatestSnap = idx === 0 && rev.content === sel.content && rev.title === sel.title && (rev.labels ?? '') === (sel.labels ?? '')
                                const diffOpen = diffRev === rev.rev_num
                                const armed = armRollback === rev.rev_num
                                const diffLines = diffOpen ? computeLineDiff(rev.content, sel.content) : []
                                return (
                                  <div key={rev.rev_num}>
                                    <div className="flex flex-wrap items-center justify-between gap-2 px-3 py-2">
                                      <div className="flex min-w-0 flex-wrap items-center gap-1.5 font-mono text-[10.5px] text-subtle">
                                        <span className="font-semibold text-ink">v{rev.rev_num}</span>
                                        <Badge variant={rev.op === 'rollback' ? 'warning' : rev.op === 'baseline' ? 'outline' : 'secondary'}>
                                          {opLabel}
                                        </Badge>
                                        {isLatestSnap && <Badge variant="default">{t('mem.revCurrent')}</Badge>}
                                        {rev.reason && <span className="truncate text-ink2">· {rev.reason}</span>}
                                        {rev.created_at && <span>· {rev.created_at}</span>}
                                      </div>
                                      {!isLatestSnap && (
                                        <div className="flex shrink-0 flex-wrap items-center gap-1.5">
                                          <Button size="xs" variant={diffOpen ? 'secondary' : 'ghost'}
                                            onClick={() => setDiffRev(diffOpen ? null : rev.rev_num)}>
                                            {diffOpen ? t('mem.diffHide') : t('mem.diffShow')}
                                          </Button>
                                          {!armed ? (
                                            <Button size="xs" variant="outline" className="gap-1"
                                              onClick={() => setArmRollback(rev.rev_num)}>
                                              <RotateCcw size={11} /><span>{t('mem.rollbackTo')}</span>
                                            </Button>
                                          ) : (
                                            <div className="flex items-center gap-1">
                                              <Button size="xs" variant="destructive" disabled={rbBusy}
                                                onClick={() => void confirmRollback(rev.rev_num)}>
                                                {rbBusy ? t('mem.rollbackBusy') : t('mem.rollbackConfirm')}
                                              </Button>
                                              <Button size="xs" variant="ghost" disabled={rbBusy}
                                                onClick={() => setArmRollback(null)}>{t('common.cancel')}</Button>
                                            </div>
                                          )}
                                        </div>
                                      )}
                                    </div>
                                    {diffOpen && (
                                      <div className="border-t border-border bg-background px-3 py-2 font-mono text-[11px]">
                                        {rev.title !== sel.title && (
                                          <div className="mb-1.5 text-ink2">
                                            <span className="text-subtle">{t('mem.diffTitleLabel')}</span>
                                            <span className="line-through text-destructive">{rev.title}</span>
                                            <span className="mx-1">→</span>
                                            <span className="text-success">{sel.title}</span>
                                          </div>
                                        )}
                                        <div className="max-h-48 space-y-0.5 overflow-y-auto leading-relaxed">
                                          {diffLines.map((dl, di) => (
                                            <div key={di} className={cn(
                                              'whitespace-pre-wrap break-words rounded-[3px] px-1.5 py-px',
                                              dl.kind === 'del' && 'bg-destructive/15 text-destructive',
                                              dl.kind === 'add' && 'bg-success/15 text-success',
                                              dl.kind === 'same' && 'text-subtle',
                                            )}>
                                              {dl.kind === 'del' ? `- ${dl.text}` : dl.kind === 'add' ? `+ ${dl.text}` : `  ${dl.text}`}
                                            </div>
                                          ))}
                                        </div>
                                      </div>
                                    )}
                                  </div>
                                )
                              })}
                            </div>
                          </div>
                        )}
                      </div>
                    )}
                  </section>
                )}

                {hasProvenance && (
                  <section className="border-t border-border pt-3.5 text-xs">
                    <button
                      type="button"
                      onClick={() => setShowEvidence(v => !v)}
                      className="flex w-full items-center justify-between gap-2 text-left"
                    >
                      <span className="inline-flex items-center gap-1.5 font-medium text-ink">
                        {showEvidence ? <ChevronDown size={13} className="text-subtle" /> : <ChevronRight size={13} className="text-subtle" />}
                        <FileText size={13} className="text-primary" />
                        <span>{t('mem.provenanceTitle')}</span>
                        {evidence.length > 0 && (
                          <span className="font-mono text-[11px] text-subtle">
                            · {evidence[0]?.match_kind === 'exact_source' ? t('mem.provenanceExact') : t('mem.provenanceTitleFallback')} · {evidence.length}
                          </span>
                        )}
                      </span>
                      <span className="font-mono text-[10.5px] text-subtle">
                        {showEvidence ? t('common.collapse') : t('common.expand')}
                      </span>
                    </button>
                    {showEvidence && (
                      <div className="mt-2.5 min-w-0 space-y-2.5">
                        {provenanceGrounding && (
                          <div className="min-w-0 rounded-[6px] border border-border bg-card2/45 px-3 py-2 text-[11.5px] text-ink2 [overflow-wrap:anywhere]">
                            <span className="font-medium text-ink">{t('mem.groundingLabel')}</span>
                            <span>{provenanceGrounding}</span>
                          </div>
                        )}
                        {evidence.length > 0 && (
                          <div className="min-w-0 divide-y divide-border overflow-hidden rounded-[6px] border border-border bg-card/50">
                            {evidence.map((ev, idx) => {
                              const hasTurnJump = !!(ev.session_key && ev.file && typeof ev.file_index === 'number')
                              const sessionHref = hasTurnJump
                                ? `#/sessions?key=${encodeURIComponent(ev.session_key!)}&file=${encodeURIComponent(ev.file!)}&msg=${ev.file_index}`
                                : ev.session_key
                                  ? `#/sessions?key=${encodeURIComponent(ev.session_key)}`
                                  : ''
                              const ctxOpen = !!expandedCtx[idx]
                              return (
                                <div key={`${ev.file ?? 'ev'}-${ev.file_index ?? idx}-${idx}`} className="min-w-0 px-3 py-2.5 [overflow-wrap:anywhere]">
                                  <div className="flex flex-wrap items-center justify-between gap-2">
                                    <div className="flex min-w-0 flex-wrap items-center gap-1.5 font-mono text-[10.5px] text-subtle">
                                      <Badge variant={ev.match_kind === 'exact_source' ? 'secondary' : 'outline'}>
                                        {ev.match_kind === 'exact_source' ? t('mem.exactBacktrace') : t('mem.titleMatch')}
                                      </Badge>
                                      {ev.role && <span className="uppercase text-ink2">{ev.role}</span>}
                                      {typeof ev.file_index === 'number' && <span>#{ev.file_index + 1}</span>}
                                      {ev.section && <span className="max-w-full truncate">· {ev.section}</span>}
                                      {ev.file && <span className="max-w-full truncate sm:max-w-[240px]" title={ev.file}>· {ev.file}</span>}
                                      {ev.date && <span>· {ev.date}</span>}
                                    </div>
                                    <div className="flex shrink-0 flex-wrap items-center gap-1.5">
                                      {sessionHref && (
                                        <a
                                          href={sessionHref}
                                          className="inline-flex h-6 items-center gap-0.5 rounded-[4px] border border-primary/40 bg-primary/10 px-2 text-[11px] font-medium text-primary transition-colors hover:bg-primary/15"
                                        >
                                          {hasTurnJump ? t('mem.jumpTurn', { n: ev.file_index! + 1 }) : t('mem.viewSession')}
                                        </a>
                                      )}
                                      {ev.uri && <ObjectLink uri={ev.uri} label={t('common.sourceObject')} />}
                                    </div>
                                  </div>
                                  {ev.snippet && (
                                    <p className="mt-1.5 mb-0 whitespace-pre-wrap text-[12px] leading-relaxed text-ink2 [overflow-wrap:anywhere]">
                                      {ev.snippet}
                                    </p>
                                  )}
                                  {Array.isArray(ev.context) && ev.context.length > 0 && (
                                    <div className="mt-1.5">
                                      <button
                                        type="button"
                                        onClick={() => setExpandedCtx(prev => ({ ...prev, [idx]: !ctxOpen }))}
                                        className="font-mono text-[10.5px] text-primary hover:underline"
                                      >
                                        {ctxOpen ? t('mem.ctxCollapse') : t('mem.ctxExpand', { n: ev.context.length })}
                                      </button>
                                      {ctxOpen && (
                                        <div className="mt-1.5 space-y-1 border-l-2 border-border pl-2.5">
                                          {ev.context.map((c, ci) => (
                                            <div key={`${c.position}-${c.file_index}-${ci}`} className="text-[11px] leading-snug text-subtle [overflow-wrap:anywhere]">
                                              <span className="mr-1.5 font-mono uppercase text-ink2">
                                                [{c.position === 'prev' ? t('mem.ctxPrev') : t('mem.ctxNext')} #{c.file_index + 1} · {c.role}]
                                              </span>
                                              <span>{c.snippet}</span>
                                            </div>
                                          ))}
                                        </div>
                                      )}
                                    </div>
                                  )}
                                </div>
                              )
                            })}
                          </div>
                        )}
                        {evidence.length === 0 && provenanceRef && (
                          <div className="font-mono text-[11px] text-subtle [overflow-wrap:anywhere]">
                            source_ref: {provenanceRef}
                          </div>
                        )}
                      </div>
                    )}
                  </section>
                )}
              </div>
            </div>
          </div>
        )}
      />
    </div>
  )
}
