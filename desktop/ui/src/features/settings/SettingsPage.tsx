import { MetricStrip, SectionBlock, SegmentedTabs, SettingRow } from '@/components/layout/PageShell'
import { InlineAlert } from '@/components/ui/alert'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Input, Textarea } from '@/components/ui/input'
import { Progress } from '@/components/ui/progress'
import { Switch } from '@/components/ui/switch'
import { cn } from '@/lib/utils'
import { apiGet, apiPost } from '../../api'
import { intlLocale, t, useI18n, type MessageKey } from '../../i18n'
import { Cpu, Sliders, Gauge, Shield, DatabaseBackup, Sparkles, RefreshCw } from 'lucide-react'
import { catalogMeta, metaBadge } from '../../model_catalog'
import { useEffect, useState } from 'react'
import { Sel } from '../../sel'
import { useApi, useArm } from '../../shared'
import { type Row, text } from '../../shared/workspaceHelpers'
import { BackupWizard, NmemImport, SettingsBackup } from '../../wizard'
import { VersionPage } from './VersionPage'

type Intelligence=Record<string,{label:string;description:string;value:boolean}>
type Option={label:string;provider?:string;local?:boolean;size_mb?:number;base_url?:string;model?:string;api_key_masked?:string;api_key?:string;enabled?:boolean;format?:string}
/** 云供应商类型预设：选类型即定协议与端点，免手填猜测（Coding Plan 套餐为 Anthropic Messages 协议） */
const CLOUD_PRESETS: { id: string; label?: string; labelKey?: MessageKey; format: string; base_url: string; models: string[] }[]=[
  {id:'openai',label:'OpenAI',format:'openai',base_url:'https://api.openai.com/v1',models:['gpt-4o-mini','gpt-4o']},
  {id:'anthropic',label:'Anthropic',format:'anthropic',base_url:'https://api.anthropic.com',models:['claude-sonnet-4-20250514']},
  {id:'openrouter',label:'OpenRouter',format:'openai',base_url:'https://openrouter.ai/api/v1',models:['openai/gpt-4o-mini']},
  {id:'deepseek',label:'DeepSeek',format:'openai',base_url:'https://api.deepseek.com',models:['deepseek-chat','deepseek-reasoner']},
  {id:'glm_coding',label:'GLM Coding Plan',format:'anthropic',base_url:'https://open.bigmodel.cn/api/anthropic',models:['glm-5.3']},
  {id:'kimi_coding',label:'Kimi Coding Plan',format:'anthropic',base_url:'https://api.kimi.com/coding',models:['K2.6-code-preview']},
  {id:'bigmodel_api',labelKey:'settings.preset.bigmodel',format:'openai',base_url:'https://open.bigmodel.cn/api/paas/v4',models:['glm-5.3-flash']},
  {id:'custom_openai',labelKey:'settings.preset.customOpenai',format:'openai',base_url:'',models:[]},
  {id:'custom_anthropic',labelKey:'settings.preset.customAnthropic',format:'anthropic',base_url:'',models:[]},
]
const presetLabel=(p:typeof CLOUD_PRESETS[number])=>p.labelKey?t(p.labelKey):(p.label??p.id)
const presetOf=(o:Option)=>CLOUD_PRESETS.find(p=>p.base_url&&p.base_url===o.base_url)||CLOUD_PRESETS.find(p=>p.format===o.format&&p.base_url==='')
type Slot={label:string;desc:string;current:string;options:Record<string,Option>;route_mode?:'cloud'|'local';failover_enabled?:boolean;cloud_order?:string[];background_model?:string}
type TokenLimits={day?:number;week?:number;month?:number}
type Config={ui_locale?:string;content_language?:string;extraction?:{max_per_doc?:number;auto_accept?:number};flags_expire_days?:number;ontology_extra_words?:string[];monthly_token_limit?:number;llm_max_concurrency?:number;token_limits?:TokenLimits;token_price_per_m?:number;automatic_daily_tokens?:number;crystal_run_tokens?:number;agent_run_tokens?:number;distill_per_round?:number;distill_daily_tokens?:number;review_auto_per_round?:number;aging_per_round?:number;wiki_per_round?:number;followup_per_round?:number;_quota?:Row}

function completeSlots(input:Record<string,Slot>):Record<string,Slot> {
  const out={...input}
  out.llm_cloud=out.llm_cloud||{label:t('settings.slot.cloudLabel'),desc:t('settings.slot.cloudDesc'),current:'',options:{}}
  for(const [id,o] of Object.entries(out.llm_cloud.options||{})) out.llm_cloud.options[id]={...o,label:o.label||id,provider:o.provider||'openai_compat'}
  out.llm_cloud.route_mode=out.llm_cloud.route_mode||'cloud';out.llm_cloud.cloud_order=out.llm_cloud.cloud_order||Object.keys(out.llm_cloud.options);out.llm_cloud.failover_enabled=out.llm_cloud.failover_enabled??false
  out.embedding=out.embedding||{label:t('settings.slot.embLabel'),desc:t('settings.slot.embDesc'),current:'llamacpp_qwen3',options:{llamacpp_qwen3:{label:'Qwen3-Embedding-0.6B Q4',provider:'llamacpp',local:true,size_mb:378}}}
  out.rerank=out.rerank||{label:t('settings.slot.rerankLabel'),desc:t('settings.slot.rerankDesc'),current:'none',options:{none:{label:t('settings.slot.rerankNone'),provider:'none'},bge_reranker_onnx:{label:'bge-reranker-base ONNX',provider:'onnx',local:true,size_mb:300}}}
  out.llm_local=out.llm_local||{label:t('settings.slot.localLabel'),desc:t('settings.slot.localDesc'),current:'mlx_qwen3_4b',options:{mlx_qwen3_4b:{label:'Qwen3-4B MLX',provider:'mlx',local:true},none:{label:t('settings.slot.rerankNone'),provider:'none'}}}
  return out
}

