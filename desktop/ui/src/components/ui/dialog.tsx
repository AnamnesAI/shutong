import * as React from 'react'
import { useEffect, useRef } from 'react'
import { cn } from '@/lib/utils'

const WIDTH_CLS = {
  sm: 'max-w-sm',
  md: 'max-w-md',
  lg: 'max-w-2xl',
} as const

export function Dialog({
  open = true,
  onClose,
  ariaLabel,
  maxWidth = 'sm',
  zClass = 'z-50',
  className,
  children,
}: {
  open?: boolean
  onClose?: () => void
  ariaLabel: string
  maxWidth?: keyof typeof WIDTH_CLS
  zClass?: string
  className?: string
  children: React.ReactNode
}) {
  const closeRef = useRef(onClose)
  closeRef.current = onClose

  useEffect(() => {
    if (!open) return
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape' && closeRef.current) closeRef.current()
    }
    window.addEventListener('keydown', onKey)
    const body = document.body
    const scrollbarW = window.innerWidth - document.documentElement.clientWidth
    const prevOverflow = body.style.overflow
    const prevPadding = body.style.paddingRight
    if (scrollbarW > 0) body.style.paddingRight = `${scrollbarW}px`
    body.style.overflow = 'hidden'
    return () => {
      window.removeEventListener('keydown', onKey)
      body.style.overflow = prevOverflow
      body.style.paddingRight = prevPadding
    }
  }, [open])

  if (!open) return null
  return (
    <div
      className={cn(
        'fixed inset-0 flex items-center justify-center bg-black/60 p-4 backdrop-blur-[2px]',
        zClass,
      )}
      onClick={() => closeRef.current?.()}
    >
      <div
        role="dialog"
        aria-modal="true"
        aria-label={ariaLabel}
        className={cn(
          'w-full rounded-[8px] border border-border bg-card p-5 shadow-2xl',
          WIDTH_CLS[maxWidth],
          className,
        )}
        onClick={e => e.stopPropagation()}
      >
        {children}
      </div>
    </div>
  )
}
