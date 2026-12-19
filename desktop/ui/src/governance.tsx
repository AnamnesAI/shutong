import { useEffect, useState } from 'react'
import { apiPost, type Ontology } from './api'
import { useApi, useArm, States } from './shared'
import { intlLocale, t, useI18n, type MessageKey } from './i18n'
import { Button } from '@/components/ui/button'
import { Badge } from '@/components/ui/badge'
import { Input, Textarea } from '@/components/ui/input'
import { InlineAlert } from '@/components/ui/alert'
import { Progress } from '@/components/ui/progress'
import { SectionBlock, SegmentedTabs } from '@/components/layout/PageShell'
import { Sel } from './sel'

type SpaceRow = { id: string; name: string; sharing?: string; archived?: number }
type SpaceStat = SpaceRow & { created_at?: string; memories?: number; memories_active?: number; chunks?: number; files?: number; entities?: number; last_activity?: string }
const SHARING_KEY: Record<string, MessageKey> = {
  strict: 'gov.sharing.strict', shared: 'gov.sharing.shared', observed: 'gov.sharing.observed',
}

function parseOntologyJson(raw: string): unknown {
  try { return JSON.parse(raw) }
  catch (e) {
    const m = e instanceof Error ? e.message : String(e)
    const pm = m.match(/position\s+(\d+)/i)
    if (pm) {
      const line = raw.slice(0, Number(pm[1])).split('\n').length
      throw new Error(t('gov.jsonErrLine', { line, msg: m }))
    }
    throw new Error(t('gov.jsonErr', { msg: m }))
  }
}

