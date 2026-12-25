import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { History, ImagePlus } from 'lucide-react'
import { api, ApiError, type PosterizarrConfigView, type PosterizarrLogEntry } from '../api'
import { useFeedback } from '../components/Feedback'
import { Button } from '../components/ui/button'
import { Field, Input, NumericInput } from '../components/ui/input'
import { AlertBanner, Badge, LoadingState, PageHeader, SectionCard } from '../components/ui/primitives'
import { Switch, SwitchRow } from '../components/ui/switch'
import { formatDateTime } from '../lib/format'
import { createSingleFlightPoller } from '../lib/singleFlightPoller'
import { draftOf, editDraft, isConfigStale, originOf, testPayload, updatePayload, type Draft } from './posterizarrLogic'

const statusText = { disabled: '已停用', disconnected: '连接断开', connecting: '正在连接', connected: '已连接' }
const client = api.posterizarr

function HistoryTable({ logs }: { logs: PosterizarrLogEntry[] }) {
  return (
    <SectionCard title="最近记录" icon={<History className="h-4 w-4" />}>
      {!logs.length ? <p className="text-xs text-ink-faint">暂无记录</p> : (
        <div className="max-h-[460px] overflow-auto">
          <table aria-label="Posterizarr 最近记录" className="w-full whitespace-nowrap text-left text-xs tabular-nums">
            <thead className="sticky top-0 bg-surface text-ink-faint">
              <tr>{['时间', '操作', '目标', '结果', '耗时', '错误'].map(title => (
                <th key={title} className="py-2 pr-4 font-medium">{title}</th>
              ))}</tr>
            </thead>
            <tbody className="divide-y divide-line text-ink-muted">
              {logs.map((row, i) => (
                <tr key={row.Timestamp + i}>
                  <td className="py-3 pr-4">{formatDateTime(row.Timestamp, { includeSeconds: true })}</td>
                  <td className="pr-4">{row.Action}</td>
                  <td className="pr-4">{row.Target}</td>
                  <td className="pr-4"><Badge tone={row.Error ? 'danger' : 'success'}>{row.Outcome}</Badge></td>
                  <td className="pr-4">{row.LatencyMs} ms</td>
                  <td>{row.Error || '—'}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
    </SectionCard>
  )
}

export default function PosterizarrPage() {
  const { toast } = useFeedback()
  const [live, setLive] = useState<PosterizarrConfigView>()
  const [form, setForm] = useState<{ base: PosterizarrConfigView, draft: Draft }>()
  const [logs, setLogs] = useState<PosterizarrLogEntry[]>([])
  const [pollError, setPollError] = useState('')
  const [actionError, setActionError] = useState('')
  const [busy, setBusy] = useState<'test' | 'save'>()
  const [feedback, setFeedback] = useState('')

  const busyRef = useRef(busy)
  busyRef.current = busy
  const saveSeqRef = useRef(0)

  const readState = useCallback(async () => {
    const seq = saveSeqRef.current
    try {
      const [view, rows] = await Promise.all([client.getConfig(), client.getLogs()])
      if (seq !== saveSeqRef.current || busyRef.current === 'save') return
      setLogs(rows)
      setPollError('')
      setLive(view)
    } catch (error) {
      if (seq !== saveSeqRef.current || busyRef.current === 'save') return
      const message = error instanceof Error && error.message ? error.message : '请求失败，请检查配置。'
      setPollError(message)
    }
  }, [])

  const poller = useMemo(() => createSingleFlightPoller(readState, 5000), [readState])

  useEffect(() => {
    poller.start()
    return () => {
      poller.stop()
      saveSeqRef.current += 1
    }
  }, [poller])

  const shouldPoll = !live || live.Enabled || live.WsStatus === 'connecting'
  useEffect(() => {
    poller.setPolling(shouldPoll)
  }, [poller, shouldPoll])

  if (!live) {
    return pollError ? (
      <AlertBanner tone="error">{`配置加载失败（${pollError}），正在重试…`}</AlertBanner>
    ) : (
      <LoadingState />
    )
  }

  const base = form?.base ?? live
  const draft = form?.draft ?? draftOf(live)
  const changed = originOf(draft.ServerUrl) !== originOf(base.ServerUrl)
  const stale = isConfigStale(base, live)
  const invalid = originOf(draft.ServerUrl) === null || (draft.Enabled && !draft.ServerUrl.trim())
  const clearing = base.HasApiKey && !draft.ApiKey.trim() && (draft.ClearApiKey || changed)

  function edit(fields: Partial<Draft>) {
    setFeedback('')
    setActionError('')
    setForm({ base, draft: editDraft(draft, fields) })
  }

  async function submit(action: 'test' | 'save') {
    if (busy || stale || invalid) return
    busyRef.current = action
    setBusy(action)
    setFeedback('')
    setActionError('')
    if (action === 'save') saveSeqRef.current += 1
    try {
      if (action === 'test') {
        const result = await client.testConnection(testPayload(base, draft))
        if (result.Ok) {
          const msg = '连接成功，耗时 ' + result.LatencyMs + ' ms'
          setFeedback(msg)
          toast.success(msg)
        } else {
          const msg = result.Error || '连接失败'
          setActionError(msg)
          setFeedback(msg)
          toast.error(msg)
        }
        poller.refresh()
      } else {
        const next = await client.updateConfig(updatePayload(base, draft))
        saveSeqRef.current += 1
        busyRef.current = undefined
        setLive(next)
        setForm(undefined)
        setPollError('')
        setFeedback('配置已保存')
        toast.success('配置已保存')
        poller.refresh()
      }
    } catch (error) {
      const message =
        error instanceof ApiError && error.status === 409
          ? '配置已被其他管理员修改，请重新加载配置。'
          : error instanceof Error && error.message
            ? error.message
            : '请求失败，请检查配置。'
      setActionError(message)
      setFeedback(message)
      toast.error(message)
    } finally {
      busyRef.current = undefined
      setBusy(undefined)
    }
  }

  return (
    <div>
      <PageHeader title="Posterizarr" />
      <div className="space-y-4">
        {pollError && <AlertBanner tone="error">{`状态刷新失败：${pollError}`}</AlertBanner>}
        {actionError && <AlertBanner tone="error">{actionError}</AlertBanner>}
        {stale && <AlertBanner tone="error">配置已被其他管理员修改，请放弃草稿后重新填写。</AlertBanner>}
        <form onSubmit={event => { event.preventDefault(); void submit('save') }}>
          <fieldset disabled={!!busy}>
            <SectionCard title="海报与背景图" icon={<ImagePlus className="h-4 w-4" />}
              action={<Switch aria-label="启用 Posterizarr" checked={draft.Enabled} onCheckedChange={Enabled => edit({ Enabled })} />}
              bodyClassName="space-y-5">
              <p className="text-sm text-ink-muted">在「媒体库 → 图片 → 图像获取器」中勾选 Posterizarr，拖动调整获取顺序。每种媒体类型需单独启用。</p>
              <div className="grid items-start gap-5 md:grid-cols-2">
                <div className="space-y-4">
                  <Field label="服务器地址" hint={invalid ? '请输入有效的 HTTP 或 HTTPS 地址，地址中不能含密钥或查询参数。' : undefined}>
                    <Input type="url" aria-label="服务器地址" autoComplete="off" placeholder="https://poster.example"
                      required={draft.Enabled} value={draft.ServerUrl} onChange={e => edit({ ServerUrl: e.target.value })} />
                  </Field>
                  <Field label="API 密钥" hint={clearing ? '保存后将清空原密钥。' : base.HasApiKey ? '已有密钥，同源地址留空可沿用。' : '尚未配置密钥。'}>
                    <div className="flex gap-2">
                      <Input type="password" aria-label="API 密钥" autoComplete="new-password"
                        value={draft.ApiKey} onChange={e => edit({ ApiKey: e.target.value, ClearApiKey: false })} />
                      <Button type="button" variant="secondary" onClick={() => edit({ ClearApiKey: !draft.ClearApiKey })}>
                        {draft.ClearApiKey ? '撤销' : '清空'}
                      </Button>
                    </div>
                  </Field>
                  <Field label="超时（毫秒）">
                    <NumericInput aria-label="超时" min={1000} max={30000} value={draft.TimeoutMs} onValueChange={TimeoutMs => edit({ TimeoutMs })} />
                  </Field>
                </div>
                <div className="space-y-4">
                  <SwitchRow label="自动请求生成" hint="缺少主图时通知 Posterizarr。强制刷新图片时也会检查背景图。"
                    checked={draft.AutoDispatch} onCheckedChange={AutoDispatch => edit({ AutoDispatch })} />
                  <SwitchRow label="单集标题卡派单" hint="同时为单集派发制图任务（仅在 Posterizarr 开启 TitleCards 时建议开启）"
                    disabled={!draft.AutoDispatch}
                    checked={draft.DispatchEpisodes} onCheckedChange={DispatchEpisodes => edit({ DispatchEpisodes })} />
                  <SwitchRow label="实时同步" hint="通过 WebSocket 接收图片更新，跳过已锁定条目。"
                    checked={draft.EnableWsSync} onCheckedChange={EnableWsSync => edit({ EnableWsSync })} />
                  <div className="flex items-center gap-2 text-xs text-ink-muted" aria-live="polite">
                    当前连接
                    <Badge tone={live.WsStatus === 'connected' ? 'success' : live.LastError ? 'warning' : 'neutral'}>{statusText[live.WsStatus]}</Badge>
                    {live.LastError}
                  </div>
                </div>
              </div>
              <div className="flex flex-wrap items-center justify-end gap-3 border-t border-line pt-4">
                <span role="status" className="mr-auto text-xs text-ink-muted">{feedback}</span>
                {form && <Button type="button" variant="ghost" onClick={() => { setForm(undefined); setFeedback(''); setActionError('') }}>放弃草稿</Button>}
                <Button type="button" disabled={stale || invalid || !draft.ServerUrl.trim()} onClick={() => void submit('test')}>
                  {busy === 'test' ? '测试中…' : '测试连接'}
                </Button>
                <Button type="submit" variant="primary" disabled={!form || stale || invalid}>{busy === 'save' ? '保存中…' : '保存更改'}</Button>
              </div>
            </SectionCard>
          </fieldset>
        </form>
        <HistoryTable logs={logs} />
      </div>
    </div>
  )
}
