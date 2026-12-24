import type { BaseItem } from '../api'
import { itemImageUrl } from '../lib/format'
import SafeImage from './SafeImage'

export default function ItemThumbnail({
  item, compact = false, quality, alt = '',
}: {
  item: BaseItem
  compact?: boolean
  quality?: number
  alt?: string
}) {
  const tag = item.ImageTags?.Primary
  const size = compact ? 'h-11 w-7' : 'h-12 w-8'
  return (
    <SafeImage
      src={tag ? itemImageUrl(item.Id, 'Primary', { tag, maxHeight: 64, quality }) : null}
      alt={alt}
      className={`${size} shrink-0 rounded object-cover`}
      fallback={<div className={`${size} shrink-0 rounded bg-subtle`} />}
    />
  )
}
