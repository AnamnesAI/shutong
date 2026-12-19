// BE/FE-CONN-01 / ：连接中心——连接卡状态机 + 能力 + 心跳/积压/错误 + doctor 修复建议
import { useEffect, useState } from 'react'
import { AlertTriangle, CircleCheck } from 'lucide-react'
import { apiGet, apiPost } from './api'
import { RemoteAccess } from './workspace'
import { useApi, useArm, States } from './shared'
import { Button } from '@/components/ui/button'
import { Badge } from '@/components/ui/badge'
import { Input } from '@/components/ui/input'
import { InlineAlert } from '@/components/ui/alert'
import { Checkbox } from '@/components/ui/switch'
import { SectionBlock } from '@/components/layout/PageShell'
import { Sel } from './sel'
import { useI18n, type MessageKey } from './i18n'

type Row = Record<string, any>
const text = (v: unknown) => String(v ?? '')

const STATUS_KEYS: Record<string, MessageKey> = {
  detected: 'conn.status.detected',
  installed: 'conn.status.installed',
  connected: 'conn.status.connected',
  auth_expired: 'conn.status.auth_expired',
  degraded: 'conn.status.degraded',
  needs_upgrade: 'conn.status.needs_upgrade',
}
// 纯展示映射（不含逻辑）：连接状态 → Badge 语义变体
const STATUS_BADGE: Record<string, 'success' | 'secondary' | 'default' | 'warning' | 'destructive'> = {
  detected: 'secondary', installed: 'secondary', connected: 'success',
  auth_expired: 'warning', degraded: 'destructive', needs_upgrade: 'warning',
}

function Doctor() {
  const { t } = useI18n()
  const statusLabel = (s: string) => (STATUS_KEYS[s] ? t(STATUS_KEYS[s]) : s)
  const [rows, setRows] = useState<Row[] | null>(null), [msg, setMsg] = useState(''), [bad, setBad] = useState(false), [busy, setBusy] = useState(false)
  const run = async () => {
    setBusy(true); setBad(false); setMsg(t('conn.diagnosing'))
    try { const r = await apiGet<Row>('/api/v2/integrations/doctor'); setRows(r.checks); setMsg('') }
    catch (e) { setBad(true); setMsg(String(e)) }
    setBusy(false)
  }
  return <SectionBlock
    title={t('conn.doctorTitle')}
    description={t('conn.doctorDesc')}
    actions={<Button size="sm" variant="outline" disabled={busy} onClick={run}>{t('conn.doctorRun')}</Button>}
  >
    {msg && <div className="px-4 py-2.5"><InlineAlert variant={bad ? 'error' : 'info'} className="py-1.5 text-xs">{msg}</InlineAlert></div>}
    {rows ? rows.map(c => <div key={text(c.instance)} className="px-4 py-2.5 text-xs hover:bg-card2/30 transition-colors">
      <div className="flex flex-wrap items-center gap-2">
        <b className="text-ink">{text(c.instance)}</b>
        <Badge variant={STATUS_BADGE[text(c.status)] ?? 'secondary'}>{statusLabel(text(c.status))}</Badge>
        {c.ok ? <CircleCheck size={13} className="text-success" /> : <AlertTriangle size={13} className="text-warning" />}
      </div>
      {text(c.advice) && <div className={`mt-1 text-xs ${c.ok ? 'text-subtle' : 'text-warning'}`}>{t('conn.doctorAdvice', { advice: text(c.advice) })}</div>}
    </div>) : !msg && <div className="px-4 py-4 text-center text-xs text-subtle">{t('conn.doctorEmpty')}</div>}
  </SectionBlock>
}


