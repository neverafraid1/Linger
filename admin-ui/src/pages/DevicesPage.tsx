import { Fragment, useEffect, useRef, useState, useCallback } from 'react'
import { Globe, Info, Laptop, Pencil, RefreshCw, Smartphone, Trash2, Tv } from 'lucide-react'
import { api, type Device } from '../api'
import { useFeedback } from '../components/Feedback'
import { Button } from '../components/ui/button'
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from '../components/ui/dialog'
import { Field, Input } from '../components/ui/input'
import { AlertBanner, Badge, Card, EmptyState, LoadingState, PageHeader, Pagination } from '../components/ui/primitives'
import { formatRelativeTime } from '../lib/format'
import { getCachedView, setCachedView } from '../lib/viewCache'
import { cn } from '../lib/utils'

const PAGE_SIZE = 50
const DEVICES_CACHE_KEY = 'page:devices'

interface DevicesSnapshot {
  items: Device[]
  total: number
}

function DeviceIcon({ appName }: { appName?: string }) {
  const name = (appName || '').toLowerCase()
  if (name.includes('tv') || name.includes('apple tv')) return <Tv className="h-4 w-4" />
  if (name.includes('web') || name.includes('browser') || name.includes('chrome') || name.includes('safari')) {
    return <Globe className="h-4 w-4" />
  }
  if (name.includes('mac') || name.includes('windows') || name.includes('linux')) {
    return <Laptop className="h-4 w-4" />
  }
  return <Smartphone className="h-4 w-4" />
}

