import { useEffect, useState, type FormEvent } from 'react'
import { Check, History, Link2, SlidersHorizontal } from 'lucide-react'
import { api, ApiError, type DirectLinkConfigView } from '../api'
import { useFeedback } from '../components/Feedback'
import { Button, RefreshButton } from '../components/ui/button'
import { Field, Input, NumericInput, Textarea } from '../components/ui/input'
import { AlertBanner, Badge, Card, LoadingState, PageHeader, SectionCard } from '../components/ui/primitives'
import { Select } from '../components/ui/select'
import { Switch, SwitchRow } from '../components/ui/switch'
import { formatDateTime } from '../lib/format'
import { useCachedList } from '../lib/useCachedList'
import { cn } from '../lib/utils'
import {
  buildDirectLinkTest,
  buildDirectLinkUpdate,
  createDirectLinkForm,
  DIRECT_LINK_TIMEOUT_MAX_MS,
  DIRECT_LINK_TIMEOUT_MIN_MS,
  directLinkLibraries,
  directLinkTargetHost,
  finishDirectLinkTest,
  refreshDirectLinkConfig,
  resolverNeedsSync,
  resolverOriginChanged,
  syncDirectLinkResolver,
  type DirectLinkDraft,
  type DirectLinkForm,
  type DirectLinkTestRun,
} from './directLinkLogic'

function OutcomeBadge({ outcome }: { outcome: string }) {
  switch (outcome) {
    case 'redirected': return <Badge tone="success">已重定向</Badge>
    case 'fallback': return <Badge tone="warning">已回退</Badge>
    case 'fallback_blocked': return <Badge tone="danger">已拦截</Badge>
    case 'error': return <Badge tone="danger">异常</Badge>
    default: return <Badge>未知</Badge>
  }
}

function LibraryPicker({ ids, onChange }: { ids: string[]; onChange: (ids: string[]) => void }) {
  const { items, hasLoaded, loading, load, error } = useCachedList('direct-link:libraries', {
    fetchPage: api.getLibraries,
  })
  const names = directLinkLibraries(items)
  for (const id of ids) {
    if (!names.has(id)) names.set(id, `媒体库 #${id}`)
  }
  return (
    <Field label="适用媒体库" hint="可多选，留空表示全部媒体库。">
      {error && (
        <AlertBanner action={<RefreshButton onClick={load} disabled={loading} spinning={loading} />}>
          媒体库加载失败，已保留原有选择。
        </AlertBanner>
      )}
      <div className="flex flex-wrap gap-2">
        {!hasLoaded && loading && <span className="text-xs text-ink-faint">正在加载媒体库…</span>}
        {hasLoaded && names.size === 0 && <span className="text-xs text-ink-faint">暂无媒体库</span>}
        {[...names].map(([id, name]) => {
          const selected = ids.includes(id)
          return (
            <button
              key={id}
              type="button"
              aria-pressed={selected}
              onClick={() => onChange(selected ? ids.filter(value => value !== id) : [...ids, id])}
              className={cn(
                'inline-flex max-w-full items-center gap-1 rounded-full border px-2.5 py-1 text-xs transition-colors',
                selected ? 'border-accent bg-accent-soft text-accent' : 'border-line text-ink-muted hover:text-ink',
              )}
            >
              {selected && <Check className="h-3 w-3 shrink-0" />}
              <span className="truncate">{name}</span>
            </button>
          )
        })}
      </div>
    </Field>
  )
}

