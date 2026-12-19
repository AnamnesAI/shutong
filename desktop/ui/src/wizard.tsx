import { useState, useEffect } from 'react'
import { apiGet, apiPost } from './api'
import { Clamp, States, useApi } from './shared'
import { useI18n, type MessageKey } from './i18n'
import { Button } from '@/components/ui/button'
import { Badge } from '@/components/ui/badge'
import { Input } from '@/components/ui/input'
import { InlineAlert } from '@/components/ui/alert'
import { Checkbox } from '@/components/ui/switch'
import { SectionBlock } from '@/components/layout/PageShell'
import { Sel } from './sel'

const text = (v: unknown) => String(v ?? '')
type Row = Record<string, any>

interface BackupInfo {
  ok: boolean
  dir: string
  counts: Record<string, number>
}

export function BackupWizard() {
  const { t } = useI18n()
  const [backup, setBackup] = useState<BackupInfo | null>(null)
  const [preview, setPreview] = useState<any>(null)
  const [dir, setDir] = useState('')
  const [busyKey, setBusyKey] = useState<'' | 'backingUp' | 'previewing' | 'restoring'>('')
  const [msg, setMsg] = useState(''), [bad, setBad] = useState(false)
  const busy = busyKey ? t(`wizard.${busyKey}` as MessageKey) : ''

  const create = () => {
    setBusyKey('backingUp'); setMsg(''); setBad(false)
    apiGet<BackupInfo>('/api/backup/create')
      .then(r => { setBackup(r); setDir(r.dir); setPreview(null) })
      .catch(e => { setBad(true); setMsg(String(e)) })
      .finally(() => setBusyKey(''))
  }
  const doPreview = () => {
    if (!dir) return
    setBusyKey('previewing'); setMsg(''); setBad(false); setPreview(null)
    apiGet(`/api/restore/preview?dir=${encodeURIComponent(dir)}`)
      .then(setPreview).catch(e => { setBad(true); setMsg(String(e)) })
      .finally(() => setBusyKey(''))
  }
  const doRestore = () => {
    if (!dir) return
    setBusyKey('restoring'); setMsg(''); setBad(false)
    apiPost<{ imported_memories?: number; note?: string }>('/api/backup/restore', { dir })
      .then(r => setMsg(t('wizard.restoredMsg', { n: r.imported_memories ?? 0, note: r.note ?? '' })))
      .catch(e => { setBad(true); setMsg(String(e)) })
      .finally(() => setBusyKey(''))
  }

  return (
    <SectionBlock
      title={t('wizard.backupTitle')}
      description={t('wizard.backupDesc')}
      bodyClassName="p-4 space-y-3 text-xs"
    >
      <div className="flex flex-wrap items-center gap-2">
        <Button size="sm" onClick={create} disabled={busyKey !== ''}>{t('wizard.createBackupBtn')}</Button>
        <Input
          placeholder={t('wizard.backupDirPh')}
          uiSize="sm"
          className="min-w-[200px] flex-1"
          disabled={busyKey !== ''}
          value={dir}
          onChange={e => { setDir(e.target.value); setPreview(null) }}
        />
        <Button size="sm" variant="outline" onClick={doPreview} disabled={!dir || busyKey !== ''}>{t('wizard.previewBtn')}</Button>
        <Button size="sm" onClick={doRestore} disabled={!dir || !preview?.ok || busyKey !== ''}>{t('wizard.restoreBtn')}</Button>
      </div>
      {busy && <InlineAlert variant="info" className="py-1.5 text-xs">{busy}</InlineAlert>}
      {msg && <InlineAlert variant={bad ? 'error' : 'success'} className="py-1.5 text-xs">{msg}</InlineAlert>}
      {backup && (
        <div className="space-y-1.5 rounded-[6px] border border-border bg-side-bg p-3 text-ink2">
          <div>{t('wizard.backupDone')}<code className="font-mono text-[11px]">{backup.dir}</code></div>
          <div className="flex flex-wrap gap-1.5">
            {Object.entries(backup.counts).map(([k, v]) => (
              <Badge key={k} variant="secondary" className="font-mono tabular-nums">{k}={v}</Badge>
            ))}
          </div>
          <div className="text-[11px] text-subtle">{t('wizard.backupExcludes')}</div>
        </div>
      )}
      {preview && (
        <div className="rounded-[6px] border border-border bg-side-bg px-3 py-2 text-ink">
          {t('wizard.previewLine', { n: String(preview.will_import_memories) })}
        </div>
      )}
      <BackupHistory key={backup?.dir} onPick={d => { if (!busyKey) { setDir(d); setPreview(null) } }} />
    </SectionBlock>
  )
}

