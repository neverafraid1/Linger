import { useEffect, useState, type InputHTMLAttributes, type ReactNode, type TextareaHTMLAttributes } from 'react'
import { commitNumericDraft, parseLiveIntegerDraft } from '../../lib/numericInput'
import { cn } from '../../lib/utils'

const baseControl =
  'w-full rounded-lg border border-line-strong bg-surface dark:bg-subtle px-3 text-[13.5px] text-ink placeholder:text-ink-faint transition-colors ' +
  'hover:border-ink-faint/60 focus:border-accent focus:outline-none focus:ring-2 focus:ring-accent/25 ' +
  'disabled:opacity-50 disabled:cursor-not-allowed'

export function Input({ className, ...props }: InputHTMLAttributes<HTMLInputElement>) {
  return <input className={cn(baseControl, 'h-9', className)} {...props} />
}

export interface NumericInputProps
  extends Omit<InputHTMLAttributes<HTMLInputElement>, 'type' | 'value' | 'onChange' | 'min' | 'max'> {
  value: number
  min: number
  max: number
  fallback?: number
  onValueChange: (value: number) => void
}

export function NumericInput({
  value,
  min,
  max,
  fallback = value,
  onValueChange,
  onBlur,
  onFocus,
  className,
  ...props
}: NumericInputProps) {
  const [draft, setDraft] = useState(() => String(value))
  const [focused, setFocused] = useState(false)

  useEffect(() => {
    if (!focused) setDraft(String(value))
  }, [value, focused])

  return (
    <input
      {...props}
      type="number"
      min={min}
      max={max}
      value={draft}
      className={cn(baseControl, 'h-9', className)}
      onFocus={event => {
        setFocused(true)
        onFocus?.(event)
      }}
      onChange={event => {
        const nextRaw = event.target.value
        setDraft(nextRaw)
        const parsed = parseLiveIntegerDraft(nextRaw, min, max)
        if (parsed !== null) onValueChange(parsed)
      }}
      onBlur={event => {
        setFocused(false)
        const committed = commitNumericDraft(draft, min, max, fallback)
        setDraft(String(committed))
        if (committed !== value) onValueChange(committed)
        onBlur?.(event)
      }}
    />
  )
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
