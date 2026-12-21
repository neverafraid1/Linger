import { useEffect, useState, FormEvent } from 'react'
import { useNavigate } from 'react-router-dom'
import { api } from '../api'
import lingerMark from '../assets/linger-mark.svg'

export default function LoginPage() {
  const navigate = useNavigate()
  const [username, setUsername] = useState('')
  const [password, setPassword] = useState('')
  const [error, setError] = useState('')
  const [loading, setLoading] = useState(false)
  const [checkingSetup, setCheckingSetup] = useState(true)

  useEffect(() => {
    if (api.isLoggedIn()) {
      navigate('/dashboard', { replace: true })
      return
    }
    void api.getInitialSetupStatus().then(status => {
      if (status.NeedsInitialAdmin) navigate('/setup', { replace: true })
    }).catch(() => {
      // The normal login form remains usable if the status endpoint is unavailable.
    }).finally(() => setCheckingSetup(false))
  }, [navigate])

  async function handleSubmit(e: FormEvent) {
    e.preventDefault()
    setError('')
    setLoading(true)
    try {
      await api.login(username, password)
      navigate('/dashboard')
    } catch (err) {
      setError(err instanceof Error ? err.message : '登录失败')
    } finally {
      setLoading(false)
    }
  }

  return (
    <div style={{
      minHeight: '100vh', display: 'flex', alignItems: 'center', justifyContent: 'center',
      background: 'var(--bg)',
    }}>
      <div style={{ width: 360 }}>
        <div style={{ textAlign: 'center', marginBottom: 32 }}>
          <img src={lingerMark} alt="Linger" style={{ display: 'block', width: 48, height: 48, margin: '0 auto 10px' }} />
          <h1 style={{ fontSize: 24, fontWeight: 700, color: 'var(--accent)' }}>Linger</h1>
          <p style={{ color: 'var(--text2)', marginTop: 4 }}>管理控制台</p>
        </div>

        {checkingSetup ? <div className="text-muted" style={{ textAlign: 'center' }}>加载中...</div> : <div className="card">
          <form onSubmit={handleSubmit}>
            <div className="form-group">
              <label>用户名</label>
              <input
                type="text"
                value={username}
                onChange={e => setUsername(e.target.value)}
                placeholder="输入用户名"
                autoFocus
                required
              />
            </div>
            <div className="form-group">
              <label>密码</label>
              <input
                type="password"
                value={password}
                onChange={e => setPassword(e.target.value)}
                placeholder="输入密码"
                required
              />
            </div>
            {error && <p className="error-msg">{error}</p>}
            <button
              type="submit"
              className="btn-primary"
              style={{ width: '100%', marginTop: 8, padding: '10px' }}
              disabled={loading}
            >
              {loading ? '登录中...' : '登录'}
            </button>
          </form>
        </div>}
      </div>
    </div>
  )
}