export function BackupHistory({ onPick }: { onPick: (dir: string) => void }) {
  const { t } = useI18n()
  interface HItem { dir: string; name: string; valid: boolean }
  const { data, err, loading } = useApi<HItem[]>('/api/backup/history')
  return (
    <div className="space-y-1.5">
      <div className="font-mono text-[11px] font-semibold uppercase tracking-wider text-subtle">{t('wizard.historyHeader')}</div>
      <States loading={loading} err={err} empty={!data || data.length === 0}>
        <div className="divide-y divide-border rounded-[6px] border border-border">
          {(data ?? []).map((b, i) => (
            <div
              key={i}
              role="button"
              tabIndex={0}
              onClick={() => onPick(b.dir)}
              onKeyDown={e => { if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); onPick(b.dir) } }}
              className={`flex cursor-pointer items-center gap-2 px-3 py-2 text-xs transition-colors hover:bg-card2/50${b.valid ? '' : ' opacity-55'}`}
            >
              <Badge variant={b.valid ? 'success' : 'destructive'}>{b.valid ? t('wizard.valid') : t('wizard.invalid')}</Badge>
              <span className="truncate font-mono text-ink"><Clamp text={b.name} n={48} /></span>
            </div>
          ))}
        </div>
      </States>
    </div>
  )
}

const SETTING_PARTS: [string, MessageKey][] = [
  ['config', 'wizard.part.config'],
  ['model_slots', 'wizard.part.model_slots'],
  ['llm', 'wizard.part.llm'],
  ['tokens', 'wizard.part.tokens'],
  ['remote_access', 'wizard.part.remote_access'],
]

export function NmemImport() {
  const { t } = useI18n()
  const [path, setPath] = useState('')
  const [msg, setMsg] = useState(''), [bad, setBad] = useState(false)
  const [busy, setBusy] = useState(false)
  const run = async () => {
    if (!path.trim()) { setMsg(t('wizard.nmemNeedPath')); setBad(true); return }
    setBusy(true); setMsg(t('wizard.importing')); setBad(false)
    try {
      const r = await apiPost<Row>('/api/v2/import/nmem', { path: path.trim() })
      const m = (r.memories || {}) as Row, sc = (r.sources || {}) as Row
      setMsg(t('wizard.nmemDone', {
        written: text(m.written),
        filtered: text(m.filtered),
        skipped: text(m.skipped),
        sources: text(sc.written),
        enqueued: r.ingest_enqueued ? t('wizard.nmemEnqueued') : '',
      }))
    } catch (e) { setBad(true); setMsg(String(e)) }
    setBusy(false)
  }
  return (
    <SectionBlock
      title={t('wizard.nmemTitle')}
      description={t('wizard.nmemDesc')}
      bodyClassName="p-4 space-y-2.5 text-xs"
    >
      <div className="flex flex-wrap items-center gap-2">
        <Input uiSize="sm" value={path} onChange={e => setPath(e.target.value)} placeholder={t('wizard.nmemPh')} className="min-w-[240px] flex-1" />
        <Button size="sm" disabled={busy || !path.trim()} onClick={run}>{busy ? t('wizard.importing') : t('wizard.importBtn')}</Button>
      </div>
      {msg && <InlineAlert variant={bad ? 'error' : 'info'} className="py-1.5 text-xs">{msg}</InlineAlert>}
    </SectionBlock>
  )
}

