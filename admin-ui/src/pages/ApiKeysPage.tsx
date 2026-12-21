import { useEffect, useState, useCallback } from 'react'
import { api, ApiKey } from '../api'
import { copyText } from '../clipboard'

function formatDate(dateStr?: string): string {
  if (!dateStr) return '-'
  return new Date(dateStr).toLocaleString('zh-CN', {
    year: 'numeric', month: '2-digit', day: '2-digit',
    hour: '2-digit', minute: '2-digit',
  })
}

export default function ApiKeysPage() {
  const [keys, setKeys] = useState<ApiKey[]>([])
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState('')
  const [showCreate, setShowCreate] = useState(false)
  const [newAppName, setNewAppName] = useState('')
  const [creating, setCreating] = useState(false)
  const [confirmKey, setConfirmKey] = useState<string | null>(null)
  const [deleting, setDeleting] = useState<string | null>(null)
  const [copiedKey, setCopiedKey] = useState<string | null>(null)

  const load = useCallback(() => {
    setLoading(true)
    setError('')
    api.getApiKeys()
      .then(r => setKeys(r.Items))
      .catch(e => setError(e instanceof Error ? e.message : '加载失败'))
      .finally(() => setLoading(false))
  }, [])

  useEffect(() => { load() }, [load])

  async function handleCreate() {
    if (!newAppName.trim()) return
    setCreating(true)
    setError('')
    try {
      await api.createApiKey(newAppName.trim())
      setNewAppName('')
      setShowCreate(false)
      load()
    } catch (e) {
      setError(e instanceof Error ? e.message : '创建 API 密钥失败')
    } finally {
      setCreating(false)
    }
  }

  async function handleDelete(key: string) {
    setDeleting(key)
    setError('')
    try {
      await api.deleteApiKey(key)
      setKeys(prev => prev.filter(k => k.AccessToken !== key))
    } catch (e) {
      setError(e instanceof Error ? e.message : '删除 API 密钥失败')
    } finally {
      setDeleting(null)
      setConfirmKey(null)
    }
  }

  async function copyKey(key: string) {
    setError('')
    try {
      await copyText(key)
      setCopiedKey(key)
      setTimeout(() => setCopiedKey(null), 2000)
    } catch (e) {
      setError(e instanceof Error ? e.message : '复制 API 密钥失败')
    }
  }

  return (
    <div>
      <div className="flex items-center justify-between mb-6">
        <div className="flex items-center gap-3">
          <h1 className="page-title" style={{ marginBottom: 0 }}>API 密钥</h1>
          <span className="badge badge-gray">{keys.length}</span>
        </div>
        <button className="btn-primary" style={{ padding: '7px 14px', fontSize: 13 }} onClick={() => setShowCreate(true)}>
          + 新建 API 密钥
        </button>
      </div>

      {error && <div className="alert alert-error mb-4">{error}</div>}

      {loading ? (
        <div className="text-muted">加载中...</div>
      ) : keys.length === 0 ? (
        <div className="empty-state">
          <div className="empty-state-icon">🔑</div>
          <div className="empty-state-title">暂无 API 密钥</div>
          <div className="empty-state-desc">API 密钥用于第三方应用访问服务器</div>
        </div>
      ) : (
        <div className="card-flat" style={{ border: '1px solid var(--border)' }}>
          <table className="table">
            <thead>
              <tr>
                <th>应用名称</th>
                <th>API 密钥</th>
                <th>创建时间</th>
                <th>最后使用</th>
                <th style={{ width: 60 }}></th>
              </tr>
            </thead>
            <tbody>
              {keys.map(k => (
                <tr key={k.AccessToken}>
                  <td style={{ fontWeight: 500 }}>{k.AppName || '-'}</td>
                  <td>
                    <div className="flex items-center gap-2">
                      <code className="font-mono" style={{ fontSize: 12, color: 'var(--text2)' }}>
                        {k.AccessToken.slice(0, 16)}...
                      </code>
                      <button
                        className="btn-text"
                        style={{ padding: '2px 6px', fontSize: 11 }}
                        onClick={() => copyKey(k.AccessToken)}
                      >
                        {copiedKey === k.AccessToken ? '✓ 已复制' : '复制'}
                      </button>
                    </div>
                  </td>
                  <td className="text-muted text-sm">{formatDate(k.DateCreated)}</td>
                  <td className="text-muted text-sm">{formatDate(k.DateLastActivity)}</td>
                  <td>
                    <button
                      className="icon-btn danger"
                      title="撤销"
                      onClick={() => setConfirmKey(k.AccessToken)}
                    >
                      🗑
                    </button>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}

      {/* 新建弹窗 */}
      {showCreate && (
        <div className="modal-overlay" onClick={() => setShowCreate(false)}>
          <div className="modal" onClick={e => e.stopPropagation()}>
            <h3>新建 API 密钥</h3>
            <div className="form-group" style={{ marginTop: 16 }}>
              <label>应用名称</label>
              <input
                value={newAppName}
                onChange={e => setNewAppName(e.target.value)}
                placeholder="例如：Infuse、Emby Theater"
                autoFocus
                onKeyDown={e => e.key === 'Enter' && handleCreate()}
              />
              <div className="field-description">用于标识使用此 Key 的应用</div>
            </div>
            <div className="modal-actions">
              <button className="btn-ghost" onClick={() => setShowCreate(false)}>取消</button>
              <button
                className="btn-primary"
                disabled={creating || !newAppName.trim()}
                onClick={handleCreate}
              >
                {creating ? '创建中...' : '创建'}
              </button>
            </div>
          </div>
        </div>
      )}

      {/* 删除确认 */}
      {confirmKey && (
        <div className="modal-overlay" onClick={() => setConfirmKey(null)}>
          <div className="modal" onClick={e => e.stopPropagation()}>
            <h3>撤销 API 密钥</h3>
            <p className="text-muted" style={{ fontSize: 14, lineHeight: 1.6, marginTop: 8 }}>
              撤销后，使用此密钥的应用将无法访问服务器，需要重新授权。
            </p>
            <div className="modal-actions">
              <button className="btn-ghost" onClick={() => setConfirmKey(null)}>取消</button>
              <button
                className="btn-danger"
                disabled={deleting === confirmKey}
                onClick={() => handleDelete(confirmKey)}
              >
                {deleting === confirmKey ? '撤销中...' : '撤销'}
              </button>
            </div>
          </div>
        </div>
      )}
    </div>
  )
}
