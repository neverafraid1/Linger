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
  Network,
  Power,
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
  type ServerConfiguration,
  type SystemInfo,
} from '../api'
import { copyText } from '../clipboard'
import { useFeedback } from '../components/Feedback'
import { Button } from '../components/ui/button'
import { Field, Input, NumericInput } from '../components/ui/input'
import { AlertBanner, Badge, LoadingState, PageHeader, SectionCard } from '../components/ui/primitives'
import { Select } from '../components/ui/select'
import { SwitchRow } from '../components/ui/switch'
import { formatBytes } from '../lib/format'
import { deleteCachedView, getCachedView, setCachedView } from '../lib/viewCache'
import { cn } from '../lib/utils'

const SETTINGS_CACHE_KEY = 'page:settings'

interface SettingsSnapshot {
  sysInfo: SystemInfo
  cfg: ServerConfiguration
  metadataLanguages: LocalizationOption[]
  metadataCountries: LocalizationCountry[]
}

type SettingsDraft = Partial<Pick<ServerConfiguration,
  | 'ServerName' | 'LogLevel' | 'LogFileRetentionDays' | 'PreferredMetadataLanguage' | 'MetadataCountryCode'
  | 'MaxConcurrentTranscodes' | 'ImageRenderConcurrency' | 'ItemDetailCacheLimit'
  | 'ItemDtoConcurrency' | 'PasswordVerificationConcurrency' | 'DatabaseMaxConnections'
  | 'HardwareAcceleration' | 'EnableLanDiscovery' | 'LanDiscoveryAdvertiseUrl'
  | 'ScanDeleteProtectMinItems' | 'ScanDeleteProtectMaxRatioPercent' | 'OpenSubtitlesUsername' | 'HttpProxy'
>>

type CredentialKey = 'TmdbApiKey' | 'TvdbApiKey' | 'FanartApiKey' | 'OpenSubtitlesApiKey' | 'OpenSubtitlesPassword'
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
  { id: 'transcode', label: '转码', icon: Cpu },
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

function includeSelectedOption(options: LocalizationOption[], value: string): LocalizationOption[] {
  if (!value || options.some(option => option.Value === value)) return options
  return [{ Name: value, Value: value }, ...options]
}

