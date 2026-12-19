// BE/FE-LIB-01 / ：Source 生命周期——列表（状态筛选）+ 三视图详情 + 重解析 + 候选提炼
// 「问一问」cited 列表 [块N] 改可点 chip——带 id（chunks.rowid）时跳对象详情页并携带
// 块锚 fragment mem://source/{file}#c{id}（导航走既有 hash 路由 openObject）；无 id 字段
// 旧负载保持纯文本零回归
// 块覆写编辑层——fs_write 开（GET /api/v2/fs_write_status 显隐）时解析块行加「编辑」
// （textarea 行内编辑，预填走 GET /api/v2/chunk_override 取全文，200 字 preview 不能当
// 编辑底稿）→ 保存 POST chunk_override（revision 递增）；覆写命中块带「已覆写 vN」徽标 +
// 「撤销」（POST chunk_override_delete 回原文）。覆写只进覆写表，原块 chunks.text 不动。
import { useState } from 'react'
import { apiGet, apiPost } from './api'
import { Clamp, SlideOver, useApi, States } from './shared'
import { Markdown } from './markdown'
import { openObject } from './object'
import { InlineAlert } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import { Input, Textarea } from '@/components/ui/input'
import { Badge } from '@/components/ui/badge'
import { SectionBlock, SegmentedTabs } from '@/components/layout/PageShell'
import { Loader2, Globe, Search } from 'lucide-react'
import { Sel } from './sel'
import { useI18n, type MessageKey } from './i18n'

type Row = Record<string, any>
const text = (v: unknown) => String(v ?? '')

const STATUS_KEYS: Record<string, MessageKey> = {
  indexed: 'sources.status.indexed',
  stale: 'sources.status.stale',
  detected: 'sources.status.detected',
  orphan: 'sources.status.orphan',
}
const STATUS_VARIANT: Record<string, 'success' | 'warning' | 'secondary'> = {
  indexed: 'success', stale: 'warning', detected: 'secondary', orphan: 'warning',
}
const statusVariant = (s: string) => STATUS_VARIANT[s] ?? 'secondary'

