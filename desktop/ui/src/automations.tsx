// FE-RUN-01 / ：智能处理正式页——预算总览、每任务控制
// A2（队列合并）：运行历史区块已删——任务队列页（/api/queue）是唯一执行台账，
// 本页不再拉 /api/v2/automation-runs，运行态统计/停止/补跑/详情一律在队列页看
import { useState } from 'react'
import { apiGet, apiPost } from './api'
import { useApi, States } from './shared'
import { t, useI18n, type MessageKey } from './i18n'
import { Button } from '@/components/ui/button'
import { Badge } from '@/components/ui/badge'
import { Input } from '@/components/ui/input'
import { InlineAlert } from '@/components/ui/alert'
import { MetricStrip, SectionBlock } from '@/components/layout/PageShell'

type Row = Record<string, any>
const text = (v: unknown) => String(v ?? '')

type Definition = {
  id: string; kind: string; label: string; status: string; enabled: boolean
  version: number; schedule: string; timezone: string; next_run_at: string; config: Row
}

const STATUS_KEY: Record<string, MessageKey> = {
  draft: 'auto.status.draft', active: 'auto.status.active', paused: 'auto.status.paused',
}
const DEF_BADGE: Record<string, 'success' | 'secondary' | 'warning'> = {
  active: 'success', paused: 'warning', draft: 'secondary',
}

function runErr(e: unknown): string {
  const m = String(e)
  if (m.includes('HTTP 409')) return t('auto.err409')
  if (m.includes('HTTP 404')) return t('auto.err404')
  return m
}

