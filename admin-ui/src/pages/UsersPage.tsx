import { type FormEvent, useEffect, useRef, useState } from 'react'
import { useNavigate } from 'react-router-dom'
import { ChevronDown, ChevronRight, Download, Pencil, Plus, RotateCcw, UserRound } from 'lucide-react'
import { changedFields, policyChanges } from './usersLogic'
import {
  api,
  type Device,
  imageUrl,
  type Library,
  type ParentalRatingOption,
  type User,
  type UserConfiguration,
  type UserPolicy,
} from '../api'
import SafeImage from '../components/SafeImage'
import LibraryDisplayPreferencesEditor from '../components/LibraryDisplayPreferencesEditor'
import {
  AUDIO_TRACK_OPTIONS,
  OrderedTrackTokenList,
  SUBTITLE_TRACK_OPTIONS,
} from '../components/TrackPreferenceEditor'
import { useFeedback } from '../components/Feedback'
import { Button, DeleteIconButton } from '../components/ui/button'
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from '../components/ui/dialog'
import { Field, Input } from '../components/ui/input'
import { AlertBanner, Badge, Card, EmptyState, LoadingState, PageHeader, Pagination } from '../components/ui/primitives'
import { Select } from '../components/ui/select'
import { SwitchRow } from '../components/ui/switch'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '../components/ui/tabs'
import { PAGE_SIZE, useCachedPage } from '../lib/useCachedPage'
import { cn } from '../lib/utils'

const USERS_CACHE_KEY = 'page:users'

function normalizeEntityId(id?: string | null): string {
  return (id || '').replace(/-/g, '').toLowerCase()
}

function UserAvatar({
  user,
  size = 38,
}: {
  user: Pick<User, 'Id' | 'Name' | 'PrimaryImageTag'>
  size?: number
}) {
  const name = user.Name || '?'
  const fallback = (
    <div
      style={{ width: size, height: size, fontSize: size * 0.4 }}
      className="flex shrink-0 items-center justify-center rounded-full bg-accent-soft font-bold text-accent"
    >
      {name.charAt(0).toUpperCase() || <UserRound className="h-4 w-4" />}
    </div>
  )
  return (
    <SafeImage
      src={user.Id && user.PrimaryImageTag ? imageUrl(`/Users/${user.Id}/Images/Primary?tag=${encodeURIComponent(user.PrimaryImageTag)}`) : null}
      alt={name}
      fallback={fallback}
      style={{ width: size, height: size }}
      className="shrink-0 rounded-full object-cover"
    />
  )
}