export function SettingsBackup() {
  const { t } = useI18n()
  const [items, setItems] = useState<Row[]>([])
  const [dir, setDir] = useState('')
  const [strategy, setStrategy] = useState('merge')
  const [parts, setParts] = useState<string[]>(['config', 'model_slots'])
  const [msg, setMsg] = useState(''), [bad, setBad] = useState(false)
  const [busyKey, setBusyKey] = useState<'' | 'backingUp' | 'restoring'>('')
  const busy = busyKey ? t(`wizard.${busyKey}` as MessageKey) : ''
  const reload = () => { apiGet<Row[]>('/api/backup/settings/history').then(setItems).catch(() => {}) }
  useEffect(reload, [])
  const create = async () => {
    if (busyKey) return
    setBusyKey('backingUp'); setMsg(''); setBad(false)
    try { const r = await apiGet<{ ok: boolean; dir: string }>('/api/backup/settings/create'); setMsg(t('wizard.settingsBackedUp')); setDir(r.dir); reload() } catch (e) { setBad(true); setMsg(String(e)) }
    finally { setBusyKey('') }
  }
  const toggle = (p: string) => setParts(xs => xs.includes(p) ? xs.filter(x => x !== p) : [...xs, p])
  const restore = async () => {
    if (busyKey) return
    if (!dir || parts.length === 0) { setBad(true); setMsg(t('wizard.settingsNeedSel')); return }
    setBusyKey('restoring'); setMsg(''); setBad(false)
    try { const r = await apiPost<{ ok: boolean; results: Row[] }>('/api/backup/settings/restore', { dir, strategy, parts }); setMsg(t('wizard.settingsRestored', { list: r.results.map(x => `${x.part}=${x.action}`).join(', ') })) } catch (e) { setBad(true); setMsg(String(e)) }
    finally { setBusyKey('') }
  }
  return (
    <SectionBlock
      title={t('wizard.settingsTitle')}
      description={t('wizard.settingsDesc')}
      bodyClassName="p-4 space-y-2.5 text-xs"
    >
      <div className="flex flex-wrap items-center gap-2">
        <Button size="sm" disabled={busyKey !== ''} onClick={create}>{busyKey === 'backingUp' ? t('wizard.backingUp') : t('wizard.createSettingsBackup')}</Button>
        <Sel ariaLabel={t('wizard.selectSettingsBackupAria')} value={dir} onChange={e => setDir(e.target.value)} disabled={busyKey !== ''}>
          <option value="">{t('wizard.selectBackupOpt')}</option>
          {items.map(it => <option key={it.dir} value={it.dir}>{it.name} ({(it.parts || []).join(', ')})</option>)}
        </Sel>
        <Sel ariaLabel={t('wizard.strategyAria')} value={strategy} onChange={e => setStrategy(e.target.value)} title={t('wizard.strategyTitle')}>
          <option value="merge">{t('wizard.strategyMerge')}</option>
          <option value="replace">{t('wizard.strategyReplace')}</option>
          <option value="keep">{t('wizard.strategyKeep')}</option>
        </Sel>
      </div>
      <div className="flex flex-wrap gap-2">
        {SETTING_PARTS.map(([p, labelKey]) => (
          <div key={p} className="rounded-[6px] border border-border bg-side-bg/60 px-2.5 py-1">
            <Checkbox checked={parts.includes(p)} onCheckedChange={() => toggle(p)} label={t(labelKey)} />
          </div>
        ))}
      </div>
      <div className="flex flex-wrap items-center gap-2">
        <Button size="sm" variant="outline" disabled={!dir || busyKey !== ''} onClick={restore}>{busyKey === 'restoring' ? t('wizard.restoring') : t('wizard.restoreSelected')}</Button>
        {busy && <span className="text-primary">{busy}</span>}
      </div>
      {msg && <InlineAlert variant={bad ? 'error' : 'success'} className="py-1.5 text-xs">{msg}</InlineAlert>}
    </SectionBlock>
  )
}
