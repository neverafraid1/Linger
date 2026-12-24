import { useRef, useState } from 'react'
import type { BaseItem } from '../api'
import { PAGE_SIZE } from './useCachedPage'

export function useSelectedItems<T extends string | { Id: string }>(
  setSelected: (selected: T | null) => void,
  fetchItems: (id: string, startIndex: number, limit: number) => Promise<{ Items: BaseItem[]; TotalRecordCount: number }>,
  setError: (error: string) => void,
  errorMessage: string,
) {
  const selectedIdRef = useRef<string | null>(null)
  const itemRequest = useRef(0)
  const [items, setItems] = useState<BaseItem[]>([])
  const [itemTotal, setItemTotal] = useState(0)
  const [itemPage, setItemPage] = useState(0)
  const [itemsLoading, setItemsLoading] = useState(false)

  function loadItems(id: string, page: number) {
    if (selectedIdRef.current !== id) return
    const request = ++itemRequest.current
    setItemsLoading(true)
    setError('')
    fetchItems(id, page * PAGE_SIZE, PAGE_SIZE)
      .then(result => {
        if (request !== itemRequest.current) return
        setItems(result.Items || [])
        setItemTotal(result.TotalRecordCount || 0)
        setItemPage(page)
      })
      .catch(err => {
        if (request === itemRequest.current) setError(err instanceof Error ? err.message : errorMessage)
      })
      .finally(() => {
        if (request === itemRequest.current) setItemsLoading(false)
      })
  }

  function select(selected: T) {
    const id = typeof selected === 'string' ? selected : selected.Id
    if (selectedIdRef.current !== id) setItems([])
    selectedIdRef.current = id
    setSelected(selected)
    loadItems(id, 0)
  }

  function clearSelection(id: string) {
    if (selectedIdRef.current !== id) return
    selectedIdRef.current = null
    itemRequest.current++
    setSelected(null)
    setItems([])
    setItemTotal(0)
    setItemsLoading(false)
  }

  return { items, itemTotal, itemPage, itemsLoading, loadItems, select, clearSelection }
}