function CloudModels({slot,onChange,onTest}:{slot:Slot;onChange:(s:Slot)=>void;onTest:(id:string)=>void}) {
  const { t } = useI18n()
  const order=(slot.cloud_order?.filter(id=>slot.options[id])||[]).concat(Object.keys(slot.options).filter(id=>!slot.cloud_order?.includes(id)))
  const patch=(id:string,v:Partial<Option>)=>onChange({...slot,options:{...slot.options,[id]:{...slot.options[id],...v}}})
  const [health,setHealth]=useState<Record<string,{failures:number;in_cooldown:boolean;cooldown_remaining_secs:number}>>({})
  const [discovered,setDiscovered]=useState<Record<string,string[]>>({})
  const [discMsg,setDiscMsg]=useState(''),[discBad,setDiscBad]=useState(false)
  useEffect(()=>{apiGet<{providers:Record<string,{failures:number;in_cooldown:boolean;cooldown_remaining_secs:number}>}>('/api/v2/llm/health').then(h=>setHealth(h.providers||{})).catch(()=>{})},[])
  const discover=async(id:string)=>{setDiscBad(false);setDiscMsg(t('settings.discovering'));try{const r=await apiGet<{models:(string|{id?:unknown;meta?:unknown})[]}>(`/api/v2/llm/models?provider=${encodeURIComponent(id)}&refresh=1`);const names=(r.models||[]).map(m=>typeof m==='string'?m:(m&&typeof m==='object'&&typeof m.id==='string'?m.id:'')).filter(Boolean);setDiscovered(d=>({...d,[id]:names}));setDiscMsg(t('settings.discovered',{id,n:names.length}))}catch(e){setDiscBad(true);setDiscMsg(t('settings.discoverFail',{id,err:String(e)}))}}
  const add=()=>{const id=`cloud_${Date.now()}`;onChange({...slot,current:slot.current||id,cloud_order:[...order,id],options:{...slot.options,[id]:{label:t('settings.newCloudModel'),provider:'openai_compat',format:'openai',base_url:'',model:'',api_key:'',enabled:true}}})}
  const [armDrop,armDropIt,disarmDrop]=useArm()
  const remove=(id:string)=>{ if(armDrop!==id){armDropIt(id);return} disarmDrop();const options={...slot.options};delete options[id];const next=order.filter(x=>x!==id);onChange({...slot,options,cloud_order:next,current:slot.current===id?(next[0]||''):slot.current})}
  const move=(id:string,d:number)=>{const next=[...order],i=next.indexOf(id),j=i+d;if(j<0||j>=next.length)return;[next[i],next[j]]=[next[j],next[i]];onChange({...slot,cloud_order:next})}
  return <SectionBlock
    title={t('settings.cloudTitle')}
    description={t('settings.cloudDesc')}
    actions={<Button size="sm" variant="outline" onClick={add}>{t('settings.addCloudBtn')}</Button>}
  >
    <SettingRow title={t('settings.routePrefTitle')} description={t('settings.routePrefDesc')}>
      <SegmentedTabs<'cloud' | 'local'>
        size="xs"
        value={(slot.route_mode || 'cloud') as 'cloud' | 'local'}
        onChange={mode => onChange({ ...slot, route_mode: mode })}
        options={[['cloud', t('settings.cloudFirst')], ['local', t('settings.localFirst')]]}
      />
    </SettingRow>
    {slot.route_mode!=='local'&&<SettingRow title={t('settings.failoverTitle')} description={t('settings.failoverDesc')}>
      <Switch checked={!!slot.failover_enabled} onCheckedChange={v=>onChange({...slot,failover_enabled:v})} aria-label={t('settings.failoverAria')} />
    </SettingRow>}
    {slot.route_mode!=='local'&&<SettingRow title={t('settings.bgModelTitle')} description={t('settings.bgModelDesc')}>
      <Sel ariaLabel={t('settings.bgModelAria')} className="w-48 shrink-0 tabular-nums" value={slot.background_model||''}
        onChange={e=>onChange({...slot,background_model:e.target.value})}>
        <option value="">{t('settings.bgModelOff')}</option>
        {Object.entries(slot.options).filter(([,o])=>o.model).map(([id,o])=>
          <option key={id} value={o.model}>{o.label||id} ({o.model})</option>)}
      </Sel>
    </SettingRow>}
    {order.map((id,index)=>{const o=slot.options[id];const isPrimary=slot.current===id;return <article className={cn('space-y-2.5 px-4 py-3 transition-colors', isPrimary && 'bg-primary/[0.04]')} key={id}>
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex flex-wrap items-center gap-1.5 text-xs">
          <Button
            size="xs"
            variant={isPrimary ? 'default' : 'outline'}
            onClick={()=>onChange({...slot,current:id,cloud_order:[id,...order.filter(x=>x!==id)]})}
          >
            {isPrimary ? t('settings.primaryActive') : t('settings.setPrimary')}
          </Button>
          <span className="font-mono text-[11px] text-subtle">{t('settings.rankPrefix', { n: index + 1 })}</span>
          {o.label && <span className="font-medium text-ink">{o.label}</span>}
        </div>
        <div className="flex flex-wrap items-center gap-1.5">
          {health[id]?.in_cooldown&&<Badge variant="warning" title={t('settings.cooldownTitle',{n:health[id].failures})}>{t('settings.cooldownBadge',{mins:Math.ceil(health[id].cooldown_remaining_secs/60)})}</Badge>}
          <Button size="xs" variant="ghost" disabled={index===0} onClick={()=>move(id,-1)}>{t('settings.moveUp')}</Button>
          <Button size="xs" variant="ghost" disabled={index===order.length-1} onClick={()=>move(id,1)}>{t('settings.moveDown')}</Button>
          <Button size="xs" variant={armDrop===id ? 'destructive' : 'outline'} onClick={()=>remove(id)}>{armDrop===id?t('common.confirmDelete'):t('common.delete')}</Button>
        </div>
      </div>
      <div className="grid grid-cols-1 gap-2 sm:grid-cols-2">
        <Sel ariaLabel={t('settings.providerAria')} value={presetOf(o)?.id||''} onChange={e=>{const p=CLOUD_PRESETS.find(x=>x.id===e.target.value);if(!p)return;patch(id,{format:p.format,base_url:p.base_url||(o.base_url||''),model:o.model||p.models[0]||'',label:(!o.label||o.label==='\u65b0\u4e91\u6a21\u578b'||o.label===t('settings.newCloudModel'))?presetLabel(p):o.label})}}>
          <option value="">{t('settings.choosePreset')}</option>
          {CLOUD_PRESETS.map(p=><option key={p.id} value={p.id}>{presetLabel(p)}</option>)}
        </Sel>
        <Input uiSize="sm" className="font-mono" value={o.base_url||''} placeholder={t('settings.baseUrlPh')} onChange={e=>patch(id,{base_url:e.target.value})}/>
        <div className="flex items-center gap-1.5">
          <Input uiSize="sm" className="font-mono" value={o.model||''} list={`models-${id}`} placeholder={t('settings.modelPh')} onChange={e=>patch(id,{model:e.target.value})}/>
          {(()=>{const mm=catalogMeta(o.model||'');return mm?<Badge variant="outline" className="shrink-0" title={t('settings.catalogTitle',{ctx:mm.ctx_window,out:mm.max_output})}>{metaBadge(mm)}</Badge>:null})()}
        </div>
        <datalist id={`models-${id}`}>{[...(discovered[id]||[]),...(presetOf(o)?.models||[])].map(m=><option key={m} value={m}/>)}</datalist>
        <Input uiSize="sm" className="font-mono" type="password" value={o.api_key||''} placeholder={o.api_key_masked?t('settings.apiKeySaved',{masked:o.api_key_masked}):'API Key'} onChange={e=>patch(id,{api_key:e.target.value})}/>
      </div>
      <div className="flex flex-wrap items-center gap-1.5">
        <Button size="xs" variant="outline" onClick={()=>onTest(id)}>{t('settings.testModelBtn')}</Button>
        <Button size="xs" variant="ghost" onClick={()=>discover(id)}>{t('settings.fetchModelsBtn')}</Button>
      </div>
    </article>})}
    {discMsg&&<div className="px-4 py-2.5"><InlineAlert variant={discBad ? 'error' : 'info'} className="py-1.5 text-xs">{discMsg}</InlineAlert></div>}
  </SectionBlock>
}

