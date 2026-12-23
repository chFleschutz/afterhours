<script lang="ts">
  import { app } from './app.svelte';
  import type { Milestone } from './types/Milestone';
  import { filled, rowWord, toneOf } from './words';

  /** A milestone's issues as cells that lead to them, and its pull request once it is worked on. */
  let { project, milestone }: { project: string; milestone: Milestone } = $props();
  const cells = $derived(filled(milestone.issues));
  const total = $derived(cells.length + (milestone.own ? 1 : 0));
</script>

<div class="big" class:dense={total > 17} style:--total={total}>
  {#each cells as issue (issue.number)}
    <button
      class={toneOf(issue.status)}
      title="{issue.title} · {rowWord(issue).text}"
      onclick={() => app.go({ project, kind: 'issue', id: issue.number })}>#{issue.number}</button
    >
  {/each}
  {#if milestone.own}
    <button
      class={milestone.phase === 'ready' ? 'in' : toneOf(milestone.own.status)}
      title="The milestone's pull request: last tests, conflicts and what you ask for"
      onclick={() => app.go({ project, kind: 'issue', id: milestone.own!.number })}>PR</button
    >
  {/if}
</div>

<style>
  /* One line as long as the cells fit into it; in more lines all stay equally wide. */
  .big {
    --least: 52px;
    --most: 112px;
    display: grid;
    grid-template-columns: repeat(
      auto-fill,
      minmax(clamp(var(--least), (100% - (var(--total) - 1) * 4px) / var(--total) - 0.5px, var(--most)), 1fr)
    );
    gap: 4px;
    margin-top: 14px;
  }
  .big.dense {
    --least: 46px;
  }
  button {
    display: grid;
    place-items: center;
    height: 34px;
    border-radius: 5px;
    background: light-dark(#e6e9f0, #262b37);
    color: var(--ink2);
    font-size: 12px;
    font-variant-numeric: tabular-nums;
  }
  .dense button {
    height: 24px;
  }
  button:hover {
    filter: brightness(1.08);
  }
  .in {
    background: light-dark(#d3ebdf, #1f3a2f);
    color: light-dark(#12573a, #9bdcba);
  }
  .ask {
    background: var(--you);
    color: var(--youink);
    font-weight: 600;
  }
  .fail {
    background: light-dark(#f6d5d1, #4a2523);
    color: light-dark(#8c1d14, #ffb4aa);
    font-weight: 600;
  }
  .work {
    background: light-dark(#dfe5ff, #2b3560);
    color: light-dark(#2a3f9f, #c3cfff);
  }
  .hold {
    border: 1px dashed var(--cell);
    background: none;
    color: var(--ink3);
  }
</style>
