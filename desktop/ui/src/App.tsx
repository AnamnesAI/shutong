import { useEffect, useMemo, useRef, useState } from 'react'
import { Layers, Power, Download, Sun, Moon, BookOpen, Search, PanelLeftClose, PanelLeftOpen, ChevronRight, Monitor, Link2, ArrowLeft, Menu, X, MoreHorizontal, Languages } from 'lucide-react'
import { Button } from '@/components/ui/button'
import { Badge } from '@/components/ui/badge'
import { InlineAlert } from '@/components/ui/alert'
import { Dialog } from '@/components/ui/dialog'
import { Tooltip, TooltipTrigger, TooltipContent } from '@/components/ui/tooltip'
import { Textarea, Input } from '@/components/ui/input'
import { MetricStrip, PageToolbar, SectionBlock, SegmentedTabs } from '@/components/layout/PageShell'
import { CommandPalette } from '@/components/CommandPalette'
import { States, useApi } from './shared'
import { apiGet, apiPost, KEY_STORAGE, REMOTE_KEY_REQUIRED, type Stats } from './api'
import { AutomationsPage } from './automations'
import { Governance } from './governance'
import { ModelSetup } from './model'
import { Timeline, Memories } from './pages'
import { GraphCanvas, Lineage } from './graph'
import { ReviewPage } from './review'
import { RulesPage } from './rules'
import { ConnectionsPage, RemoteAccessPage } from './connections'
import { SourcesPage } from './sources'
import { AgentPage } from './agent'
import { TreePage } from './tree'
import { ObjectDetailPage } from './object'
import { Markdown } from './markdown'
import { Icon } from './icons'
import { Heatmap, type ActDay } from './heatmap'
import { BriefingPage, QueuePage, SearchPage, SessionsPage, SettingsPage, SkillsPage, WikiPage, LogsPage } from './workspace'
import { Sel } from './sel'
import { intlLocale, useI18n, type MessageKey } from './i18n'

type DesktopUpdateInfo = { current_version: string; available_version: string | null; notes?: string | null }

const MOBILE_SETUP_URL = 'https://shutong-mobile.local/setup'
function isMobileShell(): boolean {
  return typeof window !== 'undefined' && Boolean((window as unknown as { __SHUTONG_MOBILE_SHELL__?: boolean }).__SHUTONG_MOBILE_SHELL__)
}

function LangToggleButton({ compact = false, mobileOnly = false }: { compact?: boolean; mobileOnly?: boolean }) {
  const { toggleLocale, t } = useI18n()
  const btn = (
    <Button
      type="button"
      variant={compact ? 'outline' : 'ghost'}
      size={compact ? 'xs' : 'icon'}
      onClick={toggleLocale}
      aria-label={t('app.langToggleAria')}
      title={t('app.langToggleTip')}
      className={compact
        ? 'h-6 gap-1 px-2 font-mono text-[11px] text-ink2'
        : mobileOnly
          ? 'hidden size-7 cursor-pointer items-center justify-center rounded-[6px] text-ink2 hover:bg-card2 hover:text-ink max-[850px]:inline-flex'
          : 'size-7 text-ink2'}
    >
      {compact ? (
        <>
          <Languages size={12} />
          <span>{t('app.langToggleLabel')}</span>
        </>
      ) : (
        <span className="font-mono text-[11px] font-semibold">{t('app.langToggleLabel')}</span>
      )}
    </Button>
  )
  if (compact || mobileOnly) return btn
  return (
    <Tooltip>
      <TooltipTrigger asChild>{btn}</TooltipTrigger>
      <TooltipContent side="top">{t('app.langToggleTip')}</TooltipContent>
    </Tooltip>
  )
}

function DesktopUpdate() {
  const { t } = useI18n()
  const inv = (window as any).__TAURI__?.core?.invoke
  const [info, setInfo] = useState<DesktopUpdateInfo | null>(null)
  const [state, setState] = useState<'idle'|'checking'|'installing'>('idle')
  const [message, setMessage] = useState('')
  if (!inv) return null
  const check = async () => {
    setState('checking'); setMessage('')
    try {
      const next = await inv('check_desktop_update') as DesktopUpdateInfo
      setInfo(next)
      setMessage(next.available_version ? t('app.updateFound', { version: next.available_version }) : t('app.updateLatest'))
    } catch (e) { setMessage(String(e)) }
    finally { setState('idle') }
  }
  const install = async () => {
    setState('installing'); setMessage(t('app.updateInstalling'))
    try { await inv('install_desktop_update') }
    catch (e) { setMessage(String(e)); setState('idle') }
  }
  const hasUpdate = !!info?.available_version
  const tip = message || (hasUpdate ? t('app.updateTipAvailable', { version: info!.available_version! }) : t('app.updateTipCheck'))
  return <Tooltip>
    <TooltipTrigger asChild>
      <Button variant="ghost" size="icon" className={`relative size-7 text-ink2${hasUpdate ? ' text-primary' : ''}`}
        disabled={state !== 'idle'} onClick={hasUpdate ? install : check}>
        <Download size={14} className={state !== 'idle' ? 'animate-spin' : ''} />
      </Button>
    </TooltipTrigger>
    <TooltipContent side="top">{tip}{info?.notes ? `\n${info.notes}` : ''}</TooltipContent>
  </Tooltip>
}

