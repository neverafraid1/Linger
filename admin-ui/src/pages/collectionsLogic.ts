import type { BaseItem } from '../api'

export function getTmdbCollectionId(item: Pick<BaseItem, 'ProviderIds'>): string | null {
  const providerIds = item.ProviderIds
  if (!providerIds) return null
  for (const [key, value] of Object.entries(providerIds)) {
    if (key.toLowerCase() === 'tmdb' && typeof value === 'string' && value.trim()) {
      return value.trim()
    }
  }
  return null
}

export interface CollectionActionPermissions {
  canAdopt: boolean
  canDelete: boolean
  canEditMetadata: boolean
  canManageItems: boolean
}

type CollectionGovernance = Pick<BaseItem, 'CanDelete' | 'ProviderIds' | 'LinlangIsPrivateCollection'>

function isAdoptionCandidate(collection: CollectionGovernance): boolean {
  // Older responses without ownership information cannot establish shared scope.
  return collection.LinlangIsPrivateCollection === false && !getTmdbCollectionId(collection)
}

export function getCollectionActionPermissions(options: {
  collection: CollectionGovernance | null
  isAdmin: boolean
  curationLookupLoaded: boolean
  curationLookupFailed: boolean
  isUnadoptedSection?: boolean
}): CollectionActionPermissions {
  const {
    collection,
    isAdmin,
    curationLookupLoaded,
    curationLookupFailed,
    isUnadoptedSection = false,
  } = options

  if (!collection || curationLookupFailed || (isAdmin && !curationLookupLoaded)) {
    return {
      canAdopt: false,
      canDelete: false,
      canEditMetadata: false,
      canManageItems: false,
    }
  }

  return {
    canAdopt: isAdmin && isUnadoptedSection && isAdoptionCandidate(collection),
    canDelete: isUnadoptedSection
      ? collection.CanDelete === true || isAdmin
      : collection.CanDelete === true,
    canEditMetadata: isAdmin,
    canManageItems: collection.CanDelete === true,
  }
}

export function classifyAdminCollections(
  allBoxSets: BaseItem[],
  managedIds: ReadonlySet<string> | null,
  lookupFailed: boolean,
): { autoCollections: BaseItem[]; unadoptedCollections: BaseItem[] } {
  if (lookupFailed) {
    return {
      autoCollections: managedIds
        ? allBoxSets.filter(col => !managedIds.has(col.Id.trim()))
        : [...allBoxSets],
      unadoptedCollections: [],
    }
  }

  const autoCollections: BaseItem[] = []
  const unadoptedCollections: BaseItem[] = []
  for (const col of allBoxSets) {
    if (managedIds?.has(col.Id.trim())) {
      continue
    }
    if (isAdoptionCandidate(col)) {
      unadoptedCollections.push(col)
    } else {
      autoCollections.push(col)
    }
  }
  return { autoCollections, unadoptedCollections }
}
