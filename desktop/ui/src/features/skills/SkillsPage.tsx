import { SectionBlock } from '@/components/layout/PageShell'
import { InlineAlert } from '@/components/ui/alert'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Input, Textarea } from '@/components/ui/input'
import { apiPost } from '../../api'
import { useI18n, type MessageKey } from '../../i18n'
import { useState } from 'react'
import { Clamp, States, useApi, useArm } from '../../shared'
import { type Row, text } from '../../shared/workspaceHelpers'

export function SkillsPage() {
  const { t } = useI18n()
  const {data,err,loading,reload}=useApi<Row[]>('/api/skill_list'); const [name,setName]=useState(''),[body,setBody]=useState(''),[msg,setMsg]=useState(''),[bad,setBad]=useState(false)
  const [showAdd, setShowAdd] = useState(false)
  const add=async()=>{if(!name.trim()||!body.trim())return;setBad(false);try{await apiPost('/api/skill_add',{name,body});setName('');setBody('');setShowAdd(false);setMsg(t('skills.added'));reload()}catch(e){setBad(true);setMsg(String(e))}}
  const [armDrop,armDropIt,disarmDrop]=useArm()
  const drop=async(id:unknown)=>{ if(armDrop!==text(id)){armDropIt(text(id));return} disarmDrop();setBad(false);try{await apiPost('/api/skill_drop',{id});reload()}catch(e){setBad(true);setMsg(String(e))}}
  const verdictText = (v: string) => {
    const map: Record<string, MessageKey> = {
      improved: 'skills.verdict.improved',
      clean_equal: 'skills.verdict.clean_equal',
      no_regression: 'skills.verdict.no_regression',
      regressed: 'skills.verdict.regressed',
      inconclusive: 'skills.verdict.inconclusive',
    }
    return map[v] ? t(map[v]) : v
  }
  return <div className="mx-auto max-w-5xl space-y-4">
    <div className="flex flex-wrap items-center justify-between gap-2 rounded-[8px] border border-border bg-card px-4 py-2.5 text-xs">
      <div className="flex flex-wrap items-center gap-2">
        <b className="text-[13px] font-semibold text-ink">{t('skills.title', { n: data?.length ?? 0 })}</b>
        <span className="text-subtle">{t('skills.desc')}</span>
      </div>
      <Button size="sm" variant={showAdd ? 'secondary' : 'outline'} onClick={() => setShowAdd(v => !v)}>
        {showAdd ? t('skills.hideForm') : t('skills.addBtn')}
      </Button>
    </div>
    {showAdd && (
      <SectionBlock title={t('skills.addTitle')} bodyClassName="p-4 space-y-2.5">
        <Input uiSize="sm" value={name} onChange={e=>setName(e.target.value)} placeholder={t('skills.namePh')} />
        <Textarea value={body} onChange={e=>setBody(e.target.value)} placeholder={t('skills.bodyPh')} className="min-h-[90px] text-xs" />
        <div className="flex justify-end gap-1.5">
          <Button size="sm" onClick={add}>{t('skills.add')}</Button>
        </div>
      </SectionBlock>
    )}
    {msg && <InlineAlert variant={bad ? 'error' : 'info'}>{msg}</InlineAlert>}
    <States loading={loading} err={err} empty={!data?.length}>
      <SectionBlock title={t('skills.listTitle')}>
        {(data||[]).map(r=>{ const b=(r.badges||{}) as Row; const o=(b.outcomes||{}) as Row
          return <div className="px-4 py-3 text-xs hover:bg-card2/30 transition-colors" key={text(r.id)}>
            <div className="flex flex-wrap items-center justify-between gap-2">
              <div className="flex flex-wrap items-center gap-1.5">
                <b className="text-[13px] font-semibold text-ink">{text(r.name)}</b>
                {b.verified?<Badge variant="success" title={t('skills.verifiedTitle')}>{t('skills.verifiedBadge')}</Badge>:null}
                {b.proven?<Badge variant="default" title={t('skills.provenTitle')}>{t('skills.provenBadge')}</Badge>:null}
              </div>
              <Button size="xs" variant={armDrop===text(r.id)?'destructive':'ghost'} className={armDrop===text(r.id)?'':'text-destructive hover:text-destructive'} onClick={()=>drop(r.id)}>
                {armDrop===text(r.id)?t('common.confirmDelete'):t('common.delete')}
              </Button>
            </div>
            <div className="mt-1 text-ink2"><Clamp text={text(r.body)} n={220}/></div>
            <div className="mt-1 font-mono text-[10.5px] text-subtle tabular-nums">
              {t('skills.statsLine', { ok: text(o.completed||0), dev: text(o.completed_with_deviation||0), fail: text(o.failed||0) })}
              {text(b.last_bench_verdict) ? t('skills.lastBench', { v: verdictText(text(b.last_bench_verdict)) }) : ''}
            </div>
            <SkillLoop skillId={text(r.id)} onUsed={reload}/>
          </div>})}
      </SectionBlock>
    </States>
  </div>
}

