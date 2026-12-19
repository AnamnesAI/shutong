// S1-C：统一对象详情页 —— mem:// URI 一发式（摘要+links 关联跳转+detail）
// 路由 #/object?uri=<encodeURIComponent(mem://…)>；四个入口：全局搜索/知识树/图谱实体/审阅页
// 二批：source 类型内嵌全文查看（此前只有截断 sample，用户无法读文档全文）
// 引用可点击 + 原文锚点定位——uri 受控 fragment（#c{rowid}/#sec-{section}）UI 侧
// 自拆（不依赖后端回传），SourceFullText 渲染完成后按 section 末段标题文本定位滚动+
// 临时高亮，块文本尽力而为二次定位；relatedUriOf 供 tree/workspace related 条目派生跳转
import { useEffect, useRef, useState } from 'react'
import { apiGet, apiPost } from './api'
import { States, useApi } from './shared'
import { Markdown } from './markdown'
import { InlineAlert } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import { Badge } from '@/components/ui/badge'
import { SectionBlock } from '@/components/layout/PageShell'
import { ArrowLeft, Check, Copy } from 'lucide-react'
import { t, useI18n, type MessageKey } from './i18n'

type Row = Record<string, any>
const text = (v: unknown) => String(v ?? '')

const KIND_KEYS: Record<string, MessageKey> = {
  memory: 'kind.memory',
  entity: 'kind.entity',
  source: 'kind.source',
  thread: 'kind.thread',
  crystal: 'kind.crystal',
  skill: 'kind.skill',
  artifact: 'kind.artifact',
  wiki: 'kind.wiki',
  plan: 'kind.plan',
  pending: 'kind.pending',
}
const REL_KEYS: Record<string, MessageKey> = {
  derived_from_thread: 'rel.derived_from_thread',
  derived_from_source: 'rel.derived_from_source',
  derived_memory: 'rel.derived_memory',
  mentioned_in: 'rel.mentioned_in',
  crystallized_in: 'rel.crystallized_in',
  source_memory: 'rel.source_memory',
  kg_relation: 'rel.kg_relation',
  topic_member: 'rel.topic_member',
}

/// 跳转到对象详情页（各入口共用）
export function openObject(uri: string) {
  location.hash = `#/object?uri=${encodeURIComponent(uri)}`
}

/// 详情页 URL → mem:// URI（无参数返回空串）
export function uriFromHash(): string {
  const h = location.hash || ''
  const i = h.indexOf('?uri=')
  return i >= 0 ? decodeURIComponent(h.slice(i + 5)) : ''
}

/// 小跳转按钮（入口注入用；uri 非空才渲染）
export function ObjectLink({ uri, label, size = 'sm' }: { uri: string; label?: string; size?: 'xs' | 'sm' }) {
  if (!uri || !uri.startsWith('mem://')) return null
  return (
    <Button variant="outline" size={size} onClick={() => openObject(uri)}>
      ⌖ {label ?? t('common.details')}
    </Button>
  )
}

// ═══ ：引用可点击 + 原文锚点定位 ═══
// 评审：fragment 解析不设 UI 侧镜像实现——命中与否、锚挂哪个块全以后端 resolve
// 下发的 detail.fragment 为准（UI 只消费），防双端解析口径漂移。

/// related/联想条目 → 可跳转 mem:// uri。条目自带 uri（B1 记忆联想四源，mem:// 前缀）优先
/// 直用；chunk 车道相邻块（仅 chunk_id 字段、同文件）→ 拼父命中 file 构造
/// mem://source/{file}#c{chunk_id}（file 段百分号编码与后端 mem_uri_encode 解码侧兼容）；
/// 两者皆无返回空串（调用方保持纯文本，不渲染可点元素）。
export function relatedUriOf(item: Row, parentFile?: string): string {
  const u = text(item.uri)
  if (u.startsWith('mem://')) return u
  const cid = text(item.chunk_id)
  const f = text(parentFile)
  if (cid && /^\d+$/.test(cid) && f) return `mem://source/${encodeURIComponent(f)}#c${cid}`
  return ''
}

/// 临时高亮：主题令牌底色 2 秒后移除（transition 渐出）；复用 --accent-bg 变量零新 CSS。
/// 仅设/清自身内联样式（Element.style 内联面），不碰元素其余属性；元素已卸载时
/// setTimeout 静默无害。
function highlightTemp(el: Element) {
  const h = el as HTMLElement
  h.style.background = 'var(--accent-bg)'
  h.style.borderRadius = '4px'
  h.style.boxShadow = '0 0 0 3px var(--accent-bg)'
  h.style.transition = 'background .8s ease, box-shadow .8s ease'
  setTimeout(() => {
    h.style.background = ''
    h.style.boxShadow = ''
  }, 2000)
}

