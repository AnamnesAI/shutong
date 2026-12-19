// FE-TREE-01 / /18：全局搜索浮层已拆至 @/components/CommandPalette，此处兼容重导出 + 知识树延迟加载
import { Fragment, useState } from 'react'
import { ChevronRight, FileText, Folder } from 'lucide-react'
import { apiGet } from './api'
import { SlideOver, useApi, States } from './shared'
import { ObjectLink, openObject, relatedUriOf } from './object'
import { Markdown } from './markdown'
import { InlineAlert } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import { SectionBlock } from '@/components/layout/PageShell'
import { useI18n, type MessageKey } from './i18n'

export { CommandPalette as GlobalSearch } from '@/components/CommandPalette'

type Row = Record<string, any>
const text = (v: unknown) => String(v ?? '')

const KIND_KEYS: Record<string, MessageKey> = {
  memory: 'cmd.kind.memory',
  entity: 'cmd.kind.entity',
  source: 'cmd.kind.source',
  thread: 'cmd.kind.thread',
  crystals: 'cmd.kind.crystals',
  crystal: 'cmd.kind.crystal',
  skills: 'cmd.kind.skills',
  sources: 'cmd.kind.sources',
  memories: 'cmd.kind.memories',
  entities: 'cmd.kind.entities',
}

export function RelatedList({ items, parentFile }: { items: Row[] | undefined; parentFile?: string }) {
  const { t } = useI18n()
  const rel = items ?? []
  if (!rel.length) return null
  return (
    <div className="mt-1.5 space-y-1 text-xs text-ink2">
      {rel.slice(0, 3).map((r, i) => {
        const uri = relatedUriOf(r, parentFile)
        const relTag = text(r.relation) ? `[${text(r.relation)}]` : ''
        const label = <>{t('tree.relatedPrefix')}{relTag} {text(r.title)}{text(r.reason) ? ` — ${text(r.reason)}` : ''}</>
        return uri
          ? <div key={i}>
              <button
                type="button"
                title={t('tree.openUri', { uri })}
                className="cursor-pointer text-left text-primary transition-colors hover:underline"
                onClick={() => openObject(uri)}
              >
                {label}
              </button>
            </div>
          : <div key={i}>{label}</div>
      })}
    </div>
  )
}

