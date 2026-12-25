import * as SelectPrimitive from '@radix-ui/react-select'
import { Check, ChevronDown } from 'lucide-react'
import { cn } from '../../lib/utils'

const EMPTY_SENTINEL = '__linlang_empty__'

interface SelectOption {
  value: string
  label: string
  disabled?: boolean
}

export function Select({
  value,
  onValueChange,
  options,
  placeholder = '请选择',
  disabled,
  className,
  'aria-label': ariaLabel,
}: {
  value: string
  onValueChange: (value: string) => void
  options: SelectOption[]
  placeholder?: string
  disabled?: boolean
  className?: string
  'aria-label'?: string
}) {
  const internalValue = value === '' ? EMPTY_SENTINEL : value
  const normalizedOptions = value !== '' && !options.some(option => option.value === value)
    ? [{ value, label: value }, ...options]
    : options

  return (
    <SelectPrimitive.Root
      value={internalValue}
      onValueChange={next => onValueChange(next === EMPTY_SENTINEL ? '' : next)}
      disabled={disabled}
    >
      <SelectPrimitive.Trigger
        aria-label={ariaLabel}
        className={cn(
          'inline-flex h-9 w-full items-center justify-between gap-2 rounded-lg border border-line-strong bg-surface dark:bg-subtle px-3 text-[13.5px] text-ink transition-colors',
          'hover:border-ink-faint/60 focus:border-accent focus:outline-none focus:ring-2 focus:ring-accent/25',
          'disabled:pointer-events-none disabled:opacity-50 disabled:cursor-not-allowed',
          className,
        )}
      >
        <span className="truncate">
          <SelectPrimitive.Value placeholder={placeholder} />
        </span>
        <SelectPrimitive.Icon asChild>
          <ChevronDown className="h-4 w-4 shrink-0 text-ink-faint" />
        </SelectPrimitive.Icon>
      </SelectPrimitive.Trigger>

      <SelectPrimitive.Portal>
        <SelectPrimitive.Content
          position="popper"
          sideOffset={5}
          className={cn(
            'popover-anim z-[450] max-h-72 min-w-[var(--radix-select-trigger-width)] overflow-hidden rounded-xl border border-line-strong bg-surface p-1 text-ink shadow-xl',
          )}
        >
          <SelectPrimitive.Viewport className="max-h-64 overflow-y-auto">
            {normalizedOptions.map(option => {
              const itemVal = option.value === '' ? EMPTY_SENTINEL : option.value
              return (
                <SelectPrimitive.Item
                  key={itemVal}
                  value={itemVal}
                  disabled={option.disabled}
                  className={cn(
                    'relative flex w-full cursor-pointer select-none items-center rounded-lg py-1.5 pl-8 pr-3 text-[13px] text-ink outline-none',
                    'data-[highlighted]:bg-subtle data-[state=checked]:text-accent data-[state=checked]:font-medium',
                    'data-[disabled]:opacity-40 data-[disabled]:pointer-events-none',
                  )}
                >
                  <span className="absolute left-2.5 flex h-3.5 w-3.5 items-center justify-center">
                    <SelectPrimitive.ItemIndicator>
                      <Check className="h-3.5 w-3.5 text-accent" />
                    </SelectPrimitive.ItemIndicator>
                  </span>
                  <SelectPrimitive.ItemText>{option.label}</SelectPrimitive.ItemText>
                </SelectPrimitive.Item>
              )
            })}
          </SelectPrimitive.Viewport>
        </SelectPrimitive.Content>
      </SelectPrimitive.Portal>
    </SelectPrimitive.Root>
  )
}
