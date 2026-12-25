import { useCallback, useEffect, useMemo, useRef, useState, type FormEvent } from 'react'
import { useNavigate } from 'react-router-dom'
import {
  ArrowUp,
  Check,
  Download,
  Film,
  Folder,
  FolderCog,
  FolderOpen,
  ImagePlus,
  MoreHorizontal,
  Pencil,
  Plus,
  RefreshCw,
  Settings2,
  SlidersHorizontal,
  Sparkles,
  Trash2,
  Tv,
  X,
} from 'lucide-react'
import { createSingleFlightPoller } from '../lib/singleFlightPoller'
import { api, subscribeAdminEvents } from '../api'
import type { EmbyImportJob, Library, MediaPathInfo } from '../api'
import { itemImageUrl } from '../lib/format'
import {
  COLLECTION_TYPES,
  DEFAULT_LIBRARY_OPTIONS,
  DEFAULT_TYPE_OPTIONS,
  type LibraryOptions,
} from '../types/library'
import LibraryOptionsEditor from '../components/LibraryOptionsEditor'
import VirtualLibraryModal from '../components/VirtualLibraryModal'
import SafeImage from '../components/SafeImage'
import { useFeedback } from '../components/Feedback'
import { Button, DeleteIconButton } from '../components/ui/button'
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from '../components/ui/dialog'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '../components/ui/dropdown-menu'
import { Field, Input } from '../components/ui/input'
import { SwitchRow } from '../components/ui/switch'
import { AlertBanner, Badge, Card, EmptyState, LoadingState, PageHeader, SectionCard } from '../components/ui/primitives'
import { deleteCachedView, getCachedView, invalidateViewCache, setCachedView } from '../lib/viewCache'
import { cn } from '../lib/utils'
import { applyLibraryPathChange, libraryFolderState, type LibraryPathChange } from './librariesPathLogic'
import { formatVirtualLibrarySummary, virtualCollectionTypeLabel } from './virtualLibraryLogic'

const LIBRARIES_CACHE_KEY = 'page:libraries'
const IMPORT_JOBS_CACHE_KEY = 'page:libraries:jobs'

import {
  applyMigrationProgressEvent,
  getMigrationJobBadge,
  isLibraryMigrationJob,
} from './embyMigrationLogic'

interface DirectoryItem {
  Name: string
  Path: string
  Type: 'Directory' | 'File'
}

function ImportJobsPanel({
  jobs,
  onDismiss,
}: {
  jobs: EmbyImportJob[]
  onDismiss: (job: EmbyImportJob) => void
}) {
  const libraryJobs = jobs.filter(isLibraryMigrationJob).slice(0, 10)
  if (libraryJobs.length === 0) return null

  return (
    <SectionCard title="Emby 导入任务" className="mb-5" bodyClassName="p-0">
      <div className="divide-y divide-line">
        {libraryJobs.map(job => {
          const active = job.State === 'Queued' || job.State === 'Running'
          const percent = job.Total > 0 ? Math.min(100, Math.round((job.Processed / job.Total) * 100)) : 0
          const retryLibraries = (job.Libraries || []).filter(library => library.State !== 'Completed')
          const state = getMigrationJobBadge(job)
          return (
            <div key={job.Id} className="px-5 py-3.5 space-y-2">
              <div className="flex items-center justify-between gap-2">
                <div className="flex items-center gap-2 min-w-0">
                  <span className="text-[13.5px] font-medium text-ink truncate">{job.Message || '从 Emby 导入媒体库'}</span>
                  <Badge tone={state.tone}>{state.label}</Badge>
                </div>
                {!active && (
                  <Button variant="ghost" size="sm" onClick={() => onDismiss(job)}>
                    移除
                  </Button>
                )}
              </div>
              {active && (
                <div className="h-1.5 overflow-hidden rounded-full bg-subtle">
                  <div className="h-full rounded-full bg-accent transition-all" style={{ width: `${percent}%` }} />
                </div>
              )}
              <div className="flex flex-wrap items-center gap-x-3 gap-y-1 text-xs text-ink-muted tabular-nums">
                <span>{job.Total > 0 ? `${job.Processed} / ${job.Total}` : '准备中'}</span>
                <span>成功 {job.Imported}</span>
                <span>跳过 {job.Skipped}</span>
                {job.Failed > 0 && <span className="text-danger">失败 {job.Failed}</span>}
                {active && job.CurrentName && <span className="truncate">当前：{job.CurrentName}</span>}
              </div>
              {!active && retryLibraries.length > 0 && (
                <div className="rounded-lg border border-danger/20 bg-danger-soft px-3 py-2 text-xs text-danger space-y-1">
                  {retryLibraries.map(library => (
                    <div key={library.SourceLibraryId} className="break-all">
                      {library.Name}{library.Error ? `：${library.Error}` : ''}
                    </div>
                  ))}
                </div>
              )}
              {job.Error && (
                <div className="rounded-lg border border-danger/20 bg-danger-soft px-3 py-2 text-xs text-danger break-all">
                  {job.Error}
                </div>
              )}
            </div>
          )
        })}
      </div>
    </SectionCard>
  )
}