function LocalLlmInstall() {
  const { t } = useI18n()
  const {data,reload}=useApi<{status?:string;error?:string;path?:string;incomplete_removed?:number}>('/api/local_llm/status')
  const [msg,setMsg]=useState(''),[bad,setBad]=useState(false)
  useEffect(()=>{if(data?.status!=='running')return;const timer=setInterval(reload,2000);return()=>clearInterval(timer)},[data?.status,reload])
  const start=async()=>{setBad(false);setMsg(t('settings.localDownloadStart'));try{const r=await apiPost<{ok?:boolean;error?:string}>('/api/local_llm/download',{});if(r.ok){setMsg(t('settings.localDownloadingMsg'))}else{setBad(true);setMsg(text(r.error)||t('settings.localStartFail'))}setTimeout(reload,500)}catch(e){setBad(true);setMsg(String(e))}}
  return <SectionBlock
    title={t('settings.localTitle')}
    description={t('settings.localDesc')}
    padded
    bodyClassName="space-y-2.5"
    actions={<Badge variant={data?.status==='done'?'success':data?.status==='running'?'warning':data?.status==='failed'?'destructive':'secondary'}>
      {data?.status==='done'?t('settings.localStatusDone'):data?.status==='running'?t('settings.localStatusRunning'):data?.status==='failed'?t('settings.localStatusFailed'):t('settings.localStatusIdle')}
    </Badge>}
  >
    <div className="flex flex-wrap items-center gap-2">
      {data?.status!=='done'&&data?.status!=='running'&&<Button size="sm" onClick={start}>{t('settings.downloadLocalBtn')}</Button>}
      {data?.status==='done'&&data?.path&&<span className="font-mono text-[11px] text-subtle">{t('settings.localPath', { path: data.path })}</span>}
    </div>
    {data?.error&&<InlineAlert variant="error" className="py-1.5 text-xs">{data.error}{data.incomplete_removed?t('settings.localCleaned',{n:data.incomplete_removed}):''}</InlineAlert>}
    {msg&&<InlineAlert variant={bad ? 'error' : 'info'} className="py-1.5 text-xs">{msg}</InlineAlert>}
  </SectionBlock>
}