function SourceDetail({ file, close, onMutated }: { file: string; close: () => void; onMutated?: () => void }) {
  const { t } = useI18n()
  const statusLabel = (s: string) => (STATUS_KEYS[s] ? t(STATUS_KEYS[s]) : s)
  const { data: d, err, loading, reload } = useApi<Row>(`/api/v2/sources/${encodeURIComponent(file)}`)
  const [tab, setTab] = useState<'parse' | 'content' | 'ask' | 'candidates'>('parse')
  const [msg, setMsg] = useState(''), [bad, setBad] = useState(false), [busy, setBusy] = useState(false)
  const [cands, setCands] = useState<Row[] | null>(null)
  const reparse = async () => {
    setBusy(true); setBad(false); setMsg('')
    try {
      const r = await apiPost<Row>(`/api/v2/sources/${encodeURIComponent(file)}/reparse`, {})
      setMsg(text(r.note) || t('sources.enqueued')); reload(); onMutated?.()
    } catch (e) { setBad(true); setMsg(String(e)) }
    setBusy(false)
  }
  const preview = async () => {
    setBusy(true); setBad(false); setMsg('')
    try {
      const r = await apiGet<Row>(`/api/v2/sources/${encodeURIComponent(file)}/extract/preview`)
      setCands(r.candidates ?? []); setTab('candidates')
    } catch (e) { setBad(true); setMsg(String(e)) }
    setBusy(false)
  }
  const [question, setQuestion] = useState(''), [answer, setAnswer] = useState<Row | null>(null), [asking, setAsking] = useState(false)
  const ask = async () => {
    if (!question.trim()) return
    setAsking(true); setMsg(''); setBad(false); setAnswer(null)
    try { setAnswer(await apiPost<Row>(`/api/v2/sources/${encodeURIComponent(file)}/ask`, { question: question.trim() })) }
    catch (e) { setBad(true); setMsg(String(e)) }
    setAsking(false)
  }
  const apply = async (c: Row) => {
    setBusy(true); setBad(false); setMsg('')
    try {
      const r = await apiPost<Row>(`/api/v2/sources/${encodeURIComponent(file)}/extract/apply`, { rowid: c.rowid, token: c.token }, { keepOkFalse: true })
      if (r.reason === 'duplicate') { setBad(true); setMsg(t('sources.dupMsg', { sim: Number(r.sim).toFixed(2), existing: text(r.existing) })) }
      else if (r.ok === false) { setBad(true); setMsg(text(r.error) || t('common.operationFailed')) }
      else { setMsg(t('sources.ingestedId', { id: text(r.id) })); setCands(null); onMutated?.() }
    } catch (e) { setBad(true); setMsg(String(e)) }
    setBusy(false)
  }
  // 有界记忆提炼（价值门控+幂等；同源再点会提示 skipped）
  const distill = async () => {
    setBusy(true); setBad(false); setMsg('')
    try {
      const r = await apiPost<Row>(`/api/v2/sources/${encodeURIComponent(file)}/distill`, {})
      if (r.skipped) { setMsg(t('sources.distillSkipped', { n: text(r.existing) })) }
      else if (r.error) { setBad(true); setMsg(text(r.error)) }
      else { setMsg(t('sources.distillDone', { kept: text(r.kept), dropped: text(r.dropped_low) })); onMutated?.() }
    } catch (e) { setBad(true); setMsg(String(e)) }
    setBusy(false)
  }
  // 块覆写编辑态
  const { data: fs } = useApi<Row>('/api/v2/fs_write_status')
  const canOverride = !!fs?.fs_write
  const [editId, setEditId] = useState<number | null>(null), [draft, setDraft] = useState('')
  const startEdit = async (c: Row) => {
    setEditId(Number(c.rowid)); setDraft(''); setMsg(''); setBad(false)
    try {
      const r = await apiGet<Row>(`/api/v2/chunk_override?file=${encodeURIComponent(file)}&chunk_id=${text(c.rowid)}`)
      setDraft(text(r.override_text ?? r.chunk_text))
    } catch (e) { setBad(true); setMsg(String(e)); setEditId(null) }
  }
  const saveOverride = async (c: Row) => {
    setBusy(true); setMsg(''); setBad(false)
    try {
      const r = await apiPost<Row>('/api/v2/chunk_override',
        { file, chunk_id: c.rowid, text: draft, source: 'ui' }, { keepOkFalse: true })
      if (r.ok === false) { setBad(true); setMsg(text(r.error) || t('sources.overrideFailed')) }
      else { setMsg(t('sources.overrideSaved', { rev: text(r.revision) })); setEditId(null); reload(); onMutated?.() }
    } catch (e) { setBad(true); setMsg(String(e)) }
    setBusy(false)
  }
  const revertOverride = async (c: Row) => {
    setBusy(true); setMsg(''); setBad(false)
    try {
      const r = await apiPost<Row>('/api/v2/chunk_override_delete',
        { file, chunk_id: c.rowid }, { keepOkFalse: true })
      if (r.ok === false) { setBad(true); setMsg(text(r.error) || t('sources.revertFailed')) }
      else { setMsg(t('sources.overrideReverted')); reload(); onMutated?.() }
    } catch (e) { setBad(true); setMsg(String(e)) }
    setBusy(false)
  }

  return (
    <SlideOver title={file} width={820} onClose={close}>
      {/* 状态元信息 */}
      {d && (
        <div className="flex flex-wrap items-center gap-2 text-xs text-subtle">
          <Badge variant={statusVariant(text(d.status))}>{statusLabel(text(d.status))}</Badge>
          {text(d.reason) && <span>{text(d.reason)}</span>}
          <span className="font-mono text-[11px]">
            {t('sources.chunksCount', { n: text(d.chunks) })}
            {d.ledger?.updated_at ? t('sources.ledgerAt', { ts: text(d.ledger.updated_at).slice(0, 16) }) : t('sources.noLedger')}
          </span>
        </div>
      )}

      {/* 操作条 */}
      <div className="flex flex-wrap items-center gap-1.5">
        <Button size="sm" variant="outline" disabled={busy} onClick={reparse}>{t('sources.reparseBtn')}</Button>
        <Button size="sm" variant="outline" disabled={busy} onClick={distill}>{t('sources.distillBtn')}</Button>
        <Button size="sm" disabled={busy} onClick={preview}>{t('sources.previewCandBtn')}</Button>
      </div>

      {msg && <InlineAlert variant={bad ? 'error' : 'success'} onDismiss={() => setMsg('')}>{msg}</InlineAlert>}

      {/* 分页视图 */}
      <div className="border-b border-border pb-2.5">
        <SegmentedTabs<'parse' | 'content' | 'ask' | 'candidates'>
          size="xs"
          value={tab}
          onChange={v => {
            setTab(v)
            if (v === 'candidates' && cands === null && !busy) void preview()
          }}
          options={[
            { value: 'parse', label: t('sources.tabParse') },
            { value: 'content', label: t('sources.tabContent') },
            { value: 'ask', label: t('sources.tabAsk') },
            { value: 'candidates', label: t('sources.tabCandidates'), count: cands?.length },
          ]}
        />
      </div>

      <States loading={loading && tab !== 'ask'} err={err} empty={!d}>
        {tab === 'content' ? (
          d?.content
            ? <Markdown text={text(d.content)} maxHeight="60vh" />
            : <InlineAlert variant="warning">{t('sources.orphanContentWarn')}</InlineAlert>
        ) : tab === 'ask' ? (
          <div className="space-y-3 text-xs">
            <div className="flex flex-wrap items-center gap-2">
              <Input
                uiSize="sm"
                className="min-w-[180px] flex-1"
                placeholder={t('sources.askPh')}
                value={question}
                onChange={e => setQuestion(e.target.value)}
                onKeyDown={e => e.key === 'Enter' && ask()}
              />
              <Button size="sm" className="gap-1" disabled={asking || !question.trim()} onClick={ask}>
                {asking && <Loader2 size={12.5} className="animate-spin" />}
                <span>{asking ? t('sources.asking') : t('sources.askBtn')}</span>
              </Button>
            </div>
            {answer && (
              <div className="space-y-2.5 rounded-[8px] border border-border bg-card2/35 p-3">
                <div className="text-[13px] leading-relaxed text-ink [overflow-wrap:anywhere]">{text(answer.answer)}</div>
                <div className="font-mono text-[10.5px] text-subtle">{t('sources.citedCount', { n: text(answer.chunks_used) })}</div>
                <div className="space-y-1.5">
                  {(answer.cited as Row[] || []).map(c => {
                    const cid = text(c.id)
                    return (
                      <div key={cid || text(c.n)} className="text-[11.5px] leading-relaxed text-ink2">
                        {cid ? (
                          <button
                            type="button"
                            title={t('sources.jumpChunkTitle', { file, id: cid })}
                            className="mr-1.5 inline-flex cursor-pointer items-center rounded-[4px] border border-border px-1.5 py-0.5 font-mono text-[10.5px] font-medium text-primary transition-colors hover:border-primary/40 hover:bg-primary/10"
                            onClick={() => openObject(`mem://source/${encodeURIComponent(file)}#c${cid}`)}
                          >
                            {t('sources.chunkChip', { n: text(c.n) })}
                          </button>
                        ) : (
                          <span className="mr-1.5 font-mono">{t('sources.chunkChip', { n: text(c.n) })}</span>
                        )}
                        <span className="font-mono text-[10.5px] text-subtle">
                          {text(c.section)} · {t('sources.relevance', { score: text(c.score) })} ·{' '}
                        </span>
                        <span>{text(c.excerpt)}…</span>
                      </div>
                    )
                  })}
                </div>
              </div>
            )}
          </div>
        ) : tab === 'candidates' ? (
          cands === null ? (
            <div className="py-8 text-center text-xs text-subtle">
              {t('sources.candPrompt')}
            </div>
          ) : !cands.length ? (
            <div className="py-8 text-center text-xs text-subtle">{t('sources.candEmpty')}</div>
          ) : (
            <div className="divide-y divide-border overflow-hidden rounded-[6px] border border-border bg-card/50 text-xs">
              {cands.map(c => (
                <div key={text(c.rowid)} className="space-y-1.5 px-3 py-2.5">
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <div className="font-mono text-[11px] text-ink">
                      <b>#{text(c.rowid)} {text(c.section)}</b>
                      <span className="ml-1.5 text-subtle">{t('sources.charsCount', { n: text(c.chars) })}</span>
                    </div>
                    <Button size="xs" disabled={busy} onClick={() => apply(c)}>{t('sources.extractBtn')}</Button>
                  </div>
                  <div className="text-ink2"><Clamp text={text(c.title)} n={140} /></div>
                </div>
              ))}
            </div>
          )
        ) : (
          <div className="divide-y divide-border overflow-hidden rounded-[6px] border border-border bg-card/50 text-xs">
            {((d?.parse as Row[] | undefined) ?? []).map(c => {
              const rowid = Number(c.rowid)
              return (
                <div key={text(c.rowid)} className="space-y-1.5 px-3 py-2.5">
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <div className="flex min-w-0 flex-wrap items-center gap-1.5 font-mono text-[11px]">
                      <b className="text-ink">#{text(c.rowid)} {text(c.type)}</b>
                      <span className="truncate text-subtle">· {text(c.date)} · {text(c.section).slice(0, 60)}</span>
                      {!!c.overridden && <Badge variant="warning">{t('sources.overriddenBadge', { rev: text(c.override_revision) })}</Badge>}
                    </div>
                    {canOverride && (
                      <div className="flex shrink-0 items-center gap-1">
                        {editId !== rowid && (
                          <Button variant="outline" size="xs" disabled={busy} onClick={() => startEdit(c)}>{t('common.edit')}</Button>
                        )}
                        {!!c.overridden && (
                          <Button variant="ghost" size="xs" disabled={busy} onClick={() => revertOverride(c)}>{t('sources.revert')}</Button>
                        )}
                      </div>
                    )}
                  </div>
                  <div className="text-ink2 [overflow-wrap:anywhere]">{text(c.preview)}{!c.overridden && '…'}</div>
                  {editId === rowid && (
                    <div className="space-y-2 pt-1">
                      <Textarea
                        aria-label={t('sources.overrideAria')}
                        value={draft}
                        onChange={e => setDraft(e.target.value)}
                        rows={4}
                        spellCheck={false}
                        className="font-mono text-xs"
                      />
                      <div className="flex items-center gap-1.5">
                        <Button size="xs" disabled={busy || !draft.trim()} onClick={() => saveOverride(c)}>{t('sources.saveOverride')}</Button>
                        <Button variant="ghost" size="xs" disabled={busy} onClick={() => setEditId(null)}>{t('common.cancel')}</Button>
                      </div>
                    </div>
                  )}
                </div>
              )
            })}
          </div>
        )}
      </States>
    </SlideOver>
  )
}