function includeSelectedCountry(countries: LocalizationCountry[], value: string): LocalizationCountry[] {
  if (!value || countries.some(country => country.Name === value)) return countries
  return [{ Name: value, DisplayName: value }, ...countries]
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
  const loadSeqRef = useRef(0)

  async function load() {
    const seq = ++loadSeqRef.current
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
      setServerCfg(snapshot)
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
    const MAX_RESTART_POLL_RETRIES = 30
    const poll = async () => {
      try {
        const response = await api.getBackups()
        if (disposed) return
        consecutiveFailures = 0
        setError('')
        setBackups(response)
        if (response.Status.Running) timer = window.setTimeout(() => void poll(), 1500)
      } catch (reason) {
        if (disposed) return
        consecutiveFailures += 1
        if (consecutiveFailures <= MAX_RESTART_POLL_RETRIES) {
          // Restore closes the pool and restarts the server; keep polling until
          // the restarted process comes back online.
          timer = window.setTimeout(() => void poll(), 2000)
        } else {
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
    setDraft(current => {
      const next = { ...current, [key]: value }
      // While a save is in flight the previous server value can itself be a new edit.
      if (!saving && value === serverCfg?.[key]) delete next[key]
      return next
    })
  }

  function updateCredential(key: CredentialKey, value: string) {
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
    setSaving(true)
    setError('')
    try {
      await api.updateServerConfiguration({ ...submitted, ...submittedCredentials })
      deleteCachedView(SETTINGS_CACHE_KEY)
      setServerCfg(current => current && { ...current, ...submitted })
      setDraft(current => removeSavedFields(current, submitted))
      setCredentials(current => removeSavedFields(current, submittedCredentials))
      toast.success('设置已保存')
      await load()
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
    setSaving(true)
    try {
      await api.updateServerConfiguration({ [provider]: '' })
      deleteCachedView(SETTINGS_CACHE_KEY)
      setCredentials(current => removeSavedFields(current, submitted))
      toast.success('已清除凭据')
      await load()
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
      setBackups(current => (current ? { ...current, Status: status } : { Directory: '', Backups: [], Status: status }))
      toast.info('已开始创建备份')
    } catch (reason) {
      toast.error(reason instanceof Error ? reason.message : '无法创建备份')
    } finally {
      setBackupBusy(false)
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
      const status = await api.restoreBackup(name)
      setBackups(current => (current ? { ...current, Status: status } : { Directory: '', Backups: [], Status: status }))
      toast.info('已开始恢复，完成后将自动重启')
    } catch (reason) {
      toast.error(reason instanceof Error ? reason.message : '恢复失败')
    } finally {
      setBackupBusy(false)
    }
  }

  if (loading && (!serverCfg || !sysInfo)) return <LoadingState />
  if (!serverCfg || !sysInfo) return <AlertBanner tone="error">{error || '服务器设置不可用'}</AlertBanner>

  const merged = { ...serverCfg, ...draft }
  const hwValue = merged.HardwareAcceleration || (merged.EnableHardwareEncoding ? 'auto' : 'none')

  return (
    <div>
      <PageHeader title="系统设置" />
      {error && <AlertBanner tone="error">{error}</AlertBanner>}

      <div className="grid grid-cols-1 lg:grid-cols-[200px_minmax(0,760px)] gap-6 items-start">
        <nav className="flex lg:flex-col gap-1 overflow-x-auto pb-2 lg:pb-0 lg:sticky lg:top-0 border-b lg:border-b-0 border-line">
          {SECTIONS.map(item => {
            const Icon = item.icon
            const active = section === item.id
            return (
              <button
                key={item.id}
                type="button"
                onClick={() => setSection(item.id)}
                className={cn(
                  'flex h-9 shrink-0 items-center gap-2.5 rounded-lg px-3 text-[13.5px] font-medium transition-colors',
                  active
                    ? 'bg-accent-soft text-accent font-semibold'
                    : 'text-ink-muted hover:bg-subtle hover:text-ink',
                )}
              >
                <Icon className="h-4 w-4 shrink-0" />
                <span>{item.label}</span>
              </button>
            )
          })}
        </nav>

        <form onSubmit={handleSave} className="space-y-4">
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
                        options={[
                          { value: 'ERROR', label: 'ERROR' },
                          { value: 'WARN', label: 'WARN' },
                          { value: 'INFO', label: 'INFO' },
                          { value: 'DEBUG', label: 'DEBUG' },
                          { value: 'TRACE', label: 'TRACE' },
                        ]}
                      />
                    </Field>
                    <Field label="日志保留天数">
                      <NumericInput
                        min={1}
                        max={90}
                        fallback={3}
                        value={merged.LogFileRetentionDays ?? 3}
                        onValueChange={value => update('LogFileRetentionDays', value)}
                      />
                    </Field>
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
            <SectionCard title="转码" icon={<Cpu className="h-4 w-4" />}>
              <div className="grid grid-cols-1 sm:grid-cols-2 gap-4">
                <Field label="硬件加速" hint="需映射宿主机设备（如 /dev/dri）">
                  <Select
                    value={hwValue}
                    onValueChange={value => update('HardwareAcceleration', value)}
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
            </SectionCard>
          )}

          {section === 'scan-network' && (
            <>
              <SectionCard title="扫描防误删保护" icon={<ShieldAlert className="h-4 w-4" />}>
                <div className="grid grid-cols-1 sm:grid-cols-2 gap-4">
                  <Field label="触发基线条目数">
                    <NumericInput
                      min={0}
                      max={1000000}
                      fallback={50}
                      value={merged.ScanDeleteProtectMinItems ?? 50}
                      onValueChange={value => update('ScanDeleteProtectMinItems', value)}
                    />
                  </Field>
                  <Field label="单次最大删除比例 (%)" hint="防止掉挂载清空库，100 为不限制">
                    <NumericInput
                      min={0}
                      max={100}
                      fallback={20}
                      value={merged.ScanDeleteProtectMaxRatioPercent ?? 20}
                      onValueChange={value => update('ScanDeleteProtectMaxRatioPercent', value)}
                    />
                  </Field>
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
                  <div className="space-y-1.5">
                    <div className="flex items-center justify-between gap-2">
                      <label className="text-[13px] font-medium text-ink">TheMovieDb API Key</label>
                      <div className="flex items-center gap-2">
                        <Badge tone={merged.TmdbApiKeyConfigured ? 'success' : 'neutral'}>
                          {merged.TmdbApiKeyConfigured ? '已配置' : '未配置'}
                        </Badge>
                        {merged.TmdbApiKeyConfigured && (
                          <Button
                            variant="link"
                            size="sm"
                            disabled={saving}
                            onClick={() => void clearProviderKey('TmdbApiKey', 'TMDB')}
                          >
                            清除
                          </Button>
                        )}
                      </div>
                    </div>
                    <Input
                      type="password"
                      value={credentials.TmdbApiKey ?? ''}
                      onChange={event => updateCredential('TmdbApiKey', event.target.value)}
                      placeholder={merged.TmdbApiKeyConfigured ? '输入新值以替换' : 'TMDB API Key'}
                      autoComplete="off"
                    />
                  </div>

                  <div className="grid grid-cols-1 sm:grid-cols-2 gap-4">
                    <div className="space-y-1.5">
                      <div className="flex items-center justify-between gap-2">
                        <label className="text-[13px] font-medium text-ink">TheTVDB API Key</label>
                        <div className="flex items-center gap-2">
                          <Badge tone={merged.TvdbApiKeyConfigured ? 'success' : 'neutral'}>
                            {merged.TvdbApiKeyConfigured ? '已配置' : '未配置'}
                          </Badge>
                          {merged.TvdbApiKeyConfigured && (
                            <Button
                              variant="link"
                              size="sm"
                              disabled={saving}
                              onClick={() => void clearProviderKey('TvdbApiKey', 'TVDB')}
                            >
                              清除
                            </Button>
                          )}
                        </div>
                      </div>
                      <Input
                        type="password"
                        value={credentials.TvdbApiKey ?? ''}
                        onChange={event => updateCredential('TvdbApiKey', event.target.value)}
                        placeholder={merged.TvdbApiKeyConfigured ? '输入新值以替换' : 'TVDB API Key'}
                        autoComplete="off"
                      />
                    </div>

                    <div className="space-y-1.5">
                      <div className="flex items-center justify-between gap-2">
                        <label className="text-[13px] font-medium text-ink">fanart.tv API Key</label>
                        <div className="flex items-center gap-2">
                          <Badge tone={merged.FanartApiKeyConfigured ? 'success' : 'neutral'}>
                            {merged.FanartApiKeyConfigured ? '已配置' : '未配置'}
                          </Badge>
                          {merged.FanartApiKeyConfigured && (
                            <Button
                              variant="link"
                              size="sm"
                              disabled={saving}
                              onClick={() => void clearProviderKey('FanartApiKey', 'fanart.tv')}
                            >
                              清除
                            </Button>
                          )}
                        </div>
                      </div>
                      <Input
                        type="password"
                        value={credentials.FanartApiKey ?? ''}
                        onChange={event => updateCredential('FanartApiKey', event.target.value)}
                        placeholder={merged.FanartApiKeyConfigured ? '输入新值以替换' : 'fanart.tv API Key'}
                        autoComplete="off"
                      />
                    </div>
                  </div>
                </div>
              </SectionCard>

              <SectionCard title="默认语言与地区">
                <div className="grid grid-cols-1 sm:grid-cols-2 gap-4">
                  <Field label="首选语言">
                    <Select
                      value={merged.PreferredMetadataLanguage || 'zh-CN'}
                      onValueChange={value => update('PreferredMetadataLanguage', value)}
                      options={includeSelectedOption(metadataLanguages, merged.PreferredMetadataLanguage || 'zh-CN').map(
                        option => ({ value: option.Value, label: option.Name }),
                      )}
                    />
                  </Field>
                  <Field label="国家 / 地区">
                    <Select
                      value={merged.MetadataCountryCode || 'US'}
                      onValueChange={value => update('MetadataCountryCode', value)}
                      options={includeSelectedCountry(metadataCountries, merged.MetadataCountryCode || 'US').map(
                        country => ({
                          value: country.Name,
                          label: country.DisplayName || country.EnglishName || country.Name,
                        }),
                      )}
                    />
                  </Field>
                </div>
              </SectionCard>

              <SectionCard title="OpenSubtitles">
                <div className="space-y-4">
                  <div className="space-y-1.5">
                    <div className="flex items-center justify-between gap-2">
                      <label className="text-[13px] font-medium text-ink">API Key</label>
                      <div className="flex items-center gap-2">
                        <Badge tone={merged.OpenSubtitlesApiKeyConfigured ? 'success' : 'neutral'}>
                          {merged.OpenSubtitlesApiKeyConfigured ? '已配置' : '未配置'}
                        </Badge>
                        {merged.OpenSubtitlesApiKeyConfigured && (
                          <Button
                            variant="link"
                            size="sm"
                            disabled={saving}
                            onClick={() => void clearProviderKey('OpenSubtitlesApiKey', 'OpenSubtitles API Key')}
                          >
                            清除
                          </Button>
                        )}
                      </div>
                    </div>
                    <Input
                      type="password"
                      value={credentials.OpenSubtitlesApiKey ?? ''}
                      onChange={event => updateCredential('OpenSubtitlesApiKey', event.target.value)}
                      placeholder={merged.OpenSubtitlesApiKeyConfigured ? '输入新值以替换' : 'OpenSubtitles API Key'}
                      autoComplete="off"
                    />
                  </div>
                  <div className="grid grid-cols-1 sm:grid-cols-2 gap-4">
                    <Field label="用户名">
                      <Input
                        value={merged.OpenSubtitlesUsername ?? ''}
                        onChange={event => update('OpenSubtitlesUsername', event.target.value)}
                        autoComplete="username"
                      />
                    </Field>
                    <div className="space-y-1.5">
                      <div className="flex items-center justify-between gap-2">
                        <label className="text-[13px] font-medium text-ink">密码</label>
                        <div className="flex items-center gap-2">
                          <Badge tone={merged.OpenSubtitlesPasswordConfigured ? 'success' : 'neutral'}>
                            {merged.OpenSubtitlesPasswordConfigured ? '已配置' : '未配置'}
                          </Badge>
                          {merged.OpenSubtitlesPasswordConfigured && (
                            <Button
                              variant="link"
                              size="sm"
                              disabled={saving}
                              onClick={() => void clearProviderKey('OpenSubtitlesPassword', 'OpenSubtitles 密码')}
                            >
                              清除
                            </Button>
                          )}
                        </div>
                      </div>
                      <Input
                        type="password"
                        value={credentials.OpenSubtitlesPassword ?? ''}
                        onChange={event => updateCredential('OpenSubtitlesPassword', event.target.value)}
                        placeholder={merged.OpenSubtitlesPasswordConfigured ? '输入新值以替换' : '密码'}
                        autoComplete="new-password"
                      />
                    </div>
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
                  <Field
                    label="最大并发转码数"
                    hint="默认 5 路，范围 1–256；超出上限的新转码请求将等待或拒绝"
                  >
                    <NumericInput
                      min={1}
                      max={256}
                      fallback={5}
                      value={merged.MaxConcurrentTranscodes ?? 5}
                      onValueChange={value => update('MaxConcurrentTranscodes', value)}
                    />
                  </Field>
                  <Field
                    label="图片缩放渲染并发数"
                    hint="控制冷门海报/剧照实时解码缩放的并发通道（范围 1–32，多核高并发可调至 4–8）"
                  >
                    <NumericInput
                      min={1}
                      max={32}
                      fallback={2}
                      value={merged.ImageRenderConcurrency ?? 2}
                      onValueChange={value => update('ImageRenderConcurrency', value)}
                    />
                  </Field>
                  <Field
                    label="大页条目组装并发数"
                    hint="限制大列表 / 含 MediaStreams 条目序列化的并发数（范围 1–64）"
                  >
                    <NumericInput
                      min={1}
                      max={64}
                      fallback={4}
                      value={merged.ItemDtoConcurrency ?? 4}
                      onValueChange={value => update('ItemDtoConcurrency', value)}
                    />
                  </Field>
                  <Field
                    label="密码验证并发数"
                    hint="限制 Argon2 登录校验并发以保护主业务响应（范围 1–32）"
                  >
                    <NumericInput
                      min={1}
                      max={32}
                      fallback={4}
                      value={merged.PasswordVerificationConcurrency ?? 4}
                      onValueChange={value => update('PasswordVerificationConcurrency', value)}
                    />
                  </Field>
                </div>
              </SectionCard>

              <SectionCard title="缓存与数据库连接池" icon={<Database className="h-4 w-4" />}>
                <div className="grid grid-cols-1 sm:grid-cols-2 gap-4">
                  <Field
                    label="进程内详情缓存容量"
                    hint="单实例 L1 热门条目详情缓存上限（默认 1024，范围 256–65536，实时生效）"
                  >
                    <NumericInput
                      min={256}
                      max={65536}
                      fallback={1024}
                      value={merged.ItemDetailCacheLimit ?? 1024}
                      onValueChange={value => update('ItemDetailCacheLimit', value)}
                    />
                  </Field>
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
                            onClick={() =>
                              void api.downloadBackup(backup.Name).catch(reason =>
                                toast.error(reason instanceof Error ? reason.message : '下载失败'),
                              )
                            }
                          >
                            <Download className="h-3.5 w-3.5" />
                            下载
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
        </form>
      </div>
    </div>
  )
}
