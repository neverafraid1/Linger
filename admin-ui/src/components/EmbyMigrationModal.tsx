import { FormEvent, useEffect, useMemo, useState } from 'react'
import { Download, X } from 'lucide-react'
import {
  api,
  EmbyMigrationLibrary,
  EmbyMigrationPreview,
  EmbyImportJob,
} from '../api'

type ImportMode = 'libraries' | 'users'

function SourceLibraryImage({ library }: {
  library: EmbyMigrationLibrary
}) {
  return library.PrimaryImageDataUrl ? (
    <img src={library.PrimaryImageDataUrl} alt="" style={{ width: 44, height: 44, borderRadius: 5, objectFit: 'cover', flexShrink: 0 }} />
  ) : (
    <div aria-hidden="true" style={{ width: 44, height: 44, borderRadius: 5, background: 'var(--bg3)', flexShrink: 0 }} />
  )
}

export default function EmbyMigrationModal({ mode, onClose, onCompleted }: {
  mode: ImportMode
  onClose: () => void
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
  useEffect(() => {
    if (!job || !['Queued', 'Running'].includes(job.State)) return
    let disposed = false
    const refresh = async () => {
      try {
        const jobs = await api.getEmbyImportJobs()
        const current = jobs.find(candidate => candidate.Id === job.Id)
        if (!disposed && current) {
          setJob(current)
          if (current.State === 'Completed' || current.State === 'Failed') onCompleted()
        }
      } catch { /* Retain the last known state and retry on the next poll. */ }
    }
    void refresh()
    const timer = window.setInterval(() => void refresh(), 1000)
    return () => { disposed = true; window.clearInterval(timer) }
  }, [job?.Id, job?.State, onCompleted])

  useEffect(() => {
    let disposed = false
    const loadJobs = async () => {
      try {
        const result = await api.getEmbyImportJobs()
        if (!disposed) setJobs(result)
      } catch { /* The connection form remains usable if history is unavailable. */ }
    }
    void loadJobs()
    const timer = window.setInterval(() => void loadJobs(), 1000)
    return () => { disposed = true; window.clearInterval(timer) }
  }, [])

  const selectableLibraries = useMemo(
    () => preview?.Libraries.filter(library => library.Supported) || [],
    [preview],
  )
  const selectedLibraries = useMemo(() => {
    if (!preview || mode !== 'libraries') return []
    return preview.Libraries.filter(library => (
      library.Supported && (importAll || selected.has(library.Id))
    ))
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
      const ids = mode === 'libraries'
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
    const selectedCount = mode === 'libraries'
      ? selectedLibraries.length
      : (importAll ? preview.Users.length : preview.Users.filter(user => selected.has(user.Id)).length)
    if (selectedCount === 0) {
      setError(mode === 'libraries' ? '请至少选择一个媒体库' : '请至少选择一个用户')
      return
    }
    if (mode === 'libraries' && visibleLocations.some(path => !targetPaths[path]?.trim())) {
      setError('请填写每个源路径在 Linger 容器中的目标路径')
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
        PathMappings: mode === 'libraries'
          ? visibleLocations.map(path => ({ From: path, To: targetPaths[path].trim() }))
          : [],
      })
      setJob({
        Id: accepted.Id, Scope: mode === 'libraries' ? 'Libraries' : 'Users', SourceUrl: serverUrl.trim(),
        State: accepted.State, Phase: 'queued', CurrentName: null, CurrentType: null,
        Processed: 0, Total: 0, Imported: 0, Skipped: 0, Failed: 0,
        Message: '导入任务已加入后台队列', Error: null, CreatedAt: new Date().toISOString(),
      })
      onCompleted()
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : '导入失败')
    } finally {
      setImporting(false)
    }
  }

  function close() {
    onClose()
  }

  const candidates = mode === 'libraries' ? preview?.Libraries || [] : preview?.Users || []
  const progressPercent = job && job.Total > 0
    ? Math.min(100, Math.round(job.Processed / job.Total * 100))
    : 0

  return (
    <div className="modal-overlay" onClick={importing ? undefined : close}>
      <div className="modal" style={{ width: 720, maxWidth: '95vw', maxHeight: '90vh', overflow: 'auto' }} onClick={event => event.stopPropagation()}>
        <div className="flex justify-between items-center" style={{ marginBottom: 18 }}>
          <div>
            <h3 style={{ margin: 0 }}>从 Emby 导入{mode === 'libraries' ? '媒体库' : '用户'}</h3>
            <div className="text-muted text-sm" style={{ marginTop: 5 }}>连接信息仅用于本次导入，不会保存。</div>
          </div>
          <button type="button" className="icon-btn" title="关闭" aria-label="关闭" onClick={close}><X size={20} /></button>
        </div>

        <form onSubmit={handlePreview}>
          <div className="form-grid-2">
            <div className="form-group">
              <label>Emby 地址</label>
              <input
                value={serverUrl}
                onChange={event => setServerUrl(event.target.value)}
                placeholder="http://192.168.1.10:8096"
                disabled={importing}
                required
              />
            </div>
            <div className="form-group">
              <label>Emby API Key</label>
              <input
                type="password"
                value={apiKey}
                onChange={event => setApiKey(event.target.value)}
                autoComplete="off"
                disabled={importing}
                required
              />
            </div>
          </div>
          <button type="submit" className="btn-ghost" disabled={connecting || importing || !serverUrl.trim() || !apiKey.trim()}>
            {connecting ? '连接中...' : preview ? '重新读取' : '连接并读取'}
          </button>
        </form>

        {error && <div className="alert alert-error" style={{ marginTop: 14 }}>{error}</div>}

        {preview && !job && (
          <div style={{ marginTop: 20 }}>
            <div className="flex justify-between items-center" style={{ marginBottom: 10 }}>
              <div>
                <strong>{preview.ServerName}</strong>
                {preview.ServerVersion && <span className="text-muted text-sm"> · {preview.ServerVersion}</span>}
              </div>
              <label className="flex items-center gap-2" style={{ cursor: 'pointer', fontSize: 13 }}>
                <input
                  type="checkbox"
                  className="selection-checkbox"
                  checked={importAll}
                  onChange={event => {
                    setImportAll(event.target.checked)
                    if (event.target.checked) {
                      setSelected(new Set(mode === 'libraries'
                        ? selectableLibraries.map(item => item.Id)
                        : preview.Users.map(item => item.Id)))
                    }
                  }}
                />
                导入全部
              </label>
            </div>

            <div style={{ border: '1px solid var(--border)', borderRadius: 'var(--radius)', maxHeight: 260, overflow: 'auto' }}>
              {candidates.length === 0 ? (
                <div className="text-muted text-sm" style={{ padding: 16 }}>源服务器没有可导入的项目</div>
              ) : candidates.map(item => {
                const library = mode === 'libraries' ? item as EmbyMigrationLibrary : null
                const disabled = Boolean(library && !library.Supported)
                const checked = !disabled && (importAll || selected.has(item.Id))
                return (
                  <label key={item.Id} style={{ display: 'flex', alignItems: 'center', gap: 10, padding: '11px 13px', borderBottom: '1px solid var(--border)', cursor: disabled ? 'not-allowed' : 'pointer', opacity: disabled ? 0.55 : 1 }}>
                    <input className="selection-checkbox" type="checkbox" checked={checked} disabled={disabled || importing} onChange={() => toggleItem(item.Id)} />
                    {library && <SourceLibraryImage library={library} />}
                    <div style={{ minWidth: 0, flex: 1 }}>
                      <div style={{ fontWeight: 500 }}>{item.Name}</div>
                      {library ? (
                        <div className="text-muted text-sm" style={{ marginTop: 3 }}>
                          {library.CollectionType} · {library.CollectionType === 'boxsets'
                            ? '导入合集及成员关系'
                            : (library.Locations.join('，') || '未配置路径')}
                          {!library.Supported && ' · Linger 暂不支持此类型'}
                        </div>
                      ) : (
                        <div className="text-muted text-sm" style={{ marginTop: 3 }}>
                          {'Policy' in item && item.Policy?.IsAdministrator ? '管理员' : '普通用户'}
                        </div>
                      )}
                    </div>
                  </label>
                )
              })}
            </div>

            {mode === 'libraries' && visibleLocations.length > 0 && (
              <div style={{ marginTop: 18 }}>
                <div style={{ fontWeight: 600, marginBottom: 5 }}>路径映射</div>
                <div className="text-muted text-sm" style={{ marginBottom: 10 }}>填写源媒体路径在 Linger 容器内对应的实际路径；两边挂载一致时保持原值。</div>
                {visibleLocations.map(path => (
                  <div key={path} className="form-grid-2" style={{ alignItems: 'center', marginBottom: 8 }}>
                    <div style={{ fontFamily: 'monospace', fontSize: 12, overflowWrap: 'anywhere' }}>{path}</div>
                    <input
                      value={targetPaths[path] || ''}
                      onChange={event => setTargetPaths(current => ({ ...current, [path]: event.target.value }))}
                      placeholder="/media/..."
                    />
                  </div>
                ))}
              </div>
            )}

            <div className="alert" style={{ marginTop: 16 }}>
              {mode === 'libraries'
                ? '导入会在后台依次扫描并复制可支持的媒体库设置、元数据、媒体流、章节、人物和图片；关闭页面不会中断任务，可随时重新打开此窗口查看进度。'
                : '建议先导入媒体库，以便转换用户的媒体库权限。Emby 不允许导出密码哈希；新用户默认禁用，请设置新密码后再启用。'}
            </div>
          </div>
        )}

        {job && (
          <div style={{ marginTop: 20 }}>
            <div className="flex justify-between items-center text-sm" style={{ marginBottom: 7 }}>
              <span>{job.Message}</span>
              <span className="text-muted">{job.Processed} / {job.Total}</span>
            </div>
            <div style={{ height: 8, borderRadius: 99, background: 'var(--bg3)', overflow: 'hidden' }}>
              <div style={{ width: `${progressPercent}%`, height: '100%', background: job.Error ? 'var(--danger)' : 'var(--accent)', transition: 'width .2s' }} />
            </div>
            {job.CurrentName && (
              <div className="text-muted text-sm" style={{ marginTop: 9 }}>
                当前：{job.CurrentName}{job.CurrentType ? `（${job.CurrentType}）` : ''}
              </div>
            )}
            <div className="flex gap-3 text-sm" style={{ marginTop: 10, flexWrap: 'wrap' }}>
              <span>成功 {job.Imported}</span>
              <span>跳过 {job.Skipped}</span>
              <span>失败 {job.Failed}</span>
            </div>
            {job.Error && (
              <div className="alert alert-error" style={{ marginTop: 12 }}>
                <div style={{ fontWeight: 600, marginBottom: 6 }}>失败详情</div>
                <div style={{ overflowWrap: 'anywhere' }}>{job.Error}</div>
              </div>
            )}
          </div>
        )}

        {!preview && jobs.length > 0 && (
          <div style={{ marginTop: 20 }}>
            <div style={{ fontWeight: 600, marginBottom: 8 }}>后台导入任务</div>
            <div style={{ border: '1px solid var(--border)', borderRadius: 'var(--radius)', maxHeight: 250, overflow: 'auto' }}>
              {jobs.map(item => {
                const percent = item.Total > 0 ? Math.min(100, Math.round(item.Processed / item.Total * 100)) : 0
                const running = item.State === 'Queued' || item.State === 'Running'
                const label = item.Scope === 'Users' ? '用户' : item.Scope === 'Libraries' ? '媒体库' : '媒体库和用户'
                return (
                  <button key={item.Id} type="button" onClick={() => setJob(item)} style={{ display: 'block', width: '100%', textAlign: 'left', padding: '11px 13px', border: 0, borderBottom: '1px solid var(--border)', background: 'transparent', color: 'inherit', cursor: 'pointer' }}>
                    <div className="flex justify-between gap-2 text-sm">
                      <span style={{ fontWeight: 500 }}>Emby 导入 · {label}</span>
                      <span className={item.State === 'Failed' ? 'text-danger' : 'text-muted'}>{item.State === 'Queued' ? '等待中' : item.State === 'Running' ? '进行中' : item.State === 'Completed' ? '已完成' : '失败'}</span>
                    </div>
                    <div className="text-muted text-sm" style={{ marginTop: 4, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>{item.Message}</div>
                    {running && <div style={{ height: 4, borderRadius: 99, background: 'var(--bg3)', overflow: 'hidden', marginTop: 8 }}><div style={{ width: `${percent}%`, height: '100%', background: 'var(--accent)' }} /></div>}
                    <div className="text-muted text-sm" style={{ marginTop: 5 }}>{item.Processed} / {item.Total} · 成功 {item.Imported} · 跳过 {item.Skipped} · 失败 {item.Failed}</div>
                  </button>
                )
              })}
            </div>
          </div>
        )}

        <div className="modal-actions" style={{ marginTop: 22 }}>
          <button type="button" className="btn-ghost" onClick={close}>关闭</button>
          {preview && !job && (
            <button type="button" className="btn-primary" disabled={importing || connecting} onClick={() => void handleImport()} style={{ display: 'inline-flex', alignItems: 'center', gap: 7 }}>
              <Download size={16} /> {importing ? '正在导入...' : '开始导入'}
            </button>
          )}
        </div>
      </div>
    </div>
  )
}
