import { Fragment, useEffect, useState, useCallback } from 'react'
import { ChevronLeft, ChevronRight, Info, RefreshCw } from 'lucide-react'
import { api, Device } from '../api'

const PAGE_SIZE = 50

function formatDate(dateStr?: string): string {
  if (!dateStr) return '-'
  const d = new Date(dateStr)
  const diff = Date.now() - d.getTime()
  const mins = Math.floor(diff / 60000)
  if (mins < 60) return `${mins} 分钟前`
  const hours = Math.floor(mins / 60)
  if (hours < 24) return `${hours} 小时前`
  return d.toLocaleDateString('zh-CN', { month: '2-digit', day: '2-digit', hour: '2-digit', minute: '2-digit' })
}

function deviceIcon(appName?: string): string {
  const name = (appName || '').toLowerCase()
  if (name.includes('ios') || name.includes('iphone') || name.includes('ipad')) return '📱'
  if (name.includes('android')) return '📱'
  if (name.includes('web') || name.includes('browser') || name.includes('chrome') || name.includes('safari')) return '🌐'
  if (name.includes('tv') || name.includes('television')) return '📺'
  if (name.includes('mac') || name.includes('windows') || name.includes('linux')) return '💻'
  if (name.includes('infuse')) return '🎬'
  if (name.includes('kodi')) return '🎮'
  return '📱'
}