// 访问身份管理——每身份一把 key（key↔user↔{role,spaces[]}）；用户 key 仅可访问远程 API 面
type RemoteUser = { name: string; role: string; spaces: string[]; retrieval_mode: string; enabled: boolean; key_masked: string; key_created_at?: string }
const ROLE_KEYS: Record<string, MessageKey> = {
  owner: 'conn.role.owner',
  editor: 'conn.role.editor',
  viewer: 'conn.role.viewer',
}
function RemoteUsersCard() {
  const { t } = useI18n()
  const roleLabel = (r: string) => (ROLE_KEYS[r] ? t(ROLE_KEYS[r]) : r)
  const { data: usersRaw, reload } = useApi<RemoteUser[]>('/api/v2/remote/users')
  const users = Array.isArray(usersRaw) ? usersRaw : []
  const { data: spaces } = useApi<{ id: string; name: string }[]>('/api/spaces')
  const [msg, setMsg] = useState(''), [bad, setBad] = useState(false)
  const [arm, armIt, disarm] = useArm()
  const [name, setName] = useState(''), [role, setRole] = useState('viewer')
  const [spaceSel, setSpaceSel] = useState<string[]>([]), [mode, setMode] = useState('merged')
  const call = async (path: string, body: unknown, ok: string) => {
    setBad(false)
    try {
      const r = await apiPost<{ ok?: boolean; error?: string; key_masked?: string }>(path, body)
      if (r && (r as { ok?: boolean }).ok === false) throw new Error((r as { error?: string }).error || t('common.operationFailed'))
      setMsg(ok); reload()
    } catch (e) { setBad(true); setMsg(e instanceof Error ? e.message : String(e)) }
  }
  const twoStep = (key: string, act: () => void) => {
    if (arm !== key) { armIt(key); return }
    disarm(); act()
  }
  const create = () => {
    if (!name.trim() || !spaceSel.length) { setBad(true); setMsg(t('conn.userNeedFields')); return }
    void call('/api/v2/remote/users', { name: name.trim(), role, spaces: spaceSel, retrieval_mode: mode },
      t('conn.userCreated', { name: name.trim() }))
      .then(() => { setName(''); setSpaceSel([]) })
  }
  // 配对链接直接展示（响应 url 落地可见+复制+倒计时——旧版只提示不展示，链接白生成）
  const [pairUrl, setPairUrl] = useState(''), [pairLeft, setPairLeft] = useState(0), [pairFor, setPairFor] = useState('')
  const pair = async (u: RemoteUser) => {
    setBad(false)
    try {
      const r = await apiPost<{ ok?: boolean; error?: string; url?: string; expires_in?: number }>('/api/v2/remote_pair', { user: u.name })
      if (r.ok === false) throw new Error(r.error || t('conn.pairGenFailed'))
      setPairUrl(r.url || ''); setPairFor(u.name); setPairLeft(r.expires_in ?? 600)
      setMsg(t('conn.pairGenOk', { name: u.name, secs: r.expires_in ?? 600 }))
    } catch (e) { setBad(true); setMsg(e instanceof Error ? e.message : String(e)) }
  }
  useEffect(() => {
    if (pairLeft <= 0) return
    const timer = setInterval(() => setPairLeft(x => Math.max(0, x - 1)), 1000)
    return () => clearInterval(timer)
  }, [pairLeft > 0]) // eslint-disable-line react-hooks/exhaustive-deps
  return <SectionBlock
    title={t('conn.usersTitle')}
    description={t('conn.usersDesc')}
  >
    <div className="flex flex-wrap items-center gap-2 px-4 py-3 text-xs">
      <Input uiSize="sm" value={name} onChange={e => setName(e.target.value)} placeholder={t('conn.userPh')} className="w-48" />
      <Sel ariaLabel={t('conn.roleAria')} value={role} onChange={e => setRole(e.target.value)}>
        {Object.keys(ROLE_KEYS).map(k => <option key={k} value={k}>{roleLabel(k)}</option>)}
      </Sel>
      <Sel ariaLabel={t('conn.modeAria')} value={mode} onChange={e => setMode(e.target.value)}>
        <option value="merged">{t('conn.modeMerged')}</option><option value="personal">{t('conn.modePersonal')}</option>
      </Sel>
      <div className="inline-flex flex-wrap gap-1.5">
        {(spaces ?? []).filter(sp => !('archived' in sp && sp.archived)).map(sp => (
          <div key={sp.id} className="rounded-[6px] border border-border bg-side-bg/60 px-2 py-0.5">
            <Checkbox
              checked={spaceSel.includes(sp.id)}
              onCheckedChange={checked => setSpaceSel(sel => checked ? [...sel, sp.id] : sel.filter(x => x !== sp.id))}
              label={sp.name}
            />
          </div>
        ))}
      </div>
      <Button size="sm" onClick={create}>{t('conn.createUser')}</Button>
    </div>
    {(users ?? []).map(u => <div key={u.name} className="px-4 py-2.5 text-xs hover:bg-card2/30 transition-colors">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex flex-wrap items-center gap-1.5">
          <b className="text-[13px] text-ink">{u.name}</b>
          <Badge variant={u.role === 'owner' ? 'default' : u.role === 'editor' ? 'secondary' : 'outline'}>{roleLabel(u.role)}</Badge>
          <span className="font-mono text-[11px] text-subtle">
            {u.retrieval_mode === 'personal' ? 'personal' : 'merged'} · {t('conn.userSpaces', { spaces: u.spaces.join(', ') || '—' })} · key {u.key_masked || '—'}{!u.enabled && ` · ${t('common.disabled')}`}
          </span>
        </div>
        <div className="flex flex-wrap items-center gap-1.5">
          <Button size="xs" variant="outline" onClick={() => pair(u)}>{t('conn.pairLinkBtn')}</Button>
          <Button size="xs" variant="outline" onClick={() => call('/api/v2/remote/users', {
            name: u.name, role: u.role, spaces: u.spaces, retrieval_mode: u.retrieval_mode,
            enabled: !u.enabled }, u.enabled ? t('conn.userDisabledMsg') : t('conn.userEnabledMsg'))}>{u.enabled ? t('common.disable') : t('common.enable')}</Button>
          <Button size="xs" variant={arm === `${u.name}:rk` ? 'destructive' : 'outline'} onClick={() => twoStep(`${u.name}:rk`, () =>
            call('/api/v2/remote/users', { name: u.name, role: u.role, spaces: u.spaces,
              retrieval_mode: u.retrieval_mode, regenerate_key: true }, t('conn.rotateKeyMsg')))}>
            {arm === `${u.name}:rk` ? t('conn.confirmRotateKey') : t('conn.rotateKeyBtn')}</Button>
          <Button size="xs" variant={arm === `${u.name}:del` ? 'destructive' : 'ghost'} className={arm === `${u.name}:del` ? '' : 'text-destructive'}
            onClick={() => twoStep(`${u.name}:del`, () =>
              call('/api/v2/remote/users/delete', { name: u.name }, t('conn.userDeletedMsg', { name: u.name })))}>
            {arm === `${u.name}:del` ? t('common.confirmDelete') : t('common.delete')}</Button>
        </div>
      </div>
    </div>)}
    {!(users ?? []).length && <div className="px-4 py-4 text-center text-xs text-subtle">{t('conn.noUsers')}</div>}
    {pairUrl && <div className="space-y-1.5 bg-side-bg/60 px-4 py-2.5 text-xs">
      <div className="flex flex-wrap items-center gap-2">
        <b className="text-ink">{t('conn.pairLinkTitle', { name: pairFor })}</b>
        {pairLeft > 0
          ? <span className="font-mono text-warning">{t('conn.pairExpires', { secs: pairLeft })}</span>
          : <span className="text-subtle">{t('conn.pairExpired')}</span>}
        {pairLeft > 0 && <Button size="xs" variant="outline"
          onClick={() => navigator.clipboard.writeText(pairUrl).then(() => { setBad(false); setMsg(t('conn.pairCopied')) })}>{t('conn.copyLink')}</Button>}
      </div>
      {pairLeft > 0 && <code className="block font-mono text-[11px] text-primary [overflow-wrap:anywhere]">{pairUrl}</code>}
    </div>}
    {msg && <div className="px-4 py-2.5"><InlineAlert variant={bad ? 'error' : 'info'} className="py-1.5 text-xs">{msg}</InlineAlert></div>}
  </SectionBlock>
}

