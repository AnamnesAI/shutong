// 规则栈+上下文包——global/owner/space 三层 guidance 管理；
// learned 候选带证据与置信度，两段式确认才入栈；上下文包预览（身份+规则+简报一次拉齐）
import { useState } from 'react'
import { Zap, Plus, Eye } from 'lucide-react'
import { apiPost } from './api'
import { useApi, useArm, States } from './shared'
import { Button } from '@/components/ui/button'
import { Badge } from '@/components/ui/badge'
import { Input, Textarea } from '@/components/ui/input'
import { InlineAlert } from '@/components/ui/alert'
import { SectionBlock } from '@/components/layout/PageShell'
import { Sel } from './sel'
import { useI18n, type MessageKey } from './i18n'

type Row = Record<string, any>
const text = (v: unknown) => String(v ?? '')
const SCOPE_KEYS: Record<string, MessageKey> = {
  global: 'rules.scope.global',
  owner: 'rules.scope.owner',
  space: 'rules.scope.space',
}
const STATUS_KEYS: Record<string, MessageKey> = {
  active: 'rules.status.active',
  candidate: 'rules.status.candidate',
  dismissed: 'rules.status.dismissed',
  rejected: 'rules.status.rejected',
}
// 纯展示映射（不含逻辑）：规则状态 → Badge 语义变体；置信度分级 → 变体
const STATUS_BADGE: Record<string, 'success' | 'secondary' | 'destructive'> = {
  active: 'success', candidate: 'secondary', dismissed: 'destructive', rejected: 'destructive',
}
const confVariant = (c: number): 'success' | 'warning' | 'secondary' => c >= 0.8 ? 'success' : c >= 0.5 ? 'warning' : 'secondary'

// T3 规则 outcome 回填：POST /api/v2/rules/{id}/outcome，值域为中文四态（契约如此）；端点未上线时报错提示不崩
const OUTCOME_EFFECTIVE = '\u6709\u6548'
const OUTCOME_BIASED = '\u5e26\u504f\u5dee'
const OUTCOME_INVALID = '\u5931\u6548'
const OUTCOME_ABANDONED = '\u653e\u5f03'
const OUTCOMES = [OUTCOME_EFFECTIVE, OUTCOME_BIASED, OUTCOME_INVALID, OUTCOME_ABANDONED] as const
// 纯展示映射：已知 outcome → Badge 语义变体；行数据无 outcome 字段时不渲染徽标
const OUTCOME_BADGE: Record<string, 'success' | 'warning' | 'destructive' | 'outline'> = {
  [OUTCOME_EFFECTIVE]: 'success', [OUTCOME_BIASED]: 'warning', [OUTCOME_INVALID]: 'destructive', [OUTCOME_ABANDONED]: 'outline',
}
const OUTCOME_KEYS: Record<string, MessageKey> = {
  [OUTCOME_EFFECTIVE]: 'rules.outcome.effective',
  [OUTCOME_BIASED]: 'rules.outcome.biased',
  [OUTCOME_INVALID]: 'rules.outcome.invalid',
  [OUTCOME_ABANDONED]: 'rules.outcome.abandoned',
}
const outcomeOf = (r: Row) => text(r.outcome) || text(r.last_outcome)

/// 两段式回填：点「回填 outcome」展开四选项，点任一选项即确认发送（Tauri WebView 禁 window.confirm）
function OutcomeControl({ ruleId, onDone }: { ruleId: string; onDone: () => void }) {
  const { t } = useI18n()
  const [open, setOpen] = useState(false), [busy, setBusy] = useState('')
  const [msg, setMsg] = useState(''), [bad, setBad] = useState(false)
  const labelOf = (o: string) => (OUTCOME_KEYS[o] ? t(OUTCOME_KEYS[o]) : o)
  const send = async (o: string) => {
    setBusy(o); setBad(false); setMsg('')
    try {
      await apiPost<Row>(`/api/v2/rules/${encodeURIComponent(ruleId)}/outcome`, { outcome: o })
      setMsg(t('rules.outcomeRecorded', { o: labelOf(o) })); setOpen(false); onDone()
    } catch (e) { setBad(true); setMsg(e instanceof Error ? e.message : String(e)) }
    setBusy('')
  }
  return <div className="flex flex-wrap items-center gap-1.5">
    <Button size="xs" variant="outline" aria-expanded={open} onClick={() => { setOpen(o => !o); setMsg('') }}>{t('rules.outcomeBtn')}</Button>
    {open && OUTCOMES.map(o => <Button key={o} size="xs" variant="secondary" disabled={!!busy}
      onClick={() => send(o)}>{busy === o ? t('rules.outcomeSending') : labelOf(o)}</Button>)}
    {open && <Button size="xs" variant="ghost" onClick={() => setOpen(false)}>{t('common.cancel')}</Button>}
    {msg && <span className={`text-[11px] ${bad ? 'text-destructive' : 'text-success'}`}>{msg}</span>}
  </div>
}

