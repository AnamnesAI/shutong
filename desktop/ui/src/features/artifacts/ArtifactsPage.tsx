import { SectionBlock } from '@/components/layout/PageShell'
import { InlineAlert } from '@/components/ui/alert'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Input, Textarea } from '@/components/ui/input'
import { apiGet, apiPost } from '../../api'
import { useI18n } from '../../i18n'
import { Markdown } from '../../markdown'
import { useState } from 'react'
import { Clamp, SlideOver, States, useApi } from '../../shared'
import { type Row, text } from '../../shared/workspaceHelpers'

export function ArtifactsPage() {
  const { t } = useI18n()
  const { data, err, loading, reload } = useApi<Row[]>('/api/artifacts')
  const [title, setTitle] = useState(''), [body, setBody] = useState(''), [msg, setMsg] = useState(''), [bad, setBad] = useState(false)
  const [detail, setDetail] = useState<Row | null>(null)
  const [showCreate, setShowCreate] = useState(false)
  const save = async () => {
    if (!title.trim() || !body.trim()) return
    setBad(false)
    try {
      await apiPost('/api/artifact_save', { title, content_md: body })
      setTitle(''); setBody(''); setShowCreate(false); setMsg(t('artifacts.saved')); reload()
    } catch (e) { setBad(true); setMsg(String(e)) }
  }
  const open = async (r: Row) => {
    try { setDetail(await apiGet<Row>(`/api/artifact_detail?id=${encodeURIComponent(text(r.id))}`)) }
    catch (e) { setBad(true); setMsg(String(e)) }
  }
  const rows = data || []
  return (
    <div className="space-y-3">
      <div className="flex flex-wrap items-center justify-between gap-2 rounded-[8px] border border-border bg-card px-3.5 py-2.5 text-xs">
        <div className="flex items-center gap-2">
          <b className="text-[13px] text-ink">{t('artifacts.title', { n: rows.length })}</b>
          <span className="text-subtle">{t('artifacts.desc')}</span>
        </div>
        <Button size="sm" variant={showCreate ? 'secondary' : 'outline'} onClick={() => setShowCreate(v => !v)}>
          {showCreate ? t('common.collapse') : t('artifacts.newBtn')}
        </Button>
      </div>
      {showCreate && (
        <SectionBlock title={t('artifacts.newTitle')} bodyClassName="space-y-2 p-4">
          <Input uiSize="sm" value={title} onChange={e => setTitle(e.target.value)} placeholder={t('artifacts.titlePh')} />
          <Textarea value={body} onChange={e => setBody(e.target.value)} placeholder={t('artifacts.bodyPh')} className="min-h-[110px] text-xs" />
          <div className="flex justify-end"><Button size="sm" onClick={save}>{t('common.save')}</Button></div>
        </SectionBlock>
      )}
      {msg && <InlineAlert variant={bad ? 'error' : 'success'} onDismiss={() => setMsg('')}>{msg}</InlineAlert>}
      <States loading={loading} err={err} empty={!rows.length}>
        <SectionBlock title={t('artifacts.listTitle', { n: rows.length })} description={t('artifacts.listDesc')}>
          {rows.map((row, i) => {
            const name = text(row.title || row.name || `#${row.id}`)
            const meta = [text(row.type || row.kind || row.status), text(row.updated_at || row.created_at).slice(0, 16)].filter(Boolean).join(' · ')
            return (
              <div
                key={text(row.id || i)}
                role="button"
                tabIndex={0}
                onClick={() => open(row)}
                onKeyDown={e => { if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); void open(row) } }}
                className="cursor-pointer space-y-1 px-4 py-3 text-xs transition-colors hover:bg-card2/45 focus-visible:outline-2 focus-visible:outline-offset-[-2px] focus-visible:outline-primary"
              >
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <b className="truncate text-[13px] font-medium text-ink">{name}</b>
                  {meta && <span className="shrink-0 font-mono text-[10.5px] text-subtle">{meta}</span>}
                </div>
                {text(row.content_md || row.content || row.body) && (
                  <div className="text-ink2"><Clamp text={text(row.content_md || row.content || row.body)} n={220} /></div>
                )}
              </div>
            )
          })}
        </SectionBlock>
      </States>
      {detail && <ArtifactDetail detail={detail} onDetail={setDetail} onClose={() => setDetail(null)} />}
    </div>
  )
}

