export function selectedRows<T extends { Id: string }>(items: readonly T[], selected: ReadonlySet<string>): T[] {
  return items.filter(item => selected.has(item.Id))
}
