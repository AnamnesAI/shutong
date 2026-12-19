// API 类型 + 页面共享组件（四态：加载/空/错误/数据；陈旧请求守卫）
import { useEffect, useRef, useState } from 'react'
import { X } from 'lucide-react'
import { apiGet } from './api'
import { Button } from '@/components/ui/button'
import { InlineAlert } from '@/components/ui/alert'
import { useI18n } from './i18n'

export function useApi<T>(path: string | null): { data: T | null; err: string; loading: boolean; reload: () => void } {
  const [data, setData] = useState<T | null>(null)
  const [err, setErr] = useState('')
  const [loading, setLoading] = useState(!!path)
  const [nonce, setNonce] = useState(0)
  useEffect(() => {
    if (!path) { setData(null); setLoading(false); return }
    let alive = true   // 陈旧请求守卫：快速切页时旧响应不覆盖新页
    setData(current => { if (current == null) setLoading(true); return current })
    setErr('')
    apiGet<T>(path)
      .then(d => { if (alive) { setData(d); setLoading(false) } })
      .catch(e => { if (alive) { setErr(String(e)); setLoading(false) } })
    return () => { alive = false }
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [path, nonce])
  return { data, err, loading, reload: () => setNonce(n => n + 1) }
}

export function States({
  loading,
  err,
  empty,
  emptyText,
  children,
}: {
  loading: boolean
  err: string
  empty: boolean
  emptyText?: string
  children: React.ReactNode
}) {
  const { t } = useI18n()
  if (loading) {
    return (
      <div className="flex items-center justify-center gap-2 px-4 py-10 text-xs text-subtle">
        <span className="size-3.5 animate-spin rounded-full border-2 border-border border-t-primary" aria-hidden="true" />
        <span>{t('common.loading')}</span>
      </div>
    )
  }
  if (err) {
    return (
      <div className="p-3">
        <InlineAlert variant="error">{t('common.errorPrefix', { err })}</InlineAlert>
      </div>
    )
  }
  if (empty) {
    return <div className="px-4 py-10 text-center text-xs text-subtle">{emptyText ?? t('common.empty')}</div>
  }
  return <>{children}</>
}

export function Clamp({ text, n = 120 }: { text: string; n?: number }) {
  const t = text ?? ''
  return <span className="[overflow-wrap:anywhere]">{t.length > n ? t.slice(0, n) + '…' : t}</span>
}

// Tauri WKWebView 不实现 window.confirm（静默 false）——破坏性动作统一两段式按钮确认
export function useArm(timeout = 5000): [string | number | null, (k: string | number) => void, () => void] {
  const [arm, setArm] = useState<string | number | null>(null)
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null)
  const armIt = (k: string | number) => {
    setArm(k)
    if (timer.current) clearTimeout(timer.current)
    timer.current = setTimeout(() => setArm(a => (a === k ? null : a)), timeout)
  }
  useEffect(() => () => { if (timer.current) clearTimeout(timer.current) }, [])
  return [arm, armIt, () => setArm(null)]
}

// 右侧滑出浮层（Esc 关闭 / 背景滚动锁定 / 粘性半透明顶栏 / role="dialog"）
export function SlideOver({ title, onClose, children, width = 560 }: {
  title: React.ReactNode; onClose: () => void; children: React.ReactNode; width?: number
}) {
  const { t } = useI18n()
  const closeRef = useRef(onClose)
  closeRef.current = onClose
  useEffect(() => {
    const on = (e: KeyboardEvent) => { if (e.key === 'Escape') closeRef.current() }
    addEventListener('keydown', on)
    const body = document.body
    const scrollbarW = window.innerWidth - document.documentElement.clientWidth
    const prevOverflow = body.style.overflow
    const prevPadding = body.style.paddingRight
    if (scrollbarW > 0) body.style.paddingRight = `${scrollbarW}px`
    body.style.overflow = 'hidden'
    return () => {
      removeEventListener('keydown', on)
      body.style.overflow = prevOverflow
      body.style.paddingRight = prevPadding
    }
  }, [])
  return (
    <div className="slideover-backdrop" onClick={onClose}>
      <aside
        role="dialog"
        aria-modal="true"
        className="slideover-panel"
        style={{ width: `min(${width}px, 94vw)` }}
        onClick={e => e.stopPropagation()}
      >
        <div className="sticky top-0 z-10 flex items-center justify-between gap-3 border-b border-border bg-card/95 px-5 py-3 backdrop-blur">
          <div className="min-w-0 flex-1 truncate text-[13.5px] font-semibold text-ink">{title}</div>
          <Button size="icon-sm" variant="ghost" aria-label={t('common.close')} onClick={onClose}>
            <X className="size-4" />
          </Button>
        </div>
        <div className="space-y-3.5 px-5 py-4">{children}</div>
      </aside>
    </div>
  )
}
