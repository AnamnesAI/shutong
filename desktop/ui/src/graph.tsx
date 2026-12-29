import { useEffect, useMemo, useRef, useState } from 'react'
import Graph from 'graphology'
import forceAtlas2 from 'graphology-layout-forceatlas2'
import louvain from 'graphology-communities-louvain'
import Sigma from 'sigma'
import { apiGet, apiPost } from './api'
import { SlideOver, States, useApi, useArm } from './shared'
import { ObjectLink } from './object'
import { InlineAlert } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Badge } from '@/components/ui/badge'
import { cn } from '@/lib/utils'
import { Compass, Loader2, RotateCcw, Sparkles, Trash2, X } from 'lucide-react'
import { Sel } from './sel'
import { useI18n } from './i18n'

// 节点可选带后端 wiki topic 稳定标签（wiki_topics 投影，跨刷新稳定）
interface GNode { name: string; count: number; type?: string; topic?: string }
interface GEdge { a: string; b: string; w: number; type?: string; source?: string }
type Point = { x: number; y: number; z: number; vx: number; vy: number; vz: number }
// 社区图例 chip 数据（louvain 社区 id → 该社区节点计数）
// label=社区内节点 topic 的多数派（显示层映射，跨刷新稳定）；undefined 时
// chip 回退「社区N」——社区划分仍由前端 louvain 决定，标签不参与分组
type CommunityStat = { id: number; count: number; label?: string }
// 社区多数派标签（纯函数，便于断言）——topicCounts=某社区内各 topic 出现次数
// 计票；众数出现次数 ≥ 带 topic 节点数×50% 才采纳（防一两个离群节点带偏整社区）；
// 并列取字典序最小（跨刷新稳定）；空集/不过门槛 → undefined（chip 回退「社区N」）
export function communityLabel(topicCounts: Record<string, number>): string | undefined {
  const entries = Object.entries(topicCounts).filter(([, c]) => c > 0)
  if (!entries.length) return undefined
  const withTopic = entries.reduce((s, [, c]) => s + c, 0)
  const [top, topCount] = entries.sort((a, b) => b[1] - a[1] || (a[0] < b[0] ? -1 : 1))[0]
  return topCount * 2 >= withTopic ? top : undefined
}
const text = (v: unknown) => String(v ?? '')
// v0.3.6：Louvain 社区着色色板（Gephi modularity 风格彩虹）
const COMMUNITY_PALETTE = ['#4363d8', '#f58231', '#3cb44b', '#e6194B', '#911eb4',
  '#42d4f4', '#f032e6', '#bfef45', '#469990', '#dcbeff',
  '#9A6324', '#aaffc3', '#ffd166', '#808000', '#5aa2ff']
const COMMUNITY_PALETTE_LIGHT = ['#3b5bdb', '#d9480f', '#2b8a3e', '#c92a2a', '#862e9c',
  '#0b7285', '#a61e4d', '#5c940d', '#087f5b', '#5f3dc4',
  '#8f4f12', '#1c7ed6', '#b45309', '#525200', '#1864ab']
// v0.3.4（借旧版图例）：实体类型着色
const TYPE_COLORS: Record<string, string> = {
  SYSTEM: '#5aa2ff', MODULE: '#8b7ff0', PROJECT: '#ffd166', SERVICE: '#5aa2ff',
  PROCESS: '#7fd1ae', METHOD: '#7fd1ae', CONFIG: '#f0a35e',
  EVENT: '#e5989b', artifact: '#4fc3f7', ARTIFACT: '#4fc3f7',
  organization: '#c9a0ff', ORG: '#c9a0ff',
  concept: '#9aa5b1', CONCEPT: '#9aa5b1', content: '#9aa5b1',
  UNKNOWN: '#84918b',
}
const TYPE_COLORS_LIGHT: Record<string, string> = {
  SYSTEM: '#2563eb', MODULE: '#6d28d9', PROJECT: '#b45309', SERVICE: '#2563eb',
  PROCESS: '#047857', METHOD: '#047857', CONFIG: '#c2410c',
  EVENT: '#be123c', artifact: '#0369a1', ARTIFACT: '#0369a1',
  organization: '#7e22ce', ORG: '#7e22ce',
  concept: '#475569', CONCEPT: '#475569', content: '#475569',
  UNKNOWN: '#4b5563',
}
const typeColor = (t: unknown) => {
  const k = String(t ?? '').trim()
  if (!k) return 'var(--accent)'
  return TYPE_COLORS[k] || TYPE_COLORS[k.toUpperCase()] || 'var(--accent)'
}
/// sigma/WebGL 需要具体色值，不能吃 CSS 变量
const typeColorHex = (t: unknown, dark = true) => {
  const k = String(t ?? '').trim()
  const map = dark ? TYPE_COLORS : TYPE_COLORS_LIGHT
  if (!k) return dark ? '#45b397' : '#059669'
  return map[k] || map[k.toUpperCase()] || (dark ? '#45b397' : '#059669')
}

