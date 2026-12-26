import { useState, type FormEvent } from 'react'
import { useFeedback } from './Feedback'
import { Button } from './ui/button'
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from './ui/dialog'
import { Field, Input } from './ui/input'

type CreateNameDialogProps = {
  open: boolean
  title: string
  label: string
  placeholder?: string
  onClose: () => void
} & (
  | { nextLabel: string; onNext: (name: string) => void }
  | { successMessage: string; create: (name: string) => Promise<unknown>; onCreated: () => void }
)

export default function CreateNameDialog(props: CreateNameDialogProps) {
  const { open, title, label, placeholder, onClose } = props
  const { toast } = useFeedback()
  const [name, setName] = useState('')
  const [creating, setCreating] = useState(false)

  async function handleCreate(event: FormEvent) {
    event.preventDefault()
    const trimmed = name.trim()
    if (!trimmed) return
    if ('onNext' in props) {
      props.onNext(trimmed)
      return
    }
    setCreating(true)
    try {
      await props.create(trimmed)
      setName('')
      onClose()
      toast.success(props.successMessage)
      void props.onCreated()
    } catch (err) {
      toast.exception(err, '创建失败')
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
              {'nextLabel' in props ? props.nextLabel : creating ? '创建中...' : '创建'}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  )
}
