import { InlineAlert } from '@/components/ui/alert'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Input, Textarea } from '@/components/ui/input'
import { cn } from '@/lib/utils'
import { apiGet, apiPost } from '../../api'
import { useI18n, type MessageKey } from '../../i18n'
import { MoreHorizontal, Copy, Download, Pencil, Trash2, Lock, Unlock, PanelRight, ChevronLeft } from 'lucide-react'
import { Markdown } from '../../markdown'
import { Fragment, useEffect, useMemo, useRef, useState } from 'react'
import { SlideOver, States, useApi, useArm } from '../../shared'
import { type Row, text } from '../../shared/workspaceHelpers'
import { renderHighlightSegments } from './highlight'
import { PREVIEW_CHAR_LIMIT, buildExcerptSegments, cleanPromptPreview, formatMtime, toolLabel, type MergedMessage, type SessionDetailPayload } from './types'

export function SessionConversationView({
  sessionKey,
  close,
  focusFile,
  focusFileIndex,
  highlightQuery,
  onMutated,
  onDeleted,
}: {
  sessionKey: string
  close: () => void
  focusFile?: string | null
  focusFileIndex?: number | null
  highlightQuery?: string | null
  onMutated?: () => void
  onDeleted?: () => void
}) {
  const { t } = useI18n()
  const detail = useApi<SessionDetailPayload>(`/api/v2/sessions/detail?key=${encodeURIComponent(sessionKey)}`)
  const d = detail.data
  const [msg, setMsg] = useState(''), [bad, setBad] = useState(false), [busy, setBusy] = useState(-1)
  const [distillArm, armDistill, disarmDistill] = useArm()
  const [filterQ, setFilterQ] = useState('')
  const [onlyUser, setOnlyUser] = useState(false)
  const [showInspector, setShowInspector] = useState(true)
  const [mobileInspectorOpen, setMobileInspectorOpen] = useState(false)
  const [moreOpen, setMoreOpen] = useState(false)
  const [expanded, setExpanded] = useState<Record<number, boolean>>({})
  const [jumpedTargetIdx, setJumpedTargetIdx] = useState<number | null>(null)
  const [redactExport, setRedactExport] = useState(true)
  const [exportBusy, setExportBusy] = useState(false)
  const [renaming, setRenaming] = useState(false)
  const [renameDraft, setRenameDraft] = useState('')
  const [renameBusy, setRenameBusy] = useState(false)
  const [delArm, armDel, disarmDel] = useArm()
  const [delBusy, setDelBusy] = useState(false)
  const [manualCopy, setManualCopy] = useState<{ label: string; content: string; filename: string } | null>(null)
  const didAutoJumpRef = useRef('')
  const activeKeyRef = useRef(sessionKey)
  const moreRef = useRef<HTMLDivElement | null>(null)

  useEffect(() => {
    activeKeyRef.current = sessionKey
    setRenaming(false); setRenameDraft(''); disarmDel(); disarmDistill(); setMobileInspectorOpen(false)
    setMsg(''); setBad(false); setFilterQ(''); setExpanded({}); setManualCopy(null); setMoreOpen(false)
    return () => {
      activeKeyRef.current = ''
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [sessionKey])

  useEffect(() => {
    if (!moreOpen && delArm === 'session') disarmDel()
  }, [moreOpen, delArm, disarmDel])

  useEffect(() => {
    if (!moreOpen) return
    const onDown = (e: MouseEvent) => {
      if (moreRef.current && !moreRef.current.contains(e.target as Node)) setMoreOpen(false)
    }
    window.addEventListener('mousedown', onDown)
    return () => window.removeEventListener('mousedown', onDown)
  }, [moreOpen])

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== 'Escape') return
      if (renaming) { setRenaming(false); return }
      if (moreOpen) { setMoreOpen(false); return }
      if (manualCopy) { setManualCopy(null); return }
      if (typeof window !== 'undefined' && window.innerWidth < 768) close()
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [close, renaming, moreOpen, manualCopy])

  useEffect(() => {
    if (!d || !focusFile || focusFileIndex === null || focusFileIndex === undefined) {
      setJumpedTargetIdx(null)
      return
    }
    const target = d.messages.find(m => m.file === focusFile && m.file_index === focusFileIndex)
    if (!target) return
    const jumpKey = `${sessionKey}::${focusFile}::${focusFileIndex}`
    if (didAutoJumpRef.current === jumpKey) return
    didAutoJumpRef.current = jumpKey
    setFilterQ('')
    if (target.role !== 'user') setOnlyUser(false)
    setExpanded(prev => ({ ...prev, [target.global_index]: true }))
    setJumpedTargetIdx(target.global_index)
  }, [d, sessionKey, focusFile, focusFileIndex])

  const allMsgs = d?.messages ?? []
  const userPrompts = useMemo(() => {
    const out: { global_index: number; seq: number; label: string }[] = []
    let seq = 0
    for (const m of allMsgs) {
      if (m.role !== 'user') continue
      seq += 1
      const c = cleanPromptPreview(m.text)
      if (!c) continue
      out.push({
        global_index: m.global_index,
        seq,
        label: c.length > 28 ? `${c.slice(0, 28)}…` : c,
      })
    }
    return out
  }, [allMsgs])

  const visibleMsgs = useMemo(() => {
    const kw = filterQ.trim().toLowerCase()
    return allMsgs.filter(m => {
      if (onlyUser && m.role !== 'user') return false
      if (kw && !m.text.toLowerCase().includes(kw)) return false
      return true
    })
  }, [allMsgs, onlyUser, filterQ])

  useEffect(() => {
    if (jumpedTargetIdx === null) return
    if (!visibleMsgs.some(m => m.global_index === jumpedTargetIdx)) return
    let raf2 = 0
    const raf1 = requestAnimationFrame(() => {
      raf2 = requestAnimationFrame(() => {
        document.getElementById(`smsg-${jumpedTargetIdx}`)?.scrollIntoView({ behavior: 'smooth', block: 'center' })
      })
    })
    return () => {
      cancelAnimationFrame(raf1)
      if (raf2) cancelAnimationFrame(raf2)
    }
  }, [jumpedTargetIdx, visibleMsgs])

  const triggerTextDownload = (filename: string, mime: string, content: string) => {
    const blob = new Blob([content], { type: mime })
    const url = URL.createObjectURL(blob)
    const a = document.createElement('a')
    a.href = url
    a.download = filename
    document.body.appendChild(a)
    a.click()
    a.remove()
    // 延迟释放 Blob URL，避免 Safari / WKWebView 尚未读取即中断下载（独立定时器不随切换会话取消）
    window.setTimeout(() => URL.revokeObjectURL(url), 10_000)
  }

  const fetchExport = async (fmt: 'handoff' | 'md' | 'json') => {
    const qs = new URLSearchParams({
      key: sessionKey,
      format: fmt,
      redact: redactExport ? '1' : '0',
    })
    return apiGet<Row>(`/api/v2/sessions/export?${qs.toString()}`)
  }

  const copyTextFallback = (content: string): boolean => {
    const ta = document.createElement('textarea')
    ta.value = content
    ta.setAttribute('readonly', '')
    ta.style.position = 'fixed'
    ta.style.left = '-9999px'
    ta.style.top = '0'
    document.body.appendChild(ta)
    ta.focus()
    ta.select()
    let ok = false
    try { ok = document.execCommand('copy') } catch { ok = false }
    ta.remove()
    return ok
  }

  const writeTextSyncPreferred = async (content: string): Promise<boolean> => {
    if (!window.isSecureContext || !navigator.clipboard?.writeText) {
      return copyTextFallback(content)
    }
    try {
      await navigator.clipboard.writeText(content)
      return true
    } catch {
      return copyTextFallback(content)
    }
  }

  const copyExport = async (fmt: 'handoff' | 'md', labelKey: MessageKey) => {
    if (!d || exportBusy) return
    const label = t(labelKey)
    const reqKey = sessionKey
    setExportBusy(true); setBad(false); setMsg(''); setManualCopy(null)
    const fallbackName = `${d.base_sid || 'session'}${fmt === 'handoff' ? '-handoff' : ''}.md`
    const contentPromise = fetchExport(fmt).then(r => ({
      content: text(r.content),
      filename: text(r.filename) || fallbackName,
    }))
    const asyncItemResult: Promise<boolean> | null = (window.isSecureContext && typeof ClipboardItem !== 'undefined' && navigator.clipboard?.write)
      ? navigator.clipboard.write([
          new ClipboardItem({
            'text/plain': contentPromise.then(x => new Blob([x.content], { type: 'text/plain' })),
          }),
        ]).then(() => true, () => false)
      : null

    let exported: { content: string; filename: string }
    try {
      exported = await contentPromise
    } catch (e) {
      void asyncItemResult
      if (activeKeyRef.current !== reqKey) return
      setBad(true); setMsg(t('sessions.copyFailedGet', { label, err: e instanceof Error ? e.message : String(e) }))
      setExportBusy(false)
      return
    }
    if (activeKeyRef.current !== reqKey) return

    try {
      if (asyncItemResult && await asyncItemResult) {
        if (activeKeyRef.current !== reqKey) return
        setBad(false); setMsg(redactExport ? t('sessions.copiedRedacted', { label }) : t('sessions.copiedPlain', { label }))
        return
      }
      if (activeKeyRef.current !== reqKey) return

      if (await writeTextSyncPreferred(exported.content)) {
        if (activeKeyRef.current !== reqKey) return
        setBad(false); setMsg(redactExport ? t('sessions.copiedRedacted', { label }) : t('sessions.copiedPlain', { label }))
      } else if (activeKeyRef.current === reqKey) {
        setManualCopy({ label, content: exported.content, filename: exported.filename })
        setBad(false); setMsg(t('sessions.manualCopyMsg', { mode: redactExport ? t('sessions.redactedTag') : t('sessions.plainTag') }))
      }
    } finally {
      if (activeKeyRef.current === reqKey) setExportBusy(false)
    }
  }

  const downloadExport = async (fmt: 'md' | 'json', mime: string, fallbackExt: string) => {
    if (!d || exportBusy) return
    const reqKey = sessionKey
    setExportBusy(true); setBad(false); setMsg('')
    try {
      const r = await fetchExport(fmt)
      if (activeKeyRef.current !== reqKey) return
      const fname = text(r.filename) || `${d.base_sid || 'session'}.${fallbackExt}`
      triggerTextDownload(fname, mime, text(r.content))
      setBad(false); setMsg(t('sessions.exportedFile', { file: fname, suffix: redactExport ? ` (${t('sessions.redactedTag')})` : '' }))
    } catch (e) {
      if (activeKeyRef.current !== reqKey) return
      setBad(true); setMsg(t('sessions.exportFailed', { fmt: fmt.toUpperCase(), err: e instanceof Error ? e.message : String(e) }))
    } finally {
      if (activeKeyRef.current === reqKey) setExportBusy(false)
    }
  }

  const saveRename = async () => {
    if (renameBusy) return
    setRenameBusy(true); setBad(false); setMsg('')
    try {
      const r = await apiPost<Row>('/api/v2/sessions/rename', {
        key: sessionKey,
        title: renameDraft,
      })
      setRenaming(false)
      setBad(false); setMsg(t('sessions.titleUpdated', { title: text(r.title) }))
      detail.reload()
      onMutated?.()
    } catch (e) {
      setBad(true); setMsg(t('sessions.renameFailed', { err: e instanceof Error ? e.message : String(e) }))
    } finally {
      setRenameBusy(false)
    }
  }

  const deleteSession = async () => {
    if (delBusy) return
    if (delArm !== 'session') {
      armDel('session'); setBad(false); setMsg(t('sessions.deleteArmPrompt'))
      return
    }
    disarmDel()
    const reqKey = sessionKey
    setDelBusy(true); setBad(false); setMsg('')
    try {
      await apiPost<Row>('/api/v2/sessions/delete', {
        key: reqKey,
        confirm: true,
      })
      if (activeKeyRef.current !== reqKey) return
      setMoreOpen(false)
      if (onDeleted) onDeleted()
      else { onMutated?.(); close() }
    } catch (e) {
      if (activeKeyRef.current !== reqKey) return
      setBad(true); setMsg(t('sessions.deleteFailed', { err: e instanceof Error ? e.message : String(e) }))
    } finally {
      if (activeKeyRef.current === reqKey) setDelBusy(false)
    }
  }

  const distill = async (m: MergedMessage, token: string) => {
    setBusy(m.global_index); setBad(false); setMsg('')
    try {
      const r = await apiPost<Row>('/api/v2/thread-messages/distill/apply', {
        file: m.file, index: m.file_index, token, type: 'fact',
      }, { keepOkFalse: true })
      if (r.reason === 'duplicate') {
        setBad(true); setMsg(t('sessions.distillDup', { sim: Number(r.sim).toFixed(2), existing: text(r.existing) }))
      } else if (r.ok === false) {
        setBad(true); setMsg(text(r.error) || t('common.operationFailed'))
      } else {
        setBad(false); setMsg(t('sessions.distillSaved', { id: text(r.id) })); detail.reload()
      }
    } catch (e) {
      const s = String(e); setBad(true)
      setMsg(s.includes('409') ? t('sessions.distill409') : s.includes('404') ? t('sessions.distill404') : s)
    }
    setBusy(-1)
  }

  const distillPreview = async (m: MergedMessage) => {
    if (distillArm !== m.global_index) {
      armDistill(m.global_index); setMsg(''); setBad(false)
      return
    }
    disarmDistill(); setBusy(m.global_index); setBad(false); setMsg(t('sessions.distillPreviewing'))
    try {
      const r = await apiPost<Row>('/api/v2/thread-messages/distill/preview', {
        file: m.file, index: m.file_index,
      })
      await distill(m, text(r.token))
    } catch (e) { setBad(true); setMsg(String(e)); setBusy(-1) }
  }

  const copyRef = async (m: MergedMessage) => {
    const uri = `mem://thread/${encodeURIComponent(m.file)}/message/${m.file_index}`
    if (await writeTextSyncPreferred(uri)) { setMsg(t('sessions.refCopied', { uri })); setBad(false) }
    else { setBad(true); setMsg(t('common.clipboardRestricted')) }
  }

  const hasInspectorContent = userPrompts.length > 0 || (d?.memories?.length ?? 0) > 0
  const renderInspectorBody = (onJump?: () => void) => (
    <>
      {d && d.memories?.length > 0 && (
        <div className="mb-4">
          <div className="mb-1.5 font-mono text-[10px] font-semibold uppercase tracking-wider text-subtle">
            {t('sessions.inspectorMems', { n: d.distilled })}
          </div>
          <div className="space-y-1.5">
            {d.memories.map(mm => (
              <div key={text(mm.id)} className="rounded-[6px] border border-border bg-card/70 px-2.5 py-1.5 text-[11.5px] leading-snug">
                <div className="font-medium text-ink">{text(mm.title)}</div>
                <div className="mt-0.5 font-mono text-[10px] text-subtle">{text(mm.type)}</div>
              </div>
            ))}
          </div>
        </div>
      )}
      {userPrompts.length > 0 && (
        <div>
          <div className="mb-1.5 font-mono text-[10px] font-semibold uppercase tracking-wider text-subtle">
            {t('sessions.inspectorPrompts', { n: userPrompts.length })}
          </div>
          <div className="space-y-0.5">
            {userPrompts.map(p => (
              <button
                key={p.global_index}
                type="button"
                className="flex w-full items-baseline gap-1.5 rounded-[4px] px-2 py-1 text-left text-[11.5px] leading-snug text-ink2 transition-colors hover:bg-card2 hover:text-ink"
                onClick={() => {
                  onJump?.()
                  document.getElementById(`smsg-${p.global_index}`)?.scrollIntoView({ behavior: 'smooth', block: 'start' })
                }}
              >
                <span className="shrink-0 font-mono text-[10px] text-subtle">#{p.seq}</span>
                <span className="truncate">{p.label}</span>
              </button>
            ))}
          </div>
        </div>
      )}
      {!hasInspectorContent && (
        <p className="text-xs text-subtle">{t('sessions.inspectorEmpty')}</p>
      )}
    </>
  )

  return (
    <div className="flex min-h-0 flex-1 flex-col overflow-hidden">
      <div className="shrink-0 border-b border-border bg-card/35 px-3.5 py-3 md:px-5">
        <div className="flex flex-wrap items-start justify-between gap-2.5 md:flex-nowrap md:gap-3">
          <div className="min-w-0 flex-1">
            <div className="flex flex-wrap items-center gap-1.5">
              <Button variant="ghost" size="icon-sm" className="md:hidden" onClick={close} aria-label={t('common.backToList')}>
                <ChevronLeft size={16} />
              </Button>
              {d && <Badge variant="secondary" className="font-mono">{toolLabel(d.tool)}</Badge>}
              {d && d.space !== 'default' && <Badge variant="outline">{d.space}</Badge>}
              {d && d.part_count > 1 && <Badge variant="outline" className="font-mono">{d.part_count}p</Badge>}
              {!renaming ? (
                <div className="group flex min-w-0 items-center gap-1.5">
                  <b className="truncate text-[14.5px] font-semibold tracking-tight text-ink">{d?.title || sessionKey}</b>
                  {d && (
                    <button type="button" title={t('common.rename')} aria-label={t('common.rename')}
                      onClick={() => { setRenameDraft(d.title || ''); setRenaming(true) }}
                      className="inline-flex size-6 shrink-0 items-center justify-center rounded-[4px] text-subtle opacity-60 transition-opacity hover:bg-card2 hover:text-ink group-hover:opacity-100">
                      <Pencil size={12} />
                    </button>
                  )}
                </div>
              ) : (
                <div className="flex min-w-0 flex-1 flex-wrap items-center gap-1.5">
                  <Input
                    uiSize="sm"
                    className="min-w-0 flex-1 sm:w-64 sm:flex-none"
                    placeholder={t('sessions.renameTitlePh')}
                    autoFocus
                    value={renameDraft}
                    onChange={e => setRenameDraft(e.target.value)}
                    onKeyDown={e => {
                      if (e.key === 'Enter' && !e.nativeEvent.isComposing) { e.preventDefault(); saveRename() }
                      if (e.key === 'Escape') { e.preventDefault(); e.stopPropagation(); setRenaming(false) }
                    }}
                  />
                  <Button size="sm" disabled={renameBusy} onClick={saveRename}>
                    {renameBusy ? t('common.saving') : t('common.save')}
                  </Button>
                  <Button size="sm" variant="ghost" disabled={renameBusy}
                    onClick={() => setRenaming(false)}>{t('common.cancel')}</Button>
                </div>
              )}
            </div>
            {d && (
              <div className="mt-1 flex flex-wrap items-center gap-2 font-mono text-[11px] text-subtle">
                <span>{t('sessions.msgCount', { n: d.msg_count })}</span>
                <span>{t('sessions.chunkCount', { n: d.chunks })}</span>
                <span>{t('sessions.memBadgeCount', { n: d.distilled })}</span>
                <span>· {formatMtime(Number(d.latest_mtime ?? 0), d.latest_date)}</span>
                <span className="truncate">· {d.base_sid}</span>
              </div>
            )}
          </div>

          <div className="flex shrink-0 flex-wrap items-center gap-1.5">
            <Button size="sm" variant={redactExport ? 'secondary' : 'outline'} className="gap-1"
              title={t('sessions.redactTitle')}
              onClick={() => { setRedactExport(v => !v); setManualCopy(null) }}>
              {redactExport ? <Lock size={11.5} /> : <Unlock size={11.5} />}
              <span>{redactExport ? t('sessions.redactOn') : t('sessions.redactOff')}</span>
            </Button>
            <Button size="sm" className="gap-1" disabled={!d || exportBusy}
              onClick={() => copyExport('handoff', 'sessions.handoffLabel')}>
              <Copy size={12} /><span>{t('sessions.copyHandoff')}</span>
            </Button>
            <Button size="icon-sm" variant={showInspector ? 'secondary' : 'outline'}
              title={t('sessions.toggleInspector')} aria-label={t('sessions.toggleInspector')}
              onClick={() => {
                if (typeof window !== 'undefined' && window.innerWidth < 1024) setMobileInspectorOpen(v => !v)
                else setShowInspector(v => !v)
              }}>
              <PanelRight size={13.5} />
            </Button>
            <div className="relative" ref={moreRef}>
              <Button size="icon-sm" variant="outline" disabled={!d}
                title={t('sessions.moreOps')} aria-label={t('sessions.moreOps')}
                onClick={() => setMoreOpen(v => !v)}>
                <MoreHorizontal size={14} />
              </Button>
              {moreOpen && (
                <div role="menu" className="absolute right-0 top-8 z-30 w-48 rounded-[8px] border border-border bg-card p-1 shadow-lg">
                  <button type="button" role="menuitem" disabled={exportBusy}
                    className="flex w-full items-center gap-2 rounded-[4px] px-2.5 py-1.5 text-left text-xs text-ink hover:bg-card2 disabled:opacity-45"
                    onClick={() => { setMoreOpen(false); copyExport('md', 'sessions.fullMdLabel') }}>
                    <Copy size={12.5} className="text-subtle" /><span>{t('sessions.copyMd')}</span>
                  </button>
                  <button type="button" role="menuitem" disabled={exportBusy}
                    className="flex w-full items-center gap-2 rounded-[4px] px-2.5 py-1.5 text-left text-xs text-ink hover:bg-card2 disabled:opacity-45"
                    onClick={() => { setMoreOpen(false); downloadExport('md', 'text/markdown;charset=utf-8', 'md') }}>
                    <Download size={12.5} className="text-subtle" /><span>{t('sessions.exportMd')}</span>
                  </button>
                  <button type="button" role="menuitem" disabled={exportBusy}
                    className="flex w-full items-center gap-2 rounded-[4px] px-2.5 py-1.5 text-left text-xs text-ink hover:bg-card2 disabled:opacity-45"
                    onClick={() => { setMoreOpen(false); downloadExport('json', 'application/json;charset=utf-8', 'json') }}>
                    <Download size={12.5} className="text-subtle" /><span>{t('sessions.exportJson')}</span>
                  </button>
                  <div className="my-1 h-px bg-border" />
                  <button type="button" role="menuitem"
                    className="flex w-full items-center gap-2 rounded-[4px] px-2.5 py-1.5 text-left text-xs text-ink hover:bg-card2"
                    onClick={() => { setMoreOpen(false); setRenameDraft(d?.title || ''); setRenaming(true) }}>
                    <Pencil size={12.5} className="text-subtle" /><span>{t('sessions.renameSession')}</span>
                  </button>
                  <div className="my-1 h-px bg-border" />
                  <button type="button" role="menuitem" disabled={delBusy}
                    className={cn(
                      'flex w-full items-center gap-2 rounded-[4px] px-2.5 py-1.5 text-left text-xs transition-colors',
                      delArm === 'session' ? 'bg-destructive font-medium text-destructive-foreground' : 'text-destructive hover:bg-destructive/10',
                    )}
                    onClick={deleteSession}>
                    <Trash2 size={12.5} />
                    <span>{delBusy ? t('common.deleting') : delArm === 'session' ? t('sessions.confirmDeleteKeepMem') : t('sessions.deleteSession')}</span>
                  </button>
                </div>
              )}
            </div>
          </div>
        </div>
      </div>

      <div className="flex shrink-0 flex-wrap items-center gap-2 border-b border-border bg-background/80 px-3.5 py-1.5 md:px-5">
        <Input uiSize="sm" className="min-w-0 flex-1 sm:w-52 sm:flex-none" placeholder={t('sessions.filterInPagePh')} value={filterQ}
          onChange={e => setFilterQ(e.target.value)} />
        <Button size="sm" variant={onlyUser ? 'secondary' : 'ghost'}
          onClick={() => setOnlyUser(v => !v)}>{t('sessions.onlyUserBtn')}</Button>
        {d?.summary && <span className="hidden truncate text-[11.5px] text-ink2 xl:inline" title={d.summary}>{t('sessions.summaryPrefix', { summary: d.summary })}</span>}
        <span className="ml-auto font-mono text-[11px] text-subtle">
          {visibleMsgs.length}/{allMsgs.length}
        </span>
      </div>

      {(msg || manualCopy) && (
        <div className="shrink-0 space-y-2 border-b border-border bg-card/30 px-3.5 py-2 md:px-5">
          {msg && (
            <InlineAlert variant={bad ? 'error' : 'success'} onDismiss={() => setMsg('')}>{msg}</InlineAlert>
          )}
          {manualCopy && (
            <div className="rounded-[6px] border border-border bg-card p-2.5 text-xs">
              <div className="mb-1.5 flex flex-wrap items-center justify-between gap-2">
                <span className="font-medium text-ink">{t('sessions.manualCopyHead', { label: manualCopy.label })}</span>
                <div className="flex items-center gap-1.5">
                  <Button size="xs" onClick={async () => {
                    if (await writeTextSyncPreferred(manualCopy.content)) {
                      setBad(false); setMsg(t('sessions.copiedPlain', { label: manualCopy.label }))
                      setManualCopy(null)
                    } else {
                      setBad(true); setMsg(t('sessions.manualCopyFail'))
                    }
                  }}>{t('sessions.copyNow')}</Button>
                  <Button size="xs" variant="outline" onClick={() => {
                    triggerTextDownload(manualCopy.filename, 'text/markdown;charset=utf-8', manualCopy.content)
                    setBad(false); setMsg(t('sessions.exportedFile', { file: manualCopy.filename, suffix: '' }))
                  }}>{t('sessions.downloadMd')}</Button>
                  <Button size="xs" variant="ghost" onClick={() => setManualCopy(null)}>{t('common.close')}</Button>
                </div>
              </div>
              <Textarea readOnly rows={4} value={manualCopy.content}
                onFocus={e => e.currentTarget.select()}
                className="font-mono text-[11px]" />
            </div>
          )}
        </div>
      )}

      <div className="flex min-h-0 flex-1 overflow-hidden">
        <div className="min-w-0 flex-1 overflow-y-auto px-3.5 py-3.5 md:px-6 md:py-4">
          <States loading={detail.loading} err={detail.err} empty={!visibleMsgs.length}>
            <div className="mx-auto max-w-3xl space-y-4">
              {visibleMsgs.map((m, idx) => {
                const isUser = m.role === 'user'
                const prevPart = idx > 0 ? visibleMsgs[idx - 1].part_num : m.part_num
                const showPartDivider = d && d.part_count > 1 && (idx === 0 || prevPart !== m.part_num)
                const isLong = m.text.length > PREVIEW_CHAR_LIMIT
                const isExp = !!expanded[m.global_index]
                const shown = isLong && !isExp ? `${m.text.slice(0, PREVIEW_CHAR_LIMIT)}\n\n…` : m.text
                const isTarget = jumpedTargetIdx === m.global_index
                const targetSegments = isTarget && highlightQuery ? buildExcerptSegments(m.text, highlightQuery) : []
                const actionActive = distillArm === m.global_index || busy === m.global_index
                return (
                  <Fragment key={m.global_index}>
                    {showPartDivider && (
                      <div className="flex items-center gap-2 py-1 font-mono text-[10.5px] text-subtle">
                        <span className="h-px flex-1 bg-border" />
                        <span>PART {m.part_num} · {m.file}</span>
                        <span className="h-px flex-1 bg-border" />
                      </div>
                    )}
                    <article id={`smsg-${m.global_index}`}
                      className={cn(
                        'group transition-colors',
                        isUser
                          ? 'rounded-[6px] border border-border bg-card px-4 py-3'
                          : 'border-l-2 border-border py-1 pl-4 hover:border-line-strong',
                        isTarget && 'rounded-[6px] border border-warning/60 bg-warning/10 px-4 py-3',
                      )}>
                      <div className="mb-1.5 flex flex-wrap items-center justify-between gap-2 text-xs">
                        <div className="flex flex-wrap items-center gap-2 font-mono text-[10.5px] text-subtle">
                          <span>#{m.global_index + 1}</span>
                          <span className={cn(
                            'rounded-[4px] px-1.5 py-px font-medium',
                            isUser ? 'bg-primary/15 text-primary' : 'bg-card2 text-ink2',
                          )}>
                            {isUser ? 'USER' : 'ASSISTANT'}
                          </span>
                          {isTarget && <Badge variant="warning" className="text-[10px]">{highlightQuery ? t('sessions.badgeHit') : t('sessions.badgeEvidence')}</Badge>}
                          <span>{m.chars} chars</span>
                        </div>
                        <div className={cn(
                          'flex items-center gap-1 transition-opacity',
                          actionActive ? 'opacity-100' : 'opacity-100 md:opacity-0 md:group-hover:opacity-100 md:focus-within:opacity-100',
                        )}>
                          <Button size="xs" variant={distillArm === m.global_index ? 'destructive' : 'outline'}
                            disabled={busy === m.global_index} onClick={() => distillPreview(m)}>
                            {distillArm === m.global_index ? t('sessions.confirmDistill') : t('sessions.distillBtn')}
                          </Button>
                          <Button size="xs" variant="ghost"
                            onClick={() => copyRef(m)}>{t('sessions.copyRefBtn')}</Button>
                        </div>
                      </div>
                      {targetSegments.length > 0 && (
                        <div className="mb-2 rounded-[4px] border border-warning/40 bg-warning/10 px-2.5 py-1.5 text-xs leading-relaxed text-ink2">
                          {renderHighlightSegments(targetSegments)}
                        </div>
                      )}
                      <Markdown text={shown} />
                      {isLong && (
                        <div className="mt-2">
                          <Button size="xs" variant="ghost" className="text-subtle"
                            onClick={() => setExpanded(prev => ({ ...prev, [m.global_index]: !isExp }))}>
                            {isExp ? t('sessions.collapseFull') : t('sessions.expandFull', { n: m.chars })}
                          </Button>
                        </div>
                      )}
                    </article>
                  </Fragment>
                )
              })}
            </div>
          </States>
        </div>

        {showInspector && hasInspectorContent && (
          <aside className="hidden w-[252px] shrink-0 overflow-y-auto border-l border-border bg-side-bg/45 p-3 lg:block">
            {renderInspectorBody()}
          </aside>
        )}
      </div>

      {mobileInspectorOpen && (
        <SlideOver title={t('sessions.mobileInspectorTitle')} width={360} onClose={() => setMobileInspectorOpen(false)}>
          {renderInspectorBody(() => setMobileInspectorOpen(false))}
        </SlideOver>
      )}
    </div>
  )
}
