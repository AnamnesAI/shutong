import { defineConfig } from 'vite'
import react from '@vitejs/plugin-react'
import tailwindcss from '@tailwindcss/vite'
import { readFileSync } from 'fs'
import { resolve } from 'path'

// 版本号唯一权威：src-tauri/tauri.conf.json（构建时注入，UI 不再硬编码）
const appVersion = JSON.parse(readFileSync('../src-tauri/tauri.conf.json', 'utf-8')).version

// 产物进 ui/dist；base 用 /ui/ 配合内核路由（assets 同前缀）
export default defineConfig({
  define: { __APP_VERSION__: JSON.stringify(appVersion) },
  plugins: [tailwindcss(), react()],
  base: '/ui/',
  resolve: { alias: { '@': resolve(import.meta.dirname, 'src') } },
  build: { rollupOptions: { input: {
    main: resolve(import.meta.dirname, 'index.html'),
  } } },
  server: { proxy: { '/api': 'http://127.0.0.1:8431' } },
})