function AccountCard() {
  const { t } = useI18n()
  const { data: sess, reload } = useApi<{ sessions: { id: string; name: string; user: string; created: number; last: number; expires: number }[] }>('/api/auth/sessions')
  const { data: cli } = useApi<{ user: string; masked: string }>('/api/auth/cli_token')
  const [oldP, setOldP] = useState(''), [newP, setNewP] = useState(''), [newP2, setNewP2] = useState(''), [msg, setMsg] = useState(''), [bad, setBad] = useState(false)
  const [arm, armIt, disarm] = useArm()
  const [newCli, setNewCli] = useState('')
  const call = async (path: string, body: unknown, ok: string) => {
    setBad(false)
    try {
      const r = await apiPost<{ ok?: boolean; error?: string; token?: string; note?: string }>(path, body)
      if (r.ok === false) throw new Error(r.error || t('common.operationFailed'))
      setMsg([ok, r.note].filter(Boolean).join(' · '))
      reload()
      return r
    } catch (e) { setBad(true); setMsg(e instanceof Error ? e.message : String(e)); return null }
  }
  const changePw = async () => {
    if (newP.length < 8) { setBad(true); setMsg(t('auth.passTooShort')); return }
    if (newP !== newP2) { setBad(true); setMsg(t('auth.passMismatch')); return }
    const r = await call('/api/auth/password', { old: oldP, new: newP }, t('settings.accountPwChanged'))
    if (r?.ok) { setOldP(''); setNewP(''); setNewP2('') }
  }
  const resetCli = async () => {
    if (arm !== 'cli') { armIt('cli'); return }
    disarm()
    const r = await call('/api/auth/cli_token', { reset: true }, t('settings.accountCliReset'))
    if (r?.token) setNewCli(r.token)
  }
  const loc = intlLocale()
  const fmt = (ts?: number) => ts ? new Date(ts * 1000).toLocaleString(loc) : '—'
  return <SectionBlock
    title={t('settings.accountTitle')}
    description={t('settings.accountDesc')}
  >
    <div className="space-y-2 px-4 py-3">
      <div className="text-[12.5px] font-medium text-ink">{t('settings.accountChangePw')}</div>
      <div className="flex flex-wrap items-center gap-2">
        <Input uiSize="sm" type="password" value={oldP} onChange={e => setOldP(e.target.value)} placeholder={t('settings.accountOldPwPh')} className="w-32" />
        <Input uiSize="sm" type="password" value={newP} onChange={e => setNewP(e.target.value)} placeholder={t('settings.accountNewPwPh')} className="w-36" />
        <Input uiSize="sm" type="password" value={newP2} onChange={e => setNewP2(e.target.value)} placeholder={t('settings.accountConfirmPwPh')} className="w-36" />
        <Button size="sm" disabled={!oldP || !newP} onClick={changePw}>{t('settings.accountChangeBtn')}</Button>
      </div>
    </div>
    <div className="space-y-2 px-4 py-3">
      <div className="text-[12.5px] font-medium text-ink">{t('settings.accountSessionsTitle', { n: (sess?.sessions ?? []).length })}</div>
      <div className="space-y-1.5">
        {(sess?.sessions ?? []).length === 0 && <div className="text-xs text-subtle">{t('settings.accountNoSessions')}</div>}
        {(sess?.sessions ?? []).map(x => <div key={x.id} className="flex flex-wrap items-center gap-2 text-xs">
          <Badge variant="secondary">{x.name}</Badge>
          <span className="text-subtle">{t('settings.accountSessionMeta', { user: x.user, last: fmt(x.last), exp: fmt(x.expires) })}</span>
          <Button size="xs" variant="outline" onClick={() => call('/api/auth/session_revoke', { id: x.id }, t('settings.accountKicked', { name: x.name }))}>{t('settings.accountKickBtn')}</Button>
        </div>)}
      </div>
    </div>
    <div className="space-y-2 px-4 py-3">
      <div className="text-[12.5px] font-medium text-ink">{t('settings.accountCliTitle')}</div>
      <div className="flex flex-wrap items-center gap-2 text-xs">
        <span className="text-subtle">{t('settings.accountCliCurrent')}<code className="font-mono text-ink">{cli?.masked || '—'}</code> {t('settings.accountCliHint')}</span>
        <Button size="sm" variant={arm === 'cli' ? 'destructive' : 'outline'} onClick={resetCli}>{arm === 'cli' ? t('settings.accountConfirmReset') : t('settings.accountResetBtn')}</Button>
      </div>
      {newCli && <InlineAlert variant="info" className="py-2 text-xs">
        {t('settings.accountNewCli')}<code className="font-mono font-semibold">{newCli}</code>{t('settings.accountNewCliTail')}
      </InlineAlert>}
    </div>
    {msg && <div className="px-4 py-2.5"><InlineAlert variant={bad ? 'error' : 'info'} className="py-1.5 text-xs">{msg}</InlineAlert></div>}
  </SectionBlock>
}

