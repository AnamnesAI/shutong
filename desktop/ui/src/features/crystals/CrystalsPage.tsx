import { InlineAlert } from '@/components/ui/alert'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { cn } from '@/lib/utils'
import { apiGet, apiPost } from '../../api'
import { useI18n } from '../../i18n'
import { Markdown } from '../../markdown'
import { useState } from 'react'
import { Clamp, SlideOver, States, useApi, useArm } from '../../shared'
import { type Row, text } from '../../shared/workspaceHelpers'

export function CrystalsPage() {
  const { t } = useI18n()
  const { data, err, loading, reload } = useApi<Row[]>('/api/crystals')
  const [detail, setDetail] = useState<Row | null>(null)
  const [arm, armIt, disarm] = useArm()
  const [msg, setMsg] = useState(''), [bad, setBad] = useState(false)
  const run = async () => {
    setBad(false)
    try {
      const r = await apiPost<{ ok?: boolean; job_id?: number; error?: string }>('/api/v2/crystals/run', {})
      if (r.error) { setBad(true); setMsg(r.error) }
      else { setMsg(t('wiki.crystals.jobQueued', { id: text(r.job_id) })); setTimeout(reload, 5000) }
      disarm()
    } catch (e) { setBad(true); setMsg(String(e)) }
  }
  const open = async (r: Row) => {
    try { setDetail(await apiGet<Row>(`/api/crystal_detail?id=${encodeURIComponent(text(r.id))}`)) }
    catch (e) { setBad(true); setMsg(String(e)) }
  }
  const armed = arm === 'crystals'
  return (
    <div className="space-y-3">
      <div className="flex flex-wrap items-center justify-between gap-2 rounded-[8px] border border-border bg-card px-3.5 py-2.5 text-xs">
        <div className="flex flex-wrap items-center gap-2">
          <b className="text-[13px] text-ink">{t('wiki.crystals.title')}</b>
          <span className="text-subtle">{t('wiki.crystals.desc', { n: data?.length ?? 0 })}</span>
        </div>
        <div className="flex items-center gap-1.5">
          <Button
            size="sm"
            variant={armed ? 'destructive' : 'default'}
            onClick={() => { if (armed) { void run() } else { armIt('crystals') } }}
          >
            {armed ? t('wiki.crystals.confirm') : t('wiki.crystals.run')}
          </Button>
          {armed && <Button size="sm" variant="ghost" onClick={disarm}>{t('common.cancel')}</Button>}
        </div>
      </div>
      {msg && <InlineAlert variant={bad ? 'error' : 'info'} onDismiss={() => setMsg('')}>{msg}</InlineAlert>}
      <States loading={loading} err={err} empty={!data?.length}>
        <div className="grid gap-2.5 sm:grid-cols-2">
          {(data || []).map(r => {
            const s = Number(r.score)
            const active = text(detail?.id) === text(r.id)
            return (
              <div
                key={text(r.id)}
                role="button"
                tabIndex={0}
                onClick={() => open(r)}
                onKeyDown={e => { if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); void open(r) } }}
                className={cn(
                  'cursor-pointer rounded-[8px] border p-3.5 text-left transition-colors focus-visible:outline-2 focus-visible:outline-offset-[-2px] focus-visible:outline-primary',
                  active ? 'border-primary/60 bg-card2' : 'border-border bg-card hover:border-line-strong hover:bg-card2/40',
                )}
              >
                <div className="flex items-center justify-between gap-2 text-xs text-subtle">
                  <span className="font-mono text-[10.5px]">{text(r.updated_at).slice(0, 16)}</span>
                  {!Number.isNaN(s) && <Badge variant={s >= 8 ? 'success' : s >= 6 ? 'default' : 'secondary'}>score {s.toFixed(1)}</Badge>}
                </div>
                <div className="mt-1 text-[13.5px] font-semibold text-ink">{text(r.title)}</div>
                <div className="mt-1 text-xs text-ink2"><Clamp text={text(r.content)} n={220} /></div>
              </div>
            )
          })}
        </div>
      </States>
      {detail && (
        <SlideOver title={text(detail.title)} onClose={() => setDetail(null)}>
          <div className="flex flex-wrap items-center gap-2 text-xs text-subtle">
            <span className="font-mono">{text(detail.updated_at).slice(0, 16)}</span>
            {(() => { const s = Number(detail.score); return !Number.isNaN(s) && text(detail.score) ? <Badge variant={s >= 8 ? 'success' : s >= 6 ? 'default' : 'secondary'}>score {s.toFixed(1)}</Badge> : null })()}
          </div>
          <Markdown text={text(detail.content)} />
        </SlideOver>
      )}
    </div>
  )
}
