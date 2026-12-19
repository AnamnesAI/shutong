// BE/FE-AGENT-01 / ：有界任务工作台——任务/计划/运行三视图 + 显式工具授权 + 预算门
import { useEffect, useState } from 'react'
import { apiPost } from './api'
import { SlideOver, useApi, States } from './shared'
import { Button } from '@/components/ui/button'
import { Badge } from '@/components/ui/badge'
import { Input, Textarea } from '@/components/ui/input'
import { InlineAlert } from '@/components/ui/alert'
import { Checkbox } from '@/components/ui/switch'
import { SectionBlock, SegmentedTabs } from '@/components/layout/PageShell'
import { Plus } from 'lucide-react'
import { useI18n, type MessageKey } from './i18n'

type Row = Record<string, any>
const text = (v: unknown) => String(v ?? '')

// 纯展示映射（不含逻辑）：任务/运行状态 → i18n 与 Badge 语义变体
const STATUS_KEYS: Record<string, MessageKey> = {
  draft: 'agent.status.draft',
  active: 'agent.status.active',
  paused: 'agent.status.paused',
  archived: 'agent.status.archived',
  queued: 'agent.status.queued',
  running: 'agent.status.running',
  done: 'agent.status.done',
  failed: 'agent.status.failed',
  stopped: 'agent.status.stopped',
}
const STATUS_BADGE: Record<string, 'success' | 'default' | 'secondary' | 'warning' | 'destructive' | 'outline'> = {
  draft: 'secondary', active: 'success', paused: 'warning', archived: 'outline',
  done: 'success', failed: 'destructive', queued: 'warning', running: 'warning', stopped: 'secondary',
}

