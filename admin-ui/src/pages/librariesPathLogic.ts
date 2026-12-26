import type { Library, MediaPathInfo } from '../api'
import { DEFAULT_LIBRARY_OPTIONS } from '../types/library.js'

export type LibraryPathChange =
  | { type: 'add' | 'update'; info: MediaPathInfo }
  | { type: 'remove'; path: string }

function mediaPathInfos(library: Library) {
  const configured = library.LibraryOptions?.PathInfos ?? []
  return Array.from(new Set(library.Locations), path => ({
    Path: path,
    NetworkPath: configured.find(info => info.Path === path)?.NetworkPath,
  }))
}

export function libraryFolderState(library: Library, editingPath: string | null) {
  const entries = mediaPathInfos(library)
  const editingEntry = entries.find(entry => entry.Path === editingPath) ?? null
  return { entries, editingEntry }
}

export function applyLibraryPathChange(library: Library, change: LibraryPathChange): Library {
  const entries = mediaPathInfos(library)
  let paths: MediaPathInfo[]
  if (change.type === 'remove') {
    paths = entries.filter(entry => entry.Path !== change.path)
  } else {
    // Credentials belong only in the write request, never in the library snapshot.
    const { Path, NetworkPath } = change.info
    const entry = { Path, NetworkPath }
    paths = change.type === 'add'
      ? [...entries, entry]
      : entries.map(current => current.Path === Path ? entry : current)
  }
  return {
    ...library,
    Locations: paths.map(entry => entry.Path),
    LibraryOptions: {
      ...(library.LibraryOptions ?? { ...DEFAULT_LIBRARY_OPTIONS, ContentType: library.CollectionType }),
      PathInfos: paths,
    },
  }
}
