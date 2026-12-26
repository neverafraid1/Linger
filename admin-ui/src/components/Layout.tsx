import { Outlet, NavLink, useLocation, useNavigate } from 'react-router-dom'
import { Suspense, useCallback, useEffect, useMemo, useRef, useState, type ComponentType, type FormEvent } from 'react'
import {
  Activity,
  ArrowRightLeft,
  BarChart3,
  Clock3,
  Cloud,
  Clapperboard,
  Film,
  FolderKanban,
  Home,
  ImagePlus,
  KeyRound,
  LayoutDashboard,
  Link2,
  ListOrdered,
  ListVideo,
  LogOut,
  Menu,
  MonitorSmartphone,
  Moon,
  PenLine,
  PlaySquare,
  ScrollText,
  Search,
  Settings,
  Smartphone,
  Sparkles,
  Sun,
  Users,
  Webhook,
  X,
  Zap,
} from 'lucide-react'
import { api, formatVersionBadge, userSummary } from '../api'
import linlangMark from '../assets/linlang-mark.svg'
import { getCachedView, setCachedView } from '../lib/viewCache'
import { cn } from '../lib/utils'
import type { CurrentUserContext } from '../lib/useCurrentUser'
import { AlertBanner, LoadingState } from './ui/primitives'
import { Button } from './ui/button'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuLabel,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from './ui/dropdown-menu'

function DuckIcon({ className, strokeWidth = 2 }: { className?: string; strokeWidth?: number }) {
  return (
    <svg
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth={strokeWidth}
      strokeLinecap="round"
      strokeLinejoin="round"
      className={className}
      aria-hidden="true"
    >
      <path d="M10.5 11.5C10.2 9.8 10 8.8 10 7.8a3.8 3.8 0 0 1 7.4-1.1l3.1.9c.7.2.7 1.3 0 1.6l-3 .7c-.3.8-.5 1.3-.1 2 1.4 1.2 2.1 2.8 1.6 4.7-.6 2.1-2.5 3.4-5.2 3.4H8.6C5.2 20 3 17.8 3 14.5c0-.9.1-1.7.4-2.4.2-.5.9-.5 1.2-.1.9 1 2.3 1.4 3.9 1.1.9-.2 1.6-.8 2-1.6Z" />
      <path d="M8.5 16c1.6.9 4 .8 5.4-.4" />
      <circle cx="14.2" cy="7.2" r="0.85" fill="currentColor" stroke="none" />
    </svg>
  )
}

type NavItem = {
  to: string
  label: string
  icon: ComponentType<{ className?: string; strokeWidth?: number }>
  adminOnly?: boolean
}
type NavGroup = { label: string; items: NavItem[] }

const navGroups: NavGroup[] = [
  {
    label: '概览',
    items: [
      { to: '/dashboard', label: '控制台', icon: LayoutDashboard, adminOnly: true },
      { to: '/playback-stats', label: '播放统计', icon: BarChart3, adminOnly: true },
      { to: '/home', label: '首页', icon: Home },
      { to: '/media', label: '媒体浏览', icon: Film },
      { to: '/collections', label: '合集', icon: PlaySquare },
      { to: '/playlists', label: '播放列表', icon: ListVideo },
    ],
  },
  {
    label: '管理',
    items: [
      { to: '/libraries', label: '媒体库', icon: FolderKanban, adminOnly: true },
      { to: '/metadata', label: '元数据', icon: PenLine, adminOnly: true },
      { to: '/users', label: '用户', icon: Users, adminOnly: true },
      { to: '/sessions', label: '活跃会话', icon: MonitorSmartphone, adminOnly: true },
      { to: '/devices', label: '设备', icon: Smartphone, adminOnly: true },
    ],
  },
  {
    label: '扩展',
    items: [
      { to: '/enhancements', label: '媒体增强', icon: Zap, adminOnly: true },
      { to: '/smart-curation', label: '智能编排', icon: Sparkles, adminOnly: true },
      { to: '/clouddrive', label: 'CloudDrive2', icon: Cloud, adminOnly: true },
      { to: '/direct-link', label: '302 直链', icon: Link2, adminOnly: true },
      { to: '/posterizarr', label: 'Posterizarr', icon: ImagePlus, adminOnly: true },
      { to: '/webhooks', label: 'Webhooks', icon: Webhook, adminOnly: true },
      { to: '/ducklog', label: 'DuckLog', icon: DuckIcon },
      { to: '/trakt', label: 'Trakt', icon: Clapperboard },
    ],
  },
  {
    label: '系统',
    items: [
      { to: '/tasks', label: '计划任务', icon: Clock3, adminOnly: true },
      { to: '/logs', label: '日志', icon: ScrollText, adminOnly: true },
      { to: '/activity', label: '活动', icon: Activity, adminOnly: true },
      { to: '/apikeys', label: 'API 密钥', icon: KeyRound, adminOnly: true },
      { to: '/emby-migration', label: 'Emby 迁移', icon: ArrowRightLeft, adminOnly: true },
      { to: '/settings', label: '系统设置', icon: Settings, adminOnly: true },
    ],
  },
]