export default function DevicesPage() {
  const { confirm, toast } = useFeedback()
  const cached = getCachedView<DevicesSnapshot>(DEVICES_CACHE_KEY)
  const [devices, setDevices] = useState<Device[]>(() => cached?.items || [])
  const [total, setTotal] = useState(() => cached?.total || 0)
  const [page, setPage] = useState(0)
  const [loading, setLoading] = useState(!cached)
  const [hasLoaded, setHasLoaded] = useState(Boolean(cached))
  const [error, setError] = useState('')
  const [editing, setEditing] = useState<Device | null>(null)
  const [detail, setDetail] = useState<Device | null>(null)
  const [detailLoading, setDetailLoading] = useState(false)
  const [customName, setCustomName] = useState<string | null>(null)
  const [saving, setSaving] = useState(false)

  const load = useCallback((pageNumber = 0) => {
    setLoading(true)
    setError('')
    api.getDevices({ startIndex: pageNumber * PAGE_SIZE, limit: PAGE_SIZE })
      .then(r => {
        setDevices(r.Items)
        setTotal(r.TotalRecordCount)
        setPage(pageNumber)
        setHasLoaded(true)
        if (pageNumber === 0) {
          setCachedView<DevicesSnapshot>(DEVICES_CACHE_KEY, { items: r.Items, total: r.TotalRecordCount })
        }
      })
      .catch(e => setError(e instanceof Error ? e.message : '加载失败'))
      .finally(() => setLoading(false))
  }, [])

  useEffect(() => { load() }, [load])

  async function handleDelete(device: Device) {
    const ok = await confirm({
      title: `删除设备「${device.Name || device.Id}」`,
      confirmLabel: '删除',
      danger: true,
    })
    if (!ok) return
    try {
      await api.deleteDevice(device.Id)
      toast.success('已删除设备')
      const nextPage = devices.length === 1 && page > 0 ? page - 1 : page
      load(nextPage)
    } catch (e) {
      toast.error(e instanceof Error ? e.message : '删除失败')
    }
  }

  const editSeqRef = useRef(0)
  const detailSeqRef = useRef(0)

  function closeEdit() {
    editSeqRef.current += 1
    setEditing(null)
    setCustomName(null)
  }

  function closeDetail() {
    detailSeqRef.current += 1
    setDetail(null)
    setDetailLoading(false)
  }

  async function openEdit(device: Device) {
    const seq = ++editSeqRef.current
    setEditing(device)
    setCustomName(null)
    try {
      const options = await api.getDeviceOptions(device.Id)
      if (seq === editSeqRef.current) setCustomName(options.CustomName || '')
    } catch (e) {
      if (seq !== editSeqRef.current) return
      closeEdit()
      toast.error(e instanceof Error ? e.message : '读取选项失败')
    }
  }

  async function saveOptions() {
    if (!editing || customName === null || saving) return
    setSaving(true)
    const trimmed = customName.trim()
    try {
      await api.updateDeviceOptions(editing.Id, trimmed ? { CustomName: trimmed } : {})
      const editingId = editing.Id
      closeEdit()
      if (!trimmed) {
        load(page)
      } else {
        const next = devices.map(device =>
          device.Id === editingId ? { ...device, Name: trimmed } : device,
        )
        setDevices(next)
        if (page === 0) setCachedView<DevicesSnapshot>(DEVICES_CACHE_KEY, { items: next, total })
      }
      toast.success('已保存')
    } catch (e) {
      toast.error(e instanceof Error ? e.message : '保存失败')
    } finally {
      setSaving(false)
    }
  }

  async function openDetail(device: Device) {
    const seq = ++detailSeqRef.current
    setDetail(device)
    setDetailLoading(true)
    try {
      const info = await api.getDeviceInfo(device.Id)
      if (seq === detailSeqRef.current) setDetail(info)
    } catch (e) {
      if (seq === detailSeqRef.current) {
        toast.error(e instanceof Error ? e.message : '读取详情失败')
        closeDetail()
      }
    } finally {
      if (seq === detailSeqRef.current) setDetailLoading(false)
    }
  }

  return (
    <div>
      <PageHeader
        title="设备"
        count={total}
        actions={
          <Button variant="secondary" size="sm" onClick={() => load(page)} disabled={loading}>
            <RefreshCw className={cn('h-3.5 w-3.5', loading && 'animate-spin')} />
            刷新
          </Button>
        }
      />

      {error && <AlertBanner tone="error">{error}</AlertBanner>}

      {loading && !hasLoaded ? (
        <LoadingState />
      ) : devices.length === 0 ? (
        <Card>
          <EmptyState icon={<Smartphone className="h-5 w-5" />} title="暂无设备" />
        </Card>
      ) : (
        <Card className={cn('divide-y divide-line overflow-hidden transition-opacity duration-150', loading && 'opacity-60 pointer-events-none')}>
          {devices.map(device => (
            <div key={device.Id} className="flex items-center gap-3.5 px-4 py-3 transition-colors hover:bg-subtle/60">
              <div className="flex h-9 w-9 shrink-0 items-center justify-center rounded-lg bg-subtle text-ink-muted">
                <DeviceIcon appName={device.AppName} />
              </div>
              <div className="min-w-0 flex-1">
                <div className="flex items-center gap-2 flex-wrap">
                  <span className="text-sm font-medium text-ink truncate">{device.Name || device.Id}</span>
                  {device.AppName && <Badge>{device.AppName}</Badge>}
                  {device.AppVersion && <span className="font-mono text-xs text-ink-faint">v{device.AppVersion}</span>}
                </div>
                <div className="mt-0.5 flex flex-wrap items-center gap-x-3 gap-y-0.5 text-xs text-ink-faint">
                  {device.LastUserName && <span>{device.LastUserName}</span>}
                  {device.IpAddress && <span className="font-mono">{device.IpAddress}</span>}
                  <span className="tabular-nums">{formatRelativeTime(device.DateLastActivity, { includeTimeOnFallback: true })}</span>
                </div>
              </div>
              <div className="flex items-center gap-1 shrink-0">
                <Button variant="ghost" size="icon-sm" title="详情" onClick={() => void openDetail(device)}>
                  <Info className="h-4 w-4" />
                </Button>
                <Button variant="ghost" size="icon-sm" title="重命名" onClick={() => void openEdit(device)}>
                  <Pencil className="h-3.5 w-3.5" />
                </Button>
                <Button
                  variant="ghost"
                  size="icon-sm"
                  className="hover:text-danger hover:bg-danger-soft"
                  title="删除"
                  onClick={() => void handleDelete(device)}
                >
                  <Trash2 className="h-3.5 w-3.5" />
                </Button>
              </div>
            </div>
          ))}
        </Card>
      )}

      <Pagination page={page} totalPages={Math.ceil(total / PAGE_SIZE)} total={total} disabled={loading} onChange={load} />

      <Dialog open={!!editing} onOpenChange={open => { if (!open && !saving) closeEdit() }}>
        <DialogContent className="w-[min(420px,calc(100vw-32px))]">
          <DialogHeader>
            <DialogTitle>设备名称</DialogTitle>
          </DialogHeader>
          {customName === null ? (
            <LoadingState />
          ) : (
            <Field label="显示名称">
              <Input
                value={customName}
                placeholder={editing?.Name || editing?.Id}
                onChange={event => setCustomName(event.target.value)}
                disabled={saving}
                autoFocus
              />
            </Field>
          )}
          <DialogFooter>
            <Button variant="ghost" disabled={saving} onClick={closeEdit}>取消</Button>
            <Button variant="primary" disabled={saving || customName === null} onClick={() => void saveOptions()}>
              {saving ? '保存中...' : '保存'}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      <Dialog open={!!detail} onOpenChange={open => { if (!open) closeDetail() }}>
        <DialogContent anchor="top" className="w-[min(460px,calc(100vw-32px))]">
          <DialogHeader>
            <DialogTitle>设备详情</DialogTitle>
          </DialogHeader>
          <div className="min-h-[210px]">
          {detailLoading ? (
            <LoadingState />
          ) : (
            detail && (
              <dl className="grid grid-cols-[100px_minmax(0,1fr)] gap-y-2.5 text-[13px]">
                {[
                  ['名称', detail.Name || '-'],
                  ['设备 ID', detail.ReportedDeviceId || detail.Id],
                  ['客户端', detail.AppName || '-'],
                  ['版本', detail.AppVersion || '-'],
                  ['用户', detail.LastUserName || '-'],
                  ['IP', detail.IpAddress || '-'],
                  ['最后活跃', detail.DateLastActivity ? new Date(detail.DateLastActivity).toLocaleString('zh-CN') : '-'],
                ].map(([label, value]) => (
                  <Fragment key={label}>
                    <dt className="text-ink-faint">{label}</dt>
                    <dd className="text-ink break-all font-medium">{value}</dd>
                  </Fragment>
                ))}
              </dl>
            )
          )}
          </div>
          <DialogFooter>
            <Button variant="secondary" onClick={closeDetail}>关闭</Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </div>
  )
}