function SpacesSharing() {
  const { t } = useI18n()
  const { data, err, loading, reload } = useApi<{ spaces: SpaceStat[] }>('/api/v2/spaces/stats')
  const [arm, armIt, disarm] = useArm()
  const [msg, setMsg] = useState(''), [bad, setBad] = useState(false)
  const [name, setName] = useState(''), [renaming, setRenaming] = useState<SpaceRow | null>(null), [rnName, setRnName] = useState('')
  const [pendingMode, setPendingMode] = useState<Record<string, string>>({})
  const call = async (path: string, body: unknown, ok: string) => {
    setBad(false)
    try {
      const r = await apiPost<{ ok?: boolean; error?: string }>(path, body)
      if (r && typeof r === 'object' && 'ok' in r && (r as { ok?: boolean }).ok === false)
        throw new Error((r as { error?: string }).error || t('common.operationFailed'))
      setMsg(ok); reload()
    } catch (e) { setBad(true); setMsg(e instanceof Error ? e.message : String(e)) }
  }
  const twoStep = (key: string, act: () => void) => {
    if (arm !== key) { armIt(key); return }
    disarm(); act()
  }
  const swap = (s: SpaceStat, to: string) => twoStep(`${s.id}:${to}`, () => {
    void call('/api/v2/spaces/sharing', { space_id: s.id, sharing: to, expected_sharing: s.sharing || 'strict' },
      t('gov.sharingChanged', { name: s.name, mode: SHARING_KEY[to] ? t(SHARING_KEY[to]) : to }))
    setPendingMode(p => { const n = { ...p }; delete n[s.id]; return n })
  })
  const create = () => {
    if (!name.trim()) return
    void call('/api/spaces', { name: name.trim() }, t('gov.spaceCreated', { name: name.trim() })).then(() => setName(''))
  }
  const list = data?.spaces ?? []
  const active = list.filter(s => !s.archived), archived = list.filter(s => s.archived)
  const row = (s: SpaceStat) => {
    const cur = s.sharing || 'strict'
    const targetMode = pendingMode[s.id] ?? cur
    const empty = !(s.memories || s.chunks || s.entities)
    return (
      <div className="flex flex-wrap items-center justify-between gap-2.5 px-4 py-3 text-xs transition-colors hover:bg-card2/35" key={s.id}>
        <div className="min-w-0 space-y-1">
          <div className="flex flex-wrap items-center gap-1.5">
            <b className="text-[13px] font-semibold text-ink">{s.name}</b>
            <Badge variant="secondary">{SHARING_KEY[cur] ? t(SHARING_KEY[cur]) : cur}</Badge>
          </div>
          <div className="flex flex-wrap items-center gap-2 font-mono text-[11px] tabular-nums text-subtle">
            <span>{t('gov.spaceMemStat', { active: s.memories_active ?? 0, total: s.memories ?? 0 })}</span>
            <span>{t('gov.spaceCorpusStat', { files: s.files ?? 0, chunks: s.chunks ?? 0 })}</span>
            <span>{t('gov.spaceEntityStat', { n: s.entities ?? 0 })}</span>
            {!!s.last_activity && <span>{t('gov.spaceLastStat', { ts: String(s.last_activity).slice(0, 10) })}</span>}
          </div>
        </div>
        <div className="flex flex-wrap items-center gap-1.5">
          {renaming?.id === s.id ? (
            <span className="inline-flex items-center gap-1.5">
              <Input uiSize="sm" value={rnName} onChange={e => setRnName(e.target.value)} placeholder={t('gov.newNamePh')} className="w-36" />
              <Button size="xs" onClick={() => { if (rnName.trim()) void call('/api/v2/spaces/rename', { space_id: s.id, name: rnName.trim() }, t('gov.renamed')); setRenaming(null) }}>{t('common.save')}</Button>
              <Button size="xs" variant="ghost" onClick={() => setRenaming(null)}>{t('common.cancel')}</Button>
            </span>
          ) : (
            s.id !== 'default' && <Button size="xs" variant="outline" onClick={() => { setRenaming(s); setRnName(s.name) }}>{t('common.rename')}</Button>
          )}
          <div className="inline-flex items-center gap-1">
            <Sel
              ariaLabel={t('gov.spaceModeAria', { name: s.name })}
              value={targetMode}
              onChange={e => setPendingMode(p => ({ ...p, [s.id]: e.target.value }))}
            >
              {(Object.entries(SHARING_KEY) as [string, MessageKey][]).map(([k, key]) => <option key={k} value={k}>{t(key)}</option>)}
            </Sel>
            {targetMode !== cur && (
              <Button size="xs" variant={arm === `${s.id}:${targetMode}` ? 'destructive' : 'outline'} onClick={() => swap(s, targetMode)}>
                {arm === `${s.id}:${targetMode}` ? t('gov.confirmSwitch') : t('gov.applyMode')}
              </Button>
            )}
          </div>
          {s.id !== 'default' && (s.archived
            ? <Button size="xs" variant="outline" onClick={() => void call('/api/v2/spaces/archive', { space_id: s.id, archived: false }, t('gov.restoredSpace', { name: s.name }))}>{t('common.restore')}</Button>
            : <Button size="xs" variant={arm === `${s.id}:arch` ? 'destructive' : 'outline'} onClick={() => twoStep(`${s.id}:arch`, () =>
                void call('/api/v2/spaces/archive', { space_id: s.id, archived: true }, t('gov.archivedSpace', { name: s.name })))}>
                {arm === `${s.id}:arch` ? t('gov.confirmArchive') : t('common.archive')}
              </Button>)}
          {s.id !== 'default' && empty && (
            <Button size="xs" variant={arm === `${s.id}:del` ? 'destructive' : 'ghost'} className={arm === `${s.id}:del` ? '' : 'text-destructive'}
              onClick={() => twoStep(`${s.id}:del`, () => void call('/api/v2/spaces/delete', { space_id: s.id }, t('gov.deletedSpace', { name: s.name })))}>
              {arm === `${s.id}:del` ? t('common.confirmDelete') : t('common.delete')}
            </Button>
          )}
        </div>
      </div>
    )
  }
  return <SectionBlock
    title={t('gov.spacesTitle')}
    description={t('gov.spacesDesc')}
  >
    <div className="space-y-2 px-4 py-3 text-xs">
      <div className="flex flex-wrap items-center gap-2">
        <Input uiSize="sm" value={name} onChange={e => setName(e.target.value)} placeholder={t('gov.newSpacePh')} className="w-48" onKeyDown={e => e.key === 'Enter' && create()} />
        <Button size="sm" disabled={!name.trim()} onClick={create}>{t('gov.createSpaceBtn')}</Button>
      </div>
      {msg && <InlineAlert variant={bad ? 'error' : 'info'} className="py-1.5 text-xs">{msg}</InlineAlert>}
    </div>
    <States loading={loading} err={err} empty={!list.length}>
      {active.map(row)}
      {!!archived.length && (
        <details className="px-4 py-2.5 text-xs">
          <summary className="cursor-pointer select-none font-medium text-subtle hover:text-ink">{t('gov.archivedSummary', { n: archived.length })}</summary>
          <div className="mt-2 divide-y divide-border rounded-[6px] border border-border">{archived.map(row)}</div>
        </details>
      )}
    </States>
  </SectionBlock>
}