export function SourcesPage() {
  const { t } = useI18n()
  const statusLabel = (s: string) => (STATUS_KEYS[s] ? t(STATUS_KEYS[s]) : s)
  const [status, setStatus] = useState(''), [q, setQ] = useState(''), [offset, setOffset] = useState(0)
  const [open, setOpen] = useState('')
  const [urlOpen, setUrlOpen] = useState(false)
  const path = `/api/v2/sources?limit=50&offset=${offset}${status ? `&status=${status}` : ''}${q ? `&q=${encodeURIComponent(q)}` : ''}`
  const { data, err, loading, reload } = useApi<Row>(path)
  const rows = (data?.sources as Row[] | undefined) ?? []
  const total = Number(data?.total ?? 0)
  return (
    <section className="mx-auto max-w-5xl space-y-4">
      <div className="flex flex-wrap items-center gap-2 rounded-[8px] border border-border bg-card p-2.5 text-xs">
        <div className="relative min-w-[180px] flex-1">
          <Search className="pointer-events-none absolute left-2.5 top-[7px] h-3.5 w-3.5 text-subtle" />
          <Input uiSize="sm" value={q} onChange={e => { setQ(e.target.value); setOffset(0) }} placeholder={t('sources.searchPh')} className="!pl-8" />
        </div>
        <Sel size="sm" ariaLabel={t('sources.statusAria')} value={status} onChange={e => { setStatus(e.target.value); setOffset(0) }}>
          <option value="">{t('sources.allStatuses')}</option>
          {(data?.status_contract as string[] | undefined)?.map(s => <option key={s} value={s}>{statusLabel(s)}</option>)}
        </Sel>
        <Button size="sm" variant={urlOpen ? 'secondary' : 'outline'} className="gap-1" onClick={() => setUrlOpen(v => !v)}>
          <Globe size={12.5} /><span>{t('sources.urlIngestBtn')}</span>
        </Button>
        <span className="font-mono text-[11px] text-subtle">{t('sources.totalSources', { n: total })}</span>
      </div>
      {urlOpen && <UrlIngest onIngested={reload} />}
      <States loading={loading} err={err} empty={!rows.length}>
        <SectionBlock
          title={t('sources.listTitle')}
          actions={
            <div className="flex items-center gap-1.5">
              <Button variant="outline" size="xs" disabled={offset === 0} onClick={() => setOffset(o => Math.max(0, o - 50))}>{t('common.prevPage')}</Button>
              <span className="font-mono text-[11px] text-subtle">{offset + 1}–{Math.min(offset + 50, total)} / {total}</span>
              <Button variant="outline" size="xs" disabled={offset + 50 >= total} onClick={() => setOffset(o => o + 50)}>{t('common.nextPage')}</Button>
            </div>
          }
        >
          {rows.map(r => (
            <div
              key={text(r.file)}
              role="button"
              tabIndex={0}
              onClick={() => setOpen(text(r.file))}
              onKeyDown={e => { if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); setOpen(text(r.file)) } }}
              className="cursor-pointer px-4 py-2.5 transition-colors hover:bg-card2/50 focus-visible:outline-2 focus-visible:outline-offset-[-2px] focus-visible:outline-primary"
            >
              <div className="flex flex-wrap items-center justify-between gap-2">
                <span className="truncate font-mono text-[12.5px] font-medium text-ink">{text(r.file)}</span>
                <div className="flex shrink-0 items-center gap-2 font-mono text-[10.5px] text-subtle">
                  <span>{t('tree.chunksMeta', { chunks: text(r.chunks) })}</span>
                  <span>{text(r.last_date)}</span>
                  <Badge variant={statusVariant(text(r.status))}>{statusLabel(text(r.status))}</Badge>
                </div>
              </div>
              {text(r.reason) && <div className="mt-0.5 text-[11.5px] text-ink2">{text(r.reason)}</div>}
            </div>
          ))}
        </SectionBlock>
      </States>
      {open && <SourceDetail file={open} close={() => setOpen('')} onMutated={reload} />}
    </section>
  )
}

