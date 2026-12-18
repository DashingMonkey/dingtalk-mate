import { defineConfig } from 'vite';
import react from '@vitejs/plugin-react';

export default defineConfig(({ command }) => ({
  plugins: [
    react(),
    {
      name: 'dev-only-csp',
      transformIndexHtml: (html) =>
        command === 'serve' ? html.replace("script-src 'self'", "script-src 'self' 'unsafe-inline'") : html,
    },
  ],
  base: './',
  server: { host: '127.0.0.1', port: 5173, strictPort: true },
  build: { chunkSizeWarningLimit: 1600, reportCompressedSize: false },
}));
