<script lang="ts">
  import { app } from './app.svelte';
  import { count } from './format';
  import Markdown from './Markdown.svelte';
  import type { Decision } from './types/Decision';

  /** What sessions decided, for the owner to look over before the merge. */
  let { decided, project, note = '' }: { decided: Decision[]; project: string; note?: string } = $props();

  const FIRST = 5;
  let all = $state(false);
  // One more than fits is shown at once: a button for a single line helps nobody.
  const shown = $derived(all || decided.length <= FIRST + 1 ? decided : decided.slice(0, FIRST));
</script>

{#if decided.length > 0}
  <section>
    <h2>Decided for you<small>{note || (decided.length > 1 ? count(decided.length) : '')}</small></h2>
    <ul>
      {#each shown as decision, index (index)}
        <li class:numbered={decision.issue !== null}>
          {#if decision.issue !== null}
            <button class="go n" onclick={() => app.go({ project, kind: 'issue', id: decision.issue! })}>#{decision.issue}</button>
          {/if}
          <div>
            <Markdown text={decision.text} />
            {#if decision.undo}<div class="undo"><Markdown text={`To undo: ${decision.undo}`} /></div>{/if}
          </div>
        </li>
      {/each}
    </ul>
    {#if shown.length < decided.length}
      <button class="b s" onclick={() => (all = true)}>Show all {count(decided.length)}</button>
    {/if}
  </section>
{/if}

<style>
  ul {
    display: grid;
    gap: 10px;
    margin-top: 6px;
    font-size: 13px;
    line-height: 20px;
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
  .undo {
    color: var(--ink3);
    font-size: 12px;
    line-height: 18px;
  }
  .b {
    margin-top: 12px;
  }
</style>
