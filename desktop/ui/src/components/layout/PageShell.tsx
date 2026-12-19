import * as React from 'react'
import { cn } from '@/lib/utils'
import { useI18n } from '@/i18n'

/** Flush top toolbar band inside a page (42–46px rhythm matching compact rail shell). */
export function PageToolbar({ className, children, ...props }: React.ComponentProps<'div'>) {
  return (
    <div
      className={cn(
        'flex shrink-0 flex-wrap items-center gap-2 border-b border-border bg-side-bg/45 px-3.5 py-2 md:px-5',
        className,
      )}
      {...props}
    >
      {children}
    </div>
  )
}

export type SegmentedTabOption<T extends string> = {
  value: T
  label: React.ReactNode
  count?: number
  disabled?: boolean
}

/** Compact segmented switcher replacing scattered button tab bars. */
export function SegmentedTabs<T extends string>({
  value,
  onChange,
  options,
  className,
  size = 'sm',
}: {
  value: T
  onChange: (next: T) => void
  options: readonly SegmentedTabOption<T>[] | readonly [T, string][]
  className?: string
  size?: 'xs' | 'sm'
}) {
  const normalized: SegmentedTabOption<T>[] = options.map(opt =>
    Array.isArray(opt) ? { value: opt[0], label: opt[1] } : (opt as SegmentedTabOption<T>),
  )
  return (
    <div
      role="tablist"
      className={cn(
        'inline-flex max-w-full items-center gap-0.5 overflow-x-auto rounded-[6px] border border-border bg-side-bg p-0.5',
        className,
      )}
    >
      {normalized.map(opt => {
        const active = opt.value === value
        return (
          <button
            key={opt.value}
            type="button"
            role="tab"
            aria-selected={active}
            disabled={opt.disabled}
            onClick={() => onChange(opt.value)}
            className={cn(
              'inline-flex shrink-0 cursor-pointer items-center gap-1.5 whitespace-nowrap rounded-[4px] transition-colors disabled:pointer-events-none disabled:opacity-45',
              size === 'xs' ? 'px-2 py-0.5 text-[11px]' : 'px-2.5 py-1 text-xs',
              active
                ? 'bg-card font-medium text-ink shadow-xs'
                : 'text-subtle hover:text-ink2',
            )}
          >
            <span>{opt.label}</span>
            {opt.count !== undefined && (
              <span className="font-mono text-[10px] opacity-70 tabular-nums">{opt.count}</span>
            )}
          </button>
        )
      })}
    </div>
  )
}

/** Full-height Master-Detail workbench (responsive: list/detail swap on <md screens). */
export function SplitWorkbench({
  hasSelection,
  list,
  detail,
  emptyDetail,
  listClassName,
  detailClassName,
  className,
}: {
  hasSelection: boolean
  list: React.ReactNode
  detail: React.ReactNode
  emptyDetail?: React.ReactNode
  listClassName?: string
  detailClassName?: string
  className?: string
}) {
  const { t } = useI18n()
  return (
    <div className={cn('flex min-h-0 flex-1 overflow-hidden bg-background', className)}>
      <section
        className={cn(
          'flex min-h-0 flex-col border-r border-border bg-side-bg/50',
          hasSelection
            ? 'hidden md:flex md:w-[340px] md:shrink-0 lg:w-[372px]'
            : 'w-full shrink-0 md:w-[340px] lg:w-[372px]',
          listClassName,
        )}
      >
        {list}
      </section>
      <section
        className={cn(
          'min-h-0 min-w-0 flex-1 flex-col bg-background',
          hasSelection ? 'flex' : 'hidden md:flex',
          detailClassName,
        )}
      >
        {hasSelection ? detail : (
          emptyDetail ?? (
            <div className="flex flex-1 flex-col items-center justify-center p-8 text-center text-subtle">
              <div className="max-w-sm rounded-[8px] border border-border bg-card/60 px-6 py-5">
                <p className="m-0 text-[13px] font-medium text-ink">{t('common.selectItemHint')}</p>
              </div>
            </div>
          )
        )}
      </section>
    </div>
  )
}

