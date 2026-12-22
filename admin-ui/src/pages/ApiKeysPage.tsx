import { useEffect, useRef, useState, useCallback, type FormEvent } from 'react'
import { Check, Copy, KeyRound, Plus, Trash2 } from 'lucide-react'
import { api, type ApiKey } from '../api'
import { copyText } from '../clipboard'
import { useFeedback } from '../components/Feedback'
import { Button } from '../components/ui/button'
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from '../components/ui/dialog'
import { Field, Input } from '../components/ui/input'
import { AlertBanner, Card, EmptyState, LoadingState, PageHeader } from '../components/ui/primitives'
import { formatDateTime } from '../lib/format'
import { getCachedView, setCachedView } from '../lib/viewCache'

const APIKEYS_CACHE_KEY = 'page:apikeys'

export default function ApiKeysPage() {
  const { confirm, toast } = useFeedback()
  const cached = getCachedView<ApiKey[]>(APIKEYS_CACHE_KEY)
  const [keys, setKeys] = useState<ApiKey[]>(() => cached || [])
  const [loading, setLoading] = useState(!cached)
  const [hasLoaded, setHasLoaded] = useState(Boolean(cached))
  const [error, setError] = useState('')
  const [showCreate, setShowCreate] = useState(false)
  const [newAppName, setNewAppName] = useState('')
  const [creating, setCreating] = useState(false)
  const [copiedKey, setCopiedKey] = useState<string | null>(null)

  const loadSeqRef = useRef(0)

  const load = useCallback(async () => {
    const seq = ++loadSeqRef.current
    setLoading(true)
    setError('')
    try {
      const { Items } = await api.getApiKeys()
      if (seq !== loadSeqRef.current) return
      setKeys(Items)
      setCachedView(APIKEYS_CACHE_KEY, Items)
      setHasLoaded(true)
    } catch (e) {
      if (seq === loadSeqRef.current) setError(e instanceof Error ? e.message : '加载失败')
    } finally {
      if (seq === loadSeqRef.current) setLoading(false)
    }
  }, [])

  useEffect(() => {
    void load()
    return () => { loadSeqRef.current += 1 }
  }, [load])

  async function handleCreate(event: FormEvent) {
    event.preventDefault()
    if (!newAppName.trim()) return
    setCreating(true)
    try {
      await api.createApiKey(newAppName.trim())
      setNewAppName('')
      setShowCreate(false)
      toast.success('API 密钥已创建')
      void load()
    } catch (e) {
      toast.error(e instanceof Error ? e.message : '创建失败')
    } finally {
      setCreating(false)
    }
  }

  async function handleDelete(key: ApiKey) {
    const ok = await confirm({
      title: `撤销「${key.AppName || '未命名'}」密钥`,
      description: '撤销后使用该密钥的客户端将立即失去访问权限。',
      confirmLabel: '撤销',
      danger: true,
    })
    if (!ok) return
    try {
      await api.deleteApiKey(key.AccessToken)
      const withoutRevoked = (items: ApiKey[]) => items.filter(item => item.AccessToken !== key.AccessToken)
      setKeys(withoutRevoked)
      const latest = getCachedView<ApiKey[]>(APIKEYS_CACHE_KEY)
      if (latest) setCachedView(APIKEYS_CACHE_KEY, withoutRevoked(latest))
      // Invalidate any older GET immediately and reconcile concurrent creations.
      void load()
      toast.success('已撤销密钥')
    } catch (e) {
      toast.error(e instanceof Error ? e.message : '撤销失败')
    }
  }

  async function copyKey(token: string) {
    try {
      await copyText(token)
      setCopiedKey(token)
      toast.success('已复制密钥')
      window.setTimeout(() => setCopiedKey(null), 1600)
    } catch {
      toast.error('复制失败')
    }
  }

  return (
    <div>
      <PageHeader
        title="API 密钥"
        count={keys.length}
        actions={
          <Button variant="primary" onClick={() => setShowCreate(true)}>
            <Plus className="h-4 w-4" />
            新建密钥
          </Button>
        }
      />

      {error && <AlertBanner tone="error">{error}</AlertBanner>}

      {loading && !hasLoaded ? (
        <LoadingState />
      ) : keys.length === 0 ? (
        <Card>
          <EmptyState
            icon={<KeyRound className="h-5 w-5" />}
            title="暂无 API 密钥"
            action={
              <Button variant="primary" size="sm" onClick={() => setShowCreate(true)}>
                <Plus className="h-3.5 w-3.5" />
                新建密钥
              </Button>
            }
          />
        </Card>
      ) : (
        <Card className="overflow-hidden">
          <div className="overflow-x-auto">
            <table className="w-full border-collapse text-left">
              <thead>
                <tr className="border-b border-line text-xs font-semibold text-ink-faint">
                  <th className="px-4 py-3">应用名称</th>
                  <th className="px-4 py-3">密钥</th>
                  <th className="px-4 py-3">创建时间</th>
                  <th className="px-4 py-3">最后使用</th>
                  <th className="px-4 py-3 w-12" />
                </tr>
              </thead>
              <tbody className="divide-y divide-line text-[13.5px]">
                {keys.map(k => (
                  <tr key={k.AccessToken} className="transition-colors hover:bg-subtle/60">
                    <td className="px-4 py-3 font-medium text-ink">{k.AppName || '-'}</td>
                    <td className="px-4 py-3">
                      <div className="flex items-center gap-2">
                        <code className="font-mono text-xs text-ink-muted">{k.AccessToken.slice(0, 16)}...</code>
                        <Button variant="ghost" size="icon-sm" title="复制" onClick={() => void copyKey(k.AccessToken)}>
                          {copiedKey === k.AccessToken ? (
                            <Check className="h-3.5 w-3.5 text-success" />
                          ) : (
                            <Copy className="h-3.5 w-3.5" />
                          )}
                        </Button>
                      </div>
                    </td>
                    <td className="px-4 py-3 text-xs text-ink-muted tabular-nums">{formatDateTime(k.DateCreated)}</td>
                    <td className="px-4 py-3 text-xs text-ink-muted tabular-nums">{formatDateTime(k.DateLastActivity)}</td>
                    <td className="px-4 py-3 text-right">
                      <Button
                        variant="ghost"
                        size="icon-sm"
                        className="hover:text-danger hover:bg-danger-soft"
                        title="撤销"
                        onClick={() => void handleDelete(k)}
                      >
                        <Trash2 className="h-3.5 w-3.5" />
                      </Button>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </Card>
      )}

      <Dialog open={showCreate} onOpenChange={open => { if (!open && !creating) setShowCreate(false) }}>
        <DialogContent className="w-[min(420px,calc(100vw-32px))]">
          <DialogHeader>
            <DialogTitle>新建 API 密钥</DialogTitle>
          </DialogHeader>
          <form onSubmit={handleCreate}>
            <Field label="应用名称">
              <Input
                value={newAppName}
                onChange={e => setNewAppName(e.target.value)}
                placeholder="例如：Infuse、MoviePilot"
                autoFocus
                required
              />
            </Field>
            <DialogFooter>
              <Button variant="ghost" onClick={() => setShowCreate(false)}>取消</Button>
              <Button type="submit" variant="primary" disabled={creating || !newAppName.trim()}>
                {creating ? '创建中...' : '创建'}
              </Button>
            </DialogFooter>
          </form>
        </DialogContent>
      </Dialog>
    </div>
  )
}
