import test from 'node:test'
import assert from 'node:assert/strict'
import type { Library } from '../src/api.js'
import { DEFAULT_LIBRARY_OPTIONS } from '../src/types/library.js'
import { applyLibraryPathChange, libraryFolderState } from '../src/pages/librariesPathLogic.js'

const library: Library = {
  Id: '1',
  Name: 'Movies',
  CollectionType: 'movies',
  Locations: ['/a', '/b', '/c'],
  LibraryOptions: {
    ...DEFAULT_LIBRARY_OPTIONS,
    PathInfos: [
      { Path: '/a', NetworkPath: 'share-a' },
      { Path: '/b', NetworkPath: 'share-b' },
      { Path: '/c', NetworkPath: 'share-c' },
    ],
  },
}

test('removing /a while editing /b keeps the save and credential clear targeted at /b', () => {
  const next = applyLibraryPathChange(library, { type: 'remove', path: '/a' })
  const { editingEntry } = libraryFolderState(next, '/b')
  assert.ok(editingEntry)
  assert.deepEqual(editingEntry, { Path: '/b', NetworkPath: 'share-b' })

  const saved = applyLibraryPathChange(next, {
    type: 'update',
    info: { Path: editingEntry.Path, NetworkPath: 'changed', Username: '', Password: '' },
  })
  assert.deepEqual(saved.LibraryOptions?.PathInfos, [
    { Path: '/b', NetworkPath: 'changed' },
    { Path: '/c', NetworkPath: 'share-c' },
  ])
  assert.deepEqual(library.Locations, ['/a', '/b', '/c'])
})

test('removing /b clears its editor even if another folder occupies its former position', () => {
  const next = applyLibraryPathChange(library, { type: 'remove', path: '/b' })
  assert.deepEqual(next.Locations, ['/a', '/c'])
  assert.equal(libraryFolderState(next, '/b').editingEntry, null)
})

test('a refresh can reorder or drop the edited path independently of the path metadata', () => {
  const reordered = { ...library, Locations: ['/b', '/a', '/c'] }
  assert.equal(libraryFolderState(reordered, '/b').editingEntry?.NetworkPath, 'share-b')
  const removed = { ...library, Locations: ['/a', '/c'] }
  assert.equal(libraryFolderState(removed, '/b').editingEntry, null)
})