function useForceLayout(ids: string[], links: [string, string][], width: number, height: number, dim3 = false, enabled = true) {
  const points = useRef(new Map<string, Point>())
  const pinned = useRef(new Set<string>())
  const [snapshot, setSnapshot] = useState(new Map<string, Point>())
  const idsKey = ids.join('\u0000'), linksKey = links.map(link => link.join('\u0001')).join('\u0000')
  useEffect(() => {
    const live = new Set(ids)
    for (const id of [...points.current.keys()]) if (!live.has(id)) points.current.delete(id)
    ids.forEach((id, i) => {
      if (!points.current.has(id)) {
        const angle = i * 2.399963
        const radius = 35 + Math.sqrt(i / Math.max(1, ids.length)) * Math.min(width, height) * .34
        points.current.set(id, { x: width / 2 + Math.cos(angle) * radius, y: height / 2 + Math.sin(angle) * radius,
          z: dim3 ? (Math.random() - .5) * 160 : 0, vx: 0, vy: 0, vz: 0 })
      }
    })
    if (!enabled) { setSnapshot(new Map(points.current)); return }
    let raf = 0, tick = 0
    const reduce = matchMedia('(prefers-reduced-motion: reduce)').matches
    const step = () => {
      const list = ids.map(id => [id, points.current.get(id)!] as const)
      for (let i = 0; i < list.length; i++) for (let j = i + 1; j < list.length; j++) {
        const a = list[i][1], b = list[j][1], dx = a.x - b.x, dy = a.y - b.y, dz = a.z - b.z
        const d2 = Math.max(225, dx * dx + dy * dy + dz * dz), d = Math.sqrt(d2), force = 900 / (d2 * d)
        a.vx += dx * force; a.vy += dy * force; b.vx -= dx * force; b.vy -= dy * force
        if (dim3) { a.vz += dz * force; b.vz -= dz * force }
      }
      links.forEach(([from, to]) => {
        const a = points.current.get(from), b = points.current.get(to); if (!a || !b) return
        const dx = b.x - a.x, dy = b.y - a.y, distance = Math.max(1, Math.hypot(dx, dy)), force = (distance - 105) * .018
        a.vx += dx / distance * force; a.vy += dy / distance * force; b.vx -= dx / distance * force; b.vy -= dy / distance * force
      })
      list.forEach(([id, point]) => {
        if (pinned.current.has(id)) { point.vx = 0; point.vy = 0; return }
        point.vx += (width / 2 - point.x) * .0009; point.vy += (height / 2 - point.y) * .0009
        point.vx *= .82; point.vy *= .82
        if (dim3) { point.vz = (point.vz - point.z * .0015) * .82; point.z += point.vz }
        point.x = Math.max(26, Math.min(width - 26, point.x + point.vx)); point.y = Math.max(26, Math.min(height - 26, point.y + point.vy))
      })
      setSnapshot(new Map(points.current)); tick += 1
      if (!reduce && tick < 900) raf = requestAnimationFrame(step)
    }
    raf = requestAnimationFrame(step)
    return () => cancelAnimationFrame(raf)
  // idsKey/linksKey provide stable semantic dependencies for API arrays recreated by fetches.
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [idsKey, linksKey, width, height])
  return { points: snapshot, pin: (id: string, value: boolean) => value ? pinned.current.add(id) : pinned.current.delete(id) }
}

function useZoom(svgRef: React.RefObject<SVGSVGElement | null>) {
  const [zoom, setZoom] = useState(1)
  useEffect(() => {
    const element = svgRef.current; if (!element) return
    const wheel = (event: WheelEvent) => { event.preventDefault(); setZoom(value => Math.min(3, Math.max(.55, value * (event.deltaY < 0 ? 1.1 : .9)))) }
    element.addEventListener('wheel', wheel, { passive: false })
    return () => element.removeEventListener('wheel', wheel)
  }, [svgRef])
  return [zoom, () => setZoom(1)] as const
}

export function GraphCanvas() {
  const { t } = useI18n()
  // 尾项：3D 实验开关（localStorage 实验 flag；prefers-reduced-motion 下仅静态投影、无持续动画）
  const [exp3d, setExp3d] = useState(() => localStorage.getItem('shutong_exp_3d') === '1')
  const reduceMotion = useMemo(() => matchMedia('(prefers-reduced-motion: reduce)').matches, [])
  const toggle3d = () => {
    const next = !exp3d
    localStorage.setItem('shutong_exp_3d', next ? '1' : '0')
    setExp3d(next)
  }
  const base = useApi<{ nodes: GNode[]; edges: GEdge[] }>('/api/graph')
  // 邻域扩图/路径检索结果作为视图覆盖，不清空已有力导向坐标（不重置用户视角）
  const [override, setOverride] = useState<{ nodes: GNode[]; edges: GEdge[] } | null>(null)
  const [viewMode, setViewMode] = useState<'base' | 'nb' | 'path'>('base')
  const [nbNode, setNbNode] = useState(''), [nbDepth, setNbDepth] = useState(2), [nbAsOf, setNbAsOf] = useState('')
  const [pathFrom, setPathFrom] = useState(''), [pathTo, setPathTo] = useState('')
  const [pathInfo, setPathInfo] = useState<{ hops: number; evidence: string[] } | null>(null)
  const [pathKeys, setPathKeys] = useState<Set<string>>(new Set())
  const [graphMsg, setGraphMsg] = useState('')
  const [selected, setSelected] = useState<GNode | null>(null), [hovered, setHovered] = useState('')
  // PageRank 中心度——一次拉取 top100，节点半径按中心度放大（开方归一，上限 1.6×）
  const [prMap, setPrMap] = useState<Map<string, number>>(new Map())
  useEffect(() => {
    apiGet<{ items?: { entity: string; pagerank: number }[] }>('/api/v2/graph/centrality?limit=100')
      .then(r => setPrMap(new Map((r.items ?? []).map(i => [i.entity, i.pagerank]))))
      .catch(() => { /* centrality 不可用不阻断图谱 */ })
  }, [])
  const svgRef = useRef<SVGSVGElement>(null), W = 900, H = 590
  // v0.3.5：sigma 接管 2D 渲染；3D 实验保留 legacy SVG 投影
  const [sigZoom, setSigZoom] = useState(100), [sigReset, setSigReset] = useState(0)
  // v0.3.6：社区/类型双着色模式（社区=Louvain 彩虹，默认）
  const [colorMode, setColorMode] = useState<'community' | 'type'>(
    () => (localStorage.getItem('shutong_graph_color') as 'community' | 'type') || 'community')
  const toggleColorMode = () => {
    setColorMode(m => {
      const next = m === 'community' ? 'type' : 'community'
      localStorage.setItem('shutong_graph_color', next)
      return next
    })
    setActiveComm(null) // B5：聚焦仅社区着色模式生效，切模式即退出聚焦
  }
  // 各社区节点计数（SigmaGraph 在 louvain.assign 之后统计并经 onCommunities 上抛）——图例 chips 数据源
  const [communities, setCommunities] = useState<CommunityStat[]>([])
  // 社区聚焦——点社区 chip 聚焦该社区（其余经 reducer hidden），再点同 chip/点「全图」回全图；
  // 纯 reducer hidden + camera.animate 实现，不 setGraph、不重跑 FA2/louvain、不动布局参数
  const [activeComm, setActiveComm] = useState<number | null>(null)
  // M3-：图谱问答——冻结上下文+3 轮工具循环；选中实体即作为种子
  const [askQ, setAskQ] = useState(''), [askBusy, setAskBusy] = useState(false)
  const [askAns, setAskAns] = useState<any>(null), [askErr, setAskErr] = useState('')
  const ask = async () => {
    if (!askQ.trim() || askBusy) return
    setAskBusy(true); setAskErr(''); setAskAns(null)
    try {
      const r = await apiPost<any>('/api/v2/graph/ask', { question: askQ.trim(),
        seeds: selected ? [selected.name] : undefined })
      if (r.ok === false) setAskErr(String(r.error ?? t('graph.askFailed')))
      else setAskAns(r)
    } catch (e) { setAskErr(String(e)) }
    setAskBusy(false)
  }
  const data = override ?? base.data
  const nodes = useMemo(() => (data?.nodes ?? []).slice(0, viewMode === 'base' ? 70 : 150), [data, viewMode])
  const ids = useMemo(() => nodes.map(node => node.name), [nodes])
  const idSet = useMemo(() => new Set(ids), [ids])
  const edges = useMemo(() => (data?.edges ?? []).filter(edge => idSet.has(edge.a) && idSet.has(edge.b)).slice(0, 420), [data, idSet])
  const links = useMemo(() => edges.map(edge => [edge.a, edge.b] as [string, string]), [edges])
  const { points, pin } = useForceLayout(ids, links, W, H, exp3d, exp3d), [zoom, resetZoom] = useZoom(svgRef)
  // 3D 透视投影：fov=460，z 越大越远（缩小+上移+降透明度）；深度排序远→近绘制
  const proj = (pt: Point) => {
    if (!exp3d) return { x: pt.x, y: pt.y, f: 1, depth: 0 }
    const fov = 460, f = fov / Math.max(120, fov + pt.z)
    return { x: W / 2 + (pt.x - W / 2) * f, y: H / 2 + (pt.y - H / 2) * f - pt.z * .18 * f, f, depth: pt.z }
  }
  /// 屏幕像素 → SVG viewBox 坐标（供 3D 拖拽/平移反算共用）
  const svgPt = (clientX: number, clientY: number) => {
    const p = svgRef.current!.createSVGPoint(); p.x = clientX; p.y = clientY
    return p.matrixTransform(svgRef.current!.getScreenCTM()!.inverse())
  }
  /// 3D 节点拖拽精确逆投影——先撤平移(pan)与缩放(zoom)，再按该节点 z 撤透视
  /// （f=fov/max(120,fov+z) 与 y 前移量 z*.18*f；旧版漏透视反算，近处节点跑得比光标快）
  const unproj = (sx: number, sy: number, z: number, panX: number, panY: number) => {
    const px = (sx - W / 2 - panX) / zoom + W / 2
    const py = (sy - H / 2 - panY) / zoom + H / 2
    const fov = 460, f = fov / Math.max(120, fov + z)
    return { x: W / 2 + (px - W / 2) / f, y: H / 2 + (py - H / 2) / f + z * .18 }
  }
  // 3D 画布平移（此前空白处拖动无响应，只有节点可拖）
  const [pan, setPan] = useState({ x: 0, y: 0 })
  const [activeTool, setActiveTool] = useState<'none' | 'explore' | 'ask'>('none')
  const panRef = useRef({ x: 0, y: 0 }), gRef = useRef<SVGGElement | null>(null)
  const neighbors = new Set(edges.flatMap(edge => edge.a === hovered ? [edge.b] : edge.b === hovered ? [edge.a] : []))
  // 聚焦有效性门——communities 是当前图上抛的名单，activeComm 不在名单（视图切换/图重建后的暂态）
  // 时按 null 处理，防止聚焦到空集把整幅图 hidden 成白板；SigmaGraph 侧另有空集守卫兜底
  const validComm = activeComm !== null && communities.some(c => c.id === activeComm) ? activeComm : null
  const expand = async () => {
    const node = nbNode.trim(); if (!node) return
    setGraphMsg(t('graph.expanding'))
    try {
      const r = await apiGet<any>(`/api/v2/graph/neighborhood?node=${encodeURIComponent(node)}&depth=${nbDepth}${nbAsOf ? `&as_of=${nbAsOf}` : ''}`)
      setOverride({ nodes: r.nodes, edges: (r.edges ?? []).map((e: any) => ({ a: e.a, b: e.b, w: e.weight ?? 0, type: e.type, source: e.source })) })
      setPathKeys(new Set()); setPathInfo(null); setViewMode('nb')
      setGraphMsg((r.truncated ? t('graph.truncated') : t('graph.nbStats', { nodes: r.nodes.length, edges: r.edges.length })) + (nbAsOf ? ` · ⏱ as-of ${nbAsOf}` : ''))
    } catch (e) { setGraphMsg(String(e)) }
  }
  const findPath = async () => {
    const from = pathFrom.trim(), to = pathTo.trim(); if (!from || !to) return
    setGraphMsg(t('graph.searchingPath'))
    try {
      const r = await apiGet<any>(`/api/v2/graph/path?from=${encodeURIComponent(from)}&to=${encodeURIComponent(to)}`)
      if (!r.path) { setGraphMsg(t('graph.unreachable')); return }
      setOverride({ nodes: (r.path as string[]).map(name => ({ name, count: 0 })), edges: (r.edges ?? []).map((e: any) => ({ a: e.a, b: e.b, w: e.weight ?? 0, type: e.type, source: e.source })) })
      setPathKeys(new Set((r.edges ?? []).map((e: any) => `${e.a}|${e.b}`)))
      setPathInfo({ hops: r.hops, evidence: r.evidence ?? [] })
      setViewMode('path'); setGraphMsg(t('graph.shortestHops', { hops: r.hops }))
    } catch (e) { setGraphMsg(String(e)) }
  }
  const backToBase = () => { setOverride(null); setPathKeys(new Set()); setPathInfo(null); setViewMode('base'); setGraphMsg('') }

  return (
    <div className="flex min-h-0 flex-1 flex-col overflow-hidden bg-background">
      {/* 单层控制条 */}
      <div className="flex shrink-0 flex-wrap items-center justify-between gap-2 border-b border-border bg-card/35 px-3.5 py-2 text-xs md:px-5">
        <div className="flex min-w-0 flex-wrap items-center gap-2">
          <span className="font-mono text-[11px] text-subtle">
            {t('graph.entityEdgeCount', { nodes: nodes.length, edges: edges.length })}
          </span>
          <Badge variant="outline">
            {viewMode === 'base' ? (exp3d ? t('graph.mode3d') : t('graph.modeForce')) : viewMode === 'nb' ? t('graph.modeNb', { node: nbNode, depth: nbDepth }) : t('graph.modePath')}
          </Badge>
          {pathInfo && <Badge variant="secondary">{t('graph.shortestHops', { hops: pathInfo.hops })}</Badge>}
          {viewMode !== 'base' && (
            <Button variant="outline" size="xs" onClick={backToBase}>{t('graph.backToFull')}</Button>
          )}
        </div>
        <div className="flex flex-wrap items-center gap-1.5">
          <span className="font-mono text-[11px] text-subtle">{exp3d ? Math.round(zoom * 100) : sigZoom}%</span>
          <Button
            size="sm"
            variant={activeTool === 'explore' ? 'secondary' : 'outline'}
            className="gap-1"
            onClick={() => setActiveTool(tool => (tool === 'explore' ? 'none' : 'explore'))}
          >
            <Compass size={12.5} /><span>{t('graph.nbPathBtn')}</span>
          </Button>
          <Button
            size="sm"
            variant={activeTool === 'ask' ? 'secondary' : 'outline'}
            className="gap-1"
            onClick={() => setActiveTool(tool => (tool === 'ask' ? 'none' : 'ask'))}
          >
            <Sparkles size={12.5} /><span>{t('graph.askBtn')}</span>
          </Button>
          <Button
            variant="outline"
            size="sm"
            title={t('graph.colorTip')}
            onClick={toggleColorMode}
          >
            {colorMode === 'community' ? t('graph.colorComm') : t('graph.colorType')}
          </Button>
          <Button
            variant={exp3d ? 'secondary' : 'outline'}
            size="sm"
            title={reduceMotion ? t('graph.tip3dReduced') : t('graph.tip3d')}
            onClick={toggle3d}
          >
            {exp3d ? t('graph.on3d') : t('graph.off3d')}{reduceMotion ? t('graph.staticSuffix') : ''}
          </Button>
          <Button
            variant="outline"
            size="icon-sm"
            title={t('graph.resetView')}
            aria-label={t('graph.resetView')}
            onClick={() => exp3d ? (resetZoom(), setPan({ x: 0, y: 0 })) : setSigReset(n => n + 1)}
          >
            <RotateCcw size={13} />
          </Button>
        </div>
      </div>

      {/* 可折叠邻域/寻路工作条 */}
      {activeTool === 'explore' && (
        <div className="shrink-0 space-y-2 border-b border-border bg-side-bg/60 px-3.5 py-2 text-xs md:px-5">
          <div className="flex flex-wrap items-center gap-1.5">
            <Input uiSize="sm" value={nbNode} onChange={e => setNbNode(e.target.value)} placeholder={t('graph.nbPlaceholder')} className="w-32 sm:w-36" />
            <Sel size="sm" value={nbDepth} onChange={e => setNbDepth(+e.target.value)} ariaLabel={t('graph.depthAria')}>
              {[1, 2, 3, 4, 5].map(d => <option key={d} value={d}>{t('graph.depthOpt', { d })}</option>)}
            </Sel>
            <Input uiSize="sm" type="date" value={nbAsOf} onChange={e => setNbAsOf(e.target.value)} title={t('graph.asofTitle')} aria-label={t('graph.asofAria')} className="w-36" />
            <Button variant="outline" size="sm" onClick={expand}>{t('graph.expandBtn')}</Button>
            <span className="hidden h-4 w-px bg-border sm:inline-block" />
            <Input uiSize="sm" value={pathFrom} onChange={e => setPathFrom(e.target.value)} placeholder={t('graph.pathFromPh')} className="w-28" />
            <Input uiSize="sm" value={pathTo} onChange={e => setPathTo(e.target.value)} placeholder={t('graph.pathToPh')} className="w-28" />
            <Button size="sm" onClick={findPath}>{t('graph.findPathBtn')}</Button>
          </div>
          {graphMsg && <InlineAlert variant="info" onDismiss={() => setGraphMsg('')}>{graphMsg}</InlineAlert>}
        </div>
      )}

      {/* 可折叠问图谱工作条 */}
      {activeTool === 'ask' && (
        <div className="shrink-0 space-y-2 border-b border-border bg-side-bg/60 px-3.5 py-2 text-xs md:px-5">
          <div className="flex flex-wrap items-center gap-1.5">
            <Input
              uiSize="sm"
              value={askQ}
              onChange={e => setAskQ(e.target.value)}
              placeholder={selected ? t('graph.askSelectedPh', { name: selected.name }) : t('graph.askPh')}
              className="min-w-[200px] flex-1"
              onKeyDown={e => { if (e.key === 'Enter') ask() }}
            />
            <Button
              size="sm"
              disabled={askBusy || !askQ.trim()}
              onClick={ask}
              title={selected ? t('graph.askTitleSelected', { name: selected.name }) : t('graph.askTitleAuto')}
            >
              {askBusy ? t('graph.asking') : t('graph.askBtn')}
            </Button>
          </div>
          {askErr && <InlineAlert variant="error" onDismiss={() => setAskErr('')}>{askErr}</InlineAlert>}
          {askAns && (
            <div className="rounded-[6px] border border-border bg-card p-3">
              <div className="flex items-start justify-between gap-2">
                <div className="min-w-0 flex-1 text-[13px] leading-relaxed text-ink [overflow-wrap:anywhere]">{text(askAns.answer)}</div>
                <Button size="icon-sm" variant="ghost" aria-label={t('graph.closeAnsAria')} onClick={() => setAskAns(null)}>
                  <X size={13} />
                </Button>
              </div>
              <div className="mt-2 flex flex-wrap items-center gap-1.5">
                <span className="font-mono text-[10.5px] text-subtle">
                  {t('graph.askMeta', { seeds: (askAns.seeds as string[])?.join(' · ') ?? '', rounds: text(askAns.rounds), fp: text(askAns.fingerprint).slice(0, 8) })}
                </span>
                {(askAns.steps as any[])?.flatMap(s => s.calls as any[]).map((c, i) => (
                  <Badge key={i} variant="secondary" title={text(c.summary)}>
                    {t('graph.stepCall', { n: i + 1, tool: text(c.tool), arg: text((c.args as any)?.name || (c.args as any)?.query || '') })}
                  </Badge>
                ))}
              </div>
            </div>
          )}
        </div>
      )}

      {/* 主画布区：撑满剩余高度 */}
      <div className="relative min-h-[360px] flex-1 overflow-hidden">
        <States
          loading={base.loading && !override}
          err={!override ? base.err : ''}
          empty={!nodes.length}
          emptyText={viewMode === 'base' ? t('graph.empty') : t('graph.emptyFiltered')}
        >
          {exp3d ? (
            <svg
              ref={svgRef}
              className="graph-stage h-full w-full max-h-none rounded-none border-0 shadow-none"
              viewBox={`0 0 ${W} ${H}`}
              aria-label={t('graph.aria3d')}
              style={{ cursor: 'grab' }}
              onPointerDown={e => {
                e.preventDefault()
                if ((e.target as Element).closest?.('.graph-node')) return
                const svg = svgRef.current, g = gRef.current; if (!svg || !g) return
                const start = svgPt(e.clientX, e.clientY), basePos = { ...pan }
                svg.setPointerCapture(e.pointerId); svg.style.cursor = 'grabbing'
                const apply = (x: number, y: number) =>
                  g.setAttribute('transform', `translate(${W / 2 + x} ${H / 2 + y}) scale(${zoom}) translate(${-W / 2} ${-H / 2})`)
                const move = (ev: PointerEvent) => {
                  const now = svgPt(ev.clientX, ev.clientY)
                  const x = basePos.x + (now.x - start.x), y = basePos.y + (now.y - start.y)
                  apply(x, y); panRef.current = { x, y }
                }
                const up = () => {
                  svg.style.cursor = 'grab'; setPan(panRef.current)
                  svg.removeEventListener('pointermove', move); svg.removeEventListener('pointerup', up)
                }
                svg.addEventListener('pointermove', move); svg.addEventListener('pointerup', up)
              }}
            >
              <g ref={gRef} transform={`translate(${W / 2 + pan.x} ${H / 2 + pan.y}) scale(${zoom}) translate(${-W / 2} ${-H / 2})`}>
                {edges.map((edge, i) => {
                  const pa = points.get(edge.a), pb = points.get(edge.b); if (!pa || !pb) return null
                  const a = proj(pa), b = proj(pb)
                  const active = Boolean(hovered && (hovered === edge.a || hovered === edge.b))
                  const onPath = pathKeys.has(`${edge.a}|${edge.b}`) || pathKeys.has(`${edge.b}|${edge.a}`)
                  const depthOp = exp3d ? Math.max(.25, 1 - (pa.z + pb.z) / 400) : 1
                  return <line className={onPath ? 'edge path' : active ? 'edge active' : 'edge'} key={`${edge.a}-${edge.b}-${i}`} x1={a.x} y1={a.y} x2={b.x} y2={b.y} opacity={depthOp} style={{ '--delay': `${-(i % 12) * .18}s` } as React.CSSProperties} />
                })}
                {[...nodes].sort((a, b) => (points.get(b.name)?.z ?? 0) - (points.get(a.name)?.z ?? 0)).map(node => {
                  const point = points.get(node.name); if (!point) return null
                  const pr = proj(point)
                  const active = hovered === node.name || neighbors.has(node.name) || selected?.name === node.name
                  const radius = (6 + Math.min(12, Math.sqrt(Math.max(1, node.count)))) * (1 + Math.min(0.6, Math.sqrt(prMap.get(node.name) ?? 0) * 16)) * pr.f
                  const depthOp = exp3d ? Math.max(.35, 1 - point.z / 300) : 1
                  return (
                    <g
                      key={node.name}
                      className={`graph-node ${active ? 'active' : ''}`}
                      transform={`translate(${pr.x} ${pr.y})`}
                      opacity={depthOp}
                      onPointerEnter={() => setHovered(node.name)}
                      onPointerLeave={() => setHovered('')}
                      onPointerDown={event => {
                        const element = event.currentTarget; event.preventDefault(); pin(node.name, true); element.setPointerCapture(event.pointerId)
                        const move = (e: PointerEvent) => { const local = svgPt(e.clientX, e.clientY); const p = unproj(local.x, local.y, point.z, panRef.current.x, panRef.current.y); point.x = p.x; point.y = p.y; element.setAttribute('transform', `translate(${proj(point).x} ${proj(point).y})`) }
                        const up = () => { pin(node.name, false); element.removeEventListener('pointermove', move); element.removeEventListener('pointerup', up) }
                        element.addEventListener('pointermove', move); element.addEventListener('pointerup', up)
                      }}
                      onClick={() => setSelected(node)}
                    >
                      <circle className="node-halo" r={radius + 8} />
                      <circle className="node-core" r={radius} style={{ fill: typeColor(node.type) }} />
                      <text y={radius + 16} textAnchor="middle">{node.name.length > 14 ? node.name.slice(0, 14) + '…' : node.name}</text>
                    </g>
                  )
                })}
              </g>
            </svg>
          ) : (
            <SigmaGraph
              nodes={nodes}
              edges={edges}
              prMap={prMap}
              pathKeys={pathKeys}
              onSelect={setSelected}
              onZoom={setSigZoom}
              resetSig={sigReset}
              hover={hovered}
              colorMode={colorMode}
              onHover={setHovered}
              onCommunities={setCommunities}
              activeComm={validComm}
            />
          )}
        </States>
      </div>

      {/* 社区/类型图例底条 */}
      <div className="flex shrink-0 flex-wrap items-center gap-1.5 border-t border-border bg-card/45 px-3.5 py-1.5 text-[11px] text-subtle md:px-5">
        {colorMode === 'community'
          ? (communities.length
            ? <>
                {communities.slice(0, 15).map(c => {
                  const shown = c.label ? (c.label.length > 10 ? c.label.slice(0, 10) + '…' : c.label) : t('graph.commLabel', { n: c.id + 1 })
                  const isFocus = validComm === c.id
                  return (
                    <button
                      key={c.id}
                      type="button"
                      onClick={() => setActiveComm(id => id === c.id ? null : c.id)}
                      title={t('graph.commTitle', {
                        name: c.label ?? t('graph.commLabel', { n: c.id + 1 }),
                        count: c.count,
                        suffix: isFocus ? t('graph.commFocused') : t('graph.commClickTip'),
                      })}
                      className={cn(
                        'inline-flex cursor-pointer items-center gap-1.5 rounded-[4px] px-1.5 py-0.5 transition-colors',
                        isFocus ? 'bg-accent font-medium text-primary' : 'hover:bg-card2/60 hover:text-ink2',
                      )}
                    >
                      <i className="inline-block size-2 rounded-full" style={{ background: COMMUNITY_PALETTE[c.id % COMMUNITY_PALETTE.length] }} />
                      <span>{shown} · {c.count}</span>
                    </button>
                  )
                })}
                {communities.length > 15 && (
                  <span title={t('graph.commMoreTitle', { n: communities.length - 15, nodes: communities.slice(15).reduce((s, x) => s + x.count, 0) })}>
                    {t('graph.commMoreLabel', { n: communities.length - 15 })}
                  </span>
                )}
                {validComm !== null && (
                  <button
                    type="button"
                    onClick={() => setActiveComm(null)}
                    title={t('graph.fullGraphTitle')}
                    className="inline-flex cursor-pointer items-center rounded-[4px] bg-accent px-1.5 py-0.5 font-medium text-primary"
                  >
                    {t('graph.fullGraph')}
                  </button>
                )}
              </>
            : <span className="inline-flex items-center gap-1.5"><i className="inline-block size-2 rounded-full" style={{ background: 'conic-gradient(#4363d8,#f58231,#3cb44b,#e6194B,#911eb4,#42d4f4)' }} />{t('graph.louvainLegend')}</span>)
          : Object.entries(nodes.reduce<Record<string, number>>((acc, n) => {
              const tp = String(n.type ?? '').toUpperCase() || t('graph.typeOther')
              acc[tp] = (acc[tp] ?? 0) + 1
              return acc
            }, {})).sort((a, b) => b[1] - a[1]).slice(0, 6).map(([tp, c]) => (
              <span key={tp} className="inline-flex items-center gap-1.5">
                <i className="inline-block size-2 rounded-full" style={{ background: typeColor(tp) }} />
                <span>{tp || t('graph.typeOther')} · {c}</span>
              </span>
            ))}
      </div>

      {selected && <EntityFacts entity={selected.name} onClose={() => setSelected(null)} />}
    </div>
  )
}

/// v0.3.5：sigma(graphology+FA2 布局) WebGL 渲染引擎——与既有技术栈一致；手写 SVG 版仅保留给 3D 实验
function SigmaGraph({ nodes, edges, prMap, pathKeys, onSelect, onZoom, resetSig, hover, colorMode, onHover, onCommunities, activeComm }:
  { nodes: GNode[]; edges: GEdge[]; prMap: Map<string, number>; pathKeys: Set<string>
    onSelect: (n: GNode | null) => void; onZoom: (pct: number) => void; resetSig: number
    hover: string; colorMode: 'community' | 'type'
    onHover: (node: string) => void
    onCommunities?: (list: CommunityStat[]) => void
    activeComm: number | null }) {
  const { t } = useI18n()
  const boxRef = useRef<HTMLDivElement>(null)
  const sigRef = useRef<Sigma | null>(null)
  const [isDark, setIsDark] = useState(() => document.documentElement.classList.contains('dark'))
  useEffect(() => {
    const obs = new MutationObserver(() => setIsDark(document.documentElement.classList.contains('dark')))
    obs.observe(document.documentElement, { attributes: true, attributeFilter: ['class'] })
    return () => obs.disconnect()
  }, [])
  const darkRef = useRef(isDark)
  darkRef.current = isDark
  const graph = useMemo(() => {
    const g = new Graph({ type: 'undirected' })
    nodes.forEach((n, i) => {
      const angle = i * 2.399963
      const r = 30 + Math.sqrt(i / Math.max(1, nodes.length)) * 42
      const size = (3.5 + Math.min(8, Math.sqrt(Math.max(1, n.count))))
      g.addNode(n.name, {
        label: n.name.length > 18 ? n.name.slice(0, 18) + '…' : n.name,
        size, color: typeColorHex(n.type), ntype: n.type ?? '',
        topic: n.topic ?? '', // B6：稳定标签随节点入图属性，供社区多数派计票（不参与布局/着色）
        x: Math.cos(angle) * r, y: Math.sin(angle) * r,
      })
    })
    edges.forEach(e => {
      if (g.hasNode(e.a) && g.hasNode(e.b) && !g.hasEdge(e.a, e.b))
        g.addEdge(e.a, e.b, { size: Math.max(.6, Math.log2(Math.max(2, e.w))) })
    })
    try {
      forceAtlas2.assign(g, { iterations: 320, settings: {
        gravity: 4, scalingRatio: 12, slowDown: 8,
        strongGravityMode: true,
        barnesHutOptimize: nodes.length > 300,
      } })
    } catch { /* 布局失败保留螺旋初值 */ }
    try { louvain.assign(g) } catch { /* 孤立图不阻断 */ }
    return g
    // nodes/edges 来自父级 useMemo，语义稳定
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [nodes, edges])

  // 社区计数上抛——louvain.assign 已在 graph useMemo 内给节点写入 community 属性，
  // 此处按属性聚合各社区节点数并按规模降序，经 onCommunities 交父级图例 chips 展示；
  // 卸载/数据集重建时先清空（切 3D 分支时图例回退静态文案）
  // 逐社区 topic 计票（后端稳定标签，建图时随节点写入；空串=无标签不计入），
  // 多数派经 communityLabel 纯函数裁决（≥50% 门槛），社区划分本身仍由 louvain 决定
  useEffect(() => {
    if (!onCommunities) return
    const counts = new Map<number, number>()
    const topicTally = new Map<number, Record<string, number>>()
    graph.forEachNode((node: string) => {
      const id = Number(graph.getNodeAttribute(node, 'community')) || 0
      counts.set(id, (counts.get(id) ?? 0) + 1)
      const t = graph.getNodeAttribute(node, 'topic') as string | undefined
      if (t) {
        const tally = topicTally.get(id) ?? {}
        tally[t] = (tally[t] ?? 0) + 1
        topicTally.set(id, tally)
      }
    })
    onCommunities([...counts].map(([id, count]) => ({
      id, count, label: communityLabel(topicTally.get(id) ?? {}),
    })).sort((a, b) => b.count - a.count))
    return () => onCommunities([])
    // graph 语义稳定（useMemo），onCommunities 为父级 setState 引用稳定
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [graph])

  // PageRank 中心度异步到达后更新节点尺寸（不重排布局）
  useEffect(() => {
    if (!prMap.size) return
    nodes.forEach(n => {
      const size = (3.5 + Math.min(8, Math.sqrt(Math.max(1, n.count)))) * (1 + Math.min(0.5, Math.sqrt(prMap.get(n.name) ?? 0) * 14))
      if (graph.hasNode(n.name)) graph.setNodeAttribute(n.name, 'size', size)
    })
  }, [prMap, graph, nodes])

  // 实例化（数据集变化重建）
  useEffect(() => {
    const box = boxRef.current; if (!box) return
    const dark = document.documentElement.classList.contains('dark')
    const sig = new Sigma(graph, box, {
      allowInvalidContainer: true,
      labelSize: 11, labelWeight: '600' as const, labelRenderedSizeThreshold: 9,
      minCameraRatio: 0.03, maxCameraRatio: 10,
      labelColor: { color: dark ? '#cfd8d3' : '#3c4a44' },
      defaultEdgeColor: dark ? '#8aa0a055' : '#7a8a8438',
      defaultEdgeType: 'line',
      // 关掉默认鼠标惯性（inertiaRatio=3 会把松手前最后一帧位移再放大 3 倍滑行
      // 200ms）——图总是滑过光标停下，「拖动和图谱移动不一致」的根因；置 0 = 抓住即所得。
      inertiaDuration: 0, inertiaRatio: 0,
    })
    sig.on('clickNode', ({ node }) => {
      const n = nodes.find(x => x.name === node)
      if (n) onSelect(n)
    })
    sig.on('clickStage', () => { onSelect(null); onHover('') })
    // 节点拖拽（sigma 官方配方）——节点上按下=抓节点跟随光标（moveBody 反算图坐标
    // + preventSigmaDefault 抑制画布平移）；空白处按下=平移画布。此前节点上拖动会误触发
    // 整图平移（节点不动图跑），即「鼠标拖动和图谱移动不一致」的另一半根因。
    let dragNode: string | null = null
    // 2D hover 接线——此前 enterNode/leaveNode 只改 cursor 不回写 hovered，
    // nodeReducer 的悬停高亮/邻域聚焦/其余变暗在 2D 下是死路径（hovered 只有 3D SVG 分支会 set）；
    // 经 onHover 回写父级 state → hover prop → hoverRef → reducer 生效。
    // 拖拽期间（downNode→upNode）跳过更新，避免拖节点扫过其他节点时高亮闪烁、干扰拖拽视觉
    sig.on('enterNode', ({ node }) => {
      if (dragNode) return
      box.style.cursor = 'grab'
      onHover(node)
    })
    sig.on('leaveNode', () => {
      if (dragNode) return
      box.style.cursor = ''
      onHover('')
    })
    sig.on('downNode', ({ node, preventSigmaDefault }) => {
      dragNode = node; box.style.cursor = 'grabbing'; preventSigmaDefault()
    })
    sig.on('moveBody', ({ event, preventSigmaDefault }) => {
      if (!dragNode) return
      preventSigmaDefault()
      const pos = sig.viewportToGraph({ x: event.x, y: event.y })
      graph.setNodeAttribute(dragNode, 'x', pos.x)
      graph.setNodeAttribute(dragNode, 'y', pos.y)
      sig.refresh({ skipIndexation: true })
    })
    const endDrag = () => {
      if (dragNode) { dragNode = null; box.style.cursor = 'grab'; sig.refresh() }
    }
    sig.on('upNode', endDrag)
    sig.on('upStage', endDrag)
    sigRef.current = sig
    const ro = typeof ResizeObserver !== 'undefined' ? new ResizeObserver(() => {
      if (box.clientWidth > 0 && box.clientHeight > 0) sig.refresh()
    }) : null
    ro?.observe(box)
    const camera = sig.getCamera()
    const onCam = () => onZoom(Math.round(100 / camera.ratio))
    camera.on('updated', onCam)
    return () => { ro?.disconnect(); sig.kill(); sigRef.current = null }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [graph])

  // 悬停/路径/主题高亮：经 ref 注入 reducer + refresh（避免重建实例）
  const hoverRef = useRef(hover), pathRef = useRef(pathKeys), modeRef = useRef(colorMode)
  hoverRef.current = hover; pathRef.current = pathKeys; modeRef.current = colorMode
  const commRef = useRef<number | null>(activeComm), prevCommRef = useRef<number | null>(null)
  commRef.current = activeComm
  useEffect(() => { sigRef.current?.refresh() }, [colorMode])
  useEffect(() => {
    const sig = sigRef.current; if (!sig) return
    sig.setSetting('labelColor', { color: isDark ? '#cfd8d3' : '#1f2328' })
    sig.setSetting('defaultEdgeColor', isDark ? '#8aa0a055' : '#656d763d')
    sig.setSetting('nodeReducer', (node, data) => {
      const dark = darkRef.current
      const pal = dark ? COMMUNITY_PALETTE : COMMUNITY_PALETTE_LIGHT
      const d = {
        ...data,
        color: modeRef.current === 'community'
          ? pal[(Number(data.community) || 0) % pal.length]
          : typeColorHex(data.ntype, dark),
      }
      const ac = commRef.current
      if (ac !== null && modeRef.current === 'community' && (Number(data.community) || 0) !== ac)
        return { ...d, hidden: true, label: undefined }
      const h = hoverRef.current
      if (!h) return d
      if (h === node) return { ...d, zIndex: 2 }
      return graph.areNeighbors(node, h) ? { ...d, zIndex: 1 }
        : { ...d, color: d.color + '30', label: undefined, zIndex: 0 }
    })
    sig.setSetting('edgeReducer', (edge, data) => {
      const [a, b] = graph.extremities(edge)
      const ac = commRef.current
      if (ac !== null && modeRef.current === 'community') {
        const ca = Number(graph.getNodeAttribute(a, 'community')) || 0
        const cb = Number(graph.getNodeAttribute(b, 'community')) || 0
        if (ca !== ac || cb !== ac) return { ...data, hidden: true }
      }
      const dark = darkRef.current
      const hlColor = dark ? '#45b397' : '#059669'
      data = { ...data, color: dark ? '#8aa0a045' : '#656d7638', size: Math.max(.5, (data.size ?? 1) * .7) }
      const pk = pathRef.current
      if (pk.size && (pk.has(`${a}|${b}`) || pk.has(`${b}|${a}`)))
        return { ...data, color: hlColor, size: 2.2, zIndex: 1 }
      const h = hoverRef.current
      if (h && (a === h || b === h)) return { ...data, color: hlColor, zIndex: 1 }
      return data
    })
    sig.refresh()
  }, [hover, pathKeys, graph, isDark])

  // 复位视图
  useEffect(() => {
    if (resetSig > 0) sigRef.current?.getCamera().animate({ x: .5, y: .5, ratio: 1, angle: 0 }, { duration: 320 })
  }, [resetSig])

  // 社区聚焦镜头——activeComm 变化即对当前图重算该社区包围盒并 camera.animate 飞过去
  // （切换分组 A→B = 直接重算 B 的包围盒飞过去）；activeComm→null 用复位视图同款动画回全图。
  // 归一化换算复刻 sigma normalizationFunction（本页从不 setCustomBBox，基线=全图节点 x/y min/max；
  // getNodeDisplayData 3.0.3 返回节点缓存属性=图坐标）；ratio 反解自 matrixFromCamera 的可见半宽/半高
  // 公式并留 30% 边距，下限防单节点社区贴脸特写，再 clamp 到相机 minRatio/maxRatio（animate 不自动钳制）；
  // 空集（当前子图无该社区）跳过镜头动画、不报错，画面保持不动
  useEffect(() => {
    const sig = sigRef.current
    const prev = prevCommRef.current
    prevCommRef.current = activeComm
    if (!sig) return
    sig.refresh() // commRef 已更新，统一触发一次重渲（有动画时后续帧会再渲，无害）
    if (activeComm === null) {
      if (prev !== null) sig.getCamera().animate({ x: .5, y: .5, ratio: 1, angle: 0 }, { duration: 320 })
      return
    }
    let eMinX = Infinity, eMaxX = -Infinity, eMinY = Infinity, eMaxY = -Infinity
    graph.forEachNode((node: string) => {
      const d = sig.getNodeDisplayData(node)
      if (!d) return
      if (d.x < eMinX) eMinX = d.x
      if (d.x > eMaxX) eMaxX = d.x
      if (d.y < eMinY) eMinY = d.y
      if (d.y > eMaxY) eMaxY = d.y
    })
    if (!isFinite(eMinX)) return
    const nRatio = Math.max(eMaxX - eMinX, eMaxY - eMinY) || 1
    const nDX = (eMinX + eMaxX) / 2, nDY = (eMinY + eMaxY) / 2
    let minX = Infinity, maxX = -Infinity, minY = Infinity, maxY = -Infinity, count = 0
    graph.forEachNode((node: string) => {
      if ((Number(graph.getNodeAttribute(node, 'community')) || 0) !== activeComm) return
      const d = sig.getNodeDisplayData(node)
      if (!d) return
      count += 1
      if (d.x < minX) minX = d.x
      if (d.x > maxX) maxX = d.x
      if (d.y < minY) minY = d.y
      if (d.y > maxY) maxY = d.y
    })
    if (!count) return // 空集守卫
    // 图坐标 → sigma 归一化坐标（0.5 + (v - d) / ratio 同款）
    const cx = 0.5 + ((minX + maxX) / 2 - nDX) / nRatio
    const cy = 0.5 + ((minY + maxY) / 2 - nDY) / nRatio
    const hx = (maxX - minX) / 2 / nRatio, hy = (maxY - minY) / 2 / nRatio
    // ratio 估算：matrixFromCamera 下可见半宽/半高（归一化单位）= r·w/(2·s·cr)、r·h/(2·s·cr)，
    // 反解 r 取大者再留 30% 边距；cr 复刻 getCorrectionRatio（stage 宽高比 vs 全图宽高比）
    const { width, height } = sig.getDimensions()
    const s = Math.min(width, height)
    const vr = height / width, gr = (eMaxY - eMinY) / (eMaxX - eMinX || 1)
    const cr = (vr < 1 && gr > 1) || (vr > 1 && gr < 1)
      ? 1 : Math.min(Math.max(gr, 1 / gr), Math.max(1 / vr, vr))
    let ratio = Math.max(hx * 2 * s * cr / width, hy * 2 * s * cr / height) * 1.3
    ratio = Math.max(ratio, 0.15) // 包围盒过小（单节点社区）时防贴脸特写
    const minRatio = sig.getSetting('minCameraRatio'), maxRatio = sig.getSetting('maxCameraRatio')
    if (typeof minRatio === 'number') ratio = Math.max(ratio, minRatio)
    if (typeof maxRatio === 'number') ratio = Math.min(ratio, maxRatio)
    sig.getCamera().animate({ x: cx, y: cy, ratio }, { duration: 360 })
  }, [activeComm, graph])

  return <div ref={boxRef} aria-label={t('graph.aria2d')} className="relative h-full min-h-[360px] w-full bg-background" />
}

// 实体事实边面板（kg_relations；失效边划线置灰，两段式失效确认）
type FactEdge = { a: string; b: string; type: string; source: string; invalid_at: string; desc: string; valid_from?: string; invalidated_by?: string }
// 尾项：AI 解读回放（Agent 执行器跑 kg_neighbors 归纳，run 归因+轨迹可回放）
type InterpState = { runId: string; status: string; finish: string; steps: number; tokens: number; calls: { step?: number; tool?: string; finish?: string; result_head?: string; invalid?: string }[] }
function EntityFacts({ entity, onClose }: { entity: string; onClose: () => void }) {
  const { t } = useI18n()
  const entityUri = `mem://entity/${encodeURIComponent(entity)}`
  const [asOf, setAsOf] = useState('')
  const edgesUrl = asOf.trim()
    ? `/api/kg/edges?entity=${encodeURIComponent(entity)}&as_of=${encodeURIComponent(asOf.trim())}`
    : `/api/kg/edges?entity=${encodeURIComponent(entity)}`
  const { data, err, loading, reload } = useApi<FactEdge[]>(edgesUrl)
  const [arm, armIt, disarm] = useArm()
  const [msg, setMsg] = useState(''), [bad, setBad] = useState(false)
  const [delPrev, setDelPrev] = useState<{ cooccur: number; kg: number } | null>(null), [delMsg, setDelMsg] = useState(''), [delBad, setDelBad] = useState(false)
  const [interp, setInterp] = useState<InterpState | null>(null), [interpBusy, setInterpBusy] = useState(false)
  const pollRef = useRef(0)
  useEffect(() => () => window.clearInterval(pollRef.current), [])
  const interpret = async () => {
    setInterpBusy(true); setMsg(''); setBad(false); setInterp(null)
    try {
      const r = await apiPost<{ run_id: string }>('/api/v2/graph/interpret', { entity })
      pollRef.current = window.setInterval(async () => {
        try {
          const s = await apiGet<InterpState & { run_id: string; stop_reason: string }>(`/api/v2/graph/interpret/${encodeURIComponent(r.run_id)}`)
          setInterp({ runId: r.run_id, status: s.status, finish: s.finish ?? '', steps: Number(s.steps), tokens: Number(s.tokens), calls: (s.calls as InterpState['calls']) ?? [] })
          if (s.status !== 'queued' && s.status !== 'running') { window.clearInterval(pollRef.current); setInterpBusy(false) }
        } catch (e) { window.clearInterval(pollRef.current); setInterpBusy(false); setBad(true); setMsg(String(e)) }
      }, 2000)
    } catch (e) { setInterpBusy(false); setBad(true); setMsg(String(e)) }
  }
  const invalidate = async (e: FactEdge) => {
    const key = `${e.a}|${e.b}|${e.type}`
    if (arm !== key) { armIt(key); setMsg(''); setBad(false); return }
    disarm(); setMsg(t('graph.invalidating'))
    try {
      const r = await apiPost<{ invalidated?: number; error?: string }>('/api/kg/invalidate',
        { a: e.a, b: e.b, type: e.type, reason: t('graph.invalidateReason', { entity }), confirm: true })
      if (r.error) { setBad(true); setMsg(String(r.error)) }
      else { setBad(false); setMsg(t('graph.invalidatedCount', { n: r.invalidated ?? 0 })) }
      reload()
    } catch (e2) { setBad(true); setMsg(String(e2)) }
  }
  const edges = data || []
  const dead = edges.filter(e => e.invalid_at).length
  return (
    <SlideOver title={entity} width={500} onClose={onClose}>
      <div className="flex flex-wrap items-center justify-between gap-2 text-xs">
        <div className="flex flex-wrap items-center gap-1.5">
          <Badge variant="secondary">{t('kind.entity')}</Badge>
          <span className="font-mono text-[11px] text-subtle">
            {t('graph.factEdges', { total: edges.length, dead: dead ? t('graph.deadEdges', { n: dead }) : '' })}
          </span>
        </div>
        <div className="flex flex-wrap items-center gap-1.5">
          <Button size="sm" variant="outline" className="gap-1" disabled={interpBusy} onClick={interpret}>
            {interpBusy ? <Loader2 size={12.5} className="animate-spin" /> : <Sparkles size={12.5} />}
            <span>{interpBusy ? t('graph.interpreting') : t('graph.aiInterpret')}</span>
          </Button>
          <ObjectLink uri={entityUri} label={t('common.objectDetailsShort')} />
        </div>
      </div>

      {interp && (
        <div className="space-y-2 rounded-[8px] border border-border bg-card2/35 p-3 text-xs">
          <div className="font-mono text-[10.5px] text-subtle">
            {interp.status === 'done' ? t('graph.stepsTokens', { steps: interp.steps, tokens: interp.tokens }) : interp.status}
            {interp.runId ? ` · ${interp.runId.slice(0, 16)}…` : ''}
          </div>
          {interp.finish && (
            <div className="whitespace-pre-wrap text-[12.5px] leading-relaxed text-ink [overflow-wrap:anywhere]">{interp.finish}</div>
          )}
          {interp.calls.length > 0 && (
            <details>
              <summary className="cursor-pointer font-medium text-ink2">{t('graph.traceReplay', { n: interp.calls.length })}</summary>
              <ol className="mt-1.5 list-decimal space-y-1 pl-4 text-[11.5px]">
                {interp.calls.map((c, i) => (
                  <li key={i} className="[overflow-wrap:anywhere]">
                    {c.finish ? <b className="text-primary">{t('graph.traceConclusion')}</b> : c.tool ? <span><Badge variant="secondary">{c.tool}</Badge> {String(c.result_head ?? '').slice(0, 160)}…</span> : <span className="text-warning">{t('graph.traceUnparsed')}</span>}
                  </li>
                ))}
              </ol>
            </details>
          )}
        </div>
      )}

      {msg && <InlineAlert variant={bad ? 'error' : 'info'} onDismiss={() => setMsg('')}>{msg}</InlineAlert>}

      <div className="flex items-center gap-2 text-xs">
        <span className="shrink-0 text-subtle">{t('graph.asOfLabel')}</span>
        <Input
          uiSize="sm"
          type="date"
          className="h-7 w-40 font-mono text-[11px]"
          placeholder={t('graph.asOfPh')}
          value={asOf}
          onChange={ev => setAsOf(ev.target.value)}
        />
        {asOf && (
          <Button size="xs" variant="ghost" onClick={() => setAsOf('')}>{t('common.clear')}</Button>
        )}
      </div>

      <States loading={loading} err={err} empty={!edges.length} emptyText={t('graph.noFactEdges')}>
        <div className="divide-y divide-border overflow-hidden rounded-[6px] border border-border bg-card/50 text-xs">
          {edges.map(e => {
            const key = `${e.a}|${e.b}|${e.type}`
            const invalid = !!e.invalid_at
            return (
              <div key={key} className={cn('flex items-center justify-between gap-2 px-3 py-2 transition-colors hover:bg-card2/45', invalid && 'opacity-55')}>
                <div className="min-w-0 flex-1 space-y-0.5">
                  <div className={cn('text-[12.5px] text-ink [overflow-wrap:anywhere]', invalid && 'line-through')}>
                    <span>{e.a}</span>
                    <span className="mx-1 font-mono text-[11px] text-subtle">-{e.type}-</span>
                    <span>{e.b}</span>
                  </div>
                  {(e.desc || e.source || e.valid_from || e.invalid_at || e.invalidated_by) && (
                    <div className="truncate font-mono text-[10.5px] text-subtle">
                      {e.desc || e.source}
                      {e.valid_from ? ` · ${t('graph.validFrom', { d: e.valid_from.slice(0, 10) })}` : ''}
                      {e.invalid_at ? t('graph.invalidatedAt', { d: e.invalid_at.slice(0, 10) }) : ''}
                      {e.invalidated_by ? t('graph.invalidatedBy', { reason: e.invalidated_by }) : ''}
                    </div>
                  )}
                </div>
                {!invalid && (
                  <Button variant={arm === key ? 'destructive' : 'outline'} size="xs" onClick={() => invalidate(e)}>
                    {arm === key ? t('graph.confirmInvalidate') : t('graph.invalidate')}
                  </Button>
                )}
              </div>
            )
          })}
        </div>
      </States>

      {/* 危险操作置底 */}
      <div className="space-y-2 border-t border-border pt-3 text-xs">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <span className="text-subtle">{t('graph.deleteHint')}</span>
          {!delPrev ? (
            <Button
              variant="outline"
              size="sm"
              className="gap-1 border-destructive/35 text-destructive hover:border-destructive/60 hover:text-destructive"
              onClick={async () => {
                try {
                  const r = await apiPost<{ ok?: boolean; preview?: boolean; cooccur_edges?: number; kg_relations?: number; error?: string }>('/api/v2/entities/delete', { name: entity, apply: false })
                  if (r.error) { setDelBad(true); setDelMsg(String(r.error)) }
                  else { setDelPrev({ cooccur: r.cooccur_edges ?? 0, kg: r.kg_relations ?? 0 }); setDelBad(false); setDelMsg('') }
                } catch (e) { setDelBad(true); setDelMsg(String(e)) }
              }}
            >
              <Trash2 size={12.5} /><span>{t('graph.deleteEntity')}</span>
            </Button>
          ) : (
            <div className="flex flex-wrap items-center gap-1.5">
              <span className="text-subtle">{t('graph.deletePreview', { cooccur: delPrev.cooccur, kg: delPrev.kg })}</span>
              <Button
                variant="destructive"
                size="sm"
                onClick={async () => {
                  try {
                    const r = await apiPost<{ ok?: boolean; deleted?: number; cooccur_removed?: number; kg_removed?: number; error?: string }>('/api/v2/entities/delete', { name: entity, apply: true })
                    if (r.error) { setDelBad(true); setDelMsg(String(r.error)) }
                    else {
                      setDelBad(false)
                      setDelMsg(t('graph.deletedEntity', { cooccur: r.cooccur_removed ?? 0, kg: r.kg_removed ?? 0 }))
                      setDelPrev(null); setTimeout(onClose, 1600)
                    }
                  } catch (e) { setDelBad(true); setDelMsg(String(e)) }
                }}
              >
                {t('graph.confirmDeleteEntity')}
              </Button>
              <Button variant="ghost" size="sm" onClick={() => setDelPrev(null)}>{t('common.cancel')}</Button>
            </div>
          )}
        </div>
        {delMsg && <InlineAlert variant={delBad ? 'error' : 'success'}>{delMsg}</InlineAlert>}
      </div>
    </SlideOver>
  )
}

export { Lineage } from './lineage'
