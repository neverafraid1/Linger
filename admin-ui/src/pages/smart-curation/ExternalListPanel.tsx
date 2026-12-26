import { Globe, Layers, Pencil, RefreshCw, Trash2, WandSparkles } from 'lucide-react'
import { type ExternalList } from '../../api'
import { Button } from '../../components/ui/button'
import { AlertBanner, Badge, Card, EmptyState, LoadingState } from '../../components/ui/primitives'
import { formatDateTime, formatRelativeTime } from '../../lib/format'
import { cn } from '../../lib/utils'
import {
  externalListOutputModeLabel,
  externalListProviderLabel,
  externalListStatusBadge,
  formatAutoRefreshLabel,
  formatExternalListProgress,
  formatExternalListSource,
} from '../externalListLogic'
import { virtualCollectionTypeLabel } from '../virtualLibraryLogic'
import type { CurationPanelProps, ExternalListModalState } from './types'

export default function ExternalListPanel({
  data: { items, error, loading, hasLoaded, load }, pendingIds, physicalNameById,
  onEdit, onSync, onDelete, onDesignCover,
}: CurationPanelProps<ExternalList, ExternalListModalState>) {
  return (
    <>
      {error && (
        <AlertBanner
          tone="error"
          action={!hasLoaded && <Button size="sm" onClick={() => void load({ silent: false })}>重试</Button>}
        >
          {error}
        </AlertBanner>
      )}

      {loading && !hasLoaded ? (
        <LoadingState />
      ) : items.length === 0 ? (
        <Card>
          <EmptyState
            icon={<Globe className="h-5 w-5" />}
            title="暂无外部榜单"
            action={
              <Button variant="primary" onClick={() => onEdit({ mode: 'create' })}>
                <Globe className="h-4 w-4" />
                新建外部榜单
              </Button>
            }
          />
        </Card>
      ) : (
        <div className="grid grid-cols-1 gap-3">
          {items.map(list => {
            const status = externalListStatusBadge(list)
            const isSyncing = pendingIds.has(list.Id)
            const sourceText = formatExternalListSource(list)
            const scopeNames = list.SourceLibraryIds.map(id => physicalNameById[id] || `#${id}`)
            const coverTargetKey =
              list.OutputMode === 'collection'
                ? list.TargetCollectionId
                  ? `collection:${list.TargetCollectionId}`
                  : null
                : list.TargetLibraryId
                  ? `library:${list.TargetLibraryId}`
                  : null

            return (
              <Card key={list.Id} className="p-4">
                <div className="flex flex-col sm:flex-row sm:items-start justify-between gap-4">
                  <div className="flex items-start gap-3.5 min-w-0 flex-1">
                    <div className="flex h-11 w-11 shrink-0 items-center justify-center rounded-xl border border-accent/25 bg-accent-soft/60 text-accent">
                      {list.OutputMode === 'collection' ? (
                        <Layers className="h-5 w-5" />
                      ) : (
                        <Globe className="h-5 w-5" />
                      )}
                    </div>
                    <div className="min-w-0 flex-1">
                      <div className="flex items-center gap-2 flex-wrap">
                        <span className="text-[15px] font-semibold text-ink truncate">{list.Name}</span>
                        <Badge tone="accent">{externalListProviderLabel(list.Provider)}</Badge>
                        <Badge tone="neutral">{externalListOutputModeLabel(list.OutputMode)}</Badge>
                        <Badge tone="neutral">{virtualCollectionTypeLabel(list.CollectionType)}</Badge>
                        {list.ShowMissingItems && <Badge tone="accent">完整榜单</Badge>}
                        <Badge tone={status.tone}>{status.label}</Badge>
                        {!list.Enabled && <Badge tone="neutral">已停用</Badge>}
                      </div>

                      {list.Overview?.trim() && (
                        <p className="mt-1 text-xs text-ink-muted line-clamp-2">{list.Overview}</p>
                      )}

                      <div className="mt-1.5 flex flex-wrap items-center gap-x-3 gap-y-1 text-xs text-ink-muted tabular-nums">
                        <span className="font-medium text-ink">{formatExternalListProgress(list)}</span>
                        {sourceText && (
                          <span
                            className="font-mono text-ink-muted truncate max-w-[360px]"
                            title={sourceText}
                          >
                            {sourceText}
                          </span>
                        )}
                        <span>{formatAutoRefreshLabel(list.AutoRefreshHours)}</span>
                        {list.LastSyncedAt && (
                          <span title={formatDateTime(list.LastSyncedAt)}>
                            上次同步：{formatRelativeTime(list.LastSyncedAt, {
                              justNow: true,
                              includeTimeOnFallback: true,
                            })}
                          </span>
                        )}
                      </div>

                      {(scopeNames.length > 0 || list.MaxItems != null || list.PinnedItemIds.length > 0) && (
                        <div className="mt-2 flex flex-wrap gap-1.5">
                          {scopeNames.length > 0 && (
                            <span className="inline-flex items-center rounded-md border border-line bg-subtle/80 px-2 py-0.5 text-[11.5px] text-ink-muted">
                              来源：{scopeNames.join('、')}
                            </span>
                          )}
                          {list.MaxItems != null && (
                            <span className="inline-flex items-center rounded-md border border-line bg-subtle/80 px-2 py-0.5 text-[11.5px] text-ink-muted tabular-nums">
                              上限 {list.MaxItems} 条
                            </span>
                          )}
                          {list.PinnedItemIds.length > 0 && (
                            <span className="inline-flex items-center rounded-md border border-line bg-subtle/80 px-2 py-0.5 text-[11.5px] text-ink-muted tabular-nums">
                              置顶 {list.PinnedItemIds.length} 条
                            </span>
                          )}
                        </div>
                      )}
                    </div>
                  </div>

                  <div className="flex items-center gap-1.5 flex-wrap sm:justify-end shrink-0">
                    <Button
                      variant="secondary"
                      size="sm"
                      disabled={isSyncing}
                      onClick={() => void onSync(list)}
                    >
                      <RefreshCw className={cn('h-3.5 w-3.5', isSyncing && 'animate-spin')} />
                      {isSyncing ? '同步中...' : '立即同步'}
                    </Button>
                    {coverTargetKey && (
                      <Button
                        variant="secondary"
                        size="sm"
                        disabled={isSyncing}
                        onClick={() => onDesignCover(coverTargetKey, list.Name)}
                      >
                        <WandSparkles className="h-3.5 w-3.5" />
                        设计封面
                      </Button>
                    )}
                    <Button
                      variant="secondary"
                      size="sm"
                      disabled={isSyncing}
                      onClick={() => onEdit({ mode: 'edit', list })}
                    >
                      <Pencil className="h-3.5 w-3.5" />
                      编辑
                    </Button>
                    <Button
                      variant="ghost"
                      size="sm"
                      className="text-danger hover:bg-danger-soft hover:text-danger"
                      disabled={isSyncing}
                      onClick={() => void onDelete(list)}
                    >
                      <Trash2 className="h-3.5 w-3.5" />
                      删除
                    </Button>
                  </div>
                </div>

                {list.LastError && (
                  <AlertBanner tone="error" className="mt-3 mb-0">
                    {list.LastError}
                  </AlertBanner>
                )}
              </Card>
            )
          })}
        </div>
      )}
    </>
  )
}
