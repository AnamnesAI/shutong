import { SectionBlock, SegmentedTabs } from '@/components/layout/PageShell'
import { InlineAlert } from '@/components/ui/alert'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Input, Textarea } from '@/components/ui/input'
import { apiPost } from '../../api'
import { useI18n } from '../../i18n'
import { Markdown } from '../../markdown'
import { openObject } from '../../object'
import { Fragment, useState } from 'react'
import { Clamp, SlideOver, States, useApi, useArm } from '../../shared'
import { type Row, text, chunkTypeLabel, supplementLines } from '../../shared/workspaceHelpers'
import { CrystalsPage } from '../crystals/CrystalsPage'
import { ArtifactsPage } from '../artifacts/ArtifactsPage'

type Topic = { topic_id: string; label: string; size: number; members: string[]; summary?: string }

/// 主题显示排序：有语义名字的主题（auth-service/索引/api-gateway…）优先，纯编号/哈希降权后置
function topicRank(t: Topic): number {
  const l = String(t.label ?? '').trim()
  if (/^\d+$/.test(l)) return 2                                  // 纯数字
  if (l.length >= 6 && /^[0-9a-f]+$/.test(l)) return 2           // 哈希
  if (/^[a-z0-9_.-]{8,}$/.test(l) && !l.includes(' ')) return 1  // 无分隔长串
  return 0
}

function TopicsSection() {
  const { t, isZh } = useI18n()
  const { data, err, loading, reload } = useApi<{ topics: Topic[]; rebuilt_at?: string }>('/api/v2/wiki/topics')
  const [armRebuild, armIt, disarm] = useArm()
  const [msg, setMsg] = useState(''), [bad, setBad] = useState(false)
  const [busyS, setBusyS] = useState(false)
  const rebuild = async () => {
    setBad(false); setMsg(t('wiki.topics.rebuilding'))
    try { const r = await apiPost<{ topic_count?: number }>('/api/v2/wiki/topics', {}); setMsg(t('wiki.topics.rebuilt', { n: r.topic_count ?? '' })); disarm(); reload() }
    catch (e) { setBad(true); setMsg(String(e)) }
  }
  const summarize = async () => {
    setBusyS(true); setBad(false); setMsg('')
    try {
      let remaining = -1, done = 0
      for (let i = 0; i < 10; i++) {
        const r = await apiPost<{ summarized?: number; remaining?: number }>('/api/v2/wiki/topics/summarize', { limit: 10 })
        done += r.summarized ?? 0; remaining = r.remaining ?? 0
        setMsg(t('wiki.topics.sumProgress', { done, rem: remaining }))
        if (!r.summarized || remaining === 0) break
      }
      setMsg(t('wiki.topics.sumDone', { done, tail: remaining > 0 ? t('wiki.topics.sumTail', { rem: remaining }) : '' })); reload()
    } catch (e) { setBad(true); setMsg(String(e)) }
    setBusyS(false)
  }
  const armed = armRebuild === 'topics'
  return (
    <section aria-label={t('wiki.topics.aria')} className="space-y-3">
      <div className="flex flex-wrap items-center justify-between gap-2 rounded-[8px] border border-border bg-card px-3.5 py-2.5 text-xs">
        <div className="flex flex-wrap items-center gap-2">
          <b className="text-[13px] text-ink">{t('wiki.topics.title')}</b>
          <span className="font-mono text-[11px] text-subtle">{t('wiki.topics.desc', { n: data?.topics?.length ?? 0 })}</span>
        </div>
        <div className="flex flex-wrap items-center gap-1.5">
          <Button
            size="sm"
            variant={armed ? 'destructive' : 'outline'}
            disabled={busyS}
            onClick={() => { if (armed) { void rebuild() } else { armIt('topics') } }}
          >
            {armed ? t('wiki.topics.confirmRebuild') : t('wiki.topics.rebuild')}
          </Button>
          {armed && <Button size="sm" variant="ghost" onClick={disarm}>{t('common.cancel')}</Button>}
          <Button size="sm" disabled={busyS || armed} onClick={summarize}>
            {busyS ? t('wiki.topics.summarizing') : t('wiki.topics.summarize')}
          </Button>
        </div>
      </div>
      {msg && <InlineAlert variant={bad ? 'error' : 'success'} onDismiss={() => setMsg('')}>{msg}</InlineAlert>}
      <States loading={loading} err={err} empty={!data?.topics?.length}>
        <div className="grid gap-2.5 sm:grid-cols-2 lg:grid-cols-3">
          {(data?.topics ?? []).slice().sort((a, b) => topicRank(a) - topicRank(b) || b.size - a.size).map(tp => (
            <div key={tp.topic_id} className="rounded-[8px] border border-border bg-card p-3 text-xs">
              <div className="mb-1 flex items-center justify-between gap-2">
                <b className="truncate text-[13px] text-ink">{tp.label}</b>
                <Badge variant="secondary" className="font-mono">{tp.size}</Badge>
              </div>
              {tp.summary && <div className="mb-1 text-ink2">✦ {tp.summary}</div>}
              <Clamp text={(tp.members ?? []).slice(0, 12).join(isZh ? '\u3001' : ', ')} n={80} />
            </div>
          ))}
        </div>
      </States>
    </section>
  )
}

