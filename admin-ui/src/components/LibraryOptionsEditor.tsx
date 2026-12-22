import { useCallback, useEffect, useRef, useState } from 'react'
import { GripVertical } from 'lucide-react'
import { api, type LocalizationCountry, type LocalizationOption } from '../api'
import {
  AUTO_REFRESH_INTERVAL_OPTIONS,
  DEFAULT_IMAGE_OPTIONS_BY_TYPE,
  IMAGE_FETCHERS,
  IMAGE_LANGUAGE_OPTIONS,
  IMAGE_TYPE_LABELS,
  LOCAL_METADATA_READERS,
  METADATA_FETCHERS,
  METADATA_LANGUAGES,
  type ImageOption,
  type LibraryOptions,
  type TypeOption,
} from '../types/library'
import { cn } from '../lib/utils'
import { Button } from './ui/button'
import { Dialog, DialogContent, DialogHeader, DialogTitle } from './ui/dialog'
import { Field, Input } from './ui/input'
import { Select } from './ui/select'
import { SwitchRow } from './ui/switch'
import { Tabs, TabsContent, TabsList, TabsTrigger } from './ui/tabs'

function resolveEnabledProviders(fetchers?: string[], order?: string[]): string[] {
  if (fetchers !== undefined) {
    if (fetchers.length === 0) return []
    const enabledSet = new Set(fetchers)
    const ordered = (order || []).filter(provider => enabledSet.has(provider))
    const orderedSet = new Set(ordered)
    return [...ordered, ...fetchers.filter(provider => !orderedSet.has(provider))]
  }
  return order || []
}

function ProviderList({
  providers,
  allProviders,
  onChange,
}: {
  providers: string[]
  allProviders: string[]
  onChange: (providers: string[]) => void
}) {
  const [dragIndex, setDragIndex] = useState<number | null>(null)
  const [overIndex, setOverIndex] = useState<number | null>(null)
  const enabled = providers.filter((provider, index) => providers.indexOf(provider) === index)
  const disabled = allProviders.filter(provider => !enabled.includes(provider))

  function toggle(provider: string) {
    onChange(enabled.includes(provider) ? enabled.filter(value => value !== provider) : [...enabled, provider])
  }

  function drop(index: number) {
    if (dragIndex === null || dragIndex === index) {
      setDragIndex(null)
      setOverIndex(null)
      return
    }
    const next = [...enabled]
    const [provider] = next.splice(dragIndex, 1)
    next.splice(index, 0, provider)
    onChange(next)
    setDragIndex(null)
    setOverIndex(null)
  }

  return (
    <div className="space-y-1.5">
      {[...enabled, ...disabled].map(provider => {
        const isEnabled = enabled.includes(provider)
        const enabledIndex = enabled.indexOf(provider)
        return (
          <label
            key={provider}
            draggable={isEnabled}
            onDragStart={() => isEnabled && setDragIndex(enabledIndex)}
            onDragOver={event => {
              if (isEnabled) {
                event.preventDefault()
                setOverIndex(enabledIndex)
              }
            }}
            onDrop={() => isEnabled && drop(enabledIndex)}
            onDragEnd={() => {
              setDragIndex(null)
              setOverIndex(null)
            }}
            className={cn(
              'flex h-9 items-center gap-2.5 rounded-lg border px-3 text-[13px] transition-colors select-none',
              isEnabled
                ? 'border-line bg-subtle text-ink cursor-grab'
                : 'border-line bg-canvas/50 text-ink-faint opacity-75 cursor-pointer',
              isEnabled && overIndex === enabledIndex && 'border-accent ring-1 ring-accent/40',
            )}
          >
            <input
              type="checkbox"
              checked={isEnabled}
              onChange={() => toggle(provider)}
              className="h-4 w-4 accent-sky-500 cursor-pointer"
            />
            <span className="flex-1 font-medium">{provider}</span>
            {isEnabled && <GripVertical className="h-4 w-4 text-ink-faint" />}
          </label>
        )
      })}
    </div>
  )
}

