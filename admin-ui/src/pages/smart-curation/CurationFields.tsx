import { Check, Film, Layers, Tv } from 'lucide-react'
import { type Library } from '../../api'
import { Field } from '../../components/ui/input'
import { cn } from '../../lib/utils'
import { type VirtualCollectionType } from '../virtualLibraryLogic'

const COLLECTION_OPTIONS: Array<{
  value: VirtualCollectionType
  label: string
  icon: typeof Film
}> = [
  { value: 'movies', label: '电影', icon: Film },
  { value: 'tvshows', label: '电视剧', icon: Tv },
  { value: 'mixed', label: '电影与剧集', icon: Layers },
]

interface ChoiceProps<T> {
  value: T
  disabled: boolean
  onChange: (value: T) => void
}

export function CollectionTypeChoice({ value, disabled, onChange }: ChoiceProps<VirtualCollectionType>) {
  return (
    <Field label="内容类型">
      <div className="grid grid-cols-3 gap-2">
        {COLLECTION_OPTIONS.map(option => {
          const Icon = option.icon
          const active = value === option.value
          return (
            <button
              key={option.value}
              type="button"
              disabled={disabled}
              onClick={() => onChange(option.value)}
              className={cn(
                'flex h-9 items-center justify-center gap-1.5 rounded-lg border px-2 text-xs font-medium transition-colors',
                active
                  ? 'border-accent bg-accent-soft text-accent font-semibold'
                  : 'border-line bg-surface text-ink-muted hover:border-line-strong hover:text-ink',
              )}
            >
              <Icon className="h-3.5 w-3.5 shrink-0" />
              <span className="truncate">{option.label}</span>
            </button>
          )
        })}
      </div>
    </Field>
  )
}

interface SourceLibraryProps extends ChoiceProps<string[]> {
  libraries: Library[]
  allLabel: string
}

export function SourceLibraryPicker({ libraries, value, disabled, onChange, allLabel }: SourceLibraryProps) {
  if (!libraries.length) return <div className="text-xs text-ink-faint">暂无物理媒体库</div>

  function choice(id: string | null, label: string) {
    const selected = id === null ? value.length === 0 : value.includes(id)
    return (
      <button
        key={id}
        type="button"
        disabled={disabled}
        onClick={() => onChange(id === null ? [] : selected ? value.filter(key => key !== id) : [...value, id])}
        className={cn(
          'inline-flex h-8 items-center gap-1.5 rounded-full border px-3 text-xs font-medium transition-colors',
          selected
            ? 'border-accent bg-accent-soft text-accent font-semibold'
            : 'border-line bg-surface text-ink-muted hover:border-line-strong hover:text-ink',
        )}
      >
        {selected && <Check className="h-3 w-3" />}
        <span>{label}</span>
      </button>
    )
  }

  return (
    <div className="flex flex-wrap gap-2">
      {choice(null, allLabel)}
      {libraries.map(item => choice(item.Id, item.Name))}
    </div>
  )
}