function TaskDetail({ id, close }: { id: string; close: () => void }) {
  const { t } = useI18n()
  const statusLabel = (s: string) => (STATUS_KEYS[s] ? t(STATUS_KEYS[s]) : s)
  const tasks = useApi<Row>('/api/v2/agent-tasks')
  const plans = useApi<Row>(`/api/v2/agent-tasks/${encodeURIComponent(id)}/plans`)
  const runs = useApi<Row>(`/api/v2/agent-tasks/${encodeURIComponent(id)}/runs`)
  const [tab, setTab] = useState<'plans' | 'runs' | 'budget'>('plans')
  const [msg, setMsg] = useState(''), [bad, setBad] = useState(false), [busy, setBusy] = useState('')
  const [recipe, setRecipe] = useState('search\nthreads'), [schedule, setSchedule] = useState('')
  const [b1, setB1] = useState(''), [b24, setB24] = useState(''), [ms, setMs] = useState('')
  const [openRun, setOpenRun] = useState('')  // 轨迹回放：展开的 run id
  const taskObj = (tasks.data?.tasks as Row[] | undefined)?.find(x => x.id === id)

  const runList = (runs.data?.runs as Row[] | undefined) ?? []
  const hasActiveRun = runList.some(r => r.status === 'queued' || r.status === 'running')
  useEffect(() => {
    if (!hasActiveRun) return
    const timer = setInterval(() => runs.reload(), 3000)
    return () => clearInterval(timer)
  }, [hasActiveRun, runs.reload])

  const activate = async () => {
    setBusy('activate'); setBad(false)
    try { await apiPost(`/api/v2/agent-tasks/${encodeURIComponent(id)}/activate`, {}); setMsg(t('agent.activated')); tasks.reload() } catch (e) { setBad(true); setMsg(String(e)) }
    setBusy('')
  }
  const run = async () => {
    setBusy('run'); setBad(false)
    try {
      const r = await apiPost<Row>(`/api/v2/agent-tasks/${encodeURIComponent(id)}/run`, {})
      setBad(r.status === 'failed')
      setMsg(t('agent.runMsg', {
        prefix: r.status === 'failed' ? t('agent.runFailed') : t('agent.runStarted'),
        reason: text(r.stop_reason || statusLabel(text(r.status))),
        ver: text(r.plan_version),
      }))
      setTab('runs')
      runs.reload()
    } catch (e) { setBad(true); setMsg(String(e)) }
    setBusy('')
  }
  const patchTask = async (fields: Row) => {
    setBusy('patch'); setBad(false)
    try { await apiPost(`/api/v2/agent-tasks/${encodeURIComponent(id)}/update`, fields); setMsg(t('agent.updated')); tasks.reload() }
    catch (e) { setBad(true); setMsg(String(e)) }
    setBusy('')
  }
  const addPlan = async () => {
    setBusy('plan'); setBad(false)
    const context_recipe = recipe.split('\n').map(x => x.trim()).filter(Boolean)
    try {
      const r = await apiPost<Row>(`/api/v2/agent-tasks/${encodeURIComponent(id)}/plans`, { context_recipe, schedule })
      setMsg(t('agent.planReady', { ver: text(r.version), next: r.next_run_at ? t('agent.planNextRun', { ts: text(r.next_run_at) }) : '' }))
      plans.reload(); tasks.reload()
    } catch (e) { setBad(true); setMsg(String(e)) }
    setBusy('')
  }
  return (
    <SlideOver title={t('agent.taskSlideTitle', { title: text(taskObj?.title) || id })} onClose={close} width={780}>
      {taskObj && (
        <div className="space-y-1.5 rounded-[8px] border border-border bg-side-bg/60 px-3.5 py-2.5 text-xs">
          <div className="flex flex-wrap items-center gap-1.5 text-subtle">
            <Badge variant={STATUS_BADGE[text(taskObj.status)] ?? 'secondary'}>{statusLabel(text(taskObj.status))}</Badge>
            <span>{t('agent.spaceLabel', { space: text(taskObj.space_id) })}</span>
            <span>{t('agent.modelLabel', { slot: text(taskObj.model_slot) })}</span>
            <span>{t('agent.toolsLabel', { tools: ((taskObj.tools as string[]) || []).join(', ') || '—' })}</span>
            <span className="font-mono tabular-nums">{t('agent.budgetMeta', { b1: text(taskObj.budget_1h_tokens) || '∞', b24: text(taskObj.budget_24h_tokens) || '∞', steps: text(taskObj.max_steps) })}</span>
          </div>
          <ClampGoal goal={text(taskObj.goal)} />
        </div>
      )}

      {msg && <InlineAlert variant={bad ? 'error' : 'info'} className="py-1.5 text-xs">{msg}</InlineAlert>}

      <div className="flex flex-wrap items-center justify-between gap-2 border-b border-border pb-2.5">
        <SegmentedTabs<'plans' | 'runs' | 'budget'>
          size="xs"
          value={tab}
          onChange={setTab}
          options={[['plans', t('agent.tabPlans', { n: (plans.data?.plans as Row[] | undefined)?.length ?? 0 })], ['runs', t('agent.tabRuns', { n: runList.length })], ['budget', t('agent.tabBudget')]]}
        />
        <div className="flex flex-wrap items-center gap-1.5">
          {taskObj?.status === 'draft' && <Button size="sm" disabled={busy === 'activate'} onClick={activate}>{t('agent.activateBtn')}</Button>}
          {taskObj?.status === 'active' && <Button size="sm" disabled={busy === 'run'} onClick={run}>{t('agent.runNowBtn')}</Button>}
          {(taskObj?.status === 'active' || taskObj?.status === 'paused') && (
            <Button size="sm" variant="outline" disabled={busy === 'patch'}
              onClick={() => patchTask({ status: taskObj?.status === 'active' ? 'paused' : 'active' })}>
              {taskObj?.status === 'active' ? t('agent.pauseBtn') : t('agent.resumeBtn')}
            </Button>
          )}
        </div>
      </div>

      {tab === 'plans' && (
        <div className="space-y-3.5 text-xs">
          <SectionBlock title={t('agent.newPlanTitle')} description={t('agent.newPlanDesc')} padded bodyClassName="space-y-2.5">
            <Textarea value={recipe} onChange={e => setRecipe(e.target.value)} placeholder={t('agent.recipePh')} className="min-h-[84px] text-xs font-mono" />
            <div className="flex flex-wrap items-center gap-2">
              <Input uiSize="sm" className="flex-1 min-w-[200px]" value={schedule} onChange={e => setSchedule(e.target.value)} placeholder={t('agent.schedulePh')} />
              <Button size="sm" disabled={busy === 'plan'} onClick={addPlan}>{t('agent.savePlanBtn')}</Button>
            </div>
          </SectionBlock>
          <States loading={plans.loading} err={plans.err} empty={!plans.data?.plans?.length}>
            <SectionBlock title={t('agent.planLedger')}>
              {(plans.data?.plans as Row[] | undefined)?.map(p => (
                <div key={text(p.id)} className="px-4 py-2.5 text-xs tabular-nums hover:bg-card2/30">
                  <div className="flex flex-wrap items-center gap-1.5">
                    <span className="font-mono font-semibold text-ink">v{text(p.version)}</span>
                    <Badge variant={STATUS_BADGE[text(p.status)] ?? 'secondary'}>{statusLabel(text(p.status))}</Badge>
                    {text(p.schedule) && <span className="font-mono text-subtle">· {text(p.schedule)}</span>}
                    <span className="ml-auto font-mono text-[11px] text-subtle">{t('agent.frozenAt', { ts: text(p.authority?.frozen_at).slice(0, 16) || '—' })}</span>
                  </div>
                  <div className="mt-1 text-ink2">{t('agent.recipePrefix', { items: (p.context_recipe as string[]).join(', ') })}</div>
                </div>
              ))}
            </SectionBlock>
          </States>
        </div>
      )}

      {tab === 'runs' && (
        <States loading={runs.loading} err={runs.err} empty={!runList.length}>
          <SectionBlock title={t('agent.runsTitle')} description={t('agent.runsDesc')}>
            {runList.map(r => {
              const calls = Array.isArray(r.tool_calls) ? (r.tool_calls as Row[])
                : (() => { try { return JSON.parse(text(r.tool_calls_json) || '[]') as Row[] } catch { return [] as Row[] } })()
              const openT = openRun === text(r.id)
              return (
                <div key={text(r.id)} className="px-4 py-2.5 text-xs hover:bg-card2/30 transition-colors">
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <div className="flex flex-wrap items-center gap-1.5">
                      <Badge variant={STATUS_BADGE[text(r.status)] ?? 'secondary'}>{statusLabel(text(r.status))}</Badge>
                      {text(r.origin) === 'scheduler' && <Badge variant="outline">{t('agent.scheduledBadge')}</Badge>}
                      <span className="font-mono tabular-nums text-subtle">{t('agent.runMeta', { ver: text(r.plan_version), phase: text(r.phase), tokens: text(r.tokens), steps: text(r.steps) })}</span>
                    </div>
                    {calls.length > 0 && (
                      <Button size="xs" variant="outline" onClick={() => setOpenRun(openT ? '' : text(r.id))}>
                        {openT ? t('agent.hideTrace') : t('agent.showTrace', { n: calls.length })}
                      </Button>
                    )}
                  </div>
                  {text(r.stop_reason) && <div className="mt-1 text-ink2">{text(r.stop_reason)}</div>}
                  {openT && (
                    <div className="mt-2 space-y-1.5 rounded-[6px] border border-border bg-side-bg/60 p-3">
                      {calls.map((c, i) => (
                        <div key={i} className="[overflow-wrap:anywhere]">
                          {c.finish
                            ? <b className="text-primary">{t('agent.finalConclusion', { text: text(c.finish) })}</b>
                            : c.tool
                              ? <span>{t('agent.stepCall', { step: text(c.step) })} <Badge variant="outline">{text(c.tool)}</Badge> {text(c.result_head).slice(0, 220)}…</span>
                              : <span className="text-warning">{t('agent.stepInvalid', { step: text(c.step), text: text(c.invalid).slice(0, 120) })}</span>}
                        </div>
                      ))}
                      <RunFiles runId={text(r.id)} />
                      <div className="flex flex-wrap items-center gap-1.5 pt-1">
                        <Button asChild size="xs" variant="outline">
                          <a href={`/api/v2/agent/runs/${text(r.id)}/export`}>{t('agent.exportAudit')}</a>
                        </Button>
                        <Button size="xs" variant="outline" onClick={run}>{t('agent.rerunBtn')}</Button>
                      </div>
                    </div>
                  )}
                </div>
              )
            })}
          </SectionBlock>
        </States>
      )}

      {tab === 'budget' && (
        <SectionBlock title={t('agent.budgetTitle')} description={t('agent.budgetDesc')} padded bodyClassName="space-y-3 text-xs">
          <div className="grid grid-cols-1 gap-2.5 sm:grid-cols-3">
            <label className="space-y-1">
              <span className="block text-subtle">{t('agent.budget1h')}</span>
              <Input uiSize="sm" type="number" className="tabular-nums" placeholder={String(taskObj?.budget_1h_tokens || 0)} value={b1} onChange={e => setB1(e.target.value)} />
            </label>
            <label className="space-y-1">
              <span className="block text-subtle">{t('agent.budget24h')}</span>
              <Input uiSize="sm" type="number" className="tabular-nums" placeholder={String(taskObj?.budget_24h_tokens || 0)} value={b24} onChange={e => setB24(e.target.value)} />
            </label>
            <label className="space-y-1">
              <span className="block text-subtle">{t('agent.maxSteps')}</span>
              <Input uiSize="sm" type="number" className="tabular-nums" placeholder={String(taskObj?.max_steps || 4)} value={ms} onChange={e => setMs(e.target.value)} />
            </label>
          </div>
          <div className="flex justify-end">
            <Button size="sm" disabled={busy === 'patch' || !(b1 || b24 || ms)} onClick={() => {
              const f: Row = {}
              if (b1 !== '') f.budget_1h_tokens = Math.max(0, +b1)
              if (b24 !== '') f.budget_24h_tokens = Math.max(0, +b24)
              if (ms !== '') f.max_steps = Math.max(1, +ms)
              void patchTask(f).then(() => { setB1(''); setB24(''); setMs('') })
            }}>{t('agent.saveBudget')}</Button>
          </div>
        </SectionBlock>
      )}
    </SlideOver>
  )
}

