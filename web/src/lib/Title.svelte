<script lang="ts">
  // A title, or another line of text, with `code` shown as code, as GitHub does.
  let { text }: { text: string } = $props();

  const parts = $derived(text.split(/`([^`]+)`/));
</script>

{#each parts as part, index (index)}{#if index % 2 === 1}<code>{part}</code>{:else}{part}{/if}{/each}

<style>
  code {
    padding: 0;
    background: none;
    font-size: 0.94em;
    line-height: 1;
  }
</style>
