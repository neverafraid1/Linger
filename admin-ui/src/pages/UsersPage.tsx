import { FormEvent, useCallback, useEffect, useState } from 'react'
import { UserRound } from 'lucide-react'
import { api, Device, imageUrl, Library, ParentalRatingOption, User, UserConfiguration, UserPolicy } from '../api'
import SafeImage from '../components/SafeImage'
import EmbyMigrationModal from '../components/EmbyMigrationModal'
import LibraryDisplayPreferencesEditor from '../components/LibraryDisplayPreferencesEditor'

const PAGE_SIZE = 50

function avatarColor(name: string): string {
  const colors = ['#e53935','#d81b60','#8e24aa','#5e35b1','#1e88e5','#00897b','#43a047','#fb8c00','#f4511e','#546e7a']
  let h = 0
  for (let i = 0; i < name.length; i++) h = name.charCodeAt(i) + ((h << 5) - h)
  return colors[Math.abs(h) % colors.length]
}

function UserAvatar({ user, size = 40, hasPrimaryImage = Boolean(user.PrimaryImageTag), imageVersion = 0 }: {
  user: Pick<User, 'Id' | 'Name' | 'PrimaryImageTag'>
  size?: number
  hasPrimaryImage?: boolean
  imageVersion?: number
}) {
  const name = user.Name || '?'
  const fallback = (
    <div style={{
      width: size, height: size, borderRadius: '50%',
      background: avatarColor(name), color: '#fff',
      display: 'flex', alignItems: 'center', justifyContent: 'center',
      fontWeight: 700, fontSize: size * 0.4, flexShrink: 0,
    }}>
      {name.charAt(0).toUpperCase() || <UserRound size={size * 0.48} />}
    </div>
  )
  return (
    <SafeImage
      src={user.Id && hasPrimaryImage ? imageUrl(`/Users/${user.Id}/Images/Primary?tag=${encodeURIComponent(user.PrimaryImageTag || '')}&v=${imageVersion}`) : null}
      alt={`${name} 的头像`}
      fallback={fallback}
      style={{ width: size, height: size, borderRadius: '50%', objectFit: 'cover', flexShrink: 0 }}
    />
  )
}

function Toggle({ checked, onChange, label, description }: {
  checked: boolean
  onChange: (v: boolean) => void
  label: string
  description?: string
}) {
  return (
    <div className="toggle-row">
      <label className="toggle">
        <input type="checkbox" checked={checked} onChange={e => onChange(e.target.checked)} />
        <span className="toggle-slider" />
      </label>
      <div className="toggle-row-content">
        <div className="toggle-row-label">{label}</div>
        {description && <div className="toggle-row-desc">{description}</div>}
      </div>
    </div>
  )
}

// ── 编辑弹窗 ─────────────────────────────────────────────────
type EditTab = 'profile' | 'libraries' | 'parental' | 'playback' | 'devices' | 'preferences' | 'password'