function ConfigFields({ config, draft, edit }: {
  config: DirectLinkConfigView
  draft: DirectLinkDraft
  edit: (changes: DirectLinkDraft) => void
}) {
  const clearToken = draft.AuthToken === null
  const clearHeaders = draft.CustomHeaders === null
  const originChanged = resolverOriginChanged(config.ResolverUrl, draft.ResolverUrl)
  const losingToken = originChanged && config.HasAuthToken && !draft.AuthToken?.trim()
  const losingHeaders = originChanged && config.HasCustomHeaders && !draft.CustomHeaders?.trim()
  const headerNames = config.CustomHeaderNames.join('、')

  return (
    <div className="grid gap-5 xl:grid-cols-2 xl:gap-8">
      <div className="min-w-0 space-y-4">
        <Field
          label="Resolver URL"
          hint="保存后隐藏查询参数。更改协议、主机或端口时，未重新填写的令牌和自定义请求头会自动清空。"
        >
          <Input
            type="url"
            aria-label="Resolver URL"
            autoComplete="off"
            spellCheck={false}
            required={draft.Enabled ?? config.Enabled}
            value={draft.ResolverUrl ?? config.ResolverUrl}
            onChange={event => edit({ ResolverUrl: event.target.value })}
            placeholder="https://resolver.example/resolve"
          />
        </Field>

        <Field
          label="鉴权令牌（Auth Token）"
          hint={clearToken || losingToken
            ? '保存后将清空令牌。'
            : config.HasAuthToken ? '已配置 ••••••••，留空可沿用原令牌。' : '未配置令牌'}
        >
          <div className="flex items-center gap-2">
            <Input
              type="password"
              aria-label="鉴权令牌"
              autoComplete="new-password"
              value={draft.AuthToken ?? ''}
              onChange={event => edit({ AuthToken: event.target.value })}
              placeholder="输入新令牌"
            />
            <Button
              size="sm"
              variant={clearToken ? 'secondary' : 'ghost'}
              disabled={!config.HasAuthToken && !draft.AuthToken && !clearToken}
              onClick={() => edit({ AuthToken: clearToken ? '' : null })}
            >
              {clearToken ? '撤销清空' : '清空令牌'}
            </Button>
          </div>
        </Field>

        <Field label="自定义请求头" hint="每行填写一个 Header-Name: value。填写后将替换全部已存请求头。">
          <Textarea
            aria-label="自定义请求头"
            className="font-mono text-xs"
            autoComplete="off"
            spellCheck={false}
            value={draft.CustomHeaders ?? ''}
            onChange={event => edit({ CustomHeaders: event.target.value })}
            placeholder="Header-Name: value"
          />
          <div className="flex items-center justify-between gap-2">
            <span className="break-all text-xs text-ink-muted">
              {clearHeaders || losingHeaders
                ? '保存后将清空请求头。'
                : config.HasCustomHeaders ? `已配置 ${headerNames}（值已隐藏）` : '未配置请求头'}
            </span>
            <Button
              size="sm"
              variant={clearHeaders ? 'secondary' : 'ghost'}
              disabled={!config.HasCustomHeaders && !draft.CustomHeaders && !clearHeaders}
              onClick={() => edit({ CustomHeaders: clearHeaders ? '' : null })}
            >
              {clearHeaders ? '撤销清空' : '清空自定义请求头'}
            </Button>
          </div>
        </Field>

        <div className="grid gap-3 sm:grid-cols-3">
          <Field label="超时（ms）">
            <NumericInput
              aria-label="超时（ms）" min={DIRECT_LINK_TIMEOUT_MIN_MS} max={DIRECT_LINK_TIMEOUT_MAX_MS}
              value={draft.TimeoutMs ?? config.TimeoutMs}
              onValueChange={value => edit({ TimeoutMs: value })}
            />
          </Field>
          <Field label="默认缓存 TTL（秒）">
            <NumericInput
              aria-label="默认缓存 TTL（秒）" min={0} max={86400}
              value={draft.DefaultCacheTtlSeconds ?? config.DefaultCacheTtlSeconds}
              onValueChange={value => edit({ DefaultCacheTtlSeconds: value })}
            />
          </Field>
          <Field label="最大缓存 TTL（秒）" hint="设为 0 关闭缓存。">
            <NumericInput
              aria-label="最大缓存 TTL（秒）" min={0} max={86400}
              value={draft.MaxCacheTtlSeconds ?? config.MaxCacheTtlSeconds}
              onValueChange={value => edit({ MaxCacheTtlSeconds: value })}
            />
          </Field>
        </div>
      </div>

      <div className="min-w-0 space-y-4">
        <Field label="网络策略">
          <Select
            aria-label="网络策略"
            value={draft.NetworkPolicy ?? config.NetworkPolicy}
            onValueChange={value => edit({ NetworkPolicy: value === 'all' ? 'all' : 'wan_only' })}
            options={[
              { value: 'wan_only', label: '仅公网' },
              { value: 'all', label: '全部网络' },
            ]}
          />
        </Field>
        <div className="rounded-xl border border-line bg-canvas/40 px-4 py-3">
          <SwitchRow
            label="下载时启用直链"
            checked={draft.EnableForDownload ?? config.EnableForDownload}
            onCheckedChange={value => edit({ EnableForDownload: value })}
          />
          <SwitchRow
            label="允许回退到本机直出"
            hint="关闭后，范围内的请求若解析失败或未返回重定向，将收到 HTTP 502 Bad Gateway，Linlang 不再直出媒体，以节省上行带宽。范围外的请求仍可正常播放，例如「仅公网」下的局域网请求。"
            checked={draft.AllowFallback ?? config.AllowFallback ?? true}
            onCheckedChange={value => edit({ AllowFallback: value })}
          />
        </div>
        <LibraryPicker ids={draft.LibraryIds ?? config.LibraryIds} onChange={ids => edit({ LibraryIds: ids })} />
        <Field label="路径前缀" hint="每行一个前缀，留空表示所有路径。">
          <Textarea
            aria-label="路径前缀"
            className="font-mono text-xs"
            spellCheck={false}
            value={draft.PathPrefixes ?? config.PathPrefixes.join('\n')}
            onChange={event => edit({ PathPrefixes: event.target.value })}
            placeholder="/media/movies"
          />
        </Field>
      </div>
    </div>
  )
}

