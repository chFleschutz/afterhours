import { svelte } from '@sveltejs/vite-plugin-svelte';
import type { Plugin } from 'vite';
import { defineConfig } from 'vitest/config';

/**
 * What the built page may load: its own files and nothing else. `ipc:` is Tauri's way to the
 * app. The app sets the same rule; here it holds in a browser, too.
 */
const POLICY = [
  "default-src 'none'",
  "script-src 'self'",
  "style-src 'self'",
  "img-src 'self' data:",
  "connect-src 'self' ipc: http://ipc.localhost",
  "base-uri 'none'",
  "form-action 'none'",
].join('; ');

/** Only in the built page: the dev server puts its styles into the page itself. */
const policy: Plugin = {
  name: 'afterhours-policy',
  apply: 'build',
  transformIndexHtml: () => [
    { tag: 'meta', attrs: { 'http-equiv': 'Content-Security-Policy', content: POLICY }, injectTo: 'head-prepend' },
  ],
};

export default defineConfig({
  plugins: [svelte(), policy],
  // The app and a browser of this PC, both recent.
  build: { target: 'es2023' },
  test: { include: ['src/**/*.test.ts'] },
});
