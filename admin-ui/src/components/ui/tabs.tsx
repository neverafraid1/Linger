import * as TabsPrimitive from '@radix-ui/react-tabs'
import type { ReactNode } from 'react'
import { cn } from '../../lib/utils'

export const Tabs = TabsPrimitive.Root

export function TabsList({ className, children }: { className?: string; children: ReactNode }) {
  return (
    <TabsPrimitive.List
      className={cn('flex items-center gap-1 border-b border-line overflow-x-auto', className)}
    >
      {children}
    </TabsPrimitive.List>
  )
}

export function TabsTrigger({
  value,
  className,
  children,
}: {
  value: string
  className?: string
  children: ReactNode
}) {
  return (
    <TabsPrimitive.Trigger
      value={value}
      className={cn(
        'relative inline-flex h-9 items-center gap-1.5 whitespace-nowrap px-3 text-[13px] font-medium text-ink-muted transition-colors',
        'hover:text-ink data-[state=active]:text-accent data-[state=active]:font-semibold',
        'after:absolute after:inset-x-0 after:bottom-0 after:h-[2px] after:rounded-full after:bg-transparent data-[state=active]:after:bg-accent',
        'focus-visible:outline-none',
        className,
      )}
    >
      {children}
    </TabsPrimitive.Trigger>
  )
}

export function TabsContent({
  value,
  className,
  children,
}: {
  value: string
  className?: string
  children: ReactNode
}) {
  return (
    <TabsPrimitive.Content value={value} className={cn('focus:outline-none', className)}>
      {children}
    </TabsPrimitive.Content>
  )
}
