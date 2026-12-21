import { useCallback, useEffect, useState } from 'react'
import { GripVertical, X } from 'lucide-react'
import { api, LocalizationOption } from '../api'
import {
  IMAGE_FETCHERS,
  LibraryOptions,
  LOCAL_METADATA_READERS,
  METADATA_FETCHERS,
  METADATA_LANGUAGES,
  THUMBNAIL_INTERVAL_OPTIONS,
  TypeOption,
} from '../types/library'

function Toggle({ checked, onChange, label, description }: { checked: boolean; onChange: (value: boolean) => void; label: string; description?: string }) {
  return (
    <div className="toggle-row">
      <label className="toggle">
        <input type="checkbox" checked={checked} onChange={event => onChange(event.target.checked)} />
        <span className="toggle-slider" />
      </label>
      <div className="toggle-row-content">
        <div className="toggle-row-label">{label}</div>
        {description && <div className="toggle-row-desc">{description}</div>}
      </div>
    </div>
  )
}

function SectionTitle({ children }: { children: React.ReactNode }) {
  return <h3 className="library-options-title">{children}</h3>
}

function ProviderList({ providers, allProviders, onChange }: { providers: string[]; allProviders: string[]; onChange: (providers: string[]) => void }) {
  const [dragIndex, setDragIndex] = useState<number | null>(null)
  const [overIndex, setOverIndex] = useState<number | null>(null)
  const enabled = providers.filter((provider, index) => providers.indexOf(provider) === index)
  const disabled = allProviders.filter(provider => !enabled.includes(provider))

  function toggle(provider: string) {
    onChange(enabled.includes(provider) ? enabled.filter(value => value !== provider) : [...enabled, provider])
  }

  function drop(index: number) {
    if (dragIndex === null || dragIndex === index) {
      setDragIndex(null); setOverIndex(null); return
    }
    const next = [...enabled]
    const [provider] = next.splice(dragIndex, 1)
    next.splice(index, 0, provider)
    onChange(next)
    setDragIndex(null); setOverIndex(null)
  }

  return (
    <div className="provider-list">
      {[...enabled, ...disabled].map(provider => {
        const isEnabled = enabled.includes(provider)
        const enabledIndex = enabled.indexOf(provider)
        return (
          <label
            key={provider}
            className={`provider-row${isEnabled ? ' enabled' : ''}${isEnabled && overIndex === enabledIndex ? ' over' : ''}`}
            draggable={isEnabled}
            onDragStart={() => isEnabled && setDragIndex(enabledIndex)}
            onDragOver={event => { if (isEnabled) { event.preventDefault(); setOverIndex(enabledIndex) } }}
            onDrop={() => isEnabled && drop(enabledIndex)}
            onDragEnd={() => { setDragIndex(null); setOverIndex(null) }}
          >
            <input type="checkbox" checked={isEnabled} onChange={() => toggle(provider)} />
            <span>{provider}</span>
            {isEnabled && <GripVertical size={18} />}
          </label>
        )
      })}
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

export default function LibraryOptionsEditor({ libraryName, collectionType, options, onChange, onClose, onSave, saving }: Props) {
  const [metadataLanguages, setMetadataLanguages] = useState<LocalizationOption[]>(() =>
    METADATA_LANGUAGES.map(language => ({ Name: language.label, Value: language.value })),
  )

  useEffect(() => {
    api.getLocalizationOptions()
      .then(setMetadataLanguages)
      .catch(() => {})
  }, [])

  const set = useCallback(<K extends keyof LibraryOptions>(key: K, value: LibraryOptions[K]) => {
    onChange({ ...options, [key]: value })
  }, [options, onChange])

  function getTypeOption(type: string): TypeOption {
    return (options.TypeOptions || []).find(option => option.Type === type) || {
      Type: type,
      MetadataFetchers: [],
      MetadataFetcherOrder: [],
      ImageFetchers: [],
      ImageFetcherOrder: [],
      ImageOptions: [],
    }
  }

  function setTypeOption(type: string, patch: Partial<TypeOption>) {
    const existing = (options.TypeOptions || []).some(option => option.Type === type)
    const next = existing
      ? (options.TypeOptions || []).map(option => option.Type === type ? { ...option, ...patch } : option)
      : [...(options.TypeOptions || []), { ...getTypeOption(type), ...patch }]
    set('TypeOptions', next)
  }

  const mediaTypes = collectionType === 'movies' ? ['Movie'] : collectionType === 'tvshows' ? ['Series', 'Season', 'Episode'] : []
  const ignoredExtensions = (options.IgnoreFileExtensions || []).join(', ')
  const selectedMetadataLanguage = options.PreferredMetadataLanguage || 'zh-CN'
  const metadataLanguageOptions = metadataLanguages.some(language => language.Value === selectedMetadataLanguage)
    ? metadataLanguages
    : [{ Name: selectedMetadataLanguage, Value: selectedMetadataLanguage }, ...metadataLanguages]
  const localMetadataReaders = options.LocalMetadataReaderOrder?.length
    ? options.LocalMetadataReaderOrder
    : (options.DisabledLocalMetadataReaders || []).some(reader => reader.toLowerCase() === 'nfo')
      ? []
      : LOCAL_METADATA_READERS
  const previewMode = !options.EnableChapterImageExtraction
    ? 'never'
    : options.ExtractChapterImagesDuringLibraryScan
      ? 'scanandtask'
      : 'task'

  function setPreviewMode(mode: 'never' | 'task' | 'scanandtask') {
    onChange({
      ...options,
      EnableChapterImageExtraction: mode !== 'never',
      ExtractChapterImagesDuringLibraryScan: mode === 'scanandtask',
    })
  }

  return (
    <div className="modal-overlay" onClick={onClose}>
      <div className="modal library-options-modal" onClick={event => event.stopPropagation()}>
        <header className="library-options-header">
          <div>
            <h2>{libraryName}</h2>
            <span>媒体库设置</span>
          </div>
          <button type="button" className="icon-btn" title="关闭" onClick={onClose}><X size={20} /></button>
        </header>

        <div className="library-options-body">
          <SectionTitle>扫描</SectionTitle>
          <fieldset>
            <Toggle checked={!!options.EnableRealtimeMonitor} onChange={value => set('EnableRealtimeMonitor', value)} label="启用实时监视" />
            <Toggle checked={!!options.IgnoreHiddenFiles} onChange={value => set('IgnoreHiddenFiles', value)} label="忽略隐藏文件和目录" />
            <div className="form-group" style={{ marginTop: 14, marginBottom: 0 }}>
              <label>忽略的文件扩展名</label>
              <input
                value={ignoredExtensions}
                onChange={event => set('IgnoreFileExtensions', event.target.value.split(',').map(value => value.trim().replace(/^\./, '')).filter(Boolean))}
                placeholder="iso, img"
              />
            </div>
          </fieldset>

          <SectionTitle>删除</SectionTitle>
          <fieldset>
            <Toggle
              checked={!!options.LingerDeepDelete}
              onChange={value => set('LingerDeepDelete', value)}
              label="深度删除 STRM 本地目标"
              description="删除 .strm 时一并删除其指向的本地文件；HTTP(S) 等 URL 不会被请求或删除。此操作不可恢复。"
            />
          </fieldset>

          <SectionTitle>入库后自动处理</SectionTitle>
          <fieldset>
            <Toggle
              checked={options.LingerExtractMediaInfoDuringLibraryScan !== false}
              onChange={value => set('LingerExtractMediaInfoDuringLibraryScan', value)}
              label="提取媒体信息"
              description="读取时长、封装格式、视频和音频编码、字幕流等信息。"
            />
            <Toggle
              checked={options.LingerRefreshMetadataDuringLibraryScan !== false}
              onChange={value => set('LingerRefreshMetadataDuringLibraryScan', value)}
              label="刷新元数据和图片"
              description="按本媒体库配置的本地 NFO 与在线下载器顺序执行。"
            />
            {collectionType === 'tvshows' && (
              <>
                <Toggle
                  checked={!!options.EnableMarkerDetection}
                  onChange={value => set('EnableMarkerDetection', value)}
                  label="启用片头片尾探测"
                  description="分析同季剧集的重复音频，生成兼容 Emby 的跳过片头和片尾章节。"
                />
                {options.EnableMarkerDetection && (
                  <Toggle
                    checked={!!options.EnableMarkerDetectionDuringLibraryScan}
                    onChange={value => set('EnableMarkerDetectionDuringLibraryScan', value)}
                    label="新剧集入库后自动探测"
                    description="会在本批媒体信息提取完成后执行。"
                  />
                )}
              </>
            )}
            <div className="form-group" style={{ marginTop: 14, marginBottom: 0 }}>
              <label>自动处理最大并发数</label>
              <input
                type="number"
                min={1}
                max={16}
                value={options.LingerPostScanTaskConcurrency ?? 2}
                onChange={event => set(
                  'LingerPostScanTaskConcurrency',
                  Math.min(16, Math.max(1, Number(event.target.value) || 1)),
                )}
              />
              <div className="field-description">同一媒体库扫描后，同时处理媒体信息和元数据的任务数。片头片尾探测也使用这个上限。</div>
            </div>
          </fieldset>

          <SectionTitle>语言</SectionTitle>
          <fieldset>
            <div className="form-group" style={{ marginBottom: 0 }}>
              <label>首选元数据下载语言</label>
              <select value={selectedMetadataLanguage} onChange={event => set('PreferredMetadataLanguage', event.target.value)}>
                {metadataLanguageOptions.map(language => <option key={language.Value} value={language.Value}>{language.Name}</option>)}
              </select>
            </div>
          </fieldset>

          <SectionTitle>本地元数据</SectionTitle>
          <fieldset>
            <div className="field-description" style={{ margin: '0 0 10px' }}>读取器按显示顺序执行。</div>
            <ProviderList
              providers={localMetadataReaders}
              allProviders={LOCAL_METADATA_READERS}
              onChange={enabled => onChange({
                ...options,
                LocalMetadataReaderOrder: enabled,
                DisabledLocalMetadataReaders: LOCAL_METADATA_READERS.filter(reader => !enabled.includes(reader)),
              })}
            />
            <Toggle checked={!!options.SaveLocalMetadata} onChange={value => set('SaveLocalMetadata', value)} label="将元数据保存为 NFO" />
          </fieldset>

          {mediaTypes.map(type => {
            const option = getTypeOption(type)
            const metadataProviders = METADATA_FETCHERS[collectionType]?.[type] || []
            const imageProviders = IMAGE_FETCHERS[collectionType]?.[type] || []
            const label = type === 'Movie' ? '电影' : type === 'Series' ? '剧集' : type === 'Season' ? '季' : '单集'
            const enabledMetadata = option.MetadataFetcherOrder?.length ? option.MetadataFetcherOrder : option.MetadataFetchers
            const enabledImages = option.ImageFetcherOrder?.length ? option.ImageFetcherOrder : option.ImageFetchers
            return (
              <fieldset key={type}>
                <legend>{label}</legend>
                <div className="field-description" style={{ margin: '0 0 8px' }}>元数据下载器</div>
                <ProviderList providers={enabledMetadata || []} allProviders={metadataProviders} onChange={providers => setTypeOption(type, { MetadataFetchers: providers, MetadataFetcherOrder: providers })} />
                <div className="field-description" style={{ margin: '16px 0 8px' }}>图像获取器</div>
                <ProviderList providers={enabledImages || []} allProviders={imageProviders} onChange={providers => setTypeOption(type, { ImageFetchers: providers, ImageFetcherOrder: providers })} />
              </fieldset>
            )
          })}

          <SectionTitle>视频预览缩略图</SectionTitle>
          <fieldset>
            <div className="form-group" style={{ marginBottom: previewMode === 'never' ? 0 : 14 }}>
              <label>生成视频预览缩略图</label>
              <select value={previewMode} onChange={event => setPreviewMode(event.target.value as 'never' | 'task' | 'scanandtask')}>
                <option value="never">从不</option>
                <option value="task">作为计划任务</option>
                <option value="scanandtask">作为计划任务及媒体添加时</option>
              </select>
              <div className="field-description">计划任务会处理启用此选项的媒体库；入库模式会在扫描完成后额外处理新媒体。</div>
            </div>
            {previewMode !== 'never' && (
              <>
                <div className="form-group" style={{ marginBottom: 14 }}>
                <label>缩略图间隔</label>
                  <select value={options.ThumbnailImagesIntervalSeconds === 10 ? 10 : -1} onChange={event => set('ThumbnailImagesIntervalSeconds', Number(event.target.value))}>
                    {THUMBNAIL_INTERVAL_OPTIONS.map(option => <option key={option.value} value={option.value}>{option.label}</option>)}
                </select>
                </div>
                <Toggle checked={!!options.SaveLocalThumbnailSets} onChange={value => set('SaveLocalThumbnailSets', value)} label="将视频预览缩略图保存到媒体文件夹" />
              </>
            )}
          </fieldset>
        </div>

        {onSave && (
          <footer className="library-options-footer">
            <button type="button" className="btn-ghost" onClick={onClose}>取消</button>
            <button type="button" className="btn-primary" onClick={() => onSave(options)} disabled={saving}>{saving ? '保存中...' : '保存'}</button>
          </footer>
        )}
      </div>
    </div>
  )
}