// 合并批：URL 采集（默认关闭；敏感 URL 服务端拒外送）
function UrlIngest({ onIngested }: { onIngested?: () => void }) {
  const { t } = useI18n()
  const [url, setUrl] = useState(''), [msg, setMsg] = useState(''), [bad, setBad] = useState(false), [busy, setBusy] = useState(false)
  const go = async () => {
    if (!url.trim()) return
    setBusy(true); setMsg(''); setBad(false)
    try {
      const r = await apiPost<Row>('/api/v2/sources/url', { url: url.trim() })
      setMsg(t('sources.urlSuccess', { title: text(r.title), chars: text(r.chars), file: text(r.file) }))
      setUrl(''); onIngested?.()
    } catch (e) { setBad(true); setMsg(String(e)) }
    setBusy(false)
  }
  return (
    <SectionBlock title={t('sources.urlTitle')} description={t('sources.urlDesc')} padded bodyClassName="space-y-2.5 text-xs">
      <div className="flex flex-wrap items-center gap-2">
        <Input
          uiSize="sm"
          value={url}
          onChange={e => setUrl(e.target.value)}
          placeholder={t('sources.urlPh')}
          className="min-w-0 flex-1"
        />
        <Button size="sm" disabled={busy || !url.trim()} onClick={go}>{busy ? t('sources.fetching') : t('sources.fetchBtn')}</Button>
      </div>
      {msg && <InlineAlert variant={bad ? 'error' : 'success'} onDismiss={() => setMsg('')}>{msg}</InlineAlert>}
    </SectionBlock>
  )
}
