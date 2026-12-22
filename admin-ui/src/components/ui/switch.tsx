import * as SwitchPrimitive from '@radix-ui/react-switch'
import { cn } from '../../lib/utils'

export function Switch({
  checked,
  onCheckedChange,
  disabled,
  id,
  'aria-label': ariaLabel,
}: {
  checked: boolean
  onCheckedChange: (checked: boolean) => void
  disabled?: boolean
  id?: string
  'aria-label'?: string
}) {
  return (
    <SwitchPrimitive.Root
      id={id}
      aria-label={ariaLabel}
      checked={checked}
      onCheckedChange={onCheckedChange}
      disabled={disabled}
      className={cn(
        'peer inline-flex h-[22px] w-10 shrink-0 items-center rounded-full border border-transparent transition-colors',
        'bg-muted-bg data-[state=checked]:bg-sky-500',
        'focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-accent/40',
        'disabled:opacity-45 disabled:cursor-not-allowed',
      )}
    >
      <SwitchPrimitive.Thumb
        className={cn(
          'pointer-events-none block h-4 w-4 rounded-full bg-white shadow-sm transition-transform',
          'translate-x-[3px] data-[state=checked]:translate-x-[20px]',
        )}
      />
    </SwitchPrimitive.Root>
  )
}

export function SwitchRow({
  label,
  hint,
  danger,
  checked,
  onCheckedChange,
  disabled,
}: {
  label: string
  hint?: string
  danger?: boolean
  checked: boolean
  onCheckedChange: (checked: boolean) => void
  disabled?: boolean
}) {
  return (
    <div className="flex items-center justify-between gap-4 py-3 first:pt-0 last:pb-0 border-b border-line last:border-b-0">
      <div className="min-w-0 flex-1">
        <div className={cn('text-[13.5px] font-medium', danger ? 'text-danger' : 'text-ink')}>
          {label}
        </div>
        {hint && (
          <div className={cn('mt-0.5 text-xs leading-snug', danger ? 'text-danger/80' : 'text-ink-faint')}>
            {hint}
          </div>
        )}
      </div>
      <Switch checked={checked} onCheckedChange={onCheckedChange} disabled={disabled} aria-label={label} />
    </div>
  )
}