function resolvedImageOptions(type: string, configured?: ImageOption[]): ImageOption[] {
  const defaults = DEFAULT_IMAGE_OPTIONS_BY_TYPE[type] || [{ Type: 'Primary', Limit: 1, MinWidth: 0 }]
  if (!configured || configured.length === 0) {
    return defaults.map(item => ({ ...item }))
  }
  return defaults.map(def => {
    const matched = configured.find(entry => entry.Type.toLowerCase() === def.Type.toLowerCase())
    return matched ? { Type: def.Type, Limit: matched.Limit, MinWidth: matched.MinWidth } : { ...def }
  })
}

function ImageOptionsTable({
  type,
  imageOptions,
  onChange,
}: {
  type: string
  imageOptions: ImageOption[]
  onChange: (next: ImageOption[]) => void
}) {
  const rows = resolvedImageOptions(type, imageOptions)

  function updateRow(imageType: string, patch: Partial<ImageOption>) {
    onChange(rows.map(row => (row.Type === imageType ? { ...row, ...patch } : row)))
  }

  return (
    <div className="rounded-lg border border-line bg-surface overflow-hidden">
      <div className="grid grid-cols-[minmax(0,1fr)_84px_96px] gap-2 border-b border-line bg-canvas/50 px-3 py-1.5 text-[11.5px] font-medium text-ink-faint">
        <span>图片类型</span>
        <span>数量上限</span>
        <span>最小宽度</span>
      </div>
      <div className="divide-y divide-line">
        {rows.map(row => {
          const enabled = row.Limit > 0
          return (
            <div key={row.Type} className="grid grid-cols-[minmax(0,1fr)_84px_96px] items-center gap-2 px-3 py-2">
              <label className="flex items-center gap-2 text-[13px] text-ink cursor-pointer select-none">
                <input
                  type="checkbox"
                  checked={enabled}
                  onChange={e => updateRow(row.Type, { Limit: e.target.checked ? Math.max(1, row.Limit || 1) : 0 })}
                  className="h-4 w-4 accent-sky-500 cursor-pointer"
                />
                <span className={cn(!enabled && 'text-ink-faint')}>
                  {IMAGE_TYPE_LABELS[row.Type] || row.Type}
                </span>
              </label>
              <Input
                type="number"
                min={0}
                max={10}
                disabled={!enabled}
                value={row.Limit}
                onChange={e =>
                  updateRow(row.Type, { Limit: Math.min(10, Math.max(0, Number(e.target.value) || 0)) })
                }
                className="h-8 px-2 text-xs tabular-nums"
              />
              <Input
                type="number"
                min={0}
                max={7680}
                step={160}
                disabled={!enabled}
                value={row.MinWidth}
                onChange={e =>
                  updateRow(row.Type, { MinWidth: Math.min(7680, Math.max(0, Number(e.target.value) || 0)) })
                }
                placeholder="0"
                className="h-8 px-2 text-xs tabular-nums"
              />
            </div>
          )
        })}
      </div>
    </div>
  )
}

interface Props {
  libraryName: string
  collectionType: string
  options: LibraryOptions
  onChange: (options: LibraryOptions) => void
  onClose: () => void
  onSave?: (options: LibraryOptions) => void
  saving?: boolean
}

