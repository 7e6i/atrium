import { defineConfig } from 'vite'
import vue from '@vitejs/plugin-vue'

const appVersion = (process.env.ATRIUM_VERSION || '').trim() || 'dev'

export default defineConfig({
  plugins: [vue()],
  define: {
    __APP_VERSION__: JSON.stringify(appVersion),
  },
  build: {
    outDir: '../server/static',
    emptyOutDir: true,
  },
  server: {
    port: 5173,
    proxy: {
      '/api': 'http://127.0.0.1:7361',
    },
  },
})
