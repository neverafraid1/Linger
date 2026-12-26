import { Film, Plus, X } from 'lucide-react'
import type { BaseItem } from '../api'
import { formatRuntime } from '../lib/format'
import { PAGE_SIZE } from '../lib/useCachedPage'
import { cn } from '../lib/utils'
import ItemThumbnail from './ItemThumbnail'
import { Button } from './ui/button'
import { Card, EmptyState, LoadingState, Pagination } from './ui/primitives'

interface MediaItemListProps {
  items: BaseItem[]
  loading: boolean
  page: number
  total: number
  playlist?: boolean
  onAdd?: () => void
  onRemove?: (item: BaseItem) => void
  onChange: (page: number) => void
}

export default function MediaItemList({
  items, loading, page, total, playlist, onAdd, onRemove, onChange,
}: MediaItemListProps) {
  return (
    <>
      <Card className={cn('divide-y divide-line overflow-hidden transition-opacity duration-150', loading && items.length > 0 && 'opacity-60')}>
        {loading && items.length === 0 ? (
          <LoadingState />
        ) : items.length === 0 ? (
          <EmptyState
            compact
            icon={<Film className="h-5 w-5" />}
            title={playlist ? '播放列表为空' : '合集为空'}
            action={onAdd && (
              <Button variant="secondary" size="sm" onClick={onAdd}>
                <Plus className="h-3.5 w-3.5" />
                添加媒体
              </Button>
            )}
          />
        ) : items.map((item, index) => (
          <div key={playlist ? item.PlaylistItemId || item.Id : item.Id} className="flex items-center gap-3 px-4 py-2.5 transition-colors hover:bg-subtle/60">
            {playlist && (
              <span className="w-6 text-right text-xs text-ink-faint tabular-nums shrink-0">
                {page * PAGE_SIZE + index + 1}
              </span>
            )}
            <ItemThumbnail item={item} compact={playlist} quality={playlist ? 80 : undefined} alt={playlist ? item.Name : undefined} />
            <div className="min-w-0 flex-1">
              <div className="truncate text-sm font-medium text-ink">
                {playlist && item.SeriesName ? `${item.SeriesName} · ` : ''}
                {item.Name}
              </div>
              <div className="text-xs text-ink-faint">
                {item.Type}
                {playlist && item.RunTimeTicks ? ` · ${formatRuntime(item.RunTimeTicks)}` : ''}
              </div>
            </div>
            {onRemove && (
              <Button variant="ghost" size="icon-sm" className="hover:text-danger hover:bg-danger-soft" title="移除" onClick={() => onRemove(item)}>
                <X className="h-4 w-4" />
              </Button>
            )}
          </div>
        ))}
      </Card>
      <Pagination page={page} totalPages={Math.ceil(total / PAGE_SIZE)} total={total} disabled={loading} onChange={onChange} />
    </>
  )
}
