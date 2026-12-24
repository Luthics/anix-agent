import { defineConfig } from 'vite';
import react from '@vitejs/plugin-react';

export default defineConfig({
  plugins: [react()],
  server: {
    port: 5173,
    proxy: {
      '/api': 'http://127.0.0.1:3777',
      '/plugins': 'http://127.0.0.1:3777',
      '/ws': {
        target: 'ws://127.0.0.1:3777',
        ws: true,
      },
    },
  },
  build: {
    outDir: 'dist',
    emptyOutDir: true,
    sourcemap: false,
    rollupOptions: {
      output: {
        manualChunks: {
          vendor: ['react', 'react-dom', '@tanstack/react-virtual', 'lucide-react'],
          markdown: ['marked', 'dompurify', 'highlight.js'],
        },
      },
    },
  },
});
