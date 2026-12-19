import * as React from 'react'
import { cn } from '@/lib/utils'

function Input({
  className,
  type,
  uiSize = 'default',
  ...props
}: React.ComponentProps<'input'> & { uiSize?: 'sm' | 'default' }) {
  return (
    <input
      type={type}
      data-slot="input"
      className={cn(
        'flex w-full min-w-0 rounded-[6px] border border-border bg-background text-foreground',
        uiSize === 'sm' ? 'h-7 px-2 text-xs' : 'h-8 px-2.5 text-[12.5px]',
        'placeholder:text-subtle transition-colors',
        'focus-visible:border-primary/50 focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-primary/40',
        'disabled:cursor-not-allowed disabled:opacity-45',
        className,
      )}
      {...props}
    />
  )
}

function Textarea({ className, ...props }: React.ComponentProps<'textarea'>) {
  return (
    <textarea
      data-slot="textarea"
      className={cn(
        'flex w-full rounded-[6px] border border-border bg-background px-2.5 py-1.5 text-[12.5px] text-foreground',
        'placeholder:text-subtle transition-colors',
        'focus-visible:border-primary/50 focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-primary/40',
        'disabled:cursor-not-allowed disabled:opacity-45',
        className,
      )}
      {...props}
    />
  )
}

function Skeleton({ className, ...props }: React.ComponentProps<'div'>) {
  return <div data-slot="skeleton" className={cn('animate-pulse rounded-[6px] bg-muted', className)} {...props} />
}

function Separator({ className, vertical = false, ...props }: React.ComponentProps<'div'> & { vertical?: boolean }) {
  return (
    <div
      role="separator"
      aria-orientation={vertical ? 'vertical' : 'horizontal'}
      className={cn('bg-border shrink-0', vertical ? 'w-px self-stretch' : 'h-px w-full', className)}
      {...props}
    />
  )
}

export { Input, Textarea, Skeleton, Separator }
