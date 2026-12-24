// Missing fetchers inherit the order list. An explicit empty list disables all providers.
export function resolveEnabledProviders(fetchers?: string[] | null, order?: string[] | null): string[] {
  const priority = Array.isArray(order) ? order : []
  if (!Array.isArray(fetchers)) return priority
  const enabled = new Set(fetchers)
  const ordered = priority.filter(provider => enabled.has(provider))
  const included = new Set(ordered)
  return [...ordered, ...fetchers.filter(provider => !included.has(provider))]
}