type StorageItem = { name: string; store: string; bytes: number; counts: { k: string; n: number }[] }
const fmtMB = (b: number) => b >= 1024 ** 3 ? (b / 1024 ** 3).toFixed(2) + ' GB'
  : b >= 1024 ** 2 ? (b / 1024 ** 2).toFixed(1) + ' MB'
  : b >= 1024 ? (b / 1024).toFixed(0) + ' KB' : b + ' B'
function StorageCard() {
  const { t } = useI18n()
  const { data, err, loading, reload } = useApi<{ items: StorageItem[]; total: number }>('/api/v2/storage')
  const items = data?.items ?? []
  const total = data?.total ?? 0
  const loc = intlLocale()
  return (
    <SectionBlock
      title={t('gov.storageTitle')}
      description={t('gov.storageDesc', { total: fmtMB(total) })}
      actions={<Button size="xs" variant="outline" onClick={reload}>{t('common.refresh')}</Button>}
    >
      <States loading={loading} err={err} empty={!items.length}>
        {items.map(it => {
          const pct = total > 0 ? (it.bytes / total) * 100 : 0
          return (
            <div key={it.name} className="space-y-1.5 px-4 py-3 text-xs hover:bg-card2/30 transition-colors">
              <div className="flex flex-wrap items-center gap-2">
                <b className="text-[13px] font-semibold text-ink">{it.name}</b>
                <span className="font-mono tabular-nums text-ink2">{fmtMB(it.bytes)}</span>
                {total > 0 && <span className="font-mono tabular-nums text-subtle">{pct.toFixed(1)}%</span>}
                {it.counts.map(c => <Badge key={c.k} variant="outline" className="font-mono tabular-nums">{c.k} {c.n.toLocaleString(loc)}</Badge>)}
              </div>
              {total > 0 && <Progress value={Math.max(1, pct)} className="h-1.5" />}
            </div>
          )
        })}
      </States>
    </SectionBlock>
  )
}

