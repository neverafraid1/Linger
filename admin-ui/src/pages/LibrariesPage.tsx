import { useEffect, useState, FormEvent } from 'react'
import { FolderCog, FolderOpen, Pencil, Plus, RefreshCw, Save, Trash2, X } from 'lucide-react'
import { api, imageUrl } from '../api'
import type { EmbyImportJob, MediaPathInfo } from '../api'
import {
  LibraryOptions, DEFAULT_LIBRARY_OPTIONS, DEFAULT_TYPE_OPTIONS,
  COLLECTION_TYPES,
} from '../types/library'
import LibraryOptionsEditor from '../components/LibraryOptionsEditor'
import EmbyMigrationModal from '../components/EmbyMigrationModal'
import SafeImage from '../components/SafeImage'

interface Library {
  Id: string
  Name: string
  CollectionType: string
  Locations: string[]
  ItemId?: string
  PrimaryImageItemId?: string | null
  PrimaryImageTag?: string | null
  LibraryOptions?: LibraryOptions
}

interface DirectoryItem {
  Name: string
  Path: string
  Type: 'Directory' | 'File'
}

function importStateLabel(state: EmbyImportJob['State']) {
  switch (state) {
    case 'Queued': return '等待中'
    case 'Running': return '导入中'
    case 'Completed': return '已完成'
    case 'Failed': return '失败'
  }
}

function ImportJobsPanel({ jobs, onDismiss }: {
  jobs: EmbyImportJob[]
  onDismiss: (job: EmbyImportJob) => void
}) {
  const libraryJobs = jobs.filter(job => job.Scope !== 'Users').slice(0, 10)
  if (libraryJobs.length === 0) return null

  return (
    <section className="card" style={{ marginBottom: 18 }}>
      <div className="flex justify-between items-center" style={{ marginBottom: 12 }}>
        <div>
          <div style={{ fontWeight: 600 }}>后台导入任务</div>
          <div className="text-muted text-sm" style={{ marginTop: 3 }}>关闭导入窗口不会中断任务；此处会持续显示最新进度。</div>
        </div>
      </div>
      <div style={{ display: 'grid', gap: 12 }}>
        {libraryJobs.map(job => {
          const active = job.State === 'Queued' || job.State === 'Running'
          const percent = job.Total > 0 ? Math.min(100, Math.round(job.Processed / job.Total * 100)) : 0
          const retryLibraries = (job.Libraries || []).filter(library => library.State !== 'Completed')
          return (
            <div key={job.Id} style={{ paddingTop: 12, borderTop: '1px solid var(--border)' }}>
              <div className="flex justify-between gap-2 text-sm">
                <span style={{ fontWeight: 500 }}>从 Emby 导入媒体库</span>
                <div className="flex gap-2 items-center">
                  <span className={job.State === 'Failed' ? 'text-danger' : 'text-muted'}>{importStateLabel(job.State)}</span>
                  {!active && <button type="button" className="btn-ghost" style={{ padding: '2px 7px', fontSize: 12 }} onClick={() => onDismiss(job)}>移除记录</button>}
                </div>
              </div>
              <div className="text-muted text-sm" style={{ marginTop: 5, overflowWrap: 'anywhere' }}>{job.Message}</div>
              {active && (
                <>
                  <div style={{ height: 6, borderRadius: 99, background: 'var(--bg3)', overflow: 'hidden', marginTop: 9 }}>
                    <div style={{ width: `${percent}%`, height: '100%', background: 'var(--accent)', transition: 'width .2s' }} />
                  </div>
                  {job.CurrentName && <div className="text-muted text-sm" style={{ marginTop: 7 }}>当前：{job.CurrentName}{job.CurrentType ? `（${job.CurrentType}）` : ''}</div>}
                </>
              )}
              <div className="text-muted text-sm" style={{ marginTop: 7 }}>
                {job.Total > 0 ? `${job.Processed} / ${job.Total}` : '正在准备'} · 成功 {job.Imported} · 跳过 {job.Skipped} · 失败 {job.Failed}
              </div>
              {!active && retryLibraries.length > 0 && (
                <div className="alert alert-error text-sm" style={{ marginTop: 9 }}>
                  <div style={{ fontWeight: 600, marginBottom: 5 }}>需要重新导入的媒体库</div>
                  {retryLibraries.map(library => (
                    <div key={library.SourceLibraryId} style={{ overflowWrap: 'anywhere' }}>
                      {library.Name}{library.Error ? `：${library.Error}` : ''}
                    </div>
                  ))}
                </div>
              )}
              {!active && job.State === 'Failed' && job.Libraries && job.Libraries.length === 0 && (
                <div className="text-muted text-sm" style={{ marginTop: 9 }}>这是旧版创建的任务，未保存媒体库明细；请按原选择重新提交。</div>
              )}
              {job.Error && <div className="alert alert-error text-sm" style={{ marginTop: 9, overflowWrap: 'anywhere' }}>{job.Error}</div>}
            </div>
          )
        })}
      </div>
    </section>
  )
}

