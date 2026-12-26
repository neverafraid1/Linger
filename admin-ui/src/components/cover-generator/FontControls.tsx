import { useMemo, useRef, type ChangeEvent } from 'react'
import { LoaderCircle, Trash2, Type, Upload } from 'lucide-react'
import { cn } from '../../lib/utils'
import {
  COVER_FONT_SCALES,
  formatFontOptionLabel,
  getChineseFontOptions,
  getEnglishFontOptions,
  type CoverFontInfo,
  type CoverFontScale,
} from '../../pages/coverGeneratorLogic'
import { Button } from '../ui/button'
import { Field } from '../ui/input'
import { AlertBanner } from '../ui/primitives'
import { Select } from '../ui/select'

export default function FontControls({
  fonts,
  chineseFont,
  englishFont,
  fontScale,
  onChineseFontChange,
  onEnglishFontChange,
  onFontScaleChange,
  onUploadFont,
  onDeleteFont,
  disabled,
  uploading,
  deletingFontId,
  uploadError,
}: {
  fonts: CoverFontInfo[]
  chineseFont: string
  englishFont: string
  fontScale: CoverFontScale
  onChineseFontChange: (next: string) => void
  onEnglishFontChange: (next: string) => void
  onFontScaleChange: (next: CoverFontScale) => void
  onUploadFont: (file: File) => void
  onDeleteFont: (font: CoverFontInfo) => void
  disabled?: boolean
  uploading?: boolean
  deletingFontId?: string | null
  uploadError?: string
}) {
  const fileInputRef = useRef<HTMLInputElement | null>(null)
  const chineseFonts = useMemo(() => getChineseFontOptions(fonts), [fonts])
  const englishFonts = useMemo(() => getEnglishFontOptions(fonts), [fonts])
  const customFonts = useMemo(() => fonts.filter(font => font.IsCustom), [fonts])

  const chineseOptions = useMemo(
    () =>
      chineseFonts.map(font => ({
        value: font.Id,
        label: formatFontOptionLabel(font),
        disabled: !font.Available,
      })),
    [chineseFonts],
  )

  const englishOptions = useMemo(
    () =>
      englishFonts.map(font => ({
        value: font.Id,
        label: formatFontOptionLabel(font),
        disabled: !font.Available,
      })),
    [englishFonts],
  )

  function handleFileChange(event: ChangeEvent<HTMLInputElement>) {
    const file = event.target.files?.[0]
    event.target.value = ''
    if (!file) return
    onUploadFont(file)
  }

  return (
    <div className="space-y-3">
      <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
        <Field label="中文字体">
          <Select
            aria-label="中文字体"
            value={chineseFont}
            onValueChange={onChineseFontChange}
            options={chineseOptions}
            placeholder="选择中文字体"
            disabled={disabled}
          />
        </Field>
        <Field label="英文副标题字体">
          <Select
            aria-label="英文副标题字体"
            value={englishFont}
            onValueChange={onEnglishFontChange}
            options={englishOptions}
            placeholder="选择英文字体"
            disabled={disabled}
          />
        </Field>
      </div>

      <Field
        label="字号大小"
        hint={COVER_FONT_SCALES.find(item => item.value === fontScale)?.hint}
      >
        <div className="grid grid-cols-3 gap-2" role="radiogroup" aria-label="字号大小">
          {COVER_FONT_SCALES.map(scale => {
            const active = fontScale === scale.value
            return (
              <button
                key={scale.value}
                type="button"
                role="radio"
                aria-checked={active}
                disabled={disabled}
                onClick={() => onFontScaleChange(scale.value)}
                className={cn(
                  'flex flex-col items-start rounded-lg border px-3 py-2 text-left transition-colors',
                  active
                    ? 'border-accent bg-accent-soft/80 text-ink'
                    : 'border-line bg-surface text-ink-muted hover:border-line-strong hover:text-ink',
                )}
              >
                <span className={cn('text-xs font-semibold', active ? 'text-accent' : 'text-ink')}>
                  {scale.label}
                </span>
                <span className="mt-0.5 text-[11px] leading-snug text-ink-muted line-clamp-1">
                  {scale.hint}
                </span>
              </button>
            )
          })}
        </div>
      </Field>

      <div className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-dashed border-line-strong bg-surface px-3 py-2.5">
        <div className="min-w-0">
          <div className="text-xs font-medium text-ink">自定义字体管理</div>
          <div className="text-[11.5px] text-ink-faint">
            支持 .ttf / .otf / .ttc 字体文件，单个不超过 25 MB
          </div>
        </div>
        <div>
          <input
            ref={fileInputRef}
            type="file"
            accept=".ttf,.otf,.ttc"
            className="hidden"
            onChange={handleFileChange}
            disabled={disabled || uploading}
          />
          <Button
            variant="secondary"
            size="sm"
            disabled={disabled || uploading}
            onClick={() => fileInputRef.current?.click()}
          >
            {uploading ? (
              <LoaderCircle className="h-3.5 w-3.5 animate-spin" />
            ) : (
              <Upload className="h-3.5 w-3.5" />
            )}
            {uploading ? '上传中...' : '上传字体 (.ttf/.otf)'}
          </Button>
        </div>
      </div>

      {uploadError && (
        <AlertBanner tone="error" className="mb-0">
          {uploadError}
        </AlertBanner>
      )}

      {customFonts.length > 0 && (
        <div className="flex flex-wrap gap-2">
          {customFonts.map(font => {
            const isDeleting = deletingFontId === font.Id
            return (
              <div
                key={font.Id}
                className="inline-flex items-center gap-1.5 rounded-full border border-line-strong bg-surface pl-2.5 pr-1 py-1 text-xs text-ink"
              >
                <Type className="h-3 w-3 text-accent shrink-0" />
                <span className="max-w-[160px] truncate font-medium">{font.Name}</span>
                {font.FileName && (
                  <span className="max-w-[110px] truncate font-mono text-[10.5px] text-ink-faint">
                    {font.FileName}
                  </span>
                )}
                <button
                  type="button"
                  title={`删除自定义字体「${font.Name}」`}
                  disabled={disabled || isDeleting}
                  onClick={() => onDeleteFont(font)}
                  className="inline-flex h-5 w-5 items-center justify-center rounded-full text-ink-faint transition-colors hover:bg-danger-soft hover:text-danger disabled:opacity-40"
                >
                  {isDeleting ? (
                    <LoaderCircle className="h-3 w-3 animate-spin" />
                  ) : (
                    <Trash2 className="h-3 w-3" />
                  )}
                </button>
              </div>
            )
          })}
        </div>
      )}
    </div>
  )
}
