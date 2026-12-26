import type { CoverGeneratorApiAdapter } from '../../api'
import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import {
  CheckCircle2,
  Folder,
  Layers,
  LoaderCircle,
  RefreshCw,
  Save,
  SkipForward,
  SlidersHorizontal,
  Sparkles,
  WandSparkles,
  XCircle,
} from 'lucide-react'
import { formatDateTime, itemImageUrl } from '../../lib/format'
import { cn } from '../../lib/utils'
import {
  coverDefaults,
  coverDefaultsChanged,
  type CoverTemplateConfig,
  countEligibleBatchTargets,
  COVER_IMAGE_FORMATS,
  DEFAULT_COVER_BG_COLOR,
  formatBatchResultSummary,
  formatTargetBadge,
  getTemplateMeta,
  groupCoverTargets,
  normalizeHexColor,
  validateHexColor,
  type CoverBatchGenerateResponse,
  type CoverGeneratorConfigResponse,
  type CoverTargetSummaryDto,
} from '../../pages/coverGeneratorLogic'
import { useFeedback } from '../Feedback'
import SafeImage from '../SafeImage'
import { Button } from '../ui/button'
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from '../ui/dialog'
import { Field } from '../ui/input'
import { AlertBanner, Badge, LoadingState } from '../ui/primitives'
import { SwitchRow } from '../ui/switch'
import ColorControls from './ColorControls'
import FontControls from './FontControls'
import TemplateSelectorGrid from './TemplateSelectorGrid'
import SelectionModeChoice from './SelectionModeChoice'
import { useCoverFonts } from './useCoverFonts'

export interface BatchCoverGeneratorModalProps {
  /** API adapter for cover generator backend endpoints */
  apiAdapter: CoverGeneratorApiAdapter
  onClose: () => void
  onCompleted?: (result: CoverBatchGenerateResponse) => void
  onSaved?: (config: CoverGeneratorConfigResponse) => void
  /** Optional callback to open single-target customization for a row */
  onCustomizeTarget?: (targetKey: string) => void
}