function FileBrowser({
  onSelect,
  onClose,
}: {
  onSelect: (path: string) => void
  onClose: () => void
}) {
  const [currentPath, setCurrentPath] = useState('/')
  const [items, setItems] = useState<DirectoryItem[]>([])
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState('')
  const [inputPath, setInputPath] = useState('/')
  const navSeqRef = useRef(0)

  function navigate(path: string) {
    const seq = ++navSeqRef.current
    setCurrentPath(path)
    setInputPath(path)
    setLoading(true)
    setError('')
    api.getDirectoryContents(path)
      .then(result => {
        if (seq === navSeqRef.current) setItems(result)
      })
      .catch(err => {
        if (seq === navSeqRef.current) setError(err instanceof Error ? err.message : '无法访问此目录')
      })
      .finally(() => {
        if (seq === navSeqRef.current) setLoading(false)
      })
  }

  useEffect(() => { navigate('/') }, [])

  function goUp() {
    const parts = currentPath.replace(/\/$/, '').split('/')
    parts.pop()
    navigate(parts.join('/') || '/')
  }

  const dirs = items.filter(i => i.Type === 'Directory')

  return (
    <Dialog open onOpenChange={open => { if (!open) onClose() }}>
      <DialogContent elevated className="w-[min(560px,calc(100vw-32px))]">
        <DialogHeader>
          <DialogTitle>选择目录</DialogTitle>
        </DialogHeader>

        <form onSubmit={e => { e.preventDefault(); navigate(inputPath) }} className="flex gap-2 mb-3">
          <Input
            value={inputPath}
            onChange={e => setInputPath(e.target.value)}
            className="font-mono text-xs flex-1"
            placeholder="/path/to/directory"
          />
          <Button type="submit" variant="secondary">跳转</Button>
        </form>

        <div className="flex items-center gap-2 mb-2.5">
          <Button variant="secondary" size="sm" onClick={goUp} disabled={currentPath === '/'}>
            <ArrowUp className="h-3.5 w-3.5" />
            上级
          </Button>
          <span className="font-mono text-xs text-ink-muted truncate">{currentPath}</span>
        </div>

        <div className="h-72 overflow-y-auto rounded-xl border border-line bg-canvas/50 divide-y divide-line">
          {loading ? (
            <LoadingState />
          ) : error ? (
            <div className="p-4 text-xs text-danger">{error}</div>
          ) : dirs.length === 0 ? (
            <div className="p-6 text-center text-xs text-ink-faint">空目录</div>
          ) : (
            dirs.map(item => (
              <button
                key={item.Path}
                type="button"
                onClick={() => navigate(item.Path)}
                className="flex w-full items-center gap-2.5 px-3.5 py-2.5 text-left text-[13px] text-ink transition-colors hover:bg-subtle"
              >
                <Folder className="h-4 w-4 shrink-0 text-accent" />
                <span className="truncate">{item.Name}</span>
              </button>
            ))
          )}
        </div>

        <DialogFooter>
          <Button variant="ghost" onClick={onClose}>取消</Button>
          <Button variant="primary" disabled={loading || Boolean(error)} onClick={() => { onSelect(currentPath); onClose() }}>
            选择当前目录
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

function FolderEditor({
  entry,
  busy,
  onCancel,
  onSave,
  onRemove,
}: {
  entry: MediaPathInfo
  busy: boolean
  onCancel: () => void
  onSave: (patch: Omit<MediaPathInfo, 'Path'>) => void
  onRemove: () => void
}) {
  const [originalNetworkPath] = useState(entry.NetworkPath ?? '')
  const [editNetworkPath, setEditNetworkPath] = useState(originalNetworkPath)
  const networkPathChanged = originalNetworkPath !== (entry.NetworkPath ?? '')
  const [editUsername, setEditUsername] = useState('')
  const [editPassword, setEditPassword] = useState('')
  const [clearCredentials, setClearCredentials] = useState(false)

  function save() {
    const patch: Omit<MediaPathInfo, 'Path'> = { NetworkPath: editNetworkPath }
    if (clearCredentials) {
      patch.Username = ''
      patch.Password = ''
    } else {
      if (editUsername.trim()) patch.Username = editUsername.trim()
      if (editPassword) patch.Password = editPassword
    }
    onSave(patch)
  }

  return (
    <div className="space-y-3">
      <div className="font-mono text-xs text-ink break-all">{entry.Path}</div>
      {networkPathChanged && (
        <AlertBanner tone="error">网络路径已更新，请取消后重新编辑此目录。</AlertBanner>
      )}
      <div className="grid grid-cols-1 sm:grid-cols-3 gap-2.5">
        <Field label="网络路径">
          <Input disabled={busy} value={editNetworkPath} onChange={e => setEditNetworkPath(e.target.value)} placeholder="可选" />
        </Field>
        <Field label="用户名">
          <Input
            value={editUsername}
            onChange={e => setEditUsername(e.target.value)}
            disabled={busy || clearCredentials}
            placeholder="留空保留原用户名"
            autoComplete="off"
          />
        </Field>
        <Field label="密码">
          <Input
            type="password"
            value={editPassword}
            onChange={e => setEditPassword(e.target.value)}
            disabled={busy || clearCredentials}
            placeholder="留空保留原密码"
            autoComplete="new-password"
          />
        </Field>
      </div>
      <SwitchRow
        label="保存时清除已存的用户名和密码"
        danger
        checked={clearCredentials}
        onCheckedChange={setClearCredentials}
        disabled={busy}
      />
      <div className="flex justify-end gap-1.5">
        <Button variant="ghost" size="sm" disabled={busy} className="mr-auto text-danger" onClick={onRemove}>
          <Trash2 className="h-3.5 w-3.5" />
          移除
        </Button>
        <Button variant="ghost" size="sm" disabled={busy} onClick={onCancel}>取消</Button>
        <Button variant="primary" size="sm" disabled={busy || networkPathChanged} onClick={save}>
          <Check className="h-3.5 w-3.5" />
          保存
        </Button>
      </div>
    </div>
  )
}

function LibraryFoldersModal({
  library,
  refreshing,
  onClose,
  onChanged,
}: {
  library: Library
  refreshing: boolean
  onClose: () => void
  onChanged: (change: LibraryPathChange) => void
}) {
  const { confirm, toast } = useFeedback()
  const [editingPath, setEditingPath] = useState<string | null>(null)
  const { entries, editingEntry } = libraryFolderState(library, editingPath)
  const [newPath, setNewPath] = useState('')
  const [newNetworkPath, setNewNetworkPath] = useState('')
  const [newUsername, setNewUsername] = useState('')
  const [newPassword, setNewPassword] = useState('')
  const [showBrowser, setShowBrowser] = useState(false)
  const [saving, setSaving] = useState(false)
  const busy = saving || refreshing
  const [error, setError] = useState('')

  // The path-keyed row owns the draft. Forget its selection too if a refresh drops it.
  useEffect(() => {
    if (!editingEntry) setEditingPath(null)
  }, [editingEntry])

  async function handleAdd() {
    const path = newPath.trim()
    if (!path) {
      setError('请选择媒体目录')
      return
    }
    if (entries.some(entry => entry.Path === path)) {
      setError('该目录已存在')
      return
    }
    setSaving(true)
    setError('')
    try {
      const info: MediaPathInfo = { Path: path }
      if (newNetworkPath.trim()) info.NetworkPath = newNetworkPath.trim()
      if (newUsername.trim()) info.Username = newUsername.trim()
      if (newPassword) info.Password = newPassword
      await api.addLibraryPath(library.Id, info, true)
      onChanged({ type: 'add', info })
      setNewPath('')
      setNewNetworkPath('')
      setNewUsername('')
      setNewPassword('')
      toast.success('目录已添加')
    } catch (err) {
      setError(err instanceof Error ? err.message : '添加文件夹失败')
    } finally {
      setSaving(false)
    }
  }

  async function handleUpdate(patch: Omit<MediaPathInfo, 'Path'>) {
    if (!editingEntry) {
      setEditingPath(null)
      return
    }
    setSaving(true)
    setError('')
    try {
      const info = { ...patch, Path: editingEntry.Path }
      await api.updateLibraryPath(library.Id, info)
      onChanged({ type: 'update', info })
      setEditingPath(null)
      toast.success('目录配置已更新')
    } catch (err) {
      setError(err instanceof Error ? err.message : '更新失败')
    } finally {
      setSaving(false)
    }
  }

  async function handleRemove(entry: MediaPathInfo) {
    const ok = await confirm({
      title: '移除目录',
      description: `从媒体库移除 ${entry.Path}，不会删除磁盘文件。`,
      confirmLabel: '移除',
      danger: true,
    })
    if (!ok) return
    setSaving(true)
    setError('')
    try {
      await api.removeLibraryPath(library.Id, entry.Path, true)
      onChanged({ type: 'remove', path: entry.Path })
      toast.success('目录已移除')
    } catch (err) {
      setError(err instanceof Error ? err.message : '移除失败')
    } finally {
      setSaving(false)
    }
  }

  return (
    <>
      <Dialog open onOpenChange={open => { if (!open && !saving) onClose() }}>
        <DialogContent className="w-[min(680px,calc(100vw-32px))] h-[min(620px,86vh)] p-0 flex flex-col overflow-hidden">
          <div className="px-6 pt-5 pb-4 border-b border-line shrink-0">
            <DialogHeader className="mb-0">
              <DialogTitle>{library.Name} · 目录</DialogTitle>
            </DialogHeader>
          </div>

          <div className="flex-1 min-h-0 overflow-y-auto px-6 py-5">
          {error && <AlertBanner tone="error">{error}</AlertBanner>}

          <div className="rounded-xl border border-line bg-canvas/40 divide-y divide-line mb-5">
            {entries.length === 0 ? (
              <div className="p-5 text-center text-xs text-ink-faint">暂无目录</div>
            ) : (
              entries.map(entry => (
                <div key={entry.Path} className="p-3.5">
                  {editingPath === entry.Path ? (
                    <FolderEditor
                      entry={entry}
                      busy={busy}
                      onCancel={() => setEditingPath(null)}
                      onSave={patch => void handleUpdate(patch)}
                      onRemove={() => void handleRemove(entry)}
                    />
                  ) : (
                    <div className="flex items-center justify-between gap-3">
                      <div className="min-w-0">
                        <div className="font-mono text-xs text-ink break-all">{entry.Path}</div>
                        {entry.NetworkPath && (
                          <div className="mt-0.5 text-xs text-ink-faint break-all">{entry.NetworkPath}</div>
                        )}
                      </div>
                      <div className="flex items-center gap-1 shrink-0">
                        <Button
                          variant="ghost"
                          size="icon-sm"
                          title="编辑网络路径"
                          disabled={busy}
                          onClick={() => setEditingPath(entry.Path)}
                        >
                          <Pencil className="h-3.5 w-3.5" />
                        </Button>
                        <DeleteIconButton
                          title="移除"
                          disabled={busy}
                          onClick={() => void handleRemove(entry)}
                        />
                      </div>
                    </div>
                  )}
                </div>
              ))
            )}
          </div>

          <div className="space-y-3 rounded-xl border border-line bg-canvas/40 p-4">
            <div className="text-[13px] font-semibold text-ink">添加目录</div>
            <div className="flex gap-2">
              <Input
                disabled={busy}
                value={newPath}
                onChange={e => setNewPath(e.target.value)}
                placeholder="/media/movies"
                className="font-mono text-xs flex-1"
              />
              <Button variant="secondary" disabled={busy} onClick={() => setShowBrowser(true)}>
                <FolderOpen className="h-4 w-4" />
                浏览
              </Button>
            </div>
            <div className="grid grid-cols-1 sm:grid-cols-3 gap-2.5">
              <Field label="网络路径">
                <Input disabled={busy} value={newNetworkPath} onChange={e => setNewNetworkPath(e.target.value)} placeholder="可选" />
              </Field>
              <Field label="用户名">
                <Input disabled={busy} value={newUsername} onChange={e => setNewUsername(e.target.value)} autoComplete="username" />
              </Field>
              <Field label="密码">
                <Input disabled={busy} type="password" value={newPassword} onChange={e => setNewPassword(e.target.value)} autoComplete="new-password" />
              </Field>
            </div>
          </div>

          </div>

          <DialogFooter className="mt-0 border-t border-line bg-surface px-6 py-3.5 shrink-0">
            <Button variant="ghost" disabled={saving} onClick={onClose}>关闭</Button>
            <Button variant="primary" disabled={busy} onClick={() => void handleAdd()}>
              <Plus className="h-4 w-4" />
              添加目录
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      {showBrowser && <FileBrowser onSelect={setNewPath} onClose={() => setShowBrowser(false)} />}
    </>
  )
}

function CreateLibraryModal({
  onClose,
  onCreated,
}: {
  onClose: () => void
  onCreated: () => void
}) {
  const { toast } = useFeedback()
  const [name, setName] = useState('')
  const [collectionType, setCollectionType] = useState<'movies' | 'tvshows'>('movies')
  const [paths, setPaths] = useState<string[]>([''])
  const [showBrowser, setShowBrowser] = useState(false)
  const [browserIdx, setBrowserIdx] = useState(0)
  const [creating, setCreating] = useState(false)
  const [error, setError] = useState('')

  async function handleCreate(event: FormEvent) {
    event.preventDefault()
    const validPaths = paths.map(p => p.trim()).filter(Boolean)
    if (!name.trim()) { setError('请输入库名称'); return }
    if (validPaths.length === 0) { setError('请至少添加一个目录'); return }
    setError('')
    setCreating(true)
    try {
      const options: LibraryOptions = {
        ...DEFAULT_LIBRARY_OPTIONS,
        ContentType: collectionType,
        TypeOptions: DEFAULT_TYPE_OPTIONS[collectionType] || [],
        PathInfos: validPaths.map(p => ({ Path: p })),
      }
      await api.createLibrary(name.trim(), collectionType, validPaths, options as unknown as Record<string, unknown>)
      toast.success('媒体库已创建')
      onCreated()
      onClose()
    } catch (err) {
      setError(err instanceof Error ? err.message : '创建失败')
    } finally {
      setCreating(false)
    }
  }

  return (
    <>
      <Dialog open onOpenChange={open => { if (!open && !creating) onClose() }}>
        <DialogContent anchor="top" className="w-[min(540px,calc(100vw-32px))]">
          <DialogHeader>
            <DialogTitle>新建媒体库</DialogTitle>
          </DialogHeader>

          <form onSubmit={handleCreate} className="space-y-4">
            {error && <AlertBanner tone="error">{error}</AlertBanner>}

            <div className="grid grid-cols-2 gap-2.5">
              {([
                { value: 'movies', label: '电影', icon: Film },
                { value: 'tvshows', label: '电视剧', icon: Tv },
              ] as const).map(item => {
                const Icon = item.icon
                const active = collectionType === item.value
                return (
                  <button
                    key={item.value}
                    type="button"
                    onClick={() => setCollectionType(item.value)}
                    className={cn(
                      'flex items-center gap-2.5 rounded-xl border p-3.5 text-left transition-colors',
                      active
                        ? 'border-accent bg-accent-soft text-accent'
                        : 'border-line bg-canvas/40 text-ink-muted hover:border-line-strong hover:text-ink',
                    )}
                  >
                    <Icon className="h-4 w-4 shrink-0" />
                    <span className="text-[13.5px] font-semibold">{item.label}</span>
                  </button>
                )
              })}
            </div>

            <Field label="名称">
              <Input
                value={name}
                onChange={e => setName(e.target.value)}
                placeholder={collectionType === 'movies' ? '电影' : '剧集'}
                autoFocus
                required
              />
            </Field>

            <div className="space-y-2">
              <div className="flex items-center justify-between">
                <label className="text-[13px] font-medium text-ink">目录</label>
                <Button variant="ghost" size="sm" onClick={() => setPaths([...paths, ''])}>
                  <Plus className="h-3.5 w-3.5" />
                  添加
                </Button>
              </div>
              {paths.map((path, index) => (
                <div key={index} className="flex gap-2">
                  <Input
                    value={path}
                    onChange={e => {
                      const next = [...paths]
                      next[index] = e.target.value
                      setPaths(next)
                    }}
                    placeholder="/media/movies"
                    className="font-mono text-xs flex-1"
                  />
                  <Button
                    variant="secondary"
                    size="icon"
                    title="浏览"
                    onClick={() => {
                      setBrowserIdx(index)
                      setShowBrowser(true)
                    }}
                  >
                    <FolderOpen className="h-4 w-4" />
                  </Button>
                  {paths.length > 1 && (
                    <Button
                      variant="ghost"
                      size="icon"
                      className="hover:text-danger hover:bg-danger-soft"
                      onClick={() => setPaths(paths.filter((_, j) => j !== index))}
                    >
                      <X className="h-4 w-4" />
                    </Button>
                  )}
                </div>
              ))}
            </div>

            <DialogFooter>
              <Button variant="ghost" onClick={onClose} disabled={creating}>取消</Button>
              <Button type="submit" variant="primary" disabled={creating}>
                {creating ? '创建中...' : '创建'}
              </Button>
            </DialogFooter>
          </form>
        </DialogContent>
      </Dialog>

      {showBrowser && (
        <FileBrowser
          onSelect={path => {
            const next = [...paths]
            next[browserIdx] = path
            setPaths(next)
          }}
          onClose={() => setShowBrowser(false)}
        />
      )}
    </>
  )
}

type LibraryEditor =
  | { kind: 'folders'; id: string }
  | { kind: 'options'; id: string; original?: LibraryOptions; draft: LibraryOptions }

type VirtualLibraryModalState =
  | { mode: 'create' }
  | { mode: 'edit'; library: Library }

function libraryOptionsDraft(library: Library): LibraryOptions {
  return {
    ...DEFAULT_LIBRARY_OPTIONS,
    ContentType: library.CollectionType,
    ...(library.LibraryOptions || {}),
    TypeOptions:
      library.LibraryOptions?.TypeOptions?.length
        ? library.LibraryOptions.TypeOptions
        : DEFAULT_TYPE_OPTIONS[library.CollectionType] || [],
    PathInfos: library.LibraryOptions?.PathInfos || library.Locations?.map(p => ({ Path: p })) || [],
    IgnoreFileExtensions: library.LibraryOptions?.IgnoreFileExtensions || [],
    MetadataSavers: library.LibraryOptions?.MetadataSavers || [],
    DisabledLocalMetadataReaders: library.LibraryOptions?.DisabledLocalMetadataReaders || [],
    LocalMetadataReaderOrder: library.LibraryOptions?.LocalMetadataReaderOrder || [],
    DisabledSubtitleFetchers: library.LibraryOptions?.DisabledSubtitleFetchers || [],
    SubtitleFetcherOrder: library.LibraryOptions?.SubtitleFetcherOrder || [],
    SubtitleDownloadLanguages: library.LibraryOptions?.SubtitleDownloadLanguages || [],
  }
}

export default function LibrariesPage() {
  const { toast, confirm, confirmDelete, prompt } = useFeedback()
  const cachedLibraries = getCachedView<Library[]>(LIBRARIES_CACHE_KEY)
  const [libraries, setLibraries] = useState<Library[]>(() => cachedLibraries || [])
  const [importJobs, setImportJobs] = useState<EmbyImportJob[]>(() => getCachedView<EmbyImportJob[]>(IMPORT_JOBS_CACHE_KEY) || [])
  const [loading, setLoading] = useState(true)
  const [hasLoaded, setHasLoaded] = useState(false)
  const librariesSeqRef = useRef(0)
  const [scanning, setScanning] = useState(false)
  const [scanningLibraryId, setScanningLibraryId] = useState<string | null>(null)
  const navigate = useNavigate()
  const [showCreate, setShowCreate] = useState(false)
  const [virtualModal, setVirtualModal] = useState<VirtualLibraryModalState | null>(null)
  const [editor, setEditor] = useState<LibraryEditor | null>(null)
  const selectedLibrary = libraries.find(lib => lib.Id === editor?.id)
  const physicalLibraries = useMemo(() => libraries.filter(lib => !lib.IsVirtual), [libraries])
  const physicalNameById = useMemo(
    () => Object.fromEntries(physicalLibraries.map(lib => [lib.Id, lib.Name])),
    [physicalLibraries],
  )
  const [savingOptions, setSavingOptions] = useState(false)
  const [error, setError] = useState('')
  const coverInputs = useRef<Record<string, HTMLInputElement | null>>({})

  const invalidateLibraryRelatedCaches = useCallback(() => {
    invalidateViewCache(['page:enhancements', 'page:media:', 'page:home', 'page:metadata:', 'page:dashboard'])
  }, [])

  const loadLibraries = useCallback(async () => {
    const seq = ++librariesSeqRef.current
    setLoading(true)
    setError('')
    try {
      const { Items } = await api.getLibraries()
      if (seq !== librariesSeqRef.current) return
      setLibraries(Items)
      setCachedView(LIBRARIES_CACHE_KEY, Items)
      setHasLoaded(true)
      setEditor(current => current && Items.some(lib => lib.Id === current.id) ? current : null)
    } catch (err) {
      if (seq === librariesSeqRef.current) {
        setError(err instanceof Error ? err.message : '媒体库加载失败')
      }
    } finally {
      if (seq === librariesSeqRef.current) setLoading(false)
    }
  }, [])

  function commitLibraryChange(id: string, update: (library: Library) => Library) {
    // Keep successful writes even if reconciliation fails. The new GET supersedes older reads.
    setLibraries(current => current.map(lib => lib.Id === id ? update(lib) : lib))
    deleteCachedView(LIBRARIES_CACHE_KEY)
    invalidateLibraryRelatedCaches()
    void loadLibraries()
  }

  const hasActiveLibraryImport = importJobs.some(
    job => isLibraryMigrationJob(job) && (job.State === 'Queued' || job.State === 'Running'),
  )
  const hadActiveImportRef = useRef(false)
  hadActiveImportRef.current = hasActiveLibraryImport
  const knownImportJobIdsRef = useRef<Set<string>>(new Set(importJobs.map(job => job.Id)))

  const importJobsSeqRef = useRef(0)
  const readImportJobs = useCallback(
    async (surfaceError = false) => {
      const seq = ++importJobsSeqRef.current
      try {
        const jobs = await api.getEmbyImportJobs()
        if (seq !== importJobsSeqRef.current) return
        const nextHasActive = jobs.some(
          job => isLibraryMigrationJob(job) && (job.State === 'Queued' || job.State === 'Running'),
        )
        knownImportJobIdsRef.current = new Set(jobs.map(job => job.Id))
        setImportJobs(jobs)
        setCachedView(IMPORT_JOBS_CACHE_KEY, jobs)
        if (hadActiveImportRef.current && !nextHasActive) {
          invalidateLibraryRelatedCaches()
          loadLibraries()
        }
      } catch (err) {
        if (seq !== importJobsSeqRef.current) return
        if (surfaceError) setError(err instanceof Error ? err.message : '导入任务状态加载失败')
      }
    },
    [invalidateLibraryRelatedCaches, loadLibraries],
  )

  const poller = useMemo(() => createSingleFlightPoller(readImportJobs), [readImportJobs])
  const loadImportJobs = poller.refresh
  useEffect(() => {
    void loadLibraries()
    poller.start()
    return () => {
      poller.stop()
      librariesSeqRef.current++
      importJobsSeqRef.current++
    }
  }, [loadLibraries, poller])

  useEffect(() => {
    return subscribeAdminEvents(event => {
      if (event.MessageType === 'AdminEventsReconnected') {
        loadImportJobs()
        return
      }
      if (event.MessageType !== 'EmbyMigrationProgress' || !event.Data) return
      const data = event.Data
      const jobId = typeof data.JobId === 'string' ? data.JobId : ''
      const done = data.Done === true
      const isKnown = Boolean(jobId && knownImportJobIdsRef.current.has(jobId))
      if (isKnown) {
        setImportJobs(current => {
          const next = current.map(entry =>
            entry.Id === jobId ? applyMigrationProgressEvent(entry, data) : entry,
          )
          setCachedView(IMPORT_JOBS_CACHE_KEY, next)
          return next
        })
      }
      if (done) {
        importJobsSeqRef.current++
        invalidateLibraryRelatedCaches()
        void loadLibraries()
      }
      if (done || !isKnown) loadImportJobs()
    })
  }, [invalidateLibraryRelatedCaches, loadImportJobs, loadLibraries])

  useEffect(() => {
    poller.setPolling(hasActiveLibraryImport)
  }, [hasActiveLibraryImport, poller])

  async function handleScanAll() {
    setScanning(true)
    try {
      await api.refreshLibrary()
      toast.info('全库扫描已触发')
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '扫描失败')
    } finally {
      setScanning(false)
    }
  }

  async function handleDismissImportJob(job: EmbyImportJob) {
    const ok = await confirm({
      title: '移除导入记录',
      confirmLabel: '移除',
    })
    if (!ok) return
    try {
      await api.deleteEmbyImportJob(job.Id)
      importJobsSeqRef.current++
      knownImportJobIdsRef.current.delete(job.Id)
      setImportJobs(current => current.filter(entry => entry.Id !== job.Id))
      deleteCachedView(IMPORT_JOBS_CACHE_KEY)
      loadImportJobs()
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '移除失败')
    }
  }

  async function handleLibraryScan(lib: Library) {
    const locations = lib.Locations?.filter(Boolean) || []
    if (locations.length === 0) {
      toast.error('该媒体库尚未配置目录')
      return
    }
    setScanningLibraryId(lib.Id)
    try {
      await api.refreshLibrary(undefined, lib.Id)
      toast.info(`已开始扫描「${lib.Name}」`)
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '扫描失败')
    } finally {
      setScanningLibraryId(null)
    }
  }

  function handleDelete(lib: Library) {
    const isVirtual = Boolean(lib.IsVirtual)
    return confirmDelete({
      title: isVirtual ? `删除虚拟媒体库「${lib.Name}」` : `删除媒体库「${lib.Name}」`,
      description: isVirtual
        ? '仅删除该虚拟媒体库与规则配置，不影响任何物理媒体库与磁盘文件。'
        : '仅删除库配置与索引，不会删除磁盘上的媒体文件。',
      remove: () => (isVirtual ? api.deleteVirtualLibrary(lib.Id) : api.deleteLibrary(lib.Id)),
      onSuccess: () => {
        invalidateLibraryRelatedCaches()
        toast.success(isVirtual ? '已删除虚拟媒体库' : '已删除媒体库')
        loadLibraries()
      },
    })
  }

  async function handleRename(lib: Library) {
    const next = await prompt({
      title: '重命名媒体库',
      label: '名称',
      defaultValue: lib.Name,
      confirmLabel: '保存',
    })
    if (!next || next === lib.Name) return
    try {
      await api.renameLibrary(lib.Id, next)
      invalidateLibraryRelatedCaches()
      toast.success('已重命名')
      loadLibraries()
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '重命名失败')
    }
  }

  async function handleSaveOptions(opts: LibraryOptions) {
    if (editor?.kind !== 'options' || !selectedLibrary || savingOptions || loading) return
    if (JSON.stringify(editor.original) !== JSON.stringify(selectedLibrary.LibraryOptions)) {
      toast.error('媒体库设置已更新，请重新打开设置后再保存')
      return
    }
    setSavingOptions(true)
    try {
      await api.updateLibraryOptions(editor.id, opts)
      commitLibraryChange(editor.id, lib => ({ ...lib, LibraryOptions: opts }))
      setEditor(null)
      toast.success('媒体库设置已保存')
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '保存失败')
    } finally {
      setSavingOptions(false)
    }
  }

  async function handleUploadCover(lib: Library, file: File) {
    try {
      await api.uploadItemImage(lib.Id, 'Primary', file)
      invalidateLibraryRelatedCaches()
      toast.success('封面已更新')
      loadLibraries()
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '上传封面失败')
    }
  }

  async function handleDeleteCover(lib: Library) {
    const ok = await confirm({
      title: `删除「${lib.Name}」封面`,
      confirmLabel: '删除',
      danger: true,
    })
    if (!ok) return
    try {
      await api.deleteItemImage(lib.Id, 'Primary')
      invalidateLibraryRelatedCaches()
      toast.success('封面已删除')
      loadLibraries()
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '删除封面失败')
    }
  }

  const typeLabel = (t: string) => COLLECTION_TYPES.find(c => c.value === t)?.label || t

  return (
    <div>
      <PageHeader
        title="媒体库"
        count={libraries.length}
        actions={
          <>
            <Button variant="secondary" onClick={() => navigate('/emby-migration')}>
              <Download className="h-4 w-4" />
              从 Emby 迁移
            </Button>
            <Button variant="secondary" onClick={handleScanAll} disabled={scanning}>
              <RefreshCw className={cn('h-4 w-4', scanning && 'animate-spin')} />
              扫描全部
            </Button>
            <Button variant="secondary" onClick={() => setVirtualModal({ mode: 'create' })}>
              <Sparkles className="h-4 w-4" />
              新建虚拟库
            </Button>
            <Button variant="primary" onClick={() => setShowCreate(true)}>
              <Plus className="h-4 w-4" />
              新建媒体库
            </Button>
          </>
        }
      />

      {error && (
        <AlertBanner
          tone="error"
          action={!hasLoaded && <Button size="sm" onClick={() => void loadLibraries()}>重试</Button>}
        >
          {error}
        </AlertBanner>
      )}

      <ImportJobsPanel jobs={importJobs} onDismiss={job => void handleDismissImportJob(job)} />

      {loading && !hasLoaded && !cachedLibraries ? (
        <LoadingState />
      ) : libraries.length === 0 ? (
        <Card>
          <EmptyState
            icon={<Folder className="h-5 w-5" />}
            title="暂无媒体库"
            action={
              <Button variant="primary" onClick={() => setShowCreate(true)}>
                <Plus className="h-4 w-4" />
                新建媒体库
              </Button>
            }
          />
        </Card>
      ) : (
        <div className="grid grid-cols-1 gap-3">
          {libraries.map(lib => {
            const isVirtual = Boolean(lib.IsVirtual)
            const virtualSummary = isVirtual
              ? formatVirtualLibrarySummary(lib.VirtualLibraryConfig, physicalNameById)
              : []
            return (
            <Card key={lib.Id} className="p-4">
              <div className="flex flex-col sm:flex-row sm:items-center justify-between gap-4">
                <div className="flex items-center gap-4 min-w-0 flex-1">
                  <div
                    className={cn(
                      'relative h-16 w-28 shrink-0 overflow-hidden rounded-lg border flex items-center justify-center',
                      isVirtual && !lib.PrimaryImageTag
                        ? 'border-accent/25 bg-accent-soft/60'
                        : 'border-line bg-subtle',
                    )}
                  >
                    <SafeImage
                      src={
                        lib.PrimaryImageTag
                          ? itemImageUrl(lib.Id, 'Primary', { tag: lib.PrimaryImageTag })
                          : null
                      }
                      alt={lib.Name}
                      className="h-full w-full object-cover"
                      fallback={
                        isVirtual ? (
                          <Sparkles className="h-5 w-5 text-accent" />
                        ) : lib.CollectionType === 'tvshows' ? (
                          <Tv className="h-5 w-5 text-ink-faint" />
                        ) : (
                          <Film className="h-5 w-5 text-ink-faint" />
                        )
                      }
                    />
                  </div>
                  <div className="min-w-0 flex-1">
                    <div className="flex items-center gap-2 flex-wrap">
                      <span className="text-[15px] font-semibold text-ink truncate">{lib.Name}</span>
                      {isVirtual ? (
                        <>
                          <Badge tone="accent">
                            <Sparkles className="h-3 w-3" />
                            虚拟库
                          </Badge>
                          <Badge tone="neutral">{virtualCollectionTypeLabel(lib.CollectionType)}</Badge>
                        </>
                      ) : (
                        <Badge tone="accent">{typeLabel(lib.CollectionType)}</Badge>
                      )}
                    </div>
                    {isVirtual ? (
                      <div className="mt-1.5 flex flex-wrap gap-1.5">
                        {virtualSummary.length > 0 ? (
                          virtualSummary.map(tag => (
                            <span
                              key={tag}
                              className="inline-flex items-center rounded-md border border-line bg-subtle/80 px-2 py-0.5 text-[11.5px] text-ink-muted"
                            >
                              {tag}
                            </span>
                          ))
                        ) : (
                          <span className="text-xs text-ink-faint">匹配全部有权限的媒体内容</span>
                        )}
                      </div>
                    ) : (
                      <div className="mt-1.5 flex flex-wrap gap-x-3 gap-y-1">
                        {lib.Locations?.length ? (
                          lib.Locations.map(location => (
                            <span key={location} className="font-mono text-xs text-ink-muted break-all">
                              {location}
                            </span>
                          ))
                        ) : (
                          <span className="text-xs text-ink-faint">未配置目录</span>
                        )}
                      </div>
                    )}
                  </div>
                </div>

                <div className="flex items-center gap-1.5 flex-wrap sm:justify-end shrink-0">
                  <input
                    ref={el => { coverInputs.current[lib.Id] = el }}
                    type="file"
                    accept="image/*"
                    hidden
                    onChange={e => {
                      const file = e.target.files?.[0]
                      if (file) void handleUploadCover(lib, file)
                      e.currentTarget.value = ''
                    }}
                  />
                  {isVirtual ? (
                    <Button
                      variant="secondary"
                      size="sm"
                      disabled={!hasLoaded || loading}
                      onClick={() => setVirtualModal({ mode: 'edit', library: lib })}
                    >
                      <SlidersHorizontal className="h-3.5 w-3.5" />
                      编辑规则
                    </Button>
                  ) : (
                    <>
                      <Button
                        variant="secondary"
                        size="sm"
                        onClick={() => void handleLibraryScan(lib)}
                        disabled={scanningLibraryId === lib.Id}
                      >
                        <RefreshCw className={cn('h-3.5 w-3.5', scanningLibraryId === lib.Id && 'animate-spin')} />
                        扫描
                      </Button>
                      <Button
                        variant="secondary"
                        size="sm"
                        disabled={!hasLoaded || loading || savingOptions}
                        onClick={() => setEditor({ kind: 'folders', id: lib.Id })}
                      >
                        <FolderCog className="h-3.5 w-3.5" />
                        目录
                      </Button>
                      <Button
                        variant="secondary"
                        size="sm"
                        disabled={!hasLoaded || loading || savingOptions}
                        onClick={() => setEditor({
                          kind: 'options',
                          id: lib.Id,
                          original: lib.LibraryOptions,
                          draft: libraryOptionsDraft(lib),
                        })}
                      >
                        <Settings2 className="h-3.5 w-3.5" />
                        设置
                      </Button>
                    </>
                  )}
                  <DropdownMenu>
                    <DropdownMenuTrigger asChild>
                      <Button variant="ghost" size="icon-sm" aria-label="更多操作">
                        <MoreHorizontal className="h-4 w-4" />
                      </Button>
                    </DropdownMenuTrigger>
                    <DropdownMenuContent align="end">
                      <DropdownMenuItem onSelect={() => void handleRename(lib)}>
                        <Pencil className="h-3.5 w-3.5 text-ink-muted" />
                        重命名
                      </DropdownMenuItem>
                      <DropdownMenuItem onSelect={() => coverInputs.current[lib.Id]?.click()}>
                        <ImagePlus className="h-3.5 w-3.5 text-ink-muted" />
                        上传封面
                      </DropdownMenuItem>
                      {lib.PrimaryImageTag && (
                        <DropdownMenuItem onSelect={() => void handleDeleteCover(lib)}>
                          <Trash2 className="h-3.5 w-3.5 text-ink-muted" />
                          删除封面
                        </DropdownMenuItem>
                      )}
                      <DropdownMenuSeparator />
                      <DropdownMenuItem danger onSelect={() => void handleDelete(lib)}>
                        <Trash2 className="h-3.5 w-3.5" />
                        删除媒体库
                      </DropdownMenuItem>
                    </DropdownMenuContent>
                  </DropdownMenu>
                </div>
              </div>
            </Card>
            )
          })}
        </div>
      )}

      {showCreate && (
        <CreateLibraryModal
          onClose={() => setShowCreate(false)}
          onCreated={() => {
            invalidateLibraryRelatedCaches()
            loadLibraries()
          }}
        />
      )}

      {virtualModal && (
        <VirtualLibraryModal
          key={virtualModal.mode === 'edit' ? virtualModal.library.Id : 'create'}
          library={virtualModal.mode === 'edit' ? virtualModal.library : undefined}
          physicalLibraries={physicalLibraries}
          onClose={() => setVirtualModal(null)}
          onSaved={() => {
            invalidateLibraryRelatedCaches()
            void loadLibraries()
          }}
        />
      )}

      {editor?.kind === 'folders' && selectedLibrary && (
        <LibraryFoldersModal
          key={editor.id}
          library={selectedLibrary}
          refreshing={loading}
          onClose={() => setEditor(null)}
          onChanged={change => commitLibraryChange(editor.id, lib => applyLibraryPathChange(lib, change))}
        />
      )}

      {editor?.kind === 'options' && selectedLibrary && (
        <LibraryOptionsEditor
          key={editor.id}
          libraryName={selectedLibrary.Name}
          collectionType={selectedLibrary.CollectionType}
          options={editor.draft}
          onChange={draft => setEditor({ ...editor, draft })}
          onClose={() => setEditor(null)}
          onSave={handleSaveOptions}
          saving={savingOptions || loading}
        />
      )}
    </div>
  )
}
