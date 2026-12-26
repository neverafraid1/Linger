import { Layers, MoreHorizontal, RefreshCw, SlidersHorizontal, Sparkles, Trash2, WandSparkles } from 'lucide-react'
import { type VirtualLibrary } from '../../api'
import SafeImage from '../../components/SafeImage'
import { Button } from '../../components/ui/button'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '../../components/ui/dropdown-menu'
import { AlertBanner, Badge, Card, EmptyState, LoadingState } from '../../components/ui/primitives'
import { formatDateTime, formatRelativeTime, itemImageUrl } from '../../lib/format'
import { cn } from '../../lib/utils'
import { formatVirtualLibrarySummary, virtualCollectionTypeLabel, virtualOutputModeLabel } from '../virtualLibraryLogic'
import type { CurationPanelProps, SmartRuleModalState } from './types'
import { useManualCovers } from '../../components/useManualCovers'
import { invalidateAllCurationCaches } from '../../lib/viewCache'

export default function SmartRuleList({
  data: { items, error, loading, hasLoaded, load }, pendingIds, physicalNameById,
  onEdit, onSync, onDelete, onDesignCover,
}: CurationPanelProps<VirtualLibrary, SmartRuleModalState>) {
  const manualCovers = useManualCovers(() => {
    invalidateAllCurationCaches()
    void load()
  })

  return (
    <>
      {manualCovers.fileInput}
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
            icon={<Sparkles className="h-5 w-5" />}
            title="暂无条件编排规则"
            action={
              <div className="flex flex-wrap items-center justify-center gap-2">
                <Button
                  variant="secondary"
                  onClick={() => onEdit({ mode: 'create', initialOutputMode: 'collection' })}
                >
                  <Layers className="h-4 w-4" />
                  新建智能合集
                </Button>
                <Button
                  variant="primary"
                  onClick={() => onEdit({ mode: 'create', initialOutputMode: 'virtual_library' })}
                >
                  <Sparkles className="h-4 w-4" />
                  新建虚拟库
                </Button>
              </div>
            }
          />
        </Card>
      ) : (
        <div className="grid grid-cols-1 gap-3">
          {items.map(item => {
            const isCollection = item.OutputMode === 'collection'
            const isSyncing = pendingIds.has(item.Id)
            const summaryTags = formatVirtualLibrarySummary(item.Config, physicalNameById)
            const coverTargetKey = isCollection ? `collection:${item.Id}` : `library:${item.Id}`

            return (
              <Card key={`${item.OutputMode}:${item.Id}`} className="p-4">
                <div className="flex flex-col sm:flex-row sm:items-center justify-between gap-4">
                  <div className="flex items-center gap-4 min-w-0 flex-1">
                    <div
                      className={cn(
                        'relative shrink-0 overflow-hidden rounded-lg border flex items-center justify-center',
                        isCollection ? 'h-16 w-11' : 'h-16 w-28',
                        !item.PrimaryImageTag
                          ? 'border-accent/25 bg-accent-soft/60'
                          : 'border-line bg-subtle',
                      )}
                    >
                      <SafeImage
                        src={
                          item.PrimaryImageTag
                            ? itemImageUrl(item.Id, 'Primary', { tag: item.PrimaryImageTag })
                            : null
                        }
                        alt={item.Name}
                        className="h-full w-full object-cover"
                        fallback={
                          isCollection ? (
                            <Layers className="h-5 w-5 text-accent" />
                          ) : (
                            <Sparkles className="h-5 w-5 text-accent" />
                          )
                        }
                      />
                    </div>

                    <div className="min-w-0 flex-1">
                      <div className="flex items-center gap-2 flex-wrap">
                        <span className="text-[15px] font-semibold text-ink truncate">{item.Name}</span>
                        <Badge tone="accent">
                          {isCollection ? (
                            <Layers className="h-3 w-3" />
                          ) : (
                            <Sparkles className="h-3 w-3" />
                          )}
                          {virtualOutputModeLabel(item.OutputMode)}
                        </Badge>
                        <Badge tone="neutral">{virtualCollectionTypeLabel(item.CollectionType)}</Badge>
                        {typeof item.MatchedCount === 'number' && (
                          <Badge tone="neutral" className="tabular-nums">
                            {isCollection ? `成员 ${item.MatchedCount} 项` : `命中 ${item.MatchedCount} 项`}
                          </Badge>
                        )}
                        {item.LastSyncedAt && (
                          <span
                            className="text-xs text-ink-faint tabular-nums"
                            title={formatDateTime(item.LastSyncedAt)}
                          >
                            上次同步：{formatRelativeTime(item.LastSyncedAt, {
                              justNow: true,
                              includeTimeOnFallback: true,
                            })}
                          </span>
                        )}
                      </div>

                      {item.Overview?.trim() && (
                        <p className="mt-1 text-xs text-ink-muted line-clamp-2">{item.Overview}</p>
                      )}

                      <div className="mt-1.5 flex flex-wrap gap-1.5">
                        {summaryTags.length > 0 ? (
                          summaryTags.map(tag => (
                            <span
                              key={tag}
                              className="inline-flex items-center rounded-md border border-line bg-subtle/80 px-2 py-0.5 text-[11.5px] text-ink-muted"
                            >
                              {tag}
                            </span>
                          ))
                        ) : (
                          <span className="text-xs text-ink-faint">
                            {isCollection
                              ? '按范围自动聚合全部匹配媒体并维护 BoxSet 合集成员'
                              : '匹配全部有权限的媒体内容'}
                          </span>
                        )}
                      </div>
                    </div>
                  </div>

                  <div className="flex items-center gap-1.5 flex-wrap sm:justify-end shrink-0">
                    {isCollection && (
                      <Button
                        variant="secondary"
                        size="sm"
                        disabled={isSyncing}
                        onClick={() => void onSync(item)}
                      >
                        <RefreshCw className={cn('h-3.5 w-3.5', isSyncing && 'animate-spin')} />
                        {isSyncing ? '同步中...' : '同步成员'}
                      </Button>
                    )}

                    <Button
                      variant="secondary"
                      size="sm"
                      disabled={isSyncing}
                      onClick={() => onEdit({ mode: 'edit', rule: item })}
                    >
                      <SlidersHorizontal className="h-3.5 w-3.5" />
                      编辑规则
                    </Button>

                    <Button
                      variant="secondary"
                      size="sm"
                      disabled={isSyncing}
                      onClick={() => onDesignCover(coverTargetKey, item.Name)}
                    >
                      <WandSparkles className="h-3.5 w-3.5" />
                      设计封面
                    </Button>

                    <DropdownMenu>
                      <DropdownMenuTrigger asChild>
                        <Button variant="ghost" size="icon-sm" aria-label="更多操作" disabled={isSyncing}>
                          <MoreHorizontal className="h-4 w-4" />
                        </Button>
                      </DropdownMenuTrigger>
                      <DropdownMenuContent align="end">
                        {manualCovers.menuItems(item)}
                        <DropdownMenuSeparator />
                        <DropdownMenuItem danger onSelect={() => void onDelete(item)}>
                          <Trash2 className="h-3.5 w-3.5" />
                          {isCollection ? '删除智能合集' : '删除虚拟库'}
                        </DropdownMenuItem>
                      </DropdownMenuContent>
                    </DropdownMenu>
                  </div>
                </div>
              </Card>
            )
          })}
        </div>
      )}
    </>
  )
}
