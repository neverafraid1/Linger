import { type FormEvent, useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { Download } from 'lucide-react'
import {
  api,
  type EmbyImportJob,
  type EmbyMigrationLibrary,
  type EmbyMigrationPreview,
  isAdminEventsConnected,
  subscribeAdminEvents,
} from '../api'
import { Button } from './ui/button'
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from './ui/dialog'
import { Field, Input } from './ui/input'
import { AlertBanner, Badge } from './ui/primitives'
import { cn } from '../lib/utils'

type ImportMode = 'libraries' | 'users'

function SourceLibraryImage({ library }: { library: EmbyMigrationLibrary }) {
  return library.PrimaryImageDataUrl ? (
    <img src={library.PrimaryImageDataUrl} alt="" className="h-10 w-10 shrink-0 rounded-md object-cover" />
  ) : (
    <div aria-hidden="true" className="h-10 w-10 shrink-0 rounded-md bg-subtle" />
  )
}

export default function EmbyMigrationModal({
  mode,
  onClose,
  onStarted,
  onCompleted,
}: {
  mode: ImportMode
  onClose: () => void
  onStarted?: () => void
  onCompleted: () => void
}) {
  const [serverUrl, setServerUrl] = useState('')
  const [apiKey, setApiKey] = useState('')
  const [preview, setPreview] = useState<EmbyMigrationPreview | null>(null)
  const [selected, setSelected] = useState<Set<string>>(new Set())
  const [importAll, setImportAll] = useState(true)
  const [targetPaths, setTargetPaths] = useState<Record<string, string>>({})
  const [connecting, setConnecting] = useState(false)
  const [importing, setImporting] = useState(false)
  const [job, setJob] = useState<EmbyImportJob | null>(null)
  const [jobs, setJobs] = useState<EmbyImportJob[]>([])
  const [error, setError] = useState('')
  const trackedJobIdRef = useRef<string | null>(null)
  const knownJobIdsRef = useRef<Set<string>>(new Set())
  const completedNotifiedIdsRef = useRef<Set<string>>(new Set())
  const onStartedRef = useRef(onStarted)
  const onCompletedRef = useRef(onCompleted)
  trackedJobIdRef.current = job?.Id ?? null
  onStartedRef.current = onStarted
  onCompletedRef.current = onCompleted

  const notifyCompletedOnce = useCallback((jobId: string) => {
    if (completedNotifiedIdsRef.current.has(jobId)) return
    completedNotifiedIdsRef.current.add(jobId)
    onCompletedRef.current()
  }, [])

  const syncJobs = useCallback(async (surfaceError = false) => {
    try {
      const result = await api.getEmbyImportJobs()
      knownJobIdsRef.current = new Set(result.map(entry => entry.Id))
      setJobs(result)
      const trackedId = trackedJobIdRef.current
      if (trackedId) {
        const current = result.find(candidate => candidate.Id === trackedId)
        if (current) {
          setJob(current)
          if (current.State === 'Completed' || current.State === 'Failed') {
            notifyCompletedOnce(current.Id)
          }
        }
      }
    } catch (reason) {
      if (surfaceError) {
        setError(reason instanceof Error ? reason.message : '无法读取导入任务状态')
      }
    }
  }, [notifyCompletedOnce])

  useEffect(() => {
    void syncJobs(true)
  }, [syncJobs])

  useEffect(() => {
    return subscribeAdminEvents(event => {
      if (event.MessageType !== 'EmbyMigrationProgress' || !event.Data) return
      const data = event.Data
      const jobId = typeof data.JobId === 'string' ? data.JobId : ''
      if (!jobId) return
      const nextState = typeof data.State === 'string' ? (data.State as EmbyImportJob['State']) : undefined
      const done = data.Done === true
      const applyPatch = (entry: EmbyImportJob): EmbyImportJob => ({
        ...entry,
        State: nextState ?? entry.State,
        Phase: typeof data.Phase === 'string' ? data.Phase : entry.Phase,
        CurrentName: typeof data.CurrentName === 'string' ? data.CurrentName : data.CurrentName === null ? null : entry.CurrentName,
        CurrentType: typeof data.CurrentType === 'string' ? data.CurrentType : data.CurrentType === null ? null : entry.CurrentType,
        Processed: typeof data.Processed === 'number' ? data.Processed : entry.Processed,
        Total: typeof data.Total === 'number' ? data.Total : entry.Total,
        Imported: typeof data.Imported === 'number' ? data.Imported : entry.Imported,
        Skipped: typeof data.Skipped === 'number' ? data.Skipped : entry.Skipped,
        Failed: typeof data.Failed === 'number' ? data.Failed : entry.Failed,
        Message: typeof data.Message === 'string' ? data.Message : entry.Message,
        Error: typeof data.Error === 'string' ? data.Error : data.Error === null ? null : entry.Error,
      })

      const isKnown = knownJobIdsRef.current.has(jobId)
      if (isKnown) {
        setJobs(current => current.map(entry => (entry.Id === jobId ? applyPatch(entry) : entry)))
      }
      if (trackedJobIdRef.current === jobId) {
        setJob(current => (current && current.Id === jobId ? applyPatch(current) : current))
      }
      if (done || !isKnown) void syncJobs(false)
      if (done && trackedJobIdRef.current === jobId) notifyCompletedOnce(jobId)
    })
  }, [notifyCompletedOnce, syncJobs])

  const hasActiveJob = Boolean(
    (job && (job.State === 'Queued' || job.State === 'Running')) ||
      jobs.some(entry => entry.State === 'Queued' || entry.State === 'Running'),
  )

  useEffect(() => {
    if (!hasActiveJob) return
    const timer = window.setInterval(() => {
      if (!isAdminEventsConnected()) void syncJobs(false)
    }, 5000)
    return () => window.clearInterval(timer)
  }, [hasActiveJob, syncJobs])

  const selectableLibraries = useMemo(
    () => preview?.Libraries.filter(library => library.Supported) || [],
    [preview],
  )
  const selectedLibraries = useMemo(() => {
    if (!preview || mode !== 'libraries') return []
    return preview.Libraries.filter(library => library.Supported && (importAll || selected.has(library.Id)))
  }, [importAll, mode, preview, selected])
  const visibleLocations = useMemo(
    () => Array.from(new Set(selectedLibraries.flatMap(library => library.Locations))),
    [selectedLibraries],
  )

  async function handlePreview(event: FormEvent) {
    event.preventDefault()
    setConnecting(true)
    setError('')
    setPreview(null)
    try {
      const result = await api.previewEmbyMigration(serverUrl.trim(), apiKey.trim())
      setPreview(result)
      const ids =
        mode === 'libraries'
          ? result.Libraries.filter(item => item.Supported).map(item => item.Id)
          : result.Users.map(item => item.Id)
      setSelected(new Set(ids))
      const paths: Record<string, string> = {}
      result.Libraries.forEach(library => library.Locations.forEach(path => { paths[path] = path }))
      setTargetPaths(paths)
      setJob(null)
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : '无法连接源 Emby')
    } finally {
      setConnecting(false)
    }
  }

  function toggleItem(id: string) {
    setSelected(current => {
      const next = new Set(current)
      if (next.has(id)) next.delete(id)
      else next.add(id)
      return next
    })
    setImportAll(false)
  }

  async function handleImport() {
    if (!preview) return
    const selectedCount =
      mode === 'libraries'
        ? selectedLibraries.length
        : importAll
          ? preview.Users.length
          : preview.Users.filter(user => selected.has(user.Id)).length
    if (selectedCount === 0) {
      setError(mode === 'libraries' ? '请至少选择一个媒体库' : '请至少选择一个用户')
      return
    }
    if (mode === 'libraries' && visibleLocations.some(path => !targetPaths[path]?.trim())) {
      setError('请填写目标路径')
      return
    }

    setImporting(true)
    setError('')
    try {
      const accepted = await api.importEmbyMigration({
        ServerUrl: serverUrl.trim(),
        ApiKey: apiKey.trim(),
        LibraryIds: mode === 'libraries' && !importAll ? Array.from(selected) : [],
        UserIds: mode === 'users' && !importAll ? Array.from(selected) : [],
        ImportAllLibraries: mode === 'libraries' && importAll,
        ImportAllUsers: mode === 'users' && importAll,
        PathMappings:
          mode === 'libraries'
            ? visibleLocations.map(path => ({ From: path, To: targetPaths[path].trim() }))
            : [],
      })
      const acceptedJob: EmbyImportJob = {
        Id: accepted.Id,
        Scope: mode === 'libraries' ? 'Libraries' : 'Users',
        SourceUrl: serverUrl.trim(),
        State: accepted.State,
        Phase: 'queued',
        CurrentName: null,
        CurrentType: null,
        Processed: 0,
        Total: 0,
        Imported: 0,
        Skipped: 0,
        Failed: 0,
        Message: '已加入后台队列',
        Error: null,
        CreatedAt: new Date().toISOString(),
      }
      knownJobIdsRef.current.add(accepted.Id)
      setJob(acceptedJob)
      setJobs(current => [acceptedJob, ...current.filter(entry => entry.Id !== accepted.Id)])
      onStartedRef.current?.()
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : '导入失败')
    } finally {
      setImporting(false)
    }
  }

  const candidates = mode === 'libraries' ? preview?.Libraries || [] : preview?.Users || []
  const progressPercent = job && job.Total > 0 ? Math.min(100, Math.round((job.Processed / job.Total) * 100)) : 0

  return (
    <Dialog open onOpenChange={open => { if (!open && !importing) onClose() }}>
      <DialogContent className="w-[min(700px,calc(100vw-32px))] h-[min(680px,88vh)] p-0 flex flex-col overflow-hidden">
        <div className="px-6 pt-5 pb-4 border-b border-line shrink-0">
          <DialogHeader className="mb-0">
            <DialogTitle>从 Emby 导入{mode === 'libraries' ? '媒体库' : '用户'}</DialogTitle>
          </DialogHeader>
        </div>

        <div className="flex-1 min-h-0 overflow-y-auto px-6 py-5">
        <form onSubmit={handlePreview} className="space-y-3">
          <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
            <Field label="Emby 地址">
              <Input
                value={serverUrl}
                onChange={event => setServerUrl(event.target.value)}
                placeholder="http://192.168.1.10:8096"
                disabled={importing}
                required
              />
            </Field>
            <Field label="Emby API Key">
              <Input
                type="password"
                value={apiKey}
                onChange={event => setApiKey(event.target.value)}
                autoComplete="off"
                disabled={importing}
                required
              />
            </Field>
          </div>
          <Button type="submit" variant="secondary" disabled={connecting || importing || !serverUrl.trim() || !apiKey.trim()}>
            {connecting ? '连接中...' : preview ? '重新读取' : '连接并读取'}
          </Button>
        </form>

        {error && <AlertBanner tone="error" className="mt-4 mb-0">{error}</AlertBanner>}

        {preview && !job && (
          <div className="mt-5 space-y-4">
            <div className="flex items-center justify-between gap-2">
              <div className="text-sm font-semibold text-ink">
                {preview.ServerName}
                {preview.ServerVersion && (
                  <span className="ml-2 font-mono text-xs font-normal text-ink-faint">{preview.ServerVersion}</span>
                )}
              </div>
              <label className="inline-flex items-center gap-2 text-xs text-ink-muted cursor-pointer">
                <input
                  type="checkbox"
                  className="h-4 w-4 accent-sky-500"
                  checked={importAll}
                  onChange={event => {
                    const checked = event.target.checked
                    setImportAll(checked)
                    setSelected(
                      checked
                        ? new Set(
                            mode === 'libraries'
                              ? selectableLibraries.map(item => item.Id)
                              : preview.Users.map(item => item.Id),
                          )
                        : new Set(),
                    )
                  }}
                />
                全选
              </label>
            </div>

            <div className="max-h-64 overflow-y-auto rounded-xl border border-line bg-canvas/40 divide-y divide-line">
              {candidates.length === 0 ? (
                <div className="p-5 text-center text-xs text-ink-faint">没有可导入项</div>
              ) : (
                candidates.map(item => {
                  const library = mode === 'libraries' ? (item as EmbyMigrationLibrary) : null
                  const disabled = Boolean(library && !library.Supported)
                  const checked = !disabled && (importAll || selected.has(item.Id))
                  return (
                    <label
                      key={item.Id}
                      className={cn(
                        'flex items-center gap-3 px-3.5 py-2.5 text-sm',
                        disabled ? 'opacity-45 cursor-not-allowed' : 'cursor-pointer hover:bg-subtle',
                      )}
                    >
                      <input
                        type="checkbox"
                        className="h-4 w-4 accent-sky-500"
                        checked={checked}
                        disabled={disabled || importing}
                        onChange={() => toggleItem(item.Id)}
                      />
                      {library && <SourceLibraryImage library={library} />}
                      <div className="min-w-0 flex-1">
                        <div className="font-medium text-ink truncate">{item.Name}</div>
                        <div className="text-xs text-ink-muted truncate">
                          {library
                            ? `${library.CollectionType} · ${library.Locations.join(', ') || '-'}${!library.Supported ? ' · 暂不支持' : ''}`
                            : 'Policy' in item && item.Policy?.IsAdministrator
                              ? '管理员'
                              : '普通用户'}
                        </div>
                      </div>
                    </label>
                  )
                })
              )}
            </div>

            {mode === 'libraries' && visibleLocations.length > 0 && (
              <div className="space-y-2">
                <div className="text-xs font-semibold text-ink-muted">路径映射（源路径 → Linlang 容器路径）</div>
                {visibleLocations.map(path => (
                  <div key={path} className="grid grid-cols-1 sm:grid-cols-2 gap-2 items-center">
                    <div className="font-mono text-xs text-ink-muted break-all">{path}</div>
                    <Input
                      value={targetPaths[path] || ''}
                      onChange={event => setTargetPaths(current => ({ ...current, [path]: event.target.value }))}
                      placeholder="/media/..."
                      className="font-mono text-xs"
                    />
                  </div>
                ))}
              </div>
            )}

            {mode === 'users' && (
              <AlertBanner tone="info" className="mb-0">
                密码无法迁移，导入后的新用户默认禁用，请重设密码后再启用。
              </AlertBanner>
            )}
          </div>
        )}

        {job && (
          <div className="mt-5 space-y-3 rounded-xl border border-line bg-canvas/40 p-4">
            <div className="flex items-center justify-between gap-2 text-xs">
              <span className="font-medium text-ink">{job.Message}</span>
              <span className="text-ink-muted tabular-nums">{job.Processed} / {job.Total}</span>
            </div>
            <div className="h-1.5 overflow-hidden rounded-full bg-subtle">
              <div
                className={cn('h-full rounded-full transition-all', job.Error ? 'bg-danger' : 'bg-accent')}
                style={{ width: `${progressPercent}%` }}
              />
            </div>
            {job.CurrentName && (
              <div className="text-xs text-ink-muted truncate">
                当前：{job.CurrentName}{job.CurrentType ? ` (${job.CurrentType})` : ''}
              </div>
            )}
            <div className="flex flex-wrap gap-3 text-xs text-ink-muted tabular-nums">
              <span>成功 {job.Imported}</span>
              <span>跳过 {job.Skipped}</span>
              {job.Failed > 0 && <span className="text-danger">失败 {job.Failed}</span>}
            </div>
            {job.Error && <AlertBanner tone="error" className="mb-0">{job.Error}</AlertBanner>}
          </div>
        )}

        {!preview && jobs.length > 0 && (
          <div className="mt-5 space-y-2">
            <div className="text-xs font-semibold text-ink-muted">近期导入任务</div>
            <div className="max-h-56 overflow-y-auto rounded-xl border border-line bg-canvas/40 divide-y divide-line">
              {jobs.map(item => (
                <button
                  key={item.Id}
                  type="button"
                  onClick={() => setJob(item)}
                  className="block w-full px-3.5 py-2.5 text-left transition-colors hover:bg-subtle"
                >
                  <div className="flex items-center justify-between gap-2 text-xs">
                    <span className="font-medium text-ink truncate">{item.Message || item.Scope}</span>
                    <Badge tone={item.State === 'Failed' ? 'danger' : item.State === 'Completed' ? 'success' : 'accent'}>
                      {item.State === 'Queued' ? '等待中' : item.State === 'Running' ? '进行中' : item.State === 'Completed' ? '已完成' : '失败'}
                    </Badge>
                  </div>
                  <div className="mt-1 text-[11.5px] text-ink-faint tabular-nums">
                    {item.Processed} / {item.Total} · 成功 {item.Imported} · 跳过 {item.Skipped} · 失败 {item.Failed}
                  </div>
                </button>
              ))}
            </div>
          </div>
        )}

        </div>

        <DialogFooter className="mt-0 border-t border-line bg-surface px-6 py-3.5 shrink-0">
          <Button variant="ghost" onClick={onClose}>关闭</Button>
          {preview && !job && (
            <Button variant="primary" disabled={importing || connecting} onClick={() => void handleImport()}>
              <Download className="h-4 w-4" />
              {importing ? '提交中...' : '开始导入'}
            </Button>
          )}
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