function TestPanel({ run, saving, onTest, resetResult }: {
  run?: DirectLinkTestRun
  saving: boolean
  onTest: (source: string, type: 'stream' | 'download') => void
  resetResult: () => void
}) {
  const [source, setSource] = useState('')
  const [requestType, setRequestType] = useState<'stream' | 'download'>('stream')
  const { pending: testing, result, error } = run ?? {}

  function test(event: FormEvent) {
    event.preventDefault()
    if (testing || saving || !source.trim()) return
    onTest(source, requestType)
  }

  return (
    <SectionCard title="测试解析" icon={<Link2 className="h-4 w-4" />} bodyClassName="space-y-3">
      <form onSubmit={test} className="grid items-end gap-3 sm:grid-cols-[1fr_150px_auto]">
        <Field label="条目 ID 或路径">
          <Input
            aria-label="条目 ID 或路径"
            placeholder="例如 42 或 /media/movie.mkv"
            autoComplete="off"
            disabled={testing}
            value={source}
            onChange={event => {
              setSource(event.target.value)
              resetResult()
            }}
          />
        </Field>
        <Field label="请求类型">
          <Select
            aria-label="请求类型"
            value={requestType}
            disabled={testing}
            onValueChange={value => {
              setRequestType(value === 'download' ? 'download' : 'stream')
              resetResult()
            }}
            options={[
              { value: 'stream', label: '直链播放' },
              { value: 'download', label: '下载' },
            ]}
          />
        </Field>
        <Button type="submit" disabled={testing || saving || !source.trim()}>
          {testing ? '解析中…' : '测试解析'}
        </Button>
      </form>
      <p className="text-xs text-ink-faint">测试仅使用已保存的配置，未保存的更改不会生效。</p>
      <div aria-live="polite">
        {error && <AlertBanner className="mb-0">{error}</AlertBanner>}
        {result && (
          <div className="flex flex-wrap items-center gap-x-5 gap-y-2 rounded-lg bg-subtle px-3 py-2.5 text-xs tabular-nums">
            <OutcomeBadge outcome={result.Outcome} />
            <span className="break-all">目标主机：{directLinkTargetHost(result.TargetHost)}</span>
            <span>TTL：{result.TtlSeconds == null ? '—' : `${result.TtlSeconds} 秒`}</span>
            <span>耗时：{result.LatencyMs} ms</span>
            {result.Error && <span className="break-words text-danger">{result.Error}</span>}
          </div>
        )}
      </div>
    </SectionCard>
  )
}

