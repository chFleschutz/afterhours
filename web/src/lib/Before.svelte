<script lang="ts">
  import { app } from './app.svelte';
  import Markdown from './Markdown.svelte';
  import type { Before } from './types/Before';

  /** What only the owner can do, and has to do before the merge. Shows nothing without it. */
  let { before, project }: { before: Before[]; project: string } = $props();
</script>

{#if before.length > 0}
  <section class="wash">
    <h2 class="you">Do this before you merge</h2>
    <ul>
      {#each before as { issue, text }, index (index)}
        <li class:numbered={issue !== null}>
          {#if issue !== null}
            <button class="go n" onclick={() => app.go({ project, kind: 'issue', id: issue })}>#{issue}</button>
          {/if}
          <Markdown {text} copies />
        </li>
      {/each}
    </ul>
  </section>
{/if}

<style>
  h2 {
    margin: 0;
  }
  ul {
    display: grid;
    gap: 10px;
  }
  .numbered {
    display: grid;
    grid-template-columns: 52px minmax(0, 1fr);
    gap: 12px;
  }
  .n {
    justify-self: start;
    align-self: start;
    margin: 0;
  }
</style>
