<script lang="ts">
  import { app } from './app.svelte';
  import { references } from './format';
  import { findIssue, projectOf } from './place';
  import type { Part } from './words';

  /** A line of plain text. Issues it names lead to them, those the project does not list to GitHub. */
  let { parts, project }: { parts: Part[] | string; project: string } = $props();

  const all = $derived(typeof parts === 'string' ? [{ text: parts }] : parts);
  const open = $derived(app.state ? projectOf(app.state, project) : null);
</script>

{#each all as part, index (index)}
  {#snippet inner()}{#each references(part.text) as piece, at (at)}{#if piece.issue !== null && open && findIssue(open, piece.issue)}<button
          class="go"
          title={findIssue(open, piece.issue)!.row.title}
          onclick={() => app.go({ project, kind: 'issue', id: piece.issue! })}>{piece.text}</button
        >{:else if piece.issue !== null && open?.repo}<a class="go" href="https://github.com/{open.repo}/issues/{piece.issue}" title="On GitHub">{piece.text}</a
        >{:else}{piece.text}{/if}{/each}{/snippet}
  {#if part.tone === 'strong'}<b>{@render inner()}</b>{:else if part.tone}<b class={part.tone}>{@render inner()}</b
    >{:else}{@render inner()}{/if}{/each}

<style>
  b {
    font-weight: 600;
  }
  b:not(.you, .bad) {
    color: var(--ink);
  }
  .go {
    color: inherit;
    text-decoration: underline;
    text-decoration-color: var(--line);
    text-underline-offset: 3px;
  }
</style>