type ShadowDaily = { date: string; samples: number; overlap_mean: number; overlap_p50: number; overlap_min: number; shadow_ms_p50: number; shadow_ms_p95: number; max_build_ms: number }
type ShadowLive = { enabled?: boolean; engine?: string; queries?: number; index_ready?: boolean; built_stamp?: { chunks?: number }; shadow_mb?: number }
function ShadowReportCard() {
  const { t } = useI18n()
  const { data, err, loading, reload } = useApi<{ retired?: boolean; daily: ShadowDaily[]; live?: ShadowLive; flat?: { scan?: string; vec_mb?: number; text_mb?: number; chunks?: number } }>('/api/governance/shadow-report')
  const [arm, armIt, disarm] = useArm()
  const [msg, setMsg] = useState(''), [bad, setBad] = useState(false)
  const retired = !!data?.retired
  const engine = retired ? 'flat' : (data?.live?.engine || 'flat')
  const swap = async (to: string) => {
    if (arm !== to) { armIt(to); return }
    disarm(); setBad(false); setMsg('')
    try {
      const r = await apiPost<{ ok: boolean; engine?: string; error?: string }>('/api/retrieval/engine', { engine: to }, { keepOkFalse: true })
      if (r.ok === false) throw new Error(r.error || t('gov.switchFailed'))
      setMsg(t('gov.engineSwitched', { engine: to })); reload()
    } catch (e) { setBad(true); setMsg(e instanceof Error ? e.message : String(e)) }
  }
  return (
    <SectionBlock
      title={t('gov.shadowTitle')}
      description={retired ? t('gov.shadowDescRetired') : t('gov.shadowDescActive')}
      actions={<Badge variant="default">{t('gov.curEngineBadge', { engine })}</Badge>}
    >
      <div className="space-y-2.5 px-4 py-3 text-xs leading-relaxed text-ink2">
        {retired ? (
          <InlineAlert variant="info" className="text-xs">
            {t('gov.shadowRetiredInfo')}
          </InlineAlert>
        ) : (
          <p className="m-0">
            {t('gov.shadowMetricsLead')}
            {!data?.live?.enabled && t('gov.shadowDisabledNote')}
            {data?.live?.index_ready && t('gov.shadowReadyNote', { chunks: data.live.built_stamp?.chunks ?? '-', mb: data.live.shadow_mb ?? 0, queries: data.live.queries ?? 0 })}
            {data?.flat && t('gov.shadowFlatNote', { chunks: data.flat.chunks ?? '-', vec: data.flat.vec_mb ?? 0, text: data.flat.text_mb ?? 0, scan: data.flat.scan ?? 'f32' })}
          </p>
        )}
        {!retired && (
          <div className="flex flex-wrap items-center justify-end gap-1.5">
            {['flat', 'hnsw'].filter(x => x !== engine).map(x => (
              <Button key={x} size="sm" variant={arm === x ? 'destructive' : 'outline'} onClick={() => void swap(x)}>
                {arm === x ? t('gov.confirmEngine', { engine: x }) : t('gov.switchEngine', { engine: x })}
              </Button>
            ))}
          </div>
        )}
        {msg && <InlineAlert variant={bad ? 'error' : 'info'} className="py-1.5 text-xs">{msg}</InlineAlert>}
      </div>
      <States loading={loading} err={err} empty={!data?.daily?.length}>
        {(data?.daily ?? []).map(d => (
          <div className="px-4 py-2.5 text-xs hover:bg-card2/30 transition-colors" key={d.date}>
            <b className="font-mono text-ink">{d.date}</b>
            <div className="mt-0.5 font-mono text-[11px] text-subtle tabular-nums">
              {t('gov.shadowDailyLine', {
                samples: d.samples,
                mean: (d.overlap_mean * 100).toFixed(0),
                p50: (d.overlap_p50 * 100).toFixed(0),
                min: (d.overlap_min * 100).toFixed(0),
                sp50: d.shadow_ms_p50.toFixed(2),
                sp95: d.shadow_ms_p95.toFixed(2),
                build: d.max_build_ms.toFixed(0),
              })}
            </div>
          </div>
        ))}
      </States>
    </SectionBlock>
  )
}

type GovTab = 'spaces' | 'storage' | 'ontology' | 'merge' | 'shadow'

