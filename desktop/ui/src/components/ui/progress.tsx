import { cn } from '@/lib/utils'

export function Progress({
  value = 0,
  indeterminate = false,
  className,
}: {
  value?: number
  indeterminate?: boolean
  className?: string
}) {
  const clamped = Math.max(0, Math.min(100, Number.isFinite(value) ? value : 0))
  return (
    <div
      role="progressbar"
      aria-valuenow={indeterminate ? undefined : Math.round(clamped)}
      aria-valuemin={0}
      aria-valuemax={100}
      className={cn('h-1.5 w-full overflow-hidden rounded-full bg-card2', className)}
    >
      <div
        className={cn(
          'h-full rounded-full bg-primary transition-[width] duration-200',
          indeterminate && 'w-1/3 animate-pulse',
        )}
        style={indeterminate ? undefined : { width: `${clamped}%` }}
      />
    </div>
  )
}
