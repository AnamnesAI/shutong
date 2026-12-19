import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { apiGet } from './api'
import { ObjectLink } from './object'
import { States } from './shared'
import { FlushRow, SegmentedTabs, SplitWorkbench } from '@/components/layout/PageShell'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Badge } from '@/components/ui/badge'
import { ChevronLeft, Maximize2, Minus, Plus, Search, X } from 'lucide-react'
import { useI18n, type MessageKey } from './i18n'

export interface LineageNode {
  id: string
  label: string
  title: string
  snippet?: string
  type: string
  status: string
  imp: number
  created_at: string
  is_latest?: number
  space_id?: string
  kind: 'memory' | 'crystal'
}

export interface LineageEdge {
  source: string
  target: string
  rel: string
}

export interface LineageCluster {
  id: string
  title: string
  kind: 'evolves' | 'semantic' | 'mixed' | 'crystal'
  latest_at: string
  has_focus: boolean
  total_nodes: number
  total_edges: number
  truncated: boolean
  rel_counts: Record<string, number>
  nodes: LineageNode[]
  edges: LineageEdge[]
}

export interface LineageV2Response {
  ok: boolean
  mode: string
  summary: {
    total_clusters: number
    returned_clusters: number
    total_nodes: number
    total_edges: number
    rel_counts: Record<string, number>
  }
  clusters: LineageCluster[]
}

export const DAG_NODE_W = 228
export const DAG_NODE_H = 76
const DAG_COL_GAP = 84
const DAG_ROW_GAP = 24
const DAG_PAD_X = 44
const DAG_PAD_Y = 38

export interface PositionedNode {
  node: LineageNode
  col: number
  row: number
  x: number
  y: number
  cx: number
  cy: number
}

export interface LayeredDagLayout {
  positions: Map<string, PositionedNode>
  canvasW: number
  canvasH: number
  backEdges: Set<string>
}

export const REL_META: Record<string, { labelKey: MessageKey; tipKey: MessageKey; color: string; lightColor: string }> = {
  evolves: { labelKey: 'lineage.rel.evolves.label', tipKey: 'lineage.rel.evolves.tip', color: '#38bdf8', lightColor: '#0284c7' },
  enriches: { labelKey: 'lineage.rel.enriches.label', tipKey: 'lineage.rel.enriches.tip', color: '#34d399', lightColor: '#059669' },
  confirms: { labelKey: 'lineage.rel.confirms.label', tipKey: 'lineage.rel.confirms.tip', color: '#60a5fa', lightColor: '#2563eb' },
  supports: { labelKey: 'lineage.rel.supports.label', tipKey: 'lineage.rel.supports.tip', color: '#818cf8', lightColor: '#4f46e5' },
  challenges: { labelKey: 'lineage.rel.challenges.label', tipKey: 'lineage.rel.challenges.tip', color: '#f87171', lightColor: '#dc2626' },
  depends_on: { labelKey: 'lineage.rel.depends_on.label', tipKey: 'lineage.rel.depends_on.tip', color: '#f59e0b', lightColor: '#d97706' },
  same_topic: { labelKey: 'lineage.rel.same_topic.label', tipKey: 'lineage.rel.same_topic.tip', color: '#94a3b8', lightColor: '#475569' },
  synthesized_from: { labelKey: 'lineage.rel.synthesized_from.label', tipKey: 'lineage.rel.synthesized_from.tip', color: '#a78bfa', lightColor: '#7c3aed' },
  generalizes: { labelKey: 'lineage.rel.generalizes.label', tipKey: 'lineage.rel.generalizes.tip', color: '#2dd4bf', lightColor: '#0d9488' },
  example_of: { labelKey: 'lineage.rel.example_of.label', tipKey: 'lineage.rel.example_of.tip', color: '#fb7185', lightColor: '#e11d48' },
  crystal: { labelKey: 'lineage.rel.crystal.label', tipKey: 'lineage.rel.crystal.tip', color: '#c084fc', lightColor: '#9333ea' },
}

const edgeKey = (e: LineageEdge) => `${e.source}->${e.target}:${e.rel}`

/**
 * 计算确定性、数学上零重叠的有向分层布局（老版本在左，新版本在右）。
 * 对环边自动破环并用弧线标示，保证单调 DAG 排布永不死循环或卡片互相压盖。
 */