/// 块文本尽力而为定位：在 el 之后兄弟节点范围（至同级/更高级标题止）搜 chunk.text 前 40 字，
/// 命中则同样临时高亮；找不到不失败（不滚动不高亮，heading 定位已够用）。
function highlightChunkAfter(heading: Element, chunkText: string) {
  const needle = chunkText.trim().slice(0, 40)
  if (!needle) return
  const level = Number(heading.tagName.slice(1))
  let cur = heading.nextElementSibling
  while (cur) {
    if (/^H[1-4]$/.test(cur.tagName) && Number(cur.tagName.slice(1)) <= level) break
    if (String(cur.textContent ?? '').includes(needle)) { highlightTemp(cur); return }
    cur = cur.nextElementSibling
  }
}

/// 锚点定位降级链（均不报错）：
/// ① section 末段标题文本命中 heading → 滚动+高亮，随后兄弟范围块文本二次定位；
/// ② heading 未命中 → 全容器按块文本前 40 字兜底定位（p/li/pre/blockquote/标题/单元格）；
/// ③ 全未命中 → 零操作，照旧文件级展示。
function anchorScroll(root: HTMLElement | null, frag: Row) {
  if (!root) return
  const section = text(frag.section)
  const chunkText = text(frag.text)
  const needle = chunkText.trim().slice(0, 40)
  // section 形如「H1 > H2 > H3」——按最后一段标题文本匹配（trim 精确比较）
  const lastTitle = section.split('>').map(s => s.trim()).filter(Boolean).pop() ?? ''
  const headings = Array.from(root.querySelectorAll('h1,h2,h3,h4'))
  const headingEl = lastTitle ? headings.find(h => String(h.textContent ?? '').trim() === lastTitle) : undefined
  if (headingEl) {
    headingEl.scrollIntoView({ behavior: 'smooth', block: 'start' })
    highlightTemp(headingEl)
    highlightChunkAfter(headingEl, chunkText)
    return
  }
  if (needle) {
    const hit = Array.from(root.querySelectorAll('p,li,pre,blockquote,h1,h2,h3,h4,td'))
      .find(el => String(el.textContent ?? '').includes(needle))
    if (hit) { hit.scrollIntoView({ behavior: 'smooth', block: 'start' }); highlightTemp(hit) }
  }
}

// M4-：对象浏览器——对象菜单不再是空落地页，按 kind 分组列出全部可跳转对象
function ObjectBrowser() {
  const { t } = useI18n()
  const { data, err, loading } = useApi<Row>('/api/v2/objects/browse')
  const groups = (data?.groups as Row[] | undefined) ?? []
  return (
    <div className="mx-auto max-w-4xl space-y-4">
      <p className="m-0 text-xs text-subtle">
        {t('obj.browserDesc')}
      </p>
      <States loading={loading} err={err} empty={!groups.length} emptyText={t('obj.browserEmpty')}>
        <div className="space-y-4">
          {groups.map(g => {
            const kk = KIND_KEYS[text(g.kind)]
            const title = kk ? t(kk) : text(g.label)
            return (
            <SectionBlock key={text(g.kind)} title={`${title} (${text(g.count)})`}>
              {(g.items as Row[]).map(it => (
                <div
                  key={text(it.uri)}
                  role="button"
                  tabIndex={0}
                  onClick={() => openObject(text(it.uri))}
                  onKeyDown={e => { if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); openObject(text(it.uri)) } }}
                  className="flex cursor-pointer items-baseline justify-between gap-3 px-4 py-2.5 text-xs transition-colors hover:bg-card2/50 focus-visible:outline-2 focus-visible:outline-offset-[-2px] focus-visible:outline-primary"
                >
                  <b className="min-w-0 flex-1 text-[13px] font-medium text-ink [overflow-wrap:anywhere]">{text(it.title) || text(it.uri)}</b>
                  {it.sub != null && <span className="shrink-0 font-mono text-[10.5px] text-subtle">{text(it.sub)}</span>}
                </div>
              ))}
            </SectionBlock>
            )
          })}
        </div>
      </States>
    </div>
  )
}