function EntityListTab() {
  const { t } = useI18n()
  const { data, err, loading } = useApi<Row[]>('/api/wiki_top_entities?n=60')
  return (
    <States loading={loading} err={err} empty={!data?.length}>
      <SectionBlock title={t('wiki.entities.title')} description={t('wiki.entities.desc')}>
        {(data || []).map(r => {
          const uri = `mem://entity/${text(r.name)}`
          return (
            <div
              key={text(r.name)}
              role="button"
              tabIndex={0}
              onClick={() => openObject(uri)}
              onKeyDown={e => { if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); openObject(uri) } }}
              className="flex cursor-pointer items-center justify-between gap-3 px-4 py-2.5 text-xs transition-colors hover:bg-card2/45 focus-visible:outline-2 focus-visible:outline-offset-[-2px] focus-visible:outline-primary"
            >
              <b className="font-medium text-ink">{text(r.name)}</b>
              <span className="shrink-0 font-mono text-[11px] tabular-nums text-subtle">{t('wiki.entities.degree', { n: text(r.count) })}</span>
            </div>
          )
        })}
      </SectionBlock>
    </States>
  )
}

function kbDispName(file: string): string {
  return file.replace(/^\d{4}-\d{2}-\d{2}-lib-src_[0-9a-f]+-/, '').replace(/-md\.md$/, '.md')
}
function kbStripFrontmatter(s: string): string {
  if (s.startsWith('---\n')) {
    const end = s.indexOf('\n---', 4)
    if (end >= 0) return s.slice(end + 4).replace(/^\n+/, '')
  }
  return s
}

function KbDocEditor({ file, close, saved, initialMode = 'preview' }:
  { file: string; close: () => void; saved: () => void; initialMode?: 'preview' | 'edit' }) {
  const { t } = useI18n()
  const { data: d, err, loading } = useApi<Row>(`/api/v2/sources/${encodeURIComponent(file)}`)
  const [body, setBody] = useState<string | null>(null)
  const [msg, setMsg] = useState(''), [bad, setBad] = useState(false), [busy, setBusy] = useState(false)
  const prefilled = body ?? (d ? kbStripFrontmatter(text(d.content)) : '')
  const noSource = !loading && !err && d != null && !text(d.content)
  const [mode, setMode] = useState<'preview' | 'edit'>(initialMode)
  const save = async () => {
    if (!prefilled.trim()) { setBad(true); setMsg(t('wiki.kbBodyEmpty')); return }
    setBusy(true); setMsg(''); setBad(false)
    try {
      const r = await apiPost<Row>('/api/write_document', { file, content: prefilled })
      setMsg(t('wiki.kbOverwritten', { chunks: text(r.chunks), ts: text(r.updated_at).slice(0, 16) }))
      saved()
    } catch (e) { setBad(true); setMsg(String(e)) }
    setBusy(false)
  }
  return <SlideOver title={kbDispName(file)} onClose={close} width={760}>
    <div className="space-y-1">
      <div className="font-mono text-[11px] text-subtle [overflow-wrap:anywhere]">{file}</div>
      <p className="text-xs text-subtle">{t('wiki.kbDesc')}</p>
    </div>
    {noSource && (
      <InlineAlert variant="warning">
        {t('wiki.kbOrphanWarn')}
      </InlineAlert>
    )}
    {msg && <InlineAlert variant={bad ? 'error' : 'success'} onDismiss={() => setMsg('')}>{msg}</InlineAlert>}
    <div className="flex items-center justify-between gap-2">
      <SegmentedTabs
        value={mode}
        onChange={setMode}
        options={[{ value: 'preview', label: t('common.preview') }, { value: 'edit', label: t('common.edit') }]}
      />
    </div>
    {loading ? <div className="py-10 text-center text-xs text-subtle">{t('wiki.kbLoadingBody')}</div>
      : err ? <div className="py-10 text-center text-xs text-destructive">{t('common.errorPrefix', { err })}</div> : <>
        {mode === 'preview'
          ? <div className="min-h-[46vh] rounded-[8px] border border-border bg-card2/25 px-4 py-3">
              {prefilled ? <Markdown text={prefilled} maxHeight="62vh" /> : <div className="py-10 text-center text-xs text-subtle">{t('wiki.kbEmptyDoc')}</div>}
            </div>
          : <Textarea value={prefilled} onChange={e => setBody(e.target.value)} spellCheck={false}
              className="min-h-[46vh] font-mono text-xs leading-relaxed" />}
        <div className="flex flex-wrap items-center justify-end gap-2 pt-1">
          <Button size="sm" variant="ghost" onClick={close}>{t('common.close')}</Button>
          {mode === 'edit'
            ? <Button size="sm" disabled={busy} onClick={save}>{busy ? t('wiki.kbSaving') : t('wiki.kbSaveOverwrite')}</Button>
            : <Button size="sm" variant="outline" onClick={() => setMode('edit')}>{t('wiki.kbEnterEdit')}</Button>}
        </div>
      </>}
  </SlideOver>
}

