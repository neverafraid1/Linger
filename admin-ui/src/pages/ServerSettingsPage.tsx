import { type ChangeEvent, type FormEvent, useEffect, useRef, useState } from 'react'
import {
  Check,
  Copy,
  Cpu,
  Database,
  Download,
  Gauge,
  HardDrive,
  KeyRound,
  Languages,
  Network,
  Power,
  RotateCcw,
  RotateCw,
  Server,
  ShieldAlert,
  SlidersHorizontal,
  Upload,
} from 'lucide-react'
import {
  api,
  type BackupListResponse,
  type LocalizationCountry,
  type LocalizationOption,
  type PlaybackTrackPreferences,
  type ServerConfiguration,
  type SystemInfo,
} from '../api'
import { copyText } from '../clipboard'
import { useFeedback } from '../components/Feedback'
import {
  AUDIO_TRACK_OPTIONS,
  DEFAULT_PLAYBACK_TRACK_PREFERENCES,
  normalizePlaybackTrackPreferences,
  OrderedTrackTokenList,
  playbackTrackPreferencesEqual,
  SUBTITLE_MODE_OPTIONS,
  SUBTITLE_TRACK_OPTIONS,
} from '../components/TrackPreferenceEditor'
import { Button } from '../components/ui/button'
import { Field, Input, NumericInput } from '../components/ui/input'
import { AlertBanner, Badge, LoadingState, PageHeader, SectionCard, SectionNav } from '../components/ui/primitives'
import { Select } from '../components/ui/select'
import { SwitchRow } from '../components/ui/switch'
import { formatBytes } from '../lib/format'
import {
  clearViewCache,
  deleteCachedView,
  getCachedView,
  invalidateDashboardCache,
  setCachedView,
} from '../lib/viewCache'
import { cn } from '../lib/utils'

const SETTINGS_CACHE_KEY = 'page:settings'

interface SettingsSnapshot {
  sysInfo: SystemInfo
  cfg: ServerConfiguration
  metadataLanguages: LocalizationOption[]
  metadataCountries: LocalizationCountry[]
}

type NumericSettingKey =
  | 'LogFileRetentionDays' | 'ScanDeleteProtectMinItems' | 'ScanDeleteProtectMaxRatioPercent'
  | 'MaxConcurrentTranscodes' | 'ImageRenderConcurrency' | 'ItemDetailCacheLimit'
  | 'ItemDtoConcurrency' | 'PasswordVerificationConcurrency'

type SettingsDraft = Partial<Pick<ServerConfiguration,
  | NumericSettingKey | 'ServerName' | 'LogLevel' | 'PreferredMetadataLanguage' | 'MetadataCountryCode'
  | 'DatabaseMaxConnections' | 'HardwareAcceleration' | 'AllowHwTranscodeSoftwareFallback' | 'EnableSubtitleExtraction' | 'EnableOnTheFlyAttachmentExtraction'
  | 'PlaybackTrackPreferences'
  | 'EnableLanDiscovery' | 'LanDiscoveryAdvertiseUrl'
  | 'OpenSubtitlesUsername' | 'HttpProxy'
>>

type CredentialKey =
  | 'TmdbApiKey'
  | 'TvdbApiKey'
  | 'FanartApiKey'
  | 'BangumiAccessToken'
  | 'OpenSubtitlesApiKey'
  | 'OpenSubtitlesPassword'
type CredentialDraft = Partial<Record<CredentialKey, string>>

function removeSavedFields<T extends object>(current: T, submitted: T): T {
  const next = { ...current }
  for (const key of Object.keys(submitted) as (keyof T)[]) {
    if (current[key] === submitted[key]) delete next[key]
  }
  return next
}

type SettingsSection = 'general' | 'transcode' | 'scan-network' | 'metadata' | 'advanced' | 'backup'

const SECTIONS: Array<{ id: SettingsSection; label: string; icon: typeof Server }> = [
  { id: 'general', label: '常规', icon: SlidersHorizontal },
  { id: 'transcode', label: '播放与转码', icon: Cpu },
  { id: 'scan-network', label: '扫描与网络', icon: Network },
  { id: 'metadata', label: '元数据与字幕', icon: KeyRound },
  { id: 'advanced', label: '高级设置', icon: Gauge },
  { id: 'backup', label: '备份与恢复', icon: HardDrive },
]

function InfoRow({ label, value, mono, copyable }: {
  label: string
  value: string
  mono?: boolean
  copyable?: boolean
}) {
  const [copied, setCopied] = useState(false)
  const { toast } = useFeedback()

  async function handleCopy() {
    try {
      await copyText(value)
      setCopied(true)
      toast.success('已复制')
      window.setTimeout(() => setCopied(false), 1500)
    } catch {
      toast.error('复制失败')
    }
  }

  return (
    <div className="flex flex-col sm:flex-row sm:items-center justify-between gap-1.5 sm:gap-4 border-b border-line py-2.5 last:border-b-0 text-[13px]">
      <span className="text-ink-muted shrink-0">{label}</span>
      <div className="flex items-center gap-2 min-w-0 sm:justify-end">
        <span className={cn('text-ink font-medium break-all sm:text-right', mono && 'font-mono text-xs')}>
          {value}
        </span>
        {copyable && (
          <Button variant="ghost" size="icon-sm" title="复制" aria-label="复制" onClick={() => void handleCopy()}>
            {copied ? <Check className="h-3.5 w-3.5 text-success" /> : <Copy className="h-3.5 w-3.5" />}
          </Button>
        )}
      </div>
    </div>
  )
}

