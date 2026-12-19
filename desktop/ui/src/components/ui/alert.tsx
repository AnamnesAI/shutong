import * as React from 'react'
import { AlertCircle, AlertTriangle, CheckCircle2, Info, X } from 'lucide-react'
import { cva, type VariantProps } from 'class-variance-authority'
import { cn } from '@/lib/utils'
import { useI18n } from '@/i18n'

const alertVariants = cva(
  'flex items-start gap-2 rounded-[6px] border px-3 py-2 text-xs leading-relaxed',
  {
    variants: {
      variant: {
        info: 'border-primary/25 bg-accent text-primary',
        success: 'border-success/30 bg-success/10 text-success',
        warning: 'border-warning/35 bg-warning/10 text-warning',
        error: 'border-destructive/35 bg-destructive/10 text-destructive',
      },
    },
    defaultVariants: { variant: 'info' },
  },
)

const ICONS = {
  info: Info,
  success: CheckCircle2,
  warning: AlertTriangle,
  error: AlertCircle,
} as const

export function InlineAlert({
  variant = 'info',
  children,
  action,
  onDismiss,
  className,
  role,
}: {
  variant?: NonNullable<VariantProps<typeof alertVariants>['variant']>
  children: React.ReactNode
  action?: React.ReactNode
  onDismiss?: () => void
  className?: string
  role?: string
}) {
  const { t } = useI18n()
  if (!children) return null
  const IconComp = ICONS[variant]
  return (
    <div role={role ?? (variant === 'error' ? 'alert' : 'status')} className={cn(alertVariants({ variant }), className)}>
      <IconComp className="mt-0.5 size-3.5 shrink-0" aria-hidden="true" />
      <div className="min-w-0 flex-1 [overflow-wrap:anywhere]">{children}</div>
      {action && <div className="shrink-0">{action}</div>}
      {onDismiss && (
        <button
          type="button"
          aria-label={t('common.closeAlert')}
          onClick={onDismiss}
          className="-mr-1 rounded-[4px] p-0.5 opacity-75 transition-opacity hover:opacity-100 cursor-pointer"
        >
          <X className="size-3.5" />
        </button>
      )}
    </div>
  )
}