export function ObjectDetailPage() {
  const { t } = useI18n()
  const [uri, setUri] = useState(uriFromHash())
  const [copied, setCopied] = useState(false)
  useEffect(() => {
    const on = () => { setUri(uriFromHash()); setCopied(false) }
    addEventListener('hashchange', on)
    return () => removeEventListener('hashchange', on)
  }, [])
  const { data, err, loading } = useApi<Row>(
    uri ? `/api/v2/objects/resolve?uri=${encodeURIComponent(uri)}` : null)
  if (!uri) return <ObjectBrowser />
  const obj = (data?.object as Row | undefined) ?? null
  const links = (obj?.links as Row[] | undefined) ?? []
  const detail = (data?.detail as Row | undefined) ?? {}
  // 404 不再裸抛「Error: object not found（HTTP 404）」——对象可能已被
  // 删除/归档（历史票悬挂引用属正常数据态），走下方友好空态；其余错误照常显式
  const notFound = !!err && /HTTP 404/.test(String(err))
  const copyUri = () => {
    void navigator.clipboard?.writeText(text(obj?.uri || uri))
    setCopied(true)
    setTimeout(() => setCopied(false), 1800)
  }
  const objKindKey = KIND_KEYS[text(obj?.kind)]
  return (
    <div className="mx-auto max-w-4xl space-y-4">
      <div className="flex items-center justify-between gap-2">
        <Button size="sm" variant="ghost" className="gap-1 px-2 text-subtle hover:text-ink" onClick={() => { location.hash = '#/object' }}>
          <ArrowLeft size={13} /><span>{t('obj.allObjects')}</span>
        </Button>
      </div>
      <States loading={loading} err={notFound ? '' : err} empty={false}>
        {!obj ? (
          <InlineAlert variant="warning">
            {notFound ? t('obj.notFoundKept') : t('obj.notFound')}: {uri}
          </InlineAlert>
        ) : (
          <div className="space-y-4">
            {/* B3：fragment 详情全由后端 resolve 下发（detail.fragment.matched 决定锚定与
                降级文件级），UI 只消费不自行解析 */}
            <SourceFullText kind={text(obj.kind)} file={text(detail.file)}
              frag={(detail.fragment as Row | undefined) ?? undefined} />
            <SectionBlock
              title={
                <span className="flex flex-wrap items-center gap-2">
                  <Badge variant="secondary">{objKindKey ? t(objKindKey) : text(obj.kind)}</Badge>
                  <span>{text(obj.title) || text(obj.id)}</span>
                </span>
              }
              actions={
                <Button variant="outline" size="sm" className="gap-1" onClick={copyUri}>
                  {copied ? <Check size={12.5} /> : <Copy size={12.5} />}
                  <span>{copied ? t('common.copied') : t('obj.copyUri')}</span>
                </Button>
              }
              padded
              bodyClassName="space-y-3"
            >
              <div className="flex flex-wrap items-center gap-2 font-mono text-[11px] text-subtle">
                <span className="[user-select:all]">{text(obj.uri)}</span>
                {obj.status && <span>· {text(obj.status)}</span>}
                {obj.space_id && obj.space_id !== 'default' && <span>{t('obj.space', { space: text(obj.space_id) })}</span>}
                {obj.recorded_at && <span>· {text(obj.recorded_at)}</span>}
              </div>
              {obj.summary && <Markdown text={text(obj.summary)} />}
            </SectionBlock>
            {links.length > 0 && (
              <SectionBlock title={t('obj.linksTitle', { n: links.length })}>
                {links.map((l, i) => {
                  const rk = REL_KEYS[text(l.rel)]
                  return (
                  <div
                    key={i}
                    role="button"
                    tabIndex={0}
                    onClick={() => openObject(text(l.uri))}
                    onKeyDown={e => { if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); openObject(text(l.uri)) } }}
                    title={text(l.uri)}
                    className="flex cursor-pointer flex-wrap items-center gap-2 px-4 py-2 text-xs transition-colors hover:bg-card2/50 focus-visible:outline-2 focus-visible:outline-offset-[-2px] focus-visible:outline-primary"
                  >
                    <Badge variant="outline" className="font-mono text-primary">{rk ? t(rk) : text(l.rel)}</Badge>
                    <span className="min-w-0 flex-1 text-ink [overflow-wrap:anywhere]">{text(l.label) || text(l.uri)}</span>
                  </div>
                  )
                })}
              </SectionBlock>
            )}
            <details className="rounded-[8px] border border-border bg-card px-4 py-2.5 text-xs" open={Object.keys(detail).length <= 6}>
              <summary className="cursor-pointer font-medium text-ink">{t('obj.rawDetail')}</summary>
              <pre className="mt-2 max-h-[50vh] overflow-auto whitespace-pre-wrap font-mono text-[11px] text-ink2">
                {JSON.stringify(detail, null, 2)}
              </pre>
            </details>
          </div>
        )}
      </States>
    </div>
  )
}