function EditUserModal({ user, onClose, onSaved }: {
  user: User
  onClose: () => void
  onSaved: () => void
}) {
  const [tab, setTab] = useState<EditTab>('profile')
  const [saving, setSaving] = useState(false)
  const [msg, setMsg] = useState('')
  const [err, setErr] = useState('')

  // Profile tab
  const [name, setName] = useState(user.Name || '')
  const [policy, setPolicy] = useState<UserPolicy>(user.Policy || {} as UserPolicy)
  const [configuration, setConfiguration] = useState<UserConfiguration>(user.Configuration || {} as UserConfiguration)
  const [libraries, setLibraries] = useState<Library[]>([])
  const [devices, setDevices] = useState<Device[]>([])
  const [parentalRatings, setParentalRatings] = useState<ParentalRatingOption[]>([])
  // Password tab
  const [newPw, setNewPw] = useState('')
  const [confirmPw, setConfirmPw] = useState('')
  const [pwErr, setPwErr] = useState('')

  useEffect(() => {
    api.getLibraries().then(result => setLibraries(result.Items)).catch(() => setLibraries([]))
    api.getDevices().then(result => setDevices(result.Items)).catch(() => setDevices([]))
    api.getParentalRatings().then(setParentalRatings).catch(() => setParentalRatings([]))
  }, [])

  function updatePolicy(key: keyof UserPolicy, value: boolean | number | string[] | null) {
    setPolicy(p => ({ ...p, [key]: value }))
  }

  function updateConfiguration<K extends keyof UserConfiguration>(key: K, value: UserConfiguration[K]) {
    setConfiguration(current => ({ ...current, [key]: value }))
  }

  function updateLibraryAccess(libraryId: string, allowed: boolean) {
    setPolicy(current => {
      if (current.EnableAllFolders !== false) return current
      const source = current.EnabledFolders || []
      const next = new Set(source)
      if (allowed) next.add(libraryId); else next.delete(libraryId)
      return { ...current, EnabledFolders: Array.from(next) }
    })
  }

  function canAccessLibrary(libraryId: string) {
    if (policy.EnableAllFolders !== false) return true
    return (policy.EnabledFolders || []).includes(libraryId)
  }

  function deviceIdentifier(device: Device) {
    return device.ReportedDeviceId?.trim() || ''
  }

  function canAccessDevice(device: Device) {
    if (policy.EnableAllDevices !== false) return true
    const identifier = deviceIdentifier(device)
    return !!identifier && (policy.EnabledDevices || []).includes(identifier)
  }

  function updateDeviceAccess(device: Device, allowed: boolean) {
    const identifier = deviceIdentifier(device)
    if (!identifier) return
    setPolicy(current => {
      if (current.EnableAllDevices !== false) return current
      const next = new Set(current.EnabledDevices || [])
      if (allowed) next.add(identifier); else next.delete(identifier)
      return { ...current, EnabledDevices: Array.from(next) }
    })
  }

  async function handleSaveProfile(e: FormEvent) {
    e.preventDefault()
    setSaving(true); setMsg(''); setErr('')
    try {
      if (name !== user.Name) {
        await api.updateUser(user.Id, { Name: name, Configuration: configuration })
      }
      const { BlockedFolders: _legacyBlockedFolders, ...policyPayload } = policy
      await api.updateUserPolicy(user.Id, policyPayload)
      setMsg('保存成功')
      onSaved()
      onClose()
    } catch (ex) {
      setErr(ex instanceof Error ? ex.message : '保存失败')
    } finally { setSaving(false) }
  }

  async function handleSavePassword(e: FormEvent) {
    e.preventDefault()
    setPwErr('')
    if (newPw !== confirmPw) { setPwErr('两次密码不一致'); return }
    if (newPw.length < 1) { setPwErr('密码不能为空'); return }
    setSaving(true)
    try {
      await api.changePassword(user.Id, '', newPw)
      setMsg('密码已修改')
      setNewPw(''); setConfirmPw('')
    } catch (ex) {
      setPwErr(ex instanceof Error ? ex.message : '修改失败')
    } finally { setSaving(false) }
  }

  async function handleSavePreferences(e: FormEvent) {
    e.preventDefault()
    setSaving(true); setMsg(''); setErr('')
    try {
      await api.updateUserConfiguration(user.Id, configuration)
      setMsg('播放偏好已保存')
      onSaved()
    } catch (ex) {
      setErr(ex instanceof Error ? ex.message : '保存失败')
    } finally { setSaving(false) }
  }

  async function handleSaveParental(e: FormEvent) {
    e.preventDefault()
    setSaving(true); setMsg(''); setErr('')
    try {
      const { BlockedFolders: _legacyBlockedFolders, ...policyPayload } = policy
      await api.updateUserPolicy(user.Id, policyPayload)
      setMsg('家长控制已保存')
      onSaved()
    } catch (ex) {
      setErr(ex instanceof Error ? ex.message : '保存失败')
    } finally { setSaving(false) }
  }

  async function handleSavePlaybackPermissions(e: FormEvent) {
    e.preventDefault()
    setSaving(true); setMsg(''); setErr('')
    try {
      const { BlockedFolders: _legacyBlockedFolders, ...policyPayload } = policy
      await api.updateUserPolicy(user.Id, policyPayload)
      setMsg('播放与下载权限已保存')
      onSaved()
    } catch (ex) {
      setErr(ex instanceof Error ? ex.message : '保存失败')
    } finally { setSaving(false) }
  }

  async function handleSaveDeviceAccess(e: FormEvent) {
    e.preventDefault()
    setSaving(true); setMsg(''); setErr('')
    try {
      const { BlockedFolders: _legacyBlockedFolders, ...policyPayload } = policy
      await api.updateUserPolicy(user.Id, policyPayload)
      setMsg('设备访问权限已保存')
      onSaved()
    } catch (ex) {
      setErr(ex instanceof Error ? ex.message : '保存失败')
    } finally { setSaving(false) }
  }

  const tabs: { id: EditTab; label: string }[] = [
    { id: 'profile', label: '访问权限' },
    { id: 'libraries', label: '媒体库显示' },
    { id: 'parental', label: '家长控制' },
    { id: 'playback', label: '播放与下载' },
    { id: 'devices', label: '设备访问' },
    { id: 'preferences', label: '播放偏好' },
    { id: 'password', label: '修改密码' },
  ]

  return (
    <div className="modal-overlay" onClick={onClose}>
      <div className="modal" style={{ width: 560, maxWidth: '95vw', maxHeight: '90vh', overflow: 'auto', padding: 0 }}
        onClick={e => e.stopPropagation()}>
        {/* 头部 */}
        <div style={{ padding: '20px 24px 0', borderBottom: '1px solid var(--border)' }}>
          <div className="flex items-center gap-3 mb-4">
            <UserAvatar user={user} size={44} />
            <div>
              <div style={{ fontSize: 16, fontWeight: 600 }}>{user.Name}</div>
              <div className="text-muted text-sm">
                {policy.IsAdministrator ? '管理员' : '普通用户'}
                {user.LastActivityDate && ` · 最后活跃 ${new Date(user.LastActivityDate).toLocaleDateString('zh-CN')}`}
              </div>
            </div>
            <button className="icon-btn" style={{ marginLeft: 'auto' }} onClick={onClose}>✕</button>
          </div>
          <div className="tabs">
            {tabs.map(t => (
              <button key={t.id} className={`tab-btn ${tab === t.id ? 'active' : ''}`} onClick={() => setTab(t.id)}>
                {t.label}
              </button>
            ))}
          </div>
        </div>

        <div style={{ padding: '20px 24px 24px' }}>
          {msg && <div className="alert alert-success mb-4">{msg}</div>}
          {err && <div className="alert alert-error mb-4">{err}</div>}

          {/* ── 访问权限 Tab ── */}
          {tab === 'profile' && (
            <form onSubmit={handleSaveProfile}>
              <div className="form-group">
                <label>用户名</label>
                <input value={name} onChange={e => setName(e.target.value)} required />
              </div>

              <fieldset style={{ marginBottom: 16 }}>
                <legend>权限</legend>
                <Toggle
                  checked={!!policy.IsAdministrator}
                  onChange={v => updatePolicy('IsAdministrator', v)}
                  label="允许管理服务器"
                  description="授予此用户完整的管理员权限"
                />
                <Toggle
                  checked={!policy.IsDisabled}
                  onChange={v => updatePolicy('IsDisabled', !v)}
                  label="启用此用户"
                />
                <Toggle
                  checked={!policy.IsHidden}
                  onChange={v => updatePolicy('IsHidden', !v)}
                  label="在登录界面显示"
                />
              </fieldset>

              <fieldset style={{ marginTop: 16 }}>
                <legend>媒体库访问</legend>
                <Toggle
                  checked={policy.EnableAllFolders !== false}
                  onChange={value => updatePolicy('EnableAllFolders', value)}
                  label="允许访问全部媒体库"
                  description="关闭后，仅勾选的媒体库对该用户可见。"
                />
                <div style={{ display: 'grid', gap: 8, marginTop: 12 }}>
                  {libraries.map(library => (
                    <label key={library.Id} style={{ display: 'flex', alignItems: 'center', gap: 9, fontSize: 13 }}>
                      <input
                        type="checkbox"
                        checked={canAccessLibrary(library.Guid || library.Id)}
                        disabled={policy.EnableAllFolders !== false}
                        onChange={event => updateLibraryAccess(library.Guid || library.Id, event.target.checked)}
                      />
                      <span>{library.Name}</span>
                      <span className="text-muted text-sm">{library.CollectionType || 'mixed'}</span>
                    </label>
                  ))}
                </div>
              </fieldset>

              <div className="flex justify-end gap-2 mt-4">
                <button type="button" className="btn-ghost" onClick={onClose}>取消</button>
                <button type="submit" className="btn-primary" disabled={saving}>
                  {saving ? '保存中...' : '保存'}
                </button>
              </div>
            </form>
          )}

          {tab === 'libraries' && (
            <LibraryDisplayPreferencesEditor userId={user.Id} onSaved={onSaved} />
          )}

          {tab === 'parental' && (
            <form onSubmit={handleSaveParental}>
              <fieldset>
                <legend>内容分级</legend>
                <div className="form-group" style={{ marginBottom: 0 }}>
                  <label>允许的最高分级</label>
                  <select
                    value={policy.MaxParentalRating ?? ''}
                    onChange={event => updatePolicy(
                      'MaxParentalRating',
                      event.target.value === '' ? null : Number(event.target.value),
                    )}
                  >
                    <option value="">不限制</option>
                    <option value="0">仅未分级</option>
                    {parentalRatings.map(rating => (
                      <option key={`${rating.Name}-${rating.Value}`} value={rating.Value}>
                        {rating.Name}
                      </option>
                    ))}
                  </select>
                </div>
              </fieldset>
              <div className="flex justify-end gap-2 mt-4">
                <button type="button" className="btn-ghost" onClick={onClose}>关闭</button>
                <button type="submit" className="btn-primary" disabled={saving}>
                  {saving ? '保存中...' : '保存'}
                </button>
              </div>
            </form>
          )}

          {tab === 'playback' && (
            <form onSubmit={handleSavePlaybackPermissions}>
              <fieldset>
                <legend>权限</legend>
                <Toggle
                  checked={policy.EnableContentDownloading !== false}
                  onChange={value => updatePolicy('EnableContentDownloading', value)}
                  label="允许下载媒体"
                />
                <Toggle
                  checked={policy.EnableVideoPlaybackTranscoding !== false}
                  onChange={value => updatePolicy('EnableVideoPlaybackTranscoding', value)}
                  label="允许视频转码"
                />
              </fieldset>
              <div className="flex justify-end gap-2 mt-4">
                <button type="button" className="btn-ghost" onClick={onClose}>关闭</button>
                <button type="submit" className="btn-primary" disabled={saving}>
                  {saving ? '保存中...' : '保存'}
                </button>
              </div>
            </form>
          )}

          {tab === 'devices' && (
            <form onSubmit={handleSaveDeviceAccess}>
              <fieldset>
                <legend>设备访问</legend>
                <Toggle
                  checked={policy.EnableAllDevices !== false}
                  onChange={value => updatePolicy('EnableAllDevices', value)}
                  label="允许从所有设备登录"
                />
                <div style={{ display: 'grid', gap: 8, marginTop: 12 }}>
                  {devices.filter(device => device.LastUserId === user.Id).map(device => {
                    const identifier = deviceIdentifier(device)
                    return (
                      <label key={device.Id} style={{ display: 'flex', alignItems: 'center', gap: 9, fontSize: 13 }}>
                        <input
                          type="checkbox"
                          checked={canAccessDevice(device)}
                          disabled={policy.EnableAllDevices !== false || !identifier}
                          onChange={event => updateDeviceAccess(device, event.target.checked)}
                        />
                        <span>{device.Name || device.AppName || '未命名设备'}</span>
                        {device.AppName && <span className="text-muted text-sm">{device.AppName}</span>}
                      </label>
                    )
                  })}
                  {!devices.some(device => device.LastUserId === user.Id) && (
                    <div className="text-muted text-sm">该用户尚无已注册设备。</div>
                  )}
                </div>
              </fieldset>
              <div className="flex justify-end gap-2 mt-4">
                <button type="button" className="btn-ghost" onClick={onClose}>关闭</button>
                <button type="submit" className="btn-primary" disabled={saving}>
                  {saving ? '保存中...' : '保存'}
                </button>
              </div>
            </form>
          )}

          {/* ── 播放偏好 Tab ── */}
          {tab === 'preferences' && (
            <form onSubmit={handleSavePreferences}>
              <fieldset style={{ marginBottom: 16 }}>
                <legend>音轨</legend>
                <div className="form-group">
                  <label>首选音频语言</label>
                  <select value={configuration.AudioLanguagePreference || ''} onChange={event => updateConfiguration('AudioLanguagePreference', event.target.value)}>
                    <option value="">不指定</option>
                    <option value="zho">中文</option>
                    <option value="eng">English</option>
                    <option value="jpn">日本語</option>
                    <option value="kor">한국어</option>
                  </select>
                </div>
                <Toggle checked={!!configuration.PlayDefaultAudioTrack} onChange={value => updateConfiguration('PlayDefaultAudioTrack', value)} label="优先播放默认音轨" />
                <Toggle checked={!!configuration.RememberAudioSelections} onChange={value => updateConfiguration('RememberAudioSelections', value)} label="记住音轨选择" />
              </fieldset>

              <fieldset style={{ marginBottom: 16 }}>
                <legend>字幕</legend>
                <div className="form-group">
                  <label>首选字幕语言</label>
                  <select value={configuration.SubtitleLanguagePreference || ''} onChange={event => updateConfiguration('SubtitleLanguagePreference', event.target.value)}>
                    <option value="">不指定</option>
                    <option value="zho">中文</option>
                    <option value="eng">English</option>
                    <option value="jpn">日本語</option>
                    <option value="kor">한국어</option>
                  </select>
                </div>
                <div className="form-group">
                  <label>字幕模式</label>
                  <select value={configuration.SubtitleMode || 'Default'} onChange={event => updateConfiguration('SubtitleMode', event.target.value)}>
                    <option value="Default">默认</option>
                    <option value="Smart">智能</option>
                    <option value="Always">始终显示</option>
                    <option value="OnlyForced">仅强制字幕</option>
                    <option value="HearingImpaired">听障字幕</option>
                    <option value="None">关闭</option>
                  </select>
                </div>
                <Toggle checked={!!configuration.RememberSubtitleSelections} onChange={value => updateConfiguration('RememberSubtitleSelections', value)} label="记住字幕选择" />
              </fieldset>

              <fieldset>
                <legend>连续播放</legend>
                <Toggle checked={!!configuration.EnableNextEpisodeAutoPlay} onChange={value => updateConfiguration('EnableNextEpisodeAutoPlay', value)} label="自动播放下一集" />
                <div className="form-group" style={{ marginTop: 14, marginBottom: 0 }}>
                  <label>恢复播放时回退秒数</label>
                  <input type="number" min={0} max={300} value={configuration.ResumeRewindSeconds ?? 0} onChange={event => updateConfiguration('ResumeRewindSeconds', Number(event.target.value))} style={{ maxWidth: 120 }} />
                </div>
              </fieldset>

              <div className="flex justify-end gap-2 mt-4">
                <button type="button" className="btn-ghost" onClick={onClose}>取消</button>
                <button type="submit" className="btn-primary" disabled={saving}>
                  {saving ? '保存中...' : '保存'}
                </button>
              </div>
            </form>
          )}

          {/* ── 修改密码 Tab ── */}
          {tab === 'password' && (
            <form onSubmit={handleSavePassword}>
              <div className="form-group">
                <label>新密码</label>
                <input
                  type="password"
                  value={newPw}
                  onChange={e => setNewPw(e.target.value)}
                  autoComplete="new-password"
                  required
                />
              </div>
              <div className="form-group">
                <label>确认新密码</label>
                <input
                  type="password"
                  value={confirmPw}
                  onChange={e => setConfirmPw(e.target.value)}
                  autoComplete="new-password"
                  required
                />
              </div>
              {pwErr && <div className="alert alert-error mb-3">{pwErr}</div>}
              <div className="flex justify-end gap-2 mt-4">
                <button type="button" className="btn-ghost" onClick={onClose}>取消</button>
                <button type="submit" className="btn-primary" disabled={saving}>
                  {saving ? '保存中...' : '修改密码'}
                </button>
              </div>
            </form>
          )}
        </div>
      </div>
    </div>
  )
}

