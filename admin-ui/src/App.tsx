import { useEffect, useState, type ReactNode } from 'react'
import { Routes, Route, Navigate } from 'react-router-dom'
import { api } from './api'
import Layout from './components/Layout'
import { LoadingState } from './components/ui/primitives'
import HomePage from './pages/HomePage'
import MediaPage from './pages/MediaPage'
import LoginPage from './pages/LoginPage'
import SetupPage from './pages/SetupPage'
import DashboardPage from './pages/DashboardPage'
import UsersPage from './pages/UsersPage'
import LibrariesPage from './pages/LibrariesPage'
import LibraryDisplayPage from './pages/LibraryDisplayPage'
import SessionsPage from './pages/SessionsPage'
import ScheduledTasksPage from './pages/ScheduledTasksPage'
import LogsPage from './pages/LogsPage'
import ApiKeysPage from './pages/ApiKeysPage'
import DevicesPage from './pages/DevicesPage'
import ActivityPage from './pages/ActivityPage'
import ServerSettingsPage from './pages/ServerSettingsPage'
import PlaylistsPage from './pages/PlaylistsPage'
import SearchPage from './pages/SearchPage'
import MetadataManagerPage from './pages/MetadataManagerPage'
import CollectionsPage from './pages/CollectionsPage'
import EnhancementsPage from './pages/EnhancementsPage'
import SmartCurationPage from './pages/SmartCurationPage'
import CloudDrivePage from './pages/CloudDrivePage'
import DirectLinkPage from './pages/DirectLinkPage'
import PosterizarrPage from './pages/PosterizarrPage'
import WebhooksPage from './pages/WebhooksPage'
import ScrobbleProviderPage from './pages/ScrobbleProviderPage'
import PlaybackStatsPage from './pages/PlaybackStatsPage'
import EmbyMigrationPage from './pages/EmbyMigrationPage'

function RequireAuth({ children }: { children: ReactNode }) {
  if (!api.isLoggedIn()) return <Navigate to="/login" replace />
  return <>{children}</>
}

function RequireAdmin({ children }: { children: ReactNode }) {
  const cached = api.getCachedUserSummary()
  const [allowed, setAllowed] = useState<boolean | null>(() => (cached ? cached.isAdmin : null))

  useEffect(() => {
    if (allowed !== null) return
    const userId = api.getCurrentUserId()
    if (!userId) {
      setAllowed(false)
      return
    }
    let cancelled = false
    void api.getUser(userId)
      .then(user => { if (!cancelled) setAllowed(user.Policy?.IsAdministrator === true) })
      .catch(() => { if (!cancelled) setAllowed(false) })
    return () => { cancelled = true }
  }, [allowed])

  if (allowed === null) return <LoadingState />
  if (!allowed) return <Navigate to="/home" replace />
  return <>{children}</>
}

function DefaultLanding() {
  const cached = api.getCachedUserSummary()
  const [target, setTarget] = useState<string | null>(() => {
    if (cached) return cached.isAdmin ? '/dashboard' : '/home'
    return null
  })

  useEffect(() => {
    if (target) return
    const userId = api.getCurrentUserId()
    if (!userId) {
      setTarget('/home')
      return
    }
    void api.getUser(userId)
      .then(user => setTarget(user.Policy?.IsAdministrator ? '/dashboard' : '/home'))
      .catch(() => setTarget('/home'))
  }, [target])

  if (!target) return <LoadingState />
  return <Navigate to={target} replace />
}

export default function App() {
  return (
    <Routes>
      <Route path="/login" element={<LoginPage />} />
      <Route path="/setup" element={<SetupPage />} />
      <Route path="/" element={<RequireAuth><Layout /></RequireAuth>}>
        <Route index element={<DefaultLanding />} />
        <Route path="home" element={<HomePage />} />
        <Route path="dashboard" element={<RequireAdmin><DashboardPage /></RequireAdmin>} />
        <Route path="playback-stats" element={<RequireAdmin><PlaybackStatsPage /></RequireAdmin>} />
        <Route path="media" element={<MediaPage />} />
        <Route path="metadata" element={<RequireAdmin><MetadataManagerPage /></RequireAdmin>} />
        <Route path="collections" element={<CollectionsPage />} />
        <Route path="search" element={<SearchPage />} />
        <Route path="users" element={<RequireAdmin><UsersPage /></RequireAdmin>} />
        <Route path="libraries" element={<RequireAdmin><LibrariesPage /></RequireAdmin>} />
        <Route path="library-display" element={<LibraryDisplayPage />} />
        <Route path="enhancements" element={<RequireAdmin><EnhancementsPage /></RequireAdmin>} />
        <Route path="smart-curation" element={<RequireAdmin><SmartCurationPage /></RequireAdmin>} />
        <Route path="clouddrive" element={<RequireAdmin><CloudDrivePage /></RequireAdmin>} />
        <Route path="direct-link" element={<RequireAdmin><DirectLinkPage /></RequireAdmin>} />
        <Route path="posterizarr" element={<RequireAdmin><PosterizarrPage /></RequireAdmin>} />
        <Route path="webhooks" element={<RequireAdmin><WebhooksPage /></RequireAdmin>} />
        <Route path="trakt" element={<ScrobbleProviderPage key="trakt" provider="trakt" />} />
        <Route path="ducklog" element={<ScrobbleProviderPage key="ducklog" provider="ducklog" />} />
        <Route path="playlists" element={<PlaylistsPage />} />
        <Route path="sessions" element={<RequireAdmin><SessionsPage /></RequireAdmin>} />
        <Route path="tasks" element={<RequireAdmin><ScheduledTasksPage /></RequireAdmin>} />
        <Route path="logs" element={<RequireAdmin><LogsPage /></RequireAdmin>} />
        <Route path="apikeys" element={<RequireAdmin><ApiKeysPage /></RequireAdmin>} />
        <Route path="devices" element={<RequireAdmin><DevicesPage /></RequireAdmin>} />
        <Route path="activity" element={<RequireAdmin><ActivityPage /></RequireAdmin>} />
        <Route path="emby-migration" element={<RequireAdmin><EmbyMigrationPage /></RequireAdmin>} />
        <Route path="settings" element={<RequireAdmin><ServerSettingsPage /></RequireAdmin>} />
      </Route>
      <Route path="*" element={<Navigate to="/" replace />} />
    </Routes>
  )
}