// 随处访问 401 密钥门：api.ts 遇 401+ShutongKey 挑战时广播 REMOTE_KEY_REQUIRED，这里弹浮层收密钥。
// 保存到 localStorage + cookie（Path=/,SameSite=Lax）后刷新重试。本机访问不 401，桌面/本地使用永远见不到此浮层。
// Root 账号全链路鉴权门——未初始化出向导；已初始化但无有效会话出登录表单。
// 登录/初始化成功 → 令牌入 localStorage 'shutong_key'（与既有请求层同键，全部 API 自动携带）
// 优先存响应附带的机器令牌 cli_token（与 CLI 同池）——
// 跨内核重启、跨 sessions 运维（owner 吊销会话/改密全吊销）生存，重启 GUI 不再重输密码；
// 旧内核响应无 cli_token → 回退会话令牌（r.token，原行为）。
function AuthGate() {
  const { t } = useI18n()
  const [mode, setMode] = useState<'checking' | 'init' | 'login' | 'ok' | 'retry'>('checking')
  // init 双步引导（choose 选形态 → local root 初始化 / remote 连接远端）
  const [step, setStep] = useState<'choose' | 'local' | 'remote'>('choose')
  const [user, setUser] = useState(''), [pass, setPass] = useState(''), [pass2, setPass2] = useState('')
  const [err, setErr] = useState(''), [busy, setBusy] = useState(false)
  const check = async () => {
    setMode('checking'); setErr('')
    try {
      // 非 2xx 一律 throw：5xx 的 JSON 错误体曾被 r.json 当状态体读，误判未初始化而掉进 init 向导
      const tok = localStorage.getItem('shutong_key')
      const r = await fetch('/api/auth/status', tok ? { headers: { 'x-shutong-key': tok } } : undefined)
      if (r.status === 401 && /shutongkey/i.test(r.headers.get('WWW-Authenticate') || '')) {
        setMode('ok')
        dispatchEvent(new CustomEvent(REMOTE_KEY_REQUIRED))
        return
      }
      if (!r.ok) throw new Error(`HTTP ${r.status}`)
      const st = await r.json()
      if (st.initialized !== true) { setMode('init'); return }
      // 已初始化：验证本地令牌是否有效（任意 API 探测）
      if (tok) {
        const s = await fetch('/api/stats', { headers: { 'x-shutong-key': tok } })
        if (s.ok) { setMode('ok'); return }
      }
      setMode('login')
    } catch (e) { setErr(e instanceof Error ? e.message : String(e)); setMode('retry') /* 失败走重试态，绝不落入 init */ }
  }
  useEffect(() => { check() }, [])
  const doInit = async () => {
    if (pass.length < 8) { setErr(t('auth.passTooShort')); return }
    if (pass !== pass2) { setErr(t('auth.passMismatch')); return }
    setBusy(true); setErr('')
    try {
      const r = await fetch('/api/auth/init', { method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ username: user.trim(), password: pass }) }).then(x => x.json())
      if (!r.ok) throw new Error(r.error || t('auth.initFailed'))
      localStorage.setItem('shutong_key', r.cli_token || r.token)
      location.reload()
    } catch (e) { setErr(String((e as Error).message || e)) }
    setBusy(false)
  }
  const doLogin = async () => {
    setBusy(true); setErr('')
    try {
      const r = await fetch('/api/auth/login', { method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ username: user.trim(), password: pass }) }).then(x => x.json())
      if (!r.ok) throw new Error(r.error || t('auth.loginFailed'))
      localStorage.setItem('shutong_key', r.cli_token || r.token)
      location.reload()
    } catch (e) { setErr(String((e as Error).message || e)) }
    setBusy(false)
  }
  if (mode === 'checking' || mode === 'ok') return null
  const authHeader = (
    <div className="mb-1.5 flex items-center justify-between gap-2">
      <div className="font-mono text-[11px] uppercase tracking-wider text-subtle">{t('auth.brandTag')}</div>
      <LangToggleButton compact />
    </div>
  )
  if (mode === 'retry') return (
    <Dialog open ariaLabel={t('auth.retryAria')} zClass="z-[60]">
      {authHeader}
      <h3 className="m-0 text-[15px] font-semibold leading-snug text-ink">{t('auth.retryTitle')}</h3>
      <p className="mt-1 text-xs leading-relaxed text-subtle">{t('auth.retryDesc')}</p>
      {err && <InlineAlert variant="error" className="mt-3">{err}</InlineAlert>}
      <div className="mt-4 flex flex-wrap items-center justify-end gap-2">
        {isMobileShell() && (
          <Button size="sm" variant="ghost" onClick={() => { location.href = MOBILE_SETUP_URL }}>
            <Link2 className="size-3.5" /><span>{t('app.switchHost')}</span>
          </Button>
        )}
        <Button size="sm" onClick={check}>{t('common.retry')}</Button>
      </div>
    </Dialog>
  )
  const isInit = mode === 'init'
  if (isInit && step === 'choose') return (
    <Dialog open ariaLabel={t('auth.chooseAria')} maxWidth="md" zClass="z-[60]">
      {authHeader}
      <h3 className="m-0 text-[15px] font-semibold leading-snug text-ink">{t('auth.chooseTitle')}</h3>
      <p className="mt-1 text-xs leading-relaxed text-subtle">{t('auth.chooseDesc')}</p>
      <div className="mt-4 grid gap-2.5">
        <button type="button" onClick={() => setStep('local')}
          className="cursor-pointer rounded-[8px] border border-border bg-card2/30 p-3.5 text-left transition-colors hover:border-primary/50 hover:bg-card2/70">
          <div className="flex items-center gap-2 text-[13px] font-medium text-ink">
            <Monitor className="size-4 shrink-0 text-primary" />
            <span>{t('auth.localHostTitle')}</span>
          </div>
          <div className="mt-1 pl-6 text-xs leading-relaxed text-subtle">{t('auth.localHostDesc')}</div>
        </button>
        <button type="button" onClick={() => setStep('remote')}
          className="cursor-pointer rounded-[8px] border border-border bg-card2/30 p-3.5 text-left transition-colors hover:border-primary/50 hover:bg-card2/70">
          <div className="flex items-center gap-2 text-[13px] font-medium text-ink">
            <Link2 className="size-4 shrink-0 text-primary" />
            <span>{t('auth.remoteHostTitle')}</span>
          </div>
          <div className="mt-1 pl-6 text-xs leading-relaxed text-subtle">{t('auth.remoteHostDesc')}</div>
        </button>
      </div>
      <p className="m-0 mt-3 text-[11px] text-subtle">{t('auth.chooseHint')}</p>
    </Dialog>
  )
  if (isInit && step === 'remote') return (
    <Dialog open ariaLabel={t('auth.remoteAria')} maxWidth="md" zClass="z-[60]">
      {authHeader}
      <h3 className="m-0 text-[15px] font-semibold leading-snug text-ink">{t('auth.remoteTitle')}</h3>
      <p className="mt-1 text-xs leading-relaxed text-subtle">{t('auth.remoteDesc')}</p>
      <RemoteConnectCard onErr={setErr} initialOpen hideFold />
      {!(window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__
        && <p className="mt-2 text-xs text-subtle">{t('auth.browserClientWarn')}</p>}
      {err && <InlineAlert variant="error" className="mt-2.5">{err}</InlineAlert>}
      <div className="mt-3 flex justify-start">
        <Button size="sm" variant="ghost" onClick={() => { setErr(''); setStep('choose') }}>
          <ArrowLeft className="size-3.5" /><span>{t('auth.rechooseMode')}</span>
        </Button>
      </div>
    </Dialog>
  )
  return (
    <Dialog open ariaLabel={isInit ? t('auth.initAria') : t('auth.loginAria')} zClass="z-[60]">
      {authHeader}
      <h3 className="m-0 text-[15px] font-semibold leading-snug text-ink">{isInit ? t('auth.initTitle') : t('auth.loginTitle')}</h3>
      <p className="mt-1 text-xs leading-relaxed text-subtle">{isInit ? t('auth.initDesc') : t('auth.loginDesc')}</p>
      <div className="mt-3.5 grid gap-2">
        <Input value={user} autoFocus placeholder={t('auth.userPlaceholder')} aria-label={t('auth.userAria')}
          onChange={e => { setUser(e.target.value); setErr('') }} />
        <Input type="password" value={pass} placeholder={t('auth.passPlaceholder')} aria-label={t('auth.passAria')}
          onChange={e => { setPass(e.target.value); setErr('') }}
          onKeyDown={e => { if (e.key === 'Enter' && !isInit) doLogin() }} />
        {isInit && <Input type="password" value={pass2} placeholder={t('auth.passConfirmPlaceholder')} aria-label={t('auth.passConfirmAria')}
          onChange={e => { setPass2(e.target.value); setErr('') }}
          onKeyDown={e => { if (e.key === 'Enter') doInit() }} />}
      </div>
      {err && <InlineAlert variant="error" className="mt-2.5">{err}</InlineAlert>}
      <div className="mt-4 flex items-center justify-between gap-2">
        {isInit
          ? <Button size="sm" variant="ghost" onClick={() => { setErr(''); setStep('choose') }}>
              <ArrowLeft className="size-3.5" /><span>{t('auth.changeMode')}</span>
            </Button>
          : isMobileShell()
            ? <Button size="sm" variant="ghost" onClick={() => { location.href = MOBILE_SETUP_URL }}>
                <Link2 className="size-3.5" /><span>{t('app.switchHost')}</span>
              </Button>
            : <span />}
        <Button disabled={busy} onClick={isInit ? doInit : doLogin}>
          {busy ? t('auth.processing') : isInit ? t('auth.initSubmit') : t('auth.loginSubmit')}
        </Button>
      </div>
      {!isInit && <RemoteConnectCard onErr={setErr} />}
    </Dialog>
  )
}

