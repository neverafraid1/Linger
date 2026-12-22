import * as DialogPrimitive from '@radix-ui/react-dialog'
import { X } from 'lucide-react'
import type { ReactNode } from 'react'
import { cn } from '../../lib/utils'

export const Dialog = DialogPrimitive.Root
export const DialogTrigger = DialogPrimitive.Trigger
export const DialogClose = DialogPrimitive.Close

export function DialogContent({
  className,
  children,
  hideClose,
  anchor = 'center',
  elevated = false,
  onInteractOutside,
}: {
  className?: string
  children: ReactNode
  hideClose?: boolean
  anchor?: 'center' | 'top'
  elevated?: boolean
  onInteractOutside?: (event: Event) => void
}) {
  return (
    <DialogPrimitive.Portal>
      <DialogPrimitive.Overlay
        className={cn(
          'dialog-overlay-anim fixed inset-0 bg-slate-950/65 backdrop-blur-[3px]',
          elevated ? 'z-[500]' : 'z-[300]',
        )}
      />
      <DialogPrimitive.Content
        aria-describedby={undefined}
        onInteractOutside={onInteractOutside}
        className={cn(
          anchor === 'top'
            ? 'dialog-content-top-anim fixed left-1/2 top-[10vh] w-[min(520px,calc(100vw-32px))] max-h-[82vh] -translate-x-1/2'
            : 'dialog-content-anim fixed left-1/2 top-1/2 w-[min(520px,calc(100vw-32px))] max-h-[90vh] -translate-x-1/2 -translate-y-1/2',
          elevated ? 'z-[510]' : 'z-[310]',
          'overflow-y-auto rounded-2xl border border-line-strong bg-surface p-6 text-ink shadow-2xl focus:outline-none',
          className,
        )}
      >
        {children}
        {!hideClose && (
          <DialogPrimitive.Close
            aria-label="关闭"
            className="absolute right-4 top-4 z-10 inline-flex h-8 w-8 items-center justify-center rounded-lg bg-surface/80 text-ink-muted backdrop-blur-xs transition-colors hover:bg-subtle hover:text-ink focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-accent/40"
          >
            <X className="h-4 w-4" />
          </DialogPrimitive.Close>
        )}
      </DialogPrimitive.Content>
    </DialogPrimitive.Portal>
  )
}

export function DialogHeader({ className, children }: { className?: string; children: ReactNode }) {
  return <div className={cn('mb-4 pr-8 space-y-1', className)}>{children}</div>
}

export function DialogTitle({ className, children }: { className?: string; children: ReactNode }) {
  return (
    <DialogPrimitive.Title className={cn('text-base font-semibold tracking-tight text-ink', className)}>
      {children}
    </DialogPrimitive.Title>
  )
}

export function DialogDescription({ className, children }: { className?: string; children: ReactNode }) {
  return (
    <DialogPrimitive.Description className={cn('text-[13px] text-ink-muted leading-relaxed', className)}>
      {children}
    </DialogPrimitive.Description>
  )
}

export function DialogFooter({ className, children }: { className?: string; children: ReactNode }) {
  return (
    <div className={cn('mt-6 flex items-center justify-end gap-2', className)}>
      {children}
    </div>
  )
}
