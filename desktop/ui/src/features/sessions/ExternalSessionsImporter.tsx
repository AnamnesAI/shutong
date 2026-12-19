import { InlineAlert } from '@/components/ui/alert'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/switch'
import { apiGet, apiPost } from '../../api'
import { intlLocale, useI18n } from '../../i18n'
import { useState } from 'react'
import { type Row, text } from '../../shared/workspaceHelpers'
import { HARNESS_TOOLS, toolLabel } from './types'

export function ExternalSessionsImporter({ onImported }: { onImported: () => void }) {
  const { t } = useI18n()
  const [tool, setTool] = useState('all')
  const [scanRows, setScanRows] = useState<Row[]>([])
  const [selected, setSelected] = useState<Record<string, boolean>>({})
  const [scanning, setScanning] = useState(false)
  const [importing, setImporting] = useState(false)
  const [scannedOnce, setScannedOnce] = useState(false)
  const [msg, setMsg] = useState('')
  const [bad, setBad] = useState(false)

  const scan = async (t = tool) => {
    setScanning(true); setBad(false); setMsg('')
    try {
      const rows = await apiGet<Row[]>(`/api/session_scan?tool=${encodeURIComponent(t)}&limit=30`)
      setScanRows(Array.isArray(rows) ? rows : [])
      setSelected({})
      setScannedOnce(true)
    } catch (e) {
      setBad(true); setMsg(String(e))
    }
    setScanning(false)
  }

  const pickTool = (t: string) => {
    setTool(t)
    if (scannedOnce) { void scan(t) }
  }

  const chosen = scanRows.filter(r => selected[text(r.file)])
  const allChecked = scanRows.length > 0 && chosen.length === scanRows.length

  const toggleAll = () => {
    if (allChecked) {
      setSelected({})
    } else {
      const next: Record<string, boolean> = {}
      scanRows.forEach(r => { next[text(r.file)] = true })
      setSelected(next)
    }
  }

  const importSelected = async () => {
    if (!chosen.length) return
    setImporting(true); setBad(false); setMsg('')
    try {
      const r = await apiPost<Row>('/api/v2/sessions/import_batch', {
        items: chosen.map(c => ({ file: text(c.file), tool: text(c.tool) })),
      }, { keepOkFalse: true })
      if (r.ok === false) {
        setBad(true); setMsg(text(r.error) || t('sessions.importFailed'))
      } else {
        const imp = Number(r.imported ?? 0), skp = Number(r.skipped ?? 0), fld = Number(r.failed ?? 0), chk = Number(r.chunks ?? 0)
        setBad(fld > 0 && imp === 0)
        setMsg(t('sessions.importDone', { imp, chk, skp, fld }))
        if (imp > 0) onImported()
      }
    } catch (e) {
      setBad(true); setMsg(String(e))
    }
    setImporting(false)
  }

  return (
    <div className="space-y-3 text-xs">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex flex-wrap items-center gap-1.5">
          <b className="text-[13px] text-ink">{t('sessions.importTitle')}</b>
          <span className="text-subtle">{t('sessions.importDesc')}</span>
        </div>
        <Button size="sm" variant="outline" disabled={scanning} onClick={() => scan()}>
          {scanning ? t('sessions.scanning') : t('sessions.scanBtn')}
        </Button>
      </div>
      <div className="flex flex-wrap items-center gap-1">
        {HARNESS_TOOLS.map(k => (
          <Button key={k} size="xs" variant={tool === k ? 'default' : 'ghost'}
            onClick={() => pickTool(k)}>{toolLabel(k)}</Button>
        ))}
      </div>
      {msg && <InlineAlert variant={bad ? 'error' : 'success'} onDismiss={() => setMsg('')}>{msg}</InlineAlert>}
      {scannedOnce && (scanRows.length === 0
        ? <p className="text-subtle">{t('sessions.scanEmpty')}</p>
        : <div className="space-y-2">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <span className="text-subtle">{t('sessions.scanFound', { total: scanRows.length, chosen: chosen.length })}</span>
              <div className="flex items-center gap-1.5">
                <Button size="xs" variant="ghost" onClick={toggleAll}>
                  {allChecked ? t('sessions.unselectAll') : t('sessions.selectAll')}
                </Button>
                <Button size="sm" disabled={!chosen.length || importing} onClick={importSelected}>
                  {importing ? t('wizard.importing') : t('sessions.importSelected', { n: chosen.length })}
                </Button>
              </div>
            </div>
            <div className="max-h-64 overflow-y-auto rounded-[6px] border border-border divide-y divide-border">
              {scanRows.map(r => {
                const f = text(r.file), sid = text(r.session_id), cwd = text(r.cwd)
                const kb = Math.max(1, Math.round(Number(r.size ?? 0) / 1024))
                const ts = Number(r.mtime ?? 0)
                const mtimeStr = ts > 0 ? new Date(ts * 1000).toLocaleString(intlLocale()) : ''
                const checked = !!selected[f]
                return (
                  <label key={f} className="flex cursor-pointer items-center justify-between gap-2 px-2.5 py-1.5 hover:bg-card2/60">
                    <div className="flex min-w-0 items-center gap-2">
                      <Checkbox checked={checked}
                        onCheckedChange={v => setSelected(prev => ({ ...prev, [f]: v }))} />
                      <Badge variant="outline" className="shrink-0">{text(r.tool)}</Badge>
                      <span className="truncate font-mono text-[11.5px] text-ink" title={f}>{sid || f.split('/').pop()}</span>
                      {cwd ? <span className="truncate text-[10.5px] text-subtle" title={cwd}>· {cwd}</span> : null}
                    </div>
                    <span className="shrink-0 font-mono text-[10.5px] text-subtle">{kb} KB{mtimeStr ? ` · ${mtimeStr}` : ''}</span>
                  </label>
                )
              })}
            </div>
            <div className="text-[11px] text-subtle">
              {t('sessions.remotePushHint')}
            </div>
          </div>)}
    </div>
  )
}
