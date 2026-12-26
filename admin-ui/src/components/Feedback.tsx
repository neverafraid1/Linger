import {
  createContext,
  useCallback,
  useContext,
  useMemo,
  useRef,
  useState,
  type FormEvent,
  type ReactNode,
} from 'react'
import { Toaster, toast as sonnerToast } from 'sonner'
import { Button } from './ui/button'
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from './ui/dialog'
import { Field, Input } from './ui/input'

interface ConfirmOptions {
  title: string
  description?: string
  confirmLabel?: string
  danger?: boolean
}

interface DeleteOptions extends Pick<ConfirmOptions, 'title' | 'description'> {
  errorMessage?: string
  remove: () => Promise<unknown>
  onSuccess: () => void
}

interface PromptOptions {
  title: string
  label?: string
  defaultValue?: string
  confirmLabel?: string
}

interface FeedbackContextValue {
  toast: {
    success: (message: string) => void
    error: (message: string) => void
    exception: (error: unknown, fallback: string) => void
    info: (message: string) => void
  }
  confirm: (options: ConfirmOptions) => Promise<boolean>
  confirmDelete: (options: DeleteOptions) => Promise<void>
  prompt: (options: PromptOptions) => Promise<string | null>
}

const FeedbackContext = createContext<FeedbackContextValue | null>(null)

export function useFeedback(): FeedbackContextValue {
  const ctx = useContext(FeedbackContext)
  if (!ctx) throw new Error('useFeedback must be used within FeedbackProvider')
  return ctx
}

export function FeedbackProvider({ children }: { children: ReactNode }) {
  const [confirmState, setConfirmState] = useState<{ options: ConfirmOptions } | null>(null)
  const [promptState, setPromptState] = useState<{ options: PromptOptions; value: string } | null>(null)
  const confirmResolveRef = useRef<((value: boolean) => void) | null>(null)
  const promptResolveRef = useRef<((value: string | null) => void) | null>(null)

  const confirm = useCallback((options: ConfirmOptions) => {
    confirmResolveRef.current?.(false)
    confirmResolveRef.current = null
    return new Promise<boolean>(resolve => {
      confirmResolveRef.current = resolve
      setConfirmState({ options })
    })
  }, [])

  const prompt = useCallback((options: PromptOptions) => {
    promptResolveRef.current?.(null)
    promptResolveRef.current = null
    return new Promise<string | null>(resolve => {
      promptResolveRef.current = resolve
      setPromptState({ options, value: options.defaultValue ?? '' })
    })
  }, [])

  const closeConfirm = useCallback((result: boolean) => {
    const resolve = confirmResolveRef.current
    confirmResolveRef.current = null
    setConfirmState(null)
    resolve?.(result)
  }, [])

  const closePrompt = useCallback((result: string | null) => {
    const resolve = promptResolveRef.current
    promptResolveRef.current = null
    setPromptState(null)
    resolve?.(result)
  }, [])

  function handlePromptSubmit(event: FormEvent) {
    event.preventDefault()
    if (!promptState) return
    const trimmed = promptState.value.trim()
    if (!trimmed) return
    closePrompt(trimmed)
  }

  const value = useMemo<FeedbackContextValue>(() => {
    const toast = {
      success: (message: string) => { sonnerToast.success(message) },
      error: (message: string) => { sonnerToast.error(message) },
      exception: (error: unknown, fallback: string) => {
        sonnerToast.error(error instanceof Error ? error.message : fallback)
      },
      info: (message: string) => { sonnerToast.message(message) },
    }
    return {
      toast,
      confirm,
      prompt,
      async confirmDelete({ remove, onSuccess, errorMessage = '删除失败', ...options }) {
        const ok = await confirm({ ...options, confirmLabel: '删除', danger: true })
        if (!ok) return
        try {
          await remove()
          onSuccess()
        } catch (err) {
          toast.exception(err, errorMessage)
        }
      },
    }
  }, [confirm, prompt])

  return (
    <FeedbackContext.Provider value={value}>
      {children}

      <Toaster
        position="bottom-right"
        style={{ zIndex: 600 }}
        toastOptions={{
          classNames: {
            toast: '!bg-surface !text-ink !border !border-line-strong !shadow-xl !rounded-xl',
            description: '!text-ink-muted',
          },
        }}
      />

      <Dialog open={!!confirmState} onOpenChange={open => { if (!open) closeConfirm(false) }}>
        <DialogContent elevated className="w-[min(420px,calc(100vw-32px))]">
          <DialogHeader>
            <DialogTitle>{confirmState?.options.title}</DialogTitle>
            {confirmState?.options.description && (
              <DialogDescription>{confirmState.options.description}</DialogDescription>
            )}
          </DialogHeader>
          <DialogFooter>
            <Button variant="ghost" onClick={() => closeConfirm(false)}>
              取消
            </Button>
            <Button
              variant={confirmState?.options.danger ? 'danger' : 'primary'}
              onClick={() => closeConfirm(true)}
            >
              {confirmState?.options.confirmLabel || '确认'}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      <Dialog open={!!promptState} onOpenChange={open => { if (!open) closePrompt(null) }}>
        <DialogContent elevated className="w-[min(420px,calc(100vw-32px))]">
          <DialogHeader>
            <DialogTitle>{promptState?.options.title}</DialogTitle>
          </DialogHeader>
          <form onSubmit={handlePromptSubmit}>
            <Field label={promptState?.options.label}>
              <Input
                value={promptState?.value ?? ''}
                onChange={event =>
                  setPromptState(current => current ? { ...current, value: event.target.value } : null)
                }
                autoFocus
                required
              />
            </Field>
            <DialogFooter>
              <Button variant="ghost" onClick={() => closePrompt(null)}>
                取消
              </Button>
              <Button type="submit" variant="primary" disabled={!promptState?.value.trim()}>
                {promptState?.options.confirmLabel || '确定'}
              </Button>
            </DialogFooter>
          </form>
        </DialogContent>
      </Dialog>
    </FeedbackContext.Provider>
  )
}
