import { FlushRow, SplitWorkbench } from '@/components/layout/PageShell'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { cn } from '@/lib/utils'
import { apiGet } from '../../api'
import { useI18n } from '../../i18n'
import { Search, RefreshCw, Upload, X } from 'lucide-react'
import { useEffect, useMemo, useRef, useState } from 'react'
import { Sel } from '../../sel'
import { SlideOver, States, useApi } from '../../shared'
import { ExternalSessionsImporter } from './ExternalSessionsImporter'
import { SessionConversationView } from './SessionConversationView'
import { renderHighlightSegments } from './highlight'
import { HARNESS_TOOLS, formatMtime, toolLabel, type OpenSessionTarget, type SessionCursor, type SessionIndexingStatus, type SessionListItem, type SessionListPayload, type SessionSearchItem, type SessionSearchPayload } from './types'

type HandoffItem = {
  id: string
  space_id: string
  cwd: string
  from_tool: string
  title: string
  status: string
  created_at: string
  claimed_by: string
}

export function SessionsPage({ initialTarget = null }: { initialTarget?: OpenSessionTarget | null }) {
  const { t } = useI18n()
  const handoffsApi = useApi<{ handoffs?: HandoffItem[] }>('/api/v2/handoffs?limit=10')
  const handoffs = handoffsApi.data?.handoffs ?? []
  const [importerOpen, setImporterOpen] = useState(false)
  const [toolFilter, setToolFilter] = useState('all')
  const [spaceFilter, setSpaceFilter] = useState('all')
  const [rawQuery, setRawQuery] = useState('')
  const [query, setQuery] = useState('')
  const [searchScope, setSearchScope] = useState<'all' | 'conversation' | 'user'>('all')
  const [searchSort, setSearchSort] = useState<'relevance' | 'newest'>('relevance')
  const [searchSince, setSearchSince] = useState('')
  const [items, setItems] = useState<SessionListItem[]>([])
  const [searchHits, setSearchHits] = useState<SessionSearchItem[]>([])
  const [total, setTotal] = useState(0)
  const [totalMatches, setTotalMatches] = useState(0)
  const [toolCounts, setToolCounts] = useState<Record<string, number>>({})
  const [spaces, setSpaces] = useState<string[]>([])
  const [listCursor, setListCursor] = useState<SessionCursor | null>(null)
  const [searchCursor, setSearchCursor] = useState<string | null>(null)
  const [indexing, setIndexing] = useState<SessionIndexingStatus | null>(null)
  const [loading, setLoading] = useState(true)
  const [loadingMore, setLoadingMore] = useState(false)
  const [err, setErr] = useState('')
  const [openTarget, setOpenTarget] = useState<OpenSessionTarget | null>(() => initialTarget)

  useEffect(() => {
    if (!initialTarget?.sessionKey) return
    setOpenTarget(initialTarget)
  }, [initialTarget?.sessionKey, initialTarget?.focusFile, initialTarget?.focusFileIndex, initialTarget?.highlightQuery])
  const [reloadTick, setReloadTick] = useState(0)
  const syncNextRef = useRef(false)
  const reqSeqRef = useRef(0)
  const hasCountsRef = useRef(false)

  useEffect(() => {
    const t = setTimeout(() => setQuery(rawQuery.trim().slice(0, 256)), 240)
    return () => clearTimeout(t)
  }, [rawQuery])

  const buildSearchParams = (extra?: { fresh?: boolean; cursor?: string }) => {
    const qs = new URLSearchParams()
    qs.set('q', query)
    if (toolFilter !== 'all') qs.set('tool', toolFilter)
    if (spaceFilter !== 'all') qs.set('space', spaceFilter)
    qs.set('scope', searchScope)
    qs.set('sort', searchSort)
    if (searchSince) qs.set('since', searchSince)
    if (extra?.fresh) qs.set('fresh', '1')
    if (extra?.cursor) qs.set('cursor', extra.cursor)
    qs.set('limit', '20')
    return qs.toString()
  }

  useEffect(() => {
    let cancelled = false
    const seq = ++reqSeqRef.current
    const wantSync = syncNextRef.current
    syncNextRef.current = false
    setLoading(true); setErr(''); setLoadingMore(false); setListCursor(null); setSearchCursor(null)

    if (query) {
      if (!hasCountsRef.current) {
        apiGet<SessionListPayload>('/api/v2/sessions?limit=1')
          .then(meta => {
            if (cancelled) return
            hasCountsRef.current = true
            setToolCounts(meta.tool_counts ?? {})
            setSpaces(Array.isArray(meta.spaces) ? meta.spaces : [])
          })
          .catch(() => {})
      }

      apiGet<SessionSearchPayload>(`/api/v2/sessions/search?${buildSearchParams({ fresh: wantSync })}`)
        .then(d => {
          if (cancelled || seq !== reqSeqRef.current) return
          setSearchHits(Array.isArray(d.items) ? d.items : [])
          setItems([])
          setTotal(Number(d.total_sessions ?? 0))
          setTotalMatches(Number(d.total_matches ?? 0))
          setSearchCursor(typeof d.next_cursor === 'string' && d.next_cursor ? d.next_cursor : null)
          setIndexing(d.indexing ?? null)
        })
        .catch(e => {
          if (cancelled || seq !== reqSeqRef.current) return
          setErr(String(e))
        })
        .finally(() => {
          if (!cancelled && seq === reqSeqRef.current) setLoading(false)
        })
      return () => { cancelled = true }
    }

    const qs = new URLSearchParams()
    if (toolFilter !== 'all') qs.set('tool', toolFilter)
    if (spaceFilter !== 'all') qs.set('space', spaceFilter)
    if (wantSync) qs.set('sync', '1')
    qs.set('limit', '40')
    qs.set('offset', '0')
    apiGet<SessionListPayload>(`/api/v2/sessions?${qs.toString()}`)
      .then(d => {
        if (cancelled || seq !== reqSeqRef.current) return
        hasCountsRef.current = true
        setItems(Array.isArray(d.items) ? d.items : [])
        setSearchHits([])
        setTotal(Number(d.total ?? 0))
        setTotalMatches(0)
        setToolCounts(d.tool_counts ?? {})
        setSpaces(Array.isArray(d.spaces) ? d.spaces : [])
        setListCursor(d.next_cursor ?? null)
      })
      .catch(e => {
        if (cancelled || seq !== reqSeqRef.current) return
        setErr(String(e))
      })
      .finally(() => {
        if (!cancelled && seq === reqSeqRef.current) setLoading(false)
      })
    return () => { cancelled = true }
  }, [toolFilter, spaceFilter, query, searchScope, searchSort, searchSince, reloadTick])

  const loadMore = async () => {
    if (loadingMore) return
    if (query) {
      if (!searchCursor) return
      const seq = reqSeqRef.current
      const cursor = searchCursor
      setLoadingMore(true)
      try {
        const d = await apiGet<SessionSearchPayload>(`/api/v2/sessions/search?${buildSearchParams({ cursor })}`)
        if (seq !== reqSeqRef.current) return
        const next = Array.isArray(d.items) ? d.items : []
        setSearchHits(prev => {
          const seen = new Set(prev.map(it => it.session_key))
          const deduped = next.filter(it => !seen.has(it.session_key))
          return [...prev, ...deduped]
        })
        setTotal(Number(d.total_sessions ?? total))
        setSearchCursor(typeof d.next_cursor === 'string' && d.next_cursor ? d.next_cursor : null)
        if (d.indexing) setIndexing(d.indexing)
      } catch (e) {
        if (seq === reqSeqRef.current) setErr(String(e))
      } finally {
        if (seq === reqSeqRef.current) setLoadingMore(false)
      }
      return
    }

    if (!listCursor) return
    const seq = reqSeqRef.current
    const cursor = listCursor
    setLoadingMore(true)
    try {
      const qs = new URLSearchParams()
      if (toolFilter !== 'all') qs.set('tool', toolFilter)
      if (spaceFilter !== 'all') qs.set('space', spaceFilter)
      qs.set('limit', '40')
      qs.set('before_mtime', String(cursor.before_mtime))
      qs.set('before_key', cursor.before_key)
      const d = await apiGet<SessionListPayload>(`/api/v2/sessions?${qs.toString()}`)
      if (seq !== reqSeqRef.current) return
      const next = Array.isArray(d.items) ? d.items : []
      setItems(prev => {
        const seen = new Set(prev.map(it => it.session_key))
        const deduped = next.filter(it => !seen.has(it.session_key))
        return [...prev, ...deduped]
      })
      setTotal(Number(d.total ?? total))
      setListCursor(d.next_cursor ?? null)
    } catch (e) {
      if (seq === reqSeqRef.current) setErr(String(e))
    } finally {
      if (seq === reqSeqRef.current) setLoadingMore(false)
    }
  }

  const refreshNow = () => {
    syncNextRef.current = true
    setReloadTick(t => t + 1)
  }

  const filterTools = useMemo(() => {
    const known = [...HARNESS_TOOLS] as string[]
    const extra = Object.keys(toolCounts).filter(k => k !== 'all' && !known.includes(k))
    return [...known, ...extra]
  }, [toolCounts])

  const inSearchMode = !!query
  const shownCount = inSearchMode ? searchHits.length : items.length
  const hasMore = inSearchMode ? searchCursor !== null : listCursor !== null

  const sessionKeysOrder = useMemo(
    () => (inSearchMode ? searchHits.map(h => h.session_key) : items.map(i => i.session_key)),
    [inSearchMode, searchHits, items],
  )

  // 桌面分栏态自动选中首条；删除或筛选无结果时清理陈旧详情并切换至首条
  useEffect(() => {
    if (loading) return
    if (!sessionKeysOrder.length) {
      if (openTarget) setOpenTarget(null)
      return
    }
    if (typeof window !== 'undefined' && window.innerWidth < 768) return
    if (openTarget && sessionKeysOrder.includes(openTarget.sessionKey)) return
    if (inSearchMode && searchHits[0]) {
      const first = searchHits[0]
      const hit = first.hits[0]
      setOpenTarget({
        sessionKey: first.session_key,
        focusFile: hit?.file ?? null,
        focusFileIndex: hit?.file_index ?? null,
        highlightQuery: query,
      })
    } else if (items[0]) {
      setOpenTarget({ sessionKey: items[0].session_key })
    }
  }, [loading, sessionKeysOrder, openTarget, inSearchMode, searchHits, items, query])

  // ↑/↓ 键盘快速切换会话（焦点不在输入框/下拉控件且无模态框打开时）
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== 'ArrowDown' && e.key !== 'ArrowUp') return
      if (importerOpen || document.querySelector('[role="dialog"]')) return
      const tag = (e.target as HTMLElement | null)?.tagName
      if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT' || (e.target as HTMLElement | null)?.isContentEditable) return
      if (!sessionKeysOrder.length) return
      e.preventDefault()
      const curIdx = openTarget ? sessionKeysOrder.indexOf(openTarget.sessionKey) : -1
      const nextIdx = e.key === 'ArrowDown'
        ? Math.min(sessionKeysOrder.length - 1, curIdx + 1)
        : Math.max(0, curIdx <= 0 ? 0 : curIdx - 1)
      const nextKey = sessionKeysOrder[nextIdx]
      if (!nextKey || nextKey === openTarget?.sessionKey) return
      if (inSearchMode) {
        const hitRow = searchHits.find(h => h.session_key === nextKey)
        const hit = hitRow?.hits[0]
        setOpenTarget({
          sessionKey: nextKey,
          focusFile: hit?.file ?? null,
          focusFileIndex: hit?.file_index ?? null,
          highlightQuery: query,
        })
      } else {
        setOpenTarget({ sessionKey: nextKey })
      }
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [sessionKeysOrder, openTarget, inSearchMode, searchHits, query, importerOpen])

  return (
    <div className="flex min-h-0 flex-1 flex-col overflow-hidden">
      <SplitWorkbench
        hasSelection={!!openTarget}
        listClassName="bg-side-bg/55"
        list={
          <>
            <div className="shrink-0 border-b border-border p-3 text-xs">
              <div className="flex items-center gap-1.5">
                <div className="relative min-w-0 flex-1">
                  <Search className="pointer-events-none absolute left-2.5 top-[7px] h-3.5 w-3.5 text-subtle" />
                  <Input
                    uiSize="sm"
                    className="!pl-8 !pr-6"
                    maxLength={256}
                    placeholder={t('sessions.searchPh')}
                    value={rawQuery}
                    onChange={e => setRawQuery(e.target.value)}
                  />
                  {rawQuery && (
                    <button type="button" aria-label={t('common.clearSearch')} onClick={() => setRawQuery('')}
                      className="absolute right-1.5 top-1.5 rounded-[4px] p-0.5 text-subtle hover:bg-card2 hover:text-ink">
                      <X size={12} />
                    </button>
                  )}
                </div>
                <Button size="icon-sm" variant="outline" disabled={loading} onClick={refreshNow} title={t('sessions.refreshTitle')} aria-label={t('sessions.refreshTitle')}>
                  <RefreshCw size={13} className={loading ? 'animate-spin' : ''} />
                </Button>
                <Button size="icon-sm" variant={importerOpen ? 'secondary' : 'outline'}
                  onClick={() => setImporterOpen(v => !v)} title={t('sessions.importBtnTitle')} aria-label={t('sessions.importBtnTitle')}>
                  <Upload size={13} />
                </Button>
              </div>

              {(inSearchMode || spaces.length > 1) && (
                <div className="mt-2 flex flex-wrap items-center gap-1.5">
                  {inSearchMode && <>
                    <Sel size="sm" ariaLabel={t('sessions.scopeAria')}
                      value={searchScope} onChange={e => setSearchScope(e.target.value as 'all' | 'conversation' | 'user')}>
                      <option value="all">{t('sessions.scopeAll')}</option>
                      <option value="conversation">{t('sessions.scopeConv')}</option>
                      <option value="user">{t('sessions.scopeUser')}</option>
                    </Sel>
                    <Sel size="sm" ariaLabel={t('sessions.sortAria')}
                      value={searchSort} onChange={e => setSearchSort(e.target.value as 'relevance' | 'newest')}>
                      <option value="relevance">{t('sessions.sortRel')}</option>
                      <option value="newest">{t('sessions.sortNew')}</option>
                    </Sel>
                    <Sel size="sm" ariaLabel={t('sessions.sinceAria')}
                      value={searchSince} onChange={e => setSearchSince(e.target.value)}>
                      <option value="">{t('sessions.sinceAll')}</option>
                      <option value="24h">24h</option>
                      <option value="7d">{t('sessions.since7d')}</option>
                      <option value="30d">{t('sessions.since30d')}</option>
                      <option value="90d">{t('sessions.since90d')}</option>
                    </Sel>
                  </>}
                  {spaces.length > 1 && (
                    <Sel size="sm" ariaLabel={t('sessions.spaceAria')}
                      value={spaceFilter} onChange={e => setSpaceFilter(e.target.value)}>
                      <option value="all">{t('sessions.spaceAll', { n: spaces.length })}</option>
                      {spaces.map(sp => <option key={sp} value={sp}>{sp}</option>)}
                    </Sel>
                  )}
                </div>
              )}

              {inSearchMode && indexing?.phase === 'backfilling' && (
                <div className="mt-2 rounded-[6px] border border-warning/35 bg-warning/10 px-2.5 py-1.5 text-[11px] text-warning">
                  {t('sessions.backfilling', { done: indexing.indexed_parts, total: indexing.total_parts, msgs: indexing.total_messages })}
                </div>
              )}

              <div className="mt-2 flex flex-wrap items-center gap-1">
                {filterTools.map(k => {
                  const cnt = toolCounts[k]
                  if (k !== 'all' && !cnt && toolFilter !== k) return null
                  const active = toolFilter === k
                  return (
                    <button key={k} type="button" onClick={() => setToolFilter(k)}
                      className={cn(
                        'inline-flex items-center gap-1 rounded-[4px] px-1.5 py-0.5 text-[11px] transition-colors',
                        active ? 'bg-card2 font-medium text-ink ring-1 ring-line-strong' : 'text-subtle hover:bg-card2/60 hover:text-ink2',
                      )}>
                      <span>{toolLabel(k)}</span>
                      {cnt !== undefined && <span className="font-mono text-[10px] opacity-70">{cnt}</span>}
                    </button>
                  )
                })}
              </div>

              <div className="mt-1.5 flex items-center justify-between font-mono text-[10.5px] text-subtle">
                <span>
                  {inSearchMode ? t('sessions.summarySearch', { sessions: total, matches: totalMatches }) : t('sessions.summaryList', { sessions: total })}
                </span>
                <span className="hidden opacity-70 md:inline">↑/↓</span>
              </div>
            </div>

            <div className="min-h-0 flex-1 overflow-y-auto">
              <States loading={loading} err={err} empty={!shownCount}>
                <div className="divide-y divide-border">
                  {inSearchMode
                    ? searchHits.map(r => {
                        const selected = openTarget?.sessionKey === r.session_key
                        const timeStr = formatMtime(Number(r.latest_mtime ?? 0), r.latest_date)
                        const primaryHit = r.hits[0]
                        return (
                          <FlushRow
                            key={r.session_key}
                            selected={selected}
                            onSelect={() => setOpenTarget({
                              sessionKey: r.session_key,
                              focusFile: primaryHit?.file ?? null,
                              focusFileIndex: primaryHit?.file_index ?? null,
                              highlightQuery: query,
                            })}
                          >
                            <div className="flex items-center justify-between gap-2">
                              <span className="truncate text-[13px] font-medium text-ink" title={r.title || r.base_sid}>
                                {r.title || r.base_sid}
                              </span>
                              <span className="shrink-0 font-mono text-[10.5px] text-subtle">{timeStr}</span>
                            </div>
                            <div className="mt-1 flex flex-wrap items-center gap-1.5 font-mono text-[10.5px] text-subtle">
                              <span className="rounded-[4px] bg-card2 px-1 py-px text-ink2">{toolLabel(r.tool)}</span>
                              <span className="text-primary">{t('sessions.matchCount', { n: r.match_count })}</span>
                              {(r.distilled_count ?? 0) > 0 && <span>{t('sessions.memCount', { n: r.distilled_count ?? 0 })}</span>}
                              {r.space && r.space !== 'default' && <span>· {r.space}</span>}
                            </div>
                            {r.hits.length > 0 && (
                              <div className="mt-1.5 space-y-1">
                                {r.hits.slice(0, 2).map(hit => {
                                  const isUserHit = hit.role === 'user'
                                  return (
                                    <button
                                      type="button"
                                      key={`${hit.file}:${hit.file_index}`}
                                      className="block w-full rounded-[4px] border border-border/80 bg-background/60 px-2 py-1 text-left text-[11px] transition-colors hover:border-primary/50"
                                      onClick={e => {
                                        e.stopPropagation()
                                        setOpenTarget({
                                          sessionKey: r.session_key,
                                          focusFile: hit.file,
                                          focusFileIndex: hit.file_index,
                                          highlightQuery: query,
                                        })
                                      }}
                                    >
                                      <span className="mr-1 font-mono text-[10px] text-subtle">
                                        {isUserHit ? 'USER' : 'ASST'} #{hit.file_index + 1}
                                      </span>
                                      <span className="line-clamp-1 break-all text-ink2">
                                        {renderHighlightSegments(hit.highlights)}
                                      </span>
                                    </button>
                                  )
                                })}
                              </div>
                            )}
                          </FlushRow>
                        )
                      })
                    : items.map(r => {
                        const selected = openTarget?.sessionKey === r.session_key
                        const kb = Math.max(1, Math.round(Number(r.total_size ?? 0) / 1024))
                        const timeStr = formatMtime(Number(r.latest_mtime ?? 0), r.latest_date)
                        return (
                          <FlushRow
                            key={r.session_key}
                            selected={selected}
                            onSelect={() => setOpenTarget({ sessionKey: r.session_key })}
                          >
                            <div className="flex items-center justify-between gap-2">
                              <span className="truncate text-[13px] font-medium text-ink" title={r.title || r.base_sid}>
                                {r.title || r.base_sid}
                              </span>
                              <span className="shrink-0 font-mono text-[10.5px] text-subtle">{timeStr}</span>
                            </div>
                            {r.summary ? <p className="mt-0.5 line-clamp-1 text-[11.5px] text-ink2">{r.summary}</p> : null}
                            <div className="mt-1 flex items-center gap-1.5 font-mono text-[10.5px] text-subtle">
                              <span className="rounded-[4px] bg-card2 px-1 py-px text-ink2">{toolLabel(r.tool)}</span>
                              <span>{r.msg_count} msgs</span>
                              <span>· {kb}KB</span>
                              {r.part_count > 1 && <span>· {r.part_count}p</span>}
                              {r.space && r.space !== 'default' && <span>· {r.space}</span>}
                            </div>
                          </FlushRow>
                        )
                      })}
                </div>
                {hasMore && (
                  <div className="border-t border-border p-3 text-center">
                    <Button size="sm" variant="outline" className="w-full" disabled={loadingMore} onClick={loadMore}>
                      {loadingMore ? t('common.loading') : t('sessions.loadMore', { rem: Math.max(0, total - shownCount) })}
                    </Button>
                  </div>
                )}
                {(handoffs.length > 0 || handoffsApi.err) && (
                  <details className="border-t border-border bg-card/30 px-3 py-2 text-xs">
                    <summary className="cursor-pointer font-medium text-ink2">
                      {t('sessions.handoffsTitle', { n: handoffs.length })}
                    </summary>
                    <div className="mt-2 space-y-1.5">
                      {handoffsApi.err ? (
                        <div className="text-[11px] text-subtle">{handoffsApi.err}</div>
                      ) : handoffs.length === 0 ? (
                        <div className="text-[11px] text-subtle">{t('sessions.handoffsEmpty')}</div>
                      ) : handoffs.map(h => (
                        <div key={h.id} className="rounded-[6px] border border-border bg-card/60 px-2.5 py-1.5">
                          <div className="flex items-center justify-between gap-2">
                            <span className="truncate font-medium text-ink">{h.title || h.cwd || h.id}</span>
                            <Badge variant={h.status === 'pending' ? 'secondary' : 'outline'} className="font-mono text-[10px]">
                              {h.status}
                            </Badge>
                          </div>
                          <div className="mt-0.5 flex flex-wrap items-center gap-1.5 font-mono text-[10px] text-subtle">
                            <span>{toolLabel(h.from_tool)}</span>
                            {h.claimed_by && <span>· {t('sessions.handoffClaimedBy', { tool: toolLabel(h.claimed_by) })}</span>}
                            {h.space_id && h.space_id !== 'default' && <span>· {h.space_id}</span>}
                          </div>
                        </div>
                      ))}
                    </div>
                  </details>
                )}
              </States>
            </div>
          </>
        }
        emptyDetail={
          <div className="flex flex-1 flex-col items-center justify-center p-8 text-center text-subtle">
            <div className="max-w-sm rounded-[8px] border border-border bg-card/60 px-6 py-5">
              <p className="m-0 text-[13px] font-medium text-ink">{t('sessions.emptyDetailTitle')}</p>
              <p className="mt-1.5 text-xs text-subtle">{t('sessions.emptyDetailDesc')}</p>
            </div>
          </div>
        }
        detail={openTarget && (
          <SessionConversationView
            key={openTarget.sessionKey}
            sessionKey={openTarget.sessionKey}
            focusFile={openTarget.focusFile}
            focusFileIndex={openTarget.focusFileIndex}
            highlightQuery={openTarget.highlightQuery}
            onMutated={() => { hasCountsRef.current = false; setReloadTick(t => t + 1) }}
            onDeleted={() => { setOpenTarget(null); hasCountsRef.current = false; setReloadTick(t => t + 1) }}
            close={() => { setOpenTarget(null); if (location.hash.startsWith('#/sessions?')) location.hash = '#/sessions' }}
          />
        )}
      />

      {importerOpen && (
        <SlideOver title={t('sessions.importBtnTitle')} onClose={() => setImporterOpen(false)}>
          <ExternalSessionsImporter onImported={() => { refreshNow(); setImporterOpen(false) }} />
        </SlideOver>
      )}
    </div>
  )
}