// run 工作区文件清单（files 能力产物可见）
function RunFiles({ runId }: { runId: string }) {
  const { t } = useI18n()
  const { data, err } = useApi<{ files: { file: string; bytes: number }[] }>(`/api/v2/agent/runs/${encodeURIComponent(runId)}/files`)
  const files = data?.files ?? []
  if (err || files.length === 0) return null
  return (
    <details className="mt-1.5">
      <summary className="inline-flex cursor-pointer items-center gap-1 rounded-[6px] border border-border bg-card2/60 px-2 py-0.5 text-[11px] font-medium text-ink2 hover:bg-card2">
        {t('agent.workspaceFiles', { n: files.length })}
      </summary>
      <div className="mt-1.5 space-y-0.5 font-mono text-[11px] text-ink2">
        {files.map(f => <div key={f.file} className="tabular-nums">{f.file} · {f.bytes}B</div>)}
      </div>
    </details>
  )
}

function ClampGoal({ goal }: { goal: string }) {
  const { t } = useI18n()
  return <p className="m-0 text-xs text-ink2 [overflow-wrap:anywhere]">{t('agent.goalPrefix', { goal })}</p>
}

export function AgentPage() {
  const { t } = useI18n()
  const statusLabel = (s: string) => (STATUS_KEYS[s] ? t(STATUS_KEYS[s]) : s)
  const { data, err, loading, reload } = useApi<Row>('/api/v2/agent-tasks')
  const [open, setOpen] = useState('')
  const [title, setTitle] = useState(''), [goal, setGoal] = useState('')
  const [b24, setB24] = useState('20000'), [b1, setB1] = useState('0'), [ms, setMs] = useState('50')
  const [tools, setTools] = useState<string[]>(['search']), [msg, setMsg] = useState(''), [bad, setBad] = useState(false)
  const [busy, setBusy] = useState(false)
  const catalog = (data?.tool_catalog as string[]) || []
  const tasks = (data?.tasks as Row[] | undefined) ?? []
  const create = async () => {
    if (!title.trim() || !goal.trim() || !tools.length) return
    setBusy(true); setBad(false); setMsg('')
    try {
      const r = await apiPost<Row>('/api/v2/agent-tasks', { title, goal, tools,
        budget_1h_tokens: Math.max(0, +b1 || 0), budget_24h_tokens: Math.max(0, +b24 || 0), max_steps: Math.max(1, +ms || 50) })
      setMsg(t('agent.createdDraft', { id: text(r.id) })); setTitle(''); setGoal(''); setShowCreate(false); reload()
    } catch (e) { setBad(true); setMsg(String(e)) }
    setBusy(false)
  }
  const [showCreate, setShowCreate] = useState(false)
  return <section className="space-y-3.5">
    <div className="flex flex-wrap items-center justify-between gap-2 text-xs">
      <div className="flex flex-wrap items-center gap-2 text-subtle">
        <span className="font-mono tabular-nums text-ink2">{t('agent.countSummary', { n: tasks.length })}</span>
        <span>{t('agent.headerDesc')}</span>
      </div>
      <Button size="sm" variant={showCreate ? 'secondary' : 'outline'} onClick={() => setShowCreate(v => !v)}>
        <Plus size={12.5} /><span>{showCreate ? t('agent.hideForm') : t('agent.newTaskBtn')}</span>
      </Button>
    </div>
    {showCreate && (
      <SectionBlock title={t('agent.newDraftTitle')} description={t('agent.newDraftDesc')} padded bodyClassName="space-y-2.5 text-xs">
        <Input uiSize="sm" value={title} onChange={e => setTitle(e.target.value)} placeholder={t('agent.titlePh')} />
        <Textarea value={goal} onChange={e => setGoal(e.target.value)} placeholder={t('agent.goalPh')} className="min-h-[84px] text-xs" />
        <div className="flex flex-wrap items-center gap-2">
          <span className="text-subtle">{t('agent.toolGrants')}</span>
          {catalog.map(tc => (
            <div key={tc} className="rounded-[6px] border border-border bg-side-bg/60 px-2 py-0.5">
              <Checkbox
                checked={tools.includes(tc)}
                onCheckedChange={checked => setTools(x => checked ? [...x, tc] : x.filter(y => y !== tc))}
                label={tc}
              />
            </div>
          ))}
        </div>
        <div className="flex flex-wrap items-center gap-3">
          <label className="flex items-center gap-1.5"><span className="text-subtle">{t('agent.budget1hShort')}</span><Input uiSize="sm" type="number" className="w-28 tabular-nums" value={b1} onChange={e => setB1(e.target.value)} /></label>
          <label className="flex items-center gap-1.5"><span className="text-subtle">{t('agent.budget24hShort')}</span><Input uiSize="sm" type="number" className="w-28 tabular-nums" value={b24} onChange={e => setB24(e.target.value)} /></label>
          <label className="flex items-center gap-1.5"><span className="text-subtle">{t('agent.stepsShort')}</span><Input uiSize="sm" type="number" className="w-24 tabular-nums" value={ms} onChange={e => setMs(e.target.value)} /></label>
          <Button size="sm" className="ml-auto" disabled={busy || !title.trim() || !goal.trim() || !tools.length} onClick={create}>{t('agent.createDraftBtn')}</Button>
        </div>
      </SectionBlock>
    )}
    {msg && <InlineAlert variant={bad ? 'error' : 'info'} className="py-1.5 text-xs">{msg}</InlineAlert>}
    <States loading={loading} err={err} empty={!tasks.length}>
      <SectionBlock title={t('agent.listTitle', { n: tasks.length })}>
        {tasks.map(taskItem => (
          <div key={text(taskItem.id)} role="button" tabIndex={0} onClick={() => setOpen(text(taskItem.id))}
            onKeyDown={e => { if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); setOpen(text(taskItem.id)) } }}
            className="cursor-pointer px-4 py-3 text-xs transition-colors hover:bg-card2/40">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <div className="flex min-w-0 items-center gap-2">
                <Badge variant={STATUS_BADGE[text(taskItem.status)] ?? 'secondary'}>{statusLabel(text(taskItem.status))}</Badge>
                <span className="truncate text-[13px] font-semibold text-ink">{text(taskItem.title)}</span>
              </div>
              <span className="shrink-0 font-mono text-[10.5px] text-subtle tabular-nums">{t('agent.listMeta', { plans: text(taskItem.plans), runs: text(taskItem.runs), ts: text(taskItem.updated_at).slice(0, 16) })}</span>
            </div>
            <div className="mt-1 text-ink2 [overflow-wrap:anywhere]">{text(taskItem.goal)}</div>
            <div className="mt-1 font-mono text-[10.5px] text-subtle">{t('agent.toolsLine', { tools: ((taskItem.tools as string[]) || []).join(', ') || '—' })}</div>
          </div>
        ))}
      </SectionBlock>
    </States>
    {open && <TaskDetail id={open} close={() => setOpen('')} />}
  </section>
}
