import test from 'node:test'
import assert from 'node:assert/strict'
import { resolveEnabledProviders } from '../src/lib/libraryProviders.js'
import { createSingleFlightPoller } from '../src/lib/singleFlightPoller.js'
import { withTokenDraft } from '../src/pages/cloudDriveLogic.js'
import { selectedRows } from '../src/pages/metadataSelection.js'
import { changedFields, policyChanges } from '../src/pages/usersLogic.js'

test('nullable provider arrays inherit valid order while explicit empty lists stay disabled', () => {
  assert.deepEqual(resolveEnabledProviders(null, null), [])
  assert.deepEqual(resolveEnabledProviders(null, ['a']), ['a'])
  assert.deepEqual(resolveEnabledProviders([], ['a']), [])
  assert.deepEqual(resolveEnabledProviders(['a', 'b'], null), ['a', 'b'])
  assert.deepEqual(resolveEnabledProviders(['a', 'b'], ['c', 'b']), ['b', 'a'])
})

test('blank CloudDrive tokens omit both secret and clear flag and preserve unrelated edits', () => {
  const original = { Username: 'alice', ClearApiToken: true }
  const edited = withTokenDraft(original, 'new')
  assert.deepEqual(edited, { Username: 'alice', ApiToken: 'new' })
  for (const token of ['', '   ', '\t\n']) {
    assert.deepEqual(withTokenDraft(edited, token), { Username: 'alice' })
    assert.deepEqual(withTokenDraft(original, token), { Username: 'alice' })
  }
  assert.equal(original.ClearApiToken, true)
})

test('metadata batch operations only see selected rows in the accepted result', () => {
  const selected = new Set(['old', 'shared'])
  assert.deepEqual(selectedRows([{ Id: 'new' }, { Id: 'shared' }], selected), [{ Id: 'shared' }])
  assert.deepEqual(selectedRows([{ Id: 'new' }], selected), [])
})

test('access, playback and preference patches contain only edits for the submitted tab', () => {
  const baseline = { IsHidden: false, EnableAllDevices: true, EnabledFolders: ['a'], MaxParentalRating: 1 }
  const draft = { IsHidden: true, EnableAllDevices: false, EnabledFolders: ['a'], MaxParentalRating: null }
  assert.deepEqual(policyChanges('access', baseline, draft), { IsHidden: true })
  assert.deepEqual(policyChanges('playback', baseline, draft), { EnableAllDevices: false, MaxParentalRating: null })
  const saved = { SubtitleMode: 'Default', RememberAudioSelections: false, OrderedViews: ['a'] }
  const edited = { ...saved, SubtitleMode: 'Always' }
  assert.deepEqual(changedFields(saved, edited), { SubtitleMode: 'Always' })
  assert.deepEqual(changedFields(edited, edited), {})
})

test('an event burst during a slow poll queues a single refresh and preserves manual error reporting', async () => {
  const calls: boolean[] = []
  let release!: () => void
  const poller = createSingleFlightPoller(surfaceError => {
    calls.push(surfaceError)
    return new Promise<void>(resolve => { release = resolve })
  })
  poller.start()
  poller.refresh()
  poller.refresh(true)
  poller.refresh()
  assert.deepEqual(calls, [true])
  release()
  await Promise.resolve()
  assert.deepEqual(calls, [true, true])
  poller.refresh()
  release()
  await Promise.resolve()
  assert.deepEqual(calls, [true, true, false])
  poller.refresh()
  poller.stop()
  release()
  await Promise.resolve()
  assert.equal(calls.length, 3)
})

test('periodic polling waits for a slow read to finish and stops cleanly', async () => {
  let calls = 0
  let release!: () => void
  const poller = createSingleFlightPoller(() => {
    calls++
    return new Promise<void>(resolve => { release = resolve })
  }, 1)
  const wait = () => new Promise<void>(resolve => setTimeout(resolve, 15))
  poller.start()
  poller.setPolling(true)
  await wait()
  assert.equal(calls, 1)
  release()
  await wait()
  assert.equal(calls, 2)
  poller.setPolling(false)
  release()
  await wait()
  assert.equal(calls, 2)
  poller.stop()
})

test('visibility-aware polling pauses interval ticks while hidden and triggers an immediate tick when visible', async () => {
  const listeners = new Set<() => void>()
  const mockDoc = {
    visibilityState: 'visible' as 'visible' | 'hidden',
    addEventListener(event: string, cb: () => void) {
      if (event === 'visibilitychange') listeners.add(cb)
    },
    removeEventListener(event: string, cb: () => void) {
      if (event === 'visibilitychange') listeners.delete(cb)
    },
  }
  const originalDescriptor = Object.getOwnPropertyDescriptor(globalThis, 'document')
  Object.defineProperty(globalThis, 'document', {
    value: mockDoc,
    configurable: true,
    writable: true,
  })

  const wait = (ms = 20) => new Promise<void>(resolve => setTimeout(resolve, ms))

  try {
    let calls = 0
    const poller = createSingleFlightPoller(async () => {
      calls += 1
    }, 5)

    poller.start()
    poller.setPolling(true)
    await wait(3)
    assert.ok(calls >= 1)

    // Hide the document: pending timer should be cancelled and no further ticks fire.
    mockDoc.visibilityState = 'hidden'
    for (const cb of listeners) cb()
    const callsAtHide = calls
    await wait(25)
    assert.equal(calls, callsAtHide)

    // Return to visible: triggers an immediate single-flight tick and resumes polling.
    mockDoc.visibilityState = 'visible'
    for (const cb of listeners) cb()
    assert.equal(calls, callsAtHide + 1)
    await wait(20)
    assert.ok(calls > callsAtHide + 1)

    poller.stop()
    assert.equal(listeners.size, 0)
  } finally {
    if (originalDescriptor) {
      Object.defineProperty(globalThis, 'document', originalDescriptor)
    } else {
      delete (globalThis as { document?: unknown }).document
    }
  }
})
