import type { InputHTMLAttributes, ReactNode, TextareaHTMLAttributes } from 'react'
import { cn } from '../../lib/utils'

const baseControl =
  'w-full rounded-lg border border-line-strong bg-surface dark:bg-subtle px-3 text-[13.5px] text-ink placeholder:text-ink-faint transition-colors ' +
  'hover:border-ink-faint/60 focus:border-accent focus:outline-none focus:ring-2 focus:ring-accent/25 ' +
  'disabled:opacity-50 disabled:cursor-not-allowed'

export function Input({ className, ...props }: InputHTMLAttributes<HTMLInputElement>) {
  return <input className={cn(baseControl, 'h-9', className)} {...props} />
}

export function Textarea({ className, ...props }: TextareaHTMLAttributes<HTMLTextAreaElement>) {
  return <textarea className={cn(baseControl, 'min-h-[84px] py-2 leading-relaxed resize-y', className)} {...props} />
}

export function Field({
  label,
  hint,
  hintTone = 'muted',
  className,
  children,
}: {
  label?: string
  hint?: string
  hintTone?: 'muted' | 'success' | 'danger'
  className?: string
  children: ReactNode
}) {
  return (
    <div className={cn('space-y-1.5', className)}>
      {label && <label className="block text-[13px] font-medium text-ink">{label}</label>}
      {children}
      {hint && (
        <p
          className={cn(
            'text-xs leading-snug',
            hintTone === 'success'
              ? 'text-success'
              : hintTone === 'danger'
                ? 'text-danger'
                : 'text-ink-faint',
          )}
        >
          {hint}
        </p>
      )}
    </div>
  )
}
