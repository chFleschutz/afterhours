<script lang="ts">
  import { plural } from './format';
  import Icon from './Icon.svelte';
  import IssueRow from './IssueRow.svelte';
  import { holdText, isDone, rowsOf, type Status } from './issues';
  import { live } from './live.svelte';
  import type { DashboardState } from './types/DashboardState';
  import type { MilestoneState } from './types/MilestoneState';

  let {
    milestone,
    place,
    dash,
  }: {
    milestone: MilestoneState;
    /** Its place in the queue, from 0. */
    place: number;
    dash: DashboardState;
  } = $props();

  const { title } = $derived(milestone);
  const url = $derived(live.milestones?.find((other) => other.title === title)?.url);
  const rows = $derived(rowsOf(dash, milestone, live.seen));
  const runs = $derived(rows.filter((row) => row.status === 'running').map((row) => row.issue.number));

  const total = $derived(milestone.done.length + milestone.open_issues.length);
  const parts = $derived.by(() => {
    const done = milestone.done.length;
    const running = runs.length;
    const count = (...wanted: Status[]) => rows.filter((row) => wanted.includes(row.status)).length;
    const waiting = count('needs', 'review');
    const [next, blocked, skipped] = [count('next'), count('blocked'), count('skipped')];
    const rest = Math.max(0, total - done - running - waiting);
    const other = rest - next - blocked - skipped;
    const restParts = [
      next > 0 && `${next} next`,
      blocked > 0 && `${blocked} blocked`,
      skipped > 0 && `${skipped} not queued`,
      other > 0 && `${other} to go`,
    ];
    return [
      { name: 'done', count: done, text: `${done} done` },
      { name: 'running', count: running, text: `${running} running` },
      { name: 'waiting', count: waiting, text: `${waiting} ${waiting === 1 ? 'waits' : 'wait'} for you` },
      { name: 'rest', count: rest, text: restParts.filter(Boolean).join(', ') },
    ].filter((part) => part.count > 0);
  });

  // While nothing runs, the pipeline's card says this for every milestone.
  const news = $derived.by(() => {
    if (dash.run_state === 'running' && dash.running.length === 0) return null;
    return holdText(milestone);
  });

  let buttons = $state<HTMLElement>();
  let moving: 1 | -1 | null = null;
  let moved = $state('');
  async function move(by: 1 | -1) {
    moving = by;
    if (!(await live.move(title, place + by))) moving = null;
  }
  // A card that moves in the page takes the focus from its button.
  $effect(() => {
    void place;
    if (moving === null) return;
    const wanted = buttons?.querySelector<HTMLElement>(`[data-by="${moving}"]:enabled`);
    (wanted ?? buttons?.querySelector<HTMLElement>('[data-by]:enabled'))?.focus();
    moved = `${title} is now number ${place + 1} of ${dash.milestones.length}.`;
    moving = null;
  });

  function removed() {
    document.getElementById('add')?.focus({ preventScroll: true });
  }
</script>

<section class="card" aria-label="Milestone {title}">
  <header>
    <div class="name">
      <h3>
        {#if url}<a href={url} target="_blank" rel="noreferrer">{title}</a>{:else}{title}{/if}
      </h3>
      {#if milestone.synced_at !== null}
        <p class="small muted">
          {total === 0 ? 'No issues yet' : `${milestone.done.length} of ${plural(total, 'issue')} done`}
        </p>
      {/if}
    </div>
    <div class="buttons" bind:this={buttons}>
      {#if dash.milestones.length > 1}
        <button
          class="compact square"
          data-by="-1"
          title="Move up"
          aria-label="Move {title} up"
          disabled={place === 0}
          onclick={() => move(-1)}
        >
          <Icon name="up" />
        </button>
        <button
          class="compact square"
          data-by="1"
          title="Move down"
          aria-label="Move {title} down"
          disabled={place === dash.milestones.length - 1}
          onclick={() => move(1)}
        >
          <Icon name="down" />
        </button>
      {/if}
      <button class="compact" aria-label="Remove {title}" onclick={() => live.remove(title, runs, removed)}>
        Remove
      </button>
    </div>
  </header>
  <p class="sr-only" role="status">{moved}</p>

  {#if parts.length > 0}
    <div class="progress">
      <div class="bar" aria-hidden="true">
        {#each parts as part (part.name)}<span class={part.name} style:flex-grow={part.count}></span>{/each}
      </div>
      <ul class="legend small">
        {#each parts as part (part.name)}<li class={part.name}>{part.text}</li>{/each}
      </ul>
    </div>
  {/if}

  {#if milestone.github_error !== null && milestone.synced_at === null}
    <p class="news small problem">Cannot read this milestone: {milestone.github_error}</p>
  {:else if milestone.synced_at === null}
    <p class="news small muted">Reading its issues from GitHub…</p>
  {:else if news}
    <p class="news small hold">{news}</p>
  {:else if isDone(milestone)}
    <p class="news small muted">Everything is done. New issues in it start on their own until you remove it.</p>
  {:else if total === 0}
    <p class="news small muted">Add issues to it on GitHub and they start on their own.</p>
  {/if}

  {#if rows.length > 0}
    <ul class="issues">
      {#each rows as row (row.issue.number)}<IssueRow {row} />{/each}
    </ul>
  {/if}
</section>

<style>
  section {
    container-type: inline-size;
  }
  header {
    display: flex;
    align-items: flex-start;
    justify-content: space-between;
    gap: 12px;
    padding: 14px 16px 0;
  }
  .name {
    min-width: 0;
  }
  h3 {
    font-size: 1.125rem;
    font-weight: 700;
    line-height: 1.3;
    overflow-wrap: anywhere;
  }
  h3 a {
    color: inherit;
    text-decoration: none;
  }
  h3 a:hover {
    text-decoration: underline;
  }
  .buttons {
    display: flex;
    flex: none;
    gap: 6px;
  }
  .square {
    width: 34px;
    padding: 0;
  }
  .progress,
  .news {
    margin: 10px 16px 0;
  }
  .bar {
    display: flex;
    gap: 2px;
    height: 10px;
    border-radius: 99px;
    overflow: hidden;
  }
  .bar span {
    flex-basis: 0;
    min-width: 6px;
    background: var(--part);
  }
  .done {
    --part: var(--good);
  }
  .running {
    --part: var(--accent);
  }
  .waiting {
    --part: var(--warn);
  }
  .rest {
    --part: var(--rest);
  }
  ul {
    list-style: none;
    margin: 0;
    padding: 0;
  }
  .legend {
    display: flex;
    flex-wrap: wrap;
    gap: 2px 14px;
    margin-top: 8px;
    color: var(--muted);
    font-variant-numeric: tabular-nums;
  }
  .legend li {
    display: flex;
    align-items: center;
    gap: 6px;
  }
  .legend li::before {
    content: '';
    width: 9px;
    height: 9px;
    border-radius: 3px;
    background: var(--part);
  }
  .hold {
    padding: 8px 12px;
    border-radius: 8px;
    background: var(--warn-soft);
  }
  .issues {
    margin-top: 12px;
    border-top: 1px solid var(--border);
  }
  .news:last-child,
  header:last-child {
    margin-bottom: 14px;
  }
  @container (max-width: 520px) {
    header {
      padding: 12px 12px 0;
    }
    .progress,
    .news {
      margin-inline: 12px;
    }
  }
</style>
