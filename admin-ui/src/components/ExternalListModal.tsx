import { useEffect, useState, type FormEvent } from 'react'
import {
  Check,
  Database,
  Film,
  Globe,
  Layers,
  Link2,
  LoaderCircle,
  Tv,
  WandSparkles,
} from 'lucide-react'
import {
  api,
  type ExternalList,
  type ExternalListOutputMode,
  type ExternalListPreset,
  type ExternalListProvider,
  type Library,
} from '../api'
import { cn } from '../lib/utils'
import {
  applyExternalListPreset,
  AUTO_REFRESH_OPTIONS,
  createExternalListDraft,
  externalListOutputModeLabel,
  FALLBACK_EXTERNAL_LIST_PRESETS,
  validateExternalListDraft,
  type ExternalListFormDraft,
} from '../pages/externalListLogic'
import type { VirtualCollectionType } from '../pages/virtualLibraryLogic'
import { useFeedback } from './Feedback'
import { Button } from './ui/button'
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from './ui/dialog'
import { Field, Input } from './ui/input'
import { AlertBanner, Badge } from './ui/primitives'
import { Select } from './ui/select'
import { SwitchRow } from './ui/switch'

interface ExternalListModalProps {
  list?: ExternalList
  physicalLibraries: Library[]
  onClose: () => void
  onSaved: () => void
}

const COLLECTION_OPTIONS: Array<{
  value: VirtualCollectionType
  label: string
  icon: typeof Film
}> = [
  { value: 'movies', label: '电影', icon: Film },
  { value: 'tvshows', label: '电视剧', icon: Tv },
  { value: 'mixed', label: '电影与剧集', icon: Layers },
]

const REFRESH_SELECT_OPTIONS = AUTO_REFRESH_OPTIONS.map(option => ({
  value: String(option.value),
  label: option.label,
}))

