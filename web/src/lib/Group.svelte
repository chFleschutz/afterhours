<script lang="ts">
  import type { Snippet } from 'svelte';

  let {
    title,
    hint,
    count,
    folds = false,
    open = $bindable(false),
    children,
  }: {
    title: string;
    hint?: string;
    count: number;
    /** The heading opens and closes the group. */
    folds?: boolean;
    open?: boolean;
    children: Snippet;
  } = $props();
</script>

{#snippet heading()}
  <h2>{title}</h2>
  <span class="count">{count}</span>
  {#if hint}<span class="hint small muted">{hint}</span>{/if}
{/snippet}

{#if folds}
  <details class="card" bind:open>
    <summary>{@render heading()}</summary>
    <ul>{@render children()}</ul>
  </details>
{:else}
  <section class="card">
    <header>{@render heading()}</header>
    <ul>{@render children()}</ul>
  </section>
{/if}

<style>
  header,
  summary {
    display: flex;
    flex-wrap: wrap;
    align-items: baseline;
    gap: 2px 8px;
    padding: 12px 16px;
  }
  summary {
    cursor: pointer;
    list-style: none;
  }
  summary::-webkit-details-marker {
    display: none;
  }
  summary::after {
    content: '';
    align-self: center;
    width: 8px;
    height: 8px;
    margin-left: auto;
    border: solid var(--muted);
    border-width: 0 2px 2px 0;
    transform: rotate(45deg) translate(-2px, -2px);
  }
  details[open] > summary::after {
    transform: rotate(-135deg) translate(-2px, -2px);
  }
  header,
  details[open] > summary {
    border-bottom: 1px solid var(--border);
  }
  h2 {
    font-size: 1rem;
    font-weight: 650;
  }
  .count {
    font-size: 0.8125rem;
    font-weight: 600;
    font-variant-numeric: tabular-nums;
    padding: 0 8px;
    border-radius: 99px;
    background: var(--inset);
    color: var(--muted);
  }
  ul {
    list-style: none;
    margin: 0;
    padding: 0;
  }
</style>
