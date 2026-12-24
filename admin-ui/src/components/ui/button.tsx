import type { ButtonHTMLAttributes, MouseEventHandler } from 'react'
import { RefreshCw, Trash2 } from 'lucide-react'
import { cn } from '../../lib/utils'

type ButtonVariant = 'primary' | 'secondary' | 'ghost' | 'danger' | 'danger-subtle' | 'link'
type ButtonSize = 'sm' | 'md' | 'icon' | 'icon-sm'

const variantClasses: Record<ButtonVariant, string> = {
  primary:
    'bg-sky-600 text-white hover:bg-sky-500 active:bg-sky-700 dark:bg-sky-500 dark:text-slate-950 dark:hover:bg-sky-400 font-semibold shadow-xs',
  secondary:
    'bg-subtle text-ink border border-line-strong hover:bg-muted-bg',
  ghost:
    'bg-transparent text-ink-muted hover:bg-subtle hover:text-ink',
  danger:
    'bg-red-600 text-white hover:bg-red-500 font-semibold shadow-xs',
  'danger-subtle':
    'bg-danger-soft text-danger hover:bg-red-500/20',
  link:
    'bg-transparent text-accent hover:text-accent-hover h-auto px-1.5 py-0.5',
}

const sizeClasses: Record<ButtonSize, string> = {
  sm: 'h-8 px-3 text-xs rounded-md',
  md: 'h-9 px-3.5 text-[13px] rounded-lg',
  icon: 'h-8 w-8 p-0 rounded-lg',
  'icon-sm': 'h-7 w-7 p-0 rounded-md',
}

interface ButtonProps extends ButtonHTMLAttributes<HTMLButtonElement> {
  variant?: ButtonVariant
  size?: ButtonSize
}

export function Button({
  variant = 'secondary',
  size = 'md',
  className,
  type = 'button',
  ...props
}: ButtonProps) {
  return (
    <button
      type={type}
      className={cn(
        'inline-flex items-center justify-center gap-1.5 whitespace-nowrap font-medium select-none transition-colors',
        'focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-accent/40',
        'disabled:opacity-45 disabled:pointer-events-none',
        variantClasses[variant],
        sizeClasses[size],
        className,
      )}
      {...props}
    />
  )
}

export function RefreshButton({
  onClick, spinning, disabled, variant = 'secondary',
}: {
  onClick: MouseEventHandler<HTMLButtonElement>
  spinning?: boolean
  disabled?: boolean
  variant?: 'secondary' | 'ghost'
}) {
  return (
    <Button variant={variant} size="sm" onClick={onClick} disabled={disabled}>
      <RefreshCw className={cn('h-3.5 w-3.5', spinning && 'animate-spin')} />
      刷新
    </Button>
  )
}

export function DeleteIconButton({
  onClick, title, disabled,
}: {
  onClick: MouseEventHandler<HTMLButtonElement>
  title?: string
  disabled?: boolean
}) {
  return (
    <Button
      variant="ghost"
      size="icon-sm"
      className="hover:text-danger hover:bg-danger-soft"
      title={title}
      onClick={onClick}
      disabled={disabled}
    >
      <Trash2 className="h-3.5 w-3.5" />
    </Button>
  )
}