/** Dense hairline row with 2px left selection rail matching list rhythm. */
export function FlushRow({
  selected,
  onSelect,
  className,
  children,
  id,
}: {
  selected?: boolean
  onSelect: () => void
  className?: string
  children: React.ReactNode
  id?: string
}) {
  return (
    <div
      id={id}
      role="button"
      tabIndex={0}
      onClick={onSelect}
      onKeyDown={e => {
        if (e.key === 'Enter' || e.key === ' ') {
          e.preventDefault()
          onSelect()
        }
      }}
      className={cn(
        'min-w-0 cursor-pointer overflow-hidden border-l-2 px-3.5 py-2.5 transition-colors focus-visible:outline-2 focus-visible:outline-offset-[-2px] focus-visible:outline-primary',
        selected
          ? 'border-l-primary bg-card2/85'
          : 'border-l-transparent hover:bg-card2/45',
        className,
      )}
    >
      {children}
    </div>
  )
}

export type MetricItem = {
  label: string
  value: React.ReactNode
  hint?: React.ReactNode
  href?: string
  tone?: 'default' | 'accent' | 'warning' | 'danger' | 'success'
}

const METRIC_TONE: Record<NonNullable<MetricItem['tone']>, string> = {
  default: 'text-ink',
  accent: 'text-primary',
  warning: 'text-warning',
  danger: 'text-destructive',
  success: 'text-success',
}

/** Compact divided hairline metric strip (replaces multi-box stat grids). */
export function MetricStrip({
  items,
  className,
}: {
  items: MetricItem[]
  className?: string
}) {
  return (
    <div
      className={cn(
        'grid overflow-hidden rounded-[8px] border border-border bg-card divide-y divide-border sm:grid-flow-col sm:auto-cols-fr sm:divide-x sm:divide-y-0',
        className,
      )}
    >
      {items.map((it, i) => {
        const inner = (
          <>
            <div className={cn('font-mono text-[17px] font-semibold tracking-tight tabular-nums', METRIC_TONE[it.tone ?? 'default'])}>
              {it.value}
            </div>
            <div className="mt-0.5 flex items-center justify-between gap-2 text-[11px] text-subtle">
              <span>{it.label}</span>
              {it.hint && <span className="truncate font-mono text-[10px]">{it.hint}</span>}
            </div>
          </>
        )
        return it.href ? (
          <a
            key={i}
            href={it.href}
            className="block min-w-0 px-3.5 py-2.5 text-left transition-colors hover:bg-card2/50"
          >
            {inner}
          </a>
        ) : (
          <div key={i} className="min-w-0 px-3.5 py-2.5">
            {inner}
          </div>
        )
      })}
    </div>
  )
}

/** Section heading + hairline-divided card container (settings, governance, rules). */
export function SectionBlock({
  title,
  description,
  actions,
  children,
  className,
  bodyClassName,
  padded = false,
}: {
  title: React.ReactNode
  description?: React.ReactNode
  actions?: React.ReactNode
  children: React.ReactNode
  className?: string
  bodyClassName?: string
  padded?: boolean
}) {
  return (
    <section className={cn('space-y-2', className)}>
      <div className="flex flex-wrap items-baseline justify-between gap-2 px-0.5">
        <div className="min-w-0 flex-1">
          <h2 className="m-0 text-[13.5px] font-semibold tracking-tight text-ink [overflow-wrap:anywhere]">{title}</h2>
          {description && <p className="mt-0.5 mb-0 text-[11.5px] text-subtle [overflow-wrap:anywhere]">{description}</p>}
        </div>
        {actions && <div className="flex shrink-0 flex-wrap items-center gap-1.5">{actions}</div>}
      </div>
      <div
        className={cn(
          'overflow-hidden rounded-[8px] border border-border bg-card',
          padded ? 'p-4' : 'divide-y divide-border',
          bodyClassName,
        )}
      >
        {children}
      </div>
    </section>
  )
}

/** Left label/description + right control row for Settings & forms. */
export function SettingRow({
  title,
  description,
  children,
  className,
  stackOnMobile = true,
}: {
  title: React.ReactNode
  description?: React.ReactNode
  children: React.ReactNode
  className?: string
  stackOnMobile?: boolean
}) {
  return (
    <div
      className={cn(
        'flex justify-between gap-3 px-4 py-3 text-xs',
        stackOnMobile ? 'flex-col sm:flex-row sm:items-center' : 'flex-row items-center',
        className,
      )}
    >
      <div className="min-w-0 flex-1">
        <div className="text-[12.5px] font-medium text-ink">{title}</div>
        {description && <div className="mt-0.5 text-[11.5px] leading-relaxed text-subtle">{description}</div>}
      </div>
      <div className={cn('shrink-0', stackOnMobile && 'sm:max-w-[56%]')}>
        {children}
      </div>
    </div>
  )
}