export function RulesPage() {
  const { t } = useI18n()
  const scopeLabel = (s: string) => (SCOPE_KEYS[s] ? t(SCOPE_KEYS[s]) : s)
  const statusLabel = (s: string) => (STATUS_KEYS[s] ? t(STATUS_KEYS[s]) : s)
  const outcomeLabel = (s: string) => (OUTCOME_KEYS[s] ? t(OUTCOME_KEYS[s]) : s)
  const [space, setSpace] = useState(() => localStorage.getItem('shutong_space') || 'default')
  const rules = useApi<{ rules: Row[]; stack: Row[] }>(`/api/v2/rules?space=${encodeURIComponent(space)}`)
  const spaces = useApi<Row[]>('/api/spaces')
  const bundle = useApi<Row>(`/api/v2/context/bundle?space=${encodeURIComponent(space)}`)
  const [msg, setMsg] = useState(''), [bad, setBad] = useState(false)
  const [arm, armIt, disarm] = useArm()
  const [scope, setScope] = useState('global'), [rSpace, setRSpace] = useState(() => localStorage.getItem('shutong_space') || 'default')
  const [title, setTitle] = useState(''), [content, setContent] = useState('')

  const all = rules.data?.rules ?? []
  const stack = rules.data?.stack ?? []
  const candidates = all.filter(r => r.status === 'candidate')
  const dismissed = all.filter(r => r.status === 'dismissed')
  const byScope = (sc: string) => stack.filter(r => r.scope === sc)

  const act = async (r: Row, action: string) => {
    const key = `${r.id}:${action}`
    if (arm !== key) { armIt(key); return }
    disarm(); setBad(false); setMsg('')
    try {
      await apiPost<Row>('/api/v2/rules/act', { id: r.id, action, expected_status: r.status })
      setMsg(action === 'delete' ? t('rules.actDeleted') : action === 'activate' ? t('rules.actActivated') : t('rules.actDismissed'))
      rules.reload(); bundle.reload()
    } catch (e) { setBad(true); setMsg(e instanceof Error ? e.message : String(e)) }
  }
  const autoPropose = async () => {
    setBad(false); setMsg(t('rules.proposing'))
    try {
      const r = await apiPost<Row>('/api/v2/rules/propose-auto', {})
      setMsg(t('rules.proposed', { proposed: text(r.proposed), scanned: text(r.scanned), dup: text(r.skipped_duplicate), noEv: text(r.skipped_no_evidence) }))
      rules.reload(); bundle.reload()
    } catch (e) { setBad(true); setMsg(e instanceof Error ? e.message : String(e)) }
  }
  const add = async () => {
    setBad(false); setMsg('')
    try {
      const r = await apiPost<Row>('/api/v2/rules', {
        scope, space_id: scope === 'space' ? rSpace : '', title: title.trim(), content: content.trim(),
      })
      setMsg(text(r.status) === 'candidate' ? t('rules.createdCandidate') : t('rules.createdActive'))
      setTitle(''); setContent(''); setShowNew(false); rules.reload(); bundle.reload()
    } catch (e) { setBad(true); setMsg(e instanceof Error ? e.message : String(e)) }
  }

  const [showNew, setShowNew] = useState(false)
  const [showBundle, setShowBundle] = useState(false)

  return <div className="mx-auto max-w-5xl space-y-4">
    <div className="flex flex-wrap items-center justify-between gap-2 rounded-[8px] border border-border bg-card px-4 py-2.5 text-xs">
      <div className="flex flex-wrap items-center gap-2">
        <span className="font-semibold text-ink">{t('rules.headerTitle')}</span>
        <Sel ariaLabel={t('rules.spaceAria')} value={space} onChange={e => setSpace(e.target.value)}>
          {(spaces.data ?? []).map(s => <option key={s.id} value={s.id}>{text(s.name)}</option>)}
        </Sel>
        <span className="font-mono text-[11px] text-subtle">global → owner → space</span>
      </div>
      <div className="flex flex-wrap items-center gap-1.5">
        <Button size="sm" variant="outline" onClick={autoPropose}>
          <Zap size={12.5} /><span>{t('rules.autoProposeBtn')}</span>
        </Button>
        <Button size="sm" variant={showNew ? 'secondary' : 'outline'} onClick={() => setShowNew(v => !v)}>
          <Plus size={12.5} /><span>{t('rules.newRuleBtn')}</span>
        </Button>
        <Button size="sm" variant={showBundle ? 'secondary' : 'ghost'} onClick={() => setShowBundle(v => !v)}>
          <Eye size={12.5} /><span>{t('rules.bundleBtn')}</span>
        </Button>
      </div>
    </div>
    {msg && <InlineAlert variant={bad ? 'error' : 'info'} className="py-1.5 text-xs">{msg}</InlineAlert>}

    {showNew && (
      <SectionBlock title={t('rules.newRuleCardTitle')} padded bodyClassName="space-y-2.5">
        <div className="flex flex-wrap items-center gap-2">
          <Sel ariaLabel={t('rules.scopeAria')} value={scope} onChange={e => setScope(e.target.value)}>
            <option value="global">{t('rules.scopeOptGlobal')}</option>
            <option value="owner">{t('rules.scopeOptOwner')}</option>
            <option value="space">{t('rules.scopeOptSpace')}</option>
          </Sel>
          {scope === 'space' && <Sel ariaLabel={t('rules.targetSpaceAria')} value={rSpace} onChange={e => setRSpace(e.target.value)}>
            {(spaces.data ?? []).map(s => <option key={s.id} value={s.id}>{text(s.name)}</option>)}
          </Sel>}
          <Input uiSize="sm" placeholder={t('rules.titlePh')} value={title} onChange={e => setTitle(e.target.value)} className="min-w-[200px] flex-1" />
        </div>
        <Textarea placeholder={t('rules.contentPh')} value={content} onChange={e => setContent(e.target.value)} className="min-h-[96px] text-xs" />
        <div className="flex justify-end gap-1.5">
          <Button size="sm" variant="ghost" onClick={() => setShowNew(false)}>{t('common.cancel')}</Button>
          <Button size="sm" disabled={!title.trim() || !content.trim()} onClick={add}>{t('common.create')}</Button>
        </div>
      </SectionBlock>
    )}

    {showBundle && (
      <SectionBlock title={t('rules.bundleTitle')} description={t('rules.bundleDesc')} padded>
        <States loading={bundle.loading} err={bundle.err} empty={!bundle.data}>
          {bundle.data && (
            <pre className="m-0 max-h-[55vh] overflow-auto whitespace-pre-wrap break-words rounded-[6px] border border-border bg-background p-3 font-mono text-[12px] leading-relaxed text-ink">
              {`owner: ${text(bundle.data.owner?.user)} (${text(bundle.data.owner?.role)})\n` +
                `space: ${text(bundle.data.space?.id)} · ${text(bundle.data.space?.name)}\n` +
                `rules in stack: ${(bundle.data.rules ?? []).length}\n\n${t('rules.bundleBriefHead')}\n` +
                text(bundle.data.briefing_preview)}
            </pre>
          )}
        </States>
      </SectionBlock>
    )}

    <States loading={rules.loading} err={rules.err} empty={false}>
      {candidates.length > 0 && (
        <SectionBlock title={t('rules.candidatesTitle', { n: candidates.length })} description={t('rules.candidatesDesc')}>
          {candidates.map(r => <div className="px-4 py-3 text-xs hover:bg-card2/30 transition-colors" key={r.id}>
            <div className="flex flex-wrap items-center gap-1.5">
              <Badge variant="outline">{scopeLabel(text(r.scope))}{r.scope === 'space' ? ` · ${text(r.space_id)}` : ''}</Badge>
              <Badge variant={STATUS_BADGE[text(r.status)] ?? 'secondary'}>{statusLabel(text(r.status))}</Badge>
              <Badge variant={confVariant(Number(r.confidence) || 0)} className="tabular-nums">{t('rules.confLabel', { v: (Number(r.confidence) || 0).toFixed(2) })}</Badge>
              {OUTCOME_BADGE[outcomeOf(r)] && <Badge variant={OUTCOME_BADGE[outcomeOf(r)]}>{t('rules.outcomeTag', { o: outcomeLabel(outcomeOf(r)) })}</Badge>}
            </div>
            <div className="mt-1.5 text-[13px] font-semibold text-ink">{text(r.title)}</div>
            <div className="mt-0.5 text-ink2">{text(r.content)}</div>
            {Array.isArray(r.evidence) && r.evidence.length > 0 &&
              <div className="mt-1.5 flex flex-wrap items-center gap-1.5 text-subtle">{t('rules.evidencePrefix')} {r.evidence.map((e: string) => <Badge variant="outline" key={e}>{e}</Badge>)}</div>}
            <div className="mt-2 flex items-center justify-end gap-1.5">
              <Button size="xs" onClick={() => act(r, 'activate')}>{arm === `${r.id}:activate` ? t('rules.confirmActivate') : t('rules.activateBtn')}</Button>
              <Button size="xs" variant="outline" onClick={() => act(r, 'dismiss')}>{arm === `${r.id}:dismiss` ? t('rules.confirmDismiss') : t('rules.dismissBtn')}</Button>
            </div>
          </div>)}
        </SectionBlock>
      )}

      <SectionBlock title={t('rules.stackTitle')} description={t('rules.stackDesc')}>
        {stack.length === 0
          ? <div className="p-6 text-center text-xs text-subtle">{t('rules.stackEmpty')}</div>
          : ['global', 'owner', 'space'].map(sc => {
            const list = byScope(sc)
            return <div key={sc}>
              <div className="flex items-center justify-between bg-side-bg/60 px-4 py-1.5 font-mono text-[11px] font-semibold uppercase tracking-wider text-subtle">
                <span>{t('rules.layerLabel', { scope: scopeLabel(sc), cur: sc === 'space' ? t('rules.currentSpaceSuffix') : '' })}</span>
                <span className="tabular-nums">{list.length}</span>
              </div>
              {list.length === 0 ? (
                <div className="px-4 py-2.5 text-xs text-subtle">{t('common.emptyParens')}</div>
              ) : (
                <div className="divide-y divide-border">
                  {list.map(r => <div className="px-4 py-3 text-xs hover:bg-card2/30 transition-colors" key={r.id}>
                    <div className="flex flex-wrap items-center gap-1.5">
                      <Badge variant={STATUS_BADGE[text(r.status)] ?? 'secondary'}>{statusLabel(text(r.status))}</Badge>
                      {r.kind === 'learned' && <Badge variant="outline" className="tabular-nums">learned · {(Number(r.confidence) || 0).toFixed(2)}</Badge>}
                      {OUTCOME_BADGE[outcomeOf(r)] && <Badge variant={OUTCOME_BADGE[outcomeOf(r)]}>{t('rules.outcomeTag', { o: outcomeLabel(outcomeOf(r)) })}</Badge>}
                      <span className="ml-auto font-mono text-[10.5px] text-subtle">{text(r.updated_at).slice(0, 10)}</span>
                    </div>
                    <div className="mt-1 text-[13px] font-semibold text-ink">{text(r.title)}</div>
                    <div className="mt-0.5 text-ink2">{text(r.content)}</div>
                    <div className="mt-2 flex flex-wrap items-center justify-between gap-2">
                      <OutcomeControl ruleId={text(r.id)} onDone={rules.reload} />
                      <Button size="xs" variant={arm === `${r.id}:delete` ? 'destructive' : 'ghost'} className={arm === `${r.id}:delete` ? '' : 'text-destructive'}
                        onClick={() => act(r, 'delete')}>{arm === `${r.id}:delete` ? t('common.confirmDelete') : t('common.delete')}</Button>
                    </div>
                  </div>)}
                </div>
              )}
            </div>
          })}
      </SectionBlock>

      {dismissed.length > 0 && (
        <SectionBlock title={t('rules.dismissedTitle', { n: dismissed.length })}>
          {dismissed.map(r => <div className="px-4 py-2.5 text-xs hover:bg-card2/30 transition-colors" key={r.id}>
            <div className="flex flex-wrap items-center justify-between gap-2">
              <div className="flex flex-wrap items-center gap-1.5">
                <Badge variant={STATUS_BADGE[text(r.status)] ?? 'destructive'}>{statusLabel(text(r.status))}</Badge>
                {OUTCOME_BADGE[outcomeOf(r)] && <Badge variant={OUTCOME_BADGE[outcomeOf(r)]}>{t('rules.outcomeTag', { o: outcomeLabel(outcomeOf(r)) })}</Badge>}
                <b className="text-[13px] text-ink">{text(r.title)}</b>
              </div>
              <Button size="xs" variant="outline" onClick={() => act(r, 'activate')}>
                {arm === `${r.id}:activate` ? t('rules.confirmRestore') : t('rules.restoreBtn')}
              </Button>
            </div>
            <div className="mt-1 text-ink2">{text(r.content)}</div>
          </div>)}
        </SectionBlock>
      )}
    </States>
  </div>
}
