import { Children, isValidElement, useEffect, useId, useLayoutEffect, useRef, useState } from 'react'
import type { CSSProperties, ReactNode } from 'react'
import { createPortal } from 'react-dom'
import { Check, ChevronDown } from 'lucide-react'
import { cn } from '@/lib/utils'

// 自定义下拉 + U2 Portal 统一标尺：原生 <select> 在 macOS WKWebView 暗色模式弹白菜单，
// 弹层渲染到 document.body（Portal）完全跟随主题，支持 h-7/h-8 与 borderless，且 390px 不横向溢出。

type Opt = { value: string; label: string }

function optionText(node: ReactNode): string {
  if (node === null || node === undefined || node === false || node === true) return ''
  if (typeof node === 'string' || typeof node === 'number') return String(node)
  if (Array.isArray(node)) return node.map(optionText).join('')
  if (isValidElement(node)) return optionText((node.props as { children?: ReactNode }).children)
  return ''
}

export function Sel({
  value,
  onChange,
  children,
  className = '',
  style,
  ariaLabel,
  title,
  disabled,
  size = 'sm',
  borderless = false,
}: {
  value?: string | number
  onChange?: (e: { target: { value: string } }) => void
  children?: ReactNode
  className?: string
  style?: CSSProperties
  ariaLabel?: string
  title?: string
  disabled?: boolean
  size?: 'sm' | 'default'
  borderless?: boolean
}) {
  const uid = useId()
  const [open, setOpen] = useState(false)
  const [pos, setPos] = useState<{ left: number; top: number; minWidth: number } | null>(null)
  const [hi, setHi] = useState(0)
  const btnRef = useRef<HTMLButtonElement>(null)
  const popRef = useRef<HTMLDivElement>(null)

  const opts: Opt[] = Children.toArray(children)
    .filter(isValidElement)
    .map(el => {
      const p = el.props as { value?: string | number; children?: ReactNode }
      return { value: p.value === undefined ? '' : String(p.value), label: optionText(p.children) }
    })
  const current = opts.find(o => o.value === String(value)) ?? opts[0]

  const place = () => {
    const b = btnRef.current?.getBoundingClientRect()
    if (!b) return
    const popH = Math.min(opts.length * 30 + 10, 320)
    const up = b.bottom + popH + 8 > window.innerHeight && b.top - popH - 8 > 0
    const minW = Math.min(Math.max(b.width, 140), window.innerWidth - 16)
    const left = Math.max(8, Math.min(b.left, window.innerWidth - minW - 8))
    const top = up ? Math.max(8, b.top - popH - 4) : Math.min(window.innerHeight - popH - 8, b.bottom + 4)
    setPos({ left, top, minWidth: minW })
  }

  useEffect(() => {
    if (!open) return
    const close = (e: MouseEvent) => {
      const t = e.target as Node
      if (!popRef.current?.contains(t) && !btnRef.current?.contains(t)) setOpen(false)
    }
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setOpen(false)
    }
    let raf = 0
    const onScroll = (e: Event) => {
      if (popRef.current?.contains(e.target as Node)) return
      cancelAnimationFrame(raf)
      raf = requestAnimationFrame(() => {
        const b = btnRef.current?.getBoundingClientRect()
        if (!b || b.bottom < 0 || b.top > window.innerHeight) {
          setOpen(false)
          return
        }
        place()
      })
    }
    const onResize = () => setOpen(false)
    document.addEventListener('mousedown', close)
    document.addEventListener('keydown', onKey)
    window.addEventListener('scroll', onScroll, true)
    window.addEventListener('resize', onResize)
    return () => {
      cancelAnimationFrame(raf)
      document.removeEventListener('mousedown', close)
      document.removeEventListener('keydown', onKey)
      window.removeEventListener('scroll', onScroll, true)
      window.removeEventListener('resize', onResize)
    }
  }, [open])

  useLayoutEffect(() => {
    if (open) place()
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, opts.length])

  const fire = (v: string) => {
    onChange?.({ target: { value: v } })
    setOpen(false)
  }
  const move = (d: number) => setHi(i => Math.min(Math.max(i + d, 0), Math.max(opts.length - 1, 0)))
  const onKeyDown = (e: React.KeyboardEvent) => {
    if (disabled) return
    if (!open && (e.key === 'Enter' || e.key === ' ' || e.key === 'ArrowDown' || e.key === 'ArrowUp')) {
      e.preventDefault()
      setHi(Math.max(0, opts.findIndex(o => o.value === String(value))))
      setOpen(true)
      return
    }
    if (!open) return
    if (e.key === 'ArrowDown') { e.preventDefault(); move(1) }
    else if (e.key === 'ArrowUp') { e.preventDefault(); move(-1) }
    else if (e.key === 'Home') { e.preventDefault(); setHi(0) }
    else if (e.key === 'End') { e.preventDefault(); setHi(Math.max(opts.length - 1, 0)) }
    else if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); if (opts[hi]) fire(opts[hi].value) }
  }

  return (
    <>
      <button
        type="button"
        ref={btnRef}
        style={style}
        aria-label={ariaLabel}
        title={title}
        disabled={disabled}
        aria-haspopup="listbox"
        aria-expanded={open}
        onClick={() => {
          if (!open) setHi(Math.max(0, opts.findIndex(o => o.value === String(value))))
          setOpen(o => !o)
        }}
        onKeyDown={onKeyDown}
        className={cn(
          'inline-flex min-w-0 cursor-pointer items-center justify-between gap-1.5 rounded-[6px] text-left text-ink transition-colors',
          'focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-primary disabled:cursor-not-allowed disabled:opacity-45',
          size === 'default' ? 'h-8 text-[12.5px]' : 'h-7 text-xs',
          borderless
            ? 'border-0 bg-transparent px-1 font-medium hover:text-primary'
            : 'border border-border bg-card px-2.5 hover:border-line-strong',
          className,
        )}
      >
        <span className="min-w-0 flex-1 truncate">{current?.label ?? ''}</span>
        <ChevronDown className={cn('size-3.5 shrink-0 text-subtle transition-transform', open && 'rotate-180')} aria-hidden="true" />
      </button>
      {open && pos && createPortal(
        <div
          ref={popRef}
          role="listbox"
          aria-activedescendant={opts[hi] ? `${uid}-opt-${hi}` : undefined}
          tabIndex={-1}
          style={{ left: pos.left, top: pos.top, minWidth: pos.minWidth }}
          className="fixed z-[9999] max-h-[320px] max-w-[calc(100vw-16px)] overflow-y-auto rounded-[8px] border border-border bg-card p-1 shadow-xl"
        >
          {opts.map((o, i) => {
            const active = o.value === String(value)
            return (
              <div
                key={o.value + i}
                id={`${uid}-opt-${i}`}
                role="option"
                aria-selected={active}
                onMouseEnter={() => setHi(i)}
                onMouseDown={e => e.preventDefault()}
                onClick={() => fire(o.value)}
                className={cn(
                  'flex cursor-pointer items-center justify-between gap-2 rounded-[6px] px-2.5 py-1.5 text-xs leading-snug transition-colors',
                  i === hi && 'bg-card2',
                  active ? 'font-medium text-primary' : 'text-ink',
                )}
              >
                <span className="min-w-0 flex-1 truncate">{o.label}</span>
                {active && <Check className="size-3.5 shrink-0 text-primary" aria-hidden="true" />}
              </div>
            )
          })}
        </div>,
        document.body,
      )}
    </>
  )
}