function KbDocNew({ close, saved }: { close: () => void; saved: () => void }) {
  const { t } = useI18n()
  const [title, setTitle] = useState(''), [body, setBody] = useState('')
  const [msg, setMsg] = useState(''), [bad, setBad] = useState(false), [busy, setBusy] = useState(false)
  const submit = async () => {
    if (!title.trim()) { setBad(true); setMsg(t('wiki.kbTitleEmpty')); return }
    if (!body.trim()) { setBad(true); setMsg(t('wiki.kbBodyEmpty')); return }
    setBusy(true); setMsg(''); setBad(false)
    try {
      const r = await apiPost<Row>('/api/add_document', { title, content: body, type: 'note', kb: true })
      setMsg(text(r.mode) === 'updated' ? t('wiki.kbUpdated') : t('wiki.kbCreated'))
      setBad(false)
      saved()
    } catch (e) { setBad(true); setMsg(String(e)) }
    setBusy(false)
  }
  return <SlideOver title={t('wiki.kbNewTitle')} onClose={close} width={760}>
    <p className="text-xs text-subtle">{t('wiki.kbNewDesc')}</p>
    <Input uiSize="sm" value={title} aria-label={t('wiki.kbTitleAria')} placeholder={t('wiki.kbTitlePh')} onChange={e => setTitle(e.target.value)} spellCheck={false} />
    {msg && <InlineAlert variant={bad ? 'error' : 'success'} onDismiss={() => setMsg('')}>{msg}</InlineAlert>}
    <Textarea value={body} onChange={e => setBody(e.target.value)} spellCheck={false} placeholder={t('wiki.kbBodyPh')}
      className="min-h-[46vh] font-mono text-xs leading-relaxed" />
    <div className="flex flex-wrap items-center justify-end gap-2 pt-1">
      <Button size="sm" variant="ghost" onClick={close}>{t('common.close')}</Button>
      <Button size="sm" disabled={busy} onClick={submit}>{busy ? t('common.submitting') : t('common.submit')}</Button>
    </div>
  </SlideOver>
}

type KbGroup = { month: string; rows: Row[] }
const KB_PINNED_RE = /\u603b\u5bfc\u822a|00-\u603b\u89c8/
const KB_MONTH_RE = /^(\d{4}-\d{2})/
const KB_UNGROUPED = '__ungrouped__'

function groupKbRows(rows: Row[]): { pinned: Row[]; groups: KbGroup[] } {
  const byName = (a: Row, b: Row) => text(a.file).localeCompare(text(b.file))
  const pinned = rows.filter(r => KB_PINNED_RE.test(text(r.file))).sort(byName)
  const rest = rows.filter(r => !KB_PINNED_RE.test(text(r.file))).sort(byName)
  const map = new Map<string, Row[]>()
  for (const r of rest) {
    const m = KB_MONTH_RE.exec(text(r.file))
    const month = m ? m[1] : KB_UNGROUPED
    const g = map.get(month)
    if (g) g.push(r); else map.set(month, [r])
  }
  const groups = [...map.entries()].map(([month, rs]) => ({ month, rows: rs }))
  groups.sort((a, b) => a.month === KB_UNGROUPED ? 1 : b.month === KB_UNGROUPED ? -1 : a.month < b.month ? -1 : a.month > b.month ? 1 : 0)
  return { pinned, groups }
}

