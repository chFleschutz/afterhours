<script lang="ts">
  import { live } from './live.svelte';
  import type { DashboardState } from './types/DashboardState';

  let { dash }: { dash: DashboardState } = $props();

  /** Nothing is queued yet: a milestone can start right away. */
  const first = $derived(dash.milestones.length === 0);
  const others = $derived(
    live.milestones?.filter((milestone) => !dash.milestones.some((queued) => queued.title === milestone.title)),
  );
</script>

<section aria-labelledby="add">
  <h2 class="section" id="add" tabindex="-1">{first ? 'Start with a milestone' : 'Add a milestone'}</h2>
  <div class="card">
    {#if live.milestonesError}
      <p class="small problem line">
        Cannot list the milestones: {live.milestonesError}
        <button class="link" onclick={() => live.loadMilestones()}>Try again</button>
      </p>
    {/if}
    {#if !others}
      {#if !live.milestonesError}<p class="small muted line">Loading the milestones…</p>{/if}
    {:else if live.milestones?.length === 0 && live.milestonesError}
      <!-- The error says it all. -->
    {:else if live.milestones?.length === 0}
      <p class="small muted line">
        The repository has no open milestone. Create one on GitHub, add issues to it, then
        <button class="link" onclick={() => live.loadMilestones()}>look again</button>.
      </p>
    {:else if others.length === 0}
      <p class="small muted line">Every open milestone is in the list already.</p>
    {:else}
      <ul>
        {#each others as milestone (milestone.title)}
          <li>
            <div class="what">
              <a href={milestone.url} target="_blank" rel="noreferrer">{milestone.title}</a>
              <p class="small muted">{milestone.open_issues} open, {milestone.closed_issues} closed</p>
            </div>
            {#if first}
              <button
                class="primary"
                aria-label="Start {milestone.title}"
                onclick={() => live.start(milestone.title)}
                disabled={live.busy['/api/start']}
              >
                Start
              </button>
            {/if}
            <button
              aria-label="Add {milestone.title}"
              onclick={() => live.add(milestone.title)}
              disabled={live.busy['/api/queue/add']}
            >
              Add
            </button>
          </li>
        {/each}
      </ul>
    {/if}
  </div>
</section>

<style>
  .line {
    padding: 14px 16px;
  }
  .line + .line,
  .line + ul {
    border-top: 1px solid var(--border);
  }
  ul {
    list-style: none;
    margin: 0;
    padding: 0;
  }
  li {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 10px 16px;
  }
  li + li {
    border-top: 1px solid var(--border);
  }
  .what {
    flex: 1;
    min-width: 0;
  }
  a {
    color: inherit;
    font-weight: 600;
    text-decoration: none;
    overflow-wrap: anywhere;
  }
  a:hover {
    text-decoration: underline;
  }
</style>
