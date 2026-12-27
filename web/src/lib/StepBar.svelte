<script lang="ts">
  import { app } from './app.svelte';
  import { stepName, took } from './format';
  import { runKey, spent, tabs } from './steps';
  import type { StepView } from './types/StepView';

  let {
    steps,
    own,
    hasPr,
    shown,
    onpick,
  }: {
    steps: StepView[];
    own: boolean;
    hasPr: boolean;
    /** The run that shows, by `runKey`, or `pr`. */
    shown: string | null;
    onpick: (key: string) => void;
  } = $props();

  const all = $derived(tabs(steps, own));
  const outcome = (run: StepView) =>
    run.outcome === 'failed' ? 'failed' : run.outcome === 'killed' ? 'was cut off' : run.outcome === 'stopped' ? 'stopped' : '';
</script>

<!-- How far the issue is, and which session shows. -->
<div class="steps" role="group" aria-label="Steps">
  {#each all as tab (tab.step)}
    {@const last = tab.runs.at(-1)}
    {@const is = tab.runs.some((run) => runKey(run) === shown)}
    {#if last}
      <span class="tab" class:is>
        <button aria-pressed={is} onclick={() => onpick(runKey(last))}>
          <span class:bad={last.outcome === 'failed' || last.outcome === 'killed'}>{stepName(tab.step)}</span>
          <small>{took(spent(tab.runs, app.now))}</small>
        </button>
        {#if tab.runs.length > 1}
          {#each tab.runs as run (runKey(run))}
            <button
              class="run"
              aria-pressed={runKey(run) === shown}
              aria-label="{stepName(tab.step)}, run {run.attempt}"
              title="Run {run.attempt}{outcome(run) ? `, ${outcome(run)}` : ''}"
              onclick={() => onpick(runKey(run))}>{run.attempt}</button
            >
          {/each}
        {/if}
      </span>
    {:else}
      <span class="later">{stepName(tab.step)}</span>
    {/if}
  {/each}
  {#if hasPr}
    <span class="tab" class:is={shown === 'pr'}>
      <button aria-pressed={shown === 'pr'} onclick={() => onpick('pr')}>Pull request</button>
    </span>
  {/if}
</div>

<style>
  .steps {
    display: flex;
    flex-wrap: wrap;
    gap: 4px;
    margin: 10px 0 -4px -10px;
    font-size: 12px;
  }
  .tab {
    display: flex;
    align-items: center;
    height: 28px;
    border-radius: 6px;
    color: var(--ink2);
  }
  .tab:hover {
    background: var(--hover);
  }
  .tab.is {
    background: var(--pick);
    color: var(--ink);
  }
  .tab button {
    display: flex;
    align-items: center;
    gap: 7px;
    height: 100%;
    padding: 0 10px;
    border-radius: 6px;
  }
  small {
    color: var(--ink3);
    font-size: 12px;
  }
  .is small {
    color: var(--ink2);
  }
  .tab .run {
    justify-content: center;
    width: 20px;
    height: 20px;
    padding: 0;
    border-radius: 4px;
    color: var(--ink3);
    font-variant-numeric: tabular-nums;
  }
  .run:hover {
    color: var(--ink);
  }
  .is .run {
    color: var(--ink2);
  }
  .is .run[aria-pressed='true'] {
    background: var(--sheet);
    color: var(--ink);
  }
  .run:last-child {
    margin-right: 5px;
  }
  .later {
    display: flex;
    align-items: center;
    height: 28px;
    padding: 0 10px;
    color: var(--ink3);
  }
</style>
