<script lang="ts" module>
  import type { Place } from './place';

  /** Where the pane is: a name, with a place when it leads there. */
  export type Crumb = { text: string; to?: Place };
</script>

<script lang="ts">
  import type { Snippet } from 'svelte';
  import { app } from './app.svelte';
  import Notice from './Notice.svelte';
  import Title from './Title.svelte';

  let { crumbs, title, buttons, children }: { crumbs: Crumb[]; title: string; buttons?: Snippet; children?: Snippet } = $props();
</script>

<button class="b s back" onclick={() => app.back()}>
  <svg width="12" height="12" viewBox="0 0 12 12" aria-hidden="true"><path d="M7.500 2L3.500 6l4 4" /></svg>Back to the list
</button>
<nav class="crumbs" aria-label="Where this is">
  {#each crumbs as crumb, index (index)}
    {#if index > 0}<span aria-hidden="true">/</span>{/if}
    {#if crumb.to}<button class="go cut" onclick={() => app.go(crumb.to!)}>{crumb.text}</button>{:else}<span class="cut">{crumb.text}</span>{/if}
  {/each}
</nav>
<div class="top">
  <h1><Title text={title} /></h1>
  {#if buttons}<div class="buttons">{@render buttons()}</div>{/if}
</div>
{@render children?.()}
<Notice />

<style>
  .back {
    display: none;
    margin-bottom: 8px;
  }
  .back svg {
    fill: none;
    stroke: currentColor;
    stroke-width: 1.5;
    stroke-linecap: round;
    stroke-linejoin: round;
  }
  .crumbs {
    display: flex;
    gap: 8px;
    color: var(--ink3);
    font-size: 12px;
  }
  .crumbs > :global(*) {
    flex: 0 1 auto;
  }
  .crumbs > :global([aria-hidden]),
  .crumbs > :global(:last-child) {
    flex: none;
    max-width: 100%;
  }
  .crumbs .go:hover {
    color: var(--ink);
  }
  .top {
    display: flex;
    flex-wrap: wrap;
    align-items: flex-start;
    gap: 8px 16px;
    margin-top: 2px;
  }
  h1 {
    flex: 1 1 320px;
  }
  /* At the right edge also where a long title leaves them no place beside it. */
  .top .buttons {
    justify-content: flex-end;
    max-width: 100%;
    margin-left: auto;
  }
  @media (max-width: 820px) {
    .back {
      display: inline-flex;
    }
  }
</style>
