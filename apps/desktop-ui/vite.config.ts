import { defineConfig } from 'vite';
import react from '@vitejs/plugin-react';

// GitHub Pages serves the page under /Skydive/; everywhere else it sits at the root.
const base = process.env.GITHUB_PAGES === 'true' ? '/Skydive/' : '/';

export default defineConfig({
  base,
  plugins: [react()],
  server: { host: '127.0.0.1', port: 5173 },
  preview: { host: '127.0.0.1', port: 4173 },
});
