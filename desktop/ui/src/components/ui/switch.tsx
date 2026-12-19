import * as React from 'react'
import { Check } from 'lucide-react'
import { cn } from '@/lib/utils'

export function Switch({
  checked,
  onCheckedChange,
  disabled,
  className,
  'aria-label': ariaLabel,
  id,
}: {
  checked: boolean
  onCheckedChange: (next: boolean) => void
  disabled?: boolean
  className?: string
  'aria-label'?: string
  id?: string
}) {
  return (
    <button
      id={id}
      type="button"
      role="switch"
      aria-checked={checked}
      aria-label={ariaLabel}
      disabled={disabled}
      onClick={() => onCheckedChange(!checked)}
      className={cn(
        'relative inline-flex h-[18px] w-8 shrink-0 cursor-pointer items-center rounded-full border transition-colors',
        'focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-primary disabled:cursor-not-allowed disabled:opacity-45',
        checked ? 'border-primary bg-primary' : 'border-line-strong bg-card2',
        className,
      )}
    >
      <span
        className={cn(
          'pointer-events-none block size-3.5 rounded-full bg-white shadow-xs transition-transform',
          checked ? 'translate-x-[15px]' : 'translate-x-[1px]',
        )}
      />
    </button>
  )
}

export function Checkbox({
  checked,
  onCheckedChange,
  disabled,
  label,
  className,
  'aria-label': ariaLabel,
}: {
  checked: boolean
  onCheckedChange: (next: boolean) => void
  disabled?: boolean
  label?: React.ReactNode
  className?: string
  'aria-label'?: string
}) {
  const box = (
    <button
      type="button"
      role="checkbox"
      aria-checked={checked}
      aria-label={ariaLabel ?? (typeof label === 'string' ? label : undefined)}
      disabled={disabled}
      onClick={() => onCheckedChange(!checked)}
      className={cn(
        'inline-flex size-4 shrink-0 cursor-pointer items-center justify-center rounded-[4px] border transition-colors',
        'focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-primary disabled:cursor-not-allowed disabled:opacity-45',
        checked
          ? 'border-primary bg-primary text-primary-foreground'
          : 'border-line-strong bg-background hover:border-primary/60',
        !label && className,
      )}
    >
      {checked && <Check className="size-3 stroke-[2.5]" aria-hidden="true" />}
    </button>
  )
  if (!label) return box
  return (
    <label className={cn('inline-flex cursor-pointer items-center gap-2 text-xs text-ink2 select-none', disabled && 'cursor-not-allowed opacity-50', className)}>
      {box}
      <span>{label}</span>
    </label>
  )
}