export default function DevicesPage() {
  const [devices, setDevices] = useState<Device[]>([])
  const [totalRecordCount, setTotalRecordCount] = useState(0)
  const [startIndex, setStartIndex] = useState(0)
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState('')
  const [deleting, setDeleting] = useState<string | null>(null)
  const [confirmId, setConfirmId] = useState<string | null>(null)
  const [editing, setEditing] = useState<Device | null>(null)
  const [detail, setDetail] = useState<Device | null>(null)
  const [detailLoading, setDetailLoading] = useState(false)
  const [customName, setCustomName] = useState('')
  const [saving, setSaving] = useState(false)

  const load = useCallback((nextStartIndex = 0) => {
    setLoading(true)
    setError('')
    api.getDevices({ startIndex: nextStartIndex, limit: PAGE_SIZE })
      .then(r => {
        setDevices(r.Items)
        setTotalRecordCount(r.TotalRecordCount)
        setStartIndex(nextStartIndex)
      })
      .catch(e => setError(e instanceof Error ? e.message : '加载失败'))
      .finally(() => setLoading(false))
  }, [])

  useEffect(() => { load() }, [load])

  async function handleDelete(id: string) {
    setDeleting(id)
    setError('')
    try {
      await api.deleteDevice(id)
      const nextStartIndex = devices.length === 1 && startIndex > 0
        ? Math.max(0, startIndex - PAGE_SIZE)
        : startIndex
      load(nextStartIndex)
    } catch (e) {
      setError(e instanceof Error ? e.message : '删除设备失败')
    } finally {
      setDeleting(null)
      setConfirmId(null)
    }
  }

  async function openEdit(device: Device) {
    setError('')
    setEditing(device)
    setCustomName('')
    try {
      const options = await api.getDeviceOptions(device.Id)
      setCustomName(options.CustomName || '')
    } catch (e) { setError(e instanceof Error ? e.message : '读取设备选项失败') }
  }

  async function saveOptions() {
    if (!editing) return
    setSaving(true)
    try {
      await api.updateDeviceOptions(editing.Id, { CustomName: customName.trim() })
      setDevices(previous => previous.map(device => device.Id === editing.Id ? { ...device, Name: customName.trim() || device.Name } : device))
      setEditing(null)
    } catch (e) { setError(e instanceof Error ? e.message : '保存失败') }
    finally { setSaving(false) }
  }

  async function openDetail(device: Device) {
    setDetail(device)
    setDetailLoading(true)
    setError('')
    try {
      setDetail(await api.getDeviceInfo(device.Id))
    } catch (e) {
      setError(e instanceof Error ? e.message : '读取设备详情失败')
      setDetail(null)
    } finally { setDetailLoading(false) }
  }

  const firstRecord = totalRecordCount === 0 ? 0 : startIndex + 1
  const lastRecord = startIndex + devices.length
  const canGoPrevious = startIndex > 0
  const canGoNext = lastRecord < totalRecordCount

  return (
    <div>
      <div className="flex items-center justify-between mb-6">
        <div className="flex items-center gap-3">
          <h1 className="page-title" style={{ marginBottom: 0 }}>设备</h1>
          <span className="badge badge-gray">{totalRecordCount}</span>
        </div>
        <button className="btn-ghost" style={{ padding: '5px 12px', fontSize: 12 }} onClick={() => load(startIndex)}>
          <RefreshCw size={15} /> 刷新
        </button>
      </div>

      {error && <div className="alert alert-error mb-4">{error}</div>}

      {loading ? (
        <div className="text-muted">加载中...</div>
      ) : devices.length === 0 ? (
        <div className="empty-state">
          <div className="empty-state-icon">📱</div>
          <div className="empty-state-title">暂无设备</div>
          <div className="empty-state-desc">当有设备连接到服务器时，将在此处显示</div>
        </div>
      ) : (
        <div className="card-flat" style={{ border: '1px solid var(--border)' }}>
          {devices.map(device => (
            <div key={device.Id} className="list-item">
              {/* 图标 */}
              <div style={{
                width: 40, height: 40, borderRadius: 'var(--radius)',
                background: 'var(--bg3)',
                display: 'flex', alignItems: 'center', justifyContent: 'center',
                fontSize: 20, flexShrink: 0,
              }}>
                {deviceIcon(device.AppName)}
              </div>

              {/* 内容 */}
              <div style={{ flex: 1, minWidth: 0 }}>
                <div className="flex items-center gap-2 mb-1">
                  <span style={{ fontSize: 14, fontWeight: 500 }}>{device.Name || device.Id}</span>
                  {device.AppName && (
                    <span className="badge badge-gray" style={{ fontSize: 10 }}>{device.AppName}</span>
                  )}
                  {device.AppVersion && (
                    <span className="text-muted text-sm">v{device.AppVersion}</span>
                  )}
                </div>
                <div className="flex gap-3 text-muted text-sm flex-wrap">
                  {device.LastUserName && (
                    <span>👤 {device.LastUserName}</span>
                  )}
                  {device.IpAddress && (
                    <span className="font-mono" style={{ fontSize: 11 }}>{device.IpAddress}</span>
                  )}
                  <span>最后活跃：{formatDate(device.DateLastActivity)}</span>
                </div>
              </div>

              {/* 操作 */}
              <div className="list-item-actions">
                <button className="icon-btn" title="设备详情" aria-label="设备详情" onClick={() => void openDetail(device)}><Info size={17} /></button>
                <button className="icon-btn" title="设备选项" onClick={() => void openEdit(device)}>⚙</button>
                <button
                  className="icon-btn danger"
                  title="删除设备"
                  disabled={deleting === device.Id}
                  onClick={() => setConfirmId(device.Id)}
                >
                  🗑
                </button>
              </div>
            </div>
          ))}
        </div>
      )}

      {!loading && totalRecordCount > 0 && (
        <div className="flex items-center justify-between mt-4" aria-label="设备分页">
          <span className="text-muted text-sm">显示 {firstRecord}-{lastRecord}，共 {totalRecordCount} 台设备</span>
          <div className="flex gap-2">
            <button
              className="icon-btn"
              title="上一页"
              aria-label="上一页"
              disabled={!canGoPrevious}
              onClick={() => load(Math.max(0, startIndex - PAGE_SIZE))}
            ><ChevronLeft size={18} /></button>
            <button
              className="icon-btn"
              title="下一页"
              aria-label="下一页"
              disabled={!canGoNext}
              onClick={() => load(startIndex + PAGE_SIZE)}
            ><ChevronRight size={18} /></button>
          </div>
        </div>
      )}

      {editing && (
        <div className="modal-overlay" onClick={() => setEditing(null)}>
          <div className="modal" onClick={event => event.stopPropagation()}>
            <h3>设备选项</h3>
            <div className="form-group"><label>显示名称</label><input value={customName} placeholder={editing.Name || editing.Id} onChange={event => setCustomName(event.target.value)} /></div>
            <div className="text-muted text-sm" style={{ marginTop: 12 }}>设备 ID: <span className="font-mono">{editing.Id}</span></div>
            <div className="modal-actions"><button className="btn-ghost" onClick={() => setEditing(null)}>取消</button><button className="btn-primary" disabled={saving} onClick={() => void saveOptions()}>{saving ? '保存中...' : '保存'}</button></div>
          </div>
        </div>
      )}

      {detail && (
        <div className="modal-overlay" onClick={() => !detailLoading && setDetail(null)}>
          <div className="modal" onClick={event => event.stopPropagation()}>
            <h3>设备详情</h3>
            {detailLoading ? <div className="text-muted">加载中...</div> : <dl style={{ margin: 0, display: 'grid', gridTemplateColumns: '120px minmax(0, 1fr)', rowGap: 10, fontSize: 13 }}>
              {[
                ['名称', detail.Name || '-'],
                ['设备 ID', detail.ReportedDeviceId || detail.Id],
                ['客户端', detail.AppName || '-'],
                ['版本', detail.AppVersion || '-'],
                ['最后用户', detail.LastUserName || '-'],
                ['IP 地址', detail.IpAddress || '-'],
                ['最后活跃', detail.DateLastActivity ? new Date(detail.DateLastActivity).toLocaleString('zh-CN') : '-'],
              ].map(([label, value]) => <Fragment key={label as string}><dt className="text-muted">{label}</dt><dd style={{ margin: 0, minWidth: 0, wordBreak: 'break-all' }}>{value}</dd></Fragment>)}
            </dl>}
            <div className="modal-actions"><button className="btn-primary" disabled={detailLoading} onClick={() => setDetail(null)}>关闭</button></div>
          </div>
        </div>
      )}

      {/* 删除确认 */}
      {confirmId && (
        <div className="modal-overlay" onClick={() => setConfirmId(null)}>
          <div className="modal" onClick={e => e.stopPropagation()}>
            <h3>删除设备</h3>
            <p className="text-muted" style={{ fontSize: 14, lineHeight: 1.6 }}>
              确定要删除此设备吗？该设备下次连接时将重新注册。
            </p>
            <div className="modal-actions">
              <button className="btn-ghost" onClick={() => setConfirmId(null)}>取消</button>
              <button
                className="btn-danger"
                disabled={deleting === confirmId}
                onClick={() => handleDelete(confirmId)}
              >
                {deleting === confirmId ? '删除中...' : '删除'}
              </button>
            </div>
          </div>
        </div>
      )}
    </div>
  )
}
