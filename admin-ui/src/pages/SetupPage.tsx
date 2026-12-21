import { FormEvent, useEffect, useState } from 'react'
import { useNavigate } from 'react-router-dom'
import { api } from '../api'
import lingerMark from '../assets/linger-mark.svg'

export default function SetupPage() {
  const navigate = useNavigate()
  const [username, setUsername] = useState('')
  const [password, setPassword] = useState('')
  const [confirmation, setConfirmation] = useState('')
  const [error, setError] = useState('')
  const [loading, setLoading] = useState(true)
  const [saving, setSaving] = useState(false)

  useEffect(() => {
    void api.getInitialSetupStatus().then(status => {
      if (!status.NeedsInitialAdmin) navigate('/login', { replace: true })
    }).catch(reason => {
      setError(reason instanceof Error ? reason.message : '无法检查初始化状态')
    }).finally(() => setLoading(false))
  }, [navigate])

  async function handleSubmit(event: FormEvent) {
    event.preventDefault()
    setError('')
    if (password !== confirmation) {
      setError('两次输入的密码不一致')
      return
    }
    setSaving(true)
    try {
      await api.createInitialAdministrator(username, password)
      await api.login(username, password)
      navigate('/dashboard', { replace: true })
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : '创建管理员失败')
    } finally {
      setSaving(false)
    }
  }

  return (
    <div style={{
      minHeight: '100vh', display: 'flex', alignItems: 'center', justifyContent: 'center',
      background: 'var(--bg)', padding: 20,
    }}>
      <div style={{ width: 360 }}>
        <div style={{ textAlign: 'center', marginBottom: 32 }}>
          <img src={lingerMark} alt="Linger" style={{ display: 'block', width: 48, height: 48, margin: '0 auto 10px' }} />
          <h1 style={{ fontSize: 24, fontWeight: 700, color: 'var(--accent)' }}>Linger</h1>
          <p style={{ color: 'var(--text2)', marginTop: 4 }}>创建管理员账户</p>
        </div>
        <div className="card">
          {loading ? <div className="text-muted">加载中...</div> : <form onSubmit={handleSubmit}>
            <div className="form-group">
              <label>用户名</label>
              <input value={username} onChange={event => setUsername(event.target.value)} autoFocus required autoComplete="username" />
            </div>
            <div className="form-group">
              <label>密码</label>
              <input type="password" value={password} onChange={event => setPassword(event.target.value)} minLength={8} required autoComplete="new-password" />
            </div>
            <div className="form-group">
              <label>确认密码</label>
              <input type="password" value={confirmation} onChange={event => setConfirmation(event.target.value)} minLength={8} required autoComplete="new-password" />
            </div>
            {error && <p className="error-msg">{error}</p>}
            <button type="submit" className="btn-primary" style={{ width: '100%', marginTop: 8, padding: 10 }} disabled={saving}>
              {saving ? '创建中...' : '创建管理员'}
            </button>
          </form>}
        </div>
      </div>
    </div>
  )
}
