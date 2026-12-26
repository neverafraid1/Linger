import { Check, Palette, Sparkles } from 'lucide-react'
import { cn } from '../../lib/utils'
import {
  COVER_COLOR_PRESETS,
  DEFAULT_COVER_BG_COLOR,
  normalizeHexColor,
  validateHexColor,
  type CoverColorMode,
} from '../../pages/coverGeneratorLogic'
import { Input } from '../ui/input'

export default function ColorControls({
  colorMode,
  bgColor,
  onColorModeChange,
  onBgColorChange,
  disabled,
}: {
  colorMode: CoverColorMode
  bgColor: string
  onColorModeChange: (next: CoverColorMode) => void
  onBgColorChange: (next: string) => void
  disabled?: boolean
}) {
  const hexValidation = validateHexColor(bgColor)
  const pickerValue = hexValidation.ok ? hexValidation.value : DEFAULT_COVER_BG_COLOR

  return (
    <div className="space-y-3">
      <div className="grid grid-cols-1 sm:grid-cols-2 gap-2">
        <button
          type="button"
          disabled={disabled}
          onClick={() => onColorModeChange('auto_palette')}
          className={cn(
            'flex items-center gap-2.5 rounded-lg border px-3 py-2.5 text-left transition-colors',
            colorMode === 'auto_palette'
              ? 'border-accent bg-accent-soft/80 text-ink'
              : 'border-line bg-surface text-ink-muted hover:border-line-strong hover:text-ink',
          )}
        >
          <Sparkles
            className={cn(
              'h-4 w-4 shrink-0',
              colorMode === 'auto_palette' ? 'text-accent' : 'text-ink-faint',
            )}
          />
          <div className="min-w-0">
            <div className="text-[13px] font-semibold text-ink">自动从海报提色</div>
            <div className="text-[11.5px] text-ink-muted">按所选海报主色调自动配平氛围背景</div>
          </div>
        </button>

        <button
          type="button"
          disabled={disabled}
          onClick={() => onColorModeChange('custom')}
          className={cn(
            'flex items-center gap-2.5 rounded-lg border px-3 py-2.5 text-left transition-colors',
            colorMode === 'custom'
              ? 'border-accent bg-accent-soft/80 text-ink'
              : 'border-line bg-surface text-ink-muted hover:border-line-strong hover:text-ink',
          )}
        >
          <Palette
            className={cn(
              'h-4 w-4 shrink-0',
              colorMode === 'custom' ? 'text-accent' : 'text-ink-faint',
            )}
          />
          <div className="min-w-0">
            <div className="text-[13px] font-semibold text-ink">自定义颜色</div>
            <div className="text-[11.5px] text-ink-muted">选择电影感预设或指定精确色值</div>
          </div>
        </button>
      </div>

      {colorMode === 'custom' && (
        <div className="rounded-lg border border-line bg-surface p-3 space-y-3">
          <div className="grid grid-cols-2 sm:grid-cols-3 gap-2">
            {COVER_COLOR_PRESETS.map(preset => {
              const selected = normalizeHexColor(bgColor) === preset.hex
              return (
                <button
                  key={preset.hex}
                  type="button"
                  disabled={disabled}
                  onClick={() => onBgColorChange(preset.hex)}
                  className={cn(
                    'flex items-center gap-2 rounded-lg border px-2.5 py-2 text-left transition-colors',
                    selected
                      ? 'border-accent bg-accent-soft/75 text-ink'
                      : 'border-line bg-canvas/50 hover:border-line-strong',
                  )}
                >
                  <span
                    className="flex h-5 w-5 shrink-0 items-center justify-center rounded-full border border-white/25 shadow-xs"
                    style={{ backgroundColor: preset.hex }}
                  >
                    {selected && <Check className="h-3 w-3 text-white" />}
                  </span>
                  <span className="min-w-0">
                    <span className="block truncate text-xs font-medium text-ink">{preset.name}</span>
                    <span className="block font-mono text-[10.5px] text-ink-faint">{preset.hex}</span>
                  </span>
                </button>
              )
            })}
          </div>

          <div className="flex items-center gap-2.5">
            <label className="relative flex h-9 w-11 shrink-0 cursor-pointer items-center justify-center overflow-hidden rounded-lg border border-line-strong bg-subtle">
              <input
                type="color"
                aria-label="自定义背景颜色选择器"
                value={pickerValue}
                disabled={disabled}
                onChange={event => onBgColorChange(event.target.value)}
                className="absolute inset-0 h-full w-full cursor-pointer opacity-0"
              />
              <span
                className="h-full w-full"
                style={{ backgroundColor: pickerValue }}
              />
            </label>
            <Input
              aria-label="背景十六进制色值"
              value={bgColor}
              disabled={disabled}
              onChange={event => onBgColorChange(event.target.value)}
              placeholder="#182235"
              className="font-mono text-xs max-w-[160px]"
            />
            {!hexValidation.ok && (
              <span className="text-xs text-danger">{hexValidation.error}</span>
            )}
          </div>
        </div>
      )}
    </div>
  )
}
