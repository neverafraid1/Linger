import { useEffect, useState, type FormEvent } from 'react'
import { useNavigate } from 'react-router-dom'
import { api } from '../api'
import linlangMark from '../assets/linlang-mark.svg'
import { Button } from '../components/ui/button'
import { Field, Input } from '../components/ui/input'
import { AlertBanner } from '../components/ui/primitives'

export default function LoginPage() {
  const navigate = useNavigate()
  const [username, setUsername] = useState('')
  const [password, setPassword] = useState('')
  const [error, setError] = useState('')
  const [loading, setLoading] = useState(false)

  useEffect(() => {
    if (api.isLoggedIn()) {
      navigate('/', { replace: true })
      return
    }
    void api.getInitialSetupStatus()
      .then(status => {
        if (status.NeedsInitialAdmin) navigate('/setup', { replace: true })
      })
      .catch(() => {})
  }, [navigate])

  async function handleSubmit(event: FormEvent) {
    event.preventDefault()
    setError('')
    setLoading(true)
    try {
      const result = await api.login(username, password)
      navigate(result.User.Policy?.IsAdministrator ? '/dashboard' : '/home', { replace: true })
    } catch (err) {
      setError(err instanceof Error ? err.message : '登录失败')
    } finally {
      setLoading(false)
    }
  }

  return (
    <div className="flex min-h-screen items-center justify-center bg-canvas px-4 py-10 [background-image:radial-gradient(640px_320px_at_50%_0%,rgba(56,189,248,0.09),transparent_70%)]">
      <div className="w-full max-w-[368px]">
        <div className="mb-7 flex flex-col items-center text-center">
          <img src={linlangMark} alt="Linlang" className="mb-3 h-12 w-12 rounded-xl shadow-md" />
          <h1 className="text-[22px] font-bold tracking-tight text-ink">Linlang</h1>
        </div>

        <div className="rounded-2xl border border-line-strong bg-surface p-6 shadow-lg">
          <form onSubmit={handleSubmit} className="space-y-4">
            {error && <AlertBanner tone="error">{error}</AlertBanner>}
            <Field label="用户名">
              <Input
                type="text"
                value={username}
                onChange={event => setUsername(event.target.value)}
                autoComplete="username"
                autoFocus
                required
              />
            </Field>
            <Field label="密码">
              <Input
                type="password"
                value={password}
                onChange={event => setPassword(event.target.value)}
                autoComplete="current-password"
                required
              />
            </Field>
            <Button type="submit" variant="primary" className="w-full h-10 mt-2" disabled={loading}>
              {loading ? '登录中...' : '登录'}
            </Button>
          </form>
        </div>
      </div>
    </div>
  )
}