function KbTab() {
  const { t, isZh } = useI18n()
  const { data, err, loading, reload } = useApi<Row>('/api/v2/sources?lib=1&limit=200')
  const [editing, setEditing] = useState('')
  const [editMode, setEditMode] = useState<'preview' | 'edit'>('preview')
  const [creating, setCreating] = useState(false)
  const rows = (((data?.sources as Row[] | undefined) ?? [])
    .filter(r => (r.lib === true || /-lib-src_/.test(text(r.file))) && Number(r.chunks) > 0))
    .sort((a, b) => text(a.file).localeCompare(text(b.file)))
  const { pinned, groups } = groupKbRows(rows)
  const renderItem = (r: Row, pin: boolean) => (
    <div
      key={text(r.file)}
      role="button"
      tabIndex={0}
      onClick={() => { setEditMode('preview'); setEditing(text(r.file)) }}
      onKeyDown={e => { if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); setEditMode('preview'); setEditing(text(r.file)) } }}
      className="flex cursor-pointer items-center justify-between gap-3 px-4 py-2.5 text-xs transition-colors hover:bg-card2/45 focus-visible:outline-2 focus-visible:outline-offset-[-2px] focus-visible:outline-primary"
    >
      <div className="min-w-0 flex-1 space-y-0.5">
        <div className="flex flex-wrap items-center gap-1.5">
          {pin && <Badge variant="secondary">{t('wiki.kbPinBadge')}</Badge>}
          <b className="text-[13px] font-medium text-ink">{kbDispName(text(r.file))}</b>
          <span className="font-mono text-[11px] tabular-nums text-subtle">
            {[text(r.chunks) ? `${text(r.chunks)}${isZh ? ' \u5757' : ' chunks'}` : '', text(r.ledger_updated_at).slice(0, 10)].filter(Boolean).join(' · ')}
          </span>
        </div>
        <div className="truncate font-mono text-[11px] text-subtle" title={text(r.file)}>{text(r.file)}</div>
      </div>
      <Button size="sm" variant="outline" className="shrink-0"
        onClick={e => { e.stopPropagation(); setEditMode('edit'); setEditing(text(r.file)) }}>{t('common.edit')}</Button>
    </div>
  )
  return (
    <div className="space-y-3">
      <States loading={loading} err={err} empty={!rows.length}>
        <SectionBlock
          title={t('wiki.kbTitle')}
          description={t('wiki.kbListDesc', { n: rows.length })}
          actions={<Button size="sm" onClick={() => setCreating(true)}>{t('wiki.kbNewBtn')}</Button>}
        >
          {pinned.map(r => renderItem(r, true))}
          {groups.map(g => (
            <Fragment key={g.month}>
              <div className="bg-side-bg/60 px-4 py-1.5 font-mono text-[11px] font-medium text-subtle">
                {t('wiki.kbGroupCount', { month: g.month === KB_UNGROUPED ? t('wiki.kbUngrouped') : g.month, n: g.rows.length })}
              </div>
              {g.rows.map(r => renderItem(r, false))}
            </Fragment>
          ))}
        </SectionBlock>
      </States>
      {!rows.length && !loading && !err && (
        <div className="flex justify-center">
          <Button size="sm" onClick={() => setCreating(true)}>{t('wiki.kbNewBtn')}</Button>
        </div>
      )}
      {editing && <KbDocEditor file={editing} initialMode={editMode} close={() => setEditing('')} saved={reload} />}
      {creating && <KbDocNew close={() => setCreating(false)} saved={reload} />}
    </div>
  )
}

export function WikiPage({ initialTab = 'wiki' }: { initialTab?: 'wiki' | 'crystals' | 'artifacts' | 'entities' | 'kb' }) {
  const { t } = useI18n()
  const [tab, setTab] = useState<'wiki' | 'crystals' | 'artifacts' | 'entities' | 'kb'>(initialTab)
  return (
    <div className="mx-auto max-w-5xl space-y-4">
      <div className="flex items-center justify-between border-b border-border pb-2.5">
        <SegmentedTabs<'wiki' | 'crystals' | 'artifacts' | 'entities' | 'kb'>
          value={tab}
          onChange={setTab}
          options={[['wiki', t('wiki.tab.wiki')], ['crystals', t('wiki.tab.crystals')], ['artifacts', t('wiki.tab.artifacts')], ['entities', t('wiki.tab.entities')], ['kb', t('wiki.tab.kb')]]}
        />
      </div>
      {tab === 'crystals' ? <CrystalsPage /> : tab === 'artifacts' ? <ArtifactsPage /> : tab === 'entities' ? <EntityListTab /> : tab === 'kb' ? <KbTab /> : <WikiTab />}
    </div>
  )
}

