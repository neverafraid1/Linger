import { defineConfig } from 'vite'
import react from '@vitejs/plugin-react'
import tailwindcss from '@tailwindcss/vite'

const target = 'http://localhost:8096'
const httpRoutes = [
  '/Users', '/Sessions', '/Library', '/Items', '/Videos',
  '/Audio', '/Branding', '/Auth', '/CloudDrive', '/Collections',
  '/Devices', '/Encoding', '/Environment', '/Genres', '/Linlang',
  '/Localization', '/Notifications', '/Persons', '/Playlists', '/ScheduledTasks',
  '/Setup', '/Shows', '/Studios', '/Webhooks',
]

export default defineConfig({
  plugins: [react(), tailwindcss()],
  // 设置 base 为 /web/，让资源路径正确
  base: '/web/',
  // 构建输出到 ../web，服务器直接托管
  build: {
    outDir: '../web',
    emptyOutDir: true,
  },
  // 开发时代理 API 请求到后端
  server: {
    proxy: {
      '/System': { target, ws: true },
      ...Object.fromEntries(httpRoutes.map(route => [route, target])),
      '/socket': { target: 'ws://localhost:8096', ws: true },
    }
  }
})
