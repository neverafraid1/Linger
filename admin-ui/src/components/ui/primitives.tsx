import type { ComponentType, ReactNode } from 'react'
import { AlertCircle, CheckCircle2, ChevronLeft, ChevronRight, Info, LoaderCircle } from 'lucide-react'
import { cn } from '../../lib/utils'
import { Button } from './button'

type BadgeTone = 'neutral' | 'accent' | 'success' | 'warning' | 'danger'

const badgeClasses: Record<BadgeTone, string> = {
  neutral: 'bg-subtle text-ink-muted border border-line',
  accent: 'bg-accent-soft text-accent',
  success: 'bg-success-soft text-success',
  warning: 'bg-warning-soft text-warning',
  danger: 'bg-danger-soft text-danger',
}

export function Badge({
  tone = 'neutral',
  className,
  children,
}: {
  tone?: BadgeTone
  className?: string
  children: ReactNode
}) {
  return (
    <span
      className={cn(
        'inline-flex items-center gap-1 rounded-full px-2 py-0.5 text-[11.5px] font-medium leading-tight tabular-nums',
        badgeClasses[tone],
        className,
      )}
    >
      {children}
    </span>
  )
}

export function Card({ className, children }: { className?: string; children: ReactNode }) {
  return (
    <div className={cn('rounded-xl border border-line bg-surface shadow-2xs', className)}>
      {children}
    </div>
  )
}

export function StatCard({
  label, value, icon: Icon,
}: {
  label: string
  value: string
  icon: ComponentType<{ className?: string }>
}) {
  return (
    <Card className="flex items-center justify-between p-4">
      <div>
        <div className="text-xs text-ink-muted">{label}</div>
        <div className="mt-1 text-2xl font-bold tracking-tight text-ink tabular-nums">{value}</div>
      </div>
      <div className="flex h-9 w-9 items-center justify-center rounded-lg bg-accent-soft text-accent">
        <Icon className="h-4 w-4" />
      </div>
    </Card>
  )
}

export function SectionCard({
  title,
  icon,
  action,
  className,
  bodyClassName,
  children,
}: {
  title: string
  icon?: ReactNode
  action?: ReactNode
  className?: string
  bodyClassName?: string
  children: ReactNode
}) {
  return (
    <section className={cn('rounded-xl border border-line bg-surface shadow-2xs overflow-hidden', className)}>
      <header className="flex items-center justify-between gap-3 border-b border-line px-5 py-3.5">
        <h2 className="flex items-center gap-2 text-[14px] font-semibold text-ink">
          {icon && <span className="text-ink-muted">{icon}</span>}
          <span>{title}</span>
        </h2>
        {action}
      </header>
      <div className={cn('p-5', bodyClassName)}>{children}</div>
    </section>
  )
}

export function PageHeader({
  title,
  count,
  actions,
  className,
}: {
  title: string
  count?: number
  actions?: ReactNode
  className?: string
}) {
  return (
    <div className={cn('mb-5 flex flex-wrap items-center justify-between gap-3', className)}>
      <div className="flex items-center gap-2.5 min-w-0">
        <h1 className="text-[20px] font-semibold tracking-tight text-ink truncate">{title}</h1>
        {count !== undefined && <Badge>{count}</Badge>}
      </div>
      {actions && <div className="flex items-center gap-2 flex-wrap">{actions}</div>}
    </div>
  )
}

export function AlertBanner({
  tone = 'error',
  className,
  action,
  children,
}: {
  tone?: 'error' | 'success' | 'info'
  className?: string
  action?: ReactNode
  children: ReactNode
}) {
  const styles =
    tone === 'success'
      ? 'bg-success-soft text-success border-success/20'
      : tone === 'info'
        ? 'bg-accent-soft text-accent border-accent/20'
        : 'bg-danger-soft text-danger border-danger/20'
  return (
    <div className={cn('mb-4 flex items-center justify-between gap-3 rounded-lg border px-3.5 py-2.5 text-[13px]', styles, className)}>
      <div className="flex items-center gap-2 min-w-0">
        {tone === 'success' ? (
          <CheckCircle2 className="h-4 w-4 shrink-0" />
        ) : tone === 'info' ? (
          <Info className="h-4 w-4 shrink-0" />
        ) : (
          <AlertCircle className="h-4 w-4 shrink-0" />
        )}
        <span className="min-w-0 break-words">{children}</span>
      </div>
      {action}
    </div>
  )
}

export function EmptyState({
  icon,
  title,
  action,
  compact,
}: {
  icon: ReactNode
  title: string
  action?: ReactNode
  compact?: boolean
}) {
  return (
    <div className={cn('flex flex-col items-center justify-center text-center gap-2.5', compact ? 'py-10 px-4' : 'py-16 px-6')}>
      <div className="flex h-11 w-11 items-center justify-center rounded-xl bg-subtle text-ink-faint">
        {icon}
      </div>
      <div className="text-sm font-medium text-ink-muted">{title}</div>
      {action && <div className="mt-1">{action}</div>}
    </div>
  )
}

export function LoadingState({ label = '加载中...' }: { label?: string }) {
  return (
    <div className="flex items-center justify-center gap-2 py-16 text-sm text-ink-muted">
      <LoaderCircle className="h-4 w-4 animate-spin text-accent" />
      <span>{label}</span>
    </div>
  )
}

interface SectionNavItem<T extends string> {
  id: T
  label: string
  icon: ComponentType<{ className?: string }>
}

export function SectionNav<T extends string>({
  items,
  value,
  onChange,
}: {
  items: ReadonlyArray<SectionNavItem<T>>
  value: T
  onChange: (next: T) => void
}) {
  return (
    <nav className="flex lg:flex-col gap-1 overflow-x-auto pb-2 lg:pb-0 lg:sticky lg:top-0 border-b lg:border-b-0 border-line">
      {items.map(item => {
        const Icon = item.icon
        const active = value === item.id
        return (
          <button
            key={item.id}
            type="button"
            onClick={() => onChange(item.id)}
            className={cn(
              'flex h-9 shrink-0 items-center gap-2.5 rounded-lg px-3 text-[13.5px] font-medium transition-colors',
              active
                ? 'bg-accent-soft text-accent font-semibold'
                : 'text-ink-muted hover:bg-subtle hover:text-ink',
            )}
          >
            <Icon className="h-4 w-4 shrink-0" />
            <span>{item.label}</span>
          </button>
        )
      })}
    </nav>
  )
}

export function Pagination({
  page,
  totalPages,
  total,
  disabled,
  onChange,
}: {
  page: number
  totalPages: number
  total?: number
  disabled?: boolean
  onChange: (page: number) => void
}) {
  if (totalPages <= 1) return null
  return (
    <div className="mt-4 flex items-center justify-between gap-3 text-xs text-ink-muted tabular-nums">
      <span>{total !== undefined ? `共 ${total} 项` : ''}</span>
      <div className="flex items-center gap-2">
        <Button variant="secondary" size="sm" disabled={page <= 0 || disabled} onClick={() => onChange(page - 1)}>
          <ChevronLeft className="h-3.5 w-3.5" />
          上一页
        </Button>
        <span className="px-1.5">
          {page + 1} / {totalPages}
        </span>
        <Button variant="secondary" size="sm" disabled={page >= totalPages - 1 || disabled} onClick={() => onChange(page + 1)}>
          下一页
          <ChevronRight className="h-3.5 w-3.5" />
        </Button>
      </div>
    </div>
  )
}
