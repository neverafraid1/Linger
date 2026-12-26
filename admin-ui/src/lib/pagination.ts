export async function collectAllPages<T>(
  fetchPage: (offset: number, limit: number) => Promise<{ Items: T[]; TotalRecordCount: number }>,
  pageSize: number,
): Promise<T[]> {
  const first = await fetchPage(0, pageSize)
  const items = [...(first.Items || [])]
  while (items.length > 0 && items.length < first.TotalRecordCount) {
    const next = await fetchPage(items.length, pageSize)
    if (!next.Items?.length) break
    items.push(...next.Items)
  }
  return items
}

export function pageAfterRemoval(page: number, currentLength: number) {
  return currentLength === 1 && page > 0 ? page - 1 : page
}
