import { useState } from 'react'
import { ArrowDown, ArrowUp, Plus, X } from 'lucide-react'
import type { PlaybackTrackPreferences } from '../api'
import { Button } from './ui/button'
import { Select } from './ui/select'

export interface TrackOption {
  value: string
  label: string
}

export const AUDIO_TRACK_OPTIONS: TrackOption[] = [
  { value: 'original', label: '原声（容器默认）' },
  { value: 'zh-mandarin', label: '国语 / 普通话' },
  { value: 'zh-cantonese', label: '粤语' },
  { value: 'zho', label: '任意中文' },
  { value: 'eng', label: '英语' },
  { value: 'jpn', label: '日语' },
  { value: 'kor', label: '韩语' },
  { value: 'fra', label: '法语' },
  { value: 'deu', label: '德语' },
  { value: 'spa', label: '西班牙语' },
  { value: 'rus', label: '俄语' },
]

export const SUBTITLE_TRACK_OPTIONS: TrackOption[] = [
  { value: 'zh-hans-bilingual', label: '简中双语（如简英 / 简日）' },
  { value: 'zh-hans', label: '简体中文' },
  { value: 'zh-hant-bilingual', label: '繁中双语（如繁英 / 繁日）' },
  { value: 'zh-hant', label: '繁体中文' },
  { value: 'zho', label: '任意中文' },
  { value: 'eng', label: '英语' },
  { value: 'jpn', label: '日语' },
  { value: 'kor', label: '韩语' },
  { value: 'fra', label: '法语' },
  { value: 'deu', label: '德语' },
  { value: 'spa', label: '西班牙语' },
  { value: 'rus', label: '俄语' },
]

export const SUBTITLE_MODE_OPTIONS: TrackOption[] = [
  { value: 'Smart', label: '智能（外语自动开字幕，同语言仅强制字幕）' },
  { value: 'Always', label: '始终显示' },
  { value: 'Default', label: '按容器默认' },
  { value: 'OnlyForced', label: '仅强制字幕' },
  { value: 'HearingImpaired', label: '听障字幕' },
  { value: 'None', label: '默认关闭' },
]

export const DEFAULT_PLAYBACK_TRACK_PREFERENCES: PlaybackTrackPreferences = {
  AudioLanguageOrder: ['original'],
  SubtitleLanguageOrder: ['zh-hans-bilingual', 'zh-hans', 'zh-hant-bilingual', 'zh-hant', 'zho'],
  SubtitleMode: 'Smart',
  PreferExternalSubtitles: true,
  PreferAssSubtitles: true,
  PreferTextSubtitles: true,
}

export function normalizePlaybackTrackPreferences(
  value?: Partial<PlaybackTrackPreferences> | null,
): PlaybackTrackPreferences {
  const audioOrder = value?.AudioLanguageOrder
  const subtitleOrder = value?.SubtitleLanguageOrder
  const subtitleMode = value?.SubtitleMode
  return {
    AudioLanguageOrder: Array.isArray(audioOrder)
      ? audioOrder.filter((token): token is string => typeof token === 'string' && token.trim().length > 0)
      : [...DEFAULT_PLAYBACK_TRACK_PREFERENCES.AudioLanguageOrder],
    SubtitleLanguageOrder: Array.isArray(subtitleOrder)
      ? subtitleOrder.filter((token): token is string => typeof token === 'string' && token.trim().length > 0)
      : [...DEFAULT_PLAYBACK_TRACK_PREFERENCES.SubtitleLanguageOrder],
    SubtitleMode: typeof subtitleMode === 'string' && subtitleMode.trim()
      ? subtitleMode
      : DEFAULT_PLAYBACK_TRACK_PREFERENCES.SubtitleMode,
    PreferExternalSubtitles: value?.PreferExternalSubtitles ?? DEFAULT_PLAYBACK_TRACK_PREFERENCES.PreferExternalSubtitles,
    PreferAssSubtitles: value?.PreferAssSubtitles ?? DEFAULT_PLAYBACK_TRACK_PREFERENCES.PreferAssSubtitles,
    PreferTextSubtitles: value?.PreferTextSubtitles ?? DEFAULT_PLAYBACK_TRACK_PREFERENCES.PreferTextSubtitles,
  }
}

function stringArraysEqual(left: readonly string[], right: readonly string[]): boolean {
  return left.length === right.length && left.every((item, index) => item === right[index])
}

