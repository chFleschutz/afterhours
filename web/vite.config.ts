import { defineConfig } from 'vite';
import { svelte } from '@sveltejs/vite-plugin-svelte';

// The daemon serves the built files from dist/. During development Vite serves the page
// and forwards /api to a running `afterhours serve`.
export default defineConfig({
  plugins: [svelte()],
  server: {
    proxy: { '/api': 'http://127.0.0.1:7400' },
  },
});