export function computeLayeredDagLayout(nodes: LineageNode[], edges: LineageEdge[]): LayeredDagLayout {
  const sorted = [...nodes].sort((a, b) =>
    (a.created_at || '').localeCompare(b.created_at || '') || a.id.localeCompare(b.id),
  )
  const nodeIds = new Set(sorted.map(n => n.id))
  const validEdges = edges.filter(e => e.source !== e.target && nodeIds.has(e.source) && nodeIds.has(e.target))

  // 1) DFS 破环：保持旧→新正向，剔除形成强连通回环的边
  const outMap = new Map<string, LineageEdge[]>()
  for (const e of validEdges) {
    const arr = outMap.get(e.source) ?? []
    arr.push(e)
    outMap.set(e.source, arr)
  }
  const state = new Map<string, 0 | 1 | 2>() // 0=unvisited, 1=visiting, 2=done
  const backEdges = new Set<string>()
  const dfs = (u: string) => {
    state.set(u, 1)
    for (const e of outMap.get(u) ?? []) {
      const st = state.get(e.target) ?? 0
      if (st === 1) {
        backEdges.add(edgeKey(e))
      } else if (st === 0) {
        dfs(e.target)
      }
    }
    state.set(u, 2)
  }
  for (const n of sorted) {
    if ((state.get(n.id) ?? 0) === 0) dfs(n.id)
  }

  // 2) DAG 最长路径分配列号 col（确保每条非回环边的 source 严格位于 target 左侧）
  const dagOut = new Map<string, string[]>()
  const dagIn = new Map<string, string[]>()
  const indeg = new Map<string, number>()
  for (const n of sorted) {
    dagOut.set(n.id, [])
    dagIn.set(n.id, [])
    indeg.set(n.id, 0)
  }
  for (const e of validEdges) {
    if (backEdges.has(edgeKey(e))) continue
    const outs = dagOut.get(e.source)!
    if (!outs.includes(e.target)) {
      outs.push(e.target)
      dagIn.get(e.target)!.push(e.source)
      indeg.set(e.target, (indeg.get(e.target) ?? 0) + 1)
    }
  }

  const colOf = new Map<string, number>()
  const ready: string[] = sorted.filter(n => (indeg.get(n.id) ?? 0) === 0).map(n => n.id)
  while (ready.length) {
    const u = ready.shift()!
    const uCol = colOf.get(u) ?? 0
    for (const v of dagOut.get(u) ?? []) {
      colOf.set(v, Math.max(colOf.get(v) ?? 0, uCol + 1))
      const next = (indeg.get(v) ?? 1) - 1
      indeg.set(v, next)
      if (next === 0) ready.push(v)
    }
  }

  let maxCol = 0
  for (const n of sorted) {
    const c = colOf.get(n.id) ?? 0
    colOf.set(n.id, c)
    if (c > maxCol) maxCol = c
  }

  // 3) 按列分桶 + 前驱重心启发排序减少交叉
  const cols: LineageNode[][] = Array.from({ length: maxCol + 1 }, () => [])
  for (const n of sorted) {
    cols[colOf.get(n.id) ?? 0].push(n)
  }
  const rowOf = new Map<string, number>()
  for (let c = 0; c <= maxCol; c++) {
    if (c > 0) {
      cols[c].sort((a, b) => {
        const pa = dagIn.get(a.id) ?? []
        const pb = dagIn.get(b.id) ?? []
        const ba = pa.length ? pa.reduce((s, p) => s + (rowOf.get(p) ?? 0), 0) / pa.length : Number.MAX_SAFE_INTEGER
        const bb = pb.length ? pb.reduce((s, p) => s + (rowOf.get(p) ?? 0), 0) / pb.length : Number.MAX_SAFE_INTEGER
        return ba - bb || (a.created_at || '').localeCompare(b.created_at || '') || a.id.localeCompare(b.id)
      })
    }
    cols[c].forEach((n, idx) => rowOf.set(n.id, idx))
  }

  const maxRows = Math.max(1, ...cols.map(col => col.length))
  const colSpanY = (count: number) => count * DAG_NODE_H + Math.max(0, count - 1) * DAG_ROW_GAP
  const totalHeightSpan = colSpanY(maxRows)
  const positions = new Map<string, PositionedNode>()

  cols.forEach((colNodes, c) => {
    const x = DAG_PAD_X + c * (DAG_NODE_W + DAG_COL_GAP)
    const offsetY = DAG_PAD_Y + Math.max(0, (totalHeightSpan - colSpanY(colNodes.length)) / 2)
    colNodes.forEach((node, r) => {
      const y = offsetY + r * (DAG_NODE_H + DAG_ROW_GAP)
      positions.set(node.id, {
        node,
        col: c,
        row: r,
        x,
        y,
        cx: x + DAG_NODE_W / 2,
        cy: y + DAG_NODE_H / 2,
      })
    })
  })

  const canvasW = Math.max(520, DAG_PAD_X * 2 + (maxCol + 1) * DAG_NODE_W + maxCol * DAG_COL_GAP)
  const canvasH = Math.max(320, DAG_PAD_Y * 2 + totalHeightSpan)
  return { positions, canvasW, canvasH, backEdges }
}

