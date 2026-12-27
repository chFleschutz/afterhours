<script lang="ts">
  import { app } from './app.svelte';
  import Glyph from './Glyph.svelte';
  import type { Problem } from './types/Problem';
  import { FIX } from './words';

  /** What keeps a project from going on, each with the one button that fixes it. */
  let { project, problems }: { project: string; problems: Problem[] } = $props();
</script>

{#if problems.length > 0}
  <ul>
    {#each problems as problem (problem.kind)}
      <li class="wash">
        <Glyph mark="problem" />
        <p>{problem.text}</p>
        {#if problem.fix}
          {@const fix = problem.fix}
          <button class="b" class:y={fix !== 'retry'} disabled={app.pending !== null} onclick={() => app.act(project, { act: 'fix', fix })}>
            {FIX[fix] ?? 'Fix it'}
          </button>
        {/if}
      </li>
    {/each}
  </ul>
{/if}

<style>
  ul {
    display: grid;
    gap: 8px;
  }
  li {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 8px 12px;
    padding: 10px 10px 10px 14px;
  }
  p {
    flex: 1 1 240px;
    overflow-wrap: anywhere;
  }
</style>