function TokenBudgetCard({ cfg, patchCfg }: { cfg: Config; patchCfg: (k: keyof Config, v: unknown) => void }) {
  const { t } = useI18n()
  const { data: b } = useApi<Row>('/api/v2/token_budget')
  const lim: TokenLimits = cfg.token_limits ?? {}
  const win = (k: string): Row | undefined => (b?.windows as Record<string, Row> | undefined)?.[k]
  const loc = intlLocale()
  const fmt = (n: unknown) => Number(n ?? 0).toLocaleString(loc)
  const blocked = typeof b?.blocked === 'string' ? b.blocked : ''
  const ad = b?.automatic_day as Row | undefined
  const adPct = Number(ad?.cap) > 0 ? Math.min(100, Math.round(Number(ad?.used) * 100 / Number(ad?.cap))) : 0
  const adBlocked = typeof ad?.blocked === 'string' && ad.blocked ? true : false
  return <SectionBlock
    title={t('settings.budgetTitle')}
    description={t('settings.budgetDesc')}
    actions={blocked ? <Badge variant="destructive">{t('settings.budgetBlocked')}</Badge> : <Badge variant="success">{t('settings.budgetOk')}</Badge>}
  >
    {blocked && <div className="px-4 py-2.5"><InlineAlert variant="error" className="py-1.5 text-xs">{blocked}</InlineAlert></div>}
    {([['day', 'settings.winDay'], ['week', 'settings.winWeek'], ['month', 'settings.winMonth']] as const).map(([k, labelKey]) => {
      const label = t(labelKey)
      const w = win(k)
      const pct = Number(w?.pct ?? 0)
      const cost = Number(w?.cost_cny ?? 0).toFixed(2)
      return <SettingRow key={k} title={t('settings.winTitle', { label })} description={t('settings.winDesc', { used: fmt(w?.used), cap: fmt(w?.cap), pct, cost })}>
        <div className="flex items-center gap-2">
          <Progress value={pct} className={cn('w-20 shrink-0', pct >= 90 && '[&>div]:bg-destructive')} />
          <Input uiSize="sm" type="number" className="w-36 shrink-0 tabular-nums" aria-label={t('settings.winAria', { label })}
            value={Number(lim[k] ?? w?.cap ?? 0)}
            onChange={e => patchCfg('token_limits', { ...lim, [k]: Math.max(0, +e.target.value) })} />
        </div>
      </SettingRow>
    })}
    <SettingRow title={t('settings.priceTitle')} description={t('settings.priceDesc')}>
      <Input uiSize="sm" type="number" step="0.1" min="0" className="w-36 shrink-0 tabular-nums" aria-label={t('settings.priceTitle')}
        value={Number(cfg.token_price_per_m ?? 8)}
        onChange={e => { const n = +e.target.value; if (!Number.isNaN(n)) patchCfg('token_price_per_m', Math.max(0, n)) }} />
    </SettingRow>
    <SettingRow
      title={t('settings.autoPoolTitle')}
      description={`${t('settings.autoPoolDesc')}${ad ? t('settings.autoPoolUsed', { used: fmt(ad.used), cap: fmt(ad.cap), pct: adPct, blocked: adBlocked ? t('settings.autoPoolBlocked') : '' }) : ''}`}
    >
      <div className="flex items-center gap-2">
        {ad && <Progress value={adPct} className={cn('w-20 shrink-0', adPct >= 90 && '[&>div]:bg-destructive')} />}
        <Input uiSize="sm" type="number" className="w-36 shrink-0 tabular-nums" aria-label={t('settings.autoPoolAria')}
          value={Number(cfg.automatic_daily_tokens ?? 300000)}
          onChange={e => patchCfg('automatic_daily_tokens', Math.max(0, +e.target.value))} />
      </div>
    </SettingRow>
    <SettingRow title={t('settings.crystalCapTitle')} description={t('settings.crystalCapDesc')}>
      <Input uiSize="sm" type="number" className="w-36 shrink-0 tabular-nums" aria-label={t('settings.crystalCapAria')}
        value={Number(cfg.crystal_run_tokens ?? 100000)}
        onChange={e => patchCfg('crystal_run_tokens', Math.max(0, +e.target.value))} />
    </SettingRow>
    <SettingRow title={t('settings.distillCapTitle')} description={t('settings.distillCapDesc')}>
      <Input uiSize="sm" type="number" className="w-36 shrink-0 tabular-nums" aria-label={t('settings.distillCapAria')}
        value={Number(cfg.distill_daily_tokens ?? 100000)}
        onChange={e => patchCfg('distill_daily_tokens', Math.max(0, +e.target.value))} />
    </SettingRow>
    <SettingRow title={t('settings.agentCapTitle')} description={t('settings.agentCapDesc')}>
      <Input uiSize="sm" type="number" className="w-36 shrink-0 tabular-nums" aria-label={t('settings.agentCapAria')}
        value={Number(cfg.agent_run_tokens ?? 200000)}
        onChange={e => patchCfg('agent_run_tokens', Math.max(0, +e.target.value))} />
    </SettingRow>
    <p className="m-0 px-4 py-2.5 text-[11.5px] text-subtle">{t('settings.budgetFooter')}</p>
  </SectionBlock>
}

function AutomationPaceCard({ cfg, patchCfg }: { cfg: Config; patchCfg: (k: keyof Config, v: unknown) => void }) {
  const { t } = useI18n()
  const rows: [keyof Config, MessageKey, MessageKey, number][] = [
    ['distill_per_round', 'settings.pace.distill', 'settings.pace.distillDesc', 5],
    ['review_auto_per_round', 'settings.pace.review', 'settings.pace.reviewDesc', 10],
    ['aging_per_round', 'settings.pace.aging', 'settings.pace.agingDesc', 20],
    ['wiki_per_round', 'settings.pace.wiki', 'settings.pace.wikiDesc', 6],
    ['followup_per_round', 'settings.pace.followup', 'settings.pace.followupDesc', 5],
  ]
  return <SectionBlock
    title={t('settings.paceTitle')}
    description={t('settings.paceDesc')}
  >
    {rows.map(([k, labelKey, descKey, dft]) => <SettingRow key={String(k)} title={t(labelKey)} description={t(descKey)}>
      <Input uiSize="sm" type="number" min="0" className="w-36 shrink-0 tabular-nums" aria-label={t(labelKey)}
        value={Number(cfg[k] ?? dft)}
        onChange={e => patchCfg(k, Math.max(0, +e.target.value))} />
    </SettingRow>)}
    <p className="m-0 px-4 py-2.5 text-[11.5px] text-subtle">{t('settings.paceFooter')}</p>
  </SectionBlock>
}

