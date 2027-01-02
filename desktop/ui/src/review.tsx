// BE/FE-REVIEW-01 / /12：统一审阅流——flags+待确认+健康建议同一 feed；
// M2-：裁决事件（矛盾/过时结晶/溯源缺口）——证据并排、推荐徽标、到期倒计时、两段式预览裁决
import { useEffect, useMemo, useRef, useState } from 'react'
import { ChevronLeft, BarChart3, ListChecks } from 'lucide-react'
import { apiPost } from './api'
import { SlideOver, useApi, States, useArm } from './shared'
import { ObjectLink } from './object'
import { InlineAlert } from '@/components/ui/alert'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Checkbox } from '@/components/ui/switch'
import { FlushRow, MetricStrip, PageToolbar, SegmentedTabs, SplitWorkbench } from '@/components/layout/PageShell'
import { Sel } from './sel'
import { cn } from '@/lib/utils'
import { t, useI18n, type MessageKey } from './i18n'

type Row = Record<string, any>
const text = (v: unknown) => String(v ?? '')

const KIND_KEYS: Record<string, MessageKey> = {
  flag: 'review.kind.flag',
  pending: 'review.kind.pending',
  health: 'review.kind.health',
  plan: 'review.kind.plan',
}
const FLAG_KEYS: Record<string, MessageKey> = {
  contradiction: 'review.flag.contradiction',
  stale: 'review.flag.stale',
  provenance: 'review.flag.provenance',
  duplicate: 'review.flag.duplicate',
  unverified: 'review.flag.unverified',
  feedback_conflict: 'review.flag.feedback_conflict',
  outdated: 'review.flag.outdated',
  entity_canon: 'review.flag.entity_canon',
}
const ACTION_KEYS: Record<string, MessageKey> = {
  keep_visible: 'review.act.keep_visible',
  archive: 'review.act.archive',
  defer: 'review.act.defer',
  suggest_invalidate: 'review.act.suggest_invalidate',
  confirm: 'review.act.confirm',
  reject: 'review.act.reject',
  view: 'review.act.view',
  apply: 'review.act.apply',
  dismiss: 'review.act.dismiss',
  keep_newer: 'review.act.keep_newer',
  keep_older: 'review.act.keep_older',
  keep_both: 'review.act.keep_both',
  archive_crystal: 'review.act.archive_crystal',
  mark_asserted: 'review.act.mark_asserted',
  mark_unverified: 'review.act.mark_unverified',
  mark_outdated: 'review.act.mark_outdated',
  no_change: 'review.act.no_change',
  reparse: 'review.act.reparse',
  merge: 'review.act.merge',
}
const ACTION_TITLE_KEYS: Record<string, MessageKey> = {
  keep_visible: 'review.tip.keep_visible',
  archive: 'review.tip.archive',
  defer: 'review.tip.defer',
  suggest_invalidate: 'review.tip.suggest_invalidate',
  confirm: 'review.tip.confirm',
  reject: 'review.tip.reject',
  apply: 'review.tip.apply',
  dismiss: 'review.tip.dismiss',
  view: 'review.tip.view',
  keep_newer: 'review.tip.keep_newer',
  keep_older: 'review.tip.keep_older',
  keep_both: 'review.tip.keep_both',
  archive_crystal: 'review.tip.archive_crystal',
  mark_asserted: 'review.tip.mark_asserted',
  mark_outdated: 'review.tip.mark_outdated',
  mark_unverified: 'review.tip.mark_unverified',
  no_change: 'review.tip.no_change',
  reparse: 'review.tip.reparse',
  merge: 'review.tip.merge',
}

const kindLabel = (k: string) => (KIND_KEYS[k] ? t(KIND_KEYS[k]) : k)
const flagLabel = (fk: string) => (FLAG_KEYS[fk] ? t(FLAG_KEYS[fk]) : fk)

const FLAG_REASON_KEYS: Record<string, MessageKey> = {
  contradiction: 'review.reason.contradiction',
  expired: 'review.reason.expired',
  unverified: 'review.reason.unverified',
  entity_canon: 'review.reason.entity_canon',
  impact: 'review.reason.impact',
}

function flagReason(r: Row): string {
  const code = text(r.reason_code)
  const fallback = text(r.reason) || text(r.detail)
  const params = (r.reason_params && typeof r.reason_params === 'object') ? (r.reason_params as Record<string, unknown>) : {}
  if (code === 'near_duplicate') {
    if (params.sim != null && params.sim !== '') {
      const simVal = typeof params.sim === 'number' ? params.sim.toFixed(2) : String(params.sim)
      return t('review.reason.near_duplicate', { sim: simVal })
    }
    return t('review.reason.near_duplicate_simple')
  }
  if (code && FLAG_REASON_KEYS[code]) {
    return t(FLAG_REASON_KEYS[code])
  }
  return fallback
}
const actionTitle = (a: string) => (ACTION_TITLE_KEYS[a] ? t(ACTION_TITLE_KEYS[a]) : a)

const KIND_BADGE: Record<string, 'default' | 'secondary' | 'outline' | 'destructive' | 'warning' | undefined> = {
  contradiction: 'destructive', stale: 'warning', provenance: 'secondary', duplicate: 'outline',
  feedback_conflict: 'warning', outdated: 'secondary',
  health: 'warning', pending: 'default',
}
const ACTION_DANGER: Record<string, { variant: 'ghost' | 'outline'; className: string } | undefined> = {
  reject: { variant: 'ghost', className: 'text-destructive hover:bg-destructive/10 hover:text-destructive' },
  dismiss: { variant: 'ghost', className: 'text-destructive hover:bg-destructive/10 hover:text-destructive' },
  archive: { variant: 'outline', className: 'border-destructive/30 text-destructive/90 hover:border-destructive/60 hover:text-destructive' },
  archive_crystal: { variant: 'outline', className: 'border-destructive/30 text-destructive/90 hover:border-destructive/60 hover:text-destructive' },
}

const daysLeft = (iso: string): number | null => {
  if (!iso) return null
  const t = Date.parse(iso)
  if (Number.isNaN(t)) return null
  return Math.max(0, Math.ceil((t - Date.now()) / 86400000))
}
const entityLinkable = (name: string) => name !== '' && !name.includes('/') && !name.includes('\\')
const actionLabel = (it: Row, a: string) =>
  text(it.flag_kind) === 'entity_canon' && a === 'no_change'
    ? t('review.act.ignore')
    : ACTION_KEYS[a] ? t(ACTION_KEYS[a]) : a

