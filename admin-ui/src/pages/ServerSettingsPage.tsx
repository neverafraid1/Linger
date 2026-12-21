import { ChangeEvent, FormEvent, useEffect, useState } from 'react'
import { CheckCircle2, KeyRound, Network, Power, RotateCw, Server } from 'lucide-react'
import { api, BackupListResponse, LocalizationCountry, LocalizationOption, ServerConfiguration, SystemInfo } from '../api'
import { copyText } from '../clipboard'

function InfoRow({ label, value, mono, copyable }: { label: string; value: string; mono?: boolean; copyable?: boolean }) {
  const [copyState, setCopyState] = useState<'idle' | 'copied' | 'failed'>('idle')

  async function handleCopy() {
    try {
      await copyText(value)
      setCopyState('copied')
    } catch {
      setCopyState('failed')
    }
    window.setTimeout(() => setCopyState('idle'), 1600)
  }

  return (
    <div className="settings-info-row">
      <span>{label}</span>
      <div>
        <strong className={mono ? 'font-mono' : undefined}>{value}</strong>
        {copyable && (
          <button type="button" className="btn-text" onClick={() => void handleCopy()}>
            {copyState === 'copied' ? '已复制' : copyState === 'failed' ? '请手动复制' : '复制'}
          </button>
        )}
      </div>
    </div>
  )
}

type Tab = 'general' | 'metadata' | 'backup'
type ServerControlAction = 'restart' | 'shutdown'

function includeSelectedOption(options: LocalizationOption[], value: string): LocalizationOption[] {
  if (!value || options.some(option => option.Value === value)) return options
  return [{ Name: value, Value: value }, ...options]
}

function includeSelectedCountry(countries: LocalizationCountry[], value: string): LocalizationCountry[] {
  if (!value || countries.some(country => country.Name === value)) return countries
  return [{ Name: value, DisplayName: value }, ...countries]
}

function providerStatus(configured: boolean | undefined, usingDefault: boolean | undefined) {
  if (usingDefault) return '正在使用 Linger 应用凭据；输入后将作为用户覆盖值'
  return configured ? '已配置用户覆盖值' : '未配置'
}