export function Governance() {
  const { t, isZh } = useI18n()
  const { data, err, loading, reload } = useApi<Ontology>('/api/ontology')
  const [tab, setTab] = useState<GovTab>('spaces')
  const [draft, setDraft] = useState('')
  const [msg, setMsg] = useState(''), [bad, setBad] = useState(false)
  const [busy, setBusy] = useState(false)
  const [from, setFrom] = useState(''), [to, setTo] = useState('')
  const [plan, setPlan] = useState<any>(null)
  const [applied, setApplied] = useState('')
  useEffect(() => { if (data) setDraft(JSON.stringify(data.ontology, null, 2)) }, [data])
  useEffect(() => { setPlan(null) }, [from, to])
  const run = async (action: () => Promise<void>) => {
    setBusy(true); setBad(false); setMsg('')
    try { await action() } catch (e) { setBad(true); setMsg(String(e)) } finally { setBusy(false) }
  }
  return <div className="mx-auto max-w-5xl space-y-4">
    <div className="flex flex-wrap items-center justify-between gap-2 border-b border-border pb-2.5">
      <SegmentedTabs<GovTab>
        value={tab}
        onChange={setTab}
        options={[
          ['spaces', t('gov.tab.spaces')],
          ['storage', t('gov.tab.storage')],
          ['ontology', t('gov.tab.ontology')],
          ['merge', t('gov.tab.merge')],
          ['shadow', t('gov.tab.shadow')],
        ]}
      />
    </div>
    {msg && <InlineAlert variant={bad ? 'error' : 'info'} className="py-1.5 text-xs">{msg}</InlineAlert>}
    {tab === 'spaces' && <SpacesSharing />}
    {tab === 'storage' && <StorageCard />}
    {tab === 'shadow' && <ShadowReportCard />}
    {(tab === 'ontology' || tab === 'merge') && (
      <States loading={loading} err={err} empty={!data}>
        {tab === 'ontology' && (
          <SectionBlock
            title={t('gov.ontologyTitle', { ver: data?.ontology.version ?? '' })}
            description={t('gov.ontologyDesc', { mapped: data?.relation_rows.mapped ?? 0, unmapped: data?.relation_rows.unmapped ?? 0 })}
            padded
            bodyClassName="space-y-3 text-xs"
          >
            <div className="flex flex-wrap gap-1.5">
              {Object.entries(data?.ontology.relations ?? {}).map(([k, v]) => <Badge variant="outline" key={k} title={k}>{isZh ? v.zh : k}</Badge>)}
            </div>
            <details className="rounded-[6px] border border-border bg-side-bg/60 p-3">
              <summary className="cursor-pointer font-medium text-ink">{t('gov.ontologyEdit')}</summary>
              <p className="mt-1.5 text-subtle">{t('gov.ontologyEditDesc')}</p>
              <Textarea disabled={busy} aria-label={t('gov.ontologyAria')} value={draft} onChange={e => setDraft(e.target.value)} rows={16} className="mt-2 font-mono text-[11.5px]" />
              <Button size="sm" className="mt-2.5" disabled={busy} onClick={() => run(async () => {
                await apiPost('/api/ontology', { base_version: data?.ontology.version, ontology: parseOntologyJson(draft) })
                setMsg(t('gov.ontologySaved')); reload()
              })}>{t('gov.ontologySaveBtn')}</Button>
            </details>
            {!!data?.unmapped_top.length && (
              <details className="rounded-[6px] border border-border bg-side-bg/60 p-3">
                <summary className="cursor-pointer font-medium text-ink">{t('gov.unmappedTitle', { n: data.unmapped_top.length })}</summary>
                <div className="mt-1.5 space-y-1">
                  {data.unmapped_top.map(v => <div key={v.type} className="font-mono text-ink2 tabular-nums">{t('gov.unmappedRow', { type: v.type, count: v.count })}</div>)}
                </div>
              </details>
            )}
          </SectionBlock>
        )}
        {tab === 'merge' && (
          <SectionBlock
            title={t('gov.mergeTitle')}
            description={t('gov.mergeDesc')}
            padded
            bodyClassName="space-y-3 text-xs"
          >
            <div className="flex flex-wrap items-center gap-2">
              <Input uiSize="sm" aria-label={t('gov.mergeFromAria')} placeholder={t('gov.mergeFromPh')} value={from} onChange={e => setFrom(e.target.value)} disabled={busy} className="min-w-48 flex-1" />
              <span className="text-subtle">→</span>
              <Input uiSize="sm" aria-label={t('gov.mergeToAria')} placeholder={t('gov.mergeToPh')} value={to} onChange={e => setTo(e.target.value)} disabled={busy} className="min-w-48 flex-1" />
              <Button size="sm" variant="outline" disabled={busy || !from.trim() || !to.trim() || from === to}
                onClick={() => run(async () => { setPlan(null); setPlan(await apiPost('/api/entity_merge_preview', { from, to })) })}>{t('gov.mergePreviewBtn')}</Button>
            </div>
            {plan && (
              <div className="space-y-2 rounded-[6px] border border-border bg-side-bg p-3">
                <div className="tabular-nums text-ink">{t('gov.mergePlanLine', { from: plan.from, to: plan.to, kg: plan.impact.kg_relations_as_a + plan.impact.kg_relations_as_b, cooccur: plan.impact.cooccur_rows, exp: plan.expires_at })}</div>
                <Button size="sm" disabled={busy} onClick={() => run(async () => {
                  await apiPost('/api/entity_merge_apply', { plan_id: plan.plan_id }); setApplied(plan.plan_id); setPlan(null); setMsg(t('gov.mergeSuccess'))
                })}>{t('gov.mergeConfirmBtn')}</Button>
              </div>
            )}
            <div className="flex flex-wrap items-center gap-2 border-t border-border pt-3">
              <Input uiSize="sm" aria-label={t('gov.mergeRestoreAria')} placeholder={t('gov.mergeRestorePh')} value={applied} onChange={e => setApplied(e.target.value)} className="min-w-48 flex-1" />
              <Button size="sm" variant="outline" disabled={busy || !applied}
                onClick={() => run(async () => { await apiPost('/api/entity_merge_restore', { plan_id: applied }); setMsg(t('gov.mergeRestored')); setApplied('') })}>{t('gov.mergeRestoreBtn')}</Button>
            </div>
          </SectionBlock>
        )}
      </States>
    )}
  </div>
}
