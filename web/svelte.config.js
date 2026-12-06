import { vitePreprocess } from '@sveltejs/vite-plugin-svelte';

export default {
  preprocess: vitePreprocess(),
  // Svelte 5 runes only: the compiler rejects the old `export let` / `$:` syntax.
  compilerOptions: { runes: true },
};