export default function LibraryOptionsEditor({
  libraryName,
  collectionType,
  options,
  onChange,
  onClose,
  onSave,
  saving,
}: Props) {
  const tabBodyRef = useRef<HTMLDivElement>(null)
  const [ignoredExtensionsText, setIgnoredExtensionsText] = useState(() =>
    (options.IgnoreFileExtensions || []).join(', '),
  )
  const [metadataLanguages, setMetadataLanguages] = useState<LocalizationOption[]>(() =>
    METADATA_LANGUAGES.map(language => ({ Name: language.label, Value: language.value })),
  )
  const [countries, setCountries] = useState<LocalizationCountry[]>([])

  useEffect(() => {
    api.getLocalizationOptions().then(setMetadataLanguages).catch(() => {})
    api.getLocalizationCountries().then(setCountries).catch(() => {})
  }, [])

  const set = useCallback(
    <K extends keyof LibraryOptions>(key: K, value: LibraryOptions[K]) => {
      onChange({ ...options, [key]: value })
    },
    [options, onChange],
  )

  function getTypeOption(type: string): TypeOption {
    return (
      (options.TypeOptions || []).find(option => option.Type === type) || {
        Type: type,
        MetadataFetchers: [],
        MetadataFetcherOrder: [],
        ImageFetchers: [],
        ImageFetcherOrder: [],
        ImageOptions: [],
      }
    )
  }

  function setTypeOption(type: string, patch: Partial<TypeOption>) {
    const existing = (options.TypeOptions || []).some(option => option.Type === type)
    const next = existing
      ? (options.TypeOptions || []).map(option => (option.Type === type ? { ...option, ...patch } : option))
      : [...(options.TypeOptions || []), { ...getTypeOption(type), ...patch }]
    set('TypeOptions', next)
  }

  const mediaTypes =
    collectionType === 'movies' ? ['Movie'] : collectionType === 'tvshows' ? ['Series', 'Season', 'Episode'] : []
  const parseIgnoredExtensions = (raw: string) =>
    raw
      .split(',')
      .map(value => value.trim().replace(/^\./, ''))
      .filter(Boolean)
  const selectedMetadataLanguage = options.PreferredMetadataLanguage ?? ''
  const metadataLanguageOptions = [
    { value: '', label: '跟随服务器默认' },
    ...(selectedMetadataLanguage && !metadataLanguages.some(language => language.Value === selectedMetadataLanguage)
      ? [{ value: selectedMetadataLanguage, label: selectedMetadataLanguage }]
      : []),
    ...metadataLanguages.map(language => ({ value: language.Value, label: language.Name })),
  ]
  const selectedCountry = options.MetadataCountryCode || ''
  const rawCountryOptions = countries.map(country => ({
    value: country.TwoLetterISORegionName || country.Name,
    label: country.DisplayName || country.EnglishName || country.Name,
  }))
  const countryOptions = [
    { value: '', label: '跟随服务器默认' },
    ...(selectedCountry && !rawCountryOptions.some(option => option.value === selectedCountry)
      ? [{ value: selectedCountry, label: selectedCountry }]
      : []),
    ...rawCountryOptions,
  ]
  const disabledLocalReaders = new Set(
    (options.DisabledLocalMetadataReaders || []).map(reader => reader.toLowerCase()),
  )
  const localMetadataReaders = (options.LocalMetadataReaderOrder?.length
    ? options.LocalMetadataReaderOrder
    : LOCAL_METADATA_READERS
  ).filter(reader => !disabledLocalReaders.has(reader.toLowerCase()))
  const sampleIgnoreMb = Math.round((options.SampleIgnoreSize ?? 0) / (1024 * 1024))

  return (
    <Dialog open onOpenChange={open => { if (!open && !saving) onClose() }}>
      <DialogContent className="w-[min(760px,calc(100vw-32px))] h-[min(680px,88vh)] p-0 flex flex-col overflow-hidden">
        <div className="px-6 pt-5 pb-3 border-b border-line shrink-0">
          <DialogHeader className="mb-0">
            <DialogTitle>{libraryName}</DialogTitle>
          </DialogHeader>
        </div>

        <Tabs
          defaultValue="scan"
          onValueChange={() => { if (tabBodyRef.current) tabBodyRef.current.scrollTop = 0 }}
          className="flex min-h-0 flex-1 flex-col"
        >
          <div className="px-6 border-b border-line shrink-0 bg-surface">
            <TabsList className="border-b-0">
              <TabsTrigger value="scan">扫描与文件</TabsTrigger>
              <TabsTrigger value="metadata">元数据与刮削</TabsTrigger>
              <TabsTrigger value="images">图片下载</TabsTrigger>
            </TabsList>
          </div>

          <div ref={tabBodyRef} className="flex-1 overflow-y-auto px-6 py-5 space-y-5">
            <TabsContent value="scan" className="space-y-5">
              <div className="rounded-xl border border-line bg-canvas/40 px-4 py-1">
                <SwitchRow
                  label="实时监视"
                  checked={!!options.EnableRealtimeMonitor}
                  onCheckedChange={value => set('EnableRealtimeMonitor', value)}
                />
                <SwitchRow
                  label="忽略隐藏文件和目录"
                  checked={!!options.IgnoreHiddenFiles}
                  onCheckedChange={value => set('IgnoreHiddenFiles', value)}
                />
              </div>

              <div className="grid grid-cols-1 sm:grid-cols-2 gap-4">
                <Field label="定期自动刷新">
                  <Select
                    value={String(options.AutomaticRefreshIntervalDays ?? 0)}
                    onValueChange={value => set('AutomaticRefreshIntervalDays', Number(value))}
                    options={AUTO_REFRESH_INTERVAL_OPTIONS}
                  />
                </Field>
                <Field label="忽略样片阈值（MB）" hint="含 sample 且小于此体积的文件将被跳过，0 为关闭">
                  <Input
                    type="number"
                    min={0}
                    max={4096}
                    value={sampleIgnoreMb}
                    onChange={event => {
                      const mb = Math.min(4096, Math.max(0, Number(event.target.value) || 0))
                      set('SampleIgnoreSize', mb * 1024 * 1024)
                    }}
                  />
                </Field>
              </div>

              <Field label="忽略的扩展名">
                <Input
                  value={ignoredExtensionsText}
                  onChange={event => setIgnoredExtensionsText(event.target.value)}
                  placeholder="iso, img"
                />
              </Field>

              <div className="rounded-xl border border-danger/25 bg-danger-soft/50 px-4 py-1">
                <SwitchRow
                  label="深度删除 STRM 本地目标"
                  hint="删除 .strm 时同步删除其指向的本地文件，不可恢复（不删远程 URL）"
                  danger
                  checked={!!options.LinlangDeepDelete}
                  onCheckedChange={value => set('LinlangDeepDelete', value)}
                />
              </div>
            </TabsContent>

            <TabsContent value="metadata" className="space-y-5">
              <div className="grid grid-cols-1 sm:grid-cols-2 gap-4">
                <Field label="首选语言">
                  <Select
                    value={selectedMetadataLanguage}
                    onValueChange={value => set('PreferredMetadataLanguage', value)}
                    options={metadataLanguageOptions}
                  />
                </Field>
                <Field label="国家 / 地区" hint="决定内容分级标准（无匹配时自动回退）">
                  <Select
                    value={selectedCountry}
                    onValueChange={value => set('MetadataCountryCode', value)}
                    options={countryOptions}
                  />
                </Field>
              </div>

              <div className="space-y-3 rounded-xl border border-line bg-canvas/40 p-4">
                <div className="text-[13px] font-semibold text-ink">本地元数据与图片</div>
                <ProviderList
                  providers={localMetadataReaders}
                  allProviders={LOCAL_METADATA_READERS}
                  onChange={enabled =>
                    onChange({
                      ...options,
                      LocalMetadataReaderOrder: enabled,
                      DisabledLocalMetadataReaders: LOCAL_METADATA_READERS.filter(reader => !enabled.includes(reader)),
                    })
                  }
                />
                <div className="pt-1">
                  <SwitchRow
                    label="保存元数据为 NFO"
                    checked={!!options.SaveLocalMetadata}
                    onCheckedChange={value => set('SaveLocalMetadata', value)}
                  />
                  <SwitchRow
                    label="保存图片到媒体文件夹"
                    checked={!!options.SaveArtworkIntoMediaFolders}
                    onCheckedChange={value => set('SaveArtworkIntoMediaFolders', value)}
                  />
                </div>
              </div>

              {collectionType === 'movies' && (
                <div className="space-y-3 rounded-xl border border-line bg-canvas/40 p-4">
                  <SwitchRow
                    label="自动导入 TMDB 合集"
                    checked={!!options.ImportCollections}
                    onCheckedChange={value => set('ImportCollections', value)}
                  />
                  {options.ImportCollections && (
                    <Field label="合集最少电影数" className="max-w-[180px]">
                      <Input
                        type="number"
                        min={1}
                        max={20}
                        value={options.MinCollectionItems ?? 2}
                        onChange={e =>
                          set('MinCollectionItems', Math.min(20, Math.max(1, Number(e.target.value) || 1)))
                        }
                      />
                    </Field>
                  )}
                </div>
              )}

              <div className="rounded-xl border border-line bg-canvas/40 px-4 py-1">
                <SwitchRow
                  label="启用成人内容元数据"
                  checked={!!options.EnableAdultMetadata}
                  onCheckedChange={value => set('EnableAdultMetadata', value)}
                />
              </div>

              {mediaTypes.map(type => {
                const option = getTypeOption(type)
                const metadataProviders = METADATA_FETCHERS[collectionType]?.[type] || []
                const label = type === 'Movie' ? '电影' : type === 'Series' ? '剧集' : type === 'Season' ? '季' : '单集'
                const enabledMetadata = resolveEnabledProviders(option.MetadataFetchers, option.MetadataFetcherOrder)
                return (
                  <div key={type} className="space-y-2.5 rounded-xl border border-line bg-canvas/40 p-4">
                    <div className="text-[13px] font-semibold text-ink">{label} · 元数据下载器</div>
                    <ProviderList
                      providers={enabledMetadata || []}
                      allProviders={metadataProviders}
                      onChange={providers =>
                        setTypeOption(type, { MetadataFetchers: providers, MetadataFetcherOrder: providers })
                      }
                    />
                  </div>
                )
              })}
            </TabsContent>

            <TabsContent value="images" className="space-y-5">
              <Field label="首选图片语言" className="max-w-[280px]">
                <Select
                  value={options.PreferredImageLanguage || ''}
                  onValueChange={value => set('PreferredImageLanguage', value)}
                  options={IMAGE_LANGUAGE_OPTIONS}
                />
              </Field>

              {mediaTypes.map(type => {
                const option = getTypeOption(type)
                const imageProviders = IMAGE_FETCHERS[collectionType]?.[type] || []
                const label = type === 'Movie' ? '电影' : type === 'Series' ? '剧集' : type === 'Season' ? '季' : '单集'
                const enabledImages = resolveEnabledProviders(option.ImageFetchers, option.ImageFetcherOrder)
                return (
                  <div key={type} className="space-y-3 rounded-xl border border-line bg-canvas/40 p-4">
                    <div className="text-[13px] font-semibold text-ink">{label}</div>
                    <div className="space-y-1.5">
                      <div className="text-xs text-ink-muted">图像获取器</div>
                      <ProviderList
                        providers={enabledImages || []}
                        allProviders={imageProviders}
                        onChange={providers =>
                          setTypeOption(type, { ImageFetchers: providers, ImageFetcherOrder: providers })
                        }
                      />
                    </div>
                    <div className="space-y-1.5">
                      <div className="text-xs text-ink-muted">图片类型与分辨率</div>
                      <ImageOptionsTable
                        type={type}
                        imageOptions={option.ImageOptions || []}
                        onChange={imageOptions => setTypeOption(type, { ImageOptions: imageOptions })}
                      />
                    </div>
                  </div>
                )
              })}
            </TabsContent>
          </div>
        </Tabs>

        {onSave && (
          <div className="flex items-center justify-end gap-2 border-t border-line bg-surface px-6 py-3.5 shrink-0">
            <Button variant="ghost" onClick={onClose} disabled={saving}>取消</Button>
            <Button
              variant="primary"
              onClick={() => onSave({ ...options, IgnoreFileExtensions: parseIgnoredExtensions(ignoredExtensionsText) })}
              disabled={saving}
            >
              {saving ? '保存中...' : '保存'}
            </Button>
          </div>
        )}
      </DialogContent>
    </Dialog>
  )
}
