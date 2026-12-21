import { lazy, Suspense } from 'react'
import { Routes, Route, Navigate } from 'react-router-dom'
import { api } from './api'
import Layout from './components/Layout'

const HomePage = lazy(() => import('./pages/HomePage'))
const MediaPage = lazy(() => import('./pages/MediaPage'))
const LoginPage = lazy(() => import('./pages/LoginPage'))
const SetupPage = lazy(() => import('./pages/SetupPage'))
const DashboardPage = lazy(() => import('./pages/DashboardPage'))
const UsersPage = lazy(() => import('./pages/UsersPage'))
const LibrariesPage = lazy(() => import('./pages/LibrariesPage'))
const LibraryDisplayPage = lazy(() => import('./pages/LibraryDisplayPage'))
const SessionsPage = lazy(() => import('./pages/SessionsPage'))
const ScheduledTasksPage = lazy(() => import('./pages/ScheduledTasksPage'))
const LogsPage = lazy(() => import('./pages/LogsPage'))
const ApiKeysPage = lazy(() => import('./pages/ApiKeysPage'))
const DevicesPage = lazy(() => import('./pages/DevicesPage'))
const ActivityPage = lazy(() => import('./pages/ActivityPage'))
const ServerSettingsPage = lazy(() => import('./pages/ServerSettingsPage'))
const PlaylistsPage = lazy(() => import('./pages/PlaylistsPage'))
const SearchPage = lazy(() => import('./pages/SearchPage'))
const MetadataManagerPage = lazy(() => import('./pages/MetadataManagerPage'))
const CollectionsPage = lazy(() => import('./pages/CollectionsPage'))

function RequireAuth({ children }: { children: React.ReactNode }) {
  if (!api.isLoggedIn()) return <Navigate to="/login" replace />
  return <>{children}</>
}

export default function App() {
  return (
    <Suspense fallback={<div className="text-muted" style={{ padding: 24 }}>加载中...</div>}>
      <Routes>
        <Route path="/login" element={<LoginPage />} />
        <Route path="/setup" element={<SetupPage />} />
        <Route path="/" element={<RequireAuth><Layout /></RequireAuth>}>
          <Route index element={<Navigate to="/home" replace />} />
          <Route path="home" element={<HomePage />} />
          <Route path="dashboard" element={<DashboardPage />} />
          <Route path="media" element={<MediaPage />} />
          <Route path="metadata" element={<MetadataManagerPage />} />
          <Route path="collections" element={<CollectionsPage />} />
          <Route path="search" element={<SearchPage />} />
          <Route path="users" element={<UsersPage />} />
          <Route path="libraries" element={<LibrariesPage />} />
          <Route path="library-display" element={<LibraryDisplayPage />} />
          <Route path="playlists" element={<PlaylistsPage />} />
          <Route path="sessions" element={<SessionsPage />} />
          <Route path="tasks" element={<ScheduledTasksPage />} />
          <Route path="logs" element={<LogsPage />} />
          <Route path="apikeys" element={<ApiKeysPage />} />
          <Route path="devices" element={<DevicesPage />} />
          <Route path="activity" element={<ActivityPage />} />
          <Route path="settings" element={<ServerSettingsPage />} />
        </Route>
        <Route path="*" element={<Navigate to="/" replace />} />
      </Routes>
    </Suspense>
  )
}
