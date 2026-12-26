import test from 'node:test'
import assert from 'node:assert/strict'
import { api } from '../src/api.js'

test('delayed 401s, profile reads and logout completion cannot overwrite a new login', async () => {
  const originalFetch = globalThis.fetch
  const storage = Object.getOwnPropertyDescriptor(globalThis, 'localStorage')
  const browser = Object.getOwnPropertyDescriptor(globalThis, 'window')
  const values = new Map<string, string>([['token', 'same-token']])
  const redirects: string[] = []
  const pending: Array<(response: Response) => void> = []
  try {
    Object.defineProperty(globalThis, 'localStorage', {
      configurable: true,
      value: {
        getItem: (key: string) => values.get(key) ?? null,
        setItem: (key: string, value: string) => values.set(key, value),
        removeItem: (key: string) => values.delete(key),
      },
    })
    Object.defineProperty(globalThis, 'window', {
      configurable: true,
      value: { location: { pathname: '/web/', assign: (url: string) => redirects.push(url) } },
    })
    globalThis.fetch = async path => {
      if (path === '/Users/AuthenticateByName') {
        return new Response(JSON.stringify({
          AccessToken: 'same-token', User: { Id: 'new', Name: 'Alice' }, ServerId: 'server',
        }))
      }
      return new Promise<Response>(resolve => pending.push(resolve))
    }
    const unauthorized = () => new Response('expired', { status: 401 })
    const file = new Blob() as File
    const stale = [
      api.getLibraries(),
      api.uploadItemImage('1', 'Primary', file),
      api.uploadBackup(file),
      api.downloadBackup('backup.gz'),
    ].map(request => assert.rejects(request, /expired/))
    const logout = api.logout()
    await api.login('Alice', '')
    for (const respond of pending.splice(0, 4)) respond(unauthorized())
    pending.shift()!(new Response(null, { status: 204 }))
    await Promise.all([...stale, logout])
    assert.equal(values.get('userId'), 'new')
    assert.equal(values.get('token'), 'same-token')
    assert.deepEqual(redirects, [])

    const oldProfile = api.getUser('new')
    await api.login('Alice', '')
    pending.shift()!(new Response(JSON.stringify({
      Id: 'new', Name: 'Old name', Policy: { IsAdministrator: true },
    })))
    await oldProfile
    assert.deepEqual(api.getCachedUserSummary(), { id: 'new', name: 'Alice', isAdmin: false })

    const replaced = assert.rejects(api.getLibraries(), /expired/)
    values.set('token', 'changed-in-another-tab')
    pending.shift()!(unauthorized())
    await replaced
    assert.equal(values.get('token'), 'changed-in-another-tab')

    const current = assert.rejects(api.getLibraries(), /expired/)
    pending.shift()!(unauthorized())
    await current
    assert.equal(values.has('token'), false)
    assert.deepEqual(redirects, ['/web/login'])
  } finally {
    globalThis.fetch = originalFetch
    if (storage) Object.defineProperty(globalThis, 'localStorage', storage)
    else Reflect.deleteProperty(globalThis, 'localStorage')
    if (browser) Object.defineProperty(globalThis, 'window', browser)
    else Reflect.deleteProperty(globalThis, 'window')
  }
})