// ── 新建用户弹窗 ──────────────────────────────────────────────
function NewUserModal({ onClose, onCreated }: { onClose: () => void; onCreated: () => void }) {
  const [name, setName] = useState('')
  const [password, setPassword] = useState('')
  const [confirm, setConfirm] = useState('')
  const [creating, setCreating] = useState(false)
  const [err, setErr] = useState('')

  async function handleCreate(e: FormEvent) {
    e.preventDefault()
    setErr('')
    if (password !== confirm) { setErr('两次密码不一致'); return }
    setCreating(true)
    try {
      await api.createUser(name.trim(), password)
      onCreated()
      onClose()
    } catch (ex) {
      setErr(ex instanceof Error ? ex.message : '创建失败')
    } finally { setCreating(false) }
  }

  return (
    <div className="modal-overlay" onClick={onClose}>
      <div className="modal" onClick={e => e.stopPropagation()}>
        <h3>新建用户</h3>
        <form onSubmit={handleCreate} style={{ marginTop: 16 }}>
          <div className="form-group">
            <label>用户名</label>
            <input value={name} onChange={e => setName(e.target.value)} required autoFocus />
          </div>
          <div className="form-group">
            <label>密码</label>
            <input type="password" value={password} onChange={e => setPassword(e.target.value)} autoComplete="new-password" />
          </div>
          <div className="form-group">
            <label>确认密码</label>
            <input type="password" value={confirm} onChange={e => setConfirm(e.target.value)} autoComplete="new-password" />
          </div>
          {err && <div className="alert alert-error mb-3">{err}</div>}
          <div className="modal-actions">
            <button type="button" className="btn-ghost" onClick={onClose}>取消</button>
            <button type="submit" className="btn-primary" disabled={creating || !name.trim()}>
              {creating ? '创建中...' : '创建'}
            </button>
          </div>
        </form>
      </div>
    </div>
  )
}