export type SettingsSection = 'intel' | 'models' | 'budget' | 'strategy' | 'account' | 'backup' | 'version'

const SETTINGS_NAV: { id: SettingsSection; labelKey: MessageKey; icon: React.ComponentType<{ className?: string }> }[] = [
  { id: 'intel', labelKey: 'settings.nav.intel', icon: Sparkles },
  { id: 'models', labelKey: 'settings.nav.models', icon: Cpu },
  { id: 'budget', labelKey: 'settings.nav.budget', icon: Gauge },
  { id: 'strategy', labelKey: 'settings.nav.strategy', icon: Sliders },
  { id: 'account', labelKey: 'settings.nav.account', icon: Shield },
  { id: 'backup', labelKey: 'settings.nav.backup', icon: DatabaseBackup },
  { id: 'version', labelKey: 'settings.nav.version', icon: RefreshCw },
]

export function SettingsPage({ initialSection = 'intel', sectionKey = 0 }: { initialSection?: SettingsSection; sectionKey?: number }) {
  const { t, locale, setLocale } = useI18n()
  const [section, setSection] = useState<SettingsSection>(initialSection)
  const [cfg,setCfg]=useState<Config|null>(null),[intel,setIntel]=useState<Intelligence>({}),[slots,setSlots]=useState<Record<string,Slot>>({}),[stats,setStats]=useState<Row>({}),[msg,setMsg]=useState(''),[saveBad,setSaveBad]=useState(false)
  const [saved,setSaved]=useState<{intel:Intelligence;slots:Record<string,Slot>;cfg:Config}|null>(null)
  const [busy,setBusy]=useState(false)
  useEffect(() => { setSection(initialSection) }, [initialSection, sectionKey])
  useEffect(()=>{Promise.all([apiGet<Config>('/api/config'),apiGet<Record<string,Slot>>('/api/model_slots'),apiGet<Intelligence>('/api/intelligence'),apiGet<Row>('/api/stats')]).then(([c,s,i,st])=>{const models=completeSlots(s);setCfg(c);setSlots(models);setIntel(i);setStats(st);setSaved({cfg:c,slots:models,intel:i});setMsg('');setSaveBad(false)}).catch(e=>{setSaveBad(true);setMsg(String(e))})},[])
  const patchCfg=(key:keyof Config,v:unknown)=>{setCfg(c=>c?{...c,[key]:v}:c)}
  const current = { intel, slots, cfg }
  const changed = (['intel', 'slots', 'cfg'] as const).filter(key => {
    const value = current[key]
    return saved && value && Object.keys(value).length > 0
      && value !== saved[key] && JSON.stringify(value) !== JSON.stringify(saved[key])
  })
  const save=async()=>{
    if(!cfg || busy || !saved || !changed.length) return
    setBusy(true);setSaveBad(false);setMsg(t('common.saving'))
    const steps = {
      intel: { label:t('settings.stepIntel'), run:()=>apiPost('/api/intelligence',Object.fromEntries(Object.entries(intel).map(([k,v])=>[k,v.value]))) },
      slots: { label:t('settings.stepSlots'), run:()=>apiPost('/api/model_slots_save',slots) },
      cfg: { label:t('settings.stepConfig'), run:()=>apiPost('/api/config',{...cfg,ui_locale:cfg.ui_locale??locale}) },
    }
    let done=0
    for(const key of changed){
      const {label,run}=steps[key]
      try {
        await run()
        // Record only the submitted snapshot. Later edits and failed steps stay pending.
        setSaved(prev=>prev && {...prev,[key]:current[key]})
        done++
      } catch(e) {
        setSaveBad(true);setMsg(t('settings.savePartialFail',{err:e instanceof Error?e.message:String(e),done,total:changed.length,step:label}));setBusy(false);return
      }
    }
    setSaveBad(false);setMsg(t('settings.saveAllOk'));setBusy(false)
  }
  const test=async(sk:string,ok:string)=>{setSaveBad(false);setMsg(t('settings.testingModel'));try{const o=slots[sk].options[ok];const r=await apiPost<Row>('/api/model_test',{slot:sk,option:ok,base_url:o.base_url,model:o.model,api_key:o.api_key||'',format:o.format||''});setMsg(text(r.reply||t('settings.testModelOk')))}catch(e){setSaveBad(true);setMsg(String(e))}}
  const showSaveBar = cfg !== null && (section === 'intel' || section === 'models' || section === 'budget' || section === 'strategy')
  const needsCfg = section !== 'version'
  return <div className="flex flex-1 min-h-0 flex-col md:flex-row bg-background">
    <aside aria-label={t('settings.navAria')} className="hidden md:flex w-[192px] shrink-0 flex-col gap-0.5 border-r border-border bg-card/30 px-2.5 py-4">
      <div className="px-2 pb-2 text-[11px] font-medium uppercase tracking-wider text-subtle">{t('settings.sidebarTitle')}</div>
      {SETTINGS_NAV.map(n => {
        const Icon = n.icon
        const active = section === n.id
        return <button
          key={n.id}
          type="button"
          onClick={() => setSection(n.id)}
          className={cn(
            'flex items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-[12.5px] transition-colors',
            active ? 'bg-card2 font-medium text-ink shadow-[inset_0_0_0_1px_var(--border)]' : 'text-ink2 hover:bg-card2/50 hover:text-ink',
          )}
        >
          <Icon className="size-3.5 shrink-0 opacity-80" />
          <span className="truncate">{t(n.labelKey)}</span>
        </button>
      })}
    </aside>
    <div className="flex md:hidden shrink-0 items-center border-b border-border bg-card/40 px-3 py-2 overflow-x-auto">
      <SegmentedTabs
        value={section}
        onChange={setSection}
        options={SETTINGS_NAV.map(n => ({ value: n.id, label: t(n.labelKey) }))}
      />
    </div>
    <div className="flex min-h-0 min-w-0 flex-1 flex-col">
      <div className="flex-1 overflow-y-auto px-4 py-5 md:px-7">
        <div className="mx-auto max-w-3xl space-y-6">
          {needsCfg && !cfg && (
            <div className="flex min-h-[240px] items-center justify-center p-6 text-sm text-subtle">
              {saveBad ? <InlineAlert variant="error">{msg}</InlineAlert> : (msg || t('common.loading'))}
            </div>
          )}
          {cfg && section === 'intel' && <>
            <SectionBlock title={t('settings.langTitle')} description={t('settings.langDesc')}>
              <SettingRow title={t('settings.langTitle')} description={t('settings.langDesc')}>
                <SegmentedTabs<'en' | 'zh-CN'>
                  size="xs"
                  value={locale}
                  onChange={next => { setLocale(next); patchCfg('ui_locale', next) }}
                  options={[['en', t('settings.langEn')], ['zh-CN', t('settings.langZh')]]}
                />
              </SettingRow>
              <SettingRow title={t('settings.contentLangTitle')} description={t('settings.contentLangDesc')}>
                <SegmentedTabs<'auto' | 'en' | 'zh-CN'>
                  size="xs"
                  value={cfg.content_language === 'en' ? 'en' : (cfg.content_language && /^zh/i.test(cfg.content_language) ? 'zh-CN' : 'auto')}
                  onChange={v => patchCfg('content_language', v)}
                  options={[['auto', t('settings.contentLangAuto')], ['en', t('settings.langEn')], ['zh-CN', t('settings.langZh')]]}
                />
              </SettingRow>
            </SectionBlock>
            <SectionBlock title={t('settings.intelTitle')} description={t('settings.intelDesc')}>
              {Object.entries(intel).map(([k,v])=><SettingRow key={k} title={v.label} description={v.description}>
                <Switch checked={v.value} onCheckedChange={checked=>{setIntel(x=>({...x,[k]:{...v,value:checked}}))}} aria-label={v.label} />
              </SettingRow>)}
            </SectionBlock>
          </>}
          {cfg && section === 'models' && <>
            {slots.llm_cloud&&<CloudModels slot={slots.llm_cloud} onChange={slot=>{setSlots(s=>({...s,llm_cloud:slot}))}} onTest={id=>test('llm_cloud',id)}/>}
            <LocalLlmInstall/>
            {Object.entries(slots).filter(([sk])=>sk!=='llm_cloud').map(([sk,slot])=><SectionBlock key={sk} title={slot.label||sk} description={slot.desc}>
              {Object.entries(slot.options).map(([ok,o])=>{const selected = slot.current === ok
                return <div className="flex flex-wrap items-center justify-between gap-2 px-4 py-2.5 transition-colors hover:bg-card2/30" key={ok}>
                  <button
                    type="button"
                    role="radio"
                    aria-checked={selected}
                    onClick={()=>{setSlots(s=>({...s,[sk]:{...slot,current:ok}}))}}
                    className="inline-flex min-w-0 flex-1 cursor-pointer items-center gap-2.5 text-left text-xs text-ink"
                  >
                    <span className={cn('inline-flex size-3.5 shrink-0 items-center justify-center rounded-full border', selected ? 'border-primary' : 'border-line-strong')}>
                      {selected && <span className="size-2 rounded-full bg-primary" />}
                    </span>
                    <span className="font-medium text-ink">{o.label||ok}</span>
                    <span className="text-subtle">{o.local?t('settings.optLocal'):o.provider?t('settings.optCloud'):''} {o.size_mb?`· ${Math.round(o.size_mb)}MB`:''}</span>
                    {selected && <Badge variant="secondary">{t('settings.optCurrent')}</Badge>}
                  </button>
                  {sk==='embedding'&&ok==='llamacpp_qwen3'&&<Button size="xs" variant="outline" onClick={()=>test(sk,ok)}>{t('settings.optTest')}</Button>}
                </div>})}
            </SectionBlock>)}
          </>}
          {cfg && section === 'budget' && <>
            <TokenBudgetCard cfg={cfg} patchCfg={patchCfg} />
            <AutomationPaceCard cfg={cfg} patchCfg={patchCfg} />
          </>}
          {cfg && section === 'strategy' && <>
            <SectionBlock title={t('settings.strategyTitle')} description={t('settings.strategyDesc')}>
              <SettingRow title={t('settings.maxPerDocTitle')} description={t('settings.maxPerDocDesc')}>
                <Input uiSize="sm" type="number" className="w-32 tabular-nums" value={cfg.extraction?.max_per_doc??4} onChange={e=>patchCfg('extraction',{...cfg.extraction,max_per_doc:+e.target.value})}/>
              </SettingRow>
              <SettingRow title={t('settings.autoAcceptTitle')} description={t('settings.autoAcceptDesc')}>
                <Input uiSize="sm" type="number" step="0.05" className="w-32 tabular-nums" value={cfg.extraction?.auto_accept??.75} onChange={e=>patchCfg('extraction',{...cfg.extraction,auto_accept:+e.target.value})}/>
              </SettingRow>
              <SettingRow title={t('settings.flagsExpireTitle')} description={t('settings.flagsExpireDesc')}>
                <Input uiSize="sm" type="number" className="w-32 tabular-nums" value={cfg.flags_expire_days??30} onChange={e=>patchCfg('flags_expire_days',+e.target.value)}/>
              </SettingRow>
              <SettingRow title={t('settings.concurrencyTitle')} description={t('settings.concurrencyDesc')}>
                <Input uiSize="sm" type="number" min="1" max="10" className="w-32 tabular-nums" value={cfg.llm_max_concurrency??4} onChange={e=>patchCfg('llm_max_concurrency',+e.target.value)}/>
              </SettingRow>
              <div className="space-y-2 px-4 py-3">
                <div className="text-[12.5px] font-medium text-ink">{t('settings.extraWordsTitle')}</div>
                <Textarea rows={4} className="text-xs font-mono" value={(cfg.ontology_extra_words||[]).join('\n')} onChange={e=>patchCfg('ontology_extra_words',e.target.value.split('\n').map(x=>x.trim()).filter(Boolean))}/>
                <p className="m-0 text-[11.5px] text-subtle">{t('settings.extraWordsDesc')}</p>
              </div>
            </SectionBlock>
            <div className="space-y-2">
              <div className="flex flex-wrap items-baseline justify-between gap-2 px-0.5">
                <h3 className="m-0 text-xs font-semibold text-ink">{t('settings.sysStatusTitle')}</h3>
                <span className="text-[11.5px] text-subtle">{t('settings.sysStatusDesc')}</span>
              </div>
              <MetricStrip items={[
                { label: t('settings.statEntities'), value: text(stats.entities||'—') },
                { label: t('settings.statRelations'), value: text(stats.relations||'—') },
                { label: t('settings.statCorpus'), value: text(stats.corpus_files||'—') },
                { label: t('settings.statTokens'), value: Number(stats.llm&&typeof stats.llm==='object'?(stats.llm as Row).month_tokens:0).toLocaleString(intlLocale()) },
              ]} />
            </div>
          </>}
          {cfg && section === 'account' && <AccountCard/>}
          {cfg && section === 'backup' && <div className="space-y-6">
            <BackupWizard />
            <CapsuleExportCard />
            <NmemImport />
            <SettingsBackup />
          </div>}
          {section === 'version' && <VersionPage onOpenBackup={() => setSection('backup')} />}
        </div>
      </div>
      {showSaveBar && <div className="shrink-0 border-t border-border bg-card/85 backdrop-blur px-4 py-2.5 md:px-7">
        <div className="mx-auto flex max-w-3xl flex-wrap items-center justify-between gap-2">
          <div className="min-w-0 flex-1 text-xs">
            {msg
              ? <InlineAlert variant={saveBad ? 'error' : busy ? 'info' : 'success'} className="py-1.5 text-xs">{msg}</InlineAlert>
              : <span className="text-subtle">{t('settings.saveHint')}</span>}
          </div>
          <Button size="sm" disabled={busy || !changed.length} onClick={save}>{busy?t('common.saving'):t('settings.saveAllBtn')}</Button>
        </div>
      </div>}
    </div>
  </div>
}

