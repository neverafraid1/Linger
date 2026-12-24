import { useState, type FormEvent } from 'react'
import { useFeedback } from './Feedback'
import { Button } from './ui/button'
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from './ui/dialog'
import { Field, Input } from './ui/input'

interface CreateNameDialogProps {
  open: boolean
  title: string
  label: string
  placeholder?: string
  successMessage: string
  create: (name: string) => Promise<unknown>
  onClose: () => void
  onCreated: () => void
}

export default function CreateNameDialog({
  open, title, label, placeholder, successMessage, create, onClose, onCreated,
}: CreateNameDialogProps) {
  const { toast } = useFeedback()
  const [name, setName] = useState('')
  const [creating, setCreating] = useState(false)

  async function handleCreate(event: FormEvent) {
    event.preventDefault()
    const trimmed = name.trim()
    if (!trimmed) return
    setCreating(true)
    try {
      await create(trimmed)
      setName('')
      onClose()
      toast.success(successMessage)
      void onCreated()
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '创建失败')
    } finally {
      setCreating(false)
    }
  }

  return (
    <Dialog open={open} onOpenChange={next => { if (!next && !creating) onClose() }}>
      <DialogContent className="w-[min(420px,calc(100vw-32px))]">
        <DialogHeader>
          <DialogTitle>{title}</DialogTitle>
        </DialogHeader>
        <form onSubmit={handleCreate}>
          <Field label={label}>
            <Input
              value={name}
              onChange={e => setName(e.target.value)}
              placeholder={placeholder}
              autoFocus
              required
            />
          </Field>
          <DialogFooter>
            <Button variant="ghost" onClick={onClose}>取消</Button>
            <Button type="submit" variant="primary" disabled={creating || !name.trim()}>
              {creating ? '创建中...' : '创建'}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  )
}