// 供其他页快速探活（保持 import 面最小）：详情探查失败静默
export async function objectExists(uri: string): Promise<boolean> {
  try {
    await apiGet<Row>(`/api/v2/objects/resolve?uri=${encodeURIComponent(uri)}`)
    return true
  } catch (e) { return false }
}

/// source 对象的全文查看（修「文档打不开」：resolve 只回截断 sample，全文走 sources 详情 API）
// uri 带 fragment 且 resolve 命中（frag.matched=true）时自动展开全文并在渲染完成后
// 锚点定位（SourceBody）；matched=false / 无 fragment → 照旧折叠文件级展示零变化。
// auto-open 走 effect 而非 useState 初值：resolve 异步返回，frag 晚于首帧到达。
function SourceFullText({ kind, file, frag }: { kind: string; file: string; frag?: Row }) {
  const { t } = useI18n()
  const [open, setOpen] = useState(false)
  const fragHit = !!frag && frag.matched === true
  useEffect(() => { if (fragHit) setOpen(true) }, [fragHit])
  const [msg, setMsg] = useState(''), [bad, setBad] = useState(false), [busy, setBusy] = useState(false)
  // M4-：源→报告——LLM 整理挂源成版本化产物，完成后一键跳产物详情
  const report = async () => {
    setBusy(true); setBad(false); setMsg(t('obj.reportGenerating'))
    try {
      const r = await apiPost<Row>('/api/v2/sources/report', { file })
      if (r.ok === false) { setBad(true); setMsg(text(r.error)) } else {
        setMsg(t('obj.reportDone', { version: text(r.version), blocks: text(r.blocks) }))
        setTimeout(() => openObject(`mem://artifact/${text(r.id)}`), 600)
      }
    } catch (e) { setBad(true); setMsg(String(e)) }
    setBusy(false)
  }
  if (kind !== 'source' || !file) return null
  return (
    <SectionBlock
      title={t('obj.fullTextTitle')}
      description={file}
      actions={
        <>
          <Button variant="outline" size="sm" onClick={() => setOpen(!open)}>
            {open ? t('obj.hideText') : t('obj.expandText')}
          </Button>
          <Button size="sm" disabled={busy} title={t('obj.generateReportTitle')} onClick={report}>
            {busy ? t('obj.generating') : t('obj.generateReport')}
          </Button>
        </>
      }
      padded={open || !!msg}
      bodyClassName={open || msg ? 'space-y-3' : 'border-0 bg-transparent p-0'}
    >
      {msg && <InlineAlert variant={bad ? 'error' : 'info'} onDismiss={() => setMsg('')}>{msg}</InlineAlert>}
      {open && <SourceBody file={file} frag={fragHit ? frag : undefined} />}
    </SectionBlock>
  )
}

// frag（resolve detail.fragment，matched=true）透传锚点定位；deps 带内容数据——
// 同组件跨对象跳转（file 变）或 frag 变化都会在全文渲染完成后重跑定位
function SourceBody({ file, frag }: { file: string; frag?: Row }) {
  const { t } = useI18n()
  const { data, err, loading } = useApi<Row>(
    `/api/v2/sources/${encodeURIComponent(file)}`)
  const bodyRef = useRef<HTMLDivElement>(null)
  const want = !!frag && frag.matched === true
  useEffect(() => {
    if (!want || loading || err || !text(data?.content)) return
    // dangerouslySetInnerHTML 与本帧同提交，rAF 再取一次布局时机保 scrollIntoView 生效
    const raf = requestAnimationFrame(() => anchorScroll(bodyRef.current, frag!))
    return () => cancelAnimationFrame(raf)
  }, [want, loading, err, data, frag])
  const content = text(data?.content)
  return (
    <States loading={loading} err={err} empty={!content} emptyText={t('obj.orphanMissing')}>
      <div ref={bodyRef}><Markdown text={content} maxHeight="70vh" /></div>
    </States>
  )
}