function SkillLoop({skillId,onUsed}:{skillId:string;onUsed:()=>void}) {
  const { t } = useI18n()
  const [open,setOpen]=useState(false),[what,setWhat]=useState(''),[variant,setVariant]=useState(''),[cases,setCases]=useState(''),[msg,setMsg]=useState(''),[bad,setBad]=useState(false),[busy,setBusy]=useState('')
  const {data:props,reload}=useApi<Row>('/api/v2/skills/proposals')
  const mine=((props?.proposals as Row[]|undefined)||[]).filter(p=>text(p.skill_id)===skillId)
  const propose=async()=>{ if(!what.trim()||!variant.trim()){setBad(true);setMsg(t('skills.needProposalFields'));return}
    setBusy('propose');setBad(false);try{const r=await apiPost<Row>('/api/v2/skills/propose',{skill_id:skillId,what,variant_body:variant});setMsg(t('skills.stagedMsg',{id:text(r.id)}));setWhat('');setVariant('');reload()}catch(e){setBad(true);setMsg(String(e))}setBusy('')}
  const parseCases=()=>cases.split('\n').map(l=>l.split('=>')).filter(p=>p.length===2&&p[0].trim()&&p[1].trim()).map(p=>({task:p[0].trim(),must_include:p[1].trim()}))
  const bench=async(pid:string)=>{ const cs=parseCases(); if(!cs.length){setBad(true);setMsg(t('skills.needCases'));return}
    setBusy(pid);setBad(false);try{const r=await apiPost<Row>('/api/v2/skills/bench',{proposal_id:pid,cases:cs}); const rb=(r.bench||{}) as Row
      setMsg(t('skills.benchResult',{verdict:text(rb.verdict),base:text(rb.base_pass),total:text(rb.total),var:text(rb.var_pass)}));reload()}catch(e){setBad(true);setMsg(String(e))}setBusy('')}
  const apply=async(pid:string,force:boolean)=>{ setBusy(pid);setBad(false);try{await apiPost('/api/v2/skills/apply',{proposal_id:pid,force});setMsg(t('skills.appliedMsg'));reload();onUsed()}catch(e){setBad(true);setMsg(String(e))}setBusy('')}
  const outcome=async(o:string)=>{ setBusy(o);setBad(false);try{await apiPost('/api/v2/skills/outcome',{skill_id:skillId,outcome:o,note:''});setMsg(t('skills.outcomeMsg'))}catch(e){setBad(true);setMsg(String(e))}setBusy('')}
  const verdictCls = (v: string) => {
    if (v === 'improved' || v === 'baseline_clean') return 'text-success'
    if (v === 'regressed' || v === 'baseline_fails') return 'text-destructive'
    if (v === 'no_regression') return 'text-warning'
    return 'text-subtle'
  }
  return <div className="mt-2.5 border-t border-dashed border-border pt-2">
    <Button size="xs" variant="outline" onClick={()=>setOpen(!open)}>{open?t('skills.toggleLoopOpen'):t('skills.toggleLoopClosed')}</Button>
    {open&&<div className="mt-2.5 space-y-2 rounded-[6px] border border-border bg-side-bg/60 p-3">
      <Input uiSize="sm" value={what} onChange={e=>setWhat(e.target.value)} placeholder={t('skills.whatPh')}/>
      <Textarea value={variant} onChange={e=>setVariant(e.target.value)} placeholder={t('skills.variantPh')} className="min-h-[96px] text-xs"/>
      <Textarea value={cases} onChange={e=>setCases(e.target.value)} placeholder={t('skills.casesPh')} className="min-h-[72px] text-xs font-mono"/>
      <div className="flex justify-end">
        <Button size="sm" disabled={busy==='propose'} onClick={propose}>{t('skills.stageBtn')}</Button>
      </div>
      {mine.length>0&&<div className="divide-y divide-border rounded-[6px] border border-border bg-card">
        {mine.map(p=>{ const b=(p.bench||{}) as Row; const pid = text(p.id)
          return <div key={pid} className="space-y-1.5 px-3 py-2 text-xs">
            <div className="flex flex-wrap items-center gap-1.5">
              <Badge variant={p.status==='applied'?'success':'secondary'}>{text(p.status)}</Badge>
              <span className="text-ink">{text(p.what)}</span>
              {text(b.verdict)&&<span className="font-mono text-[11px] tabular-nums text-subtle">
                · bench <b className={verdictCls(text(b.verdict))}>{text(b.verdict)}</b> {text(b.base_pass)}/{text(b.total)}→{text(b.var_pass)}/{text(b.total)}
              </span>}
            </div>
            {p.status==='staged'&&<div className="flex flex-wrap justify-end gap-1.5">
              <Button size="xs" variant="outline" disabled={busy===pid} onClick={()=>bench(pid)}>{t('skills.runBench')}</Button>
              <Button size="xs" disabled={busy===pid} onClick={()=>apply(pid,false)}>{t('skills.applyPass')}</Button>
              <Button size="xs" variant="outline" disabled={busy===pid} onClick={()=>apply(pid,true)}>{t('skills.forceApply')}</Button>
            </div>}
          </div>})}
      </div>}
      <div className="flex flex-wrap items-center justify-end gap-1.5 pt-1">
        <span className="text-[11px] text-subtle">{t('skills.feedbackLabel')}</span>
        {['completed','completed_with_deviation','failed'].map(o=><Button key={o} size="xs" variant="outline" disabled={busy===o} onClick={()=>outcome(o)}>{o==='completed'?t('skills.outcomeCompleted'):o==='completed_with_deviation'?t('skills.outcomeDeviation'):t('skills.outcomeFailed')}</Button>)}
      </div>
    </div>}
    {msg && <InlineAlert variant={bad ? 'error' : 'info'} className="mt-2 py-1.5 text-xs">{msg}</InlineAlert>}
  </div>
}