const ROUTE_TITLES: Record<string, string> = {
  ...Object.fromEntries(navGroups.flatMap(group => group.items.map(({ to, label }) => [to, label]))),
  '/search': '搜索',
  '/library-display': '媒体库显示',
}

export default function Layout() {
  const navigate = useNavigate()
  const location = useLocation()
  const searchInputRef = useRef<HTMLInputElement>(null)
  const mainRef = useRef<HTMLElement>(null)
  const [theme, setTheme] = useState<'dark' | 'light'>(
    () => (localStorage.getItem('theme') as 'dark' | 'light') || 'dark',
  )
  const [mobileOpen, setMobileOpen] = useState(false)
  const [serverVersion, setServerVersion] = useState(() => getCachedView<string>('layout:version') || '')
  const [currentUser, setCurrentUser] = useState(api.getCachedUserSummary)
  const [userLoading, setUserLoading] = useState(!currentUser)
  const userRequest = useRef(0)
  const [userError, setUserError] = useState('')
  const [quickSearch, setQuickSearch] = useState('')

  const isAdmin = currentUser?.isAdmin === true

  useEffect(() => {
    document.documentElement.setAttribute('data-theme', theme)
    document.documentElement.style.backgroundColor = theme === 'light' ? '#f6f7f9' : '#0b0e14'
    localStorage.setItem('theme', theme)
  }, [theme])

  useEffect(() => {
    void api.getSystemInfo()
      .then(info => {
        const version = info.Version || ''
        setServerVersion(version)
        setCachedView('layout:version', version)
      })
      .catch(error => console.warn('Failed to load system info:', error))
  }, [])

  const loadCurrentUser = useCallback(() => {
    const seq = ++userRequest.current
    const userId = api.getCurrentUserId()
    setUserError('')
    if (!userId) {
      setCurrentUser(null)
      setUserLoading(false)
      return
    }
    void api.getUser(userId)
      .then(user => {
        if (seq === userRequest.current) setCurrentUser(userSummary(user))
      })
      .catch(error => {
        if (seq === userRequest.current) setUserError(error instanceof Error ? error.message : '无法加载当前用户')
      })
      .finally(() => {
        if (seq === userRequest.current) setUserLoading(false)
      })
  }, [])

  useEffect(() => {
    loadCurrentUser()
    window.addEventListener('linlang:user-updated', loadCurrentUser)
    return () => {
      userRequest.current++
      window.removeEventListener('linlang:user-updated', loadCurrentUser)
    }
  }, [loadCurrentUser])

  useEffect(() => {
    setMobileOpen(false)
    mainRef.current?.scrollTo({ top: 0 })
  }, [location.pathname])

  useEffect(() => {
    if (location.pathname === '/search') {
      const q = new URLSearchParams(location.search).get('q') || ''
      setQuickSearch(q)
    }
  }, [location.pathname, location.search])

  useEffect(() => {
    function onKeyDown(event: KeyboardEvent) {
      if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === 'k') {
        event.preventDefault()
        searchInputRef.current?.focus()
        searchInputRef.current?.select()
      }
    }
    window.addEventListener('keydown', onKeyDown)
    return () => window.removeEventListener('keydown', onKeyDown)
  }, [])

  const visibleGroups = useMemo(
    () => navGroups
      .map(group => ({
        ...group,
        items: group.items.filter(item => isAdmin || !item.adminOnly),
      }))
      .filter(group => group.items.length > 0),
    [isAdmin],
  )

  const pageTitle = ROUTE_TITLES[location.pathname] || 'Linlang'

  function handleQuickSearch(event: FormEvent) {
    event.preventDefault()
    const term = quickSearch.trim()
    navigate(term ? `/search?q=${encodeURIComponent(term)}` : '/search')
  }

  async function handleLogout() {
    await api.logout().catch(() => {})
    navigate('/login')
  }

  const userName = currentUser?.name || '用户'
  const versionBadge = formatVersionBadge(serverVersion)

  return (
    <div className="flex h-screen overflow-hidden bg-canvas text-ink">
      {mobileOpen && (
        <div
          className="fixed inset-0 z-40 bg-slate-950/60 backdrop-blur-[2px] lg:hidden"
          onClick={() => setMobileOpen(false)}
        />
      )}

      <aside
        className={cn(
          'fixed inset-y-0 left-0 z-50 flex w-[232px] shrink-0 flex-col border-r border-line bg-sidebar transition-transform duration-200 lg:static lg:translate-x-0',
          mobileOpen ? 'translate-x-0 shadow-2xl' : '-translate-x-full',
        )}
      >
        <div className="flex h-14 items-center justify-between border-b border-line px-4">
          <button
            type="button"
            onClick={() => navigate(isAdmin ? '/dashboard' : '/home')}
            className="flex items-center gap-2.5 min-w-0 text-left focus:outline-none"
          >
            <img src={linlangMark} alt="Linlang" className="h-7 w-7 shrink-0 rounded-lg" />
            <div className="flex items-baseline gap-1.5 min-w-0">
              <span className="text-[15px] font-bold tracking-tight text-ink">Linlang</span>
              {versionBadge && (
                <span className="font-mono text-[11px] text-ink-faint truncate">{versionBadge}</span>
              )}
            </div>
          </button>
          <Button
            variant="ghost"
            size="icon-sm"
            className="lg:hidden"
            aria-label="关闭导航"
            onClick={() => setMobileOpen(false)}
          >
            <X className="h-4 w-4" />
          </Button>
        </div>

        <nav className="flex-1 overflow-y-auto px-2.5 py-3 space-y-5" aria-label="主导航">
          {visibleGroups.map(group => (
            <div key={group.label}>
              <div className="mb-1.5 px-2.5 text-[11px] font-semibold uppercase tracking-wider text-ink-faint">
                {group.label}
              </div>
              <div className="space-y-0.5">
                {group.items.map(item => {
                  const Icon = item.icon
                  return (
                    <NavLink
                      key={item.to}
                      to={item.to}
                      className={({ isActive }) =>
                        cn(
                          'relative flex h-9 items-center gap-2.5 rounded-lg px-2.5 text-[13.5px] font-medium transition-colors',
                          isActive
                            ? 'bg-accent-soft text-accent font-semibold before:absolute before:left-0 before:top-2 before:bottom-2 before:w-[3px] before:rounded-r-full before:bg-accent'
                            : 'text-ink-muted hover:bg-subtle hover:text-ink',
                        )
                      }
                    >
                      <Icon className="h-[17px] w-[17px] shrink-0" strokeWidth={1.85} />
                      <span className="truncate">{item.label}</span>
                    </NavLink>
                  )
                })}
              </div>
            </div>
          ))}
        </nav>
      </aside>

      <div className="flex min-w-0 flex-1 flex-col">
        <header className="sticky top-0 z-30 flex h-14 shrink-0 items-center justify-between gap-3 border-b border-line bg-canvas/85 px-4 backdrop-blur-md lg:px-7">
          <div className="flex items-center gap-2.5 min-w-0">
            <Button
              variant="ghost"
              size="icon"
              className="lg:hidden"
              aria-label="打开导航"
              onClick={() => setMobileOpen(true)}
            >
              <Menu className="h-5 w-5" />
            </Button>
            <span className="text-sm font-semibold text-ink truncate">{pageTitle}</span>
          </div>

          <div className="flex items-center gap-2">
            <form onSubmit={handleQuickSearch} className="relative hidden sm:block w-56 md:w-64">
              <Search className="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-ink-faint" />
              <input
                ref={searchInputRef}
                value={quickSearch}
                onChange={event => setQuickSearch(event.target.value)}
                placeholder="搜索媒体..."
                aria-label="搜索媒体"
                className="h-8 w-full rounded-lg border border-line bg-surface pl-8 pr-11 text-xs text-ink placeholder:text-ink-faint transition-colors hover:border-line-strong focus:border-accent focus:outline-none focus:ring-2 focus:ring-accent/20"
              />
              <kbd className="pointer-events-none absolute right-2 top-1/2 -translate-y-1/2 rounded border border-line bg-subtle px-1 py-0.5 font-mono text-[10px] text-ink-faint">
                ⌘K
              </kbd>
            </form>

            <Button
              variant="ghost"
              size="icon"
              className="sm:hidden"
              aria-label="搜索"
              onClick={() => navigate('/search')}
            >
              <Search className="h-4 w-4" />
            </Button>

            <a
              href="https://github.com/neverafraid1/Linlang"
              target="_blank"
              rel="noopener noreferrer"
              title="GitHub"
              aria-label="GitHub 仓库"
              className="inline-flex h-8 w-8 items-center justify-center rounded-lg text-ink-muted transition-colors hover:bg-subtle hover:text-ink focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-accent/30"
            >
              <svg viewBox="0 0 24 24" fill="currentColor" className="h-4 w-4" aria-hidden="true">
                <path d="M12 .5C5.648.5.5 5.648.5 12c0 5.084 3.292 9.395 7.865 10.918.575.106.785-.25.785-.556 0-.274-.01-1-.015-1.962-3.2.695-3.875-1.542-3.875-1.542-.523-1.328-1.277-1.682-1.277-1.682-1.044-.714.079-.7.079-.7 1.154.081 1.762 1.185 1.762 1.185 1.026 1.758 2.692 1.25 3.348.956.104-.743.402-1.25.73-1.538-2.555-.29-5.242-1.278-5.242-5.687 0-1.256.449-2.283 1.185-3.088-.119-.291-.514-1.461.112-3.046 0 0 .967-.31 3.168 1.18a11.03 11.03 0 0 1 2.885-.388c.979.005 1.965.132 2.885.388 2.2-1.49 3.166-1.18 3.166-1.18.628 1.585.233 2.755.114 3.046.738.805 1.184 1.832 1.184 3.088 0 4.42-2.691 5.393-5.254 5.678.413.356.781 1.058.781 2.132 0 1.54-.014 2.782-.014 3.16 0 .309.208.668.791.555C20.212 21.391 23.5 17.082 23.5 12 23.5 5.648 18.352.5 12 .5Z" />
              </svg>
            </a>

            <Button
              variant="ghost"
              size="icon"
              title={theme === 'dark' ? '浅色模式' : '深色模式'}
              aria-label={theme === 'dark' ? '浅色模式' : '深色模式'}
              onClick={() => setTheme(current => (current === 'dark' ? 'light' : 'dark'))}
            >
              {theme === 'dark' ? <Sun className="h-4 w-4" /> : <Moon className="h-4 w-4" />}
            </Button>

            <DropdownMenu>
              <DropdownMenuTrigger asChild>
                <button
                  type="button"
                  aria-label="账户菜单"
                  className="flex h-8 items-center gap-2 rounded-lg border border-line bg-surface pl-1.5 pr-2.5 text-xs font-medium text-ink transition-colors hover:bg-subtle focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-accent/30"
                >
                  <span className="flex h-5 w-5 items-center justify-center rounded-full bg-accent-soft text-[11px] font-bold text-accent">
                    {userName.charAt(0).toUpperCase()}
                  </span>
                  <span className="hidden sm:inline max-w-[96px] truncate">{userName}</span>
                </button>
              </DropdownMenuTrigger>
              <DropdownMenuContent align="end">
                <DropdownMenuLabel>
                  <div className="font-semibold text-ink truncate">{userName}</div>
                  <div className="text-[11px] text-ink-faint">{isAdmin ? '管理员' : '普通用户'}</div>
                </DropdownMenuLabel>
                <DropdownMenuSeparator />
                <DropdownMenuItem onSelect={() => navigate('/library-display')}>
                  <ListOrdered className="h-4 w-4 text-ink-muted" />
                  媒体库显示顺序
                </DropdownMenuItem>
                <DropdownMenuSeparator />
                <DropdownMenuItem danger onSelect={() => void handleLogout()}>
                  <LogOut className="h-4 w-4" />
                  退出登录
                </DropdownMenuItem>
              </DropdownMenuContent>
            </DropdownMenu>
          </div>
        </header>

        <main ref={mainRef} className="admin-main flex-1 overflow-y-auto [scrollbar-gutter:stable] px-4 py-5 lg:px-7 lg:py-6">
          <div className="mx-auto w-full max-w-[1380px]">
            {userError && (
              <AlertBanner
                tone="error"
                action={
                  <Button variant="secondary" size="sm" onClick={loadCurrentUser}>
                    重试
                  </Button>
                }
              >
                加载账户信息失败：{userError}
              </AlertBanner>
            )}
            <div key={location.pathname} className="page-enter">
              <Suspense fallback={<LoadingState />}>
                <Outlet context={{
                  user: currentUser, isAdmin, loading: userLoading, refresh: loadCurrentUser,
                } satisfies CurrentUserContext} />
              </Suspense>
            </div>
          </div>
        </main>
      </div>
    </div>
  )
}
