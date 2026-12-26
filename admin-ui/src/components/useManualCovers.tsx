import { useRef } from 'react'
import { ImagePlus, Trash2 } from 'lucide-react'
import { api } from '../api'
import { useFeedback } from './Feedback'
import { DropdownMenuItem } from './ui/dropdown-menu'

type CoverTarget = { Id: string; Name: string; PrimaryImageTag?: string | null }

export function useManualCovers(onChanged: () => void) {
  const { toast, confirmDelete } = useFeedback()
  const input = useRef<HTMLInputElement>(null)
  const targetId = useRef('')

  async function upload(id: string, file: File) {
    try {
      await api.uploadItemImage(id, 'Primary', file)
      toast.success('封面已更新')
      onChanged()
    } catch (err) {
      toast.exception(err, '上传封面失败')
    }
  }

  function remove(target: CoverTarget) {
    return confirmDelete({
      title: `删除「${target.Name}」封面`,
      errorMessage: '删除封面失败',
      remove: () => api.deleteItemImage(target.Id, 'Primary'),
      onSuccess: () => {
        toast.success('封面已删除')
        onChanged()
      },
    })
  }

  return {
    fileInput: (
      <input
        ref={input}
        type="file"
        accept="image/*"
        hidden
        onChange={event => {
          const file = event.currentTarget.files?.[0]
          if (file) void upload(targetId.current, file)
          event.currentTarget.value = ''
        }}
      />
    ),
    menuItems: (target: CoverTarget) => (
      <>
        <DropdownMenuItem onSelect={() => {
          targetId.current = target.Id
          input.current?.click()
        }}>
          <ImagePlus className="h-3.5 w-3.5 text-ink-muted" />
          上传封面
        </DropdownMenuItem>
        {target.PrimaryImageTag && (
          <DropdownMenuItem onSelect={() => void remove(target)}>
            <Trash2 className="h-3.5 w-3.5 text-ink-muted" />
            删除封面
          </DropdownMenuItem>
        )}
      </>
    ),
  }
}
