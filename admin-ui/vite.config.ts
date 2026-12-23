import { defineConfig } from 'vite'
import react from '@vitejs/plugin-react'
import tailwindcss from '@tailwindcss/vite'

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
      '/System': { target: 'http://localhost:8096', ws: true },
      '/Users': 'http://localhost:8096',
      '/Sessions': 'http://localhost:8096',
      '/Library': 'http://localhost:8096',
      '/Items': 'http://localhost:8096',
      '/Videos': 'http://localhost:8096',
      '/Audio': 'http://localhost:8096',
      '/Branding': 'http://localhost:8096',
      '/Auth': 'http://localhost:8096',
      '/CloudDrive': 'http://localhost:8096',
      '/Collections': 'http://localhost:8096',
      '/Devices': 'http://localhost:8096',
      '/Encoding': 'http://localhost:8096',
      '/Environment': 'http://localhost:8096',
      '/Genres': 'http://localhost:8096',
      '/Linlang': 'http://localhost:8096',
      '/Localization': 'http://localhost:8096',
      '/Notifications': 'http://localhost:8096',
      '/Persons': 'http://localhost:8096',
      '/Playlists': 'http://localhost:8096',
      '/ScheduledTasks': 'http://localhost:8096',
      '/Setup': 'http://localhost:8096',
      '/Shows': 'http://localhost:8096',
      '/Studios': 'http://localhost:8096',
      '/Webhooks': 'http://localhost:8096',
      '/socket': { target: 'ws://localhost:8096', ws: true },
    }
  }
})