function Evidence({ it }: { it: Row }) {
  const { t } = useI18n()
  const ev = it.evidence as Row[] | undefined
  if (!Array.isArray(ev) || !ev.length) return null
  const fk = text(it.flag_kind)
  const head = FLAG_KEYS[fk] ? t(FLAG_KEYS[fk]) : t('review.evHeadDefault')
  if (it.flag_kind === 'stale') {
    const c = ev[0] || {}
    const members = (c.members as Row[] | undefined) ?? []
    return (
      <div className="rounded-[6px] border border-border bg-card p-3 text-xs">
        <div className="mb-1.5 font-medium text-ink">{t('review.evCrystal', { title: text(c.title) })}</div>
        <div className="flex flex-wrap gap-1.5">
          {members.map((m, i) => (
            <span key={text(m.id) + i} className={cn(
              'inline-flex items-center rounded-[4px] border border-border bg-side-bg px-2 py-0.5 text-[11px]',
              m.superseded ? 'text-destructive line-through' : 'text-ink2',
            )}>
              {m.superseded ? '✗ ' : '✓ '}{text(m.title).slice(0, 24)}
            </span>
          ))}
        </div>
      </div>
    )
  }
  return (
    <div className="space-y-1.5">
      <div className="text-[11px] font-medium text-subtle">
        {head}{it.flag_kind === 'contradiction' || it.flag_kind === 'duplicate' ? t('review.evSideBySide') : ''}
      </div>
      <div className="grid gap-2 sm:grid-cols-2">
        {ev.map((e, i) => (
          <div key={text(e.id) + i} className="min-w-0 rounded-[6px] border border-border bg-card p-3 text-xs">
            <div className="font-semibold text-ink">{text(e.title)}</div>
            <div className="my-0.5 font-mono text-[10.5px] text-subtle">
              {text(e.date)}{e.claim_status != null && ` · claim_status=${text(e.claim_status) || t('common.emptyParens')}`}
            </div>
            <div className="leading-relaxed text-ink2 [overflow-wrap:anywhere]">{text(e.snippet)}</div>
          </div>
        ))}
      </div>
    </div>
  )
}

function EvidenceLinks({ evidence }: { evidence: Row[] }) {
  const { t } = useI18n()
  return (
    <div className="flex flex-wrap items-center gap-1.5">
      {evidence.filter(e => text(e.id)).slice(0, 2).map((e, i) =>
        text(e.kind) === 'entity' ? (
          entityLinkable(text(e.id))
            ? <ObjectLink key={i} uri={`mem://entity/${encodeURIComponent(text(e.id))}`} />
            : <span key={i} className="text-[11px] text-subtle"
                title={t('review.evUriBlockedTitle')}>{text(e.title) || text(e.id)}</span>
        ) : (
          <ObjectLink key={i} uri={`mem://memory/${text(e.id)}`} />
        ),
      )}
    </div>
  )
}

function PlanPreview({ plan, busy, onConfirm, onCancel }: {
  plan: Row; busy: boolean; onConfirm: () => void; onCancel: () => void
}) {
  const { t } = useI18n()
  return (
    <div id="rv-preview-box" className="rounded-[8px] border border-primary/40 bg-primary/10 p-3.5 text-xs">
      <div className="font-mono text-[11px] font-medium text-primary">{t('review.planPreviewHead', { id: text(plan.plan_id).slice(0, 18) })}</div>
      <ol className="my-2 list-decimal space-y-1 pl-4 text-xs text-ink">
        {((plan.changes as string[]) ?? []).map((c, i) => <li key={i}>{c}</li>)}
      </ol>
      <div className="flex gap-1.5">
        <Button size="sm" disabled={busy} onClick={onConfirm}>{t('review.confirmApply')}</Button>
        <Button size="sm" variant="ghost" onClick={onCancel}>{t('common.cancel')}</Button>
      </div>
    </div>
  )
}

function KindBadge({ kind, variant }: { kind: string; variant: (typeof KIND_BADGE)[string] }) {
  return <Badge variant={variant}>● {kindLabel(kind)}</Badge>
}

function FlagKindBadge({ fk }: { fk: string }) {
  return <Badge variant={KIND_BADGE[fk] ?? 'outline'}>{flagLabel(fk)}</Badge>
}

function RecommendedBadge({ it }: { it: Row }) {
  return <Badge variant="default">{t('review.recPrefix', { act: actionLabel(it, text(it.recommended)) })}</Badge>
}

function ActionButtons({ it, actions, disabled, arm, onAct }: {
  it: Row; actions: string[]; disabled: boolean; arm?: string | number | null; onAct: (a: string) => void
}) {
  return (
    <div className="flex flex-wrap items-center gap-1.5">
      {actions.map(a => {
        const rec = text(it.recommended) === a
        const danger = ACTION_DANGER[a]
        const armed = arm === `${it.kind}:${it.id}:${a}` && (a === 'confirm' || a === 'reject' || a === 'archive')
        return (
          <Button
            key={a}
            size="sm"
            className={cn(armed ? undefined : rec ? undefined : danger?.className)}
            variant={armed ? 'destructive' : rec ? 'default' : (danger?.variant ?? 'outline')}
            title={actionTitle(a)}
            disabled={disabled}
            onClick={() => onAct(a)}
          >
            {armed ? t('review.armConfirm', { act: actionLabel(it, a) }) : actionLabel(it, a)}
          </Button>
        )
      })}
    </div>
  )
}

const KIND_FILTERS: [string, MessageKey][] = [
  ['all', 'common.all'], ['flag', 'review.kind.flag'], ['pending', 'review.kind.pending'], ['health', 'review.kind.health'], ['plan', 'review.kind.plan'],
]
const FLAG_PAGE_SIZE = 30
const FLAG_KIND_FILTERS: [string, MessageKey][] = [
  ['all', 'common.all'], ['duplicate', 'review.filter.dupShort'], ['contradiction', 'review.filter.contraShort'], ['unverified', 'review.flag.unverified'], ['stale', 'review.filter.staleShort'],
]

const UNVERIFIED_PAGE_SIZE = 50

type UnverifiedList = {
  total: number
  items: Row[]
  by_type: Record<string, number>
  modules: { module: string; count: number }[]
}

/**
 * T9：未验证的已归类记忆——按类型/模块筛选后整批确认。
 * 列表与计数走 /api/v2/review/unverified（by_type/modules 是不受筛选影响的全量数）；
 * 确认走 /api/v2/review/confirm_batch（两段式按钮确认，不弹系统框）。
 */
