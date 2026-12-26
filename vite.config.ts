import { defineConfig } from 'vite';
import react from '@vitejs/plugin-react';

function relaxDevCsp(html: string): string {
  return html.replace(
    /(<meta\s+[^>]*http-equiv=["']Content-Security-Policy["'][^>]*content=["'])([^"']+)(["'][^>]*>)/i,
    (_full, prefix: string, content: string, suffix: string) => {
      const updated = content
        .replace(/(script-src\s+[^;]*)/i, (m) => (m.includes("'unsafe-inline'") ? m : `${m} 'unsafe-inline'`))
        .replace(/(connect-src\s+[^;]*)/i, (m) => (m.includes('ws://127.0.0.1:5173') ? m : `${m} ws://127.0.0.1:5173`));
      return `${prefix}${updated}${suffix}`;
    },
  );
}

export default defineConfig(({ command }) => ({
  plugins: [
    react(),
    {
      name: 'dev-only-csp',
      transformIndexHtml: (html) => (command === 'serve' ? relaxDevCsp(html) : html),
    },
  ],
  base: './',
  server: { host: '127.0.0.1', port: 5173, strictPort: true },
  build: { chunkSizeWarningLimit: 1600, reportCompressedSize: false },
}));
