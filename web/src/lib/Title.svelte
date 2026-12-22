<script lang="ts">
  // An issue's title, with `code` shown as code, as GitHub does.
  let { text }: { text: string } = $props();

  const parts = $derived(text.split(/`([^`]+)`/));
</script>

{#each parts as part, index (index)}{#if index % 2 === 1}<code>{part}</code>{:else}{part}{/if}{/each}

<style>
  code {
    font-family: var(--mono);
    font-size: 0.92em;
  }
</style>
