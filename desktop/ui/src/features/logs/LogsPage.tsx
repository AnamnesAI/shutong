import { SectionBlock, SegmentedTabs } from '@/components/layout/PageShell'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Checkbox } from '@/components/ui/switch'
import { intlLocale, useI18n } from '../../i18n'
import { useEffect, useState } from 'react'
import { Sel } from '../../sel'
import { States, useApi } from '../../shared'

export function LogsPage({ initialTab = 'audit' }: { initialTab?: 'audit' | 'runtime' }) {
  const { t } = useI18n()
  const [tab, setTab] = useState<'audit' | 'runtime'>(initialTab)
  return <div className="mx-auto max-w-5xl space-y-4">
    <div className="flex flex-wrap items-center justify-between gap-2 border-b border-border pb-2.5">
      <SegmentedTabs
        value={tab}
        onChange={setTab}
        options={[{ value: 'audit', label: t('logs.tabAudit') }, { value: 'runtime', label: t('logs.tabRuntime') }]}
      />
      <span className="text-xs text-subtle">{t('logs.desc')}</span>
    </div>
    {tab === 'audit' ? <AuditTab /> : <RuntimeTab />}
  </div>
}

type AuditRow = { ts: string; user: string; action: string; target_id: string; details: string }
function AuditTab() {
  const { t } = useI18n()
  const [limit, setLimit] = useState(100), [user, setUser] = useState(''), [action, setAction] = useState('')
  const q = `/api/audit_log?limit=${limit}${user ? `&user=${encodeURIComponent(user)}` : ''}${action ? `&action=${encodeURIComponent(action)}` : ''}`
  const { data, err, loading, reload } = useApi<AuditRow[]>(q)
  const exportFile = (format: 'json' | 'csv') => {
    const rows = data || []
    const value = format === 'json' ? JSON.stringify(rows, null, 2)
      : 'ts,user,action,target_id,details\n' + rows.map(r => [r.ts, r.user, r.action, r.target_id, r.details].map(v => `"${String(v ?? '').replaceAll('"', '""')}"`).join(',')).join('\n')
    const a = document.createElement('a')
    a.href = URL.createObjectURL(new Blob([value], { type: 'text/plain;charset=utf-8' }))
    a.download = `shutong-audit.${format}`; a.click(); URL.revokeObjectURL(a.href)
  }
  return <div className="space-y-3">
    <div className="flex flex-wrap items-center gap-2 rounded-[8px] border border-border bg-card px-3 py-2 text-xs">
      <Input uiSize="sm" value={user} onChange={e => setUser(e.target.value)} placeholder={t('logs.userPh')} className="w-28" />
      <Input uiSize="sm" value={action} onChange={e => setAction(e.target.value)} placeholder={t('logs.actionPh')} className="w-40" />
      <Sel ariaLabel={t('logs.limitAria')} value={limit} onChange={e => setLimit(+e.target.value)}>
        {[50, 100, 300, 1000].map(n => <option key={n} value={n}>{t('logs.limitOpt', { n })}</option>)}
      </Sel>
      <Button size="sm" variant="ghost" onClick={() => { setUser(''); setAction('') }}>{t('common.clear')}</Button>
      <Button size="sm" variant="outline" onClick={reload}>{t('common.refresh')}</Button>
      <div className="ml-auto flex items-center gap-1.5">
        <Button size="sm" variant="outline" onClick={() => exportFile('csv')}>CSV</Button>
        <Button size="sm" variant="outline" onClick={() => exportFile('json')}>JSON</Button>
      </div>
    </div>
    <States loading={loading} err={err} empty={!data?.length}>
      <SectionBlock title={t('logs.auditTitle', { n: data?.length ?? 0 })}>
        {(data || []).map((r, i) => <div key={i} className="px-4 py-2 text-xs font-mono transition-colors hover:bg-card2/40">
          <div className="flex flex-wrap items-center gap-1.5">
            <span className="tabular-nums text-subtle">{String(r.ts).slice(0, 19)}</span>
            <b className="text-ink">{r.user}</b>
            <Badge variant="secondary">{r.action}</Badge>
            <span className="text-subtle">{r.target_id}</span>
          </div>
          {r.details && <div className="mt-0.5 text-[11px] text-subtle [overflow-wrap:anywhere]">{String(r.details).slice(0, 180)}</div>}
        </div>)}
      </SectionBlock>
    </States>
  </div>
}

type RuntimeLine = { ts: string; level: string; scope: string; msg: string }
const LEVEL_COLOR: Record<string, string> = { warn: 'text-warning', error: 'text-destructive', client: 'text-primary', info: 'text-subtle' }
function RuntimeTab() {
  const { t } = useI18n()
  const [lines, setLines] = useState(500), [level, setLevel] = useState(''), [scope, setScope] = useState('')
  const [auto, setAuto] = useState(false), [tick, setTick] = useState(0)
  useEffect(() => {
    if (!auto) return
    const tm = setInterval(() => setTick(x => x + 1), 5000)
    return () => clearInterval(tm)
  }, [auto])
  const q = `/api/v2/logs/runtime?lines=${lines}${level ? `&level=${level}` : ''}${scope ? `&scope=${encodeURIComponent(scope)}` : ''}`
  const { data, err, loading, reload } = useApi<{ lines: RuntimeLine[]; total_file_lines: number }>(q)
  useEffect(() => { if (tick) reload() }, [tick]) // eslint-disable-line react-hooks/exhaustive-deps
  return <div className="space-y-3">
    <div className="flex flex-wrap items-center gap-2 rounded-[8px] border border-border bg-card px-3 py-2 text-xs">
      <Sel ariaLabel={t('logs.levelAria')} value={level} onChange={e => setLevel(e.target.value)}>
        <option value="">{t('logs.allLevels')}</option>
        {['info', 'warn', 'error', 'client'].map(l => <option key={l} value={l}>{l}</option>)}
      </Sel>
      <Input uiSize="sm" value={scope} onChange={e => setScope(e.target.value)} placeholder={t('logs.scopePh')} className="w-52" />
      <Sel ariaLabel={t('logs.linesAria')} value={lines} onChange={e => setLines(+e.target.value)}>
        {[200, 500, 2000, 5000].map(n => <option key={n} value={n}>{t('logs.linesOpt', { n })}</option>)}
      </Sel>
      <Button size="sm" variant="outline" onClick={reload}>{t('common.refresh')}</Button>
      <Checkbox checked={auto} onCheckedChange={setAuto} label={t('logs.autoRefresh')} />
      {data && <span className="ml-auto font-mono tabular-nums text-subtle">{t('logs.totalFileLines', { n: data.total_file_lines.toLocaleString(intlLocale()) })}</span>}
    </div>
    <States loading={loading} err={err} empty={!data?.lines?.length}>
      <SectionBlock title={t('logs.runtimeTitle', { n: data?.lines?.length ?? 0 })}>
        {(data?.lines || []).map((l, i) => <div key={i} className="px-4 py-1.5 text-xs font-mono transition-colors hover:bg-card2/40">
          <span className="tabular-nums text-subtle">{String(l.ts).slice(11, 23)}</span>{' '}
          <span className={LEVEL_COLOR[l.level] || ''}>{l.level}</span>{' '}
          <Badge variant="outline">{l.scope}</Badge>{' '}
          <span className="text-ink [overflow-wrap:anywhere]">{l.msg}</span>
        </div>)}
      </SectionBlock>
    </States>
  </div>
}