// ── 主页面 ────────────────────────────────────────────────────
export default function UsersPage() {
  const [users, setUsers] = useState<User[]>([])
  const [total, setTotal] = useState(0)
  const [page, setPage] = useState(0)
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState('')
  const [editUser, setEditUser] = useState<User | null>(null)
  const [showNew, setShowNew] = useState(false)
  const [showEmbyImport, setShowEmbyImport] = useState(false)
  const [confirmDelete, setConfirmDelete] = useState<User | null>(null)
  const [deleting, setDeleting] = useState(false)

  const load = useCallback((pageNumber = 0) => {
    setLoading(true)
    setError('')
    api.getUsers(pageNumber * PAGE_SIZE, PAGE_SIZE)
      .then(r => { setUsers(r.Items); setTotal(r.TotalRecordCount || 0); setPage(pageNumber) })
      .catch(e => setError(e instanceof Error ? e.message : '加载失败'))
      .finally(() => setLoading(false))
  }, [])

  useEffect(() => { load() }, [load])

  async function handleDelete(user: User) {
    setDeleting(true)
    setError('')
    try {
      await api.deleteUser(user.Id)
      const nextPage = users.length === 1 && page > 0 ? page - 1 : page
      load(nextPage)
      setConfirmDelete(null)
    } catch (e) {
      setError(e instanceof Error ? e.message : '删除用户失败')
    } finally { setDeleting(false) }
  }

  const totalPages = Math.ceil(total / PAGE_SIZE)

  return (
    <div>
      <div className="flex items-center justify-between mb-6">
        <div className="flex items-center gap-3">
          <h1 className="page-title" style={{ marginBottom: 0 }}>用户</h1>
          <span className="badge badge-gray">{total}</span>
        </div>
        <div className="flex gap-2">
          <button className="btn-ghost" style={{ padding: '7px 14px', fontSize: 13 }} onClick={() => setShowEmbyImport(true)}>
            从 Emby 导入
          </button>
          <button className="btn-primary" style={{ padding: '7px 14px', fontSize: 13 }} onClick={() => setShowNew(true)}>
            + 新建用户
          </button>
        </div>
      </div>

      {error && <div className="alert alert-error mb-4">{error}</div>}

      {loading ? (
        <div className="text-muted">加载中...</div>
      ) : users.length === 0 ? (
        <div className="empty-state">
          <div className="empty-state-icon">👤</div>
          <div className="empty-state-title">暂无用户</div>
        </div>
      ) : (
        <div className="card-flat" style={{ border: '1px solid var(--border)' }}>
          {users.map(user => {
            const isAdmin = user.Policy?.IsAdministrator
            const isDisabled = user.Policy?.IsDisabled
            return (
              <div key={user.Id} className="list-item">
                <UserAvatar user={user} size={40} />
                <div style={{ flex: 1, minWidth: 0 }}>
                  <div className="flex items-center gap-2 mb-1">
                    <span style={{ fontSize: 14, fontWeight: 500 }}>{user.Name}</span>
                    {isAdmin && <span className="badge badge-blue" style={{ fontSize: 10 }}>管理员</span>}
                    {isDisabled && <span className="badge badge-red" style={{ fontSize: 10 }}>已禁用</span>}
                  </div>
                  <div className="text-muted text-sm">
                    {user.LastActivityDate
                      ? `最后活跃：${new Date(user.LastActivityDate).toLocaleDateString('zh-CN')}`
                      : user.LastLoginDate
                        ? `最后登录：${new Date(user.LastLoginDate).toLocaleDateString('zh-CN')}`
                        : '从未登录'
                    }
                  </div>
                </div>
                <div className="list-item-actions">
                  <button className="btn-ghost" style={{ padding: '5px 12px', fontSize: 12 }} onClick={() => setEditUser(user)}>
                    编辑
                  </button>
                  <button className="icon-btn danger" title="删除" onClick={() => setConfirmDelete(user)}>
                    🗑
                  </button>
                </div>
              </div>
            )
          })}
        </div>
      )}

      {totalPages > 1 && <div className="flex gap-2 items-center justify-between mt-4"><button className="btn-ghost" disabled={page === 0 || loading} onClick={() => load(page - 1)}>← 上一页</button><span className="text-muted text-sm">第 {page + 1} / {totalPages} 页</span><button className="btn-ghost" disabled={page >= totalPages - 1 || loading} onClick={() => load(page + 1)}>下一页 →</button></div>}

      {editUser && (
        <EditUserModal user={editUser} onClose={() => setEditUser(null)} onSaved={() => load(page)} />
      )}
      {showNew && (
        <NewUserModal onClose={() => setShowNew(false)} onCreated={() => { load(page) }} />
      )}
      {showEmbyImport && (
        <EmbyMigrationModal
          mode="users"
          onClose={() => setShowEmbyImport(false)}
          onCompleted={() => { load(0) }}
        />
      )}
      {confirmDelete && (
        <div className="modal-overlay" onClick={() => setConfirmDelete(null)}>
          <div className="modal" onClick={e => e.stopPropagation()}>
            <h3>删除用户</h3>
            <p className="text-muted" style={{ fontSize: 14, lineHeight: 1.6, marginTop: 8 }}>
              确定要删除用户 <strong>{confirmDelete.Name}</strong> 吗？此操作不可撤销，该用户的所有数据将被永久删除。
            </p>
            <div className="modal-actions">
              <button className="btn-ghost" onClick={() => setConfirmDelete(null)}>取消</button>
              <button className="btn-danger" disabled={deleting} onClick={() => handleDelete(confirmDelete)}>
                {deleting ? '删除中...' : '删除'}
              </button>
            </div>
          </div>
        </div>
      )}
    </div>
  )
}