function fmtWhen(v: unknown): string {
  const s = text(v); if (!s) return ''
  const d = new Date(s)
  if (isNaN(d.getTime())) return s.replace('T', ' ').slice(0, 16)
  const p = (n: number) => String(n).padStart(2, '0')
  return `${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}`
}
function kbSize(h: Row): string {
  const raw = Number(h.size)
  const bytes = h.size !== undefined && h.size !== null && h.size !== '' && Number.isFinite(raw)
    ? raw : new TextEncoder().encode(text(h.content_md)).length
  return `${(bytes / 1024).toFixed(1)} KB`
}
function ArtifactDetail({ detail, onDetail, onClose }: {
  detail: Row; onDetail: (d: Row) => void; onClose: () => void
}) {
  const { t } = useI18n()
  const id = text(detail.id)
  const isWiki = id.startsWith('wiki:')
  const curV = Number(detail.version ?? 1) || 1
  const history = (Array.isArray(detail.history) ? detail.history : []) as Row[]
  const older = history.filter(h => Number(h.version) !== curV)
  const [viewV, setViewV] = useState<number | null>(null)
  const [rollV, setRollV] = useState<number | null>(null)
  const [busy, setBusy] = useState(false)
  const [okMsg, setOkMsg] = useState(''), [rbErr, setRbErr] = useState('')
  const viewing = older.find(h => Number(h.version) === viewV) || null
  const rolling = history.find(h => Number(h.version) === rollV) || null
  const hasHist = Array.isArray(detail.history) || detail.version !== undefined
  const reload = async () => {
    try { onDetail(await apiGet<Row>(`/api/artifact_detail?id=${encodeURIComponent(id)}`)) }
    catch (e) { setRbErr(t('artifacts.reloadFailed', { err: String(e) })) }
  }
  const doRollback = async () => {
    if (!rolling) return
    setBusy(true); setRbErr('')
    try {
      const r = await apiPost<Row>('/api/wiki_rollback', { entity: id.slice('wiki:'.length), version: Number(rolling.version) })
      setOkMsg(t('artifacts.rolledBack', { ver: text(r.restored_version), snap: text(r.new_snapshot_version) }))
      setRollV(null); setViewV(null)
      await reload()
    } catch (e) { setRbErr(String(e)) } finally { setBusy(false) }
  }
  return (
    <SlideOver title={text(detail.title)} onClose={onClose}>
      <Markdown text={text(detail.content_md)} />
      {hasHist && (
        <section className="space-y-2.5 border-t border-border pt-4 text-xs">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <b className="text-[13px] text-ink">{t('artifacts.historyTitle')}</b>
            <span className="font-mono text-[11px] text-subtle">
              {isWiki ? t('artifacts.historyWiki') : t('artifacts.historyPlain')}
            </span>
          </div>
          <div className="divide-y divide-border overflow-hidden rounded-[6px] border border-border bg-card/50">
            {(history.length > 0 || curV > 1) ? (
              <div className="flex flex-wrap items-center gap-2 px-3 py-2">
                <Badge variant="secondary">{t('artifacts.currentBadge')}</Badge>
                <b className="font-mono text-ink">v{curV}</b>
                <span className="font-mono text-[11px] text-subtle">
                  {fmtWhen(detail.updated_at)} · {kbSize({ content_md: detail.content_md })}
                </span>
              </div>
            ) : (
              <div className="px-3 py-2 font-mono text-[11px] text-subtle">{t('artifacts.noSnapshots', { v: curV })}</div>
            )}
            {older.map(h => {
              const v = Number(h.version)
              return (
                <div key={text(h.version)} className="flex flex-wrap items-center justify-between gap-2 px-3 py-2">
                  <div className="flex flex-wrap items-center gap-2">
                    <b className="font-mono text-ink">v{text(h.version)}</b>
                    <span className="font-mono text-[11px] text-subtle">{fmtWhen(h.created_at)} · {kbSize(h)}</span>
                  </div>
                  <div className="flex items-center gap-1.5">
                    <Button size="xs" variant={viewV === v ? 'secondary' : 'outline'} onClick={() => setViewV(viewV === v ? null : v)}>
                      {viewV === v ? t('common.collapse') : t('artifacts.viewBtn')}
                    </Button>
                    {isWiki ? (
                      <Button size="xs" variant="outline" className="border-destructive/35 text-destructive hover:border-destructive/60 hover:text-destructive"
                        disabled={busy} onClick={() => { setRollV(v); setOkMsg(''); setRbErr('') }}>
                        {t('artifacts.rollbackBtn')}
                      </Button>
                    ) : (
                      <Button size="xs" variant="outline" disabled title={t('artifacts.rollbackDisabledTip')}>{t('artifacts.rollbackBtn')}</Button>
                    )}
                  </div>
                </div>
              )
            })}
          </div>
          {rolling && (
            <div className="space-y-2 rounded-[6px] border border-destructive/35 bg-destructive/10 p-3">
              <div className="text-ink2">{t('artifacts.rollbackConfirmDesc', { v: text(rolling.version) })}</div>
              <div className="flex items-center gap-1.5">
                <Button size="sm" variant="destructive" disabled={busy} onClick={doRollback}>
                  {busy ? `${t('artifacts.rollbackBtn')}…` : t('artifacts.confirmRollback')}
                </Button>
                <Button size="sm" variant="ghost" disabled={busy} onClick={() => setRollV(null)}>{t('common.cancel')}</Button>
              </div>
            </div>
          )}
          {viewing && (
            <div className="space-y-2 rounded-[8px] border border-border bg-card p-3.5">
              <div className="flex items-center justify-between gap-2">
                <Badge variant="outline">{t('artifacts.historyReadOnly', { v: text(viewing.version) })}</Badge>
                <Button size="xs" variant="ghost" onClick={() => setViewV(null)}>{t('common.collapse')}</Button>
              </div>
              <Markdown text={text(viewing.content_md)} />
            </div>
          )}
          {okMsg && <InlineAlert variant="success" onDismiss={() => setOkMsg('')}>{okMsg}</InlineAlert>}
          {rbErr && <InlineAlert variant="error" onDismiss={() => setRbErr('')}>{t('artifacts.rollbackFailed', { err: rbErr })}</InlineAlert>}
        </section>
      )}
    </SlideOver>
  )
}
