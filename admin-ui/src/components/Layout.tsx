import { Outlet, NavLink, useLocation, useNavigate } from 'react-router-dom'
import { useEffect, useMemo, useState } from 'react'
import type { LucideIcon } from 'lucide-react'
import {
  Activity,
  ChevronDown,
  Clock3,
  Film,
  Folder,
  Home,
  KeyRound,
  LayoutDashboard,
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
  Sun,
  Users,
  X,
} from 'lucide-react'
import { api } from '../api'
import lingerMark from '../assets/linger-mark.svg'

type NavItem = { to: string; label: string; icon: LucideIcon }
type NavGroup = { label: string; items: NavItem[] }

const navGroups: NavGroup[] = [
  {
    label: '媒体',
    items: [
      { to: '/home', label: '首页', icon: Home },
      { to: '/library-display', label: '媒体库显示', icon: Folder },
      { to: '/media', label: '媒体内容', icon: Film },
      { to: '/collections', label: '合集', icon: PlaySquare },
      { to: '/playlists', label: '播放列表', icon: ListVideo },
      { to: '/search', label: '搜索', icon: Search },
    ],
  },
  {
    label: 'Linger Server',
    items: [
      { to: '/dashboard', label: '控制台', icon: LayoutDashboard },
      { to: '/settings', label: '通用', icon: Settings },
      { to: '/users', label: '用户', icon: Users },
      { to: '/libraries', label: '媒体库', icon: Folder },
      { to: '/metadata', label: '元数据管理器', icon: PenLine },
      { to: '/sessions', label: '活跃会话', icon: MonitorSmartphone },
      { to: '/tasks', label: '计划任务', icon: Clock3 },
    ],
  },
  {
    label: '设备',
    items: [
      { to: '/devices', label: '设备', icon: Smartphone },
    ],
  },
  {
    label: '高级',
    items: [
      { to: '/apikeys', label: 'API 密钥', icon: KeyRound },
      { to: '/activity', label: '活动', icon: Activity },
      { to: '/logs', label: '日志', icon: ScrollText },
    ],
  },
]

const adminOnlyPaths = new Set([
  '/dashboard', '/settings', '/users', '/libraries', '/metadata',
  '/sessions', '/tasks', '/apikeys', '/activity', '/logs',
])

function initialCollapsedGroups(): Set<string> {
  try {
    const value = JSON.parse(localStorage.getItem('admin-nav-collapsed') || '[]')
    return new Set(Array.isArray(value) ? value.filter(item => typeof item === 'string') : [])
  } catch {
    return new Set()
  }
}

export default function Layout() {
  const navigate = useNavigate()
  const location = useLocation()
  const [theme, setTheme] = useState<'dark' | 'light'>(
    () => (localStorage.getItem('theme') as 'dark' | 'light') || 'dark'
  )
  const [collapsedGroups, setCollapsedGroups] = useState(initialCollapsedGroups)
  const [mobileOpen, setMobileOpen] = useState(false)
  const [serverVersion, setServerVersion] = useState('')
  const [isAdmin, setIsAdmin] = useState(false)

  useEffect(() => {
    document.documentElement.setAttribute('data-theme', theme)
    localStorage.setItem('theme', theme)
  }, [theme])

  useEffect(() => {
    void api.getSystemInfo().then(info => setServerVersion(info.Version || '')).catch(() => {})
  }, [])

  useEffect(() => {
    const userId = api.getCurrentUserId()
    if (!userId) return
    void api.getUser(userId)
      .then(user => setIsAdmin(user.Policy?.IsAdministrator === true))
      .catch(() => setIsAdmin(false))
  }, [])

  const visibleNavGroups = useMemo(
    () => navGroups
      .map(group => ({
        ...group,
        items: group.items.filter(item => isAdmin || !adminOnlyPaths.has(item.to)),
      }))
      .filter(group => group.items.length > 0),
    [isAdmin],
  )

  useEffect(() => {
    setMobileOpen(false)
  }, [location.pathname])

  const activeGroup = useMemo(
    () => visibleNavGroups.find(group => group.items.some(item => item.to === location.pathname))?.label,
    [location.pathname, visibleNavGroups]
  )

  useEffect(() => {
    if (!activeGroup || !collapsedGroups.has(activeGroup)) return
    setCollapsedGroups(current => {
      const next = new Set(current)
      next.delete(activeGroup)
      localStorage.setItem('admin-nav-collapsed', JSON.stringify(Array.from(next)))
      return next
    })
  }, [activeGroup, collapsedGroups])

  function toggleGroup(label: string) {
    setCollapsedGroups(current => {
      const next = new Set(current)
      if (next.has(label)) next.delete(label)
      else next.add(label)
      localStorage.setItem('admin-nav-collapsed', JSON.stringify(Array.from(next)))
      return next
    })
  }

  async function handleLogout() {
    await api.logout().catch(() => {})
    navigate('/login')
  }

  return (
    <div className="admin-shell">
      {mobileOpen && <button className="admin-sidebar-scrim" aria-label="关闭导航" onClick={() => setMobileOpen(false)} />}
      <aside className={`admin-sidebar ${mobileOpen ? 'open' : ''}`}>
        <div className="admin-brand">
          <img className="admin-brand-mark" src={lingerMark} alt="Linger" />
          <div className="admin-brand-copy">
            <div>Linger{serverVersion && <span className="admin-brand-version"> {serverVersion}</span>}</div>
            <small>管理控制台</small>
          </div>
          <button className="admin-mobile-close" title="关闭导航" onClick={() => setMobileOpen(false)}><X size={19} /></button>
        </div>

        <nav className="admin-nav" aria-label="管理导航">
          {visibleNavGroups.map(group => {
            const collapsed = collapsedGroups.has(group.label)
            return (
              <section key={group.label} className="admin-nav-group">
                <button
                  className="admin-nav-group-toggle"
                  type="button"
                  aria-expanded={!collapsed}
                  onClick={() => toggleGroup(group.label)}
                >
                  <span>{group.label}</span>
                  <ChevronDown size={16} className={collapsed ? 'collapsed' : ''} />
                </button>
                {!collapsed && group.items.map(item => {
                  const Icon = item.icon
                  return (
                    <NavLink key={item.to} to={item.to} className={({ isActive }) => `admin-nav-item${isActive ? ' active' : ''}`}>
                      <Icon size={19} strokeWidth={2} />
                      <span>{item.label}</span>
                    </NavLink>
                  )
                })}
              </section>
            )
          })}
        </nav>

        <div className="admin-sidebar-footer">
          <button onClick={() => setTheme(current => current === 'dark' ? 'light' : 'dark')} title={theme === 'dark' ? '切换到亮色模式' : '切换到暗色模式'}>
            {theme === 'dark' ? <Sun size={19} /> : <Moon size={19} />}
            <span>{theme === 'dark' ? '亮色模式' : '暗色模式'}</span>
          </button>
          <button onClick={handleLogout}>
            <LogOut size={19} />
            <span>退出登录</span>
          </button>
        </div>
      </aside>

      <div className="admin-main-column">
        <header className="admin-mobile-header">
          <button className="icon-btn" title="打开导航" onClick={() => setMobileOpen(true)}><Menu size={20} /></button>
          <img className="admin-mobile-mark" src={lingerMark} alt="" />
          <strong>Linger{serverVersion && ` ${serverVersion}`}</strong>
        </header>
        <main className="admin-main"><Outlet /></main>
      </div>
    </div>
  )
}
