import { SectionBlock } from '@/components/layout/PageShell'
import { InlineAlert } from '@/components/ui/alert'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { apiGet, apiPost } from '../../api'
import { t, useI18n } from '../../i18n'
import { useEffect, useRef, useState } from 'react'
import { useApi, useArm } from '../../shared'

type RemoteStatus = {
  running: boolean
  mode: 'quick' | 'account' | null
  url: string | null
  error_diag: string | null
  started_at: string | null
  key_configured: boolean
  cloudflared_ready: boolean
  auto_start?: { desired: boolean; mode: string | null }
  public_url?: string
}

const remoteErrMsg = (e: unknown) => {
  const s = e instanceof Error ? e.message : String(e)
  return (s.includes('\u672a\u77e5\u7aef\u70b9') || s.includes('Unknown endpoint')) ? t('settings.remote404') : s
}

export function RemoteAccess() {
  const { t } = useI18n()
  const { data: st, err, reload } = useApi<RemoteStatus>('/api/v2/remote/status')
  const [arm, armIt, disarm] = useArm()
  const [probing, setProbing] = useState(false)
  const [msg, setMsg] = useState(''), [bad, setBad] = useState(false)
  const [token, setToken] = useState('')
  const [keyFull, setKeyFull] = useState<string | null>(null)
  const [keyShown, setKeyShown] = useState(false)
  const probeRef = useRef<ReturnType<typeof setInterval> | null>(null)
  const clearProbe = () => { if (probeRef.current) { clearInterval(probeRef.current); probeRef.current = null } }
  useEffect(() => clearProbe, [])

  useEffect(() => {
    if (probing && st?.running) { clearProbe(); setProbing(false); setBad(false); setMsg(t('settings.remoteStartedMsg')) }
  }, [probing, st?.running, t])
  const beginProbe = (label: string) => {
    clearProbe()
    setProbing(true); setBad(false); setMsg(label)
    const t0 = Date.now()
    probeRef.current = setInterval(() => {
      reload()
      if (Date.now() - t0 > 30000) {
        clearProbe(); setProbing(false)
        setBad(true); setMsg(t('settings.remoteTimeoutMsg'))
      }
    }, 2000)
  }

  const start = async (body: { mode: 'quick' } | { mode: 'account'; token: string }) => {
    setBad(false); setMsg(t('settings.remoteCmdSent'))
    try {
      await apiPost('/api/v2/remote/start', body)
      beginProbe(body.mode === 'quick' && st?.cloudflared_ready === false ? t('settings.remoteDownloadingCf') : t('settings.remoteStartingTunnel'))
    } catch (e) { setBad(true); setMsg(remoteErrMsg(e)) }
  }
  const stop = async () => {
    disarm()
    try { await apiPost('/api/v2/remote/stop', {}); setBad(false); setMsg(t('settings.remoteStoppedMsg')); reload() }
    catch (e) { setBad(true); setMsg(remoteErrMsg(e)) }
  }

  useEffect(() => { apiGet<{ key: string }>('/api/v2/remote/key').then(d => setKeyFull(d.key || null)).catch(() => {}) }, [])
  const copyText = async (v: string, ok: string) => {
    try { await navigator.clipboard.writeText(v); setBad(false); setMsg(ok) }
    catch { setBad(true); setMsg(t('common.copyFailed')) }
  }
  const revealKey = async () => {
    setKeyShown(true)
    try {
      const k = keyFull ?? (await apiGet<{ key: string }>('/api/v2/remote/key')).key
      setKeyFull(k); void copyText(k, t('settings.remoteKeyRevealed'))
    } catch (e) { setBad(true); setMsg(remoteErrMsg(e)) }
  }
  const rotate = async () => {
    disarm()
    try {
      const r = await apiPost<{ key: string }>('/api/v2/remote/key/rotate', {})
      setKeyFull(r.key || null); setKeyShown(true)
      setPairLeft(0)
      if (r.key) void copyText(r.key, t('settings.remoteKeyRotated'))
      reload()
    } catch (e) { setBad(true); setMsg(remoteErrMsg(e)) }
  }

  const [pairUrl, setPairUrl] = useState<string | null>(null)
  const [pairLeft, setPairLeft] = useState(0)
  const [pairBusy, setPairBusy] = useState(false)
  const [pubUrl, setPubUrl] = useState('')
  useEffect(() => { if (st?.public_url !== undefined) setPubUrl(st.public_url) }, [st?.public_url])
  const savePubUrl = async () => {
    setBad(false)
    try {
      const r = await apiPost<{ ok?: boolean; public_url?: string; error?: string }>('/api/v2/remote/public_url', { url: pubUrl })
      if (r.ok === false) throw new Error(r.error || t('common.operationFailed'))
      setBad(false); setMsg(r.public_url ? t('settings.remotePubSaved', { url: r.public_url }) : t('settings.remotePubCleared'))
      reload()
    } catch (e) { setBad(true); setMsg(remoteErrMsg(e)) }
  }
  const pairTimer = useRef<ReturnType<typeof setInterval> | null>(null)
  useEffect(() => () => { if (pairTimer.current) clearInterval(pairTimer.current) }, [])
  const genPair = async () => {
    setPairBusy(true); setBad(false)
    try {
      const r = await apiPost<{ url: string; expires_in?: number }>('/api/v2/remote_pair', {})
      setPairUrl(r.url || null); setPairLeft(r.expires_in ?? 600)
      if (pairTimer.current) clearInterval(pairTimer.current)
      pairTimer.current = setInterval(() => setPairLeft(v => {
        if (v <= 1) { if (pairTimer.current) { clearInterval(pairTimer.current); pairTimer.current = null } return 0 }
        return v - 1
      }), 1000)
      setMsg(t('settings.remotePairCreated', { secs: r.expires_in ?? 600 }))
    } catch (e) { setBad(true); setMsg(remoteErrMsg(e)) }
    finally { setPairBusy(false) }
  }

  const busy = probing
  const notReady = st?.cloudflared_ready === false
  const hasKey = !!keyFull || !!st?.key_configured
  const keyMask = keyFull ? keyFull.slice(0, 6) + '…' : st?.key_configured ? '••••••' : t('settings.remoteMaskNone')
  const modeText = st?.mode === 'quick' ? t('settings.remoteModeQuick') : st?.mode === 'account' ? t('settings.remoteModeAccount') : ''
  return <SectionBlock
    title={t('settings.remoteTitle')}
    description={t('settings.remoteDesc')}
    actions={err ? <Badge variant="warning">{t('settings.remoteUnknown')}</Badge> : st?.running ? <Badge variant="success">{t('common.enabled')}</Badge> : <Badge variant="secondary">{t('settings.remoteStatusOff')}</Badge>}
  >
    <div className="space-y-2.5 px-4 py-3">
      <div className="flex flex-wrap items-center gap-2.5">
        {st?.running ? <>
          <span className="inline-block size-2 rounded-full bg-success" aria-hidden="true" />
          <span className="text-[13px] text-ink">{t('settings.remoteActivePrefix', { mode: modeText })}</span>
          {st.auto_start?.desired && <span className="text-xs text-subtle">{t('settings.remoteAutoRestore')}</span>}
          {st.url && <button type="button" title={t('settings.remoteCopyUrlTitle')}
            className="max-w-full truncate rounded-[6px] border border-border bg-card2 px-2 py-0.5 font-mono text-xs text-primary transition-colors hover:border-primary/40"
            onClick={() => void copyText(st.url!, t('settings.remoteUrlCopied'))}>{st.url}</button>}
          {arm === 'stop'
            ? <><Button size="sm" variant="destructive" onClick={stop}>{t('settings.remoteConfirmStop')}</Button><Button size="sm" variant="ghost" onClick={disarm}>{t('common.cancel')}</Button></>
            : <Button size="sm" variant="outline" disabled={busy} onClick={() => armIt('stop')}>{t('settings.remoteStopBtn')}</Button>}
        </> : <>
          <span className="inline-block size-2 rounded-full bg-muted-foreground/50" aria-hidden="true" />
          <span className="text-[13px] text-subtle">{err ? t('settings.remoteStatusNa') : t('settings.remoteStatusOff')}</span>
          <Button size="sm" disabled={busy || !!err} onClick={() => start({ mode: 'quick' })}>
            {busy ? t('settings.remoteStartingBtn') : notReady ? t('settings.remoteStartCfBtn') : t('settings.remoteStartQuickBtn')}
          </Button>
        </>}
        {busy && !st?.running && <span className="text-xs text-subtle">{t('settings.remotePollHint')}</span>}
      </div>
      {st?.error_diag && <InlineAlert variant="error" className="py-1.5 text-xs">{st.error_diag}</InlineAlert>}
      {err && <InlineAlert variant="warning" className="py-1.5 text-xs">{t('settings.remoteErrBanner', { err: remoteErrMsg(err) })}</InlineAlert>}
      {msg && <InlineAlert variant={bad ? 'error' : 'info'} className="py-1.5 text-xs">{msg}</InlineAlert>}
      <details>
        <summary className="cursor-pointer select-none text-xs font-medium text-ink2 transition-colors hover:text-ink">{t('settings.remoteAccountSummary')}</summary>
        <div className="mt-2 flex flex-wrap items-center gap-2">
          <Input type="password" uiSize="sm" value={token} aria-label="Cloudflare Tunnel Token" placeholder="Cloudflare Tunnel Token"
            className="max-w-xs" onChange={e => setToken(e.target.value)} />
          <Button size="sm" variant="outline" disabled={busy || !!err || !token.trim()} onClick={() => start({ mode: 'account', token: token.trim() })}>{t('settings.remoteStartNamedBtn')}</Button>
          <span className="text-xs text-subtle">{t('settings.remoteAccountHint')}</span>
        </div>
      </details>
    </div>
    <div className="space-y-1.5 px-4 py-3">
      <div className="flex flex-wrap items-center gap-2">
        <span className="text-[12.5px] font-medium text-ink">{t('settings.remoteKeyLabel')}</span>
        <code className="rounded-[6px] border border-border bg-card2 px-2 py-0.5 font-mono text-xs text-ink">{keyShown && keyFull ? keyFull : keyMask}</code>
        {keyShown
          ? <Button size="xs" variant="ghost" onClick={() => setKeyShown(false)}>{t('settings.remoteHideBtn')}</Button>
          : <Button size="xs" variant="ghost" disabled={!hasKey} onClick={revealKey}>{t('settings.remoteShowBtn')}</Button>}
        {keyShown && keyFull && <Button size="xs" variant="ghost" onClick={() => void copyText(keyFull, t('settings.remoteKeyCopied'))}>{t('settings.remoteCopyBtn')}</Button>}
        {arm === 'rotate'
          ? <><Button size="xs" variant="destructive" onClick={rotate}>{t('settings.remoteConfirmRotate')}</Button><Button size="xs" variant="ghost" onClick={disarm}>{t('common.cancel')}</Button></>
          : <Button size="xs" variant="outline" disabled={!hasKey} onClick={() => armIt('rotate')}>{t('settings.remoteRotateBtn')}</Button>}
      </div>
      <p className="m-0 text-xs text-subtle">{t('settings.remoteKeyDesc')}</p>
    </div>
    <div className="space-y-2 px-4 py-3">
      <div className="flex flex-wrap items-center gap-2">
        <span className="text-[12.5px] font-medium text-ink">{t('settings.remotePairTitle')}</span>
        <Button size="sm" variant="outline" disabled={(!st?.running && !st?.public_url) || pairBusy}
          title={st?.running || st?.public_url ? t('settings.remotePairTitleReady') : t('settings.remotePairTitleDisabled')}
          onClick={genPair}>{pairBusy ? t('settings.remotePairGenBusy') : t('settings.remotePairGenBtn')}</Button>
        {!st?.running && !st?.public_url && <span className="text-xs text-subtle">{t('settings.remotePairNeedTunnel')}</span>}
        {pairUrl && (pairLeft > 0
          ? <>
            <code title={t('settings.remotePairCopyTitle')} onClick={() => void copyText(pairUrl, t('settings.remotePairCopied'))}
              className="max-w-full cursor-pointer truncate rounded-[6px] border border-border bg-card2 px-2 py-0.5 font-mono text-xs text-primary transition-colors hover:border-primary/40">{pairUrl}</code>
            <span className="text-xs tabular-nums text-subtle">{pairLeft}s</span>
            <Button size="xs" variant="ghost" onClick={() => void copyText(pairUrl, t('settings.remotePairCopied'))}>{t('settings.remoteCopyBtn')}</Button>
          </>
          : <span className="text-xs text-destructive">{t('settings.remotePairExpired')}</span>)}
      </div>
      <p className="m-0 text-xs text-subtle">{t('settings.remotePairDesc')}</p>
      <div className="flex flex-wrap items-center gap-2 pt-1">
        <span className="text-[12.5px] font-medium text-ink">{t('settings.remotePubTitle')}</span>
        <Input uiSize="sm" value={pubUrl} aria-label={t('settings.remotePubAria')} placeholder={t('settings.remotePubPh')}
          className="max-w-sm" onChange={e => setPubUrl(e.target.value)} />
        <Button size="sm" variant="outline" onClick={() => void savePubUrl()}>{t('common.save')}</Button>
        {st?.public_url && <Badge variant="success">{t('common.enabled')}</Badge>}
      </div>
      <p className="m-0 text-xs text-subtle">{t('settings.remotePubDesc')}</p>
    </div>
  </SectionBlock>
}