function UnverifiedBatchPanel({ onDone }: { onDone: () => void }) {
  const { t } = useI18n()
  const [type, setType] = useState('all')
  const [module, setModule] = useState('all')
  const [page, setPage] = useState(0)
  const [picked, setPicked] = useState<Record<string, boolean>>({})
  const [grounding, setGrounding] = useState('')
  const [msg, setMsg] = useState(''), [bad, setBad] = useState(false), [busy, setBusy] = useState(false)
  const [arm, armIt, disarm] = useArm()
  const list = useApi<UnverifiedList>(
    `/api/v2/review/unverified?limit=${UNVERIFIED_PAGE_SIZE}&offset=${page * UNVERIFIED_PAGE_SIZE}` +
    (type === 'all' ? '' : `&type=${encodeURIComponent(type)}`) +
    (module === 'all' ? '' : `&module=${encodeURIComponent(module)}`))
  const data = list.data
  const allTotal = Object.values(data?.by_type ?? {}).reduce((a, b) => a + Number(b || 0), 0)
  const items = data?.items ?? []
  const pickedIds = items.filter(it => picked[text(it.id)]).map(it => text(it.id))
  const pages = Math.max(1, Math.ceil((data?.total ?? 0) / UNVERIFIED_PAGE_SIZE))
  // 「已选 N 条」以本页可提交数为准：翻页/换筛选即清空选择，避免提交看不见的行
  const canSubmit = pickedIds.length > 0 && grounding.trim() !== '' && !busy
  const pickFilter = (nextType: string, nextModule: string) => {
    setType(nextType); setModule(nextModule); setPage(0); setPicked({})
  }

  const confirm = async () => {
    if (arm !== 'unverified') { armIt('unverified'); return }
    disarm()
    setBusy(true); setBad(false); setMsg('')
    try {
      const r = await apiPost<Row>('/api/v2/review/confirm_batch', { ids: pickedIds, grounding })
      const skipped = Array.isArray(r.skipped) ? r.skipped.length : 0
      setMsg(t('review.batchConfirmed', { n: r.updated, id: text(r.batch_id) }) + (skipped ? t('review.batchSkipped', { n: skipped }) : ''))
      setPicked({}); setGrounding('')
      list.reload(); onDone()
    } catch (e) {
      const m = e instanceof TypeError ? t('common.networkUnreachable') : String(e)
      setBad(true); setMsg(m)
    }
    setBusy(false)
  }

  return (
    <div className="space-y-3 text-xs">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex flex-wrap items-center gap-1">
          <button type="button" onClick={() => pickFilter('all', module)}
            className={cn('rounded-[4px] px-1.5 py-0.5 text-[11px] transition-colors', type === 'all'
              ? 'bg-card2 font-medium text-ink ring-1 ring-line-strong' : 'text-subtle hover:bg-card2/60 hover:text-ink2')}>
            {t('review.allTypes', { n: allTotal })}
          </button>
          {Object.entries(data?.by_type ?? {}).map(([k, n]) => (
            <button key={k} type="button" onClick={() => pickFilter(k, module)}
              className={cn('rounded-[4px] px-1.5 py-0.5 text-[11px] transition-colors', type === k
                ? 'bg-card2 font-medium text-ink ring-1 ring-line-strong' : 'text-subtle hover:bg-card2/60 hover:text-ink2')}>
              {k} {n}
            </button>
          ))}
        </div>
        <Sel size="sm" value={module} onChange={e => pickFilter(type, e.target.value)} ariaLabel={t('review.moduleAria')}>
          <option value="all">{t('review.allModules', { n: allTotal })}</option>
          {data?.modules.map(m => (
            <option key={m.module} value={m.module}>{m.module} {m.count}</option>
          ))}
        </Sel>
      </div>

      <div className="flex flex-wrap items-center justify-between gap-2 font-mono text-[10.5px] text-subtle">
        <Checkbox
          checked={items.length > 0 && pickedIds.length === items.length}
          disabled={busy || items.length === 0}
          onCheckedChange={checked => setPicked(Object.fromEntries(items.map(it => [text(it.id), checked])))}
          label={t('review.selectPage', { n: pickedIds.length })}
        />
        <div className="flex items-center gap-1.5">
          <span>{t('review.filteredTotal', { n: data?.total ?? 0 })}</span>
          <Button size="xs" variant="outline" disabled={page === 0 || busy}
            onClick={() => { setPage(p => Math.max(0, p - 1)); setPicked({}) }}>{t('common.prevPage')}</Button>
          <span>{page + 1}/{pages}</span>
          <Button size="xs" variant="outline"
            disabled={(page + 1) * UNVERIFIED_PAGE_SIZE >= (data?.total ?? 0) || busy}
            onClick={() => { setPage(p => p + 1); setPicked({}) }}>{t('common.nextPage')}</Button>
        </div>
      </div>

      {list.err && <InlineAlert variant="error">{t('review.unverifiedErr', { err: list.err })}</InlineAlert>}

      <div className="max-h-72 overflow-y-auto divide-y divide-border rounded-[6px] border border-border">
        {items.map(it => {
          const id = text(it.id)
          return (
            <label key={id} className="flex cursor-pointer items-center gap-2 px-3 py-2 hover:bg-card2/40">
              <Checkbox checked={!!picked[id]} disabled={busy}
                onCheckedChange={checked => setPicked(p => ({ ...p, [id]: checked }))} />
              <span className="min-w-0 flex-1 truncate text-[12.5px] text-ink" title={text(it.title)}>{text(it.title) || t('common.untitled')}</span>
              {text(it.module) && <Badge variant="outline">{text(it.module)}</Badge>}
              <Badge variant="secondary">{text(it.type)}</Badge>
              <span className="shrink-0 font-mono text-[10.5px] text-subtle">{text(it.created_at).slice(0, 10)}</span>
              {/* 按钮是可交互内容，点它不会触发外层 label 的勾选 */}
              <ObjectLink uri={`mem://memory/${id}`} />
            </label>
          )
        })}
        {!list.loading && !list.err && !items.length && (
          <div className="px-3 py-6 text-center text-subtle">{t('review.unverifiedEmpty')}</div>
        )}
      </div>

      <div className="flex flex-wrap items-center gap-2">
        <Input uiSize="sm" value={grounding} disabled={busy} maxLength={500}
          onChange={e => setGrounding(e.target.value)}
          placeholder={t('review.batchGroundingPh')} aria-label={t('review.batchGroundingAria')} className="min-w-44 flex-1" />
        <Button size="sm" variant={arm === 'unverified' ? 'destructive' : 'default'}
          disabled={!canSubmit} onClick={confirm}>
          {arm === 'unverified' ? t('review.batchArmConfirm') : t('review.batchSubmit', { n: pickedIds.length })}
        </Button>
      </div>

      {msg && <InlineAlert variant={bad ? 'error' : 'success'} onDismiss={() => setMsg('')}>{msg}</InlineAlert>}
    </div>
  )
}