/** 将长标题拆成最多 2 行纯净文本（适配 228px SVG 卡片，每行约 15 个汉字宽度）。 */
function wrapTwoLines(title: string): [string, string] {
  const clean = title.replace(/\s+/g, ' ').trim()
  const units = Array.from(clean)
  const takeLine = (start: number, budget: number) => {
    let w = 0
    let end = start
    while (end < units.length) {
      const ch = units[end]
      const cw = ch.charCodeAt(0) > 255 ? 2 : 1.15
      if (w + cw > budget) break
      w += cw
      end++
    }
    return end
  }
  const e1 = takeLine(0, 27)
  const l1 = units.slice(0, e1).join('')
  if (e1 >= units.length) return [l1, '']
  const e2 = takeLine(e1, 25)
  const l2 = units.slice(e1, e2).join('') + (e2 < units.length ? '…' : '')
  return [l1, l2]
}

export function Lineage({ initialFocus = '' }: { initialFocus?: string }) {
  const { t } = useI18n()
  const [mode, setMode] = useState<'all' | 'evolves' | 'semantic' | 'crystal'>('all')
  const [q, setQ] = useState('')
  const [debouncedQ, setDebouncedQ] = useState('')
  const [focusId, setFocusId] = useState(initialFocus)
  const [data, setData] = useState<LineageV2Response | null>(null)
  const [loading, setLoading] = useState(true)
  const [err, setErr] = useState('')

  const [clusterId, setClusterId] = useState<string | null>(null)
  const [selectedNodeId, setSelectedNodeId] = useState<string | null>(null)
  const [nodeGround, setNodeGround] = useState<string>('')
  const [isDark, setIsDark] = useState(() => document.documentElement.classList.contains('dark'))
  useEffect(() => {
    const obs = new MutationObserver(() => setIsDark(document.documentElement.classList.contains('dark')))
    obs.observe(document.documentElement, { attributes: true, attributeFilter: ['class'] })
    return () => obs.disconnect()
  }, [])
  const relColor = (rk: string) => (isDark ? REL_META[rk]?.color : REL_META[rk]?.lightColor) || (isDark ? '#94a3b8' : '#475569')

  const wrapRef = useRef<HTMLDivElement>(null)
  const [boxSize, setBoxSize] = useState({ w: 820, h: 480 })
  const [tx, setTx] = useState(0)
  const [ty, setTy] = useState(0)
  const [scale, setScale] = useState(1)
  const dragRef = useRef<{ active: boolean; sx: number; sy: number; stx: number; sty: number; moved: boolean }>({
    active: false, sx: 0, sy: 0, stx: 0, sty: 0, moved: false,
  })

  useEffect(() => {
    setFocusId(initialFocus)
  }, [initialFocus])

  useEffect(() => {
    const t = setTimeout(() => setDebouncedQ(q.trim()), 200)
    return () => clearTimeout(t)
  }, [q])

  useEffect(() => {
    let alive = true
    setLoading(true)
    setErr('')
    const qs = new URLSearchParams({ mode, limit: '40', max_nodes: '36' })
    if (debouncedQ) qs.set('q', debouncedQ)
    if (focusId) qs.set('focus', focusId)
    apiGet<LineageV2Response>(`/api/v2/lineage?${qs.toString()}`)
      .then(res => {
        if (!alive) return
        setData(res)
        setLoading(false)
      })
      .catch(e => {
        if (!alive) return
        setErr(String(e?.message || e))
        setLoading(false)
      })
    return () => { alive = false }
  }, [mode, debouncedQ, focusId])

  const clusters = useMemo(() => data?.clusters ?? [], [data])

  // 桌面端自动选中焦点簇或第一条簇；移动端 (<768px) 无 focusId 时停留在簇列表
  useEffect(() => {
    if (!clusters.length) {
      setClusterId(null)
      setSelectedNodeId(null)
      return
    }
    setClusterId(prev => {
      if (focusId) {
        const fc = clusters.find(c => c.has_focus || c.nodes.some(n => n.id === focusId))
        if (fc) return fc.id
      }
      if (prev && clusters.some(c => c.id === prev)) return prev
      if (typeof window !== 'undefined' && window.innerWidth < 768) return null
      return clusters[0].id
    })
  }, [clusters, focusId])

  const activeCluster = useMemo(
    () => clusters.find(c => c.id === clusterId) ?? null,
    [clusters, clusterId],
  )

  // 切换簇时清理节点选中（或高亮 focusId）
  useEffect(() => {
    if (!activeCluster) {
      setSelectedNodeId(null)
      return
    }
    if (focusId && activeCluster.nodes.some(n => n.id === focusId)) {
      setSelectedNodeId(focusId)
    } else {
      setSelectedNodeId(null)
    }
  }, [activeCluster?.id, focusId])

  const selectedNode = useMemo(
    () => activeCluster?.nodes.find(n => n.id === selectedNodeId) ?? null,
    [activeCluster, selectedNodeId],
  )

  useEffect(() => {
    setNodeGround('')
    if (!selectedNodeId || selectedNode?.kind === 'crystal') return
    let alive = true
    apiGet<{ memory?: { source_grounding?: string } }>(`/api/memory_detail?id=${encodeURIComponent(selectedNodeId)}`)
      .then(d => {
        if (alive) setNodeGround(d?.memory?.source_grounding || '')
      })
      .catch(() => {})
    return () => { alive = false }
  }, [selectedNodeId, selectedNode?.kind])

  const layout = useMemo(() => {
    if (!activeCluster) return computeLayeredDagLayout([], [])
    return computeLayeredDagLayout(activeCluster.nodes, activeCluster.edges)
  }, [activeCluster])

  // 观察右侧画布尺寸变化
  useEffect(() => {
    const el = wrapRef.current
    if (!el) return
    const update = () => {
      const r = el.getBoundingClientRect()
      if (r.width > 40 && r.height > 40) setBoxSize({ w: r.width, h: r.height })
    }
    update()
    if (typeof ResizeObserver === 'undefined') return
    const ro = new ResizeObserver(update)
    ro.observe(el)
    return () => ro.disconnect()
  }, [])

  const fitView = useCallback(() => {
    if (!activeCluster) return
    const { w, h } = boxSize
    const s = Math.min(1.08, Math.max(0.24, Math.min((w - 32) / layout.canvasW, (h - 28) / layout.canvasH)))
    setScale(s)
    setTx((w - layout.canvasW * s) / 2)
    setTy((h - layout.canvasH * s) / 2)
  }, [activeCluster, boxSize, layout.canvasW, layout.canvasH])

  useEffect(() => {
    fitView()
  }, [fitView])

  // 上下方向键切换血缘簇（弹窗打开/输入框聚焦时跳过）
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (!clusters.length) return
      if (document.querySelector('[role="dialog"]')) return
      const active = document.activeElement as HTMLElement | null
      const tag = active?.tagName
      if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT' || active?.isContentEditable) return
      if (e.key !== 'ArrowDown' && e.key !== 'ArrowUp') return
      e.preventDefault()
      const idx = clusters.findIndex(c => c.id === clusterId)
      const next = e.key === 'ArrowDown'
        ? (idx + 1) % clusters.length
        : (idx <= 0 ? clusters.length - 1 : idx - 1)
      setClusterId(clusters[next].id)
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [clusters, clusterId])

  // 选中节点的一跳连通高亮集合
  const neighborIds = useMemo(() => {
    const s = new Set<string>()
    if (!selectedNodeId || !activeCluster) return s
    s.add(selectedNodeId)
    for (const e of activeCluster.edges) {
      if (e.source === selectedNodeId) s.add(e.target)
      if (e.target === selectedNodeId) s.add(e.source)
    }
    return s
  }, [selectedNodeId, activeCluster])

  const activeRels = useMemo(() => {
    if (!activeCluster) return [] as string[]
    return Object.keys(activeCluster.rel_counts)
  }, [activeCluster])

  const zoomAtCenter = useCallback((factor: number) => {
    setScale(prev => {
      const next = Math.min(2.2, Math.max(0.35, prev * factor))
      const k = next / prev
      const cx = boxSize.w / 2
      const cy = boxSize.h / 2
      setTx(x => cx - (cx - x) * k)
      setTy(y => cy - (cy - y) * k)
      return next
    })
  }, [boxSize.w, boxSize.h])

  const zoomAtCenterRef = useRef(zoomAtCenter)
  zoomAtCenterRef.current = zoomAtCenter

  useEffect(() => {
    const el = wrapRef.current
    if (!el) return
    const onWheel = (e: WheelEvent) => {
      e.preventDefault()
      zoomAtCenterRef.current(e.deltaY < 0 ? 1.1 : 0.91)
    }
    el.addEventListener('wheel', onWheel, { passive: false })
    return () => el.removeEventListener('wheel', onWheel)
  }, [activeCluster?.id])

  return (
    <div className="flex min-h-0 flex-1 flex-col overflow-hidden bg-background">
      <SplitWorkbench
        hasSelection={!!activeCluster}
        listClassName="md:w-[300px] lg:w-[328px]"
        list={
          <>
            <div className="shrink-0 space-y-2 border-b border-border p-3 text-xs">
              <div className="flex items-center justify-between gap-2">
                <SegmentedTabs<'all' | 'evolves' | 'semantic' | 'crystal'>
                  size="xs"
                  value={mode}
                  onChange={m => { setMode(m); setFocusId('') }}
                  options={[
                    ['all', t('lineage.mode.all')],
                    ['evolves', t('lineage.mode.evolves')],
                    ['semantic', t('lineage.mode.semantic')],
                    ['crystal', t('lineage.mode.crystal')],
                  ]}
                />
              </div>
              <div className="relative">
                <Search className="pointer-events-none absolute left-2.5 top-[7px] h-3.5 w-3.5 text-subtle" />
                <Input
                  uiSize="sm"
                  className="!pl-8 !pr-6"
                  placeholder={t('lineage.searchPh')}
                  value={q}
                  onChange={e => setQ(e.target.value)}
                />
                {q && (
                  <button
                    type="button"
                    aria-label={t('common.clearSearch')}
                    onClick={() => setQ('')}
                    className="absolute right-1.5 top-1.5 rounded-[4px] p-0.5 text-subtle hover:bg-card2 hover:text-ink"
                  >
                    <X size={12} />
                  </button>
                )}
              </div>
              {data?.summary && (
                <div className="flex items-center justify-between font-mono text-[10.5px] text-subtle">
                  <span>{t('lineage.clusterCount', { n: data.summary.total_clusters })}</span>
                  <span>{t('lineage.edgeCount', { n: data.summary.total_edges })}</span>
                </div>
              )}
            </div>

            <div className="min-h-0 flex-1 overflow-y-auto">
              <States loading={loading} err={err} empty={!clusters.length} emptyText={t('lineage.empty')}>
                <div className="divide-y divide-border">
                  {clusters.map(c => {
                    const relKeys = Object.keys(c.rel_counts)
                    return (
                      <FlushRow key={c.id} selected={c.id === clusterId} onSelect={() => setClusterId(c.id)}>
                        <div className="flex items-center justify-between gap-2">
                          <span className="truncate text-[12.5px] font-medium text-ink" title={c.title}>
                            {c.title}
                          </span>
                          <span className="shrink-0 font-mono text-[10px] text-subtle">
                            {t('lineage.nodeEdgeShort', { nodes: c.total_nodes, edges: c.total_edges })}
                          </span>
                        </div>
                        <div className="mt-1 flex flex-wrap items-center gap-1.5 text-[10.5px] text-subtle">
                          {relKeys.slice(0, 3).map(rk => (
                            <span key={rk} className="inline-flex items-center gap-1 rounded-[4px] bg-card2 px-1.5 py-px font-mono text-[10px] text-ink2">
                              <i className="inline-block size-1.5 rounded-full" style={{ background: relColor(rk) }} />
                              {REL_META[rk] ? t(REL_META[rk].labelKey) : rk} {c.rel_counts[rk]}
                            </span>
                          ))}
                          {c.latest_at && (
                            <span className="ml-auto font-mono text-[10px]">{c.latest_at.slice(0, 10)}</span>
                          )}
                        </div>
                      </FlushRow>
                    )
                  })}
                </div>
              </States>
            </div>
          </>
        }
        emptyDetail={
          <div className="flex flex-1 flex-col items-center justify-center p-8 text-center text-subtle">
            <div className="max-w-sm rounded-[8px] border border-border bg-card/60 px-6 py-5">
              <p className="m-0 text-[13px] font-medium text-ink">{t('lineage.emptyDetailTitle')}</p>
              <p className="mt-1.5 text-xs text-subtle">{t('lineage.emptyDetailDesc')}</p>
            </div>
          </div>
        }
        detail={activeCluster && (
          <div className="flex min-h-0 flex-1 flex-col overflow-hidden">
            {/* 右栏顶部控制条 */}
            <div className="flex shrink-0 flex-wrap items-center justify-between gap-2 border-b border-border bg-card/35 px-3.5 py-2 text-xs">
              <div className="flex min-w-0 items-center gap-2">
                <Button variant="ghost" size="icon-sm" className="md:hidden" onClick={() => setClusterId(null)} aria-label={t('lineage.backClusters')}>
                  <ChevronLeft size={16} />
                </Button>
                <b className="truncate text-[13px] text-ink" title={activeCluster.title}>{activeCluster.title}</b>
                <span className="shrink-0 font-mono text-[11px] text-subtle">
                  {t('lineage.nodesEdges', { nodes: activeCluster.nodes.length, edges: activeCluster.edges.length })}
                </span>
                {activeCluster.truncated && (
                  <Badge variant="warning" className="font-mono">
                    {t('lineage.truncated', { shown: activeCluster.nodes.length, total: activeCluster.total_nodes })}
                  </Badge>
                )}
              </div>
              <div className="flex shrink-0 items-center gap-1">
                <Button variant="outline" size="icon-sm" onClick={() => zoomAtCenter(0.85)} title={t('lineage.zoomOut')} aria-label={t('lineage.zoomOut')}>
                  <Minus size={13} />
                </Button>
                <span className="w-11 text-center font-mono text-[11px] text-subtle">{Math.round(scale * 100)}%</span>
                <Button variant="outline" size="icon-sm" onClick={() => zoomAtCenter(1.18)} title={t('lineage.zoomIn')} aria-label={t('lineage.zoomIn')}>
                  <Plus size={13} />
                </Button>
                <Button variant="outline" size="sm" className="gap-1" onClick={fitView} title={t('lineage.fitTitle')}>
                  <Maximize2 size={12} /><span>{t('lineage.fit')}</span>
                </Button>
              </div>
            </div>

            {/* DAG 分层画布 + 右上角浮卡 */}
            <div
              ref={wrapRef}
              className="relative min-h-0 flex-1 overflow-hidden bg-[radial-gradient(circle_at_center,var(--card),var(--card2))] select-none"
              style={{ cursor: dragRef.current.active ? 'grabbing' : 'grab', touchAction: 'none' }}
              onPointerDown={e => {
                if ((e.target as HTMLElement).closest('.lineage-dag-node,.lineage-inspector-card')) return
                dragRef.current = { active: true, sx: e.clientX, sy: e.clientY, stx: tx, sty: ty, moved: false }
                ;(e.currentTarget as HTMLElement).setPointerCapture(e.pointerId)
              }}
              onPointerMove={e => {
                if (!dragRef.current.active) return
                const dx = e.clientX - dragRef.current.sx
                const dy = e.clientY - dragRef.current.sy
                if (Math.hypot(dx, dy) > 4) dragRef.current.moved = true
                setTx(dragRef.current.stx + dx)
                setTy(dragRef.current.sty + dy)
              }}
              onPointerUp={e => {
                const wasMoved = dragRef.current.moved
                dragRef.current.active = false
                if (!wasMoved && !(e.target as HTMLElement).closest('.lineage-dag-node,.lineage-inspector-card')) {
                  setSelectedNodeId(null)
                }
              }}
            >
              <svg
                width="100%"
                height="100%"
                className="block h-full w-full"
                aria-label={t('lineage.svgAria')}
              >
                <defs>
                  {Object.keys(REL_META).map(rk => (
                    <marker
                      key={rk}
                      id={`lin-arrow-${rk}`}
                      viewBox="0 0 10 10"
                      refX="9"
                      refY="5"
                      markerWidth="6"
                      markerHeight="6"
                      orient="auto"
                    >
                      <path d="M0 1L10 5L0 9z" fill={relColor(rk)} />
                    </marker>
                  ))}
                </defs>

                <g transform={`translate(${tx} ${ty}) scale(${scale})`}>
                  {activeCluster.edges.map((e, i) => {
                    const a = layout.positions.get(e.source)
                    const b = layout.positions.get(e.target)
                    if (!a || !b) return null
                    const isBack = layout.backEdges.has(edgeKey(e)) || a.col >= b.col
                    const color = relColor(e.rel)
                    const touched = !selectedNodeId || e.source === selectedNodeId || e.target === selectedNodeId
                    let d = ''
                    if (!isBack && a.col < b.col) {
                      const x1 = a.x + DAG_NODE_W
                      const y1 = a.cy
                      const x2 = b.x - 2
                      const y2 = b.cy
                      const dx = Math.max(36, (x2 - x1) * 0.5)
                      d = `M${x1},${y1} C${x1 + dx},${y1} ${x2 - dx},${y2} ${x2},${y2}`
                    } else {
                      const x1 = a.cx
                      const y1 = a.y
                      const x2 = b.cx
                      const y2 = b.y - 2
                      const lift = Math.max(46, Math.abs(a.x - b.x) * 0.25 + 42)
                      const topY = Math.min(y1, y2) - lift
                      d = `M${x1},${y1} C${x1},${topY} ${x2},${topY} ${x2},${y2}`
                    }
                    const meta = REL_META[e.rel]
                    const tip = meta ? `${t(meta.labelKey)}: ${t(meta.tipKey)}` : e.rel
                    return (
                      <path
                        key={`${e.source}-${e.target}-${e.rel}-${i}`}
                        d={d}
                        fill="none"
                        stroke={color}
                        strokeWidth={selectedNodeId && touched ? 2.4 : 1.7}
                        strokeDasharray={isBack ? '5 4' : undefined}
                        opacity={touched ? 0.9 : 0.16}
                        markerEnd={`url(#lin-arrow-${REL_META[e.rel] ? e.rel : 'same_topic'})`}
                      >
                        <title>{tip}</title>
                      </path>
                    )
                  })}

                  {activeCluster.nodes.map(node => {
                    const pos = layout.positions.get(node.id)
                    if (!pos) return null
                    const isSel = selectedNodeId === node.id
                    const isDim = !!selectedNodeId && !neighborIds.has(node.id)
                    const isSup = node.status === 'superseded'
                    const isCry = node.kind === 'crystal'
                    const [l1, l2] = wrapTwoLines(node.title || node.label || node.id)
                    const dateTxt = (node.created_at || '').slice(0, 10)
                    const badgeTxt = isCry ? t('lineage.badgeCrystal') : isSup ? t('lineage.badgeSuperseded') : t('lineage.badgeActive')
                    const badgeFill = isCry
                      ? (isDark ? 'rgba(192,132,252,0.18)' : 'rgba(147,51,234,0.12)')
                      : isSup
                        ? 'color-mix(in srgb, var(--sub) 15%, transparent)'
                        : 'var(--accent-bg)'
                    const badgeColor = isCry ? (isDark ? '#c084fc' : '#7e22ce') : isSup ? 'var(--sub)' : 'var(--accent)'

                    return (
                      <g
                        key={node.id}
                        className="lineage-dag-node cursor-pointer"
                        transform={`translate(${pos.x} ${pos.y})`}
                        opacity={isDim ? 0.25 : 1}
                        data-node-id={node.id}
                        data-x={pos.x}
                        data-y={pos.y}
                        onClick={ev => {
                          ev.stopPropagation()
                          setSelectedNodeId(prev => (prev === node.id ? null : node.id))
                        }}
                      >
                        <rect
                          width={DAG_NODE_W}
                          height={DAG_NODE_H}
                          rx={8}
                          fill="var(--card)"
                          stroke={isSel ? 'var(--accent)' : isCry ? (isDark ? '#c084fc' : '#9333ea') : isSup ? 'var(--line)' : 'var(--line-strong)'}
                          strokeWidth={isSel ? 2.2 : 1.2}
                          strokeDasharray={isSup ? '4 3' : undefined}
                        />
                        <rect x={10} y={8} width={44} height={17} rx={4} fill={badgeFill} />
                        <text x={32} y={20} textAnchor="middle" fontSize="9.5" fontWeight="600" fill={badgeColor}>
                          {badgeTxt}
                        </text>
                        <text x={60} y={20} fontSize="10" fill="var(--sub)" className="font-mono">
                          {node.type}
                        </text>
                        {dateTxt && (
                          <text x={DAG_NODE_W - 10} y={20} textAnchor="end" fontSize="9.5" fill="var(--sub)" className="font-mono">
                            {dateTxt}
                          </text>
                        )}
                        <text
                          x={10}
                          y={42}
                          fontSize="12"
                          fontWeight={isSup ? '400' : '600'}
                          fill={isSup ? 'var(--sub)' : 'var(--ink)'}
                        >
                          {l1}
                        </text>
                        {l2 && (
                          <text
                            x={10}
                            y={59}
                            fontSize="11.5"
                            fontWeight={isSup ? '400' : '500'}
                            fill={isSup ? 'var(--sub)' : 'var(--ink2)'}
                          >
                            {l2}
                          </text>
                        )}
                      </g>
                    )
                  })}
                </g>
              </svg>

              {selectedNode && (
                <div className="lineage-inspector-card absolute right-3 top-3 z-10 w-[min(340px,calc(100%-24px))] rounded-[8px] border border-border bg-card/95 p-3 text-xs shadow-lg backdrop-blur">
                  <div className="flex items-start justify-between gap-2">
                    <div className="flex min-w-0 flex-wrap items-center gap-1.5">
                      <Badge variant={selectedNode.status === 'superseded' ? 'outline' : 'secondary'} className="font-mono">
                        {selectedNode.kind === 'crystal' ? t('lineage.badgeCrystal') : selectedNode.status === 'superseded' ? t('lineage.badgeSuperseded') : t('lineage.badgeActive')}
                      </Badge>
                      <span className="font-mono text-[10.5px] text-subtle">{selectedNode.type}</span>
                      {selectedNode.created_at && (
                        <span className="font-mono text-[10.5px] text-subtle">{selectedNode.created_at.slice(0, 10)}</span>
                      )}
                    </div>
                    <Button variant="ghost" size="icon-sm" className="-mr-1 -mt-1" aria-label={t('lineage.closeNodeAria')} onClick={() => setSelectedNodeId(null)}>
                      <X size={13} />
                    </Button>
                  </div>
                  <div className="mt-1.5 text-[13px] font-semibold leading-snug text-ink">{selectedNode.title}</div>
                  {(selectedNode.snippet || nodeGround) && (
                    <p className="mt-1.5 mb-0 line-clamp-3 text-[11.5px] leading-relaxed text-ink2">
                      {nodeGround ? t('lineage.groundingPrefix', { g: nodeGround }) : ''}
                      {selectedNode.snippet}
                    </p>
                  )}
                  <div className="mt-2.5 flex items-center justify-end gap-1.5">
                    <ObjectLink
                      uri={`mem://${selectedNode.kind === 'crystal' ? 'crystal' : 'memory'}/${encodeURIComponent(selectedNode.id)}`}
                      label={t('common.openObjectDetail')}
                    />
                  </div>
                </div>
              )}
            </div>

            {/* 关系图例底栏 */}
            <div className="flex shrink-0 flex-wrap items-center gap-3 border-t border-border bg-card/45 px-3.5 py-2 text-[11px] text-subtle">
              {activeRels.map(rk => {
                const meta = REL_META[rk]
                const tipText = meta ? t(meta.tipKey) : rk
                return (
                  <span key={rk} className="inline-flex items-center gap-1.5" title={tipText}>
                    <i className="inline-block size-2 rounded-full" style={{ background: relColor(rk) }} />
                    <span>{tipText}</span>
                  </span>
                )
              })}
              <span className="ml-auto hidden sm:inline">{t('lineage.canvasHint')}</span>
            </div>
          </div>
        )}
      />
    </div>
  )
}
