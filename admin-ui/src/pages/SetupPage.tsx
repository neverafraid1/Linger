import { type FormEvent, useEffect, useState } from 'react'
import { useNavigate } from 'react-router-dom'
import { api } from '../api'
import linlangMark from '../assets/linlang-mark.svg'
import { Button } from '../components/ui/button'
import { Field, Input } from '../components/ui/input'
import { AlertBanner, LoadingState } from '../components/ui/primitives'

export default function SetupPage() {
  const navigate = useNavigate()
  const [username, setUsername] = useState('')
  const [password, setPassword] = useState('')
  const [confirmation, setConfirmation] = useState('')
  const [error, setError] = useState('')
  const [loading, setLoading] = useState(true)
  const [saving, setSaving] = useState(false)

  useEffect(() => {
    void api.getInitialSetupStatus()
      .then(status => {
        if (!status.NeedsInitialAdmin) navigate('/login', { replace: true })
      })
      .catch(reason => {
        setError(reason instanceof Error ? reason.message : '无法检查初始化状态')
      })
      .finally(() => setLoading(false))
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
    <div className="flex min-h-screen items-center justify-center bg-canvas px-4 py-10 [background-image:radial-gradient(640px_320px_at_50%_0%,rgba(56,189,248,0.09),transparent_70%)]">
      <div className="w-full max-w-[368px]">
        <div className="mb-7 flex flex-col items-center text-center">
          <img src={linlangMark} alt="Linlang" className="mb-3 h-12 w-12 rounded-xl shadow-md" />
          <h1 className="text-[22px] font-bold tracking-tight text-ink">初始化管理员</h1>
        </div>

        <div className="rounded-2xl border border-line-strong bg-surface p-6 shadow-lg">
          {loading ? (
            <LoadingState />
          ) : (
            <form onSubmit={handleSubmit} className="space-y-4">
              {error && <AlertBanner tone="error">{error}</AlertBanner>}
              <Field label="用户名">
                <Input
                  value={username}
                  onChange={event => setUsername(event.target.value)}
                  autoFocus
                  required
                  autoComplete="username"
                />
              </Field>
              <Field label="密码" hint="至少 8 位">
                <Input
                  type="password"
                  value={password}
                  onChange={event => setPassword(event.target.value)}
                  minLength={8}
                  required
                  autoComplete="new-password"
                />
              </Field>
              <Field label="确认密码">
                <Input
                  type="password"
                  value={confirmation}
                  onChange={event => setConfirmation(event.target.value)}
                  minLength={8}
                  required
                  autoComplete="new-password"
                />
              </Field>
              <Button type="submit" variant="primary" className="w-full h-10 mt-2" disabled={saving}>
                {saving ? '创建中...' : '创建管理员'}
              </Button>
            </form>
          )}
        </div>
      </div>
    </div>
  )
}