type InboxEntry =
  | { key: string; kind: 'cluster'; row: Row }
  | { key: string; kind: 'flag'; flagKind: string; shim: Row; row: Row }
  | { key: string; kind: 'feed'; row: Row }

export function ReviewPage({ initialKind = 'all' }: { initialKind?: string }) {
  const { t } = useI18n()
  const healthMetrics = useApi<Row>('/api/v2/health/metrics')
  const govStats = useApi<Row>('/api/v2/stats/governance')
  const feed = useApi<{ items: Row[]; action_contract: Row }>('/api/v2/review/feed')
  const [kind, setKind] = useState(initialKind)
  const [msg, setMsg] = useState(''), [bad, setBad] = useState(false), [busy, setBusy] = useState('')
  const [arm, armIt, disarm] = useArm()
  const [preview, setPreview] = useState<{ key: string; plan: Row } | null>(null)
  const [expandedClusters, setExpandedClusters] = useState<Record<string, boolean>>({})
  const [showMetrics, setShowMetrics] = useState(false)
  const [batchOpen, setBatchOpen] = useState(false)
  const [selectedKey, setSelectedKey] = useState<string | null>(null)

  const dupClusters = useApi<{
    clusters: Row[]; cluster_count: number; clustered_flags: number; total_duplicate_flags: number
  }>('/api/v2/review/duplicate_clusters')

  const [fkind, setFkind] = useState('all')
  const [fpage, setFpage] = useState(0)
  const flags = useApi<{ items: Row[]; total: number; by_kind: Record<string, number> }>(
    `/api/flags?with_total=1&with_evidence=1&limit=${FLAG_PAGE_SIZE}&offset=${fpage * FLAG_PAGE_SIZE}` +
    (fkind === 'all' ? '' : `&kind=${encodeURIComponent(fkind)}`),
  )
  const byKind = flags.data?.by_kind ?? {}
  const flagTotal = Object.values(byKind).reduce((a, b) => a + Number(b || 0), 0)
  const flagPages = Math.max(1, Math.ceil((flags.data?.total ?? 0) / FLAG_PAGE_SIZE))
  const flagChips: [string, string, number][] = [
    ...FLAG_KIND_FILTERS.map(([k, lk]): [string, string, number] =>
      [k, t(lk), k === 'all' ? flagTotal : Number(byKind[k] ?? 0)]),
    ...Object.keys(byKind).filter(k => k && !FLAG_KIND_FILTERS.some(([x]) => x === k))
      .map(k => [k, flagLabel(k), Number(byKind[k] ?? 0)] as [string, string, number]),
  ]
  const pickFkind = (k: string) => {
    setFkind(k)
    setFpage(0)
    if (k !== 'all' && kind !== 'flag') setKind('flag')
  }

  const feedItems = useMemo(() => (feed.data?.items ?? []).filter(it => text(it.kind) !== 'flag'), [feed.data])
  const items = useMemo(
    () => (kind === 'all' ? feedItems : feedItems.filter(it => text(it.kind) === kind)),
    [kind, feedItems],
  )
  const flagRows = useMemo(() => flags.data?.items ?? [], [flags.data])
  const clusterRows = useMemo(() => dupClusters.data?.clusters ?? [], [dupClusters.data])
  const showFlags = kind === 'all' || kind === 'flag'
  const showDupClusters = showFlags && (fkind === 'all' || fkind === 'duplicate') && clusterRows.length > 0

  const inbox = useMemo<InboxEntry[]>(() => {
    const out: InboxEntry[] = []
    if (showDupClusters) {
      for (const c of clusterRows) {
        out.push({ key: `cluster:${text(c.cluster_id)}`, kind: 'cluster', row: c })
      }
    }
    if (showFlags) {
      for (const r of flagRows) {
        const fk = text(r.kind)
        out.push({ key: `flag:${text(r.id)}`, kind: 'flag', flagKind: fk, shim: { ...r, kind: 'flag', flag_kind: fk }, row: r })
      }
    }
    if (kind !== 'flag') {
      for (const it of items) {
        out.push({ key: `feed:${text(it.kind)}:${text(it.id)}`, kind: 'feed', row: it })
      }
    }
    return out
  }, [showDupClusters, clusterRows, showFlags, flagRows, kind, items])

  const selectedEntry = useMemo(() => inbox.find(e => e.key === selectedKey) ?? null, [inbox, selectedKey])

  const reloadRef = useRef(feed.reload); reloadRef.current = feed.reload
  const flagsReloadRef = useRef(flags.reload); flagsReloadRef.current = flags.reload
  const clustersReloadRef = useRef(dupClusters.reload); clustersReloadRef.current = dupClusters.reload
  useEffect(() => {
    const t = setInterval(() => {
      reloadRef.current()
      flagsReloadRef.current()
      clustersReloadRef.current()
    }, 30000)
    return () => clearInterval(t)
  }, [])

  useEffect(() => {
    if (!preview) return
    const still = items.some(it => `${it.id}:${text(preview.plan.action)}` === preview.key)
      || (flags.data?.items ?? []).some(r => `${text(r.id)}:${text(preview.plan.action)}` === preview.key)
      || (dupClusters.data?.clusters ?? []).some(c => `${text(c.cluster_id)}:${text(preview.plan.action)}` === preview.key)
    if (!still) { setPreview(null); setMsg('') }
  }, [items, flags.data, dupClusters.data, preview])

  // 桌面端自动选中首条；处理或筛选后自动推进
  const listLoading = (showFlags && flags.loading) || (kind !== 'flag' && feed.loading)
  useEffect(() => {
    if (listLoading) return
    if (!inbox.length) {
      if (selectedKey) setSelectedKey(null)
      return
    }
    if (typeof window !== 'undefined' && window.innerWidth < 768) return
    if (!selectedKey || !inbox.some(e => e.key === selectedKey)) {
      setSelectedKey(inbox[0].key)
    }
  }, [listLoading, inbox, selectedKey])

  // ↑/↓ 键盘快速切换收件箱条目
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== 'ArrowDown' && e.key !== 'ArrowUp') return
      if (document.querySelector('[role="dialog"]')) return
      const tag = (e.target as HTMLElement | null)?.tagName
      if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT' || (e.target as HTMLElement | null)?.isContentEditable) return
      if (!inbox.length) return
      e.preventDefault()
      const idx = selectedKey ? inbox.findIndex(x => x.key === selectedKey) : -1
      const nextIdx = e.key === 'ArrowDown' ? Math.min(inbox.length - 1, idx + 1) : Math.max(0, idx <= 0 ? 0 : idx - 1)
      const next = inbox[nextIdx]
      if (next && next.key !== selectedKey) { setSelectedKey(next.key); setPreview(null); setMsg('') }
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [inbox, selectedKey])

  const actCluster = async (c: Row, action: string, confirmPlanId = '') => {
    const cid = text(c.cluster_id)
    setBusy(`cluster:${cid}:${action}`); setBad(false); setMsg(''); setPreview(null)
    try {
      const r = await apiPost<Row>('/api/v2/review/duplicate_clusters/act', {
        flag_ids: c.flag_ids ?? [],
        action,
        hub_id: text(c.hub_id),
        defer_days: 7,
        confirm_plan_id: confirmPlanId,
      })
      if (r.phase === 'preview') {
        setPreview({ key: `${cid}:${action}`, plan: r })
        setMsg(t('review.clusterPreviewMsg'))
        requestAnimationFrame(() => document.getElementById('rv-preview-box')?.scrollIntoView({ behavior: 'smooth', block: 'center' }))
      } else {
        setPreview(null)
        setMsg(text(r.effect) || t('review.clusterDone'))
        feed.reload(); flagsReloadRef.current(); clustersReloadRef.current()
      }
    } catch (e) {
      const m = e instanceof TypeError ? t('common.networkUnreachable') : String(e)
      setBad(true); setPreview(null); setMsg(m)
    }
    setBusy('')
  }

  const act = async (it: Row, action: string, confirmPlanId = '') => {
    if (action === 'view') { location.hash = '#/auto'; return }
    if (action === 'confirm' || action === 'reject' || action === 'archive') {
      const key = `${it.kind}:${it.id}:${action}`
      if (arm !== key) { armIt(key); return }
      disarm()
    }
    setBusy(`${it.kind}:${it.id}:${action}`); setBad(false); setMsg(''); setPreview(null)
    try {
      const r = await apiPost<Row>('/api/v2/review/act', {
        kind: it.kind, id: it.id, action, defer_days: 7, confirm_plan_id: confirmPlanId,
      })
      if (r.phase === 'preview') {
        setPreview({ key: `${it.id}:${action}`, plan: r })
        setMsg(t('review.previewMsg'))
        requestAnimationFrame(() => document.getElementById('rv-preview-box')?.scrollIntoView({ behavior: 'smooth', block: 'center' }))
      } else {
        setPreview(null)
        setMsg(text(r.effect) || (r.action === 'accepted' ? t('review.accepted') : t('review.resolved')))
        feed.reload()
        if (text(it.kind) === 'flag') {
          flagsReloadRef.current(); clustersReloadRef.current()
        }
      }
    } catch (e) {
      const m = e instanceof TypeError ? t('common.networkUnreachable') : String(e)
      setBad(true); setPreview(null); setMsg(m)
    }
    setBusy('')
  }

  const hm = healthMetrics.data
  const gv = govStats.data

  return (
    <div className="flex min-h-0 flex-1 flex-col overflow-hidden">
      <PageToolbar className="justify-between gap-2">
        <div className="flex flex-wrap items-center gap-2">
          <SegmentedTabs
            value={kind}
            onChange={k => {
              setKind(k)
              if (k !== 'flag') setFkind('all')
              setPreview(null)
            }}
            options={KIND_FILTERS.map(([k, lk]): [string, string] => [k, t(lk)])}
            size="xs"
          />
          <div className="flex flex-wrap items-center gap-1.5 font-mono text-[11px] text-subtle">
            <span>{t('review.flagsStat')} <b className="text-ink">{flagTotal}</b></span>
            {hm && <span>{t('review.backlogStat')} <b className="text-ink">{text(hm.backlog?.total)}</b></span>}
            {gv && <span>{t('review.limitStat', { n: text(gv.daily_limit), used: text(gv.llm_budget?.used), cap: text(gv.llm_budget?.cap) })}</span>}
          </div>
        </div>
        <div className="flex flex-wrap items-center gap-1.5">
          <Button size="sm" variant="outline" className="gap-1" onClick={() => setBatchOpen(true)}>
            <ListChecks size={12.5} /><span>{t('review.batchBtn')}</span>
          </Button>
          <Button size="sm" variant={showMetrics ? 'secondary' : 'outline'} className="gap-1"
            onClick={() => setShowMetrics(v => !v)}>
            <BarChart3 size={12.5} /><span>{t('review.metricsBtn')}</span>
          </Button>
          <span className="hidden font-mono text-[10.5px] text-subtle lg:inline">{t('review.shortcutHint')}</span>
        </div>
      </PageToolbar>

      {showMetrics && (hm || gv || healthMetrics.err || govStats.err) && (
        <div className="shrink-0 space-y-2 border-b border-border bg-card/45 px-3.5 py-2.5 md:px-5">
          {healthMetrics.err && <InlineAlert variant="error">{t('review.healthErr', { err: String(healthMetrics.err) })}</InlineAlert>}
          {govStats.err && <InlineAlert variant="error">{t('review.govErr', { err: String(govStats.err) })}</InlineAlert>}
          {hm && (
            <MetricStrip
              items={[
                { label: t('review.metricTotalMem'), value: text(hm.coverage?.memories), hint: t('review.metricChunks', { n: text(hm.coverage?.chunks) }) },
                { label: t('review.metricGrowth7d'), value: text(hm.growth?.memories_7d), hint: t('review.metricGrowthDay', { n: Number(hm.growth?.growth_per_day ?? 0).toFixed(1) }) },
                { label: t('review.metricBacklog'), value: text(hm.backlog?.total), hint: t('review.metricBacklogHint', { f: text(hm.backlog?.open_flags), p: text(hm.backlog?.pending) }) },
                { label: t('review.metricEta'), value: hm.eta_days >= 0 ? t('review.metricDays', { n: hm.eta_days }) : '—', hint: t('review.metricThroughput', { n: Number(hm.throughput?.actions_per_day ?? 0).toFixed(1) }) },
                ...(gv ? [{ label: t('review.metricEstClear'), value: t('review.metricDays', { n: text(gv.days_to_clear) }), hint: t('review.metricMargin', { n: text(gv.capacity_margin) }) }] : []),
              ]}
            />
          )}
        </div>
      )}

      <SplitWorkbench
        hasSelection={!!selectedEntry}
        list={
          <>
            {showFlags && (
              <div className="shrink-0 space-y-1.5 border-b border-border p-3 text-xs">
                <div className="flex flex-wrap items-center gap-1">
                  {flagChips.map(([k, label, n]) => (
                    <button key={k} type="button" onClick={() => pickFkind(k)}
                      className={cn(
                        'inline-flex items-center gap-1 rounded-[4px] px-1.5 py-0.5 text-[11px] transition-colors',
                        fkind === k
                          ? 'bg-card2 font-medium text-ink ring-1 ring-line-strong'
                          : 'text-subtle hover:bg-card2/60 hover:text-ink2',
                      )}>
                      <span>{label}</span>
                      {n > 0 && <span className="font-mono text-[10px] opacity-70">{n}</span>}
                    </button>
                  ))}
                </div>
                <div className="flex items-center justify-between font-mono text-[10.5px] text-subtle">
                  <span>{t('review.pendingCount', { n: inbox.length })}</span>
                  <div className="flex items-center gap-1">
                    <Button size="xs" variant="outline" disabled={fpage === 0}
                      onClick={() => setFpage(p => Math.max(0, p - 1))}>{t('common.prevPage')}</Button>
                    <span>{fpage + 1}/{flagPages}</span>
                    <Button size="xs" variant="outline"
                      disabled={(fpage + 1) * FLAG_PAGE_SIZE >= (flags.data?.total ?? 0)}
                      onClick={() => setFpage(p => p + 1)}>{t('common.nextPage')}</Button>
                  </div>
                </div>
              </div>
            )}

            <div className="min-h-0 flex-1 overflow-y-auto">
              {(showFlags && flags.err) && (
                <div className="p-3"><InlineAlert variant="error">{t('review.flagsErr', { err: flags.err })}</InlineAlert></div>
              )}
              <States loading={listLoading && !inbox.length} err={kind !== 'flag' ? feed.err : ''} empty={!inbox.length && !flags.err}>
                <div className="divide-y divide-border">
                  {inbox.map(entry => {
                    const selected = selectedEntry?.key === entry.key
                    if (entry.kind === 'cluster') {
                      const c = entry.row
                      return (
                        <FlushRow key={entry.key} selected={selected} onSelect={() => { setSelectedKey(entry.key); setPreview(null); setMsg('') }}>
                          <div className="flex items-center justify-between gap-2">
                            <Badge variant="default">{t('review.clusterBadge', { n: text(c.flag_count) })}</Badge>
                            <span className="font-mono text-[10.5px] text-subtle">{t('review.clusterMems', { n: text(c.member_count) })}</span>
                          </div>
                          <div className="mt-1 truncate text-[13px] font-medium text-ink">
                            {t('review.clusterHubPrefix', { title: text(c.hub_title) || t('common.untitled') })}
                          </div>
                          <p className="mt-0.5 line-clamp-1 text-[11.5px] text-ink2">{text(c.rationale)}</p>
                        </FlushRow>
                      )
                    }
                    if (entry.kind === 'flag') {
                      const r = entry.row
                      const fk = entry.flagKind
                      return (
                        <FlushRow key={entry.key} selected={selected} onSelect={() => { setSelectedKey(entry.key); setPreview(null); setMsg('') }}>
                          <div className="flex items-center justify-between gap-1.5">
                            <div className="flex min-w-0 items-center gap-1">
                              <FlagKindBadge fk={fk} />
                              {r.overdue ? <Badge variant="destructive">{t('review.overdue')}</Badge> : null}
                            </div>
                            <span className="shrink-0 font-mono text-[10.5px] text-subtle">{text(r.created_at).slice(0, 10)}</span>
                          </div>
                          <div className="mt-1 line-clamp-1 text-[13px] font-medium text-ink">
                            {flagLabel(fk)}: {flagReason(r)}
                          </div>
                          {text(r.recommended) && (
                            <div className="mt-1 font-mono text-[10.5px] text-primary">
                              {t('review.recPrefix', { act: actionLabel(entry.shim, text(r.recommended)) })}
                            </div>
                          )}
                        </FlushRow>
                      )
                    }
                    const it = entry.row
                    const rawTitle = text(it.title)
                    const bare = it.flag_kind ? rawTitle.replace(new RegExp(`^${text(it.flag_kind)}:\\s*`), '') : rawTitle
                    const localizedDetail = text(it.reason_code) && text(it.reason_code) !== 'generic' ? flagReason(it) : text(it.detail)
                    const showTitle = bare && bare === text(it.detail) ? flagLabel(text(it.flag_kind)) || bare : bare || rawTitle
                    return (
                      <FlushRow key={entry.key} selected={selected} onSelect={() => { setSelectedKey(entry.key); setPreview(null); setMsg('') }}>
                        <div className="flex items-center justify-between gap-1.5">
                          <div className="flex min-w-0 items-center gap-1">
                            <KindBadge kind={text(it.kind)} variant={KIND_BADGE[text(it.flag_kind)] ?? KIND_BADGE[text(it.kind)] ?? 'outline'} />
                            {it.flag_kind ? <FlagKindBadge fk={text(it.flag_kind)} /> : null}
                          </div>
                          <span className="shrink-0 font-mono text-[10.5px] text-subtle">{text(it.created_at).slice(0, 10)}</span>
                        </div>
                        <div className="mt-1 line-clamp-1 text-[13px] font-medium text-ink">{showTitle}</div>
                        <p className="mt-0.5 line-clamp-1 text-[11.5px] text-ink2">{localizedDetail.slice(0, 120)}</p>
                      </FlushRow>
                    )
                  })}
                </div>
              </States>
            </div>
          </>
        }
        emptyDetail={
          <div className="flex flex-1 flex-col items-center justify-center p-8 text-center text-subtle">
            <div className="max-w-sm rounded-[8px] border border-border bg-card/60 px-6 py-5">
              <p className="m-0 text-[13px] font-medium text-ink">
                {inbox.length ? t('review.emptyDetail') : t('review.emptyDone')}
              </p>
              <p className="mt-1.5 text-xs text-subtle">{t('review.emptySub')}</p>
            </div>
          </div>
        }
        detail={selectedEntry && (() => {
          if (selectedEntry.kind === 'cluster') {
            const c = selectedEntry.row
            const cid = text(c.cluster_id)
            const members = (c.members as Row[] | undefined) ?? []
            const expanded = !!expandedClusters[cid]
            const visibleMembers = expanded ? members : members.slice(0, 6)
            const pvMatch = preview != null && preview.key === `${cid}:${text(preview.plan.action)}`
            const isBusy = busy.startsWith(`cluster:${cid}:`)
            const simText = c.sim_min != null && c.sim_max != null
              ? (Number(c.sim_min) === Number(c.sim_max)
                ? t('review.simExact', { v: Number(c.sim_min).toFixed(2) })
                : t('review.simRange', { min: Number(c.sim_min).toFixed(2), max: Number(c.sim_max).toFixed(2) }))
              : ''
            return (
              <div className="flex min-h-0 flex-1 flex-col overflow-hidden">
                <div className="shrink-0 border-b border-border bg-card/35 px-3.5 py-3 md:px-5">
                  <div className="flex flex-wrap items-center gap-1.5">
                    <Button variant="ghost" size="icon-sm" className="md:hidden" onClick={() => setSelectedKey(null)} aria-label={t('common.backToList')}>
                      <ChevronLeft size={16} />
                    </Button>
                    <Badge variant="outline">{t('review.clusterTypeBadge')}</Badge>
                    <Badge variant="default">{t('review.clusterRecKeepBoth')}</Badge>
                    <span className="font-mono text-[11px] text-subtle">
                      {text(c.flag_count)} {t('review.flagsStat')} · {t('review.clusterMems', { n: text(c.member_count) })}{simText ? ` · ${simText}` : ''}
                    </span>
                  </div>
                  <div className="mt-1.5 flex flex-wrap items-center gap-2">
                    <h2 className="m-0 text-[15px] font-semibold text-ink">{t('review.clusterHubTitle', { title: text(c.hub_title) || t('common.untitled') })}</h2>
                    <ObjectLink uri={`mem://memory/${text(c.hub_id)}`} />
                    <span className="font-mono text-[11px] text-subtle">{t('review.hubDegree', { n: text(c.hub_degree) })}</span>
                  </div>
                </div>
                <div className="min-h-0 flex-1 overflow-y-auto px-4 py-4 md:px-6">
                  <div className="mx-auto max-w-3xl space-y-3">
                    {msg && <InlineAlert variant={bad ? 'error' : 'success'} onDismiss={() => setMsg('')}>{msg}</InlineAlert>}
                    <p className="m-0 text-xs leading-relaxed text-ink2">{text(c.rationale)}</p>
                    <div className="grid gap-2 sm:grid-cols-2">
                      {visibleMembers.map(m => (
                        <div key={text(m.id)} className="rounded-[6px] border border-border bg-card px-3 py-2 text-xs">
                          <div className="flex items-center justify-between gap-1">
                            <b className="truncate text-[12.5px] text-ink">{text(m.title) || t('common.untitled')}</b>
                            <span className="shrink-0 font-mono text-[10.5px] text-subtle">
                              {t('review.memberDegree', { n: text(m.degree) })}{m.is_hub ? t('review.memberIsHub') : ''}
                            </span>
                          </div>
                          <div className="mt-0.5 flex flex-wrap items-center gap-1.5 font-mono text-[10.5px] text-subtle">
                            <span>{text(m.date)}</span>
                            <ObjectLink uri={`mem://memory/${text(m.id)}`} />
                          </div>
                          {text(m.snippet) && <div className="mt-1 line-clamp-2 text-ink2">{text(m.snippet)}</div>}
                        </div>
                      ))}
                    </div>
                    {members.length > 6 && (
                      <Button size="xs" variant="ghost"
                        onClick={() => setExpandedClusters(prev => ({ ...prev, [cid]: !expanded }))}>
                        {expanded ? t('review.collapseMembers') : t('review.expandMembers', { n: members.length })}
                      </Button>
                    )}
                    {pvMatch && (
                      <PlanPreview
                        plan={preview.plan}
                        busy={isBusy}
                        onConfirm={() => actCluster(c, text(preview.plan.action), text(preview.plan.plan_id))}
                        onCancel={() => { setPreview(null); setMsg('') }}
                      />
                    )}
                  </div>
                </div>
                <div className="flex shrink-0 flex-wrap items-center gap-2 border-t border-border bg-card/35 px-4 py-2.5 md:px-5">
                  <Button size="sm" variant="default" disabled={isBusy}
                    title={t('review.clusterKeepBothTitle')}
                    onClick={() => actCluster(c, 'keep_both')}>{t('review.clusterKeepBoth')}</Button>
                  <Button size="sm" variant="outline" className="border-destructive/30 text-destructive/90 hover:border-destructive/60 hover:text-destructive"
                    disabled={isBusy}
                    title={t('review.clusterKeepHubTitle')}
                    onClick={() => actCluster(c, 'keep_hub')}>{t('review.clusterKeepHub')}</Button>
                  <Button size="sm" variant="outline" disabled={isBusy}
                    title={t('review.clusterDeferTitle')}
                    onClick={() => actCluster(c, 'defer')}>{t('review.clusterDefer')}</Button>
                </div>
              </div>
            )
          }

          if (selectedEntry.kind === 'flag') {
            const r = selectedEntry.row
            const fk = selectedEntry.flagKind
            const shim = selectedEntry.shim
            const acts: string[] = Array.isArray(r.actions) && r.actions.length ? (r.actions as string[]) : ['keep_visible', 'archive', 'defer']
            const pvMatch = preview != null && preview.key === `${text(r.id)}:${text(preview.plan.action)}`
            const deadlineDays = ['contradiction', 'stale', 'provenance'].includes(text(shim.flag_kind)) ? daysLeft(text(shim.expires_at)) : null
            return (
              <div className="flex min-h-0 flex-1 flex-col overflow-hidden">
                <div className="shrink-0 border-b border-border bg-card/35 px-3.5 py-3 md:px-5">
                  <div className="flex flex-wrap items-center gap-1.5 text-xs">
                    <Button variant="ghost" size="icon-sm" className="md:hidden" onClick={() => setSelectedKey(null)} aria-label={t('common.backToList')}>
                      <ChevronLeft size={16} />
                    </Button>
                    <FlagKindBadge fk={fk} />
                    {shim.overdue ? <Badge variant="destructive">{t('review.overdue')}</Badge> : (text(r.recommended) && <RecommendedBadge it={shim} />)}
                    <span className="font-mono text-[11px] text-subtle">
                      {text(r.recommended) && shim.overdue && `${t('review.recPrefix', { act: actionLabel(shim, text(r.recommended)) })} · `}
                      {deadlineDays != null && t('review.daysLeft', { n: deadlineDays })}
                      {text(r.created_at) && text(r.created_at).slice(0, 10)}
                    </span>
                  </div>
                  <h2 className="mt-1.5 mb-0 text-[15px] font-semibold text-ink">{flagLabel(fk)}: {flagReason(r)}</h2>
                </div>
                <div className="min-h-0 flex-1 overflow-y-auto px-4 py-4 md:px-6">
                  <div className="mx-auto max-w-3xl space-y-3">
                    {msg && <InlineAlert variant={bad ? 'error' : 'success'} onDismiss={() => setMsg('')}>{msg}</InlineAlert>}
                    <Evidence it={shim} />
                    {Array.isArray(r.evidence) && (r.evidence as Row[]).length > 0 ? (
                      <EvidenceLinks evidence={r.evidence as Row[]} />
                    ) : ((fk !== 'stale' && fk !== 'entity_canon' &&
                        Array.isArray(r.mem_ids) && (r.mem_ids as string[]).filter(Boolean).length > 0) ? (
                      <div className="flex flex-wrap items-center gap-1.5">
                        {(r.mem_ids as string[]).filter(Boolean).map((mid, i) => (
                          <ObjectLink key={`${mid}-${i}`} uri={`mem://memory/${mid}`} />
                        ))}
                      </div>
                    ) : null)}
                    {pvMatch && (
                      <PlanPreview
                        plan={preview.plan}
                        busy={busy.startsWith(`flag:${text(r.id)}:`)}
                        onConfirm={() => act(shim, text(preview.plan.action), text(preview.plan.plan_id))}
                        onCancel={() => { setPreview(null); setMsg('') }}
                      />
                    )}
                  </div>
                </div>
                <div className="shrink-0 border-t border-border bg-card/35 px-4 py-2.5 md:px-5">
                  <ActionButtons it={shim} actions={acts} disabled={busy.startsWith(`flag:${text(r.id)}:`)}
                    arm={arm} onAct={a => act(shim, a)} />
                </div>
              </div>
            )
          }

          const it = selectedEntry.row
          const rawT = text(it.title)
          const bare = it.flag_kind ? rawT.replace(new RegExp(`^${text(it.flag_kind)}:\\s*`), '') : rawT
          const displayTitle = bare && bare === text(it.detail) ? flagLabel(text(it.flag_kind)) || bare : bare || rawT
          const pvMatch = preview != null && preview.key === `${it.id}:${text(preview.plan.action)}`
          const deadlineDays = ['contradiction', 'stale', 'provenance'].includes(text(it.flag_kind)) ? daysLeft(text(it.expires_at)) : null
          return (
            <div className="flex min-h-0 flex-1 flex-col overflow-hidden">
              <div className="shrink-0 border-b border-border bg-card/35 px-3.5 py-3 md:px-5">
                <div className="flex flex-wrap items-center gap-1.5 text-xs">
                  <Button variant="ghost" size="icon-sm" className="md:hidden" onClick={() => setSelectedKey(null)} aria-label={t('common.backToList')}>
                    <ChevronLeft size={16} />
                  </Button>
                  <KindBadge kind={text(it.kind)} variant={KIND_BADGE[text(it.flag_kind)] ?? KIND_BADGE[text(it.kind)] ?? 'outline'} />
                  {it.overdue ? <Badge variant="destructive">{t('review.overdue')}</Badge> : (it.recommended ? <RecommendedBadge it={it} /> : null)}
                  <span className="font-mono text-[11px] text-subtle">
                    {it.flag_kind && `${flagLabel(text(it.flag_kind))} · `}
                    {deadlineDays != null && t('review.daysLeft', { n: deadlineDays })}
                    {it.confidence != null && t('review.confidence', { v: Number(it.confidence).toFixed(2) })}
                    {text(it.created_at) && text(it.created_at).slice(0, 10)}
                  </span>
                </div>
                <h2 className="mt-1.5 mb-0 text-[15px] font-semibold text-ink">{displayTitle}</h2>
              </div>
              <div className="min-h-0 flex-1 overflow-y-auto px-4 py-4 md:px-6">
                <div className="mx-auto max-w-3xl space-y-3">
                  {msg && <InlineAlert variant={bad ? 'error' : 'success'} onDismiss={() => setMsg('')}>{msg}</InlineAlert>}
                  {text(it.detail) && (
                    <div className="rounded-[6px] border border-border bg-card p-3.5 text-[13px] leading-relaxed text-ink [overflow-wrap:anywhere]">
                      {text(it.detail)}
                    </div>
                  )}
                  <Evidence it={it} />
                  {Array.isArray(it.evidence) && it.evidence.length > 0 && <EvidenceLinks evidence={it.evidence as Row[]} />}
                  {pvMatch && (
                    <PlanPreview
                      plan={preview.plan}
                      busy={busy.startsWith(`${it.kind}:${it.id}:`)}
                      onConfirm={() => act(it, text(preview.plan.action), text(preview.plan.plan_id))}
                      onCancel={() => { setPreview(null); setMsg('') }}
                    />
                  )}
                  {it.uri && (
                    <div className="flex flex-wrap items-center gap-2 font-mono text-[11px] text-subtle">
                      <span className="truncate">{text(it.uri)}</span>
                      <ObjectLink uri={text(it.uri)} />
                    </div>
                  )}
                </div>
              </div>
              <div className="shrink-0 border-t border-border bg-card/35 px-4 py-2.5 md:px-5">
                <ActionButtons it={it} actions={(it.actions as string[]) ?? []} disabled={busy.startsWith(`${it.kind}:${it.id}:`)}
                  arm={arm} onAct={a => act(it, a)} />
              </div>
            </div>
          )
        })()}
      />

      {batchOpen && (
        <SlideOver title={t('review.batchSlideTitle')} width={680} onClose={() => setBatchOpen(false)}>
          <UnverifiedBatchPanel onDone={() => { govStats.reload(); flagsReloadRef.current(); reloadRef.current() }} />
        </SlideOver>
      )}
    </div>
  )
}