export default function ServerSettingsPage() {
  const [tab, setTab] = useState<Tab>('general')
  const [sysInfo, setSysInfo] = useState<SystemInfo | null>(null)
  const [cfg, setCfg] = useState<ServerConfiguration | null>(null)
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState('')
  const [saving, setSaving] = useState(false)
  const [message, setMessage] = useState('')
  const [tmdbKey, setTmdbKey] = useState('')
  const [tvdbKey, setTvdbKey] = useState('')
  const [fanartKey, setFanartKey] = useState('')
  const [openSubtitlesKey, setOpenSubtitlesKey] = useState('')
  const [openSubtitlesUsername, setOpenSubtitlesUsername] = useState('')
  const [openSubtitlesPassword, setOpenSubtitlesPassword] = useState('')
  const [httpProxy, setHttpProxy] = useState('')
  const [metadataLanguages, setMetadataLanguages] = useState<LocalizationOption[]>([])
  const [metadataCountries, setMetadataCountries] = useState<LocalizationCountry[]>([])
  const [serverControlAction, setServerControlAction] = useState<ServerControlAction | null>(null)
  const [serverControlBusy, setServerControlBusy] = useState(false)
  const [backups, setBackups] = useState<BackupListResponse | null>(null)
  const [backupBusy, setBackupBusy] = useState(false)

  async function load() {
    setLoading(true); setError('')
    try {
      const [info, configuration, providers, languages, countries] = await Promise.all([
        api.getSystemInfo(),
        api.getServerConfiguration(),
        api.getMetadataProviderSettings(),
        api.getLocalizationOptions().catch(() => []),
        api.getLocalizationCountries().catch(() => []),
      ])
      setSysInfo(info)
      setCfg({ ...configuration, ...providers })
      setHttpProxy(providers.HttpProxy || '')
      setOpenSubtitlesUsername(providers.OpenSubtitlesUsername || '')
      setMetadataLanguages(languages)
      setMetadataCountries(countries)
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : '加载失败')
    } finally { setLoading(false) }
  }

  useEffect(() => { void load() }, [])

  useEffect(() => {
    if (tab !== 'backup') return
    let disposed = false
    let timer: number | undefined
    const refresh = async () => {
      try {
        const response = await api.getBackups()
        if (!disposed) {
          setBackups(response)
          if (response.Status.Running) timer = window.setTimeout(() => void refresh(), 1500)
        }
      } catch (reason) {
        if (!disposed) setError(reason instanceof Error ? reason.message : '无法读取备份状态')
      }
    }
    void refresh()
    return () => { disposed = true; if (timer) window.clearTimeout(timer) }
  }, [tab])

  function update(key: string, value: unknown) {
    setCfg(current => current ? { ...current, [key]: value } : current)
  }

  async function handleSave(event: FormEvent) {
    event.preventDefault()
    if (!cfg) return
    setSaving(true); setMessage(''); setError('')
    try {
      const payload: ServerConfiguration = {
        ServerName: cfg.ServerName || '',
        LogLevel: cfg.LogLevel || 'INFO',
        LogFileRetentionDays: cfg.LogFileRetentionDays || 3,
        PreferredMetadataLanguage: cfg.PreferredMetadataLanguage,
        MetadataCountryCode: cfg.MetadataCountryCode,
        MaxConcurrentTranscodes: Math.min(64, Math.max(1, Number(cfg.MaxConcurrentTranscodes) || 5)),
        EnableHardwareEncoding: cfg.EnableHardwareEncoding ?? false,
        OpenSubtitlesUsername: openSubtitlesUsername,
        HttpProxy: httpProxy,
      }
      if (tmdbKey && !tmdbKey.includes('***')) payload.TmdbApiKey = tmdbKey
      if (tvdbKey && !tvdbKey.includes('***')) payload.TvdbApiKey = tvdbKey
      if (fanartKey && !fanartKey.includes('***')) payload.FanartApiKey = fanartKey
      if (openSubtitlesKey && !openSubtitlesKey.includes('***')) payload.OpenSubtitlesApiKey = openSubtitlesKey
      if (openSubtitlesPassword && !openSubtitlesPassword.includes('***')) payload.OpenSubtitlesPassword = openSubtitlesPassword
      await api.updateServerConfiguration(payload)
      setTmdbKey(''); setTvdbKey(''); setFanartKey(''); setOpenSubtitlesKey(''); setOpenSubtitlesPassword('')
      setMessage('设置已保存')
      await load()
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : '保存失败')
    } finally { setSaving(false) }
  }

  async function clearProviderOverride(provider: 'TmdbApiKey' | 'TvdbApiKey' | 'FanartApiKey') {
    setSaving(true); setMessage(''); setError('')
    try {
      await api.updateServerConfiguration({ ServerName: cfg?.ServerName || '', [provider]: '' })
      setMessage('已恢复使用 Linger 应用凭据')
      await load()
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : '保存失败')
    } finally { setSaving(false) }
  }

  async function runServerControl() {
    if (!serverControlAction) return
    setServerControlBusy(true); setMessage(''); setError('')
    try {
      if (serverControlAction === 'restart') {
        await api.restartServer()
        setMessage('服务器正在重新启动')
      } else {
        await api.shutdownServer()
        setMessage('服务器正在关闭')
      }
      setServerControlAction(null)
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : '服务器控制操作失败')
    } finally { setServerControlBusy(false) }
  }

  async function createBackup() {
    setBackupBusy(true); setMessage(''); setError('')
    try {
      const status = await api.startBackup()
      setBackups(current => current ? { ...current, Status: status } : current)
      setMessage('已开始创建完整备份')
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : '无法创建备份')
    } finally { setBackupBusy(false) }
  }

  async function uploadBackup(event: ChangeEvent<HTMLInputElement>) {
    const file = event.target.files?.[0]
    event.target.value = ''
    if (!file) return
    setBackupBusy(true); setMessage(''); setError('')
    try {
      await api.uploadBackup(file)
      setBackups(await api.getBackups())
      setMessage('备份已上传并通过校验，可执行恢复')
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : '无法上传备份')
    } finally { setBackupBusy(false) }
  }

  async function restoreBackup(name: string) {
    if (!window.confirm('恢复将覆盖当前的数据库、服务器配置和持久化图片，媒体文件与 STRM 不会被修改。确认继续？')) return
    setBackupBusy(true); setMessage(''); setError('')
    try {
      const status = await api.restoreBackup(name)
      setBackups(current => current ? { ...current, Status: status } : current)
      setMessage('已开始恢复，完成后服务器会自动重启')
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : '无法恢复备份')
    } finally { setBackupBusy(false) }
  }

  function formatBackupSize(size: number) {
    if (size < 1024 * 1024) return `${Math.round(size / 1024)} KiB`
    if (size < 1024 * 1024 * 1024) return `${(size / 1024 / 1024).toFixed(1)} MiB`
    return `${(size / 1024 / 1024 / 1024).toFixed(2)} GiB`
  }

  if (loading) return <div className="text-muted">加载中...</div>
  if (!cfg || !sysInfo) return <div className="alert alert-error">{error || '服务器设置不可用'}</div>

  return (
    <div className="settings-page">
      <h1 className="page-title">通用</h1>

      <div className="settings-summary">
        <div className="settings-summary-icon"><Server size={23} /></div>
        <div>
          <strong>{sysInfo.ServerName}</strong>
          <span>{sysInfo.OperatingSystem} · {sysInfo.Version}</span>
        </div>
        <span className="badge badge-green"><CheckCircle2 size={13} /> 在线</span>
      </div>

      <div className="tabs settings-tabs">
        <button type="button" className={`tab-btn ${tab === 'general' ? 'active' : ''}`} onClick={() => setTab('general')}>服务器</button>
        <button type="button" className={`tab-btn ${tab === 'metadata' ? 'active' : ''}`} onClick={() => setTab('metadata')}>元数据与字幕</button>
        <button type="button" className={`tab-btn ${tab === 'backup' ? 'active' : ''}`} onClick={() => setTab('backup')}>备份与恢复</button>
      </div>

      <form onSubmit={handleSave} className="settings-form">
        {message && <div className="alert alert-success">{message}</div>}
        {error && <div className="alert alert-error">{error}</div>}

        {tab === 'general' && (
          <>
            <fieldset>
              <legend>服务器</legend>
              <div className="form-group" style={{ marginBottom: 0 }}>
                <label>服务器名称</label>
                <input value={cfg.ServerName || ''} onChange={event => update('ServerName', event.target.value)} />
              </div>
            </fieldset>
            <fieldset>
              <legend>日志</legend>
              <div className="form-grid-2">
                <div className="form-group" style={{ marginBottom: 0 }}>
                  <label>输出级别</label>
                  <select value={cfg.LogLevel || 'INFO'} onChange={event => update('LogLevel', event.target.value)}>
                    <option value="ERROR">ERROR</option>
                    <option value="WARN">WARN</option>
                    <option value="INFO">INFO</option>
                    <option value="DEBUG">DEBUG</option>
                    <option value="TRACE">TRACE</option>
                  </select>
                </div>
                <div className="form-group" style={{ marginBottom: 0 }}>
                  <label>保留天数</label>
                  <input type="number" min={1} max={90} value={cfg.LogFileRetentionDays ?? 3} onChange={event => update('LogFileRetentionDays', Number(event.target.value))} />
                </div>
              </div>
            </fieldset>
            <fieldset>
              <legend>转码</legend>
              <div className="form-group">
                <label className="checkbox-label">
                  <input
                    type="checkbox"
                    checked={cfg.EnableHardwareEncoding ?? false}
                    onChange={event => update('EnableHardwareEncoding', event.target.checked)}
                  />
                  启用硬件转码
                </label>
                <div className="field-description">启用后使用启动时检测到的 NVENC、QSV 或 VAAPI；关闭后所有转码均使用软件编码，保存后立即生效。</div>
              </div>
              <div className="form-group" style={{ marginBottom: 0 }}>
                <label>最大并发转码数</label>
                <input
                  type="number"
                  min={1}
                  max={64}
                  value={cfg.MaxConcurrentTranscodes ?? 5}
                  onChange={event => update('MaxConcurrentTranscodes', Math.min(64, Math.max(1, Number(event.target.value) || 1)))}
                />
                <div className="field-description">默认 5。达到上限的新转码会被拒绝，直播放不受影响；保存后重启服务生效。</div>
              </div>
            </fieldset>
            <fieldset>
              <legend>信息</legend>
              <InfoRow label="服务器 ID" value={sysInfo.Id || '-'} mono copyable />
              <InfoRow label="版本" value={sysInfo.Version || '-'} />
              <InfoRow label="操作系统" value={sysInfo.OperatingSystemDisplayName || sysInfo.OperatingSystem || '-'} />
              <InfoRow label="本地地址" value={sysInfo.LocalAddress || '-'} mono />
            </fieldset>
            {sysInfo.CanSelfRestart && (
              <fieldset>
                <legend>服务器控制</legend>
                <div className="flex gap-2 flex-wrap">
                  <button type="button" className="btn-ghost" disabled={serverControlBusy} onClick={() => setServerControlAction('restart')}>
                    <RotateCw size={16} />重新启动
                  </button>
                  <button type="button" className="btn-danger" disabled={serverControlBusy} onClick={() => setServerControlAction('shutdown')}>
                    <Power size={16} />关闭服务器
                  </button>
                </div>
              </fieldset>
            )}
          </>
        )}

        {tab === 'metadata' && (
          <>
            <fieldset>
              <legend><KeyRound size={14} /> 元数据提供方</legend>
              <div className="form-group">
                <label>TheMovieDb API Key</label>
                <input type="password" value={tmdbKey} onChange={event => setTmdbKey(event.target.value)} placeholder={cfg.TmdbApiKeyConfigured ? '已配置，输入新值可替换' : 'TMDB API Key'} autoComplete="off" />
                <div className={`field-description ${cfg.TmdbApiKeyConfigured ? 'configured' : ''}`}>{providerStatus(cfg.TmdbApiKeyConfigured, cfg.TmdbUsingApplicationDefault)}</div>
                {cfg.TmdbApiKeyOverrideConfigured && <button type="button" className="btn-text" disabled={saving} onClick={() => void clearProviderOverride('TmdbApiKey')}>恢复应用默认凭据</button>}
              </div>
              <div className="form-grid-2">
                <div className="form-group">
                  <label>TheTVDB API Key</label>
                  <input type="password" value={tvdbKey} onChange={event => setTvdbKey(event.target.value)} placeholder={cfg.TvdbApiKeyConfigured ? '已配置，输入新值可替换' : 'TVDB API Key'} autoComplete="off" />
                  <div className={`field-description ${cfg.TvdbApiKeyConfigured ? 'configured' : ''}`}>{providerStatus(cfg.TvdbApiKeyConfigured, cfg.TvdbUsingApplicationDefault)}</div>
                  {cfg.TvdbApiKeyOverrideConfigured && <button type="button" className="btn-text" disabled={saving} onClick={() => void clearProviderOverride('TvdbApiKey')}>恢复应用默认凭据</button>}
                </div>
                <div className="form-group">
                  <label>fanart.tv API Key</label>
                  <input type="password" value={fanartKey} onChange={event => setFanartKey(event.target.value)} placeholder={cfg.FanartApiKeyConfigured ? '已配置，输入新值可替换' : 'fanart.tv API Key'} autoComplete="off" />
                  <div className={`field-description ${cfg.FanartApiKeyConfigured ? 'configured' : ''}`}>{providerStatus(cfg.FanartApiKeyConfigured, cfg.FanartUsingApplicationDefault)}</div>
                  {cfg.FanartApiKeyOverrideConfigured && <button type="button" className="btn-text" disabled={saving} onClick={() => void clearProviderOverride('FanartApiKey')}>恢复应用默认凭据</button>}
                </div>
              </div>
            </fieldset>

            <fieldset>
              <legend>语言</legend>
              <div className="form-grid-2">
                <div className="form-group" style={{ marginBottom: 0 }}>
                  <label>首选元数据语言</label>
                  <select value={cfg.PreferredMetadataLanguage || 'zh-CN'} onChange={event => update('PreferredMetadataLanguage', event.target.value)}>
                    {includeSelectedOption(metadataLanguages, cfg.PreferredMetadataLanguage || 'zh-CN').map(option => <option key={option.Value} value={option.Value}>{option.Name}</option>)}
                  </select>
                </div>
                <div className="form-group" style={{ marginBottom: 0 }}>
                  <label>国家或地区</label>
                  <select value={cfg.MetadataCountryCode || 'US'} onChange={event => update('MetadataCountryCode', event.target.value)}>
                    {includeSelectedCountry(metadataCountries, cfg.MetadataCountryCode || 'US').map(country => <option key={country.Name} value={country.Name}>{country.DisplayName || country.EnglishName || country.Name}</option>)}
                  </select>
                </div>
              </div>
            </fieldset>

            <fieldset>
              <legend>OpenSubtitles</legend>
              <div className="form-group">
                <label>API Key</label>
                <input type="password" value={openSubtitlesKey} onChange={event => setOpenSubtitlesKey(event.target.value)} placeholder={cfg.OpenSubtitlesApiKeyConfigured ? '已配置，输入新值可替换' : 'OpenSubtitles API Key'} autoComplete="off" />
              </div>
              <div className="form-grid-2">
                <div className="form-group" style={{ marginBottom: 0 }}><label>用户名</label><input value={openSubtitlesUsername} onChange={event => setOpenSubtitlesUsername(event.target.value)} autoComplete="username" /></div>
                <div className="form-group" style={{ marginBottom: 0 }}><label>密码</label><input type="password" value={openSubtitlesPassword} onChange={event => setOpenSubtitlesPassword(event.target.value)} placeholder={cfg.OpenSubtitlesPasswordConfigured ? '已配置，输入新值可替换' : '密码'} autoComplete="new-password" /></div>
              </div>
            </fieldset>

            <fieldset>
              <legend><Network size={14} /> 元数据代理</legend>
              <div className="form-group" style={{ marginBottom: 0 }}>
                <label>HTTP 代理地址</label>
                <input value={httpProxy} onChange={event => setHttpProxy(event.target.value)} placeholder="http://127.0.0.1:7890" className="font-mono" />
                <div className="field-description">仅供元数据和字幕服务使用，STRM 与媒体流始终直连。</div>
              </div>
            </fieldset>
          </>
        )}

        {tab === 'backup' && (
          <>
            <fieldset>
              <legend>完整备份</legend>
              <p className="text-muted" style={{ marginTop: 0, fontSize: 14, lineHeight: 1.65 }}>
                生成单个 <code>.tar.gz</code> 归档，包含 PostgreSQL 数据、服务器配置和持久化图片。媒体文件、STRM 真实内容、转码临时文件、日志与 Redis 缓存不会进入备份。
              </p>
              <div className="flex gap-2 flex-wrap">
                <button type="button" className="btn-primary" disabled={backupBusy || backups?.Status.Running} onClick={() => void createBackup()}>
                  {backupBusy || backups?.Status.Running ? '处理中...' : '创建完整备份'}
                </button>
                <label className="btn-ghost" style={{ cursor: backupBusy || backups?.Status.Running ? 'not-allowed' : 'pointer' }}>
                  上传备份
                  <input type="file" accept=".tar.gz,application/gzip" hidden disabled={backupBusy || backups?.Status.Running} onChange={event => void uploadBackup(event)} />
                </label>
              </div>
            </fieldset>
            {backups?.Status && (
              <fieldset>
                <legend>操作状态</legend>
                <InfoRow label="状态" value={backups.Status.Message || (backups.Status.Running ? '运行中' : '空闲')} />
                <InfoRow label="操作" value={backups.Status.Operation === 'restore' ? '恢复' : backups.Status.Operation === 'backup' ? '备份' : '-'} />
              </fieldset>
            )}
            <fieldset>
              <legend>可用备份</legend>
              {!backups?.Backups.length ? <p className="text-muted" style={{ margin: 0 }}>尚未创建或上传备份。</p> : backups.Backups.map(backup => (
                <div className="settings-info-row" key={backup.Name}>
                  <span className="font-mono" style={{ overflowWrap: 'anywhere' }}>{backup.Name}</span>
                  <div className="flex gap-2 flex-wrap">
                    <small className="text-muted">{formatBackupSize(backup.Size)}</small>
                    <button type="button" className="btn-text" onClick={() => void api.downloadBackup(backup.Name).catch(reason => setError(reason instanceof Error ? reason.message : '下载失败'))}>下载</button>
                    <button type="button" className="btn-text" disabled={backupBusy || backups.Status.Running} onClick={() => void restoreBackup(backup.Name)}>恢复</button>
                  </div>
                </div>
              ))}
            </fieldset>
          </>
        )}

        {tab !== 'backup' && (
          <div className="settings-savebar">
            <button type="submit" className="btn-primary" disabled={saving}>{saving ? '保存中...' : '保存'}</button>
          </div>
        )}
      </form>

      {serverControlAction && (
        <div className="modal-overlay" onClick={() => !serverControlBusy && setServerControlAction(null)}>
          <div className="modal" onClick={event => event.stopPropagation()}>
            <h3>{serverControlAction === 'restart' ? '重新启动服务器' : '关闭服务器'}</h3>
            <p className="text-muted" style={{ fontSize: 14, lineHeight: 1.6 }}>
              {serverControlAction === 'restart' ? '服务器会暂时不可用，然后自动恢复。' : '服务器关闭后将停止响应请求。'}
            </p>
            <div className="modal-actions">
              <button type="button" className="btn-ghost" disabled={serverControlBusy} onClick={() => setServerControlAction(null)}>取消</button>
              <button
                type="button"
                className={serverControlAction === 'restart' ? 'btn-primary' : 'btn-danger'}
                disabled={serverControlBusy}
                onClick={() => void runServerControl()}
              >
                {serverControlBusy ? '处理中...' : serverControlAction === 'restart' ? '重新启动' : '关闭服务器'}
              </button>
            </div>
          </div>
        </div>
      )}
    </div>
  )
}