function TaskCard({ d, onChanged }: { d: Definition; onChanged: () => void }) {
  const { t } = useI18n()
  const [msg, setMsg] = useState(''), [bad, setBad] = useState(false), [busy, setBusy] = useState(false)
  const [edit, setEdit] = useState(false), [expr, setExpr] = useState(d.schedule), [tz, setTz] = useState(d.timezone || 'Asia/Shanghai')
  const [preview, setPreview] = useState<string[] | null>(null), [budget, setBudget] = useState<Row | null>(null)
  const act = async (fn: () => Promise<unknown>, ok: string) => {
    setBusy(true); setBad(false); setMsg('')
    try { await fn(); setMsg(ok); onChanged() } catch (e) { setBad(true); setMsg(runErr(e)); setBusy(false); return }
    setBusy(false)
  }
  const pause = () => act(() => apiPost(`/api/v2/automations/${encodeURIComponent(d.id)}/pause`, { expected_version: d.version }), t('auto.pausedMsg'))
  const resume = () => act(() => apiPost(`/api/v2/automations/${encodeURIComponent(d.id)}/resume`, { expected_version: d.version }), t('auto.resumedMsg'))
  const runNow = () => act(() => apiPost(`/api/v2/automations/${encodeURIComponent(d.id)}/run`, { idempotency_key: `ui-${d.id}-${Date.now()}` }), t('auto.enqueuedMsg'))
  const confirm = () => act(() => apiPost(`/api/v2/automations/${encodeURIComponent(d.id)}/confirm`, {
    expected_version: d.version, authority_snapshot: { scope: 'local', source: 'ui-confirm' },
    schedule: { expression: d.schedule, timezone: d.timezone || 'Asia/Shanghai' },
  }), t('auto.confirmedMsg'))
  const saveSchedule = () => act(async () => {
    await apiPost(`/api/v2/automations/${encodeURIComponent(d.id)}/schedule`, { expected_version: d.version, expression: expr.trim(), timezone: tz })
    setEdit(false); setPreview(null)
  }, t('auto.scheduleUpdated'))
  const doPreview = async () => { setBad(false); try { const r = await apiGet<Row>(`/api/v2/automations/x/schedule/preview?expression=${encodeURIComponent(expr.trim())}&timezone=${encodeURIComponent(tz)}&count=3`); setPreview(r.occurrences) } catch (e) { setBad(true); setMsg(runErr(e)) } }
  const showBudget = async () => { setBad(false); try { setBudget(budget ? null : await apiGet<Row>(`/api/v2/automations/${encodeURIComponent(d.id)}/budget`)) } catch (e) { setBad(true); setMsg(runErr(e)) } }
  const statusLabel = STATUS_KEY[d.status] ? t(STATUS_KEY[d.status]) : d.status
  const schedDesc = d.schedule ? `${d.schedule} (${d.timezone})` : t('auto.unscheduled')
  return (
    <article className="px-4 py-3 text-xs transition-colors hover:bg-card2/30 space-y-2">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex flex-wrap items-center gap-1.5 min-w-0">
          <b className="text-[13px] font-semibold text-ink">{text(d.label)}</b>
          <Badge variant={DEF_BADGE[d.status] ?? 'secondary'}>{statusLabel}</Badge>
          <span className="font-mono text-[11px] text-subtle tabular-nums">· {text(d.kind)} · v{d.version}</span>
        </div>
        <div className="flex flex-wrap items-center gap-1.5">
          {d.status === 'draft' && <Button size="xs" disabled={busy} onClick={confirm}>{t('auto.confirmBtn')}</Button>}
          {d.status === 'active' && (
            <>
              <Button size="xs" disabled={busy} onClick={runNow}>{t('auto.runNowBtn')}</Button>
              <Button size="xs" variant="outline" disabled={busy} onClick={pause}>{t('auto.pauseBtn')}</Button>
            </>
          )}
          {d.status === 'paused' && <Button size="xs" disabled={busy} onClick={resume}>{t('auto.resumeBtn')}</Button>}
          <Button size="xs" variant="outline" onClick={() => { setEdit(!edit); setPreview(null) }}>{edit ? t('auto.hideSchedule') : t('auto.editSchedule')}</Button>
          <Button size="xs" variant="outline" onClick={showBudget}>{budget ? t('auto.hideBudget') : t('auto.budgetBtn')}</Button>
        </div>
      </div>
      <div className="text-ink2 [overflow-wrap:anywhere]">
        {t('auto.scheduleLine', { desc: schedDesc })}
        {d.next_run_at ? t('auto.nextRun', { ts: d.next_run_at.replace('T', ' ').slice(0, 16) }) : ''}
        {Object.keys(d.config || {}).length > 0 && ` · config: ${JSON.stringify(d.config)}`}
      </div>
      {msg && <InlineAlert variant={bad ? 'error' : 'info'} className="py-1.5 text-xs">{msg}</InlineAlert>}
      {edit && (
        <div className="space-y-2 rounded-[6px] border border-border bg-side-bg/60 p-3">
          <div className="grid grid-cols-1 gap-2 sm:grid-cols-2">
            <Input uiSize="sm" value={expr} onChange={e => setExpr(e.target.value)} placeholder={t('auto.exprPh')} />
            <Input uiSize="sm" value={tz} onChange={e => setTz(e.target.value)} placeholder={t('auto.tzPh')} />
          </div>
          <div className="flex flex-wrap items-center justify-end gap-1.5">
            <Button size="sm" variant="outline" onClick={doPreview}>{t('auto.previewNext3')}</Button>
            <Button size="sm" disabled={busy} onClick={saveSchedule}>{t('auto.saveSchedule')}</Button>
          </div>
          {preview && <div className="font-mono text-[11px] text-subtle tabular-nums">{t('auto.next3Prefix', { list: preview.join(' · ') })}</div>}
        </div>
      )}
      {budget && (
        <div className="rounded-[6px] border border-border bg-side-bg/60 px-3 py-2 text-ink2 font-mono text-[11.5px] tabular-nums">
          1h {text(budget.used?.tokens_1h)}{(budget.limits?.budget_1h_tokens ?? 0) > 0 ? `/${text(budget.limits.budget_1h_tokens)}` : ''} ·
          24h {text(budget.used?.tokens_24h)}{(budget.limits?.budget_24h_tokens ?? 0) > 0 ? `/${text(budget.limits.budget_24h_tokens)}` : ''} tokens
          {budget.would_block && <b className="text-destructive">{t('auto.wouldBlock', { reason: text(budget.would_block) })}</b>}
        </div>
      )}
    </article>
  )
}

export function AutomationsPage() {
  const { t } = useI18n()
  const defs = useApi<{ definitions: Definition[] }>('/api/v2/automations')
  const usage = useApi<Row>('/api/v2/automation-usage')
  const reloadAll = () => { defs.reload(); usage.reload() }
  const list = defs.data?.definitions ?? []
  const activeN = list.filter(d => d.status === 'active').length, pausedN = list.filter(d => d.status === 'paused').length
  const u = usage.data
  return <section className="space-y-4">
    <MetricStrip
      items={[
        { label: t('auto.metricActive'), value: activeN, tone: activeN > 0 ? 'success' : 'default' },
        { label: t('auto.metricPaused'), value: pausedN, tone: pausedN > 0 ? 'warning' : 'default' },
        { label: t('auto.metricAuto1h'), value: u ? text(u.one_hour?.automatic_tokens) : '—' },
        { label: t('auto.metricAuto24h'), value: u ? text(u.twenty_four_hours?.automatic_tokens) : '—' },
        { label: t('auto.metricInteractive24h'), value: u ? text(u.twenty_four_hours?.interactive_tokens) : '—' },
      ]}
    />
    {u?.note && <p className="m-0 px-0.5 text-[11.5px] text-subtle">{text(u.note)}</p>}
    <SectionBlock title={t('auto.defsTitle', { n: list.length })}>
      <States loading={defs.loading} err={defs.err} empty={!list.length}>
        {list.map(d => <TaskCard key={d.id} d={d} onChanged={reloadAll} />)}
      </States>
    </SectionBlock>
    <IndexMaintenance />
  </section>
}

