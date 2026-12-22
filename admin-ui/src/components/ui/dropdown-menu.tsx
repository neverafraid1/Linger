import * as DropdownPrimitive from '@radix-ui/react-dropdown-menu'
import type { ReactNode } from 'react'
import { cn } from '../../lib/utils'

export const DropdownMenu = DropdownPrimitive.Root
export const DropdownMenuTrigger = DropdownPrimitive.Trigger

export function DropdownMenuContent({
  className,
  align = 'end',
  sideOffset = 6,
  children,
}: {
  className?: string
  align?: 'start' | 'center' | 'end'
  sideOffset?: number
  children: ReactNode
}) {
  return (
    <DropdownPrimitive.Portal>
      <DropdownPrimitive.Content
        align={align}
        sideOffset={sideOffset}
        className={cn(
          'popover-anim z-[450] min-w-[184px] rounded-xl border border-line-strong bg-surface p-1.5 text-ink shadow-xl focus:outline-none',
          className,
        )}
      >
        {children}
      </DropdownPrimitive.Content>
    </DropdownPrimitive.Portal>
  )
}

export function DropdownMenuItem({
  className,
  danger,
  disabled,
  onSelect,
  children,
}: {
  className?: string
  danger?: boolean
  disabled?: boolean
  onSelect?: () => void
  children: ReactNode
}) {
  return (
    <DropdownPrimitive.Item
      disabled={disabled}
      onSelect={onSelect}
      className={cn(
        'flex cursor-pointer select-none items-center gap-2 rounded-lg px-2.5 py-2 text-[13px] outline-none transition-colors',
        danger
          ? 'text-danger data-[highlighted]:bg-danger-soft'
          : 'text-ink data-[highlighted]:bg-subtle',
        'data-[disabled]:opacity-40 data-[disabled]:pointer-events-none',
        className,
      )}
    >
      {children}
    </DropdownPrimitive.Item>
  )
}

export function DropdownMenuSeparator() {
  return <DropdownPrimitive.Separator className="my-1 h-px bg-line" />
}

export function DropdownMenuLabel({ className, children }: { className?: string; children: ReactNode }) {
  return (
    <DropdownPrimitive.Label className={cn('px-2.5 py-1.5 text-xs text-ink-muted', className)}>
      {children}
    </DropdownPrimitive.Label>
  )
}