export function ConnectionsPage() {
  const { t } = useI18n()
  const statusLabel = (s: string) => (STATUS_KEYS[s] ? t(STATUS_KEYS[s]) : s)
  const { data, err, loading, reload } = useApi<Row>('/api/v2/integrations')
  const instances = data?.instances ?? [], events = data?.events ?? []
  const fmt = (ts: unknown) => text(ts).replace('T', ' ').slice(0, 16)
  return <section className="mx-auto max-w-5xl space-y-4">
    <div className="flex flex-wrap items-center justify-between gap-2 text-xs">
      <span className="font-mono text-subtle">{t('conn.countSummary', { n: instances.length })}</span>
      <Button size="sm" variant="outline" onClick={reload}>{t('common.refresh')}</Button>
    </div>
    <States loading={loading} err={err} empty={!instances.length}>
      <div className="grid gap-3 md:grid-cols-2">
        {instances.map((it: Row) => <section className="rounded-[8px] border border-border bg-card p-3.5 text-xs" key={text(it.id)}>
          <div className="flex items-center justify-between gap-2">
            <b className="text-[13.5px] text-ink">{text(it.client)}</b>
            <Badge variant={STATUS_BADGE[text(it.status)] ?? 'secondary'}>{statusLabel(text(it.status))}</Badge>
          </div>
          <p className="my-1.5 text-ink2">{text(it.detail)}</p>
          <div className="my-1.5 flex flex-wrap gap-1.5">
            {(data?.capabilities ?? []).filter((c: Row) => c.instance_id === it.id && c.enabled)
              .map((c: Row) => <Badge key={text(c.capability)} variant="outline" className="font-mono text-[10.5px]">{text(c.capability)}</Badge>)}
          </div>
          <div className="font-mono text-[10.5px] leading-relaxed text-subtle">
            {it.last_heartbeat_at ? t('conn.heartbeat', { ts: fmt(it.last_heartbeat_at) }) : t('conn.heartbeatEmpty')}
            {it.last_success_at ? t('conn.lastSuccess', { ts: fmt(it.last_success_at) }) : ''}
            {it.backlog ? t('conn.backlog', { n: text(it.backlog) }) : ''}
            {it.error_code ? t('conn.errorCode', { code: text(it.error_code) }) : ''}
            {it.version ? ` · ${text(it.version).slice(0, 8)}` : ''}
          </div>
        </section>)}
      </div>
    </States>
    <SectionBlock title={t('conn.recentEvents')}>
      <States loading={loading} err="" empty={!events.length}>
        {events.slice(0, 12).map((e: Row, i: number) => <div key={i}
          className="flex flex-wrap items-center gap-2 px-4 py-2 font-mono text-[11px] hover:bg-card2/30 transition-colors">
          <span className={e.event === 'degrade' ? 'text-destructive' : e.event === 'recover' ? 'text-success' : 'text-subtle'}>
            {e.event === 'degrade' ? t('conn.evDegrade') : e.event === 'recover' ? t('conn.evRecover') : e.event === 'registered' ? t('conn.evRegistered') : t('conn.evHeartbeat')}
          </span>
          <b className="text-ink">{text(e.instance_id)}</b>
          <span className="text-subtle">{fmt(e.ts)}</span>
          <span className="text-ink2">{text(e.detail)}</span>
        </div>)}
      </States>
    </SectionBlock>
    <Doctor />
  </section>
}

/// 随处访问独立子页——随处访问（隧道/主密钥/配对链接）+ 访问身份（每身份 key 绑空间）
export function RemoteAccessPage() {
  return <div className="mx-auto max-w-5xl space-y-4">
    <RemoteAccess />
    <RemoteUsersCard />
  </div>
}
