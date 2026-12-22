<script lang="ts">
  import { ago, numbers } from './format';
  import Icon from './Icon.svelte';
  import { holdText, isDone, pauseReason, reviews, upNext } from './issues';
  import { live } from './live.svelte';
  import type { DashboardState } from './types/DashboardState';
  import type { MilestoneState } from './types/MilestoneState';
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
  const queued = $derived(dash.milestones.length > 0);
  const running = $derived(dash.running.map((run) => run.issue.number));
  const starts = $derived(upNext(dash).map((issue) => issue.number));
  const waiting = $derived(reviews(dash));

  const summary = $derived.by(() => {
    const now = numbers(running);
    if (!queued && running.length === 0) {
      return 'afterhours takes the ready issues of a milestone through implement, review and CI, and then merges them or asks for your review. Start a milestone, or add several first and then start.';
    }
    const paused = pauseReason(dash);
    const why = paused ? `${paused} ` : '';
    switch (dash.run_state) {
      case 'running':
        return running.length > 0 ? `${now} ${running.length === 1 ? 'runs' : 'run'} now.` : null;
      case 'pausing':
        if (running.length === 0) {
          return `${why}The interrupted issues go on once GitHub is read. Nothing new starts after that.`;
        }
        return `${why}${now} ${running.length === 1 ? 'finishes' : 'finish'} first. Nothing new starts after that.`;
      default: {
        const go = dash.run_state === 'idle' ? 'Start' : 'Resume';
        if (starts.length > 0) return `${why}Nothing runs. ${go} to go on with ${numbers(starts)}.`;
        if (dash.milestones.some((milestone) => milestone.synced_at === null)) {
          return `${why}Nothing runs. What is ready shows once GitHub is read.`;
        }
        return dash.milestones.every(isDone)
          ? `${why}Nothing runs, and every issue is closed.`
          : `${why}Nothing runs, and nothing is ready to start.`;
      }
    }
  });

  /** What the pipeline does with a milestone while nothing runs. */
  function outlook(milestone: MilestoneState): string {
    const next = milestone.ready_next[0];
    // One that was handed back starts however many PRs wait.
    if (next && starts.includes(next.number)) return `#${next.number} starts now.`;
    const hold = holdText(milestone);
    if (hold) return hold;
    if (milestone.synced_at === null) return 'Waiting for the first read from GitHub.';
    if (next) return `#${next.number} is next here.`;
    if (isDone(milestone)) return 'Every issue is closed. New issues start on their own.';
    if (milestone.open_issues.length === 0) return 'No issues yet. Add some on GitHub and they start on their own.';
    return 'Nothing is ready to start. afterhours goes on once GitHub changes.';
  }

  /** The oldest read: everything on the page is at least as new. */
  const read = $derived.by(() => {
    const times = dash.milestones.map((milestone) => milestone.synced_at);
    return times.includes(null) ? null : Math.min(...(times as number[]));
  });
  const errors = $derived([...new Set(dash.milestones.flatMap((milestone) => milestone.github_error ?? []))]);

  const parallel = $derived(live.picked ?? dash.parallel);
  const most = $derived(Math.max(live.project?.max_parallel ?? 1, dash.parallel));
  const hint = $derived.by(() => {
    const several = dash.milestones.length > 1;
    if (parallel === 1) return `One issue at a time${several ? ', the first milestone first' : ''}.`;
    return `Up to ${parallel} issues at the same time${several ? ', shared between the milestones' : ''}.`;
  });
</script>