// App 客户端模式入口——配对链接/服务器URL+身份key → 兑换+whoami（跨域 fetch，内核 CORS 全开）
// → 壳层 write_client_config（0600）→ 重启进入客户端模式（不跑本地内核，直连远端主机）。
// 仅 Tauri 壳内显示（浏览器形态无壳可写配置，用 st-cli connect 等价）。
function RemoteConnectCard({ onErr, initialOpen = false, hideFold = false }: {
  onErr: (s: string) => void, initialOpen?: boolean, hideFold?: boolean }) {
  const { t } = useI18n()
  const [open, setOpen] = useState(initialOpen)
  const [target, setTarget] = useState(''), [key, setKey] = useState('')
  const [busy, setBusy] = useState(false)
  const [note, setNote] = useState('')
  if (!(window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__) return null
  if (!open) return hideFold ? null : (
    <p className="mt-3 border-t border-border pt-2.5 text-xs text-subtle">
      {t('auth.notHostPrompt')}{' '}
      <button className="text-primary underline" onClick={() => setOpen(true)}>{t('auth.connectRemoteBtn')}</button>
      <span className="ml-1">{t('auth.clientModeHint')}</span>
    </p>
  )
  const submit = async () => {
    const t0 = target.trim()
    if (!t0) { onErr(t('auth.remoteTargetRequired')); return }
    setBusy(true); onErr(''); setNote('')
    try {
      // 解析配对链接（?pair= / …/remote_pair/redeem?token=）或直连 URL+key
      let base = '', keyVal = key.trim()
      const m = t0.match(/^(https?:\/\/[^?#/]+)\/api\/v2\/remote_pair\/redeem\?token=([^&#]+)/)
        || t0.match(/^(https?:\/\/[^?#]+)\?[^\n]*\bpair=([^&#]+)/)
      if (m) {
        base = m[1]
        const r = await fetch(`${base}/api/v2/remote_pair/redeem?token=${encodeURIComponent(m[2])}`, { redirect: 'manual' }).catch(() => null)
        const d = r && await r.json().catch(() => null)
        if (!r || !r.ok || !d?.key) throw new Error(d?.error || t('auth.remotePairInvalid'))
        keyVal = d.key
      } else if (/^https?:\/\//.test(t0)) {
        base = t0.replace(/\/+$/, '')
        if (!keyVal) throw new Error(t('auth.remoteDirectNeedKey'))
      } else throw new Error(t('auth.remoteInvalidUrl'))
      // 身份探测（跨域 OK：内核 CORS 全开）；redirect:'manual' 防 3xx 把 key 头带往第三方
      const w = await fetch(`${base}/remote-api/v1/whoami`, { headers: { 'x-shutong-key': keyVal }, redirect: 'manual' })
        .then(r => r.json()).catch(() => null)
      if (!w || w.ok !== true) throw new Error(w?.error || t('auth.remoteKeyInvalid'))
      const invoke = (window as unknown as { __TAURI_INTERNALS__: { invoke: (c: string, a?: unknown) => Promise<void> } })
        .__TAURI_INTERNALS__.invoke
      await invoke('write_client_config', {
        base, key: keyVal, user: w.user, role: w.role, spaces: w.spaces || [],
      })
      setNote(t('auth.remoteConfigSaved'))
      setTimeout(() => { invoke('restart_app').catch(() => { setNote(t('auth.remoteManualRestart')) }) }, 1000)
    } catch (e) {
      onErr(e instanceof Error ? e.message : String(e))
    }
    setBusy(false)
  }
  return (
    <div className="mt-3 border-t border-border pt-2.5">
      <p className="m-0 text-xs font-medium text-ink">{t('auth.remoteConnectTitle')}</p>
      <p className="mt-1 text-xs text-subtle">{t('auth.remoteConnectDesc')}</p>
      <div className="mt-2 grid gap-2">
        <Input value={target} placeholder={t('auth.remoteTargetPlaceholder')} aria-label={t('auth.remoteTargetAria')} uiSize="sm"
          onChange={e => { setTarget(e.target.value); onErr('') }} />
        <Input value={key} placeholder={t('auth.remoteKeyPlaceholder')} aria-label={t('auth.remoteKeyAria')} uiSize="sm"
          onChange={e => { setKey(e.target.value); onErr('') }} />
      </div>
      {note && <InlineAlert variant="success" className="mt-2">{note}</InlineAlert>}
      <div className="mt-2 flex justify-end gap-2">
        <Button size="sm" variant="ghost" onClick={() => setOpen(false)}>{t('common.collapse')}</Button>
        <Button size="sm" disabled={busy} onClick={submit}>{busy ? t('auth.connecting') : t('auth.connectAndRestart')}</Button>
      </div>
    </div>
  )
}

function RemoteKeyGate() {
  const { t } = useI18n()
  const [open, setOpen] = useState(false)
  const [val, setVal] = useState('')
  const [err, setErr] = useState('')
  const [busy, setBusy] = useState(false)
  // F-：「关闭（仅本次）」后本会话不再被后续 401 事件重新拉起（刷新页面才重置）；
  // 用 ref 是因为监听器只在 mount 时注册一次，state 会有陈旧闭包
  const dismissedRef = useRef(false)
  useEffect(() => {
    const on = () => { if (!dismissedRef.current) setOpen(true) }
    addEventListener(REMOTE_KEY_REQUIRED, on)
    return () => removeEventListener(REMOTE_KEY_REQUIRED, on)
  }, [])
  if (!open) return null
  // F-：先用待存密钥探测一次再落盘——旧流程盲写 localStorage+reload，
  // 密钥错误时形成 401→弹窗→reload 无提示死循环
  const save = async () => {
    const v = val.trim()
    if (!v) { setErr(t('auth.keyRequiredErr')); return }
    setBusy(true); setErr('')
    try {
      const r = await fetch('/api/stats', { headers: { 'x-shutong-key': v } })
      if (r.status === 401 || r.status === 403) {
        setErr(t('auth.keyInvalidErr'))
      } else if (!r.ok) {
        setErr(t('auth.keyVerifyErr', { status: r.status }))
      } else {
        localStorage.setItem(KEY_STORAGE, v)
        location.reload()
        return
      }
    } catch (e) {
      setErr(t('auth.keyServerErr', { err: e instanceof Error ? e.message : String(e) }))
    }
    setBusy(false)
  }
  // 出口一：清掉已存坏密钥再来——坏密钥会把每个请求都打成 401，必须先删
  const clearAndRetry = () => {
    localStorage.removeItem(KEY_STORAGE)
    location.reload()
  }
  // 出口二：仅本次关闭——回本地态看页面；刷新后密钥门恢复（dismissedRef 复位）
  const closeOnce = () => { dismissedRef.current = true; setOpen(false); setErr(''); setVal('') }
  return (
    <Dialog open={open} onClose={closeOnce} ariaLabel={t('auth.keyPromptAria')} zClass="z-50">
      <div className="mb-1.5 flex items-center justify-between gap-2">
        <div className="font-mono text-[11px] uppercase tracking-wider text-subtle">{t('auth.remoteTag')}</div>
        <LangToggleButton compact />
      </div>
      <h3 className="m-0 text-[15px] font-semibold leading-snug text-ink">{t('auth.keyPromptTitle')}</h3>
      <p className="mt-1 mb-3 text-xs leading-relaxed text-subtle">{t('auth.keyPromptDesc')}</p>
      <Input type="password" autoFocus value={val} placeholder={t('auth.keyInputPlaceholder')} aria-label={t('auth.keyInputAria')}
        onChange={e => { setVal(e.target.value); setErr('') }}
        onKeyDown={e => { if (e.key === 'Enter' && !busy) save() }} />
      {err && <InlineAlert variant="error" className="mt-2.5">{err}</InlineAlert>}
      <div className="mt-4 flex flex-wrap items-center justify-between gap-2">
        <div className="flex flex-wrap items-center gap-1.5">
          <Button size="sm" variant="ghost" title={t('auth.clearKeyTitle')} onClick={clearAndRetry}>
            {t('auth.clearKeyBtn')}
          </Button>
          {isMobileShell() && (
            <Button size="sm" variant="ghost" onClick={() => { location.href = MOBILE_SETUP_URL }}>
              <Link2 className="size-3.5" /><span>{t('app.switchHost')}</span>
            </Button>
          )}
        </div>
        <div className="flex gap-1.5">
          <Button size="sm" variant="ghost" onClick={closeOnce}>{t('auth.dismissOnce')}</Button>
          <Button disabled={busy} onClick={save}>{busy ? t('auth.verifying') : t('auth.enter')}</Button>
        </div>
      </div>
    </Dialog>
  )
}

// 轻量 hash 路由（刷新安全，零服务端配置）；治理页消费 /02/03 端点
function useHashRoute(): string {
  const [route, setRoute] = useState(location.hash || '#/dash')
  useEffect(() => {
    const on = () => setRoute(location.hash || '#/dash')
    addEventListener('hashchange', on)
    return () => removeEventListener('hashchange', on)
  }, [])
  return route.replace(/^#\//, '')
}

function useTheme() {
  const [dark, setDark] = useState(document.documentElement.classList.contains('dark'))
  const toggle = () => {
    const next = !dark
    const root = document.documentElement
    root.classList.add('theme-transition-disabled')
    root.classList.toggle('dark', next)
    void root.offsetHeight
    requestAnimationFrame(() => root.classList.remove('theme-transition-disabled'))
    localStorage.setItem('shutong_theme', next ? 'dark' : 'light')
    setDark(next)
  }
  useEffect(() => {
    const saved = localStorage.getItem('shutong_theme') ?? 'dark'
    document.documentElement.classList.toggle('dark', saved === 'dark')
    setDark(saved === 'dark')
  }, [])
  return { dark, toggle }
}

// 近期洞察 kind→Badge 语义色（风险=destructive 跨域=secondary 空白=outline 其余=default，动态走 default）
const INSIGHT_BADGE: Record<string, 'destructive' | 'secondary' | 'outline' | 'default'> = {
  '\u98ce\u9669': 'destructive', '\u8de8\u57df': 'secondary', '\u7a7a\u767d': 'outline',
  risk: 'destructive', 'cross-domain': 'secondary', gap: 'outline',
}
const INSIGHT_KEY: Record<string, MessageKey> = {
  '\u98ce\u9669': 'dash.insight.risk',
  '\u8de8\u57df': 'dash.insight.cross',
  '\u7a7a\u767d': 'dash.insight.gap',
  '\u52a8\u6001': 'dash.insight.trend',
}

function ActionStrips() {
  const { t } = useI18n()
  const { data } = useApi<{ backlog: { open_flags: number; pending: number; runs_open: number } }>('/api/v2/health/metrics')
  const b = data?.backlog
  if (!b) return null
  // UI 升级：琥珀条 .strip → 工具类（amber 令牌桥接为 warning），数字 Badge、按钮基座 Button sm；条件渲染逻辑不变
  const stripCls = 'flex items-center justify-between gap-2.5 rounded-md border border-warning/40 bg-warning/10 px-3.5 py-2.5 my-2.5 text-[13px]'
  const strips: React.ReactNode[] = []
  if (b.pending > 0) strips.push(
    <div className={stripCls} key="review">
      <span>{t('dash.stripReviewPrefix')} <Badge variant="default" className="align-middle tabular-nums">{b.pending}</Badge> {t('dash.stripReviewSuffix')}</span>
      <Button asChild size="sm"><a href="#/review">{t('dash.stripReviewBtn')}</a></Button>
    </div>)
  if (b.open_flags > 0) strips.push(
    <div className={stripCls} key="flags">
      <span>{t('dash.stripFlagsPrefix') ? `${t('dash.stripFlagsPrefix')} ` : ''}<Badge variant="default" className="align-middle tabular-nums">{b.open_flags}</Badge> {t('dash.stripFlagsSuffix')}</span>
      <Button asChild variant="outline" size="sm"><a href="#/flags">{t('dash.stripFlagsBtn')}</a></Button>
    </div>)
  if (b.runs_open > 0) strips.push(
    <div className={stripCls} key="runs">
      <span><Badge variant="default" className="align-middle tabular-nums">{b.runs_open}</Badge> {t('dash.stripRunsSuffix')}</span>
      <Button asChild variant="outline" size="sm"><a href="#/queue">{t('dash.stripRunsBtn')}</a></Button>
    </div>)
  if (!strips.length) return null
  return <>{strips}</>
}

function Dash() {
  const { t, isZh } = useI18n()
  const [st, setSt] = useState<Stats | null>(null)
  const [err, setErr] = useState('')
  const [brief, setBrief] = useState('')
  const [act, setAct] = useState<ActDay[] | null>(null)
  const [insights, setInsights] = useState<{ kind: string; text: string }[]>([])
  const [ledger, setLedger] = useState<any>(null)
  const [gov, setGov] = useState<any>(null)
  const [memory, setMemory] = useState('')
  const [message, setMessage] = useState<{ text: string; variant: 'info' | 'success' | 'error' } | null>(null)
  const [down, setDown] = useState<Record<string, boolean>>({})
  const markDown = (k: string) => setDown(d => ({ ...d, [k]: true }))
  const [rememberBusy, setRememberBusy] = useState(false)
  useEffect(() => {
    apiGet<Stats>('/api/stats').then(setSt).catch(e => setErr(String(e)))
    apiGet<{ briefing: string }>('/api/briefing').then(d => setBrief(d.briefing ?? '')).catch(() => markDown('brief'))
    apiGet<{ days: ActDay[]; recent_insights: { kind: string; text: string }[] }>('/api/v2/stats/activity')
      .then(d => { setAct(d.days ?? []); setInsights(d.recent_insights ?? []) }).catch(() => markDown('act'))
    apiGet<any>('/api/v2/stats/ledger').then(setLedger).catch(() => markDown('ledger'))
    apiGet<any>('/api/v2/stats/governance').then(setGov).catch(() => markDown('gov'))
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [])
  if (err || !st) return <States loading={!st && !err} err={err} empty={!st}>{null}</States>
  const pct = st.llm?.monthly_limit ? Math.round((st.llm.month_tokens * 100) / st.llm.monthly_limit) : 0
  const remember = async () => {
    if (!memory.trim() || rememberBusy) return
    setRememberBusy(true)
    setMessage({ text: t('common.saving'), variant: 'info' })
    try {
      const r = await apiPost<{ ok?: boolean; reason?: string; error?: string }>('/api/remember', { content: memory, type: 'fact' }, { keepOkFalse: true })
      if (r.ok === false) {
        setMessage({ text: r.reason === 'duplicate' ? t('dash.saveDuplicate') : (r.error || t('dash.saveFailed')), variant: 'error' })
        return
      }
      setMessage({ text: t('dash.saveOk'), variant: 'success' })
      setMemory('')
    } catch (e) {
      setMessage({ text: String(e), variant: 'error' })
    } finally {
      setRememberBusy(false)
    }
  }
  const h = new Date().getHours()
  const greetingText = t(
    h < 5 ? 'dash.greeting.night'
      : h < 11 ? 'dash.greeting.morning'
        : h < 14 ? 'dash.greeting.noon'
          : h < 18 ? 'dash.greeting.afternoon'
            : 'dash.greeting.evening',
  )
  const today = new Date().toLocaleDateString(intlLocale(), { month: 'long', day: 'numeric', weekday: 'long' })
  const briefHead = brief ? brief.split('\n').slice(0, 14).join('\n') : ''
  const chips = [t('dash.chip1'), t('dash.chip2'), t('dash.chip3')]
  const askChip = (q: string) => { sessionStorage.setItem('shutong_prefill', q); location.hash = '#/search' }
  const last = act?.[act.length - 1]
  return (
    <div className="space-y-3.5">
      <div className="flex flex-wrap items-baseline justify-between gap-2">
        <div>
          <h2 className="m-0 text-[18px] font-semibold tracking-tight text-ink">{greetingText}</h2>
          <p className="mt-0.5 mb-0 font-mono text-[11.5px] text-subtle">
            {today} · LLM {((st.llm?.month_tokens ?? 0) / 1e6).toFixed(1)}M / {(st.llm?.monthly_limit ?? 0) / 1e6}M ({pct}%)
          </p>
        </div>
        {last && (
          <div className="inline-flex max-w-full flex-wrap items-center gap-2 rounded-[6px] border border-border bg-card px-2.5 py-1 font-mono text-[11px] text-ink2">
            <span className="size-1.5 shrink-0 rounded-full bg-success" aria-hidden="true" />
            <span className="[overflow-wrap:anywhere]">{t('dash.todayActivity', { memories: last.memories, ingested: last.ingested, queries: last.queries })}</span>
          </div>
        )}
      </div>

      <MetricStrip
        items={[
          { label: t('dash.metricMemories'), value: st.memories ?? '—', hint: ledger ? t('dash.metricMemoriesHint', { n: ledger.added30 }) : undefined, href: '#/mem' },
          { label: t('dash.metricEntities'), value: st.entities ?? '—', hint: t('dash.metricEntitiesHint', { n: st.relations ?? 0 }), href: '#/graph' },
          { label: t('dash.metricCrystals'), value: st.crystals ?? '—', hint: t('dash.metricCrystalsHint', { n: st.corpus_files ?? 0 }), href: '#/wiki' },
          {
            label: t('dash.metricBacklog'),
            value: gov ? gov.backlog : '—',
            hint: gov ? t('dash.metricBacklogHint', { days: gov.days_to_clear }) : undefined,
            href: '#/review',
            tone: gov?.backlog > 0 ? 'warning' : 'default',
          },
        ]}
      />

      <div className="grid grid-cols-1 gap-3.5 lg:grid-cols-[minmax(0,1.4fr)_minmax(0,1fr)]">
        <div className="min-w-0 space-y-3.5">
          <div className="rounded-[8px] border border-border bg-card p-3.5">
            <Textarea
              value={memory}
              onChange={e => setMemory(e.target.value)}
              onKeyDown={e => { if (e.key === 'Enter' && !e.shiftKey) { e.preventDefault(); remember() } }}
              placeholder={t('dash.memoryPlaceholder')}
              rows={2}
              className="min-h-[58px] border-0 bg-transparent px-0 py-0 text-[13px] shadow-none focus:shadow-none focus-visible:outline-none"
            />
            <div className="mt-2.5 flex flex-wrap items-center justify-between gap-2 border-t border-border pt-2.5">
              <div className="flex flex-wrap gap-1.5">
                {chips.map(c => (
                  <button key={c} type="button" onClick={() => askChip(c)}
                    className="cursor-pointer rounded-[4px] border border-border bg-side-bg px-2 py-0.5 text-[11px] text-ink2 transition-colors hover:border-line-strong hover:text-ink">
                    {c}
                  </button>
                ))}
              </div>
              <Button size="sm" onClick={remember} disabled={rememberBusy || !memory.trim()}>
                {rememberBusy ? t('common.saving') : t('common.save')}
              </Button>
            </div>
          </div>

          {message && (
            <InlineAlert variant={message.variant} onDismiss={() => setMessage(null)}>
              {message.text}
            </InlineAlert>
          )}
          <ActionStrips />

          <SectionBlock
            title={t('dash.briefingTitle')}
            actions={<Button asChild size="sm" variant="outline" className="h-6 px-2 text-[11px]"><a href="#/brief">{t('dash.viewAll')}</a></Button>}
            bodyClassName="p-4"
          >
            {briefHead
              ? <Markdown text={briefHead} maxHeight={340} />
              : down.brief
                ? <div className="py-6 text-center text-xs text-subtle">{t('dash.unavailable')}</div>
                : <div className="py-6 text-center text-xs text-subtle">{t('dash.briefGenerating')}</div>}
          </SectionBlock>
        </div>

        <div className="min-w-0 space-y-3.5">
          <SectionBlock title={t('dash.activityTitle')} actions={<span className="font-mono text-[10.5px] text-subtle">{t('dash.activityRange')}</span>} bodyClassName="p-3.5">
            {down.act ? <div className="py-4 text-center text-xs text-subtle">{t('dash.unavailable')}</div> : <Heatmap days={act ?? []} />}
          </SectionBlock>

          {(ledger || gov || down.ledger || down.gov) && (
            <SectionBlock
              title={t('dash.govTitle')}
              actions={gov ? <Button asChild size="sm" variant="outline" className="h-6 px-2 text-[11px]"><a href="#/review">{t('dash.goAdjudicate')}</a></Button> : undefined}
            >
              {ledger && (
                <div className="px-3.5 py-2.5 text-xs">
                  <p className="m-0 text-ink2">
                    {t('dash.ledgerSummary', {
                      total: ledger.total,
                      added30: ledger.added30,
                      perDay: ledger.per_day,
                      doubleDays: ledger.double_days || '—',
                    })}
                  </p>
                  <div className="mt-2 flex flex-wrap gap-1.5">
                    {(ledger.classes as { key: string; label: string; count: number }[]).map(c => (
                      <span key={c.key} className="inline-flex items-center gap-1 rounded-[4px] border border-border bg-side-bg px-2 py-0.5 font-mono text-[11px] text-ink2">
                        <span>{!isZh && c.key ? c.key : c.label}</span>
                        <b className="text-ink">{c.count}</b>
                      </span>
                    ))}
                  </div>
                </div>
              )}
              {gov && (
                <div className="grid grid-cols-2 divide-x divide-border text-xs sm:grid-cols-4">
                  <div className="px-3 py-2"><div className="font-mono text-[14px] font-semibold text-ink">{gov.llm_budget?.used}/{gov.llm_budget?.cap}</div><div className="text-[10.5px] text-subtle">{t('dash.govTodayLlm')}</div></div>
                  <div className="px-3 py-2"><div className="font-mono text-[14px] font-semibold text-ink">{gov.daily_limit}</div><div className="text-[10.5px] text-subtle">{t('dash.govDailyLimit')}</div></div>
                  <div className="px-3 py-2"><div className="font-mono text-[14px] font-semibold text-ink">{t('dash.govMarginVal', { n: gov.capacity_margin })}</div><div className="text-[10.5px] text-subtle">{t('dash.govMargin')}</div></div>
                  <div className="px-3 py-2"><div className="font-mono text-[14px] font-semibold text-ink">{gov.degraded_jobs_7d}</div><div className="text-[10.5px] text-subtle">{t('dash.govBlocked7d')}</div></div>
                </div>
              )}
              {(down.ledger || down.gov) && !ledger && !gov && (
                <div className="py-4 text-center text-xs text-subtle">{t('dash.unavailable')}</div>
              )}
            </SectionBlock>
          )}

          {insights.length > 0 && (
            <SectionBlock
              title={t('dash.insightsTitle')}
              actions={<Button asChild size="sm" variant="outline" className="h-6 px-2 text-[11px]"><a href="#/graph">{t('dash.viewGraph')}</a></Button>}
            >
              {insights.map((it, i) => {
                const ik = INSIGHT_KEY[it.kind] ?? INSIGHT_KEY[it.kind.toLowerCase()]
                return (
                  <div key={i} className="flex items-start gap-2 px-3.5 py-2 text-xs text-ink2">
                    <Badge variant={INSIGHT_BADGE[it.kind] ?? INSIGHT_BADGE[it.kind.toLowerCase()] ?? 'default'} className="mt-px shrink-0">
                      {ik ? t(ik) : it.kind}
                    </Badge>
                    <span className="min-w-0 flex-1 leading-relaxed [overflow-wrap:anywhere]">{it.text}</span>
                  </div>
                )
              })}
            </SectionBlock>
          )}
        </div>
      </div>
    </div>
  )
}

// 精简主栏：7 个核心日常工作区常驻；工作流与系统分两只可折叠抽屉（路由命中自动展开），保留全部 19 路由
const CORE_NAV: [string, MessageKey][] = [
  ['dash', 'nav.dash'],
  ['sessions', 'nav.sessions'],
  ['mem', 'nav.mem'],
  ['search', 'nav.search'],
  ['wiki', 'nav.wiki'],
  ['graph', 'nav.graph'],
  ['review', 'nav.review'],
]
const COLLAPSIBLE_GROUPS: { key: 'flow' | 'sys'; labelKey: MessageKey; items: [string, MessageKey][] }[] = [
  {
    key: 'flow',
    labelKey: 'nav.flow',
    items: [['timeline', 'nav.timeline'], ['brief', 'nav.brief'], ['sources', 'nav.sources'], ['rules', 'nav.rules']],
  },
  {
    key: 'sys',
    labelKey: 'nav.sys',
    items: [['agent', 'nav.agent'], ['skills', 'nav.skills'], ['conn', 'nav.conn'], ['remote', 'nav.remote'], ['gov', 'nav.gov'], ['logs', 'nav.logs'], ['settings', 'nav.settings']],
  },
]
const NAV: [string, string, MessageKey][] = [
  ...CORE_NAV.map(([k, l]) => [k, k, l] as [string, string, MessageKey]),
  ...COLLAPSIBLE_GROUPS.flatMap(g => g.items.map(([k, l]) => [k, k, l] as [string, string, MessageKey])),
]

// 旧路由 → 合并后规范路由：旧链接/收藏不 404，渲染合并页并让导航高亮跟随新页
const CANON: Record<string, string> = {
  tree: 'graph', lineage: 'graph',
  adj: 'review', flags: 'review', pend: 'review',
  queue: 'agent', auto: 'agent',
  backup: 'settings',
  crystals: 'wiki', artifacts: 'wiki',
  activity: 'timeline',
}

// 任务中心：智能体任务/自动化/任务队列三视图一页（原三个导航项收拢）
function TaskCenter({ initialTab = 'agent' }: { initialTab?: 'agent' | 'auto' | 'queue' }) {
  const { t } = useI18n()
  const [tab, setTab] = useState<'agent' | 'auto' | 'queue'>(initialTab)
  useEffect(() => { setTab(initialTab) }, [initialTab])
  return (
    <section className="mx-auto max-w-5xl space-y-4">
      <div className="flex items-center justify-between border-b border-border pb-2.5">
        <SegmentedTabs<'agent' | 'auto' | 'queue'>
          value={tab}
          onChange={setTab}
          options={[['agent', t('taskHub.agent')], ['auto', t('taskHub.auto')], ['queue', t('taskHub.queue')]]}
        />
      </div>
      {tab === 'agent' ? <AgentPage /> : tab === 'auto' ? <AutomationsPage /> : <QueuePage />}
    </section>
  )
}

// 图谱三视图：图谱/知识树/血缘一页切换（U9 全屏工作台化）
function GraphHub({ initialView = 'graph', focusId = '' }: { initialView?: 'graph' | 'tree' | 'lineage'; focusId?: string }) {
  const { t } = useI18n()
  const [view, setView] = useState<'graph' | 'tree' | 'lineage'>(initialView)
  useEffect(() => {
    setView(initialView)
  }, [initialView, focusId])
  return (
    <div className="flex min-h-0 flex-1 flex-col overflow-hidden">
      <PageToolbar className="justify-between gap-2">
        <SegmentedTabs<'graph' | 'tree' | 'lineage'>
          size="xs"
          value={view}
          onChange={setView}
          options={[['graph', t('graphHub.graph')], ['tree', t('graphHub.tree')], ['lineage', t('graphHub.lineage')]]}
        />
        <span className="hidden font-mono text-[11px] text-subtle md:inline">
          {t('graphHub.subtitle')}
        </span>
      </PageToolbar>
      {view === 'graph' ? (
        <GraphCanvas />
      ) : view === 'lineage' ? (
        <Lineage initialFocus={focusId} />
      ) : (
        <div className="min-h-0 flex-1 overflow-y-auto px-4 py-4 md:px-6">
          <div className="mx-auto max-w-5xl"><TreePage /></div>
        </div>
      )}
    </div>
  )
}

// 设置两 tab：通用 / 备份与迁移（原 backup 独立页收拢；旧路由直达备份 tab）
function SettingsHub({ tab = 'general' }: { tab?: 'general' | 'backup' }) {
  return <SettingsPage initialSection={tab === 'backup' ? 'backup' : 'intel'} />
}


// 空间上下文（localStorage 持久化，切换刷新生效）
function useSpace(): [string, (s: string) => void] {
  const [sp] = useState(localStorage.getItem('shutong_space') || 'default')
  return [sp, (s: string) => { localStorage.setItem('shutong_space', s); location.reload() }]
}

function SpaceSwitcher({ space, setSpace, full }: { space: string; setSpace: (s: string) => void; full?: boolean }) {
  const { t } = useI18n()
  // 隐藏已归档空间；tooltip 带统计摘要（管理入口：治理 → 空间管理）
  const [spaces, setSpaces] = useState<{ id: string; name: string; archived?: number; memories_active?: number }[]>([])
  useEffect(() => { apiGet<{ id: string; name: string; archived?: number; memories_active?: number }[]>('/api/spaces')
    .then(list => setSpaces(list.filter(s => !s.archived))).catch(() => {}) }, [])
  const opts = spaces.length ? spaces : [{ id: space, name: space }]
  const current = opts.find(sp => sp.id === space)
  return (
    <span className={`inline-flex h-7 items-center gap-1.5 rounded-[6px] border border-border bg-background/70 px-2 text-subtle ${full ? 'w-full' : ''}`}
      title={current
        ? t('app.spaceTitle', {
            name: current.name,
            count: current.memories_active != null ? t('app.spaceActiveCount', { n: current.memories_active }) : '',
          })
        : t('app.spaceSwitch')}>
      <Layers size={12.5} className="shrink-0" />
      <Sel
        borderless
        size="sm"
        className={`h-6 px-0 text-xs font-medium text-foreground ${full ? 'min-w-0 flex-1' : 'max-w-28'}`}
        value={space}
        onChange={e => setSpace(e.target.value)}
        ariaLabel={t('app.spaceAria')}
      >
        {opts.map(sp => <option key={sp.id} value={sp.id}>{sp.name}</option>)}
      </Sel>
    </span>
  )
}

// 登录自启开关（Tauri 全局 API；浏览器形态降级隐藏）
function LoginAutostart() {
  const { t } = useI18n()
  const [state, setState] = useState<'off' | 'on' | 'na' | '...'>('...')
  const [error,setError]=useState('')
  const inv = (window as any).__TAURI__?.core?.invoke
  useEffect(() => {
    if (!inv) { setState('na');setError('desktop_na'); return }
    inv('plugin:autostart|is_enabled')
      .then((on: boolean) => setState(on ? 'on' : 'off')).catch((e:unknown) => {setState('off');setError(String(e))})
  }, [])
  const flip = () => {
    if (!inv) return
    const enable = state !== 'on'
    inv('plugin:autostart|' + (enable ? 'enable' : 'disable'))
      .then(() => {setState(enable ? 'on' : 'off');setError('')}).catch((e:unknown) => setError(String(e)))
  }
  const on = state === 'on'
  const tip = error && state !== 'na' ? (error === 'desktop_na' ? t('app.autostartDesktopMissing') : error)
    : state === 'na' ? t('app.autostartNa')
    : state === '...' ? t('app.autostartLoading')
    : on ? t('app.autostartOn') : t('app.autostartOff')
  return <Tooltip>
    <TooltipTrigger asChild>
      <Button variant="ghost" size="icon" className={`relative size-7 text-ink2${on ? ' text-primary' : ''}`}
        disabled={state === 'na' || state === '...'} onClick={flip}>
        <Power size={14} />
      </Button>
    </TooltipTrigger>
    <TooltipContent side="top">{tip}</TooltipContent>
  </Tooltip>
}

function PlainTextNotice() {
  const { t } = useI18n()
  const host = typeof location !== 'undefined' ? location.hostname : ''
  const local = ['localhost', '127.0.0.1', '::1', '[::1]'].includes(host)
  const plain = typeof location !== 'undefined' && location.protocol === 'http:' && !local
  const [off, setOff] = useState(() => sessionStorage.getItem('st_plain_notice_off') === '1')
  if (!plain || off) return null
  return (
    <div className="border-b border-warning/35 bg-warning/10 px-4 py-1.5">
      <InlineAlert
        variant="warning"
        className="border-0 bg-transparent p-0"
        onDismiss={() => {
          sessionStorage.setItem('st_plain_notice_off', '1')
          setOff(true)
        }}
      >
        {t('app.plainTextWarn')}
      </InlineAlert>
    </div>
  )
}

export default function App() {
  const { t } = useI18n()
  const rawRoute = useHashRoute()
  const qIdx = rawRoute.indexOf('?')
  const route = qIdx >= 0 ? rawRoute.slice(0, qIdx) : rawRoute
  const searchParams = useMemo(
    () => (qIdx >= 0 ? new URLSearchParams(rawRoute.slice(qIdx + 1)) : null),
    [rawRoute, qIdx],
  )
  const focusId = searchParams?.get('focus') ?? ''
  const sessionJump = useMemo(() => {
    if (route !== 'sessions' || !searchParams) return null
    const sessionKey = searchParams.get('key') ?? ''
    if (!sessionKey) return null
    const file = searchParams.get('file') ?? ''
    const msgRaw = searchParams.get('msg')
    const parsedMsg = msgRaw !== null && msgRaw !== '' ? Number(msgRaw) : null
    return {
      sessionKey,
      focusFile: file || null,
      focusFileIndex: parsedMsg !== null && Number.isFinite(parsedMsg) ? parsedMsg : null,
      highlightQuery: searchParams.get('hl') || null,
    }
  }, [route, searchParams])
  const canon = CANON[route] ?? route   // 旧路由重定向到合并页（导航高亮/标题跟随新页）
  const { dark, toggle } = useTheme()
  const [space, setSpace] = useSpace()
  const [mobileNavOpen, setMobileNavOpen] = useState(false)
  const [collapsed, setCollapsed] = useState(() => localStorage.getItem('shutong_side_collapsed') === '1')
  const [openGroups, setOpenGroups] = useState<Record<string, boolean>>(() => {
    const flowHit = COLLAPSIBLE_GROUPS[0].items.some(([k]) => k === canon)
    const sysHit = COLLAPSIBLE_GROUPS[1].items.some(([k]) => k === canon)
    return { flow: flowHit, sys: sysHit }
  })

  useEffect(() => {
    const hitGroup = COLLAPSIBLE_GROUPS.find(g => g.items.some(([k]) => k === canon))
    if (hitGroup) setOpenGroups(prev => prev[hitGroup.key] ? prev : { ...prev, [hitGroup.key]: true })
  }, [canon])

  useEffect(() => {
    setMobileNavOpen(false)
  }, [rawRoute])

  useEffect(() => {
    if (!mobileNavOpen) return
    const onEsc = (e: KeyboardEvent) => { if (e.key === 'Escape') setMobileNavOpen(false) }
    addEventListener('keydown', onEsc)
    const prev = document.body.style.overflow
    document.body.style.overflow = 'hidden'
    return () => {
      removeEventListener('keydown', onEsc)
      document.body.style.overflow = prev
    }
  }, [mobileNavOpen])

  const toggleSidebar = () => {
    setCollapsed(prev => {
      const next = !prev
      localStorage.setItem('shutong_side_collapsed', next ? '1' : '0')
      return next
    })
  }

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key === '[') {
        e.preventDefault()
        toggleSidebar()
      }
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [])

  const isMac = typeof navigator !== 'undefined' && /Mac|iPhone|iPad/i.test(navigator.platform || navigator.userAgent)
  const modKey = isMac ? '⌘' : 'Ctrl+'
  const isTauri = typeof window !== 'undefined' && Boolean((window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__)
  const isBleed = ['sessions', 'mem', 'search', 'review', 'settings', 'graph'].includes(canon)
  const navHit = NAV.find(n => n[0] === canon)
  const pageTitle = navHit ? t(navHit[2]) : (canon.startsWith('object') ? t('nav.object') : t('nav.dash'))

  const page = route === 'gov' ? <Governance />
    : route === 'search' ? <SearchPage />
    : (route === 'timeline' || route === 'activity') ? <Timeline />
    : route === 'mem' ? <Memories />
    : route === 'brief' ? <BriefingPage />
    : route === 'sessions' ? <SessionsPage initialTarget={sessionJump} />
    : route === 'adj' ? <ReviewPage initialKind="flag" />
    : route === 'review' ? <ReviewPage />
    : route === 'rules' ? <RulesPage />
    : route === 'flags' ? <ReviewPage initialKind="flag" />
    : route === 'pend' ? <ReviewPage initialKind="pending" />
    : route === 'crystals' ? <WikiPage initialTab="crystals" />
    : route === 'graph' ? <GraphHub />
    : route === 'lineage' ? <GraphHub initialView="lineage" focusId={focusId} />
    : route === 'sources' ? <SourcesPage />
    : route === 'agent' ? <TaskCenter initialTab="agent" />
    : route === 'tree' ? <GraphHub initialView="tree" />
    : route.startsWith('object') ? <ObjectDetailPage />
    : route === 'wiki' ? <WikiPage />
    : route === 'skills' ? <SkillsPage />
    : route === 'artifacts' ? <WikiPage initialTab="artifacts" />
    : route === 'queue' ? <TaskCenter initialTab="queue" />
    : route === 'auto' ? <TaskCenter initialTab="auto" />
    : route === 'conn' ? <ConnectionsPage />
    : route === 'remote' ? <RemoteAccessPage />
    : route === 'logs' ? <LogsPage />
    : route === 'backup' ? <SettingsHub tab="backup" />
    : route === 'settings' ? <SettingsHub tab="general" />
    : <Dash />
  const showNavLabels = !collapsed || mobileNavOpen
  const mobileTabRoutes = new Set(['dash', 'sessions', 'mem', 'search'])
  const mobileMoreActive = !mobileTabRoutes.has(canon || 'dash')
  return (
    <div className="flex min-h-screen flex-col">
      <PlainTextNotice />
      <div className="shell min-h-0 flex-1">
        {mobileNavOpen && (
          <div
            className="mobile-nav-backdrop"
            aria-hidden="true"
            onClick={() => setMobileNavOpen(false)}
          />
        )}
        <aside
          aria-label={t('app.navAria')}
          className={`side${collapsed ? ' collapsed' : ''}${mobileNavOpen ? ' mobile-open' : ''}`}
        >
          {isTauri && <div className="drag-strip max-[850px]:hidden" data-tauri-drag-region />}
          <div className={`logo ${!showNavLabels ? 'justify-center px-0' : 'justify-between'}`}>
            <div className="flex min-w-0 flex-row items-center gap-2">
              <img src={`${import.meta.env.BASE_URL}favicon.svg`} width={22} height={22} alt="" />
              {showNavLabels && <div className="min-w-0"><b>{t('app.brand')}</b><small>{t('app.subtitle')}</small></div>}
            </div>
            {!collapsed && (
              <button
                type="button"
                onClick={toggleSidebar}
                title={`${t('app.collapseSidebar')} (${modKey}[)`}
                aria-label={t('app.collapseSidebar')}
                className="inline-flex size-6 cursor-pointer items-center justify-center rounded-[4px] text-subtle hover:bg-card2 hover:text-ink max-[850px]:hidden"
              >
                <PanelLeftClose size={14} />
              </button>
            )}
            <button
              type="button"
              onClick={() => setMobileNavOpen(false)}
              aria-label={t('app.closeNav')}
              className="hidden size-7 cursor-pointer items-center justify-center rounded-[6px] text-ink2 hover:bg-card2 hover:text-ink max-[850px]:inline-flex"
            >
              <X size={16} />
            </button>
          </div>
          {!showNavLabels ? (
            <div className="mb-2 flex flex-col items-center gap-1">
              <button
                type="button"
                onClick={toggleSidebar}
                title={`${t('app.expandSidebar')} (${modKey}[)`}
                aria-label={t('app.expandSidebar')}
                className="inline-flex size-8 cursor-pointer items-center justify-center rounded-[6px] text-ink2 hover:bg-card2 hover:text-ink max-[850px]:hidden"
              >
                <PanelLeftOpen size={15} />
              </button>
              <button
                type="button"
                onClick={() => dispatchEvent(new CustomEvent('shutong-open-search'))}
                title={`${t('app.globalSearch')} (${modKey}K)`}
                aria-label={t('app.globalSearch')}
                className="inline-flex size-8 cursor-pointer items-center justify-center rounded-[6px] border border-border bg-background/70 text-subtle hover:bg-card2 hover:text-ink"
              >
                <Search size={13.5} />
              </button>
            </div>
          ) : (
            <div className="mx-0.5 mb-2.5 flex flex-col gap-1.5">
              <SpaceSwitcher space={space} setSpace={setSpace} full />
              <button
                type="button"
                onClick={() => { setMobileNavOpen(false); dispatchEvent(new CustomEvent('shutong-open-search')) }}
                className="flex h-7 cursor-pointer items-center gap-2 rounded-[6px] border border-border bg-background/70 px-2 text-xs text-subtle transition-colors hover:border-line-strong hover:text-ink"
              >
                <Search size={12.5} /><span>{t('app.searchEllipsis')}</span>
                <kbd className="ml-auto hidden rounded-[4px] border border-border bg-card2 px-1 py-px font-mono text-[10px] text-subtle sm:inline">{modKey}K</kbd>
              </button>
            </div>
          )}
        <nav>
          <div className="nav-group first">{t('nav.core')}</div>
          {CORE_NAV.map(([k, lk]) => {
            const label = t(lk)
            return (
              <a key={k} href={`#/${k}`} onClick={() => setMobileNavOpen(false)} title={!showNavLabels ? label : undefined} className={canon === k ? 'on font-semibold' : ''}>
                <Icon name={k} size={15} />{showNavLabels && <span>{label}</span>}
              </a>
            )
          })}
          {COLLAPSIBLE_GROUPS.map(g => {
            const isOpen = !showNavLabels || mobileNavOpen || !!openGroups[g.key]
            const groupLabel = t(g.labelKey)
            return <div key={g.key} className={!showNavLabels ? 'mt-2 border-t border-border pt-1.5' : 'mt-1.5'}>
              {showNavLabels && (
                mobileNavOpen ? (
                  <div className="nav-group">{groupLabel}</div>
                ) : (
                  <button type="button" onClick={() => setOpenGroups(p => ({ ...p, [g.key]: !p[g.key] }))}
                    className="nav-toggle flex w-full items-center justify-between px-2 py-1 text-[10px] font-semibold tracking-wider text-subtle uppercase hover:text-ink2">
                    <span>{groupLabel}</span>
                    <ChevronRight size={11} className={`transition-transform ${isOpen ? 'rotate-90' : ''}`} />
                  </button>
                )
              )}
              {isOpen && g.items.map(([k, lk]) => {
                const label = t(lk)
                return (
                  <a key={k} href={`#/${k}`} onClick={() => setMobileNavOpen(false)} title={!showNavLabels ? `${groupLabel} · ${label}` : undefined} className={canon === k ? 'on font-semibold' : ''}>
                    <Icon name={k} size={15} />{showNavLabels && <span>{label}</span>}
                  </a>
                )
              })}
            </div>
          })}
        </nav>
        <div className="side-foot">
          {showNavLabels && (
            <div className="mb-1 flex items-center gap-2 px-2 py-1 text-[11px] text-subtle">
              <span className="size-1.5 shrink-0 rounded-full bg-success" aria-hidden="true" />
              <span className="font-mono">v{__APP_VERSION__}</span>
              <span className="ml-auto truncate text-[10px]">{space}</span>
            </div>
          )}
          {showNavLabels && isMobileShell() && (
            <Button
              variant="outline"
              size="sm"
              className="mb-1.5 h-8 w-full justify-start gap-2 px-2.5 text-xs text-ink2"
              onClick={() => {
                setMobileNavOpen(false)
                location.href = MOBILE_SETUP_URL
              }}
            >
              <Link2 size={13} />
              <span>{t('app.switchHost')}</span>
            </Button>
          )}
          <div className={`flex items-center gap-1 ${!showNavLabels ? 'flex-col' : 'justify-between px-1'}`}>
            <Tooltip>
              <TooltipTrigger asChild>
                <Button variant="ghost" size="icon" className="size-7 text-ink2" onClick={toggle} aria-label={dark ? t('app.switchToLight') : t('app.switchToDark')}>
                  {dark ? <Sun size={14} /> : <Moon size={14} />}
                </Button>
              </TooltipTrigger>
              <TooltipContent side="top">{dark ? t('app.themeLight') : t('app.themeDark')}</TooltipContent>
            </Tooltip>
            <LangToggleButton />
            <DesktopUpdate />
            <LoginAutostart />
            <Tooltip>
              <TooltipTrigger asChild>
                <a className="inline-flex size-7 items-center justify-center rounded-[6px] text-ink2 transition-colors hover:bg-card2 hover:text-ink" href="/docs" aria-label={t('app.docs')}>
                  <BookOpen size={14} />
                </a>
              </TooltipTrigger>
              <TooltipContent side="top">{t('app.docs')}</TooltipContent>
            </Tooltip>
          </div>
        </div>
      </aside>
      <CommandPalette />
      <AuthGate />
      <RemoteKeyGate />
      <main className={`main${isBleed ? ' main-bleed' : ''}`}>
        <div className="topbar" data-tauri-drag-region>
          <div className="flex min-w-0 items-center gap-2" data-tauri-drag-region>
            <button
              type="button"
              onClick={() => setMobileNavOpen(true)}
              aria-label={t('app.openNav')}
              className="hidden size-7 shrink-0 cursor-pointer items-center justify-center rounded-[6px] border border-border bg-card/70 text-ink2 hover:bg-card2 hover:text-ink max-[850px]:inline-flex"
            >
              <Menu size={15} />
            </button>
            <h1 className="truncate" data-tauri-drag-region>{pageTitle}</h1>
            <span className="hidden shrink-0 rounded-[4px] border border-border bg-card2/60 px-1.5 py-0.5 font-mono text-[10px] text-subtle sm:inline">
              /{canon || 'dash'}
            </span>
          </div>
          <div className="ops shrink-0">
            {collapsed && <span className="max-[850px]:hidden"><SpaceSwitcher space={space} setSpace={setSpace} /></span>}
            <span className="hidden items-center gap-1.5 font-mono text-[11px] text-subtle md:inline-flex" data-tauri-drag-region>
              <kbd className="rounded-[4px] border border-border bg-card px-1 py-px text-[10px]">{modKey}[</kbd>
              <span>{t('app.sidebarHint')}</span>
              <span className="opacity-40">·</span>
              <kbd className="rounded-[4px] border border-border bg-card px-1 py-px text-[10px]">{modKey}K</kbd>
              <span>{t('app.searchHint')}</span>
            </span>
            <button
              type="button"
              onClick={() => dispatchEvent(new CustomEvent('shutong-open-search'))}
              aria-label={t('app.globalSearch')}
              className="hidden size-7 cursor-pointer items-center justify-center rounded-[6px] text-ink2 hover:bg-card2 hover:text-ink max-[850px]:inline-flex"
            >
              <Search size={14} />
            </button>
            <LangToggleButton mobileOnly />
            <button
              type="button"
              onClick={toggle}
              aria-label={dark ? t('app.switchToLight') : t('app.switchToDark')}
              className="hidden size-7 cursor-pointer items-center justify-center rounded-[6px] text-ink2 hover:bg-card2 hover:text-ink max-[850px]:inline-flex"
            >
              {dark ? <Sun size={14} /> : <Moon size={14} />}
            </button>
          </div>
        </div>
        {isBleed ? <div className="shrink-0 px-3.5 pt-3 md:px-5"><ModelSetup /></div> : <ModelSetup />}
        {page}
      </main>
      <nav aria-label={t('app.mobileNavAria')} className="mobile-bottom-nav">
        {(['dash', 'sessions', 'mem', 'search'] as const).map(k => {
          const item = CORE_NAV.find(([id]) => id === k)
          const label = item ? t(item[1]) : k
          const on = (canon || 'dash') === k
          return (
            <a key={k} href={`#/${k}`} className={on ? 'on' : ''}>
              <Icon name={k} size={16} />
              <span>{label}</span>
            </a>
          )
        })}
        <button
          type="button"
          onClick={() => setMobileNavOpen(true)}
          aria-expanded={mobileNavOpen}
          className={mobileMoreActive ? 'on' : ''}
        >
          <MoreHorizontal size={16} />
          <span>{t('app.more')}</span>
        </button>
      </nav>
    </div>
    </div>
  )
}
