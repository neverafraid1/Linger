import { type FormEvent, useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { usePendingIds } from '../lib/usePendingIds'
import {
  CheckCircle2,
  Code2,
  History,
  Pencil,
  Plus,
  RefreshCw,
  Send,
  Sparkles,
  Trash2,
  Webhook,
  XCircle,
} from 'lucide-react'
import {
  api,
  type Library,
  type NotificationCategoryInfo,
  type NotificationSampleInfo,
  type User,
  type UserNotificationInfo,
  type WebhookDeliveryRecord,
} from '../api'
import { useFeedback } from '../components/Feedback'
import { Button } from '../components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '../components/ui/dialog'
import { Field, Input, Textarea } from '../components/ui/input'
import {
  AlertBanner,
  Badge,
  EmptyState,
  LoadingState,
  PageHeader,
  SectionCard,
} from '../components/ui/primitives'
import { SwitchRow } from '../components/ui/switch'
import { formatDateTime } from '../lib/format'
import { cn } from '../lib/utils'

const CATEGORY_LABELS: Record<string, string> = {
  library: '媒体库',
  playback: '播放',
  userdata: '用户状态',
  user: '用户账号',
  scheduledtasks: '计划任务',
  system: '系统',
}

const EVENT_LABELS: Record<string, string> = {
  'library.new': '新增媒体入库',
  'library.deleted': '媒体已删除',
  'playback.start': '开始播放',
  'playback.pause': '暂停播放',
  'playback.unpause': '恢复播放',
  'playback.stop': '停止播放',
  'item.markplayed': '标记已看',
  'item.markunplayed': '标记未看',
  'item.rate': '收藏状态变更',
  'user.authenticated': '用户登录成功',
  'user.authenticationfailed': '用户登录失败',
  'user.created': '创建用户',
  'user.deleted': '删除用户',
  'user.passwordchanged': '修改密码',
  'user.policyupdated': '权限策略变更',
  'scheduledtasks.completed': '计划任务完成',
  'scheduledtasks.failed': '计划任务失败',
  'scheduledtasks.cancelled': '计划任务取消',
  'system.serverstartup': '服务器启动',
  'system.webhooktest': '测试事件',
  'notifications.admin': '管理员通知',
}

const MOVIEPILOT_EVENTS = [
  'library.new',
  'playback.start',
  'playback.stop',
  'item.markplayed',
]

const PLAYBACK_EVENTS = [
  'playback.start',
  'playback.pause',
  'playback.unpause',
  'playback.stop',
]

interface EditorFormState {
  id?: string
  friendlyName: string
  url: string
  enabled: boolean
  enableMultipart: boolean
  groupItems: boolean
  eventIds: string[]
  userIds: string[]
  deviceIds: string[]
  libraryIds: string[]
  userId?: string
  isSelfNotification: boolean
  headersText: string
  clearCustomHeaders: boolean
  existingHeaderNames: string[]
}

function emptyEditor(): EditorFormState {
  return {
    friendlyName: '',
    url: '',
    enabled: true,
    enableMultipart: true,
    groupItems: true,
    eventIds: ['library.new', 'playback.start', 'playback.stop'],
    userIds: [],
    deviceIds: [],
    libraryIds: [],
    isSelfNotification: false,
    headersText: '',
    clearCustomHeaders: false,
    existingHeaderNames: [],
  }
}

function fromNotificationInfo(entry: UserNotificationInfo): EditorFormState {
  const mp = (entry.Options?.EnableMultipartFormData ?? 'true').toLowerCase() !== 'false'
  return {
    id: entry.Id,
    friendlyName: entry.FriendlyName || '',
    url: entry.Options?.Url || '',
    enabled: entry.Enabled,
    enableMultipart: mp,
    groupItems: entry.GroupItems,
    eventIds: [...(entry.EventIds || [])],
    userIds: [...(entry.UserIds || [])],
    deviceIds: [...(entry.DeviceIds || [])],
    libraryIds: [...(entry.LibraryIds || [])],
    userId: entry.UserId,
    isSelfNotification: entry.IsSelfNotification ?? false,
    headersText: '',
    clearCustomHeaders: false,
    existingHeaderNames: [...(entry.CustomHeaderNames || [])],
  }
}

function parseHeadersText(text: string): { headers?: Record<string, string>; error?: string } {
  const lines = text
    .split('\n')
    .map(line => line.trim())
    .filter(line => line.length > 0)
  if (lines.length === 0) return {}
  const headers: Record<string, string> = {}
  for (const line of lines) {
    const idx = line.indexOf(':')
    if (idx <= 0) {
      return { error: `请求头格式错误（应为 Header-Name: value）：${line}` }
    }
    const key = line.slice(0, idx).trim()
    const val = line.slice(idx + 1).trim()
    if (!key) {
      return { error: `请求头名称不能为空：${line}` }
    }
    headers[key] = val
  }
  return { headers }
}

function buildNotificationPayload(form: EditorFormState): { payload?: UserNotificationInfo; error?: string } {
  const url = form.url.trim()
  if (!url) return { error: '请填写目标 URL' }
  if (!/^https?:\/\//i.test(url)) {
    return { error: '目标 URL 必须以 http:// 或 https:// 开头' }
  }
  const parsedHeaders = form.clearCustomHeaders ? {} : parseHeadersText(form.headersText)
  if (parsedHeaders.error) return { error: parsedHeaders.error }

  const payload: UserNotificationInfo = {
    NotifierKey: 'webhooks',
    FriendlyName: form.friendlyName.trim() || 'Webhook',
    Id: form.id,
    Enabled: form.enabled,
    UserIds: form.userIds,
    DeviceIds: form.deviceIds,
    LibraryIds: form.libraryIds,
    EventIds: form.eventIds,
    UserId: form.userId,
    IsSelfNotification: form.isSelfNotification,
    GroupItems: form.groupItems,
    Options: {
      Url: url,
      EnableMultipartFormData: form.enableMultipart ? 'true' : 'false',
    },
  }
  if (form.clearCustomHeaders) {
    payload.ClearCustomHeaders = true
  } else if (parsedHeaders.headers && Object.keys(parsedHeaders.headers).length > 0) {
    payload.CustomHeaders = parsedHeaders.headers
  }
  return { payload }
}

async function fetchAllUsers(): Promise<User[]> {
  const pageSize = 200
  const first = await api.getUsers(0, pageSize)
  const items = [...(first.Items || [])]
  let offset = items.length
  while (offset < (first.TotalRecordCount || 0) && first.Items.length > 0) {
    const next = await api.getUsers(offset, pageSize)
    if (!next.Items || next.Items.length === 0) break
    items.push(...next.Items)
    offset += next.Items.length
  }
  return items
}

export default function WebhooksPage() {
  const { toast, confirm } = useFeedback()
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState('')
  const [entries, setEntries] = useState<UserNotificationInfo[]>([])
  const [categories, setCategories] = useState<NotificationCategoryInfo[]>([])
  const [users, setUsers] = useState<User[]>([])
  const [libraries, setLibraries] = useState<Library[]>([])
  const [deliveries, setDeliveries] = useState<WebhookDeliveryRecord[]>([])

  const [editorOpen, setEditorOpen] = useState(false)
  const [form, setForm] = useState<EditorFormState>(emptyEditor)
  const [formError, setFormError] = useState('')
  const [saving, setSaving] = useState(false)
  const { pendingIds, begin, finish } = usePendingIds()
  const loadSeqRef = useRef(0)
  const editorGeneration = useRef(0)
  const [testingDraft, setTestingDraft] = useState(false)

  const [sampleOpen, setSampleOpen] = useState(false)
  const [sampleMultipart, setSampleMultipart] = useState(true)
  const [sampleData, setSampleData] = useState<NotificationSampleInfo | null>(null)
  const [sampleLoading, setSampleLoading] = useState(false)

  const loadAll = useCallback(async () => {
    const seq = ++loadSeqRef.current
    setError('')
    try {
      const [configured, types, userList, libList, deliveryList] = await Promise.all([
        api.getConfiguredNotifications(),
        api.getNotificationTypes(),
        fetchAllUsers(),
        api.getLibraries(),
        api.getWebhookDeliveries(),
      ])
      if (seq !== loadSeqRef.current) return
      setEntries(configured)
      setCategories(types)
      setUsers(userList)
      setLibraries(libList.Items || [])
      setDeliveries(deliveryList)
    } catch (err) {
      if (seq === loadSeqRef.current) setError(err instanceof Error ? err.message : '无法加载 Webhook 配置')
    } finally {
      if (seq === loadSeqRef.current) setLoading(false)
    }
  }, [])

  useEffect(() => {
    void loadAll()
    return () => { loadSeqRef.current++ }
  }, [loadAll])

  const allEventIds = useMemo(
    () => categories.flatMap(cat => cat.Events.map(ev => ev.Id)),
    [categories],
  )

  const userNameMap = useMemo(() => {
    const map = new Map<string, string>()
    for (const u of users) {
      map.set(u.Id.replace(/-/g, '').toLowerCase(), u.Name)
      map.set(u.Id.toLowerCase(), u.Name)
    }
    return map
  }, [users])

  const libraryNameMap = useMemo(() => {
    const map = new Map<string, string>()
    for (const lib of libraries) {
      if (lib.ItemId) map.set(String(lib.ItemId), lib.Name)
    }
    return map
  }, [libraries])

  const missingLibraryIds = form.libraryIds.filter(id => !libraryNameMap.has(id))

  function openEditor(entry?: UserNotificationInfo) {
    editorGeneration.current++
    setForm(entry ? fromNotificationInfo(entry) : emptyEditor())
    setFormError('')
    setEditorOpen(true)
  }

  function closeEditor() {
    editorGeneration.current++
    setSaving(false)
    setTestingDraft(false)
    setEditorOpen(false)
  }

  function toggleListValue(list: string[], value: string): string[] {
    return list.includes(value) ? list.filter(v => v !== value) : [...list, value]
  }

  function applyMoviePilotPreset() {
    setForm(prev => ({
      ...prev,
      friendlyName: prev.friendlyName || 'MoviePilot',
      enableMultipart: true,
      groupItems: false,
      eventIds: [...MOVIEPILOT_EVENTS],
    }))
    toast.info('已应用 MoviePilot 推荐配置（multipart/form-data + 逐集发送）')
  }

  async function handleSave(event: FormEvent) {
    event.preventDefault()
    if (saving || testingDraft || missingLibraryIds.length) return
    const generation = editorGeneration.current
    setFormError('')
    const built = buildNotificationPayload(form)
    if (built.error || !built.payload) {
      setFormError(built.error || '配置无效')
      return
    }
    if (form.id && !begin(form.id)) return
    setSaving(true)
    try {
      await api.saveConfiguredNotification(built.payload)
      if (generation === editorGeneration.current) closeEditor()
      toast.success(form.id ? 'Webhook 已更新' : 'Webhook 已添加')
      await loadAll()
    } catch (err) {
      if (generation === editorGeneration.current) setFormError(err instanceof Error ? err.message : '保存失败')
    } finally {
      if (form.id) finish(form.id)
      if (generation === editorGeneration.current) setSaving(false)
    }
  }

  async function handleDelete(entry: UserNotificationInfo) {
    if (!entry.Id) return
    const ok = await confirm({
      title: '删除 Webhook',
      description: `确定要删除「${entry.FriendlyName || entry.Id}」吗？删除后将立即停止投递。`,
      confirmLabel: '删除',
      danger: true,
    })
    if (!ok || !begin(entry.Id)) return
    try {
      await api.deleteConfiguredNotification(entry.Id)
      setEntries(current => current.filter(row => row.Id !== entry.Id))
      toast.success('已删除 Webhook')
      await loadAll()
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '删除失败')
    } finally {
      finish(entry.Id)
    }
  }

  async function handleToggleEnabled(entry: UserNotificationInfo) {
    if (!entry.Id || !begin(entry.Id)) return
    try {
      await api.saveConfiguredNotification({
        ...entry,
        Enabled: !entry.Enabled,
      })
      toast.success(entry.Enabled ? '已停用 Webhook' : '已启用 Webhook')
      await loadAll()
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '切换状态失败')
    } finally {
      finish(entry.Id)
    }
  }

  async function handleTestSaved(entry: UserNotificationInfo) {
    const key = entry.Id || entry.FriendlyName
    if (!begin(key)) return
    try {
      const res = await api.testWebhook(entry)
      if (res.Ok) {
        toast.success(`测试发送成功（HTTP ${res.StatusCode ?? 200}，${res.LatencyMs}ms）`)
      } else {
        toast.error(`测试发送失败：${res.Error || `HTTP ${res.StatusCode ?? '-'}`}`)
      }
      const deliveryList = await api.getWebhookDeliveries()
      setDeliveries(deliveryList)
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '测试发送失败')
    } finally {
      finish(key)
    }
  }

  async function handleTestDraft() {
    setFormError('')
    const built = buildNotificationPayload(form)
    if (built.error || !built.payload) {
      setFormError(built.error || '配置无效')
      return
    }
    const generation = editorGeneration.current
    setTestingDraft(true)
    try {
      const res = await api.testWebhook(built.payload)
      if (generation !== editorGeneration.current) return
      if (res.Ok) {
        toast.success(`测试发送成功（HTTP ${res.StatusCode ?? 200}，${res.LatencyMs}ms）`)
      } else {
        setFormError(`测试发送失败：${res.Error || `HTTP ${res.StatusCode ?? '-'}`}`)
      }
      const deliveryList = await api.getWebhookDeliveries()
      setDeliveries(deliveryList)
    } catch (err) {
      if (generation === editorGeneration.current) setFormError(err instanceof Error ? err.message : '测试发送失败')
    } finally {
      if (generation === editorGeneration.current) setTestingDraft(false)
    }
  }

  async function openSamplePreview(multipart: boolean) {
    setSampleMultipart(multipart)
    setSampleOpen(true)
    setSampleLoading(true)
    try {
      const data = await api.getWebhookSample(multipart)
      setSampleData(data)
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '获取示例 Payload 失败')
    } finally {
      setSampleLoading(false)
    }
  }

  async function refreshDeliveries() {
    try {
      const list = await api.getWebhookDeliveries()
      setDeliveries(list)
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '刷新投递记录失败')
    }
  }

  async function handleClearDeliveries() {
    try {
      await api.clearWebhookDeliveries()
      setDeliveries([])
      toast.success('已清空投递记录')
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '清空记录失败')
    }
  }

  if (loading) return <LoadingState />

  return (
    <div className="space-y-5">
      <PageHeader
        title="Webhooks"
        count={entries.length}
        actions={
          <>
            <Button variant="secondary" size="sm" onClick={() => void openSamplePreview(true)}>
              <Code2 className="h-3.5 w-3.5" />
              示例 Payload
            </Button>
            <Button size="sm" onClick={() => openEditor()}>
              <Plus className="h-3.5 w-3.5" />
              新增 Webhook
            </Button>
          </>
        }
      />

      {error && (
        <AlertBanner
          tone="error"
          action={
            <Button variant="secondary" size="sm" onClick={() => void loadAll()}>
              重试
            </Button>
          }
        >
          {error}
        </AlertBanner>
      )}

      <SectionCard
        title="已配置的 Webhook 端点"
        icon={<Webhook className="h-4 w-4" />}
      >
        <p className="mb-4 text-xs text-ink-muted leading-relaxed">
          完全兼容 Emby 4.10 Webhook 协议，开箱对接 MoviePilot、Home Assistant 及 Emby 通知机器人。
          新建端点默认使用 <code className="font-mono text-ink">multipart/form-data</code>（单字段 <code className="font-mono text-ink">data</code> 承载 JSON）。
        </p>

        {entries.length === 0 ? (
          <EmptyState
            icon={<Webhook className="h-8 w-8" />}
            title="暂未配置任何 Webhook"
            action={
              <Button size="sm" onClick={() => openEditor()}>
                <Plus className="h-3.5 w-3.5" />
                新增 Webhook
              </Button>
            }
          />
        ) : (
          <div className="space-y-3">
            {entries.map(entry => {
              const isMultipart = (entry.Options?.EnableMultipartFormData ?? 'true').toLowerCase() !== 'false'
              const rowKey = entry.Id || entry.FriendlyName
              const busy = pendingIds.has(rowKey)
              return (
                <div
                  key={rowKey}
                  className="flex flex-col gap-3 rounded-xl border border-line bg-canvas/40 p-4 md:flex-row md:items-center md:justify-between"
                >
                  <div className="min-w-0 space-y-1.5">
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="font-semibold text-[14px] text-ink truncate">
                        {entry.FriendlyName || '未命名 Webhook'}
                      </span>
                      <Badge tone={entry.Enabled ? 'success' : 'neutral'}>
                        {entry.Enabled ? '已启用' : '已停用'}
                      </Badge>
                      <Badge tone="accent">
                        {isMultipart ? 'multipart/form-data' : 'application/json'}
                      </Badge>
                      <Badge tone="neutral">
                        {entry.GroupItems ? '同剧合并入库' : '逐集发送'}
                      </Badge>
                      {entry.HasCustomHeaders && (
                        <Badge tone="warning">
                          自定义头 ({entry.CustomHeaderNames?.length ?? 0})
                        </Badge>
                      )}
                    </div>
                    <div className="font-mono text-xs text-ink-muted truncate">
                      {entry.Options?.Url || '—'}
                    </div>
                    <div className="flex flex-wrap items-center gap-1.5 text-[11.5px] text-ink-faint">
                      <span>订阅事件：{entry.EventIds.length} 项</span>
                      {entry.UserIds.length > 0 && (
                        <span>
                          · 限定用户：{entry.UserIds.map(id => userNameMap.get(id.toLowerCase()) || id.slice(0, 8)).join('、')}
                        </span>
                      )}
                      {entry.LibraryIds.length > 0 && (
                        <span>
                          · 限定媒体库：{entry.LibraryIds.map(id => libraryNameMap.get(id) || `已删除媒体库 #${id}`).join('、')}
                        </span>
                      )}
                    </div>
                  </div>

                  <div className="flex shrink-0 flex-wrap items-center gap-2">
                    <Button
                      variant="secondary"
                      size="sm"
                      disabled={busy}
                      onClick={() => void handleTestSaved(entry)}
                    >
                      <Send className="h-3.5 w-3.5" />
                      测试
                    </Button>
                    <Button
                      variant="secondary"
                      size="sm"
                      disabled={busy || !entry.Id}
                      onClick={() => void handleToggleEnabled(entry)}
                    >
                      {entry.Enabled ? '停用' : '启用'}
                    </Button>
                    <Button
                      variant="secondary"
                      size="sm"
                      disabled={busy}
                      onClick={() => openEditor(entry)}
                    >
                      <Pencil className="h-3.5 w-3.5" />
                      编辑
                    </Button>
                    <Button
                      variant="danger"
                      size="sm"
                      disabled={busy || !entry.Id}
                      onClick={() => void handleDelete(entry)}
                    >
                      <Trash2 className="h-3.5 w-3.5" />
                      删除
                    </Button>
                  </div>
                </div>
              )
            })}
          </div>
        )}
      </SectionCard>

      <SectionCard
        title="最近投递记录"
        icon={<History className="h-4 w-4" />}
        action={
          <div className="flex items-center gap-2">
            <Button variant="secondary" size="sm" onClick={() => void refreshDeliveries()}>
              <RefreshCw className="h-3.5 w-3.5" />
              刷新
            </Button>
            {deliveries.length > 0 && (
              <Button variant="ghost" size="sm" onClick={() => void handleClearDeliveries()}>
                清空
              </Button>
            )}
          </div>
        }
      >
        {deliveries.length === 0 ? (
          <p className="text-xs text-ink-faint">暂无投递记录（仅保留进程内最近 50 条，路径与查询参数已脱敏）。</p>
        ) : (
          <div className="overflow-x-auto">
            <table className="w-full text-left text-xs">
              <thead>
                <tr className="border-b border-line text-ink-faint">
                  <th className="py-2 pr-3 font-medium">时间</th>
                  <th className="py-2 pr-3 font-medium">端点</th>
                  <th className="py-2 pr-3 font-medium">目标主机</th>
                  <th className="py-2 pr-3 font-medium">事件</th>
                  <th className="py-2 pr-3 font-medium">状态</th>
                  <th className="py-2 pr-3 font-medium">耗时</th>
                  <th className="py-2 font-medium">详情</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-line">
                {deliveries.map((rec, idx) => (
                  <tr key={`${rec.Timestamp}-${rec.EndpointId}-${idx}`}>
                    <td className="py-2 pr-3 font-mono text-[11px] text-ink-muted whitespace-nowrap">
                      {formatDateTime(rec.Timestamp, { includeSeconds: true, rawOnInvalid: true })}
                    </td>
                    <td className="py-2 pr-3 font-medium text-ink whitespace-nowrap">
                      {rec.EndpointName}
                    </td>
                    <td className="py-2 pr-3 font-mono text-[11px] text-ink-muted whitespace-nowrap">
                      {rec.TargetHost}
                    </td>
                    <td className="py-2 pr-3 font-mono text-[11px] text-ink whitespace-nowrap">
                      {rec.Event}
                    </td>
                    <td className="py-2 pr-3 whitespace-nowrap">
                      {rec.Success ? (
                        <Badge tone="success">
                          <CheckCircle2 className="h-3 w-3" />
                          {rec.StatusCode ?? 200}
                        </Badge>
                      ) : (
                        <Badge tone="danger">
                          <XCircle className="h-3 w-3" />
                          {rec.StatusCode ?? '失败'}
                        </Badge>
                      )}
                    </td>
                    <td className="py-2 pr-3 font-mono text-[11px] text-ink-muted whitespace-nowrap">
                      {rec.LatencyMs} ms
                    </td>
                    <td className="py-2 text-ink-muted max-w-[260px] truncate" title={rec.Error || ''}>
                      {rec.Error || '—'}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </SectionCard>

      {/* Add / Edit Dialog */}
      <Dialog open={editorOpen} onOpenChange={open => { if (!open && !saving) closeEditor() }}>
        <DialogContent className="w-[min(700px,calc(100vw-32px))]">
          <DialogHeader>
            <DialogTitle>{form.id ? '编辑 Webhook' : '新增 Webhook'}</DialogTitle>
            <DialogDescription>
              配置 Emby 兼容 Webhook 目标地址、报文格式与订阅事件。对接 MoviePilot 可直接点击下方「MoviePilot 推荐」预设。
            </DialogDescription>
          </DialogHeader>

          <form onSubmit={handleSave} className="space-y-4">
            {formError && <AlertBanner tone="error">{formError}</AlertBanner>}

            <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
              <Field label="名称">
                <Input
                  value={form.friendlyName}
                  onChange={e => setForm(prev => ({ ...prev, friendlyName: e.target.value }))}
                  placeholder="例如：MoviePilot / Home Assistant"
                />
              </Field>

              <Field label="请求格式" hint="Emby 默认及 MoviePilot 均使用 multipart/form-data">
                <select
                  value={form.enableMultipart ? 'multipart' : 'json'}
                  onChange={e => setForm(prev => ({ ...prev, enableMultipart: e.target.value === 'multipart' }))}
                  className="h-9 w-full rounded-lg border border-line-strong bg-surface dark:bg-subtle px-3 text-[13.5px] text-ink focus:border-accent focus:outline-none focus:ring-2 focus:ring-accent/25"
                >
                  <option value="multipart">multipart/form-data（Emby 默认 / MoviePilot）</option>
                  <option value="json">application/json（原始 JSON）</option>
                </select>
              </Field>
            </div>

            <Field
              label="目标 URL"
              hint="MoviePilot 示例：http://moviepilot:3000/api/v1/webhook/?token=你的令牌&source=Linlang"
            >
              <Input
                value={form.url}
                onChange={e => setForm(prev => ({ ...prev, url: e.target.value }))}
                placeholder="http://192.168.1.10:3000/api/v1/webhook/?token=...&source=Linlang"
                required
              />
            </Field>

            <div className="space-y-2 rounded-xl border border-line bg-canvas/40 p-3.5">
              <SwitchRow
                label="启用此 Webhook"
                hint="停用后保留配置但不发送任何事件"
                checked={form.enabled}
                onCheckedChange={checked => setForm(prev => ({ ...prev, enabled: checked }))}
              />
              <div className="border-t border-line pt-2">
                <SwitchRow
                  label="合并同批入库剧集（GroupItems）"
                  hint="开启时 5 秒内同一剧集新增多集将汇总为 1 条通知；对接 MoviePilot 建议关闭以保留每集集号与路径"
                  checked={form.groupItems}
                  onCheckedChange={checked => setForm(prev => ({ ...prev, groupItems: checked }))}
                />
              </div>
            </div>

            {/* Events */}
            <div className="space-y-2.5">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <label className="text-[13px] font-medium text-ink">
                  订阅事件（已选 {form.eventIds.length} 项）
                </label>
                <div className="flex flex-wrap items-center gap-1.5">
                  <Button type="button" variant="secondary" size="sm" onClick={applyMoviePilotPreset}>
                    <Sparkles className="h-3.5 w-3.5" />
                    MoviePilot 推荐
                  </Button>
                  <Button
                    type="button"
                    variant="secondary"
                    size="sm"
                    onClick={() => setForm(prev => ({ ...prev, eventIds: [...PLAYBACK_EVENTS] }))}
                  >
                    仅播放
                  </Button>
                  <Button
                    type="button"
                    variant="ghost"
                    size="sm"
                    onClick={() => setForm(prev => ({ ...prev, eventIds: [...allEventIds] }))}
                  >
                    全选
                  </Button>
                  <Button
                    type="button"
                    variant="ghost"
                    size="sm"
                    onClick={() => setForm(prev => ({ ...prev, eventIds: [] }))}
                  >
                    清空
                  </Button>
                </div>
              </div>

              <div className="space-y-3 rounded-xl border border-line bg-canvas/30 p-3.5 max-h-64 overflow-y-auto">
                {categories.map(cat => (
                  <div key={cat.Id} className="space-y-1.5">
                    <div className="text-[11.5px] font-semibold uppercase tracking-wider text-ink-faint">
                      {CATEGORY_LABELS[cat.Id] || cat.Name}
                    </div>
                    <div className="grid grid-cols-1 gap-1.5 sm:grid-cols-2">
                      {cat.Events.map(ev => {
                        const checked = form.eventIds.includes(ev.Id)
                        return (
                          <label
                            key={ev.Id}
                            className={cn(
                              'flex cursor-pointer items-center gap-2 rounded-lg border px-2.5 py-1.5 text-xs transition-colors',
                              checked
                                ? 'border-accent/40 bg-accent-soft/60 text-ink'
                                : 'border-line bg-surface/60 text-ink-muted hover:bg-subtle',
                            )}
                          >
                            <input
                              type="checkbox"
                              checked={checked}
                              onChange={() =>
                                setForm(prev => ({
                                  ...prev,
                                  eventIds: toggleListValue(prev.eventIds, ev.Id),
                                }))
                              }
                              className="h-3.5 w-3.5 accent-accent"
                            />
                            <span className="truncate font-medium">
                              {EVENT_LABELS[ev.Id] || ev.Name}
                            </span>
                            <span className="ml-auto font-mono text-[10px] text-ink-faint">
                              {ev.Id}
                            </span>
                          </label>
                        )
                      })}
                    </div>
                  </div>
                ))}
              </div>
            </div>

            {/* Scope Filters */}
            <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
              <Field label="限定用户（留空 = 全部用户）">
                <div className="flex flex-wrap gap-1.5 rounded-lg border border-line bg-canvas/30 p-2 min-h-[42px]">
                  {users.map(u => {
                    const compactId = u.Id.replace(/-/g, '').toLowerCase()
                    const selected = form.userIds.some(id => id.replace(/-/g, '').toLowerCase() === compactId)
                    return (
                      <button
                        key={u.Id}
                        type="button"
                        onClick={() =>
                          setForm(prev => ({
                            ...prev,
                            userIds: selected
                              ? prev.userIds.filter(id => id.replace(/-/g, '').toLowerCase() !== compactId)
                              : [...prev.userIds, compactId],
                          }))
                        }
                        className={cn(
                          'rounded-full border px-2.5 py-0.5 text-xs transition-colors',
                          selected
                            ? 'border-accent bg-accent-soft text-accent font-medium'
                            : 'border-line bg-surface text-ink-muted hover:text-ink',
                        )}
                      >
                        {u.Name}
                      </button>
                    )
                  })}
                </div>
              </Field>

              <Field
                label="限定媒体库（留空 = 全部媒体库）"
                hint={missingLibraryIds.length ? '请先移除已删除的媒体库，再保存。' : undefined}
              >
                <div className="flex flex-wrap gap-1.5 rounded-lg border border-line bg-canvas/30 p-2 min-h-[42px]">
                  {missingLibraryIds.map(id => (
                    <button
                      key={id}
                      type="button"
                      aria-label={`移除已删除媒体库 #${id}`}
                      onClick={() => setForm(prev => ({
                        ...prev,
                        libraryIds: prev.libraryIds.filter(value => value !== id),
                      }))}
                      className="rounded-full border border-danger px-2.5 py-0.5 text-xs text-danger"
                    >
                      已删除媒体库 #{id} ×
                    </button>
                  ))}
                  {libraries.map(lib => {
                    const libId = String(lib.ItemId || '')
                    if (!libId) return null
                    const selected = form.libraryIds.includes(libId)
                    return (
                      <button
                        key={libId}
                        type="button"
                        onClick={() =>
                          setForm(prev => ({
                            ...prev,
                            libraryIds: toggleListValue(prev.libraryIds, libId),
                          }))
                        }
                        className={cn(
                          'rounded-full border px-2.5 py-0.5 text-xs transition-colors',
                          selected
                            ? 'border-accent bg-accent-soft text-accent font-medium'
                            : 'border-line bg-surface text-ink-muted hover:text-ink',
                        )}
                      >
                        {lib.Name}
                      </button>
                    )
                  })}
                </div>
              </Field>
            </div>

            {/* Write-only Custom Headers */}
            <Field
              label="自定义 HTTP 请求头（可选，写只读）"
              hint={
                form.existingHeaderNames.length > 0
                  ? `已配置头：${form.existingHeaderNames.join('、')}。留空保存将保留现有请求头；输入新内容将整体覆盖。`
                  : '每行一条，格式为 Header-Name: value（例如 Authorization: Bearer xxx），不会在读取接口中回显密钥。'
              }
            >
              <Textarea
                value={form.headersText}
                disabled={form.clearCustomHeaders}
                onChange={e => setForm(prev => ({ ...prev, headersText: e.target.value }))}
                placeholder={'Authorization: Bearer your-secret-token\nX-Webhook-Secret: optional'}
                className="font-mono text-xs min-h-[68px]"
              />
              {form.existingHeaderNames.length > 0 && (
                <label className="mt-1.5 flex items-center gap-2 text-xs text-ink-muted">
                  <input
                    type="checkbox"
                    checked={form.clearCustomHeaders}
                    onChange={e => setForm(prev => ({ ...prev, clearCustomHeaders: e.target.checked }))}
                    className="h-3.5 w-3.5 accent-accent"
                  />
                  <span>保存时清空全部已配置的自定义请求头</span>
                </label>
              )}
            </Field>

            <DialogFooter>
              <div className="flex w-full flex-wrap items-center justify-between gap-2">
                <div className="flex items-center gap-2">
                  <Button
                    type="button"
                    variant="secondary"
                    size="sm"
                    onClick={() => void openSamplePreview(form.enableMultipart)}
                  >
                    <Code2 className="h-3.5 w-3.5" />
                    示例 Payload
                  </Button>
                  <Button
                    type="button"
                    variant="secondary"
                    size="sm"
                    disabled={testingDraft || saving}
                    onClick={() => void handleTestDraft()}
                  >
                    <Send className="h-3.5 w-3.5" />
                    {testingDraft ? '发送中...' : '发送测试'}
                  </Button>
                </div>
                <div className="flex items-center gap-2">
                  <Button type="button" variant="ghost" disabled={saving} onClick={closeEditor}>
                    取消
                  </Button>
                  <Button type="submit" disabled={saving || testingDraft || missingLibraryIds.length > 0}>
                    {saving ? '保存中...' : '保存'}
                  </Button>
                </div>
              </div>
            </DialogFooter>
          </form>
        </DialogContent>
      </Dialog>

      {/* Sample Payload Preview Dialog */}
      <Dialog open={sampleOpen} onOpenChange={setSampleOpen}>
        <DialogContent className="w-[min(640px,calc(100vw-32px))]">
          <DialogHeader>
            <DialogTitle>Emby Webhook 示例 Payload</DialogTitle>
            <DialogDescription>
              来自 <code className="font-mono">GET /Webhooks/Sample</code> 的实时报文结构预览。
            </DialogDescription>
          </DialogHeader>

          <div className="mb-3 flex items-center gap-2">
            <Button
              type="button"
              size="sm"
              variant={sampleMultipart ? 'primary' : 'secondary'}
              onClick={() => void openSamplePreview(true)}
            >
              multipart/form-data
            </Button>
            <Button
              type="button"
              size="sm"
              variant={!sampleMultipart ? 'primary' : 'secondary'}
              onClick={() => void openSamplePreview(false)}
            >
              application/json
            </Button>
          </div>

          {sampleLoading ? (
            <LoadingState />
          ) : sampleData ? (
            <div className="space-y-3">
              <div className="flex flex-wrap items-center gap-2 text-xs text-ink-muted">
                <span>Content-Type:</span>
                <Badge tone="accent">{sampleData.ContentType}</Badge>
                {sampleData.Parts[0]?.Name && (
                  <>
                    <span>Form Field:</span>
                    <Badge tone="neutral">{sampleData.Parts[0].Name}</Badge>
                  </>
                )}
              </div>
              <pre className="max-h-[55vh] overflow-auto rounded-xl border border-line bg-canvas/70 p-3.5 font-mono text-[11.5px] leading-relaxed text-ink">
                {sampleData.Parts[0]?.Body || '{}'}
              </pre>
            </div>
          ) : null}
        </DialogContent>
      </Dialog>
    </div>
  )
}