// Index maintenance, session duplicate checkup, and resource stats (read-only checkup, lightweight PRAGMA optimize)
function IndexMaintenance() {
  const { t } = useI18n()
  const st = useApi<Row>('/api/v2/index/status')
  const [msg, setMsg] = useState(''), [checkup, setCheckup] = useState<Row | null>(null), [busy, setBusy] = useState(false)
  const s = st.data
  const mb = (b: unknown) => `${(Number(b ?? 0) / 1048576).toFixed(1)} MB`
  const optimize = async () => { setBusy(true); setMsg(t('auto.optimizing')); try { await apiPost('/api/v2/index/optimize', {}); setMsg(t('auto.optimized')); st.reload() } catch (e) { setMsg(runErr(e)) } setBusy(false) }
  const runCheckup = async () => { setBusy(true); setMsg(t('auto.checking')); try { setCheckup(await apiGet<Row>('/api/v2/index/checkup')); setMsg('') } catch (e) { setMsg(runErr(e)) } setBusy(false) }
  return (
    <div className="space-y-3">
      <SectionBlock
        title={t('auto.indexTitle')}
        actions={
          <>
            {msg && <span className="text-[11px] text-subtle" role="status">{msg}</span>}
            <Button size="sm" variant="outline" disabled={busy} onClick={optimize}>{t('auto.optimizeBtn')}</Button>
            <Button size="sm" disabled={busy} onClick={runCheckup}>{t('auto.checkupBtn')}</Button>
          </>
        }
      >
        <States loading={st.loading} err={st.err} empty={!s}>
          <div className="px-4 py-3 text-xs leading-relaxed">
            <div className="font-mono text-ink2 tabular-nums">
              {t('auto.indexStats1', {
                db: s ? mb(s.db?.kernel_bytes) : '—',
                free: s ? mb(s.db?.freelist_bytes) : '—',
                model: s?.model?.present ? mb(s.model?.bytes) : t('auto.modelMissing'),
                integrity: text(s?.integrity) || '—',
                build: text(s?.build_id).slice(0, 10),
              })}
            </div>
            <div className="mt-1 font-mono text-[11px] text-subtle tabular-nums">
              {t('auto.indexStats2', {
                chunks: text(s?.counts?.chunks),
                files: text(s?.counts?.files),
                entities: text(s?.counts?.entities),
                cooccur: text(s?.counts?.cooccur_edges),
                kg: text(s?.counts?.kg_relations),
                ledger: text(s?.counts?.ledger_files),
              })}
            </div>
          </div>
        </States>
      </SectionBlock>
      {checkup && (
        <SectionBlock title={t('auto.checkupTitle')} padded bodyClassName="text-xs space-y-2">
          <div className="font-mono tabular-nums text-ink2">
            {t('auto.checkupSummary', {
              groups: text(checkup.dup_text_groups),
              rows: text(checkup.dup_text_rows),
              missing: text(checkup.ledger_files_without_chunks),
            })}
          </div>
          {checkup.note && <InlineAlert variant="warning" className="py-1.5 text-xs">{text(checkup.note)}</InlineAlert>}
          {(checkup.samples as Row[] | undefined)?.length ? (
            <div className="divide-y divide-border rounded-[6px] border border-border">
              {(checkup.samples as Row[]).map((r, i) => (
                <div key={i} className="px-3 py-1.5 font-mono text-[11px] tabular-nums text-ink2">
                  {t('auto.checkupRow', { file: text(r.file).slice(0, 60), dups: text(r.duplicates), len: text(r.text_len) })}
                </div>
              ))}
            </div>
          ) : <p className="m-0 text-subtle">{t('auto.checkupClean')}</p>}
        </SectionBlock>
      )}
    </div>
  )
}