function EditUserModal({
  user,
  onClose,
  onSaved,
}: {
  user: User
  onClose: () => void
  onSaved: () => void
}) {
  const { toast } = useFeedback()
  const [saving, setSaving] = useState(false)
  const [err, setErr] = useState('')

  const [name, setName] = useState(user.Name || '')
  const [savedName, setSavedName] = useState(user.Name)
  const [policy, setPolicy] = useState<Partial<UserPolicy>>(user.Policy || {})
  const [configuration, setConfiguration] = useState<Partial<UserConfiguration>>(user.Configuration || {})
  const savedPolicy = useRef(policy)
  const savedConfiguration = useRef(configuration)
  const [libraries, setLibraries] = useState<Library[]>([])
  const [devices, setDevices] = useState<Device[]>([])
  const [parentalRatings, setParentalRatings] = useState<ParentalRatingOption[]>([])
  const [globalSubtitleMode, setGlobalSubtitleMode] = useState<string | null>(null)
  const [newPw, setNewPw] = useState('')
  const [confirmPw, setConfirmPw] = useState('')
  const [clearingTracks, setClearingTracks] = useState(false)
  const [advancedTracksOpen, setAdvancedTracksOpen] = useState(() => {
    const audioOrder = user.Configuration?.LinlangAudioLanguageOrder
    const subtitleOrder = user.Configuration?.LinlangSubtitleLanguageOrder
    return (Array.isArray(audioOrder) && audioOrder.length > 0)
      || (Array.isArray(subtitleOrder) && subtitleOrder.length > 0)
  })
  const tabBodyRef = useRef<HTMLDivElement>(null)

  const isSelf = normalizeEntityId(user.Id) === normalizeEntityId(api.getCurrentUserId())

  useEffect(() => {
    let disposed = false
    void Promise.allSettled([
      api.getLibraries(),
      api.getDevices({ limit: 300 }),
      api.getParentalRatings(),
      api.getServerConfiguration(),
    ]).then(
      ([librariesResult, devicesResult, ratingsResult, serverConfigResult]) => {
        if (disposed) return
        const failures: string[] = []
        if (librariesResult.status === 'fulfilled') setLibraries(librariesResult.value.Items)
        else failures.push('媒体库')
        if (devicesResult.status === 'fulfilled') setDevices(devicesResult.value.Items)
        else failures.push('设备')
        if (ratingsResult.status === 'fulfilled') setParentalRatings(ratingsResult.value)
        else failures.push('分级')
        if (serverConfigResult.status === 'fulfilled') {
          const mode = serverConfigResult.value.PlaybackTrackPreferences?.SubtitleMode
          if (typeof mode === 'string' && mode.trim()) setGlobalSubtitleMode(mode.trim())
        }
        if (failures.length > 0) setErr(`加载失败：${failures.join('、')}`)
      },
    )
    return () => { disposed = true }
  }, [])

  function updatePolicy<K extends keyof UserPolicy>(key: K, value: UserPolicy[K]) {
    setPolicy(p => ({ ...p, [key]: value }))
  }

  function updateConfiguration<K extends keyof UserConfiguration>(key: K, value: UserConfiguration[K]) {
    setConfiguration(current => ({ ...current, [key]: value }))
  }

  function hasSavedCustomSubtitleMode() {
    return !!savedConfiguration.current.LinlangCustomSubtitleMode
      || (savedConfiguration.current.LinlangCustomSubtitleMode == null
        && !!globalSubtitleMode
        && !!savedConfiguration.current.SubtitleMode
        && savedConfiguration.current.SubtitleMode !== globalSubtitleMode)
  }

  function updateSubtitleMode(mode: string) {
    setConfiguration(current => {
      const next: Partial<UserConfiguration> = { ...current, SubtitleMode: mode }
      if (mode !== savedConfiguration.current.SubtitleMode || hasSavedCustomSubtitleMode()) {
        next.LinlangCustomSubtitleMode = true
      } else if (savedConfiguration.current.LinlangCustomSubtitleMode === undefined) {
        delete next.LinlangCustomSubtitleMode
      } else {
        next.LinlangCustomSubtitleMode = savedConfiguration.current.LinlangCustomSubtitleMode
      }
      return next
    })
  }

  function resetSubtitleMode() {
    setConfiguration(current => {
      const next: Partial<UserConfiguration> = { ...current }
      const fallbackMode = globalSubtitleMode || savedConfiguration.current.SubtitleMode
      if (fallbackMode) next.SubtitleMode = fallbackMode
      if (hasSavedCustomSubtitleMode()) {
        next.LinlangCustomSubtitleMode = false
      } else {
        delete next.LinlangCustomSubtitleMode
      }
      return next
    })
  }

  function setTrackOrderOverride(
    key: 'LinlangAudioLanguageOrder' | 'LinlangSubtitleLanguageOrder',
    next: string[] | null,
  ) {
    const normalized = next && next.length > 0 ? next : null
    const baseline = savedConfiguration.current[key]
    const baselineHadValue = Array.isArray(baseline) && baseline.length > 0
    setConfiguration(current => {
      if (normalized === null && !baselineHadValue && baseline === undefined) {
        const copy = { ...current }
        delete copy[key]
        return copy
      }
      return { ...current, [key]: normalized }
    })
  }

  async function handleClearTrackSelections() {
    if (clearingTracks || saving) return
    setClearingTracks(true)
    setErr('')
    try {
      await api.clearUserTrackSelections(user.Id, 'all')
      toast.success('已清空已记住的音轨与字幕选择')
      onSaved()
    } catch (ex) {
      const message = ex instanceof Error ? ex.message : '清空失败'
      setErr(message)
      toast.error(message)
    } finally {
      setClearingTracks(false)
    }
  }

  function updateLibraryAccess(libraryId: string, allowed: boolean) {
    setPolicy(current => {
      if (current.EnableAllFolders !== false) return current
      const next = new Set(current.EnabledFolders || [])
      if (allowed) next.add(libraryId)
      else next.delete(libraryId)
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

  function updateDeviceAccessById(identifier: string, allowed: boolean) {
    if (!identifier) return
    setPolicy(current => {
      if (current.EnableAllDevices !== false) return current
      const next = new Set(current.EnabledDevices || [])
      if (allowed) next.add(identifier)
      else next.delete(identifier)
      return { ...current, EnabledDevices: Array.from(next) }
    })
  }

  function updateDeviceAccess(device: Device, allowed: boolean) {
    updateDeviceAccessById(deviceIdentifier(device), allowed)
  }

  async function savePolicy(tab: 'access' | 'playback') {
    const patch = policyChanges(tab, savedPolicy.current, policy)
    if (!Object.keys(patch).length) return
    // The policy endpoint replaces the object. Merge this tab's edits into a fresh snapshot.
    const current = await api.getUser(user.Id)
    if (!current.Policy) throw new Error('无法读取当前用户权限')
    const { BlockedFolders, ...latest } = current.Policy
    await api.updateUserPolicy(user.Id, { ...latest, ...patch })
    savedPolicy.current = { ...savedPolicy.current, ...patch }
  }

  async function savePolicyOnly(successText: string) {
    if (saving) return
    setSaving(true)
    setErr('')
    try {
      await savePolicy('playback')
      toast.success(successText)
      onSaved()
    } catch (ex) {
      setErr(ex instanceof Error ? ex.message : '保存失败')
    } finally {
      setSaving(false)
    }
  }

  async function handleSaveProfile(e: FormEvent) {
    e.preventDefault()
    if (saving) return
    setSaving(true)
    setErr('')
    try {
      if (name !== savedName) {
        // Renaming requires Configuration. Never use the preferences tab's draft here.
        const current = await api.getUser(user.Id)
        if (!current.Configuration) throw new Error('无法读取当前用户配置')
        await api.updateUser(user.Id, { Name: name, Configuration: current.Configuration })
        setSavedName(name)
      }
      await savePolicy('access')
      if (isSelf) {
        await api.getUser(user.Id).catch(() => {})
        window.dispatchEvent(new Event('linlang:user-updated'))
      }
      toast.success('用户已更新')
      onSaved()
      const otherDrafts = Object.keys(changedFields(savedConfiguration.current, configuration)).length > 0
        || Object.keys(policyChanges('playback', savedPolicy.current, policy)).length > 0
        || newPw || confirmPw
      if (!otherDrafts) onClose()
    } catch (ex) {
      setErr(ex instanceof Error ? ex.message : '保存失败')
    } finally {
      setSaving(false)
    }
  }

  async function handleSavePreferences(e: FormEvent) {
    e.preventDefault()
    if (saving) return
    setSaving(true)
    setErr('')
    try {
      const patch = changedFields(savedConfiguration.current, configuration)
      if (Object.keys(patch).length) {
        await api.updateUserConfiguration(user.Id, patch)
        if (patch.LinlangCustomSubtitleMode === false || patch.LinlangCustomSubtitleMode === null) {
          const refreshed = await api.getUser(user.Id).catch(() => null)
          if (refreshed?.Configuration) {
            savedConfiguration.current = refreshed.Configuration
            setConfiguration(refreshed.Configuration)
          } else {
            const nextSaved = { ...configuration }
            delete nextSaved.LinlangCustomSubtitleMode
            savedConfiguration.current = nextSaved
            setConfiguration(nextSaved)
          }
        } else {
          savedConfiguration.current = configuration
        }
      }
      toast.success('播放偏好已保存')
      onSaved()
    } catch (ex) {
      setErr(ex instanceof Error ? ex.message : '保存失败')
    } finally {
      setSaving(false)
    }
  }

  async function handleSavePassword(e: FormEvent) {
    e.preventDefault()
    if (saving) return
    setErr('')
    if (newPw !== confirmPw) { setErr('两次密码不一致'); return }
    if (!newPw) { setErr('密码不能为空'); return }
    setSaving(true)
    try {
      await api.changePassword(user.Id, '', newPw)
      toast.success('密码已修改')
      setNewPw('')
      setConfirmPw('')
    } catch (ex) {
      setErr(ex instanceof Error ? ex.message : '修改失败')
    } finally {
      setSaving(false)
    }
  }

  const enabledDeviceIds = policy.EnabledDevices || []
  const enabledDeviceSet = new Set(enabledDeviceIds)
  const normalizedUserId = normalizeEntityId(user.Id)
  const userDevices = devices.filter(
    device =>
      normalizeEntityId(device.LastUserId) === normalizedUserId
      || enabledDeviceSet.has(deviceIdentifier(device)),
  )
  const knownDeviceIdentifiers = new Set(userDevices.map(deviceIdentifier).filter(Boolean))
  const orphanEnabledDevices = enabledDeviceIds.filter(id => id && !knownDeviceIdentifiers.has(id))
  const userAudioOrder = Array.isArray(configuration.LinlangAudioLanguageOrder)
    ? configuration.LinlangAudioLanguageOrder
    : []
  const userSubtitleOrder = Array.isArray(configuration.LinlangSubtitleLanguageOrder)
    ? configuration.LinlangSubtitleLanguageOrder
    : []
  const hasTrackOrderOverrides = userAudioOrder.length > 0 || userSubtitleOrder.length > 0
  const isCustomSubtitleMode = !!configuration.LinlangCustomSubtitleMode
    || (configuration.LinlangCustomSubtitleMode == null
      && !!globalSubtitleMode
      && !!configuration.SubtitleMode
      && configuration.SubtitleMode !== globalSubtitleMode)
  const pendingSubtitleModeReset = configuration.LinlangCustomSubtitleMode === false
    && hasSavedCustomSubtitleMode()

  return (
    <Dialog open onOpenChange={open => { if (!open && !saving) onClose() }}>
      <DialogContent className="w-[min(640px,calc(100vw-32px))] h-[min(640px,86vh)] p-0 flex flex-col overflow-hidden">
        <div className="flex items-center gap-3 px-6 pt-5 pb-4 border-b border-line shrink-0">
          <UserAvatar user={user} size={40} />
          <div className="min-w-0">
            <DialogHeader className="mb-0">
              <DialogTitle>{savedName}</DialogTitle>
            </DialogHeader>
            <div className="text-xs text-ink-faint">
              {policy.IsAdministrator ? '管理员' : '普通用户'}
            </div>
          </div>
        </div>

        <Tabs
          defaultValue="access"
          onValueChange={() => { if (tabBodyRef.current) tabBodyRef.current.scrollTop = 0 }}
          className="flex min-h-0 flex-1 flex-col"
        >
          <div className="px-6 border-b border-line shrink-0 bg-surface">
            <TabsList className="border-b-0">
              <TabsTrigger value="access">权限</TabsTrigger>
              <TabsTrigger value="libraries">显示顺序</TabsTrigger>
              <TabsTrigger value="playback">播放与限制</TabsTrigger>
              <TabsTrigger value="preferences">偏好</TabsTrigger>
              <TabsTrigger value="password">密码</TabsTrigger>
            </TabsList>
          </div>

          <div ref={tabBodyRef} inert={saving} className="flex-1 overflow-y-auto px-6 py-5">
            {err && <AlertBanner tone="error">{err}</AlertBanner>}

            <TabsContent value="access">
              <form onSubmit={handleSaveProfile} className="space-y-4">
                <Field label="用户名">
                  <Input value={name} onChange={e => setName(e.target.value)} required />
                </Field>

                <div className="rounded-xl border border-line bg-canvas/40 px-4 py-1">
                  <SwitchRow
                    label="管理员权限"
                    hint={isSelf ? '无法移除当前登录账户的管理员权限' : undefined}
                    disabled={isSelf}
                    checked={!!policy.IsAdministrator}
                    onCheckedChange={v => updatePolicy('IsAdministrator', v)}
                  />
                  <SwitchRow
                    label="启用账户"
                    hint={isSelf ? '无法禁用当前登录账户' : undefined}
                    disabled={isSelf}
                    checked={!policy.IsDisabled}
                    onCheckedChange={v => updatePolicy('IsDisabled', !v)}
                  />
                  <SwitchRow
                    label="在登录页显示"
                    checked={!policy.IsHidden}
                    onCheckedChange={v => updatePolicy('IsHidden', !v)}
                  />
                </div>

                <div className="rounded-xl border border-line bg-canvas/40 p-4 space-y-3">
                  <SwitchRow
                    label="访问全部媒体库"
                    checked={policy.EnableAllFolders !== false}
                    onCheckedChange={v => updatePolicy('EnableAllFolders', v)}
                  />
                  {policy.EnableAllFolders === false && (
                    <div className="grid grid-cols-1 sm:grid-cols-2 gap-2 pt-1">
                      {libraries.map(library => (
                        <label key={library.Id} className="flex items-center gap-2 text-[13px] text-ink cursor-pointer">
                          <input
                            type="checkbox"
                            className="h-4 w-4 accent-sky-500"
                            checked={canAccessLibrary(library.Guid || library.Id)}
                            onChange={e => updateLibraryAccess(library.Guid || library.Id, e.target.checked)}
                          />
                          <span className="truncate">{library.Name}</span>
                        </label>
                      ))}
                    </div>
                  )}
                </div>

                <DialogFooter>
                  <Button type="button" variant="ghost" disabled={saving} onClick={onClose}>取消</Button>
                  <Button type="submit" variant="primary" disabled={saving}>
                    {saving ? '保存中...' : '保存'}
                  </Button>
                </DialogFooter>
              </form>
            </TabsContent>

            <TabsContent value="libraries">
              <LibraryDisplayPreferencesEditor userId={user.Id} onSaved={onSaved} />
            </TabsContent>

            <TabsContent value="playback" className="space-y-4">
              <div className="rounded-xl border border-line bg-canvas/40 px-4 py-1">
                <SwitchRow
                  label="允许下载媒体"
                  checked={policy.EnableContentDownloading !== false}
                  onCheckedChange={v => updatePolicy('EnableContentDownloading', v)}
                />
                <SwitchRow
                  label="允许视频转码"
                  checked={policy.EnableVideoPlaybackTranscoding !== false}
                  onCheckedChange={v => updatePolicy('EnableVideoPlaybackTranscoding', v)}
                />
              </div>

              <Field label="家长控制最高分级">
                <Select
                  value={policy.MaxParentalRating == null ? '' : String(policy.MaxParentalRating)}
                  onValueChange={v => updatePolicy('MaxParentalRating', v === '' ? null : Number(v))}
                  options={[
                    { value: '', label: '不限制' },
                    { value: '0', label: '仅未分级' },
                    ...parentalRatings.map(rating => ({ value: String(rating.Value), label: rating.Name })),
                  ]}
                />
              </Field>

              <div className="rounded-xl border border-line bg-canvas/40 p-4 space-y-3">
                <SwitchRow
                  label="允许所有设备登录"
                  checked={policy.EnableAllDevices !== false}
                  onCheckedChange={v => updatePolicy('EnableAllDevices', v)}
                />
                {policy.EnableAllDevices === false && (
                  <div className="space-y-2 pt-1">
                    {userDevices.length === 0 && orphanEnabledDevices.length === 0 ? (
                      <div className="text-xs text-ink-faint">暂无已注册设备</div>
                    ) : (
                      <>
                        {userDevices.map(device => (
                          <label key={device.Id} className="flex items-center gap-2 text-[13px] text-ink cursor-pointer">
                            <input
                              type="checkbox"
                              className="h-4 w-4 accent-sky-500"
                              checked={canAccessDevice(device)}
                              disabled={!deviceIdentifier(device)}
                              onChange={e => updateDeviceAccess(device, e.target.checked)}
                            />
                            <span className="truncate">{device.Name || device.AppName || '未命名设备'}</span>
                          </label>
                        ))}
                        {orphanEnabledDevices.map(identifier => (
                          <label key={identifier} className="flex items-center gap-2 text-[13px] text-ink-muted cursor-pointer">
                            <input
                              type="checkbox"
                              className="h-4 w-4 accent-sky-500"
                              checked
                              onChange={e => updateDeviceAccessById(identifier, e.target.checked)}
                            />
                            <span className="truncate font-mono text-xs">{identifier}</span>
                          </label>
                        ))}
                      </>
                    )}
                  </div>
                )}
              </div>

              <DialogFooter>
                <Button type="button" variant="ghost" disabled={saving} onClick={onClose}>关闭</Button>
                <Button variant="primary" disabled={saving} onClick={() => void savePolicyOnly('限制已保存')}>
                  {saving ? '保存中...' : '保存'}
                </Button>
              </DialogFooter>
            </TabsContent>

            <TabsContent value="preferences">
              <form onSubmit={handleSavePreferences} className="space-y-4">
                <div className="grid grid-cols-1 sm:grid-cols-2 gap-4">
                  <Field label="首选音频语言">
                    <Select
                      value={configuration.AudioLanguagePreference || ''}
                      onValueChange={v => updateConfiguration('AudioLanguagePreference', v)}
                      options={[
                        { value: '', label: '不指定' },
                        { value: 'zho', label: '中文' },
                        { value: 'eng', label: 'English' },
                        { value: 'jpn', label: '日本語' },
                        { value: 'kor', label: '한국어' },
                      ]}
                    />
                  </Field>
                  <Field label="首选字幕语言">
                    <Select
                      value={configuration.SubtitleLanguagePreference || ''}
                      onValueChange={v => updateConfiguration('SubtitleLanguagePreference', v)}
                      options={[
                        { value: '', label: '不指定' },
                        { value: 'zho', label: '中文' },
                        { value: 'eng', label: 'English' },
                        { value: 'jpn', label: '日本語' },
                        { value: 'kor', label: '한국어' },
                      ]}
                    />
                  </Field>
                </div>

                <div className="grid grid-cols-1 sm:grid-cols-2 gap-4">
                  <div className="space-y-1.5">
                    <div className="flex items-center justify-between gap-2">
                      <label className="text-[13px] font-medium text-ink">字幕模式</label>
                      {isCustomSubtitleMode && (
                        <Button
                          type="button"
                          variant="link"
                          size="sm"
                          className="h-auto px-1 py-0 leading-none"
                          disabled={saving}
                          onClick={resetSubtitleMode}
                        >
                          重置为继承全局
                        </Button>
                      )}
                    </div>
                    <Select
                      value={configuration.SubtitleMode || 'Default'}
                      onValueChange={updateSubtitleMode}
                      options={[
                        { value: 'Default', label: '默认' },
                        { value: 'Smart', label: '智能' },
                        { value: 'Always', label: '始终显示' },
                        { value: 'OnlyForced', label: '仅强制字幕' },
                        { value: 'HearingImpaired', label: '听障字幕' },
                        { value: 'None', label: '关闭' },
                      ]}
                    />
                    {pendingSubtitleModeReset && (
                      <p className="text-xs leading-snug text-ink-faint">保存后恢复继承全局默认</p>
                    )}
                  </div>
                  <Field label="恢复播放回退（秒）">
                    <Input
                      type="number"
                      min={0}
                      max={300}
                      value={configuration.ResumeRewindSeconds ?? 0}
                      onChange={e => updateConfiguration('ResumeRewindSeconds', Number(e.target.value))}
                    />
                  </Field>
                </div>

                <div className="rounded-xl border border-line bg-canvas/40 px-4 py-1">
                  <SwitchRow
                    label="优先默认音轨"
                    checked={!!configuration.PlayDefaultAudioTrack}
                    onCheckedChange={v => updateConfiguration('PlayDefaultAudioTrack', v)}
                  />
                  <SwitchRow
                    label="记住音轨选择"
                    checked={!!configuration.RememberAudioSelections}
                    onCheckedChange={v => updateConfiguration('RememberAudioSelections', v)}
                  />
                  <SwitchRow
                    label="记住字幕选择"
                    checked={!!configuration.RememberSubtitleSelections}
                    onCheckedChange={v => updateConfiguration('RememberSubtitleSelections', v)}
                  />
                  <div className="flex flex-wrap items-center justify-between gap-3 py-3 border-b border-line">
                    <div className="min-w-0 flex-1">
                      <div className="text-[13px] font-medium text-ink">已记住的轨道选择</div>
                      <div className="mt-0.5 text-xs leading-snug text-ink-faint">
                        重置跨剧集自动记住的音轨与字幕选择，下次播放将按优先级重新匹配
                      </div>
                    </div>
                    <Button
                      type="button"
                      variant="secondary"
                      size="sm"
                      disabled={saving || clearingTracks}
                      onClick={() => void handleClearTrackSelections()}
                    >
                      <RotateCcw className="h-3.5 w-3.5" />
                      {clearingTracks ? '清空中...' : '清空已记住的音轨与字幕选择'}
                    </Button>
                  </div>
                  <SwitchRow
                    label="自动播放下一集"
                    checked={!!configuration.EnableNextEpisodeAutoPlay}
                    onCheckedChange={v => updateConfiguration('EnableNextEpisodeAutoPlay', v)}
                  />
                </div>

                <div className="rounded-xl border border-line bg-canvas/40 overflow-hidden">
                  <button
                    type="button"
                    aria-expanded={advancedTracksOpen}
                    onClick={() => setAdvancedTracksOpen(open => !open)}
                    className="flex w-full items-center justify-between gap-3 px-4 py-3 text-left transition-colors hover:bg-subtle/60"
                  >
                    <div className="flex items-center gap-2 min-w-0">
                      {advancedTracksOpen ? (
                        <ChevronDown className="h-4 w-4 shrink-0 text-ink-muted" />
                      ) : (
                        <ChevronRight className="h-4 w-4 shrink-0 text-ink-muted" />
                      )}
                      <span className="text-[13.5px] font-medium text-ink truncate">
                        高级精细覆盖（留空则继承全服默认）
                      </span>
                    </div>
                    <Badge tone={hasTrackOrderOverrides ? 'accent' : 'neutral'}>
                      {hasTrackOrderOverrides ? '已自定义' : '继承全局'}
                    </Badge>
                  </button>

                  {advancedTracksOpen && (
                    <div className="border-t border-line px-4 py-4 space-y-4">
                      <p className="text-xs leading-snug text-ink-muted">
                        为此用户单独指定音轨与字幕语言优先级；留空或点击“重置为继承全局”并保存后，将恢复继承全服默认设置。
                      </p>

                      <div className="space-y-1.5">
                        <div className="flex items-center justify-between gap-2">
                          <label className="text-[13px] font-medium text-ink">音轨语言优先级</label>
                          {userAudioOrder.length > 0 && (
                            <Button
                              type="button"
                              variant="link"
                              size="sm"
                              disabled={saving}
                              onClick={() => setTrackOrderOverride('LinlangAudioLanguageOrder', null)}
                            >
                              重置为继承全局
                            </Button>
                          )}
                        </div>
                        <OrderedTrackTokenList
                          value={userAudioOrder}
                          onChange={next => setTrackOrderOverride('LinlangAudioLanguageOrder', next)}
                          options={AUDIO_TRACK_OPTIONS}
                          emptyHint="未自定义，继承全局默认"
                          addPlaceholder="添加音轨语言..."
                          disabled={saving}
                        />
                      </div>

                      <div className="space-y-1.5">
                        <div className="flex items-center justify-between gap-2">
                          <label className="text-[13px] font-medium text-ink">字幕语言优先级</label>
                          {userSubtitleOrder.length > 0 && (
                            <Button
                              type="button"
                              variant="link"
                              size="sm"
                              disabled={saving}
                              onClick={() => setTrackOrderOverride('LinlangSubtitleLanguageOrder', null)}
                            >
                              重置为继承全局
                            </Button>
                          )}
                        </div>
                        <OrderedTrackTokenList
                          value={userSubtitleOrder}
                          onChange={next => setTrackOrderOverride('LinlangSubtitleLanguageOrder', next)}
                          options={SUBTITLE_TRACK_OPTIONS}
                          emptyHint="未自定义，继承全局默认"
                          addPlaceholder="添加字幕语言..."
                          disabled={saving}
                        />
                      </div>
                    </div>
                  )}
                </div>

                <DialogFooter>
                  <Button type="button" variant="ghost" disabled={saving} onClick={onClose}>关闭</Button>
                  <Button type="submit" variant="primary" disabled={saving}>
                    {saving ? '保存中...' : '保存'}
                  </Button>
                </DialogFooter>
              </form>
            </TabsContent>

            <TabsContent value="password">
              <form onSubmit={handleSavePassword} className="space-y-4">
                <Field label="新密码">
                  <Input
                    type="password"
                    value={newPw}
                    onChange={e => setNewPw(e.target.value)}
                    autoComplete="new-password"
                    required
                  />
                </Field>
                <Field label="确认新密码">
                  <Input
                    type="password"
                    value={confirmPw}
                    onChange={e => setConfirmPw(e.target.value)}
                    autoComplete="new-password"
                    required
                  />
                </Field>
                <DialogFooter>
                  <Button type="button" variant="ghost" disabled={saving} onClick={onClose}>取消</Button>
                  <Button type="submit" variant="primary" disabled={saving}>
                    {saving ? '保存中...' : '修改密码'}
                  </Button>
                </DialogFooter>
              </form>
            </TabsContent>
          </div>
        </Tabs>
      </DialogContent>
    </Dialog>
  )
}

function NewUserModal({ onClose, onCreated }: { onClose: () => void; onCreated: () => void }) {
  const { toast } = useFeedback()
  const [name, setName] = useState('')
  const [password, setPassword] = useState('')
  const [confirmPw, setConfirmPw] = useState('')
  const [creating, setCreating] = useState(false)
  const [err, setErr] = useState('')

  async function handleCreate(e: FormEvent) {
    e.preventDefault()
    if (creating) return
    setErr('')
    if (password !== confirmPw) { setErr('两次密码不一致'); return }
    setCreating(true)
    try {
      await api.createUser(name.trim(), password)
      toast.success('用户已创建')
      onCreated()
      onClose()
    } catch (ex) {
      setErr(ex instanceof Error ? ex.message : '创建失败')
    } finally {
      setCreating(false)
    }
  }

  return (
    <Dialog open onOpenChange={open => { if (!open && !creating) onClose() }}>
      <DialogContent className="w-[min(420px,calc(100vw-32px))]">
        <DialogHeader>
          <DialogTitle>新建用户</DialogTitle>
        </DialogHeader>
        <form onSubmit={handleCreate} className="space-y-4">
          {err && <AlertBanner tone="error">{err}</AlertBanner>}
          <Field label="用户名">
            <Input value={name} onChange={e => setName(e.target.value)} required autoFocus />
          </Field>
          <Field label="密码">
            <Input type="password" value={password} onChange={e => setPassword(e.target.value)} autoComplete="new-password" />
          </Field>
          <Field label="确认密码">
            <Input type="password" value={confirmPw} onChange={e => setConfirmPw(e.target.value)} autoComplete="new-password" />
          </Field>
          <DialogFooter>
            <Button type="button" variant="ghost" disabled={creating} onClick={onClose}>取消</Button>
            <Button type="submit" variant="primary" disabled={creating || !name.trim()}>
              {creating ? '创建中...' : '创建'}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  )
}

export default function UsersPage() {
  const { confirmDelete, toast } = useFeedback()
  const { items: users, total, page, loading, hasLoaded, error, load } = useCachedPage({
    cacheKey: USERS_CACHE_KEY,
    fetchPage: api.getUsers,
    fallbackItems: false,
  })
  const editorGeneration = useRef(0)
  const [editor, setEditor] = useState<{ generation: number; user?: User } | null>(null)
  const navigate = useNavigate()
  function openEditor(user?: User) {
    setEditor({ generation: ++editorGeneration.current, user })
  }

  function closeEditor() {
    setEditor(current => current?.generation === editor?.generation ? null : current)
  }

  const currentUserIdNorm = normalizeEntityId(api.getCurrentUserId())

  async function handleDelete(user: User) {
    if (normalizeEntityId(user.Id) === currentUserIdNorm) {
      toast.error('无法删除当前登录账户')
      return
    }
    return confirmDelete({
      title: `删除用户「${user.Name}」`,
      description: '将永久删除该用户及其观看记录，不可恢复。',
      remove: () => api.deleteUser(user.Id),
      onSuccess: () => {
        toast.success('已删除用户')
        const nextPage = users.length === 1 && page > 0 ? page - 1 : page
        load(nextPage)
      },
    })
  }

  return (
    <div>
      <PageHeader
        title="用户"
        count={total}
        actions={
          <>
            <Button variant="secondary" onClick={() => navigate('/emby-migration')}>
              <Download className="h-4 w-4" />
              从 Emby 迁移
            </Button>
            <Button variant="primary" onClick={() => openEditor()}>
              <Plus className="h-4 w-4" />
              新建用户
            </Button>
          </>
        }
      />

      {error && <AlertBanner tone="error">{error}</AlertBanner>}

      {loading && !hasLoaded ? (
        <LoadingState />
      ) : users.length === 0 ? (
        <Card>
          <EmptyState icon={<UserRound className="h-5 w-5" />} title="暂无用户" />
        </Card>
      ) : (
        <Card className={cn('divide-y divide-line overflow-hidden transition-opacity duration-150', loading && 'opacity-60 pointer-events-none')}>
          {users.map(user => {
            const isAdmin = user.Policy?.IsAdministrator
            const isDisabled = user.Policy?.IsDisabled
            const isSelf = normalizeEntityId(user.Id) === currentUserIdNorm
            return (
              <div key={user.Id} className="flex items-center gap-3.5 px-4 py-3 transition-colors hover:bg-subtle/60">
                <UserAvatar user={user} />
                <div className="min-w-0 flex-1">
                  <div className="flex items-center gap-2 flex-wrap">
                    <span className="text-sm font-medium text-ink truncate">{user.Name}</span>
                    {isAdmin && <Badge tone="accent">管理员</Badge>}
                    {isDisabled && <Badge tone="danger">已禁用</Badge>}
                  </div>
                  <div className="mt-0.5 text-xs text-ink-faint">
                    {user.LastActivityDate
                      ? `活跃于 ${new Date(user.LastActivityDate).toLocaleDateString('zh-CN')}`
                      : user.LastLoginDate
                        ? `登录于 ${new Date(user.LastLoginDate).toLocaleDateString('zh-CN')}`
                        : '从未登录'}
                  </div>
                </div>
                <div className="flex items-center gap-1 shrink-0">
                  <Button variant="ghost" size="sm" onClick={() => openEditor(user)}>
                    <Pencil className="h-3.5 w-3.5" />
                    编辑
                  </Button>
                  <DeleteIconButton
                    title={isSelf ? '无法删除当前登录账户' : '删除'}
                    disabled={isSelf}
                    onClick={() => void handleDelete(user)}
                  />
                </div>
              </div>
            )
          })}
        </Card>
      )}

      <Pagination page={page} totalPages={Math.ceil(total / PAGE_SIZE)} total={total} disabled={loading} onChange={load} />

      {editor && (editor.user ? (
        <EditUserModal key={editor.generation} user={editor.user} onClose={closeEditor} onSaved={() => load(page)} />
      ) : (
        <NewUserModal key={editor.generation} onClose={closeEditor} onCreated={() => load(page)} />
      ))}
    </div>
  )
}
