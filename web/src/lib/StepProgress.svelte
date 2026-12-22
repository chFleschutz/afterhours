<script lang="ts">
  import { stepName } from './format';
  import Icon from './Icon.svelte';
  import type { RunningIssue } from './types/RunningIssue';

  let { running }: { running: RunningIssue } = $props();

  const steps = ['implement', 'review', 'ci'] as const;
  const at = $derived(steps.indexOf(running.step));
</script>

<ol aria-label="Steps of #{running.issue.number}">
  {#each steps as step, index (step)}
    <li class:done={index < at} class:now={index === at} aria-current={index === at ? 'step' : undefined}>
      {stepName[step]}
      {#if index < at}<Icon name="check" /><span class="sr-only">done</span>{/if}
    </li>
  {/each}
  <li>{running.issue.auto_merge ? 'Merge' : 'Your review'}</li>
</ol>

<style>
  ol {
    display: grid;
    grid-template-columns: 5fr 4fr 3fr 5fr;
    gap: 5px;
    list-style: none;
    margin: 0;
    padding: 0;
    font-size: 0.8125rem;
    color: var(--muted);
  }
  li {
    display: flex;
    align-items: center;
    gap: 3px;
    padding-top: 6px;
    border-top: 4px solid var(--border);
    white-space: nowrap;
  }
  .done {
    border-color: var(--good);
    color: var(--good);
  }
  .now {
    border-color: var(--accent);
    color: var(--text);
    font-weight: 650;
    animation: pulse 2s ease-in-out infinite;
  }
  ol :global(svg) {
    width: 13px;
    height: 13px;
  }
  @keyframes pulse {
    50% {
      border-color: color-mix(in srgb, var(--accent) 45%, var(--border));
    }
  }
</style>