export default function ExternalListModal({
  list,
  physicalLibraries,
  onClose,
  onSaved,
}: ExternalListModalProps) {
  const { toast } = useFeedback()
  const isEditing = Boolean(list)

  const [draft, setDraft] = useState<ExternalListFormDraft>(() => createExternalListDraft(list))
  const [presets, setPresets] = useState<ExternalListPreset[]>(FALLBACK_EXTERNAL_LIST_PRESETS)
  const [activePresetId, setActivePresetId] = useState<string | null>(null)
  const [saving, setSaving] = useState(false)
  const [error, setError] = useState('')

  useEffect(() => {
    if (isEditing) return
    let active = true
    api.getExternalListPresets()
      .then(result => {
        if (active && result.Items?.length) {
          setPresets(result.Items)
        }
      })
      .catch(() => {
        // Keep local fallback presets when endpoint is unavailable.
      })
    return () => {
      active = false
    }
  }, [isEditing])

  function updateDraft(patch: Partial<ExternalListFormDraft>) {
    setDraft(current => ({ ...current, ...patch }))
  }

  function handleSelectPreset(preset: ExternalListPreset) {
    setActivePresetId(preset.Id)
    setError('')
    setDraft(current => applyExternalListPreset(current, preset))
  }

  function toggleSourceLibrary(libraryId: string) {
    setDraft(current => {
      const exists = current.sourceLibraryIds.includes(libraryId)
      return {
        ...current,
        sourceLibraryIds: exists
          ? current.sourceLibraryIds.filter(id => id !== libraryId)
          : [...current.sourceLibraryIds, libraryId],
      }
    })
  }

  async function handleSubmit(event: FormEvent) {
    event.preventDefault()
    const validated = validateExternalListDraft(draft)
    if (!validated.ok) {
      setError(validated.error)
      return
    }

    setSaving(true)
    setError('')
    try {
      if (list) {
        await api.updateExternalList(list.Id, validated.updatePayload)
        toast.success('外部榜单已保存')
      } else {
        const created = await api.createExternalList(validated.payload)
        if (created.LastError?.trim()) {
          toast.info(`外部榜单已创建，但首次同步失败：${created.LastError}`)
        } else if (created.TotalEntries > 0) {
          toast.success(`外部榜单已创建，已入库 ${created.MatchedEntries} / ${created.TotalEntries} 条`)
        } else {
          toast.success(validated.payload.SyncNow ? '外部榜单已创建并完成同步' : '外部榜单已创建')
        }
      }
      onSaved()
      onClose()
    } catch (err) {
      setError(err instanceof Error ? err.message : list ? '保存失败' : '创建失败')
    } finally {
      setSaving(false)
    }
  }

  const providerCards: Array<{
    value: ExternalListProvider
    title: string
    description: string
    icon: typeof Link2
  }> = [
    {
      value: 'mdblist',
      title: 'MDBList 公开榜单',
      description: '粘贴公开 JSON 链接或 user/slug，免 API Key',
      icon: Link2,
    },
    {
      value: 'tmdb_list',
      title: 'TMDB 公开片单',
      description: '粘贴片单 ID 或链接，复用已配置的 TMDB Key',
      icon: Database,
    },
  ]

  const outputModeCards: Array<{
    value: ExternalListOutputMode
    title: string
    description: string
    icon: typeof Globe
  }> = [
    {
      value: 'virtual_library',
      title: '虚拟媒体库',
      description: '在客户端首页作为独立媒体库展示',
      icon: Globe,
    },
    {
      value: 'collection',
      title: '智能合集 (BoxSet)',
      description: '在 Emby 合集里自动维护排序与成员',
      icon: Layers,
    },
  ]

  return (
    <Dialog open onOpenChange={open => { if (!open && !saving) onClose() }}>
      <DialogContent className="w-[min(720px,calc(100vw-32px))] max-h-[88vh] p-0 flex flex-col overflow-hidden">
        <div className="px-6 pt-5 pb-4 border-b border-line shrink-0">
          <DialogHeader className="mb-0">
            <DialogTitle className="flex items-center gap-2">
              <Globe className="h-4 w-4 text-accent shrink-0" />
              <span className="truncate">
                {list ? `编辑外部榜单 · ${list.Name}` : '新建外部榜单'}
              </span>
            </DialogTitle>
          </DialogHeader>
        </div>

        <form onSubmit={handleSubmit} className="flex-1 min-h-0 flex flex-col overflow-hidden">
          <div className="flex-1 min-h-0 overflow-y-auto px-6 py-5 space-y-5">
            {error && <AlertBanner tone="error">{error}</AlertBanner>}

            {!isEditing && (
              <div className="rounded-xl border border-line bg-canvas/40 p-4 space-y-3">
                <div className="flex items-center gap-2 text-[13px] font-semibold text-ink">
                  <WandSparkles className="h-4 w-4 text-accent shrink-0" />
                  <span>一键精选榜单</span>
                  <span className="text-xs font-normal text-ink-faint">点击快速填充配置</span>
                </div>
                <div className="grid grid-cols-1 sm:grid-cols-3 gap-2">
                  {presets.map(preset => {
                    const selected = activePresetId === preset.Id
                    return (
                      <button
                        key={preset.Id}
                        type="button"
                        disabled={saving}
                        onClick={() => handleSelectPreset(preset)}
                        className={cn(
                          'rounded-lg border p-3 text-left transition-colors',
                          selected
                            ? 'border-accent bg-accent-soft/80 text-ink'
                            : 'border-line bg-surface hover:border-line-strong hover:bg-subtle/60',
                        )}
                      >
                        <div className="text-[13px] font-semibold text-ink truncate">{preset.Name}</div>
                        <p className="mt-1 text-[11.5px] leading-snug text-ink-muted line-clamp-2">
                          {preset.Description}
                        </p>
                      </button>
                    )
                  })}
                </div>
              </div>
            )}

            <div className="rounded-xl border border-line bg-canvas/40 p-4 space-y-4">
              <div className="text-[13px] font-semibold text-ink">数据源与基础信息</div>

              <Field label="榜单名称">
                <Input
                  value={draft.name}
                  onChange={e => updateDraft({ name: e.target.value })}
                  placeholder="例如：IMDb Top 250"
                  disabled={saving}
                  autoFocus={!isEditing}
                  required
                />
              </Field>

              <Field label="数据源">
                <div className="grid grid-cols-1 sm:grid-cols-2 gap-2.5">
                  {providerCards.map(item => {
                    const Icon = item.icon
                    const active = draft.provider === item.value
                    return (
                      <button
                        key={item.value}
                        type="button"
                        disabled={saving}
                        onClick={() => updateDraft({ provider: item.value })}
                        className={cn(
                          'flex items-start gap-3 rounded-xl border p-3.5 text-left transition-colors',
                          active
                            ? 'border-accent bg-accent-soft/80 text-ink'
                            : 'border-line bg-surface text-ink-muted hover:border-line-strong hover:text-ink',
                        )}
                      >
                        <Icon
                          className={cn(
                            'mt-0.5 h-4 w-4 shrink-0',
                            active ? 'text-accent' : 'text-ink-faint',
                          )}
                        />
                        <div className="min-w-0">
                          <div className="text-[13px] font-semibold text-ink">{item.title}</div>
                          <div className="mt-0.5 text-xs text-ink-muted leading-snug">
                            {item.description}
                          </div>
                        </div>
                      </button>
                    )
                  })}
                </div>
              </Field>

              {draft.provider === 'mdblist' ? (
                <Field
                  label="榜单地址 / 标识"
                  hint="支持公开 JSON 链接（如 https://mdblist.com/lists/user/slug/json）、榜单页面链接或 user/slug 简写，免 API Key"
                >
                  <Input
                    value={draft.sourceUrl}
                    onChange={e => updateDraft({ sourceUrl: e.target.value })}
                    placeholder="https://mdblist.com/lists/linaspurinis/top-250-movies/json 或 user/slug"
                    className="font-mono text-xs"
                    disabled={saving}
                    required
                  />
                </Field>
              ) : (
                <Field
                  label="TMDB 片单 ID / 链接"
                  hint="粘贴公开 TMDB 片单数字 ID 或页面链接，自动复用服务器已配置的 TMDB API Key"
                >
                  <Input
                    value={draft.sourceListId}
                    onChange={e => updateDraft({ sourceListId: e.target.value })}
                    placeholder="例如：8254123 或 https://www.themoviedb.org/list/8254123"
                    className="font-mono text-xs"
                    disabled={saving}
                    required
                  />
                </Field>
              )}
            </div>

            <div className="rounded-xl border border-line bg-canvas/40 p-4 space-y-4">
              <div className="text-[13px] font-semibold text-ink">展示形式与匹配范围</div>

              <Field label="输出形式">
                {isEditing ? (
                  <div className="flex items-center gap-2.5 pt-0.5">
                    <Badge tone="accent">{externalListOutputModeLabel(draft.outputMode)}</Badge>
                    <span className="text-xs text-ink-faint">输出形式在创建后固定，如需切换请新建榜单</span>
                  </div>
                ) : (
                  <div className="grid grid-cols-1 sm:grid-cols-2 gap-2.5">
                    {outputModeCards.map(item => {
                      const Icon = item.icon
                      const active = draft.outputMode === item.value
                      return (
                        <button
                          key={item.value}
                          type="button"
                          disabled={saving}
                          onClick={() => updateDraft({ outputMode: item.value })}
                          className={cn(
                            'flex items-start gap-3 rounded-xl border p-3.5 text-left transition-colors',
                            active
                              ? 'border-accent bg-accent-soft/80 text-ink'
                              : 'border-line bg-surface text-ink-muted hover:border-line-strong hover:text-ink',
                          )}
                        >
                          <Icon
                            className={cn(
                              'mt-0.5 h-4 w-4 shrink-0',
                              active ? 'text-accent' : 'text-ink-faint',
                            )}
                          />
                          <div className="min-w-0">
                            <div className="text-[13px] font-semibold text-ink">{item.title}</div>
                            <div className="mt-0.5 text-xs text-ink-muted leading-snug">
                              {item.description}
                            </div>
                          </div>
                        </button>
                      )
                    })}
                  </div>
                )}
              </Field>

              <div className="rounded-lg border border-line bg-surface px-3.5 py-2.5">
                <SwitchRow
                  label="显示完整榜单（含未入库条目）"
                  hint="开启后本地已入库条目可直接播放，未入库条目以虚拟卡片与海报占位展示，便于对照补片"
                  checked={draft.showMissingItems}
                  onCheckedChange={showMissingItems => updateDraft({ showMissingItems })}
                  disabled={saving}
                />
              </div>

              <Field label="内容类型">
                <div className="grid grid-cols-3 gap-2">
                  {COLLECTION_OPTIONS.map(option => {
                    const Icon = option.icon
                    const active = draft.collectionType === option.value
                    return (
                      <button
                        key={option.value}
                        type="button"
                        disabled={saving}
                        onClick={() => updateDraft({ collectionType: option.value })}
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

              <Field
                label="限定来源物理媒体库"
                hint={
                  draft.sourceLibraryIds.length === 0
                    ? '未限定来源：从全部有权限的物理媒体库中匹配榜单条目'
                    : `已限定 ${draft.sourceLibraryIds.length} 个物理媒体库参与匹配`
                }
              >
                {physicalLibraries.length === 0 ? (
                  <div className="text-xs text-ink-faint">暂无物理媒体库</div>
                ) : (
                  <div className="flex flex-wrap gap-2">
                    <button
                      type="button"
                      disabled={saving}
                      onClick={() => updateDraft({ sourceLibraryIds: [] })}
                      className={cn(
                        'inline-flex h-8 items-center gap-1.5 rounded-full border px-3 text-xs font-medium transition-colors',
                        draft.sourceLibraryIds.length === 0
                          ? 'border-accent bg-accent-soft text-accent font-semibold'
                          : 'border-line bg-surface text-ink-muted hover:border-line-strong hover:text-ink',
                      )}
                    >
                      {draft.sourceLibraryIds.length === 0 && <Check className="h-3 w-3" />}
                      全部有权限的物理媒体库
                    </button>
                    {physicalLibraries.map(item => {
                      const selected = draft.sourceLibraryIds.includes(item.Id)
                      return (
                        <button
                          key={item.Id}
                          type="button"
                          disabled={saving}
                          onClick={() => toggleSourceLibrary(item.Id)}
                          className={cn(
                            'inline-flex h-8 items-center gap-1.5 rounded-full border px-3 text-xs font-medium transition-colors',
                            selected
                              ? 'border-accent bg-accent-soft text-accent font-semibold'
                              : 'border-line bg-surface text-ink-muted hover:border-line-strong hover:text-ink',
                          )}
                        >
                          {selected && <Check className="h-3 w-3" />}
                          <span>{item.Name}</span>
                        </button>
                      )
                    })}
                  </div>
                )}
              </Field>
            </div>

            <div className="rounded-xl border border-line bg-canvas/40 p-4 space-y-4">
              <div className="text-[13px] font-semibold text-ink">同步计划与排序控制</div>

              <div className="grid grid-cols-1 sm:grid-cols-2 gap-3.5">
                <Field label="自动刷新周期">
                  <Select
                    aria-label="自动刷新周期"
                    value={String(draft.autoRefreshHours)}
                    onValueChange={value => updateDraft({ autoRefreshHours: Number(value) })}
                    options={REFRESH_SELECT_OPTIONS}
                    disabled={saving}
                  />
                </Field>

                <Field label="最大条目数">
                  <Input
                    type="number"
                    min={1}
                    max={500}
                    value={draft.maxItems}
                    onChange={e => updateDraft({ maxItems: e.target.value })}
                    placeholder="留空不限，最大 500"
                    disabled={saving}
                  />
                </Field>
              </div>

              <Field
                label="置顶条目 ID"
                hint="逗号分隔的本地媒体 ID；置顶条目优先展示在榜单最前"
              >
                <Input
                  value={draft.pinnedItemIdsText}
                  onChange={e => updateDraft({ pinnedItemIdsText: e.target.value })}
                  placeholder="例如：1024, 2048"
                  className="font-mono text-xs"
                  disabled={saving}
                />
              </Field>

              <div className="rounded-lg border border-line bg-surface px-3.5 py-2.5">
                {isEditing ? (
                  <SwitchRow
                    label="启用该外部榜单"
                    hint="关闭后将暂停定时自动刷新，已同步的数据与关联目标保持不变"
                    checked={draft.enabled}
                    onCheckedChange={enabled => updateDraft({ enabled })}
                    disabled={saving}
                  />
                ) : (
                  <SwitchRow
                    label="创建后立即同步一次"
                    hint="创建完成后立即拉取远端片单并匹配本地媒体库"
                    checked={draft.syncNow}
                    onCheckedChange={syncNow => updateDraft({ syncNow })}
                    disabled={saving}
                  />
                )}
              </div>
            </div>
          </div>

          <DialogFooter className="mt-0 border-t border-line bg-surface px-6 py-3.5 shrink-0">
            <Button variant="ghost" disabled={saving} onClick={onClose}>
              取消
            </Button>
            <Button type="submit" variant="primary" disabled={saving}>
              {saving ? (
                <LoaderCircle className="h-4 w-4 animate-spin" />
              ) : (
                <Globe className="h-4 w-4" />
              )}
              {saving
                ? isEditing
                  ? '保存中...'
                  : draft.syncNow
                    ? '创建并同步中...'
                    : '创建中...'
                : isEditing
                  ? '保存'
                  : draft.syncNow
                    ? '创建并同步'
                    : '创建'}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  )
}