function CredentialField({
  label,
  configured,
  value,
  placeholder,
  hint,
  autoComplete = 'off',
  disabled,
  onChange,
  onClear,
}: {
  label: string
  configured?: boolean
  value: string
  placeholder: string
  hint?: string
  autoComplete?: string
  disabled?: boolean
  onChange: (value: string) => void
  onClear: () => void
}) {
  return (
    <div className="space-y-1.5">
      <div className="flex items-center justify-between gap-2">
        <label className="text-[13px] font-medium text-ink">{label}</label>
        <div className="flex items-center gap-2">
          <Badge tone={configured ? 'success' : 'neutral'}>
            {configured ? '已配置' : '未配置'}
          </Badge>
          {configured && (
            <Button variant="link" size="sm" disabled={disabled} onClick={onClear}>
              清除
            </Button>
          )}
        </div>
      </div>
      <Input
        type="password"
        value={value}
        onChange={event => onChange(event.target.value)}
        placeholder={configured ? '输入新值以替换' : placeholder}
        autoComplete={autoComplete}
      />
      {hint && <p className="text-xs leading-snug text-ink-faint">{hint}</p>}
    </div>
  )
}

export default function ServerSettingsPage() {
  const { toast, confirm } = useFeedback()
  const cached = getCachedView<SettingsSnapshot>(SETTINGS_CACHE_KEY)
  const [section, setSection] = useState<SettingsSection>('general')
  const [sysInfo, setSysInfo] = useState<SystemInfo | null>(() => cached?.sysInfo || null)
  const [serverCfg, setServerCfg] = useState<ServerConfiguration | null>(() => cached?.cfg || null)
  const [draft, setDraft] = useState<SettingsDraft>({})
  const [credentials, setCredentials] = useState<CredentialDraft>({})
  const hasChanges = Object.keys(draft).length > 0 || Object.keys(credentials).length > 0
  const [loading, setLoading] = useState(!cached)
  const [error, setError] = useState('')
  const [saving, setSaving] = useState(false)

  const [metadataLanguages, setMetadataLanguages] = useState<LocalizationOption[]>(() => cached?.metadataLanguages || [])
  const [metadataCountries, setMetadataCountries] = useState<LocalizationCountry[]>(() => cached?.metadataCountries || [])
  const [serverControlBusy, setServerControlBusy] = useState(false)
  const [backups, setBackups] = useState<BackupListResponse | null>(null)
  const [backupBusy, setBackupBusy] = useState(false)
  const [downloadingBackup, setDownloadingBackup] = useState<string | null>(null)
  const loadSeqRef = useRef(0)
  const editVersionRef = useRef(0)
  const restoringBackupRef = useRef(false)

  async function load(options?: { force?: boolean }) {
    const seq = ++loadSeqRef.current
    const editVersionAtStart = editVersionRef.current
    setLoading(true)
    setError('')
    try {
      const [info, configuration, providers, languages, countries] = await Promise.all([
        api.getSystemInfo(),
        api.getServerConfiguration(),
        api.getMetadataProviderSettings(),
        api.getLocalizationOptions().catch(() => []),
        api.getLocalizationCountries().catch(() => []),
      ])
      if (seq !== loadSeqRef.current) return
      const snapshot: ServerConfiguration = { ...configuration, ...providers }
      setSysInfo(info)
      setMetadataLanguages(languages)
      setMetadataCountries(countries)
      setCachedView<SettingsSnapshot>(SETTINGS_CACHE_KEY, {
        sysInfo: info,
        cfg: snapshot,
        metadataLanguages: languages,
        metadataCountries: countries,
      })
      setServerCfg(current => {
        if (!current || options?.force || editVersionRef.current === editVersionAtStart) {
          return snapshot
        }
        return current
      })
    } catch (reason) {
      if (seq === loadSeqRef.current) {
        setError(reason instanceof Error ? reason.message : '加载失败')
      }
    } finally {
      if (seq === loadSeqRef.current) setLoading(false)
    }
  }

  useEffect(() => {
    void load()
    return () => { loadSeqRef.current += 1 }
  }, [])

  const isBackupRunning = Boolean(backups?.Status.Running)
  const isRestoreOperation = backups?.Status.Operation === 'restore'
  if (isBackupRunning && isRestoreOperation) {
    restoringBackupRef.current = true
  }

  useEffect(() => {
    if (section !== 'backup') return
    let disposed = false
    api.getBackups()
      .then(response => {
        if (!disposed) setBackups(response)
      })
      .catch(reason => {
        if (!disposed) setError(reason instanceof Error ? reason.message : '无法读取备份状态')
      })
    return () => { disposed = true }
  }, [section])

  useEffect(() => {
    if (section !== 'backup' || !isBackupRunning) return
    let disposed = false
    let timer: number | undefined
    let consecutiveFailures = 0
    let sawRestartDisconnect = false
    const MAX_RESTART_POLL_RETRIES = 30
    const poll = async () => {
      try {
        const response = await api.getBackups()
        if (disposed) return
        consecutiveFailures = 0
        setError('')
        setBackups(response)
        if (response.Status.Running) {
          if (response.Status.Operation === 'restore') {
            restoringBackupRef.current = true
          }
          timer = window.setTimeout(() => void poll(), 1500)
        } else if (
          restoringBackupRef.current ||
          sawRestartDisconnect ||
          response.Status.Operation === 'restore'
        ) {
          restoringBackupRef.current = false
          clearViewCache()
          editVersionRef.current += 1
          setDraft({})
          setCredentials({})
          await load({ force: true })
        }
      } catch (reason) {
        if (disposed) return
        consecutiveFailures += 1
        sawRestartDisconnect = true
        if (consecutiveFailures <= MAX_RESTART_POLL_RETRIES) {
          // Restore closes the pool and restarts the server; keep polling until
          // the restarted process comes back online.
          timer = window.setTimeout(() => void poll(), 2000)
        } else {
          restoringBackupRef.current = false
          setError(reason instanceof Error ? reason.message : '无法读取备份状态')
          setBackups(current => (current ? { ...current, Status: { ...current.Status, Running: false } } : current))
        }
      }
    }
    timer = window.setTimeout(() => void poll(), 1500)
    return () => {
      disposed = true
      if (timer) window.clearTimeout(timer)
    }
  }, [section, isBackupRunning])

  function update<K extends keyof SettingsDraft>(key: K, value: SettingsDraft[K]) {
    editVersionRef.current += 1
    setDraft(current => {
      const next = { ...current, [key]: value }
      // While a save is in flight the previous server value can itself be a new edit.
      if (!saving && value === serverCfg?.[key]) delete next[key]
      return next
    })
  }

  function updateTrackPreferences(
    updater: (current: PlaybackTrackPreferences) => PlaybackTrackPreferences,
  ) {
    editVersionRef.current += 1
    setDraft(current => {
      const base = normalizePlaybackTrackPreferences(serverCfg?.PlaybackTrackPreferences)
      const currentPrefs = current.PlaybackTrackPreferences
        ? normalizePlaybackTrackPreferences(current.PlaybackTrackPreferences)
        : base
      const nextPrefs = updater(currentPrefs)
      const next: SettingsDraft = { ...current, PlaybackTrackPreferences: nextPrefs }
      if (!saving && playbackTrackPreferencesEqual(nextPrefs, base)) {
        delete next.PlaybackTrackPreferences
      }
      return next
    })
  }

  function updateCredential(key: CredentialKey, value: string) {
    editVersionRef.current += 1
    setCredentials(current => {
      const next = { ...current }
      if (value) next[key] = value
      else delete next[key]
      return next
    })
  }

  async function handleSave(event: FormEvent) {
    event.preventDefault()
    if (!serverCfg || saving || !hasChanges) return
    const submitted = { ...draft }
    const submittedCredentials = { ...credentials }
    if (Object.values(submittedCredentials).some(value => !value.trim() || value.includes('***'))) {
      toast.error('请填写有效凭据，留空可保留原值')
      return
    }
    const editVersionAtSubmit = editVersionRef.current
    loadSeqRef.current += 1
    setLoading(false)
    setSaving(true)
    setError('')
    try {
      await api.updateServerConfiguration({ ...submitted, ...submittedCredentials })
      deleteCachedView(SETTINGS_CACHE_KEY)
      if ('ServerName' in submitted) {
        invalidateDashboardCache()
      }
      setServerCfg(current => current && { ...current, ...submitted })
      setDraft(current =>
        editVersionRef.current === editVersionAtSubmit ? {} : removeSavedFields(current, submitted),
      )
      setCredentials(current =>
        editVersionRef.current === editVersionAtSubmit
          ? {}
          : removeSavedFields(current, submittedCredentials),
      )
      toast.success('设置已保存')
      await load({ force: editVersionRef.current === editVersionAtSubmit })
    } catch (reason) {
      toast.error(reason instanceof Error ? reason.message : '保存失败')
    } finally {
      setSaving(false)
    }
  }

  async function clearProviderKey(provider: CredentialKey, label: string) {
    const ok = await confirm({
      title: `清除 ${label} 凭据`,
      confirmLabel: '清除',
      danger: true,
    })
    if (!ok) return
    const submitted = { [provider]: credentials[provider] }
    const editVersionAtSubmit = editVersionRef.current
    loadSeqRef.current += 1
    setLoading(false)
    setSaving(true)
    try {
      await api.updateServerConfiguration({ [provider]: '' })
      deleteCachedView(SETTINGS_CACHE_KEY)
      setCredentials(current => removeSavedFields(current, submitted))
      toast.success('已清除凭据')
      await load({ force: editVersionRef.current === editVersionAtSubmit })
    } catch (reason) {
      toast.error(reason instanceof Error ? reason.message : '操作失败')
    } finally {
      setSaving(false)
    }
  }

  async function runServerControl(action: 'restart' | 'shutdown') {
    const ok = await confirm({
      title: action === 'restart' ? '重启服务器' : '关闭服务器',
      description: action === 'restart' ? '服务将短暂中断并自动恢复。' : '关闭后服务将停止响应。',
      confirmLabel: action === 'restart' ? '重启' : '关闭',
      danger: action === 'shutdown',
    })
    if (!ok) return
    setServerControlBusy(true)
    try {
      if (action === 'restart') {
        await api.restartServer()
        toast.info('服务器正在重启')
      } else {
        await api.shutdownServer()
        toast.info('服务器正在关闭')
      }
    } catch (reason) {
      toast.error(reason instanceof Error ? reason.message : '操作失败')
    } finally {
      setServerControlBusy(false)
    }
  }

  async function createBackup() {
    setBackupBusy(true)
    try {
      const status = await api.startBackup()
      setBackups(current => (current ? { ...current, Status: status } : { Backups: [], Status: status }))
      toast.info('已开始创建备份')
    } catch (reason) {
      toast.error(reason instanceof Error ? reason.message : '无法创建备份')
    } finally {
      setBackupBusy(false)
    }
  }

  async function handleDownloadBackup(name: string) {
    if (downloadingBackup !== null) return
    setDownloadingBackup(name)
    try {
      await api.downloadBackup(name)
    } catch (reason) {
      toast.error(reason instanceof Error ? reason.message : '下载失败')
    } finally {
      setDownloadingBackup(null)
    }
  }

  async function uploadBackup(event: ChangeEvent<HTMLInputElement>) {
    const file = event.target.files?.[0]
    event.target.value = ''
    if (!file) return
    setBackupBusy(true)
    try {
      await api.uploadBackup(file)
      setBackups(await api.getBackups())
      toast.success('备份已上传')
    } catch (reason) {
      toast.error(reason instanceof Error ? reason.message : '上传失败')
    } finally {
      setBackupBusy(false)
    }
  }

  async function restoreBackup(name: string) {
    const ok = await confirm({
      title: '恢复备份',
      description: '将覆盖数据库、配置和图片，媒体文件不受影响，完成后自动重启。',
      confirmLabel: '开始恢复',
      danger: true,
    })
    if (!ok) return
    setBackupBusy(true)
    try {
      restoringBackupRef.current = true
      const status = await api.restoreBackup(name)
      setBackups(current => (current ? { ...current, Status: status } : { Backups: [], Status: status }))
      toast.info('已开始恢复，完成后将自动重启')
    } catch (reason) {
      restoringBackupRef.current = false
      toast.error(reason instanceof Error ? reason.message : '恢复失败')
    } finally {
      setBackupBusy(false)
    }
  }

  if (loading && (!serverCfg || !sysInfo)) return <LoadingState />
  if (!serverCfg || !sysInfo) return <AlertBanner tone="error">{error || '服务器设置不可用'}</AlertBanner>

  const merged = { ...serverCfg, ...draft }
  const hwValue = merged.HardwareAcceleration || (merged.EnableHardwareEncoding ? 'auto' : 'none')
  const trackPrefs = normalizePlaybackTrackPreferences(merged.PlaybackTrackPreferences)

  function renderNumericField(
    key: NumericSettingKey,
    label: string,
    { min, max, fallback, hint }: { min: number; max: number; fallback: number; hint?: string },
  ) {
    return (
      <Field label={label} hint={hint}>
        <NumericInput
          min={min}
          max={max}
          fallback={fallback}
          value={merged[key] ?? fallback}
          onValueChange={value => update(key, value)}
        />
      </Field>
    )
  }

  function credentialProps(key: CredentialKey, clearLabel: string) {
    return {
      configured: merged[`${key}Configured`],
      value: credentials[key] ?? '',
      disabled: saving,
      onChange: (value: string) => updateCredential(key, value),
      onClear: () => void clearProviderKey(key, clearLabel),
    }
  }

  return (
    <div>
      <PageHeader title="系统设置" />
      {error && <AlertBanner tone="error">{error}</AlertBanner>}

      <div className="grid grid-cols-1 lg:grid-cols-[200px_minmax(0,760px)] gap-6 items-start">
        <SectionNav items={SECTIONS} value={section} onChange={setSection} />

        <form onSubmit={handleSave} className="min-w-0">
          <fieldset disabled={saving} className="space-y-4 min-w-0">
          {section === 'general' && (
            <>
              <SectionCard title="服务器" icon={<Server className="h-4 w-4" />}>
                <div className="space-y-4">
                  <Field label="服务器名称">
                    <Input
                      value={merged.ServerName || ''}
                      onChange={event => update('ServerName', event.target.value)}
                    />
                  </Field>
                  <div className="grid grid-cols-1 sm:grid-cols-2 gap-4">
                    <Field label="日志级别">
                      <Select
                        value={merged.LogLevel || 'INFO'}
                        onValueChange={value => update('LogLevel', value)}
                        disabled={saving}
                        options={[
                          { value: 'ERROR', label: 'ERROR' },
                          { value: 'WARN', label: 'WARN' },
                          { value: 'INFO', label: 'INFO' },
                          { value: 'DEBUG', label: 'DEBUG' },
                          { value: 'TRACE', label: 'TRACE' },
                        ]}
                      />
                    </Field>
                    {renderNumericField('LogFileRetentionDays', '日志保留天数', { min: 1, max: 90, fallback: 3 })}
                  </div>
                </div>
              </SectionCard>

              <SectionCard title="运行信息">
                <InfoRow label="服务器 ID" value={sysInfo.Id || '-'} mono copyable />
                <InfoRow label="版本" value={sysInfo.Version || '-'} />
                <InfoRow label="操作系统" value={sysInfo.OperatingSystemDisplayName || sysInfo.OperatingSystem || '-'} />
                <InfoRow label="本地地址" value={sysInfo.LocalAddress || sysInfo.LocalAddresses?.[0] || '-'} mono />
              </SectionCard>

              {sysInfo.CanSelfRestart && (
                <SectionCard title="电源控制">
                  <div className="flex flex-wrap gap-2">
                    <Button
                      variant="secondary"
                      disabled={serverControlBusy}
                      onClick={() => void runServerControl('restart')}
                    >
                      <RotateCw className="h-4 w-4" />
                      重启服务器
                    </Button>
                    <Button
                      variant="danger-subtle"
                      disabled={serverControlBusy}
                      onClick={() => void runServerControl('shutdown')}
                    >
                      <Power className="h-4 w-4" />
                      关闭服务器
                    </Button>
                  </div>
                </SectionCard>
              )}
            </>
          )}

          {section === 'transcode' && (
            <>
              <SectionCard
                title="默认音轨与字幕偏好"
                icon={<Languages className="h-4 w-4" />}
                action={
                  !playbackTrackPreferencesEqual(trackPrefs, DEFAULT_PLAYBACK_TRACK_PREFERENCES) ? (
                    <Button
                      type="button"
                      variant="ghost"
                      size="sm"
                      disabled={saving}
                      onClick={() =>
                        updateTrackPreferences(() =>
                          normalizePlaybackTrackPreferences(DEFAULT_PLAYBACK_TRACK_PREFERENCES),
                        )
                      }
                    >
                      <RotateCcw className="h-3.5 w-3.5" />
                      恢复默认
                    </Button>
                  ) : undefined
                }
              >
                <div className="space-y-5">
                  <p className="text-xs text-ink-muted">
                    作为全服默认的音轨与字幕自动匹配策略，按从上到下的优先级生效；单个用户可在用户偏好中按需覆盖。
                  </p>

                  <Field
                    label="首选音轨语言优先级"
                    hint="按顺序依次匹配视频音轨；列表为空时遵循容器默认音轨。"
                  >
                    <OrderedTrackTokenList
                      value={trackPrefs.AudioLanguageOrder}
                      onChange={order =>
                        updateTrackPreferences(current => ({ ...current, AudioLanguageOrder: order }))
                      }
                      options={AUDIO_TRACK_OPTIONS}
                      emptyHint="未设置音轨优先级，将遵循视频容器默认音轨"
                      addPlaceholder="添加音轨语言..."
                      disabled={saving}
                    />
                  </Field>

                  <Field
                    label="默认字幕模式"
                    hint="控制播放器在未手动指定字幕时是否自动开启字幕。"
                  >
                    <Select
                      value={trackPrefs.SubtitleMode}
                      onValueChange={mode =>
                        updateTrackPreferences(current => ({ ...current, SubtitleMode: mode }))
                      }
                      options={SUBTITLE_MODE_OPTIONS}
                      disabled={saving}
                    />
                  </Field>

                  <Field
                    label="首选字幕语言优先级"
                    hint="按顺序依次匹配可用字幕轨道；同语言优先级内结合下方格式偏好排序。"
                  >
                    <OrderedTrackTokenList
                      value={trackPrefs.SubtitleLanguageOrder}
                      onChange={order =>
                        updateTrackPreferences(current => ({ ...current, SubtitleLanguageOrder: order }))
                      }
                      options={SUBTITLE_TRACK_OPTIONS}
                      emptyHint="未设置字幕语言优先级"
                      addPlaceholder="添加字幕语言..."
                      disabled={saving}
                    />
                  </Field>

                  <div className="border-t border-line pt-4">
                    <SwitchRow
                      label="外挂字幕优先"
                      hint="同语言优先级内，优先选择本地外挂字幕（.ass/.srt）而非视频内嵌字幕"
                      checked={trackPrefs.PreferExternalSubtitles}
                      onCheckedChange={value =>
                        updateTrackPreferences(current => ({ ...current, PreferExternalSubtitles: value }))
                      }
                      disabled={saving}
                    />
                    <SwitchRow
                      label="特效 ASS/SSA 字幕优先"
                      hint="同语言优先级内，优先选择 ASS/SSA 样式字幕而非普通 SRT/VTT"
                      checked={trackPrefs.PreferAssSubtitles}
                      onCheckedChange={value =>
                        updateTrackPreferences(current => ({ ...current, PreferAssSubtitles: value }))
                      }
                      disabled={saving}
                    />
                    <SwitchRow
                      label="文本字幕优先于图形字幕"
                      hint="优先文本字幕，避开 PGS / VobSub 图形字幕以减少不必要的转码烧录"
                      checked={trackPrefs.PreferTextSubtitles}
                      onCheckedChange={value =>
                        updateTrackPreferences(current => ({ ...current, PreferTextSubtitles: value }))
                      }
                      disabled={saving}
                    />
                  </div>
                </div>
              </SectionCard>

              <SectionCard title="转码" icon={<Cpu className="h-4 w-4" />}>
                <div className="space-y-5">
                  <div className="grid grid-cols-1 sm:grid-cols-2 gap-4">
                    <Field label="硬件加速" hint="需映射宿主机设备（如 /dev/dri）">
                      <Select
                        value={hwValue}
                        onValueChange={value => update('HardwareAcceleration', value)}
                        disabled={saving}
                        options={[
                          { value: 'none', label: '关闭（软件编码）' },
                          { value: 'auto', label: '自动检测' },
                          { value: 'vaapi', label: 'VAAPI（Intel / AMD）' },
                          { value: 'qsv', label: 'Intel QSV' },
                          { value: 'nvenc', label: 'NVIDIA NVENC' },
                        ]}
                      />
                    </Field>
                    <Field
                      label="并发转码限制"
                      hint="已统一收纳至「高级设置」中的并发控制面板（默认 5 路，支持 1–256）"
                    >
                      <Button
                        type="button"
                        variant="secondary"
                        size="sm"
                        onClick={() => setSection('advanced')}
                      >
                        <Gauge className="h-3.5 w-3.5" />
                        前往高级设置（当前 {merged.MaxConcurrentTranscodes ?? 5} 路）
                      </Button>
                    </Field>
                  </div>

                  <div className="border-t border-line pt-4 space-y-3">
                    <SwitchRow
                      label="硬解失败时自动回退软件转码"
                      hint="默认关闭。开启后，仅当硬件转码进程在输出首个切片或首块数据前异常退出时，自动以软件转码单次重试（不影响全局硬件加速设置）；低功耗 NAS 建议保持关闭，避免 4K 软编打满 CPU。"
                      checked={Boolean(merged.AllowHwTranscodeSoftwareFallback)}
                      onCheckedChange={value => update('AllowHwTranscodeSoftwareFallback', value)}
                    />
                    <SwitchRow
                      label="允许服务端实时提取内嵌字幕"
                      hint="默认关闭。第三方原生播放器直连播放可自行读取内嵌字幕，无需开启；仅在浏览器播放或转码本地硬盘视频时按需开启。网盘挂载建议保持关闭，远程 .strm 始终禁用服务端抽取（外挂字幕不受影响）。"
                      checked={Boolean(merged.EnableSubtitleExtraction)}
                      onCheckedChange={value => update('EnableSubtitleExtraction', value)}
                    />
                    <SwitchRow
                      label="允许服务端实时提取内嵌字体附件"
                      hint="默认关闭。用于按需抽取本地 MKV 内嵌字体；使用网盘挂载时建议保持关闭，远程 .strm 始终禁用。"
                      checked={Boolean(merged.EnableOnTheFlyAttachmentExtraction)}
                      onCheckedChange={value => update('EnableOnTheFlyAttachmentExtraction', value)}
                    />
                  </div>
                </div>
              </SectionCard>
            </>
          )}

          {section === 'scan-network' && (
            <>
              <SectionCard title="扫描防误删保护" icon={<ShieldAlert className="h-4 w-4" />}>
                <div className="grid grid-cols-1 sm:grid-cols-2 gap-4">
                  {renderNumericField('ScanDeleteProtectMinItems', '触发基线条目数', { min: 0, max: 1000000, fallback: 50 })}
                  {renderNumericField('ScanDeleteProtectMaxRatioPercent', '单次最大删除比例 (%)', {
                    min: 0, max: 100, fallback: 20,
                    hint: '防止掉挂载清空库，100 为不限制',
                  })}
                </div>
              </SectionCard>

              <SectionCard title="局域网发现" icon={<Network className="h-4 w-4" />}>
                <div className="space-y-4">
                  <SwitchRow
                    label="UDP 7359 自动发现"
                    checked={merged.EnableLanDiscovery ?? true}
                    onCheckedChange={value => update('EnableLanDiscovery', value)}
                  />
                  <Field label="自定义通告地址" hint="留空自动推导；Docker 桥接可填宿主机地址">
                    <Input
                      value={merged.LanDiscoveryAdvertiseUrl || ''}
                      onChange={event => update('LanDiscoveryAdvertiseUrl', event.target.value)}
                      placeholder="http://192.168.1.10:8096"
                      className="font-mono text-xs"
                    />
                  </Field>
                </div>
              </SectionCard>
            </>
          )}

          {section === 'metadata' && (
            <>
              <SectionCard title="元数据提供方" icon={<KeyRound className="h-4 w-4" />}>
                <div className="space-y-4">
                  <CredentialField
                    label="TheMovieDb API Key"
                    placeholder="TMDB API Key"
                    {...credentialProps('TmdbApiKey', 'TMDB')}
                  />

                  <div className="grid grid-cols-1 sm:grid-cols-2 gap-4">
                    <CredentialField
                      label="TheTVDB API Key"
                      placeholder="TVDB API Key"
                      {...credentialProps('TvdbApiKey', 'TVDB')}
                    />
                    <CredentialField
                      label="fanart.tv API Key"
                      placeholder="fanart.tv API Key"
                      {...credentialProps('FanartApiKey', 'fanart.tv')}
                    />
                  </div>

                  <CredentialField
                    label="Bangumi Access Token（可选）"
                    placeholder="留空也可刮削公开动漫，填写可提升限额"
                    hint="Bangumi（bgm.tv）无需填写 Token 即可刮削公开动漫；如需启用，可在「媒体库 → 设置」中按媒体库勾选 Bangumi。"
                    {...credentialProps('BangumiAccessToken', 'Bangumi')}
                  />
                </div>
              </SectionCard>

              <SectionCard title="默认语言与地区">
                <div className="grid grid-cols-1 sm:grid-cols-2 gap-4">
                  <Field label="首选语言">
                    <Select
                      value={merged.PreferredMetadataLanguage || 'zh-CN'}
                      onValueChange={value => update('PreferredMetadataLanguage', value)}
                      disabled={saving}
                      options={metadataLanguages.map(option => ({ value: option.Value, label: option.Name }))}
                    />
                  </Field>
                  <Field label="国家 / 地区">
                    <Select
                      value={merged.MetadataCountryCode || 'US'}
                      onValueChange={value => update('MetadataCountryCode', value)}
                      disabled={saving}
                      options={metadataCountries.map(country => ({
                        value: country.Name,
                        label: country.DisplayName || country.EnglishName || country.Name,
                      }))}
                    />
                  </Field>
                </div>
              </SectionCard>

              <SectionCard title="OpenSubtitles">
                <div className="space-y-4">
                  <CredentialField
                    label="API Key"
                    placeholder="OpenSubtitles API Key"
                    {...credentialProps('OpenSubtitlesApiKey', 'OpenSubtitles API Key')}
                  />
                  <div className="grid grid-cols-1 sm:grid-cols-2 gap-4">
                    <Field label="用户名">
                      <Input
                        value={merged.OpenSubtitlesUsername ?? ''}
                        onChange={event => update('OpenSubtitlesUsername', event.target.value)}
                        autoComplete="username"
                      />
                    </Field>
                    <CredentialField
                      label="密码"
                      placeholder="密码"
                      autoComplete="new-password"
                      {...credentialProps('OpenSubtitlesPassword', 'OpenSubtitles 密码')}
                    />
                  </div>
                </div>
              </SectionCard>

              <SectionCard title="元数据代理">
                <Field label="HTTP 代理" hint="仅用于元数据和字幕，媒体流直连">
                  <Input
                    value={merged.HttpProxy ?? ''}
                    onChange={event => update('HttpProxy', event.target.value)}
                    placeholder="http://127.0.0.1:7890"
                    className="font-mono text-xs"
                  />
                </Field>
              </SectionCard>
            </>
          )}

          {section === 'advanced' && (
            <>
              <SectionCard title="并发控制" icon={<Gauge className="h-4 w-4" />}>
                <p className="mb-4 text-xs text-ink-muted">
                  以下并发参数保存后立即生效，无需重启；请结合主机 CPU 核数、内存与硬解会话上限合理调整。
                </p>
                <div className="grid grid-cols-1 sm:grid-cols-2 gap-4">
                  {renderNumericField('MaxConcurrentTranscodes', '最大并发转码数', {
                    min: 1, max: 256, fallback: 5,
                    hint: '默认 5 路，范围 1–256；超出上限的新转码请求将等待或拒绝',
                  })}
                  {renderNumericField('ImageRenderConcurrency', '图片缩放渲染并发数', {
                    min: 1, max: 32, fallback: 2,
                    hint: '控制冷门海报/剧照实时解码缩放的并发通道（范围 1–32，多核高并发可调至 4–8）',
                  })}
                  {renderNumericField('ItemDtoConcurrency', '大页条目组装并发数', {
                    min: 1, max: 64, fallback: 4,
                    hint: '限制大列表 / 含 MediaStreams 条目序列化的并发数（范围 1–64）',
                  })}
                  {renderNumericField('PasswordVerificationConcurrency', '密码验证并发数', {
                    min: 1, max: 32, fallback: 4,
                    hint: '限制 Argon2 登录校验并发以保护主业务响应（范围 1–32）',
                  })}
                </div>
              </SectionCard>

              <SectionCard title="缓存与数据库连接池" icon={<Database className="h-4 w-4" />}>
                <div className="grid grid-cols-1 sm:grid-cols-2 gap-4">
                  {renderNumericField('ItemDetailCacheLimit', '进程内详情缓存容量', {
                    min: 256, max: 65536, fallback: 1024,
                    hint: '单实例 L1 热门条目详情缓存上限（默认 1024，范围 256–65536，实时生效）',
                  })}
                  <Field
                    label="PostgreSQL 最大连接池数"
                    hint={
                      merged.DatabaseMaxConnectionsEnvOverride
                        ? `当前由环境变量 DATABASE_MAX_CONNECTIONS 覆盖（生效值 ${merged.ActiveDatabaseMaxConnections ?? 20}），移除环境变量后此处配置才生效`
                        : `当前生效值 ${merged.ActiveDatabaseMaxConnections ?? 20}；修改后重启服务器生效（范围 2–200，请确保 PG max_connections 留有余量）`
                    }
                  >
                    <NumericInput
                      min={2}
                      max={200}
                      fallback={20}
                      disabled={merged.DatabaseMaxConnectionsEnvOverride === true}
                      value={merged.DatabaseMaxConnections ?? merged.ActiveDatabaseMaxConnections ?? 20}
                      onValueChange={value => update('DatabaseMaxConnections', value)}
                    />
                  </Field>
                </div>
              </SectionCard>
            </>
          )}

          {section === 'backup' && (
            <>
              <SectionCard
                title="备份与恢复"
                icon={<HardDrive className="h-4 w-4" />}
                action={
                  backups?.Status.Running ? <Badge tone="warning">处理中</Badge> : undefined
                }
              >
                <p className="mb-4 text-xs text-ink-muted">
                  备份包含数据库、配置和持久化图片，不含媒体文件与缓存。
                </p>
                <div className="flex flex-wrap gap-2">
                  <Button
                    variant="primary"
                    disabled={backupBusy || backups?.Status.Running}
                    onClick={() => void createBackup()}
                  >
                    <HardDrive className="h-4 w-4" />
                    {backupBusy || backups?.Status.Running ? '处理中...' : '创建备份'}
                  </Button>
                  <label
                    className={cn(
                      'inline-flex h-9 items-center gap-1.5 rounded-lg border border-line-strong bg-subtle px-3.5 text-[13px] font-medium text-ink transition-colors hover:bg-muted-bg cursor-pointer',
                      (backupBusy || backups?.Status.Running) && 'opacity-45 pointer-events-none',
                    )}
                  >
                    <Upload className="h-4 w-4" />
                    上传备份
                    <input
                      type="file"
                      accept=".tar.gz,application/gzip"
                      hidden
                      disabled={backupBusy || backups?.Status.Running}
                      onChange={event => void uploadBackup(event)}
                    />
                  </label>
                </div>
                {backups?.Status.Message && (
                  <div className="mt-4 rounded-lg bg-subtle px-3.5 py-2.5 text-xs text-ink-muted">
                    {backups.Status.Message}
                  </div>
                )}
              </SectionCard>

              <SectionCard title="可用备份" bodyClassName="p-0">
                {!backups?.Backups.length ? (
                  <div className="px-5 py-8 text-center text-sm text-ink-muted">暂无备份</div>
                ) : (
                  <div className="divide-y divide-line">
                    {backups.Backups.map(backup => (
                      <div key={backup.Name} className="flex flex-wrap items-center justify-between gap-3 px-5 py-3">
                        <div className="min-w-0">
                          <div className="font-mono text-xs font-medium text-ink break-all">{backup.Name}</div>
                          <div className="mt-0.5 text-xs text-ink-faint tabular-nums">
                            {formatBytes(backup.Size, { binary: true })}
                          </div>
                        </div>
                        <div className="flex items-center gap-1.5">
                          <Button
                            variant="ghost"
                            size="sm"
                            disabled={downloadingBackup !== null || backupBusy || backups.Status.Running}
                            onClick={() => void handleDownloadBackup(backup.Name)}
                          >
                            <Download className="h-3.5 w-3.5" />
                            {downloadingBackup === backup.Name ? '下载中...' : '下载'}
                          </Button>
                          <Button
                            variant="danger-subtle"
                            size="sm"
                            disabled={backupBusy || backups.Status.Running}
                            onClick={() => void restoreBackup(backup.Name)}
                          >
                            恢复
                          </Button>
                        </div>
                      </div>
                    ))}
                  </div>
                )}
              </SectionCard>
            </>
          )}

          {section !== 'backup' && (
            <div className="sticky bottom-0 flex justify-end border-t border-line bg-canvas/90 py-3 backdrop-blur-sm">
              <Button type="submit" variant="primary" disabled={saving || !hasChanges}>
                {saving ? '保存中...' : '保存更改'}
              </Button>
            </div>
          )}
          </fieldset>
        </form>
      </div>
    </div>
  )
}