<section class="card" id="pipeline" tabindex="-1" aria-label="Pipeline">
  <div class="top">
    <span class="state {dash.run_state}" role="status">{label[dash.run_state]}</span>
    <div class="controls">
      {#if active}
        {#if dash.run_state === 'pausing'}
          <!-- Without a milestone in the list there is nothing to go on with. -->
          {#if queued}
            <button class="primary" onclick={() => live.start()} disabled={live.busy['/api/start']}>Keep running</button>
          {/if}
        {:else}
          <button onclick={() => live.pause()} disabled={live.busy['/api/pause']}>Pause</button>
        {/if}
        <button class="danger" onclick={() => live.askStopAll()} disabled={live.busy['/api/stop']}>Stop</button>
      {:else if queued}
        <button class="primary" onclick={() => live.start()} disabled={live.busy['/api/start']}>
          {dash.run_state === 'idle' ? 'Start' : 'Resume'}
        </button>
      {/if}
    </div>
  </div>

  {#if summary}<p class="summary">{summary}</p>{/if}
  {#if dash.run_state === 'running' && running.length === 0}
    <ul>
      {#each dash.milestones as milestone (milestone.title)}
        <li class:hold={milestone.hold !== null && !milestone.ready_next.some((issue) => starts.includes(issue.number))}>
          {#if dash.milestones.length > 1}<strong>{milestone.title}:</strong>{/if}
          {outlook(milestone)}
        </li>
      {/each}
    </ul>
  {/if}
  {#if waiting.length > 0}
    <p class="reviews small">
      <strong>Waiting for your review:</strong>
      {#each waiting as { issue, pr }, index (pr.number)}
        <a href={pr.url} target="_blank" rel="noreferrer" title="#{issue.number} {issue.title}">PR #{pr.number}</a
        >{index < waiting.length - 1 ? ', ' : ''}
      {/each}
    </p>
  {/if}

  {#if most > 1 && (queued || running.length > 0)}
    <fieldset>
      <legend class="small">At once</legend>
      <div class="segments">
        {#each { length: most }, index (index)}
          <label>
            <input
              type="radio"
              name="parallel"
              value={index + 1}
              aria-describedby="parallel-hint"
              checked={parallel === index + 1}
              onchange={() => live.setParallel(index + 1)}
            />
            <span>{index + 1}</span>
          </label>
        {/each}
      </div>
      <span class="small muted" id="parallel-hint">{hint}</span>
    </fieldset>
  {/if}

  {#if queued}
    <div class="sync small muted">
      <div>
        {#each errors as error (error)}
          <p class="problem">Cannot read GitHub: {error}</p>
        {/each}
        {#if read !== null}
          <p>{errors.length > 0 ? 'Last read' : 'Read from GitHub'} {ago(live.now - read)}</p>
        {:else if errors.length === 0}
          <p>Reading GitHub…</p>
        {/if}
      </div>
      <button class="compact" onclick={() => live.refresh()} disabled={live.busy['/api/refresh']}>
        <Icon name="refresh" /> Refresh
      </button>
    </div>
  {/if}
</section>

<style>
  section {
    padding: 14px 16px;
  }
  section:focus {
    outline: none;
  }
  .top {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: 8px 12px;
  }
  .state {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 4px 12px;
    border-radius: 99px;
    background: var(--inset);
    color: var(--muted);
    font-size: 0.9375rem;
    font-weight: 650;
  }
  .state::before {
    content: '';
    width: 8px;
    height: 8px;
    border-radius: 50%;
    background: currentColor;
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
  .controls {
    display: flex;
    gap: 8px;
  }
  .controls button {
    min-width: 84px;
  }
  .summary,
  ul {
    margin: 12px 0 0;
    max-width: 68ch;
  }
  ul {
    display: grid;
    gap: 6px;
    list-style: none;
    padding: 0;
  }
  ul li {
    overflow-wrap: anywhere;
  }
  .hold {
    padding: 8px 12px;
    border-radius: 8px;
    background: var(--warn-soft);
  }
  .reviews {
    margin-top: 10px;
    line-height: 1.7;
  }
  .reviews a {
    white-space: nowrap;
  }
  fieldset {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 6px 12px;
    min-width: 0;
    margin: 14px 0 0;
    padding: 0;
    border: 0;
  }
  legend {
    float: left;
    padding: 0;
    font-weight: 600;
  }
  .segments {
    display: flex;
    padding: 2px;
    border: 1px solid var(--border);
    border-radius: 9px;
    background: var(--inset);
  }
  label {
    position: relative;
    cursor: pointer;
  }
  input {
    position: absolute;
    inset: 0;
    margin: 0;
    opacity: 0;
    cursor: pointer;
  }
  label span {
    display: grid;
    place-items: center;
    width: 40px;
    height: 30px;
    border: 1px solid transparent;
    border-radius: 7px;
    font-size: 0.9375rem;
    font-weight: 600;
    font-variant-numeric: tabular-nums;
    color: var(--muted);
  }
  label:hover span {
    color: var(--text);
  }
  input:checked + span {
    background: var(--accent);
    color: var(--on-accent);
  }
  input:focus-visible + span {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  @media (pointer: coarse) {
    label span {
      width: 48px;
      height: 40px;
    }
  }
  .sync {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    margin-top: 14px;
    padding-top: 10px;
    border-top: 1px solid var(--border);
  }
  .sync button {
    flex: none;
    color: var(--text);
  }
</style>