export function playbackTrackPreferencesEqual(
  left: PlaybackTrackPreferences,
  right: PlaybackTrackPreferences,
): boolean {
  return (
    left.SubtitleMode === right.SubtitleMode
    && left.PreferExternalSubtitles === right.PreferExternalSubtitles
    && left.PreferAssSubtitles === right.PreferAssSubtitles
    && left.PreferTextSubtitles === right.PreferTextSubtitles
    && stringArraysEqual(left.AudioLanguageOrder, right.AudioLanguageOrder)
    && stringArraysEqual(left.SubtitleLanguageOrder, right.SubtitleLanguageOrder)
  )
}

export function OrderedTrackTokenList({
  value,
  onChange,
  options,
  emptyHint = '未配置语言优先级',
  addPlaceholder = '选择要添加的语言',
  disabled,
}: {
  value: string[]
  onChange: (next: string[]) => void
  options: ReadonlyArray<TrackOption>
  emptyHint?: string
  addPlaceholder?: string
  disabled?: boolean
}) {
  const [pendingToken, setPendingToken] = useState('')

  const labelByValue = new Map(options.map(option => [option.value, option.label]))
  const selectedSet = new Set(value)
  const remainingOptions = options.filter(option => !selectedSet.has(option.value))
  const selectedToAdd = remainingOptions.some(option => option.value === pendingToken)
    ? pendingToken
    : (remainingOptions[0]?.value ?? '')

  function move(index: number, delta: -1 | 1) {
    const target = index + delta
    if (target < 0 || target >= value.length) return
    const next = [...value]
    ;[next[index], next[target]] = [next[target], next[index]]
    onChange(next)
  }

  function remove(index: number) {
    onChange(value.filter((_, idx) => idx !== index))
  }

  function addSelected() {
    if (!selectedToAdd || selectedSet.has(selectedToAdd)) return
    onChange([...value, selectedToAdd])
  }

  return (
    <div className="space-y-2">
      {value.length === 0 ? (
        <div className="rounded-xl border border-dashed border-line-strong bg-canvas/40 px-3.5 py-3 text-xs text-ink-faint">
          {emptyHint}
        </div>
      ) : (
        <div className="rounded-xl border border-line bg-canvas/40 divide-y divide-line">
          {value.map((token, index) => {
            const label = labelByValue.get(token) ?? token
            return (
              <div key={`${token}-${index}`} className="flex items-center gap-2.5 px-3 py-2">
                <span className="flex h-5 w-5 shrink-0 items-center justify-center rounded-md bg-subtle text-[11px] font-semibold text-ink-muted tabular-nums">
                  {index + 1}
                </span>
                <div className="min-w-0 flex-1 flex items-center gap-2">
                  <span className="truncate text-[13px] font-medium text-ink">{label}</span>
                  {label !== token && (
                    <span className="hidden sm:inline shrink-0 font-mono text-[11px] text-ink-faint">
                      {token}
                    </span>
                  )}
                </div>
                <div className="flex items-center gap-0.5 shrink-0">
                  <Button
                    type="button"
                    variant="ghost"
                    size="icon-sm"
                    title="上移"
                    aria-label={`将 ${label} 上移`}
                    disabled={disabled || index === 0}
                    onClick={() => move(index, -1)}
                  >
                    <ArrowUp className="h-3.5 w-3.5" />
                  </Button>
                  <Button
                    type="button"
                    variant="ghost"
                    size="icon-sm"
                    title="下移"
                    aria-label={`将 ${label} 下移`}
                    disabled={disabled || index === value.length - 1}
                    onClick={() => move(index, 1)}
                  >
                    <ArrowDown className="h-3.5 w-3.5" />
                  </Button>
                  <Button
                    type="button"
                    variant="ghost"
                    size="icon-sm"
                    className="hover:text-danger hover:bg-danger-soft"
                    title="移除"
                    aria-label={`移除 ${label}`}
                    disabled={disabled}
                    onClick={() => remove(index)}
                  >
                    <X className="h-3.5 w-3.5" />
                  </Button>
                </div>
              </div>
            )
          })}
        </div>
      )}

      {remainingOptions.length > 0 ? (
        <div className="flex items-center gap-2">
          <div className="min-w-0 flex-1">
            <Select
              value={selectedToAdd}
              onValueChange={setPendingToken}
              options={remainingOptions.map(option => ({ value: option.value, label: option.label }))}
              placeholder={addPlaceholder}
              disabled={disabled}
              aria-label={addPlaceholder}
            />
          </div>
          <Button
            type="button"
            variant="secondary"
            size="md"
            disabled={disabled || !selectedToAdd}
            onClick={addSelected}
          >
            <Plus className="h-3.5 w-3.5" />
            添加
          </Button>
        </div>
      ) : (
        <p className="text-xs text-ink-faint">已添加全部预设选项</p>
      )}
    </div>
  )
}
