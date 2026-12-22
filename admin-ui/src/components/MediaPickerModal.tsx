import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { Check, Film, LoaderCircle, Search } from 'lucide-react'
import { api, type BaseItem } from '../api'
import { itemImageUrl } from '../lib/format'
import SafeImage from './SafeImage'
import { Button } from './ui/button'
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from './ui/dialog'
import { Input } from './ui/input'
import { AlertBanner, EmptyState, LoadingState, Pagination } from './ui/primitives'
import { cn } from '../lib/utils'

type MediaPickerModalProps = {
  title: string
  excludeIds: string[]
  submitLabel: string
  onClose: () => void
  onSubmit: (itemIds: string[]) => Promise<void>
}

const PAGE_SIZE = 50

function itemSubtitle(item: BaseItem): string {
  const parts = [item.Type]
  if (item.SeriesName) parts.push(item.SeriesName)
  if (item.ProductionYear) parts.push(String(item.ProductionYear))
  return parts.join(' · ')
}

export default function MediaPickerModal({
  title,
  excludeIds,
  submitLabel,
  onClose,
  onSubmit,
}: MediaPickerModalProps) {
  const [query, setQuery] = useState('')
  const [committedQuery, setCommittedQuery] = useState('')
  const [items, setItems] = useState<BaseItem[]>([])
  const [selectedIds, setSelectedIds] = useState<string[]>([])
  const [loading, setLoading] = useState(true)
  const [saving, setSaving] = useState(false)
  const [error, setError] = useState('')
  const [page, setPage] = useState(0)
  const [total, setTotal] = useState(0)
  const requestSequence = useRef(0)
  const excludeKey = excludeIds.join(',')
  const excluded = useMemo(() => new Set(excludeKey ? excludeKey.split(',') : []), [excludeKey])

  const load = useCallback(
    async (searchTerm: string, pageNumber = 0) => {
      const request = ++requestSequence.current
      const normalized = searchTerm.trim()
      setCommittedQuery(normalized)
      setLoading(true)
      setError('')
      try {
        const result = await api.getItems({
          Recursive: true,
          IncludeItemTypes: 'Movie,Series,Episode',
          ExcludeItemIds: excludeKey || undefined,
          SearchTerm: normalized || undefined,
          SortBy: 'SortName',
          SortOrder: 'Ascending',
          Fields: 'PrimaryImageAspectRatio,SeriesName',
          StartIndex: pageNumber * PAGE_SIZE,
          Limit: PAGE_SIZE,
        })
        if (request !== requestSequence.current) return
        setItems((result.Items || []).filter(item => !excluded.has(item.Id)))
        setSelectedIds(current => current.filter(id => !excluded.has(id)))
        setPage(pageNumber)
        setTotal(result.TotalRecordCount || 0)
      } catch (requestError) {
        if (request === requestSequence.current) {
          setError(requestError instanceof Error ? requestError.message : '读取媒体失败')
        }
      } finally {
        if (request === requestSequence.current) setLoading(false)
      }
    },
    [excludeKey, excluded],
  )

  useEffect(() => { void load('') }, [load])

  function toggle(id: string) {
    setSelectedIds(current => (current.includes(id) ? current.filter(value => value !== id) : [...current, id]))
  }

  async function submit() {
    if (selectedIds.length === 0) return
    setSaving(true)
    setError('')
    try {
      await onSubmit(selectedIds)
      onClose()
    } catch (requestError) {
      setError(requestError instanceof Error ? requestError.message : '保存失败')
    } finally {
      setSaving(false)
    }
  }

  return (
    <Dialog open onOpenChange={open => { if (!open && !saving) onClose() }}>
      <DialogContent className="w-[min(680px,calc(100vw-32px))] h-[min(640px,86vh)] p-0 flex flex-col overflow-hidden">
        <div className="px-6 pt-5 pb-3 border-b border-line shrink-0 space-y-3">
          <DialogHeader className="mb-0">
            <DialogTitle>{title}</DialogTitle>
          </DialogHeader>

          <form onSubmit={event => { event.preventDefault(); void load(query, 0) }} className="flex gap-2">
            <Input
              aria-label="搜索媒体"
              value={query}
              onChange={event => setQuery(event.target.value)}
              placeholder="搜索电影、剧集或单集"
              autoFocus
              disabled={saving}
            />
            <Button type="submit" variant="secondary" disabled={loading || saving}>
              <Search className="h-4 w-4" />
            </Button>
          </form>
        </div>

        <div className="flex-1 min-h-0 flex flex-col px-6 py-4 overflow-hidden">
          {error && <AlertBanner tone="error">{error}</AlertBanner>}

          <div className="flex-1 min-h-0 overflow-y-auto rounded-xl border border-line bg-canvas/40 divide-y divide-line">
            {loading ? (
              <LoadingState />
            ) : items.length === 0 ? (
              <EmptyState compact icon={<Film className="h-5 w-5" />} title="没有可添加的媒体" />
            ) : (
              items.map(item => {
                const selected = selectedIds.includes(item.Id)
                return (
                  <label
                    key={item.Id}
                    className={cn(
                      'flex items-center gap-3 px-3.5 py-2.5 transition-colors',
                      saving ? 'cursor-default' : 'cursor-pointer hover:bg-subtle',
                      selected && 'bg-accent-soft',
                    )}
                  >
                    <input
                      type="checkbox"
                      checked={selected}
                      onChange={() => toggle(item.Id)}
                      disabled={saving}
                      className="h-4 w-4 accent-sky-500"
                    />
                    <SafeImage
                      src={
                        item.ImageTags?.Primary
                          ? itemImageUrl(item.Id, 'Primary', {
                              tag: item.ImageTags.Primary,
                              maxHeight: 64,
                              quality: 80,
                            })
                          : null
                      }
                      alt=""
                      className="h-12 w-8 shrink-0 rounded object-cover"
                      fallback={<div className="h-12 w-8 shrink-0 rounded bg-subtle" />}
                    />
                    <span className="min-w-0 flex-1">
                      <span className="block truncate text-sm font-medium text-ink">
                        {item.SeriesName ? `${item.SeriesName} · ${item.Name}` : item.Name}
                      </span>
                      <span className="block text-xs text-ink-faint">{itemSubtitle(item)}</span>
                    </span>
                    {selected && <Check className="h-4 w-4 shrink-0 text-accent" />}
                  </label>
                )
              })
            )}
          </div>

          <Pagination
            page={page}
            totalPages={Math.ceil(total / PAGE_SIZE)}
            disabled={loading || saving}
            onChange={next => void load(committedQuery, next)}
          />
        </div>

        <DialogFooter className="mt-0 justify-between border-t border-line bg-surface px-6 py-3.5 shrink-0">
          <span className="text-xs text-ink-muted tabular-nums">已选 {selectedIds.length} 项</span>
          <div className="flex gap-2">
            <Button variant="ghost" disabled={saving} onClick={onClose}>取消</Button>
            <Button variant="primary" disabled={saving || selectedIds.length === 0} onClick={() => void submit()}>
              {saving ? <LoaderCircle className="h-4 w-4 animate-spin" /> : <Check className="h-4 w-4" />}
              {submitLabel}
            </Button>
          </div>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