function ResolutionLogs({ refreshConfig, busy }: { refreshConfig: () => void; busy: boolean }) {
  const { items, hasLoaded, loading, load, error } = useCachedList('direct-link:logs', {
    fetchList: api.getDirectLinkLogs,
  })
  const newestFirst = [...items].sort((a, b) => Date.parse(b.Timestamp) - Date.parse(a.Timestamp))
  return (
    <SectionCard
      title="302 解析记录"
      icon={<History className="h-4 w-4" />}
      action={
        <RefreshButton
          onClick={() => {
            void load()
            refreshConfig()
          }}
          spinning={loading}
          disabled={loading || busy}
        />
      }
    >
      {error && <AlertBanner>{error}</AlertBanner>}
      {loading && !hasLoaded && <LoadingState />}
      {hasLoaded && items.length === 0 && <p className="text-xs text-ink-faint">暂无解析记录</p>}
      {items.length > 0 && (
        <div className="max-h-[520px] overflow-auto">
          <table className="w-full text-left text-xs" aria-label="302 解析记录">
            <thead className="sticky top-0 bg-surface text-ink-faint">
              <tr className="border-b border-line">
                {['时间', '类型', '条目 / 路径', '用户 / IP', '结果', '目标主机', '耗时', '错误'].map(label => (
                  <th key={label} className="whitespace-nowrap py-2 pr-4 font-medium">{label}</th>
                ))}
              </tr>
            </thead>
            <tbody className="divide-y divide-line">
              {newestFirst.map((entry, index) => (
                <tr key={`${entry.Timestamp}-${index}`} className="text-ink-muted">
                  <td className="whitespace-nowrap py-3 pr-4 tabular-nums">
                    {formatDateTime(entry.Timestamp, { includeSeconds: true })}
                  </td>
                  <td className="whitespace-nowrap pr-4">{entry.RequestType === 'download' ? '下载' : '直链播放'}</td>
                  <td className="min-w-44 max-w-xs break-all py-3 pr-4">
                    <div className="font-medium text-ink">{entry.ItemName} {entry.ItemId && `#${entry.ItemId}`}</div>
                    <div className="font-mono text-[11px]">{entry.Path}</div>
                  </td>
                  <td className="min-w-32 py-3 pr-4">
                    <div className="flex items-center gap-1.5">
                      <span className="break-all">{entry.Username || '—'}</span>
                      <Badge tone={entry.IsLan ? 'accent' : 'neutral'}>{entry.IsLan ? 'LAN' : 'WAN'}</Badge>
                    </div>
                    <div className="break-all font-mono text-[11px]">{entry.ClientIp || '—'}</div>
                  </td>
                  <td className="whitespace-nowrap pr-4"><OutcomeBadge outcome={entry.Outcome} /></td>
                  <td className="min-w-28 max-w-48 break-all pr-4 font-mono">{directLinkTargetHost(entry.TargetHost)}</td>
                  <td className="whitespace-nowrap pr-4 tabular-nums">{entry.LatencyMs} ms</td>
                  <td className="min-w-28 max-w-56 break-words py-3">{entry.Error || '—'}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
    </SectionCard>
  )
}

function DirectLinkSettings() {
  const { toast } = useFeedback()
  const [form, setForm] = useState<DirectLinkForm | null>(null)
  const [error, setError] = useState('')
  const [attempt, setAttempt] = useState(0)
  const [saving, setSaving] = useState(false)
  const [clearing, setClearing] = useState(false)
  const [refreshing, setRefreshing] = useState(false)
  const busy = saving || clearing || refreshing

  useEffect(() => {
    let cancelled = false
    setError('')
    void api.getDirectLinkConfig()
      .then(view => { if (!cancelled) setForm(createDirectLinkForm(view)) })
      .catch(reason => {
        if (!cancelled) setError(reason instanceof Error ? reason.message : '加载直链配置失败')
      })
    return () => { cancelled = true }
  }, [attempt])

  const logs = <ResolutionLogs key="logs" refreshConfig={refreshCacheCount} busy={busy} />
  if (!form) {
    return (
      <>
        {error ? (
          <AlertBanner action={<Button size="sm" onClick={() => setAttempt(value => value + 1)}>重试</Button>}>
            {error}
          </AlertBanner>
        ) : <LoadingState />}
        {logs}
      </>
    )
  }

  const { saved: config, draft, baseResolverUrl } = form
  const dirty = Object.keys(draft).length > 0
  const needsSync = resolverNeedsSync(config, draft, baseResolverUrl)

  function updateForm(update: (current: DirectLinkForm) => DirectLinkForm) {
    setForm(current => current && update(current))
  }

  async function refreshSavedConfig() {
    const refreshed = await api.getDirectLinkConfig()
    updateForm(current => refreshDirectLinkConfig(current, refreshed))
  }

  async function refreshCacheCount() {
    if (!form) {
      setAttempt(value => value + 1)
      return
    }
    setRefreshing(true)
    try {
      await refreshSavedConfig()
    } catch {
      toast.error('刷新缓存条目数失败，请重试')
    } finally {
      setRefreshing(false)
    }
  }

  function edit(changes: DirectLinkDraft) {
    updateForm(current => {
      const next = { ...current.draft, ...changes }
      if (changes.AuthToken === '') delete next.AuthToken
      if (changes.CustomHeaders === '') delete next.CustomHeaders
      return {
        ...current,
        draft: next,
        baseResolverUrl: Object.keys(next).length ? current.baseResolverUrl : current.saved.ResolverUrl,
      }
    })
  }

  function discardDraft() {
    updateForm(current => ({ ...current, draft: {}, baseResolverUrl: current.saved.ResolverUrl }))
  }

  async function save(event: FormEvent) {
    event.preventDefault()
    if (!dirty || needsSync || busy) return
    try {
      const payload = buildDirectLinkUpdate(config, draft, baseResolverUrl)
      if (Object.keys(payload).some(key => key !== 'ExpectedResolverOrigin')) {
        setSaving(true)
        const saved = await api.updateDirectLinkConfig(payload)
        // A successful save can change credentials or query parameters hidden by the view.
        setForm(createDirectLinkForm(saved))
        toast.success('直链配置已保存并生效')
      } else discardDraft()
    } catch (reason) {
      if (reason instanceof ApiError && reason.status === 409) {
        try {
          await refreshSavedConfig()
          toast.error('解析地址已变更，已保留草稿。请确认解析地址后再保存。')
        } catch {
          toast.error('解析地址已变更，刷新配置失败。请刷新解析记录后确认地址，草稿已保留。')
        }
      } else {
        toast.error(reason instanceof Error ? reason.message : '保存直链配置失败')
      }
    } finally {
      setSaving(false)
    }
  }

  async function clearCache() {
    if (busy) return
    setClearing(true)
    try {
      await api.clearDirectLinkCache()
      const refreshed = await api.getDirectLinkConfig().catch(() => null)
      updateForm(current => refreshDirectLinkConfig(current, refreshed ?? { ...current.saved, CacheEntryCount: 0 }))
      if (refreshed) toast.success('缓存已清空')
      else toast.error('缓存已清空，但刷新条目数失败')
    } catch (reason) {
      toast.error(reason instanceof Error ? reason.message : '清空缓存失败')
    } finally {
      setClearing(false)
    }
  }

  async function testResolver(source: string, type: 'stream' | 'download') {
    const pending = { pending: true }
    updateForm(current => ({ ...current, test: pending }))
    let outcome: DirectLinkTestRun
    try {
      outcome = { result: await api.testDirectLink(buildDirectLinkTest(source, type)) }
    } catch (reason) {
      outcome = { error: reason instanceof Error ? reason.message : '测试解析失败' }
    }
    updateForm(current => finishDirectLinkTest(current, pending, outcome))
  }

  return (
    <>
      <form onSubmit={save}>
        <fieldset disabled={saving || clearing} className="min-w-0">
          <SectionCard
            title="解析配置"
            icon={<SlidersHorizontal className="h-4 w-4" />}
            action={
              <label className="flex items-center gap-2 text-[13px] font-medium">
                启用 302 直链
                <Switch
                  aria-label="启用 302 直链"
                  checked={draft.Enabled ?? config.Enabled}
                  onCheckedChange={value => edit({ Enabled: value })}
                />
              </label>
            }
          >
            {resolverOriginChanged(baseResolverUrl, config.ResolverUrl) && (
              <AlertBanner
                className="flex-wrap"
                action={<Button size="sm" onClick={() => updateForm(syncDirectLinkResolver)}>同步最新地址</Button>}
              >
                <span role="alert">
                  服务器的解析地址已变更为 <strong className="break-all">{config.ResolverUrl || '（未设置）'}</strong>。
                  {needsSync ? '请先同步最新地址或手动指定解析地址，再保存更改。' : '请确认草稿中的解析地址后再保存。'}
                  同步会保留草稿中的令牌和请求头。
                </span>
              </AlertBanner>
            )}
            <ConfigFields
              config={config}
              draft={needsSync ? { ...draft, ResolverUrl: baseResolverUrl } : draft}
              edit={edit}
            />
            <div className="mt-5 flex items-center justify-end gap-3 border-t border-line pt-4">
              {dirty && <Button variant="ghost" onClick={discardDraft}>放弃更改</Button>}
              <Button type="submit" variant="primary" disabled={!dirty || needsSync || busy}>
                {saving ? '保存中…' : '保存更改'}
              </Button>
            </div>
          </SectionCard>
        </fieldset>
      </form>
      <Card className="flex items-center justify-between gap-2 px-5 py-3 text-[13px] tabular-nums">
        <span>当前缓存条目：{config.CacheEntryCount}</span>
        <Button size="sm" onClick={clearCache} disabled={busy}>清空缓存</Button>
      </Card>
      <TestPanel
        run={form.test}
        saving={saving}
        onTest={testResolver}
        resetResult={() => updateForm(current => ({ ...current, test: undefined }))}
      />
      {logs}
    </>
  )
}

export default function DirectLinkPage() {
  return (
    <div>
      <PageHeader title="302 直链" />
      <div className="space-y-4">
        <DirectLinkSettings />
      </div>
    </div>
  )
}
