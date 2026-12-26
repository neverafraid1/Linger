import { lazy, type ReactNode } from 'react'
import { Routes, Route, Navigate } from 'react-router-dom'
import { api } from './api'
import { useCurrentUser } from './lib/useCurrentUser'
import Layout from './components/Layout'
import { LoadingState } from './components/ui/primitives'
import HomePage from './pages/HomePage'
import MediaPage from './pages/MediaPage'
import LoginPage from './pages/LoginPage'
import SetupPage from './pages/SetupPage'
import LibraryDisplayPage from './pages/LibraryDisplayPage'
import PlaylistsPage from './pages/PlaylistsPage'
import SearchPage from './pages/SearchPage'
import CollectionsPage from './pages/CollectionsPage'
import ScrobbleProviderPage from './pages/ScrobbleProviderPage'

const DashboardPage = lazy(() => import('./pages/DashboardPage'))
const UsersPage = lazy(() => import('./pages/UsersPage'))
const LibrariesPage = lazy(() => import('./pages/LibrariesPage'))
const SessionsPage = lazy(() => import('./pages/SessionsPage'))
const ScheduledTasksPage = lazy(() => import('./pages/ScheduledTasksPage'))
const LogsPage = lazy(() => import('./pages/LogsPage'))
const ApiKeysPage = lazy(() => import('./pages/ApiKeysPage'))
const DevicesPage = lazy(() => import('./pages/DevicesPage'))
const ActivityPage = lazy(() => import('./pages/ActivityPage'))
const ServerSettingsPage = lazy(() => import('./pages/ServerSettingsPage'))
const MetadataManagerPage = lazy(() => import('./pages/MetadataManagerPage'))
const EnhancementsPage = lazy(() => import('./pages/EnhancementsPage'))
const SmartCurationPage = lazy(() => import('./pages/SmartCurationPage'))
const CloudDrivePage = lazy(() => import('./pages/CloudDrivePage'))
const DirectLinkPage = lazy(() => import('./pages/DirectLinkPage'))
const PosterizarrPage = lazy(() => import('./pages/PosterizarrPage'))
const WebhooksPage = lazy(() => import('./pages/WebhooksPage'))
const PlaybackStatsPage = lazy(() => import('./pages/PlaybackStatsPage'))
const EmbyMigrationPage = lazy(() => import('./pages/EmbyMigrationPage'))

function RequireAuth({ children }: { children: ReactNode }) {
  if (!api.isLoggedIn()) return <Navigate to="/login" replace />
  return <>{children}</>
}

function RequireAdmin({ children }: { children: ReactNode }) {
  const { loading, isAdmin } = useCurrentUser()
  if (loading) return <LoadingState />
  if (!isAdmin) return <Navigate to="/home" replace />
  return <>{children}</>
}

function DefaultLanding() {
  const { loading, isAdmin } = useCurrentUser()
  if (loading) return <LoadingState />
  return <Navigate to={isAdmin ? '/dashboard' : '/home'} replace />
}

export default function App() {
  return (
    <Routes>
      <Route path="/login" element={<LoginPage />} />
      <Route path="/setup" element={<SetupPage />} />
      <Route path="/" element={<RequireAuth><Layout key={api.getCurrentUserId()} /></RequireAuth>}>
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