export default function BatchCoverGeneratorModal({
  apiAdapter,
  onClose,
  onCompleted,
  onSaved,
  onCustomizeTarget,
}: BatchCoverGeneratorModalProps) {
  const { toast } = useFeedback()

  const [config, setConfig] = useState<CoverGeneratorConfigResponse | null>(null)
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState('')

  const [defaults, setDefaults] = useState<CoverTemplateConfig | null>(null)
  const respectManualCovers = defaults?.RespectManualCovers ?? true
  const [selectedKeys, setSelectedKeys] = useState<string[]>([])
  const [forceOverwriteManual, setForceOverwriteManual] = useState(false)

  const [savingDefaults, setSavingDefaults] = useState(false)
  const [runningBatch, setRunningBatch] = useState(false)
  const [batchResult, setBatchResult] = useState<CoverBatchGenerateResponse | null>(null)

  const mountedRef = useRef(true)

  useEffect(() => {
    mountedRef.current = true
    return () => {
      mountedRef.current = false
    }
  }, [])

  const applyLoadedConfig = useCallback((fresh: CoverGeneratorConfigResponse, resetSelection: boolean) => {
    setConfig(fresh)
    setDefaults(coverDefaults(fresh))
    if (resetSelection) {
      setSelectedKeys(
        fresh.Targets.filter(target => !target.Config.Excluded).map(target => target.TargetKey),
      )
    } else {
      const validKeys = new Set(fresh.Targets.map(target => target.TargetKey))
      setSelectedKeys(current => current.filter(key => validKeys.has(key)))
    }
  }, [])

  const loadConfig = useCallback(
    async (resetSelection: boolean) => {
      setLoading(true)
      setError('')
      try {
        const fresh = await apiAdapter.getConfig()
        if (!mountedRef.current) return
        applyLoadedConfig(fresh, resetSelection)
      } catch (err) {
        if (!mountedRef.current) return
        setError(err instanceof Error ? err.message : '加载批量封面配置失败')
      } finally {
        if (mountedRef.current) {
          setLoading(false)
        }
      }
    },
    [apiAdapter, applyLoadedConfig],
  )

  useEffect(() => {
    void loadConfig(true)
  }, [loadConfig])

  const targets = useMemo(() => config?.Targets ?? [], [config])
  const grouped = useMemo(() => groupCoverTargets(targets), [targets])
  const selectedKeySet = useMemo(() => new Set(selectedKeys), [selectedKeys])
  const selectedTargets = useMemo(
    () => targets.filter(target => selectedKeySet.has(target.TargetKey)),
    [targets, selectedKeySet],
  )

  const eligibility = useMemo(
    () => countEligibleBatchTargets(selectedTargets, respectManualCovers, forceOverwriteManual),
    [selectedTargets, respectManualCovers, forceOverwriteManual],
  )

  const defaultsDirty = defaults && config && coverDefaultsChanged(defaults, config)

  function updateDefaults(patch: Partial<CoverTemplateConfig>) {
    setDefaults(current => current && { ...current, ...patch })
  }

  const fontActions = useCoverFonts({
    apiAdapter, mountedRef, setConfig,
    onUploaded: uploaded => updateDefaults(uploaded.IsLatinOnly ? { DefaultEnglishFont: uploaded.Id } : { DefaultFont: uploaded.Id }),
    onDeleted: (id, fresh) => setDefaults(current => current && ({
      ...current,
      DefaultFont: current.DefaultFont === id ? fresh.DefaultFont : current.DefaultFont,
      DefaultEnglishFont: current.DefaultEnglishFont === id ? fresh.DefaultEnglishFont : current.DefaultEnglishFont,
    })),
  })

  function toggleTarget(targetKey: string) {
    setSelectedKeys(current =>
      current.includes(targetKey)
        ? current.filter(key => key !== targetKey)
        : [...current, targetKey],
    )
  }

  function selectEligibleOnly() {
    const summary = countEligibleBatchTargets(targets, respectManualCovers, forceOverwriteManual)
    setSelectedKeys(summary.eligibleTargetKeys)
  }

  function selectAllNonExcluded() {
    setSelectedKeys(targets.filter(item => !item.Config.Excluded).map(item => item.TargetKey))
  }

  function clearSelection() {
    setSelectedKeys([])
  }

  async function saveGlobalDefaults() {
    if (!defaults) throw new Error('封面配置尚未就绪')
    let normalizedColor = normalizeHexColor(defaults.DefaultBgColor) ?? DEFAULT_COVER_BG_COLOR
    if (defaults.DefaultColorMode === 'custom') {
      const checked = validateHexColor(defaults.DefaultBgColor)
      if (!checked.ok) {
        throw new Error(checked.error)
      }
      normalizedColor = checked.value
    }

    const updated = await apiAdapter.saveConfig({ ...defaults, DefaultBgColor: normalizedColor })
    if (mountedRef.current) {
      applyLoadedConfig(updated, false)
    }
    return updated
  }

  async function handleSaveDefaults() {
    setSavingDefaults(true)
    setError('')
    try {
      const updated = await saveGlobalDefaults()
      if (!mountedRef.current) return
      toast.success('全局封面默认配置已保存')
      onSaved?.(updated)
    } catch (err) {
      if (!mountedRef.current) return
      setError(err instanceof Error ? err.message : '保存全局默认配置失败')
    } finally {
      if (mountedRef.current) {
        setSavingDefaults(false)
      }
    }
  }

  async function handleRunBatch() {
    if (selectedKeys.length === 0) {
      setError('请至少选择一个媒体库或合集')
      return
    }
    setRunningBatch(true)
    setError('')
    setBatchResult(null)
    try {
      if (defaultsDirty) {
        const updated = await saveGlobalDefaults()
        onSaved?.(updated)
      }
      const result = await apiAdapter.generateBatch({
        TargetKeys: selectedKeys,
        Force: forceOverwriteManual,
      })
      if (!mountedRef.current) return
      setBatchResult(result)
      const summary = formatBatchResultSummary(result)
      if (result.Failed > 0) {
        toast.info(`批量封面生成完成：${summary}`)
      } else {
        toast.success(`批量封面生成完成：${summary}`)
      }
      onCompleted?.(result)
      // Reload config so thumbnails and status pills reflect the newly generated covers.
      const fresh = await apiAdapter.getConfig().catch(() => null)
      if (fresh && mountedRef.current) {
        applyLoadedConfig(fresh, false)
      }
    } catch (err) {
      if (!mountedRef.current) return
      setError(err instanceof Error ? err.message : '批量生成封面失败')
    } finally {
      if (mountedRef.current) {
        setRunningBatch(false)
      }
    }
  }

  const busy = savingDefaults || runningBatch

  const targetGroups: Array<{
    id: string
    title: string
    icon: typeof Folder
    items: CoverTargetSummaryDto[]
  }> = [
    { id: 'physical', title: '物理媒体库', icon: Folder, items: grouped.physicalLibraries },
    { id: 'virtual', title: '虚拟媒体库', icon: Sparkles, items: grouped.virtualLibraries },
    { id: 'collections', title: '合集', icon: Layers, items: grouped.collections },
  ]

  return (
    <Dialog open onOpenChange={open => { if (!open && !busy) onClose() }}>
      <DialogContent className="w-[min(980px,calc(100vw-32px))] h-[min(780px,90vh)] p-0 flex flex-col overflow-hidden">
        <div className="px-6 pt-5 pb-4 border-b border-line shrink-0 flex items-center justify-between gap-3 pr-14">
          <DialogHeader className="mb-0 pr-0">
            <DialogTitle className="flex items-center gap-2">
              <WandSparkles className="h-4 w-4 text-accent shrink-0" />
              <span>批量封面管理</span>
              {config && <Badge>{targets.length} 个目标</Badge>}
            </DialogTitle>
          </DialogHeader>
          <Button
            variant="ghost"
            size="sm"
            disabled={loading || busy}
            onClick={() => void loadConfig(false)}
          >
            <RefreshCw className={cn('h-3.5 w-3.5', loading && 'animate-spin')} />
            刷新
          </Button>
        </div>

        {loading && !config ? (
          <div className="flex-1 flex items-center justify-center">
            <LoadingState label="正在加载封面配置与目标列表..." />
          </div>
        ) : !config || !defaults ? (
          <div className="flex-1 p-6 space-y-4">
            <AlertBanner tone="error">{error || '无法加载批量封面配置'}</AlertBanner>
            <div className="flex justify-end gap-2">
              <Button variant="secondary" onClick={() => void loadConfig(true)}>
                重试
              </Button>
              <Button variant="ghost" onClick={onClose}>
                关闭
              </Button>
            </div>
          </div>
        ) : (
          <>
            <div className="flex-1 min-h-0 overflow-y-auto px-6 py-5 space-y-5">
              {error && (
                <AlertBanner tone="error" className="mb-0">
                  {error}
                </AlertBanner>
              )}

              {batchResult && (
                <div className="rounded-xl border border-accent/25 bg-accent-soft/45 p-4 space-y-3">
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <div className="flex items-center gap-2 text-[13px] font-semibold text-ink">
                      <CheckCircle2 className="h-4 w-4 text-success shrink-0" />
                      <span>批量生成结果</span>
                    </div>
                    <div className="text-xs font-semibold text-ink tabular-nums">
                      {formatBatchResultSummary(batchResult)}
                    </div>
                  </div>

                  {batchResult.Results.length > 0 && (
                    <div className="max-h-44 overflow-y-auto divide-y divide-line rounded-lg border border-line bg-surface">
                      {batchResult.Results.map(item => (
                        <div
                          key={item.TargetKey}
                          className="flex items-center justify-between gap-3 px-3 py-2 text-xs"
                        >
                          <div className="flex items-center gap-2 min-w-0">
                            {item.Status === 'generated' ? (
                              <CheckCircle2 className="h-3.5 w-3.5 text-success shrink-0" />
                            ) : item.Status === 'failed' ? (
                              <XCircle className="h-3.5 w-3.5 text-danger shrink-0" />
                            ) : (
                              <SkipForward className="h-3.5 w-3.5 text-ink-faint shrink-0" />
                            )}
                            <span className="font-medium text-ink truncate">{item.Name}</span>
                            {item.Error && (
                              <span className="text-danger truncate">{item.Error}</span>
                            )}
                          </div>
                          <Badge
                            tone={
                              item.Status === 'generated'
                                ? 'success'
                                : item.Status === 'failed'
                                  ? 'danger'
                                  : item.Status === 'skipped_manual'
                                    ? 'warning'
                                    : 'neutral'
                            }
                            className="shrink-0"
                          >
                            {item.Status === 'generated'
                              ? '已生成'
                              : item.Status === 'skipped_manual'
                                ? '跳过手动'
                                : item.Status === 'skipped_excluded'
                                  ? '已排除'
                                  : '失败'}
                          </Badge>
                        </div>
                      ))}
                    </div>
                  )}
                </div>
              )}

              {/* 全局默认策略 */}
              <div className="rounded-xl border border-line bg-canvas/40 p-4 space-y-4">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div className="flex items-center gap-2 text-[13px] font-semibold text-ink">
                    <SlidersHorizontal className="h-4 w-4 text-accent" />
                    <span>全局默认样式与策略</span>
                  </div>
                  {defaultsDirty && (
                    <Badge tone="warning">有未保存的默认更改</Badge>
                  )}
                </div>

                <Field label="默认封面模板">
                  <TemplateSelectorGrid
                    value={defaults.DefaultTemplate}
                    onChange={value => updateDefaults({ DefaultTemplate: value })}
                    disabled={busy}
                    compact
                  />
                </Field>

                <FontControls
                  fonts={config.Fonts}
                  chineseFont={defaults.DefaultFont}
                  englishFont={defaults.DefaultEnglishFont}
                  fontScale={defaults.DefaultFontScale}
                  onChineseFontChange={value => updateDefaults({ DefaultFont: value })}
                  onEnglishFontChange={value => updateDefaults({ DefaultEnglishFont: value })}
                  onFontScaleChange={value => updateDefaults({ DefaultFontScale: value })}
                  {...fontActions}
                  disabled={busy}
                />

                <div className="grid grid-cols-1 md:grid-cols-2 gap-4">
                  <Field label="默认选图策略">
                    <SelectionModeChoice
                      value={defaults.DefaultSelectionMode}
                      disabled={busy}
                      onChange={value => updateDefaults({ DefaultSelectionMode: value })}
                    />
                  </Field>

                  <Field label="默认输出格式">
                    <div className="grid grid-cols-2 gap-2">
                      {COVER_IMAGE_FORMATS.map(fmt => {
                        const active = defaults.DefaultOutputFormat === fmt.value
                        return (
                          <button
                            key={fmt.value}
                            type="button"
                            disabled={busy}
                            onClick={() => updateDefaults({ DefaultOutputFormat: fmt.value })}
                            className={cn(
                              'flex h-9 items-center justify-center gap-1.5 rounded-lg border px-2.5 text-xs font-medium transition-colors',
                              active
                                ? 'border-accent bg-accent-soft text-accent font-semibold'
                                : 'border-line bg-surface text-ink-muted hover:border-line-strong hover:text-ink',
                            )}
                          >
                            <span>{fmt.label}</span>
                          </button>
                        )
                      })}
                    </div>
                  </Field>
                </div>

                <Field label="默认背景色调">
                  <ColorControls
                    colorMode={defaults.DefaultColorMode}
                    bgColor={defaults.DefaultBgColor}
                    onColorModeChange={value => updateDefaults({ DefaultColorMode: value })}
                    onBgColorChange={value => updateDefaults({ DefaultBgColor: value })}
                    disabled={busy}
                  />
                </Field>

                <div className="rounded-lg border border-line bg-surface px-3.5 py-2.5">
                  <SwitchRow
                    label="保护手动上传的封面"
                    hint="开启后，定时任务与常规批量生成将跳过已手动设置封面的媒体库和合集"
                    checked={respectManualCovers}
                    onCheckedChange={value => updateDefaults({ RespectManualCovers: value })}
                    disabled={busy}
                  />
                </div>
              </div>

              {/* 目标列表（物理媒体库 / 虚拟媒体库 / 合集） */}
              <div className="rounded-xl border border-line bg-canvas/40 p-4 space-y-4">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div>
                    <div className="text-[13px] font-semibold text-ink">选择生成目标</div>
                    <div className="text-xs text-ink-muted tabular-nums">
                      已选 <span className="font-semibold text-ink">{eligibility.total}</span> 项 · 预计生成{' '}
                      <span className="font-semibold text-success">{eligibility.eligible}</span>
                      {eligibility.skippedManual > 0 && (
                        <>
                          {' '}· 跳过手动 <span className="font-semibold text-warning">{eligibility.skippedManual}</span>
                        </>
                      )}
                      {eligibility.skippedExcluded > 0 && (
                        <>
                          {' '}· 跳过排除 <span className="font-semibold text-ink-faint">{eligibility.skippedExcluded}</span>
                        </>
                      )}
                    </div>
                  </div>
                  <div className="flex flex-wrap items-center gap-1.5">
                    <Button variant="ghost" size="sm" disabled={busy} onClick={selectEligibleOnly}>
                      全选可生成
                    </Button>
                    <Button variant="ghost" size="sm" disabled={busy} onClick={selectAllNonExcluded}>
                      全选未排除
                    </Button>
                    <Button variant="ghost" size="sm" disabled={busy} onClick={clearSelection}>
                      清空
                    </Button>
                  </div>
                </div>

                {respectManualCovers && (
                  <label className="flex items-center gap-2.5 rounded-lg border border-line bg-surface px-3 py-2 text-xs text-ink-muted cursor-pointer select-none">
                    <input
                      type="checkbox"
                      checked={forceOverwriteManual}
                      disabled={busy}
                      onChange={event => setForceOverwriteManual(event.target.checked)}
                      className="h-3.5 w-3.5 rounded accent-sky-600"
                    />
                    <span>
                      本次强制覆盖手动封面（仅影响本次批量执行，不修改全局保护开关；已排除项目仍会跳过）
                    </span>
                  </label>
                )}

                {targets.length === 0 ? (
                  <div className="rounded-lg border border-line bg-surface py-10 text-center text-xs text-ink-faint">
                    暂无可生成封面的媒体库或合集
                  </div>
                ) : (
                  <div className="space-y-4">
                    {targetGroups.map(group => {
                      if (group.items.length === 0) return null
                      const GroupIcon = group.icon
                      return (
                        <div key={group.id} className="space-y-2">
                          <div className="flex items-center gap-1.5 text-xs font-semibold text-ink-muted">
                            <GroupIcon className="h-3.5 w-3.5 text-accent" />
                            <span>{group.title}</span>
                            <span className="text-ink-faint tabular-nums">({group.items.length})</span>
                          </div>
                          <div className="divide-y divide-line overflow-hidden rounded-xl border border-line bg-surface">
                            {group.items.map(target => {
                              const checked = selectedKeySet.has(target.TargetKey)
                              const badge = formatTargetBadge(target)
                              const effectiveAspect =
                                target.Config.AspectRatio ?? target.DefaultAspectRatio
                              const effectiveTemplate =
                                target.Config.Template ?? defaults.DefaultTemplate
                              const thumbSrc = target.HasPrimaryImage
                                ? itemImageUrl(target.Id, 'Primary', {
                                    tag: target.CurrentImageTag,
                                    maxWidth: 160,
                                    quality: 80,
                                  })
                                : null

                              return (
                                <div
                                  key={target.TargetKey}
                                  className={cn(
                                    'flex items-center gap-3 px-3.5 py-2.5 transition-colors',
                                    checked ? 'bg-accent-soft/25' : 'hover:bg-subtle/45',
                                  )}
                                >
                                  <input
                                    type="checkbox"
                                    aria-label={`选择 ${target.Name}`}
                                    checked={checked}
                                    disabled={busy}
                                    onChange={() => toggleTarget(target.TargetKey)}
                                    className="h-4 w-4 shrink-0 rounded accent-sky-600 cursor-pointer"
                                  />

                                  <div
                                    className={cn(
                                      'shrink-0 overflow-hidden rounded-md border border-line bg-subtle flex items-center justify-center',
                                      effectiveAspect === 'portrait_2x3' ? 'h-12 w-8' : 'h-10 w-[72px]',
                                    )}
                                  >
                                    <SafeImage
                                      src={thumbSrc}
                                      alt={target.Name}
                                      className="h-full w-full object-cover"
                                      fallback={<GroupIcon className="h-4 w-4 text-ink-faint" />}
                                    />
                                  </div>

                                  <div
                                    className="min-w-0 flex-1 cursor-pointer"
                                    onClick={() => {
                                      if (!busy) toggleTarget(target.TargetKey)
                                    }}
                                  >
                                    <div className="flex items-center gap-2 min-w-0">
                                      <span className="text-[13px] font-medium text-ink truncate">
                                        {target.Name}
                                      </span>
                                      <Badge tone={badge.tone} className="shrink-0">
                                        {badge.label}
                                      </Badge>
                                    </div>
                                    <div className="mt-0.5 flex flex-wrap items-center gap-x-2 gap-y-0.5 text-[11.5px] text-ink-faint">
                                      <span>{getTemplateMeta(effectiveTemplate).name}</span>
                                      <span>·</span>
                                      <span>
                                        {effectiveAspect === 'portrait_2x3' ? '2:3 竖版' : '16:9 横版'}
                                      </span>
                                      {target.Config.LastGeneratedAt && (
                                        <>
                                          <span>·</span>
                                          <span className="tabular-nums">
                                            更新于 {formatDateTime(target.Config.LastGeneratedAt)}
                                          </span>
                                        </>
                                      )}
                                    </div>
                                  </div>

                                  {onCustomizeTarget && (
                                    <Button
                                      variant="ghost"
                                      size="sm"
                                      disabled={busy}
                                      onClick={() => onCustomizeTarget(target.TargetKey)}
                                    >
                                      自定义
                                    </Button>
                                  )}
                                </div>
                              )
                            })}
                          </div>
                        </div>
                      )
                    })}
                  </div>
                )}
              </div>
            </div>

            <DialogFooter className="mt-0 border-t border-line bg-surface px-6 py-3.5 shrink-0 flex-wrap justify-between gap-2">
              <Button variant="ghost" disabled={busy} onClick={onClose}>
                关闭
              </Button>
              <div className="flex flex-wrap items-center gap-2">
                <Button
                  variant="secondary"
                  disabled={busy}
                  onClick={() => void handleSaveDefaults()}
                >
                  {savingDefaults ? (
                    <LoaderCircle className="h-4 w-4 animate-spin" />
                  ) : (
                    <Save className="h-4 w-4" />
                  )}
                  {savingDefaults ? '保存中...' : '保存全局默认'}
                </Button>
                <Button
                  variant="primary"
                  disabled={busy || selectedKeys.length === 0}
                  onClick={() => void handleRunBatch()}
                >
                  {runningBatch ? (
                    <LoaderCircle className="h-4 w-4 animate-spin" />
                  ) : (
                    <WandSparkles className="h-4 w-4" />
                  )}
                  {runningBatch
                    ? '正在批量生成...'
                    : eligibility.eligible > 0
                      ? `一键批量生成封面（${eligibility.eligible}）`
                      : '一键批量生成封面'}
                </Button>
              </div>
            </DialogFooter>
          </>
        )}
      </DialogContent>
    </Dialog>
  )
}