// ── 知识树页：根桶 → 懒加载子节点 ──
export function TreePage() {
  const { t } = useI18n()
  const kindLabel = (k: string) => (KIND_KEYS[k] ? t(KIND_KEYS[k]) : k)
  const [path, setPath] = useState<{ kind: string; parent: string; label: string }[]>([])
  const cur = path[path.length - 1]
  const url = !cur ? '/api/v2/tree'
    : `/api/v2/tree?kind=${encodeURIComponent(cur.kind)}&parent=${encodeURIComponent(cur.parent)}`
  const { data, err, loading } = useApi<Row>(url)
  const children = (data?.children as Row[] | undefined) ?? []
  const [detail, setDetail] = useState<Row | null>(null), [msg, setMsg] = useState('')
  const openLeaf = async (leaf: Row) => {
    setMsg('')
    try {
      if (text(leaf.kind) === 'memory') {
        const d = await apiGet<Row>(`/api/memory_detail?id=${encodeURIComponent(text(leaf.id))}`)
        setDetail({ ...leaf, body: text((d.memory as Row)?.content), related: (d.related as Row[]) ?? [] })
      } else if (text(leaf.kind) === 'source') {
        const d = await apiGet<Row>(`/api/v2/sources/${encodeURIComponent(text(leaf.id))}`)
        setDetail({ ...leaf, body: text(d.content).slice(0, 600) })
      } else if (text(leaf.kind) === 'entity') {
        const d = await apiGet<Row>(`/api/entity_detail?name=${encodeURIComponent(text(leaf.id))}`)
        setDetail({ ...leaf, body: text((d as Row).wiki) || t('tree.entityFallback', { count: text((d as Row).count ?? '') }) })
      } else setDetail({ ...leaf, body: '' })
    } catch (e) { setMsg(String(e)) }
  }
  return (
    <div className="space-y-3">
      {msg && <InlineAlert variant="error" onDismiss={() => setMsg('')}>{msg}</InlineAlert>}
      <SectionBlock
        title={t('tree.title')}
        description={
          <div className="flex flex-wrap items-center gap-1 font-mono text-[11px]">
            <button
              type="button"
              onClick={() => setPath([])}
              className={path.length ? 'cursor-pointer text-primary hover:underline' : 'text-ink2'}
            >
              {t('tree.root')}
            </button>
            {path.map((p, idx) => (
              <Fragment key={`${p.kind}-${p.parent}-${idx}`}>
                <span className="text-subtle">›</span>
                <button
                  type="button"
                  onClick={() => setPath(curPath => curPath.slice(0, idx + 1))}
                  className={idx === path.length - 1 ? 'font-medium text-ink' : 'cursor-pointer text-primary hover:underline'}
                >
                  {p.label}
                </button>
              </Fragment>
            ))}
            {!path.length && <span className="text-subtle">{t('tree.subtitle')}</span>}
          </div>
        }
        actions={
          path.length > 0 && (
            <Button size="sm" variant="outline" onClick={() => setPath(p => p.slice(0, -1))}>{t('tree.upLevel')}</Button>
          )
        }
      >
        <States loading={loading} err={err} empty={!children.length}>
          {children.map((c, i) => {
            const isBucket = c.type === 'bucket'
            const onActivate = () => {
              if (isBucket) setPath(p => [...p, { kind: text(c.kind), parent: text(c.parent), label: text(c.label) }])
              else void openLeaf(c)
            }
            const meta = [
              kindLabel(text(c.kind)),
              c.type_field ? text(c.type_field) : '',
              c.count ? t('tree.degreeMeta', { count: text(c.count) }) : '',
              c.chunks ? t('tree.chunksMeta', { chunks: text(c.chunks) }) : '',
              c.date ? text(c.date) : '',
            ].filter(Boolean).join(' · ')
            return (
              <div
                key={i}
                role="button"
                tabIndex={0}
                onClick={onActivate}
                onKeyDown={e => { if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); onActivate() } }}
                className="flex cursor-pointer items-center justify-between gap-3 px-4 py-2.5 text-xs transition-colors hover:bg-card2/50 focus-visible:outline-2 focus-visible:outline-offset-[-2px] focus-visible:outline-primary"
              >
                <div className="flex min-w-0 flex-1 items-center gap-2.5">
                  {isBucket
                    ? <Folder size={14} className="shrink-0 text-primary" />
                    : <FileText size={14} className="shrink-0 text-subtle" />}
                  <div className="min-w-0 flex-1">
                    <div className="truncate text-[13px] font-medium text-ink">{text(c.label)}</div>
                    {!isBucket && meta && <div className="font-mono text-[10.5px] text-subtle">{meta}</div>}
                  </div>
                </div>
                {isBucket && (
                  <span className="inline-flex shrink-0 items-center gap-1 font-mono text-[11px] text-subtle">
                    <span>{t('tree.bucketItems', { count: text(c.count) })}</span>
                    <ChevronRight size={13} />
                  </span>
                )}
              </div>
            )
          })}
        </States>
      </SectionBlock>
      {detail && (
        <SlideOver title={`${kindLabel(text(detail.kind))}: ${text(detail.label)}`} onClose={() => setDetail(null)}>
          <Markdown text={text(detail.body).slice(0, 800)} />
          <RelatedList items={detail.related as Row[] | undefined} />
          {text(detail.uri) && <div className="font-mono text-[11px] text-subtle [overflow-wrap:anywhere]">{text(detail.uri)}</div>}
          <div><ObjectLink uri={text(detail.uri)} label={t('common.objectDetailsShort')} /></div>
        </SlideOver>
      )}
    </div>
  )
}
