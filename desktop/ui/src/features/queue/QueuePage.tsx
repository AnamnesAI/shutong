import { SectionBlock } from '@/components/layout/PageShell'
import { InlineAlert } from '@/components/ui/alert'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { apiGet, apiPost } from '../../api'
import { intlLocale, useI18n } from '../../i18n'
import { useEffect, useState } from 'react'
import { Sel } from '../../sel'
import { SlideOver, States, useApi, useArm } from '../../shared'
import { type Row, text } from '../../shared/workspaceHelpers'

type QueueData={stats:Row;kinds:(Row|string)[];jobs:Row[]}
export function QueuePage() {
  const { t } = useI18n()
  const {data,err,loading,reload}=useApi<QueueData>('/api/queue'); const [kind,setKind]=useState(''),[msg,setMsg]=useState(''),[bad,setBad]=useState(false),[log,setLog]=useState('')
  useEffect(()=>{if(data?.kinds?.length&&!kind)setKind(typeof data.kinds[0]==='string'?data.kinds[0]:text(data.kinds[0].kind))},[data,kind])
  const add=async()=>{setBad(false);try{await apiPost('/api/queue/add',{kind});setMsg(t('queue.enqueued'));reload()}catch(e){setBad(true);setMsg(String(e))}}
  const [armCancel,armCancelIt,disarmCancel]=useArm()
  const cancel=async(id:unknown)=>{ if(armCancel!==text(id)){armCancelIt(text(id));return} disarmCancel();setBad(false);await apiPost('/api/queue/cancel',{id}).then(()=>reload()).catch(e=>{setBad(true);setMsg(String(e))})}
  const retry=async(id:unknown)=>{setBad(false);try{const r=await apiPost<Row>('/api/v2/queue/retry',{id});setMsg(t('queue.retried',{id:text(r.id),orig:text(r.retry_of),attempt:text(r.attempt)}));reload()}catch(e){setBad(true);setMsg(String(e))}}
  const showLog=async(id:unknown)=>{setBad(false);await apiGet<Row>(`/api/v2/queue/log/${id}?tail=200`).then(r=>{const lines=(r.lines as string[])||[];setLog(lines.length?lines.join('\n'):text(r.note)||t('queue.noLogs'))}).catch(e=>{setBad(true);setMsg(String(e))})}
  const rows=data?.jobs||[]
  const kindsZh=new Map((data?.kinds||[]).filter((k): k is Row=>typeof k!=='string').map((k):[string,string]=>[text(k.kind),text(k.label)]))
  const srcOf=(r:Row):string=>{const lbl=text(r.label).trim();if(!lbl||lbl===kindsZh.get(text(r.kind)))return '';return lbl.length>20?lbl.slice(0,20)+'…':lbl}
  return <div className="space-y-3">
    <div className="flex flex-wrap items-center gap-2 rounded-[8px] border border-border bg-card px-3 py-2 text-xs">
      {data?.kinds?.length
        ? <Sel ariaLabel={t('queue.kindAria')} value={kind} onChange={e=>setKind(e.target.value)}>
            {data.kinds.map(k=>{const id=typeof k==='string'?k:text(k.kind);return <option key={id} value={id}>{typeof k==='string'?k:text(k.label||k.kind)}</option>})}
          </Sel>
        : <Input uiSize="sm" value={kind} onChange={e=>setKind(e.target.value)} placeholder={t('queue.kindPh')} className="w-52" />}
      <Button size="sm" disabled={!kind.trim()} onClick={add}>{t('queue.enqueueBtn')}</Button>
      <Button size="sm" variant="outline" onClick={reload}>{t('common.refresh')}</Button>
    </div>
    {msg && <InlineAlert variant={bad ? 'error' : 'info'}>{msg}</InlineAlert>}
    <States loading={loading} err={err} empty={!rows.length}>
      <SectionBlock title={t('queue.title', { n: rows.length })}>
        {rows.map(r=>{const src=srcOf(r);return <div className="px-4 py-3 text-xs hover:bg-card2/30 transition-colors" key={text(r.id)}>
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div className="flex flex-wrap items-center gap-1.5">
              <span className="font-mono font-semibold text-ink">#{text(r.id)} {text(r.kind)}</span>
              {src && <span className="text-subtle">{src}</span>}
              <Badge variant={text(r.status)==='failed'?'destructive':text(r.status)==='running'?'warning':text(r.status)==='done'?'success':'secondary'}>{text(r.status)}</Badge>
              <span className="font-mono text-[10.5px] text-subtle">{text(r.progress)}</span>
            </div>
            <div className="flex items-center gap-1.5">
              <Button size="xs" variant="outline" onClick={()=>showLog(r.id)}>{t('queue.logBtn')}</Button>
              <Button size="xs" disabled={['running','queued'].includes(text(r.status))} onClick={()=>retry(r.id)}>{t('queue.retryBtn')}</Button>
              {['queued','running'].includes(text(r.status))&&<Button size="xs" variant="destructive" onClick={()=>cancel(r.id)}>{armCancel===text(r.id)?t('queue.confirmCancel'):t('common.cancel')}</Button>}
            </div>
          </div>
          {text(r.error)&&<div className="mt-1 text-destructive">{t('queue.failReason', { err: text(r.error) })}</div>}
          <div className="mt-1 flex flex-wrap items-center gap-2 font-mono text-[10.5px] text-subtle tabular-nums">
            <span>{t('queue.models', { models: text(r.models) || '—' })}</span>
            {Number(r.attempt||1)>1&&<span>{t('queue.attempt', { attempt: text(r.attempt), orig: text(r.retry_of) })}</span>}
            {text(r.next_attempt_at)&&text(r.status)==='queued'&&<span>{t('queue.nextRetry', { ts: new Date(text(r.next_attempt_at)).toLocaleString(intlLocale()) })}</span>}
            {r.dead_letter===true&&<span className="text-destructive">{t('queue.deadLetter')}</span>}
          </div>
        </div>})}
      </SectionBlock>
    </States>
    {log && (
      <SlideOver title={t('queue.logModalTitle')} onClose={() => setLog('')}>
        <pre className="max-h-[75vh] overflow-auto whitespace-pre-wrap break-words rounded-[6px] border border-border bg-background p-3 font-mono text-[11.5px] leading-relaxed text-ink">
          {log}
        </pre>
      </SlideOver>
    )}
  </div>
}
