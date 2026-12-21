<script lang="ts">
  import { ago, plural } from './format';
  import { live } from './live.svelte';
  import type { DashboardState } from './types/DashboardState';
  import type { RunState } from './types/RunState';

  let { dash }: { dash: DashboardState } = $props();

  const label: Record<RunState, string> = {
    idle: 'Not started',
    running: 'Running',
    pausing: 'Pausing',
    paused: 'Paused',
    stopped: 'Stopped',
  };

  const active = $derived(dash.run_state === 'running' || dash.run_state === 'pausing');
  const done = $derived(dash.done.length);
  const total = $derived.by(() => {
    const numbers = [
      ...dash.done,
      ...dash.ready_next,
      ...dash.waiting_for_merge,
      ...dash.blocked,
      ...dash.not_queued,
      ...dash.needs_you.map((item) => item.issue),
      ...(dash.running ? [dash.running.issue] : []),
    ].map((issue) => issue.number);
    return new Set(numbers).size;
  });

  // The owner's pick, else the milestone it was on, else the first one with work.
  let picked = $state<string | null>(null);
  const milestones = $derived(live.milestones ?? []);
  const chosen = $derived.by(() => {
    const titles = milestones.map((milestone) => milestone.title);
    if (picked && titles.includes(picked)) return picked;
    if (dash.milestone && (titles.length === 0 || titles.includes(dash.milestone))) return dash.milestone;
    return milestones.find((milestone) => milestone.open_issues > 0)?.title ?? titles[0] ?? '';
  });
  const resuming = $derived(chosen !== '' && chosen === dash.milestone && dash.run_state !== 'idle');
  const starting = $derived(live.busy['/api/start'] ?? false);
</script>

<section class="card" aria-label="Pipeline">
  <div class="top">
    <div class="name">
      {#if dash.milestone}
        <p class="small muted">Milestone</p>
        <h2>{dash.milestone}</h2>
      {:else}
        <h2>Pick a milestone to start</h2>
      {/if}
    </div>
    {#if dash.milestone}<span class="state {dash.run_state}">{label[dash.run_state]}</span>{/if}
  </div>

  {#if dash.milestone && dash.synced_at !== null && total > 0}
    <div class="progress">
      <progress value={done} max={total} aria-label="Issues closed">{done} of {total}</progress>
      <span class="small muted">{done} of {plural(total, 'issue')} done</span>
    </div>
  {:else if !dash.milestone}
    <p class="small muted intro">
      afterhours takes its ready issues one at a time: implement, review, CI, and then the merge or
      your review.
    </p>
  {/if}

  {#if dash.run_state === 'pausing' && dash.running}
    <p class="small muted intro">#{dash.running.issue.number} finishes first; nothing new starts after it.</p>
  {/if}

  <div class="controls">
    {#if active}
      {#if dash.run_state === 'pausing'}
        <button onclick={() => live.start(dash.milestone ?? '')} disabled={starting}>Keep running</button>
      {:else}
        <button onclick={() => live.pause()} disabled={live.busy['/api/pause']}>Pause</button>
      {/if}
      <button class="danger" onclick={() => live.askStop()} disabled={live.busy['/api/stop']}>Stop</button>
    {:else if live.milestones && milestones.length === 0}
      <p class="small muted">
        The repository has no open milestone. Create one on GitHub, add issues to it, then
        <button class="link" onclick={() => live.loadMilestones()}>look again</button>.
      </p>
    {:else}
      {#if milestones.length > 0}
        <label>
          <span class="sr-only">Milestone</span>
          <select value={chosen} onchange={(event) => (picked = event.currentTarget.value)}>
            {#each milestones as milestone (milestone.title)}
              <option value={milestone.title}>{milestone.title} ({milestone.open_issues} open)</option>
            {/each}
          </select>
        </label>
      {/if}
      <button class="primary" onclick={() => live.start(chosen)} disabled={starting || chosen === ''}>
        {resuming ? 'Resume' : 'Start'}
      </button>
    {/if}
  </div>

  {#if !active && live.milestonesError}
    <p class="small problem">
      Cannot list the milestones: {live.milestonesError}
      <button class="link" onclick={() => live.loadMilestones()}>Try again</button>
    </p>
  {/if}

  {#if dash.milestone}
    <p class="sync small muted">
      {#if dash.github_error}
        <span class="problem">Cannot read GitHub: {dash.github_error}</span>
      {:else if dash.synced_at === null}
        Reading the milestone from GitHub…
      {:else}
        Read from GitHub {ago(live.now - dash.synced_at)}
      {/if}
      <button class="link" onclick={() => live.refresh()} disabled={live.busy['/api/refresh']}>Refresh</button>
    </p>
  {/if}
</section>

<style>
  section {
    padding: 16px;
  }
  .top {
    display: flex;
    align-items: flex-start;
    justify-content: space-between;
    gap: 12px;
  }
  h2 {
    font-size: 1.375rem;
    font-weight: 700;
    line-height: 1.25;
    overflow-wrap: anywhere;
  }
  .state {
    flex: none;
    font-size: 0.8125rem;
    font-weight: 650;
    padding: 3px 10px;
    border-radius: 99px;
    background: var(--inset);
    color: var(--muted);
  }
  .state.running {
    background: var(--good-soft);
    color: var(--good);
  }
  .state.pausing,
  .state.paused,
  .state.stopped {
    background: var(--warn-soft);
    color: var(--warn);
  }
  .progress {
    display: flex;
    align-items: center;
    gap: 12px;
    margin-top: 12px;
  }
  progress {
    flex: 1;
    height: 8px;
    border: 0;
    border-radius: 99px;
    overflow: hidden;
    appearance: none;
    background: var(--border);
  }
  progress::-webkit-progress-bar {
    background: var(--border);
  }
  progress::-webkit-progress-value {
    background: var(--good);
    border-radius: 99px;
  }
  progress::-moz-progress-bar {
    background: var(--good);
    border-radius: 99px;
  }
  .progress span {
    white-space: nowrap;
    font-variant-numeric: tabular-nums;
  }
  .intro {
    margin-top: 8px;
    max-width: 62ch;
  }
  .controls {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
    margin-top: 14px;
  }
  label {
    flex: 0 1 320px;
    min-width: 0;
  }
  select {
    width: 100%;
    text-overflow: ellipsis;
  }
  .sync {
    margin-top: 12px;
  }
  .problem {
    color: var(--bad);
    overflow-wrap: anywhere;
  }
  .problem:not(span) {
    margin-top: 10px;
  }
  .link {
    display: inline;
    min-height: 0;
    padding: 0 2px;
    border: 0;
    background: none;
    color: var(--accent);
    font-size: inherit;
    font-weight: inherit;
    text-decoration: underline;
    text-underline-offset: 2px;
  }
</style>