// ── 文件浏览器 ────────────────────────────────────────────────────────────────

function FileBrowser({ onSelect, onClose }: {
  onSelect: (path: string) => void
  onClose: () => void
}) {
  const [currentPath, setCurrentPath] = useState('/')
  const [items, setItems] = useState<DirectoryItem[]>([])
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState('')
  const [inputPath, setInputPath] = useState('/')

  function navigate(path: string) {
    setCurrentPath(path)
    setInputPath(path)
    setLoading(true)
    setError('')
    api.getDirectoryContents(path)
      .then(setItems)
      .catch(err => setError(err instanceof Error ? err.message : '无法访问此目录'))
      .finally(() => setLoading(false))
  }

  useEffect(() => { navigate('/') }, [])

  function goUp() {
    const parts = currentPath.replace(/\/$/, '').split('/')
    parts.pop()
    navigate(parts.join('/') || '/')
  }

  const dirs = items.filter(i => i.Type === 'Directory')

  return (
    <div className="modal-overlay" style={{ zIndex: 200 }} onClick={onClose}>
      <div className="modal" style={{ width: 560, maxWidth: '95vw' }} onClick={e => e.stopPropagation()}>
        <div className="flex justify-between items-center" style={{ marginBottom: 16 }}>
          <h3 style={{ margin: 0 }}>选择目录</h3>
          <button className="btn-ghost" style={{ padding: '4px 8px' }} onClick={onClose}>✕</button>
        </div>
        <form onSubmit={e => { e.preventDefault(); navigate(inputPath) }} className="flex gap-2 mb-3">
          <input value={inputPath} onChange={e => setInputPath(e.target.value)}
            style={{ flex: 1, fontFamily: 'monospace', fontSize: 13 }} placeholder="/path/to/directory" />
          <button type="submit" className="btn-ghost" style={{ padding: '6px 12px', flexShrink: 0 }}>跳转</button>
        </form>
        <div className="flex gap-2 items-center mb-3">
          <button className="btn-ghost" style={{ padding: '4px 10px', fontSize: 12 }}
            onClick={goUp} disabled={currentPath === '/'}>↑ 上级</button>
          <span className="text-muted text-sm" style={{ fontFamily: 'monospace', overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
            {currentPath}
          </span>
        </div>
        <div style={{ height: 300, overflow: 'auto', border: '1px solid var(--border)', borderRadius: 'var(--radius)', background: 'var(--bg3)' }}>
          {loading ? <div className="text-muted text-sm" style={{ padding: 16 }}>加载中...</div>
            : error ? <div className="error-msg" style={{ padding: 16 }}>{error}</div>
            : dirs.length === 0 ? <div className="text-muted text-sm" style={{ padding: 16 }}>此目录为空</div>
            : dirs.map(item => (
              <div key={item.Path} onClick={() => navigate(item.Path)}
                style={{ padding: '8px 14px', cursor: 'pointer', display: 'flex', alignItems: 'center', gap: 8, borderBottom: '1px solid var(--border)' }}
                onMouseEnter={e => (e.currentTarget.style.background = 'var(--bg2)')}
                onMouseLeave={e => (e.currentTarget.style.background = 'transparent')}>
                <span>📁</span><span style={{ fontSize: 14 }}>{item.Name}</span>
              </div>
            ))}
        </div>
        <div className="modal-actions" style={{ marginTop: 16 }}>
          <button className="btn-ghost" onClick={onClose}>取消</button>
          <button className="btn-primary" onClick={() => { onSelect(currentPath); onClose() }}>选择此目录</button>
        </div>
      </div>
    </div>
  )
}

function mediaPathInfos(library: Library): MediaPathInfo[] {
  const configured = library.LibraryOptions?.PathInfos || []
  return (library.Locations || []).map((path, index) => ({
    Path: path,
    NetworkPath: configured[index]?.NetworkPath,
  }))
}

function LibraryFoldersModal({ library, onClose, onChanged }: {
  library: Library
  onClose: () => void
  onChanged: () => void
}) {
  const [entries, setEntries] = useState<MediaPathInfo[]>(() => mediaPathInfos(library))
  const [newPath, setNewPath] = useState('')
  const [newNetworkPath, setNewNetworkPath] = useState('')
  const [newUsername, setNewUsername] = useState('')
  const [newPassword, setNewPassword] = useState('')
  const [showBrowser, setShowBrowser] = useState(false)
  const [editingIndex, setEditingIndex] = useState<number | null>(null)
  const [editNetworkPath, setEditNetworkPath] = useState('')
  const [editUsername, setEditUsername] = useState('')
  const [editPassword, setEditPassword] = useState('')
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState('')

  useEffect(() => {
    setEntries(mediaPathInfos(library))
  }, [library])

  function pathInfo(path: string, networkPath: string, username: string, password: string): MediaPathInfo {
    const value: MediaPathInfo = { Path: path }
    if (networkPath) value.NetworkPath = networkPath
    if (username) value.Username = username
    if (password) value.Password = password
    return value
  }

  async function handleAdd() {
    const path = newPath.trim()
    if (!path) {
      setError('请选择媒体目录')
      return
    }
    setBusy(true)
    setError('')
    try {
      const info = pathInfo(path, newNetworkPath.trim(), newUsername.trim(), newPassword)
      await api.addLibraryPath(library.Id, info, true)
      setEntries(current => [...current, { Path: info.Path, NetworkPath: info.NetworkPath }])
      setNewPath('')
      setNewNetworkPath('')
      setNewUsername('')
      setNewPassword('')
      onChanged()
    } catch (err) {
      setError(err instanceof Error ? err.message : '添加文件夹失败')
    } finally {
      setBusy(false)
    }
  }

  function startEdit(index: number) {
    const entry = entries[index]
    setEditingIndex(index)
    setEditNetworkPath(entry.NetworkPath || '')
    setEditUsername('')
    setEditPassword('')
    setError('')
  }

  async function handleUpdate(index: number) {
    const entry = entries[index]
    setBusy(true)
    setError('')
    try {
      const info: MediaPathInfo = { Path: entry.Path, NetworkPath: editNetworkPath }
      if (editUsername) info.Username = editUsername
      if (editPassword) info.Password = editPassword
      await api.updateLibraryPath(library.Id, info)
      setEntries(current => current.map((value, currentIndex) => (
        currentIndex === index ? { Path: value.Path, NetworkPath: editNetworkPath } : value
      )))
      setEditingIndex(null)
      onChanged()
    } catch (err) {
      setError(err instanceof Error ? err.message : '更新文件夹配置失败')
    } finally {
      setBusy(false)
    }
  }

  async function handleRemove(entry: MediaPathInfo) {
    if (!confirm(`确定移除媒体目录 "${entry.Path}"？`)) return
    setBusy(true)
    setError('')
    try {
      await api.removeLibraryPath(library.Id, entry.Path, true)
      setEntries(current => current.filter(value => value.Path !== entry.Path))
      onChanged()
    } catch (err) {
      setError(err instanceof Error ? err.message : '移除文件夹失败')
    } finally {
      setBusy(false)
    }
  }

  return (
    <>
      <div className="modal-overlay" onClick={onClose}>
        <div className="modal" style={{ width: 720, maxWidth: '95vw', maxHeight: '90vh', overflow: 'auto' }} onClick={event => event.stopPropagation()}>
          <div className="flex justify-between items-center" style={{ marginBottom: 20 }}>
            <div>
              <h3 style={{ margin: 0 }}>{library.Name}</h3>
              <div className="text-muted text-sm" style={{ marginTop: 4 }}>文件夹</div>
            </div>
            <button type="button" className="icon-btn" title="关闭" aria-label="关闭" onClick={onClose}><X size={20} /></button>
          </div>

          {error && <div className="alert alert-error">{error}</div>}

          <div style={{ border: '1px solid var(--border)', borderRadius: 'var(--radius)', overflow: 'hidden' }}>
            {entries.length === 0 ? (
              <div className="text-muted text-sm" style={{ padding: 18 }}>尚未添加媒体目录</div>
            ) : entries.map((entry, index) => (
              <div key={`${entry.Path}-${index}`} style={{ padding: 14, borderBottom: index === entries.length - 1 ? 'none' : '1px solid var(--border)' }}>
                {editingIndex === index ? (
                  <div style={{ display: 'grid', gap: 10 }}>
                    <div style={{ fontFamily: 'monospace', fontSize: 13, overflowWrap: 'anywhere' }}>{entry.Path}</div>
                    <div className="form-grid-2">
                      <div className="form-group" style={{ marginBottom: 0 }}>
                        <label>网络路径</label>
                        <input value={editNetworkPath} onChange={event => setEditNetworkPath(event.target.value)} placeholder="可选" />
                      </div>
                      <div className="form-group" style={{ marginBottom: 0 }}>
                        <label>用户名</label>
                        <input value={editUsername} onChange={event => setEditUsername(event.target.value)} autoComplete="username" />
                      </div>
                    </div>
                    <div className="flex justify-between items-center" style={{ gap: 10 }}>
                      <div className="form-group" style={{ marginBottom: 0, flex: 1 }}>
                        <label>密码</label>
                        <input type="password" value={editPassword} onChange={event => setEditPassword(event.target.value)} autoComplete="new-password" />
                      </div>
                      <div className="flex gap-2" style={{ alignSelf: 'end' }}>
                        <button type="button" className="icon-btn" title="取消" aria-label="取消" disabled={busy} onClick={() => setEditingIndex(null)}><X size={18} /></button>
                        <button type="button" className="icon-btn" title="保存网络目录配置" aria-label="保存网络目录配置" disabled={busy} onClick={() => void handleUpdate(index)}><Save size={18} /></button>
                      </div>
                    </div>
                  </div>
                ) : (
                  <div className="flex justify-between items-center" style={{ gap: 12 }}>
                    <div style={{ minWidth: 0 }}>
                      <div style={{ fontFamily: 'monospace', fontSize: 13, overflowWrap: 'anywhere' }}>{entry.Path}</div>
                      {entry.NetworkPath && <div className="text-muted text-sm" style={{ marginTop: 4, overflowWrap: 'anywhere' }}>{entry.NetworkPath}</div>}
                    </div>
                    <div className="flex gap-1" style={{ flexShrink: 0 }}>
                      <button type="button" className="icon-btn" title="编辑网络目录配置" aria-label="编辑网络目录配置" disabled={busy} onClick={() => startEdit(index)}><Pencil size={17} /></button>
                      <button type="button" className="icon-btn danger" title="移除文件夹" aria-label="移除文件夹" disabled={busy} onClick={() => void handleRemove(entry)}><Trash2 size={17} /></button>
                    </div>
                  </div>
                )}
              </div>
            ))}
          </div>

          <div style={{ marginTop: 20 }}>
            <div className="form-group" style={{ marginBottom: 10 }}>
              <label>添加文件夹</label>
              <div className="flex gap-2">
                <input value={newPath} onChange={event => setNewPath(event.target.value)} placeholder="/media/movies" style={{ fontFamily: 'monospace', fontSize: 13, flex: 1 }} />
                <button type="button" className="icon-btn" title="浏览目录" aria-label="浏览目录" disabled={busy} onClick={() => setShowBrowser(true)}><FolderOpen size={19} /></button>
              </div>
            </div>
            <div className="form-grid-2">
              <div className="form-group" style={{ marginBottom: 0 }}>
                <label>网络路径</label>
                <input value={newNetworkPath} onChange={event => setNewNetworkPath(event.target.value)} placeholder="可选" />
              </div>
              <div className="form-group" style={{ marginBottom: 0 }}>
                <label>用户名</label>
                <input value={newUsername} onChange={event => setNewUsername(event.target.value)} autoComplete="username" />
              </div>
            </div>
            <div className="form-group" style={{ marginTop: 10, marginBottom: 0 }}>
              <label>密码</label>
              <input type="password" value={newPassword} onChange={event => setNewPassword(event.target.value)} autoComplete="new-password" />
            </div>
          </div>

          <div className="modal-actions">
            <button type="button" className="btn-ghost" onClick={onClose}>关闭</button>
            <button type="button" className="btn-primary" disabled={busy} onClick={() => void handleAdd()} style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}><Plus size={17} />添加文件夹</button>
          </div>
        </div>
      </div>

      {showBrowser && (
        <FileBrowser
          onSelect={path => setNewPath(path)}
          onClose={() => setShowBrowser(false)}
        />
      )}
    </>
  )
}

// ── 创建媒体库弹窗 ────────────────────────────────────────────────────────────

function CreateLibraryModal({ onClose, onCreated }: {
  onClose: () => void
  onCreated: () => void
}) {
  const [step, setStep] = useState<'type' | 'config'>('type')
  const [name, setName] = useState('')
  const [collectionType, setCollectionType] = useState('movies')
  const [paths, setPaths] = useState<string[]>([''])
  const [options, setOptions] = useState<LibraryOptions>({ ...DEFAULT_LIBRARY_OPTIONS })
  const [showBrowser, setShowBrowser] = useState(false)
  const [browserIdx, setBrowserIdx] = useState(0)
  const [creating, setCreating] = useState(false)
  const [error, setError] = useState('')

  function handleTypeSelect(type: string) {
    setCollectionType(type)
    // 设置默认 TypeOptions
    setOptions(prev => ({
      ...prev,
      ContentType: type,
      TypeOptions: DEFAULT_TYPE_OPTIONS[type] || [],
    }))
    setStep('config')
  }

  async function handleCreate(e: FormEvent) {
    e.preventDefault()
    const validPaths = paths.filter(p => p.trim())
    if (!name.trim()) { setError('请输入库名称'); return }
    if (validPaths.length === 0) { setError('请至少添加一个媒体目录'); return }
    setError('')
    setCreating(true)
    try {
      const finalOptions = {
        ...options,
        PathInfos: validPaths.map(p => ({ Path: p })),
      }
      await api.createLibrary(name, collectionType, validPaths, finalOptions)
      onCreated()
      onClose()
    } catch (err) {
      setError(err instanceof Error ? err.message : '创建失败')
    } finally {
      setCreating(false)
    }
  }

  if (step === 'type') {
    return (
      <div className="modal-overlay" onClick={onClose}>
        <div className="modal" style={{ width: 480 }} onClick={e => e.stopPropagation()}>
          <div className="flex justify-between items-center" style={{ marginBottom: 20 }}>
            <h3 style={{ margin: 0 }}>选择内容类型</h3>
            <button className="btn-ghost" style={{ padding: '4px 8px' }} onClick={onClose}>✕</button>
          </div>
          <div style={{ display: 'grid', gap: 8 }}>
            {COLLECTION_TYPES.map(t => (
              <button
                key={t.value}
                type="button"
                onClick={() => !t.unsupported && handleTypeSelect(t.value)}
                style={{
                  display: 'flex', alignItems: 'center', gap: 14,
                  padding: '14px 16px', borderRadius: 'var(--radius)',
                  border: '1px solid var(--border)', background: 'var(--bg3)',
                  cursor: t.unsupported ? 'not-allowed' : 'pointer',
                  opacity: t.unsupported ? 0.5 : 1,
                  textAlign: 'left', transition: 'border-color 0.15s',
                }}
                onMouseEnter={e => !t.unsupported && (e.currentTarget.style.borderColor = 'var(--accent)')}
                onMouseLeave={e => (e.currentTarget.style.borderColor = 'var(--border)')}
              >
                <span style={{ fontSize: 24 }}>{t.icon}</span>
                <div>
                  <div style={{ fontWeight: 500, fontSize: 15 }}>{t.label}</div>
                  {t.unsupported && <div className="text-muted text-sm">暂未支持</div>}
                </div>
              </button>
            ))}
          </div>
        </div>
      </div>
    )
  }

  const typeInfo = COLLECTION_TYPES.find(t => t.value === collectionType)

  return (
    <>
      <div className="modal-overlay" onClick={onClose}>
        <div className="modal" style={{ width: 560, maxWidth: '95vw', maxHeight: '90vh', overflow: 'auto' }}
          onClick={e => e.stopPropagation()}>
          <div className="flex justify-between items-center" style={{ marginBottom: 20 }}>
            <div>
              <h3 style={{ margin: 0 }}>新建媒体库</h3>
              <div className="text-muted text-sm" style={{ marginTop: 4 }}>
                {typeInfo?.icon} {typeInfo?.label}
              </div>
            </div>
            <button className="btn-ghost" style={{ padding: '4px 8px' }} onClick={onClose}>✕</button>
          </div>

          <form onSubmit={handleCreate}>
            {/* 库名称 */}
            <div className="form-group">
              <label>库名称</label>
              <input value={name} onChange={e => setName(e.target.value)} required autoFocus
                placeholder={`如：${typeInfo?.label}`} />
            </div>

            {/* 文件夹 */}
            <div className="form-group">
              <div className="flex justify-between items-center" style={{ marginBottom: 8 }}>
                <label style={{ margin: 0 }}>文件夹</label>
                <button type="button" className="btn-ghost" style={{ padding: '4px 10px', fontSize: 13 }}
                  onClick={() => setPaths([...paths, ''])}>
                  + 添加
                </button>
              </div>
              {paths.map((path, i) => (
                <div key={i} className="flex gap-2" style={{ marginBottom: 8 }}>
                  <input value={path} onChange={e => { const n = [...paths]; n[i] = e.target.value; setPaths(n) }}
                    placeholder="/media/movies" style={{ fontFamily: 'monospace', fontSize: 13 }} />
                  <button type="button" className="btn-ghost" style={{ padding: '6px 10px', flexShrink: 0 }}
                    onClick={() => { setBrowserIdx(i); setShowBrowser(true) }} title="浏览">📁</button>
                  {paths.length > 1 && (
                    <button type="button" className="btn-danger" style={{ padding: '6px 10px', flexShrink: 0 }}
                      onClick={() => setPaths(paths.filter((_, j) => j !== i))}>✕</button>
                  )}
                </div>
              ))}
            </div>

            {error && <p className="error-msg">{error}</p>}

            <div className="modal-actions">
              <button type="button" className="btn-ghost" onClick={() => setStep('type')}>← 返回</button>
              <button type="submit" className="btn-primary" disabled={creating}>
                {creating ? '创建中...' : '创建媒体库'}
              </button>
            </div>
          </form>
        </div>
      </div>

      {showBrowser && (
        <FileBrowser
          onSelect={path => { const n = [...paths]; n[browserIdx] = path; setPaths(n) }}
          onClose={() => setShowBrowser(false)}
        />
      )}
    </>
  )
}

// ── 主页面 ────────────────────────────────────────────────────────────────────

export default function LibrariesPage() {
  const [libraries, setLibraries] = useState<Library[]>([])
  const [importJobs, setImportJobs] = useState<EmbyImportJob[]>([])
  const [loading, setLoading] = useState(true)
  const [scanning, setScanning] = useState(false)
  const [scanningLibraryId, setScanningLibraryId] = useState<string | null>(null)
  const [showCreate, setShowCreate] = useState(false)
  const [showEmbyImport, setShowEmbyImport] = useState(false)
  const [foldersLib, setFoldersLib] = useState<Library | null>(null)
  const [editingLib, setEditingLib] = useState<Library | null>(null)
  const [savingOptions, setSavingOptions] = useState(false)
  const [error, setError] = useState('')

  function loadLibraries() {
    setLoading(true)
    setError('')
    api.getLibraries()
      .then(r => setLibraries(r.Items as Library[]))
      .catch(err => setError(err instanceof Error ? err.message : '媒体库加载失败'))
      .finally(() => setLoading(false))
  }

  function loadImportJobs() {
    return api.getEmbyImportJobs()
      .then(setImportJobs)
      .catch(() => {
        // Keep the last known task status. Importing must remain usable even
        // when a transient request fails.
      })
  }

  useEffect(loadLibraries, [])

  const hasActiveLibraryImport = importJobs.some(job => (
    job.Scope !== 'Users' && (job.State === 'Queued' || job.State === 'Running')
  ))

  useEffect(() => {
    let disposed = false
    const refresh = async () => {
      const previousWasActive = hasActiveLibraryImport
      try {
        const jobs = await api.getEmbyImportJobs()
        if (disposed) return
        const nextHasActive = jobs.some(job => (
          job.Scope !== 'Users' && (job.State === 'Queued' || job.State === 'Running')
        ))
        setImportJobs(jobs)
        if (previousWasActive && !nextHasActive) loadLibraries()
      } catch {
        // Retain the latest visible progress and retry while a task is active.
      }
    }
    void refresh()
    if (!hasActiveLibraryImport) return () => { disposed = true }
    const timer = window.setInterval(() => void refresh(), 1000)
    return () => {
      disposed = true
      window.clearInterval(timer)
    }
  }, [hasActiveLibraryImport])

  async function handleScan() {
    setScanning(true)
    try {
      await api.refreshLibrary()
      alert('扫描任务已触发，后台正在扫描媒体文件')
    } catch (err) {
      alert(err instanceof Error ? err.message : '扫描失败')
    } finally {
      setScanning(false)
    }
  }

  async function handleDismissImportJob(job: EmbyImportJob) {
    if (!confirm('移除此导入任务记录？不会删除已导入的媒体库或媒体。')) return
    try {
      await api.deleteEmbyImportJob(job.Id)
      void loadImportJobs()
    } catch (err) {
      alert(err instanceof Error ? err.message : '移除导入记录失败')
    }
  }

  async function handleLibraryScan(lib: Library) {
    const locations = lib.Locations?.filter(Boolean) || []
    if (locations.length === 0) {
      alert('该媒体库尚未配置媒体目录')
      return
    }

    setScanningLibraryId(lib.Id)
    try {
      await api.refreshLibrary(undefined, lib.Id)
      alert(`“${lib.Name}”的扫描任务已触发`)
    } catch (err) {
      alert(err instanceof Error ? err.message : '扫描失败')
    } finally {
      setScanningLibraryId(null)
    }
  }

  async function handleDelete(lib: Library) {
    if (!confirm(`确定删除媒体库 "${lib.Name}"？\n注意：只删除库配置，不删除实际文件。`)) return
    try {
      await api.deleteLibrary(lib.Id)
      loadLibraries()
    } catch (err) {
      alert(err instanceof Error ? err.message : '删除失败')
    }
  }

  async function handleRename(lib: Library) {
    const newName = prompt('输入新的媒体库名称', lib.Name)?.trim()
    if (!newName || newName === lib.Name) return
    try {
      await api.renameLibrary(lib.Id, newName)
      loadLibraries()
    } catch (err) {
      alert(err instanceof Error ? err.message : '改名失败')
    }
  }

  async function handleSaveOptions(opts: LibraryOptions) {
    if (!editingLib) return
    setSavingOptions(true)
    try {
      await api.updateLibraryOptions(editingLib.Id, opts)
      setEditingLib(null)
      loadLibraries()
    } catch (err) {
      alert(err instanceof Error ? err.message : '保存失败')
    } finally {
      setSavingOptions(false)
    }
  }

  async function handleUploadCover(lib: Library, file: File) {
    try {
      await api.uploadLibraryImage(lib.Id, 'Primary', file)
      loadLibraries()
    } catch (err) {
      alert(err instanceof Error ? err.message : '上传封面失败')
    }
  }

  async function handleDeleteCover(lib: Library) {
    if (!confirm(`确定删除 "${lib.Name}" 的封面吗？`)) return
    try {
      await api.deleteLibraryImage(lib.Id, 'Primary')
      loadLibraries()
    } catch (err) {
      alert(err instanceof Error ? err.message : '删除封面失败')
    }
  }

  const typeLabel = (t: string) => {
    const found = COLLECTION_TYPES.find(c => c.value === t)
    return found ? `${found.icon} ${found.label}` : t
  }

  return (
    <div>
      {error && <div className="alert alert-error mb-4">{error}</div>}
      <div className="flex justify-between items-center mb-6">
        <h1 className="page-title" style={{ marginBottom: 0 }}>媒体库</h1>
        <div className="flex gap-2">
          <button className="btn-ghost" onClick={() => setShowEmbyImport(true)}>从 Emby 导入</button>
          <button className="btn-ghost" onClick={handleScan} disabled={scanning}>
            {scanning ? '扫描中...' : '🔄 扫描全部'}
          </button>
          <button className="btn-primary" onClick={() => setShowCreate(true)}>+ 新建媒体库</button>
        </div>
      </div>

      <ImportJobsPanel jobs={importJobs} onDismiss={job => void handleDismissImportJob(job)} />

      {loading ? (
        <div className="text-muted">加载中...</div>
      ) : libraries.length === 0 ? (
        <div className="card" style={{ textAlign: 'center', padding: 60 }}>
          <div style={{ fontSize: 48, marginBottom: 16 }}>📁</div>
          <p style={{ fontSize: 16, fontWeight: 500 }}>还没有媒体库</p>
          <button className="btn-primary" style={{ marginTop: 16 }} onClick={() => setShowCreate(true)}>
            新建第一个媒体库
          </button>
        </div>
      ) : (
        <div style={{ display: 'grid', gap: 12 }}>
          {libraries.map(lib => (
            <div key={lib.Id} className="card">
              <div className="flex justify-between items-center" style={{ gap: 16 }}>
                <div style={{ display: 'flex', alignItems: 'center', gap: 16, flex: 1, minWidth: 0 }}>
                  <div style={{
                    width: 96,
                    height: 96,
                    borderRadius: 14,
                    overflow: 'hidden',
                    background: 'var(--bg3)',
                    border: '1px solid var(--border)',
                    display: 'flex',
                    alignItems: 'center',
                    justifyContent: 'center',
                    flexShrink: 0,
                  }}>
                    <SafeImage
                      src={lib.PrimaryImageTag ? imageUrl(`/Items/${lib.Id}/Images/Primary?tag=${encodeURIComponent(lib.PrimaryImageTag)}`) : null}
                      alt={`${lib.Name} 封面`}
                      style={{ width: '100%', height: '100%', objectFit: 'cover' }}
                      fallback={<span style={{ fontSize: 28, opacity: 0.65 }}>▣</span>}
                    />
                  </div>
                  <div style={{ minWidth: 0, flex: 1 }}>
                    <div style={{ fontWeight: 600, fontSize: 16 }}>{lib.Name}</div>
                    <div style={{ marginTop: 6, display: 'flex', gap: 8, flexWrap: 'wrap', alignItems: 'center' }}>
                      <span className="badge badge-blue">{typeLabel(lib.CollectionType)}</span>
                      {lib.Locations?.map(l => (
                        <span key={l} style={{ fontFamily: 'monospace', fontSize: 12, color: 'var(--text2)' }}>{l}</span>
                      ))}
                    </div>
                    <div style={{ marginTop: 10, display: 'flex', gap: 8, flexWrap: 'wrap' }}>
                      <label className="btn-ghost" style={{ padding: '6px 12px', cursor: 'pointer' }}>
                        上传封面
                        <input
                          type="file"
                          accept="image/*"
                          style={{ display: 'none' }}
                          onChange={e => {
                            const file = e.target.files?.[0]
                            if (file) void handleUploadCover(lib, file)
                            e.currentTarget.value = ''
                          }}
                        />
                      </label>
                      {lib.PrimaryImageTag && (
                        <button
                          className="btn-ghost"
                          style={{ padding: '6px 12px' }}
                          onClick={() => handleDeleteCover(lib)}
                        >
                          删除封面
                        </button>
                      )}
                    </div>
                  </div>
                </div>
                <div className="flex gap-2" style={{ flexWrap: 'wrap', justifyContent: 'flex-end' }}>
                  <button
                    className="btn-ghost"
                    style={{ padding: '6px 12px', display: 'inline-flex', alignItems: 'center', gap: 6 }}
                    title={`全量遍历 ${lib.Name}，仅补全新增、变更或信息不完整的项目`}
                    onClick={() => void handleLibraryScan(lib)}
                    disabled={scanningLibraryId === lib.Id}
                  >
                    <RefreshCw size={16} className={scanningLibraryId === lib.Id ? 'spin' : ''} />
                    {scanningLibraryId === lib.Id ? '提交中...' : '扫描'}
                  </button>
                  <button
                    className="btn-ghost"
                    style={{ padding: '6px 12px', display: 'inline-flex', alignItems: 'center', gap: 6 }}
                    onClick={() => setFoldersLib(lib)}
                  >
                    <FolderCog size={16} /> 文件夹
                  </button>
                  <button
                    className="btn-ghost"
                    style={{ padding: '6px 12px', display: 'inline-flex', alignItems: 'center', gap: 6 }}
                    onClick={() => setEditingLib(lib)}
                  >
                    ⚙️ 设置
                  </button>
                  <button
                    className="btn-ghost"
                    style={{ padding: '6px 12px' }}
                    onClick={() => handleRename(lib)}
                  >
                    改名
                  </button>
                  <button className="btn-danger" style={{ padding: '6px 12px' }} onClick={() => handleDelete(lib)}>
                    删除
                  </button>
                </div>
              </div>
            </div>
          ))}
        </div>
      )}

      {/* 新建媒体库 */}
      {showCreate && (
        <CreateLibraryModal
          onClose={() => setShowCreate(false)}
          onCreated={loadLibraries}
        />
      )}

      {showEmbyImport && (
        <EmbyMigrationModal
          mode="libraries"
          onClose={() => setShowEmbyImport(false)}
          onCompleted={() => {
            loadLibraries()
            void loadImportJobs()
          }}
        />
      )}

      {foldersLib && (
        <LibraryFoldersModal
          library={foldersLib}
          onClose={() => setFoldersLib(null)}
          onChanged={loadLibraries}
        />
      )}

      {/* 编辑媒体库配置 */}
      {editingLib && (
        <LibraryOptionsEditor
          libraryName={editingLib.Name}
          collectionType={editingLib.CollectionType}
          options={{
            ...DEFAULT_LIBRARY_OPTIONS,
            ContentType: editingLib.CollectionType,
            ...(editingLib.LibraryOptions || {}),
            // 确保数组字段不为 undefined
            TypeOptions: editingLib.LibraryOptions?.TypeOptions || DEFAULT_TYPE_OPTIONS[editingLib.CollectionType] || [],
            PathInfos: editingLib.LibraryOptions?.PathInfos || editingLib.Locations?.map(p => ({ Path: p })) || [],
            IgnoreFileExtensions: editingLib.LibraryOptions?.IgnoreFileExtensions || [],
            MetadataSavers: editingLib.LibraryOptions?.MetadataSavers || [],
            DisabledLocalMetadataReaders: editingLib.LibraryOptions?.DisabledLocalMetadataReaders || [],
            LocalMetadataReaderOrder: editingLib.LibraryOptions?.LocalMetadataReaderOrder || [],
            DisabledSubtitleFetchers: editingLib.LibraryOptions?.DisabledSubtitleFetchers || [],
            SubtitleFetcherOrder: editingLib.LibraryOptions?.SubtitleFetcherOrder || [],
            SubtitleDownloadLanguages: editingLib.LibraryOptions?.SubtitleDownloadLanguages || [],
          }}
          onChange={opts => setEditingLib({ ...editingLib, LibraryOptions: opts })}
          onClose={() => setEditingLib(null)}
          onSave={handleSaveOptions}
          saving={savingOptions}
        />
      )}
    </div>
  )
}