function WikiTab() {
  const { t } = useI18n()
  const { data, err, loading, reload } = useApi<Row[]>('/api/wiki_list')
  const [entity, setEntity] = useState(''), [msg, setMsg] = useState(''), [bad, setBad] = useState(false), [detail, setDetail] = useState<Row | null>(null)
  const generate = async () => {
    if (!entity.trim()) return
    setBad(false); setMsg(t('wiki.generating'))
    try {
      const r = await apiPost<Row>('/api/wiki_gen', { entity }, { keepOkFalse: true })
      if (r.code === 'token_budget') {
        const m = Math.ceil(Number(r.retry_after_secs || 3600) / 60)
        setBad(true); setMsg(t('wiki.budgetHit', { mins: m })); return
      }
      setMsg(r.content ? (r.fallback ? t('wiki.fallbackPreview') : t('wiki.generated')) : t('wiki.noMaterial'))
      reload()
    } catch (e) { setBad(true); setMsg(String(e)) }
  }
  const open = async (r: Row) => {
    const name = text(r.entity).replace(/^📚\s*/, '')
    try {
      const c = await apiPost<Row>('/api/wiki_read', { entity: name })
      setDetail({ name: text(r.display) || text(r.entity), wiki: text(c.content) })
    } catch (e) { setBad(true); setMsg(String(e)) }
  }
  const rows = data || []
  return (
    <div className="space-y-4">
      <TopicsSection />
      <div className="flex flex-wrap items-center gap-2 rounded-[8px] border border-border bg-card p-2.5">
        <Input uiSize="sm" value={entity} onChange={e => setEntity(e.target.value)} placeholder={t('wiki.genPh')} className="min-w-0 flex-1" />
        <Button size="sm" onClick={generate}>{t('wiki.genBtn')}</Button>
      </div>
      {msg && <InlineAlert variant={bad ? 'error' : 'info'} onDismiss={() => setMsg('')}>{msg}</InlineAlert>}
      <States loading={loading} err={err} empty={!rows.length}>
        <SectionBlock title={t('wiki.listTitle', { n: rows.length })} description={t('wiki.listDesc')}>
          {rows.map((row, i) => {
            const badge = chunkTypeLabel(row)
            const title = text(row.display || row.entity || row.title || `#${i}`)
            const meta = [text(row.type || row.kind), text(row.created_at || row.updated_at || row.ts).slice(0, 16)].filter(Boolean).join(' · ')
            return (
              <div
                key={text(row.entity || row.id || i)}
                role="button"
                tabIndex={0}
                onClick={() => open(row)}
                onKeyDown={e => { if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); void open(row) } }}
                className="cursor-pointer space-y-1 px-4 py-3 text-xs transition-colors hover:bg-card2/45 focus-visible:outline-2 focus-visible:outline-offset-[-2px] focus-visible:outline-primary"
              >
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div className="flex min-w-0 items-center gap-1.5">
                    {badge && <Badge variant="secondary">{badge}</Badge>}
                    <b className="truncate text-[13px] font-medium text-ink">{title}</b>
                  </div>
                  {meta && <span className="shrink-0 font-mono text-[10.5px] text-subtle">{meta}</span>}
                </div>
                {supplementLines(row).map((l, j) => (
                  <div key={`supp-${j}`} className="font-mono text-[11px] text-subtle">{l}</div>
                ))}
                <div className="text-ink2"><Clamp text={text(row.content || row.text || row.body)} n={260} /></div>
              </div>
            )
          })}
        </SectionBlock>
      </States>
      {detail && <Detail title={text(detail.name)} body={text(detail.wiki) || t('wiki.noWikiYet')} close={() => setDetail(null)} />}
    </div>
  )
}

// Detail 改基于 SlideOver（修资料库悬浮四 bug——Esc 无效/背景滚动穿透/旧绿遮罩/双滚动条）；
// body 面板自身滚动，去掉 Markdown 72vh 内层限高
function Detail({title,body,close}:{title:string;body:string;close:()=>void}) { return <SlideOver title={title} onClose={close}><Markdown text={body} /></SlideOver> }
