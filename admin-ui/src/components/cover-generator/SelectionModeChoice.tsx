import { Clock, Shuffle, Star } from 'lucide-react'
import { cn } from '../../lib/utils'
import { COVER_SELECTION_MODES, type CoverSelectionMode } from '../../pages/coverGeneratorLogic'

const SELECTION_MODE_ICONS: Record<CoverSelectionMode, typeof Star> = {
  top_rated: Star,
  recently_added: Clock,
  random: Shuffle,
}

export default function SelectionModeChoice({ value, disabled, onChange }: {
  value: CoverSelectionMode
  disabled: boolean
  onChange: (value: CoverSelectionMode) => void
}) {
  return (
    <div className="grid grid-cols-3 gap-2">
      {COVER_SELECTION_MODES.map(mode => {
        const Icon = SELECTION_MODE_ICONS[mode.value]
        const active = value === mode.value
        return (
          <button
            key={mode.value}
            type="button"
            disabled={disabled}
            onClick={() => onChange(mode.value)}
            className={cn(
              'flex h-9 items-center justify-center gap-1.5 rounded-lg border px-2 text-xs font-medium transition-colors',
              active
                ? 'border-accent bg-accent-soft text-accent font-semibold'
                : 'border-line bg-surface text-ink-muted hover:border-line-strong hover:text-ink',
            )}
          >
            <Icon className="h-3.5 w-3.5 shrink-0" />
            <span className="truncate">{mode.label}</span>
          </button>
        )
      })}
    </div>
  )
}