function CapsuleExportCard() {
  const { t } = useI18n()
  const [space, setSpace] = useState('default')
  const [outPath, setOutPath] = useState('')
  const [busy, setBusy] = useState(false)
  const [msg, setMsg] = useState('')
  const [bad, setBad] = useState(false)
  const runExport = async () => {
    setBusy(true); setMsg(''); setBad(false)
    try {
      const payload: Record<string, string> = { space: space.trim() || 'default' }
      if (outPath.trim()) payload.out = outPath.trim()
      const r = await apiPost<{
        ok?: boolean
        space?: string
        out?: string
        counts?: { memories?: number; chunks?: number; entities?: number; relations?: number }
        error?: string
      }>('/api/v2/export/capsule', payload)
      if (!r?.ok) {
        setBad(true)
        setMsg(t('settings.capsuleExportFail', { err: r?.error ?? 'unknown' }))
      } else {
        setMsg(t('settings.capsuleExportOk', {
          space: r.space ?? payload.space,
          out: r.out ?? '',
          m: r.counts?.memories ?? 0,
          c: r.counts?.chunks ?? 0,
          e: r.counts?.entities ?? 0,
          r: r.counts?.relations ?? 0,
        }))
      }
    } catch (e) {
      setBad(true)
      setMsg(t('settings.capsuleExportFail', { err: String(e) }))
    } finally {
      setBusy(false)
    }
  }
  return (
    <SectionBlock title={t('settings.capsuleTitle')} description={t('settings.capsuleDesc')} padded>
      <div className="flex flex-wrap items-center gap-2">
        <Input
          uiSize="sm"
          className="w-40 font-mono text-xs"
          placeholder={t('settings.capsuleSpacePh')}
          value={space}
          onChange={e => setSpace(e.target.value)}
        />
        <Input
          uiSize="sm"
          className="min-w-0 flex-1 font-mono text-xs"
          placeholder={t('settings.capsuleOutPh')}
          value={outPath}
          onChange={e => setOutPath(e.target.value)}
        />
        <Button size="sm" disabled={busy} onClick={() => void runExport()}>
          {busy ? t('settings.capsuleExporting') : t('settings.capsuleExportBtn')}
        </Button>
      </div>
      {msg && (
        <div className="mt-2.5">
          <InlineAlert variant={bad ? 'error' : 'success'} onDismiss={() => setMsg('')}>{msg}</InlineAlert>
        </div>
      )}
    </SectionBlock>
  )
}
