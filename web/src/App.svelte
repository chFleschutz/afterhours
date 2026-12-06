<script lang="ts">
  import type { DashboardState } from './lib/types/DashboardState';
  import type { IssueRef } from './lib/types/IssueRef';
  import type { StartRequest } from './lib/types/StartRequest';

  let dash = $state<DashboardState | null>(null);
  let connected = $state(false);
  let milestoneInput = $state('');
  let error = $state<string | null>(null);
  let now = $state(Date.now());

  // Live state from the daemon: the full DashboardState on every change.
  $effect(() => {
    const events = new EventSource('/api/events');
    events.onopen = () => (connected = true);
    events.onerror = () => (connected = false);
    events.onmessage = (event) => {
      dash = JSON.parse(event.data) as DashboardState;
    };
    const clock = setInterval(() => (now = Date.now()), 30_000);
    return () => {
      events.close();
      clearInterval(clock);
    };
  });

  const otherGroups = $derived(
    dash
      ? [
          { title: 'Ready next', issues: dash.ready_next },
          { title: 'Waiting for your merge', issues: dash.waiting_for_merge },
          { title: 'Blocked', issues: dash.blocked },
          { title: 'Done', issues: dash.done },
        ]
      : [],
  );

  const canStart = $derived(dash?.run_state !== 'running' && dash?.run_state !== 'pausing');

  async function post(path: string, body?: StartRequest) {
    error = null;
    try {
      const response = await fetch(path, {
        method: 'POST',
        headers: body ? { 'content-type': 'application/json' } : undefined,
        body: body ? JSON.stringify(body) : undefined,
      });
      if (!response.ok) error = (await response.text()) || `Request failed (${response.status})`;
    } catch {
      error = 'Cannot reach the daemon.';
    }
  }

  function start() {
    const milestone = milestoneInput.trim() || dash?.milestone || '';
    post('/api/start', { milestone });
  }

  function minutesSince(unixSeconds: number): number {
    return Math.max(0, Math.floor((now / 1000 - unixSeconds) / 60));
  }

  function minutesUntil(unixSeconds: number): number {
    return Math.max(0, Math.ceil((unixSeconds - now / 1000) / 60));
  }
</script>

{#snippet issueLine(issue: IssueRef)}
  <a href={issue.url} target="_blank" rel="noreferrer">#{issue.number}</a>
  {issue.title}
  {#if issue.pr}
    <a class="pr" href={issue.pr.url} target="_blank" rel="noreferrer">PR #{issue.pr.number}</a>
  {/if}
  {#if issue.note}<span class="note">{issue.note}</span>{/if}
{/snippet}

<main>
  <header>
    <h1>afterhours</h1>
    <span class="connection" class:on={connected}>{connected ? 'live' : 'offline'}</span>
  </header>

  {#if dash}
    <p class="summary">
      Milestone <strong>{dash.milestone ?? 'none'}</strong> · {dash.run_state.replace('_', ' ')}
      {#if dash.synced_at !== null}
        · read from GitHub {minutesSince(dash.synced_at)} min ago
      {/if}
    </p>
    {#if dash.github_error}
      <p class="error" role="alert">GitHub read failed: {dash.github_error}</p>
    {/if}

    <section class="controls">
      {#if canStart}
        <label>
          Milestone
          <input bind:value={milestoneInput} placeholder={dash.milestone ?? 'e.g. M3'} />
        </label>
        <button onclick={start}>Start</button>
      {:else}
        <button onclick={() => post('/api/pause')} disabled={dash.run_state === 'pausing'}>Pause</button>
        <button class="danger" onclick={() => post('/api/stop')}>Stop</button>
      {/if}
    </section>
    {#if error}<p class="error" role="alert">{error}</p>{/if}

    <section class="group needs-you">
      <h2>Needs you <span class="count">{dash.needs_you.length}</span></h2>
      {#each dash.needs_you as item (`${item.issue.number}:${item.reason}`)}
        <p>{@render issueLine(item.issue)} <span class="note">{item.reason}</span></p>
      {:else}
        <p class="empty">Nothing waiting for you.</p>
      {/each}
    </section>

    <section class="group">
      <h2>Running now</h2>
      {#if dash.running}
        <p>
          {@render issueLine(dash.running.issue)}
          <span class="note">{dash.running.step} · {minutesSince(dash.running.step_started_at)} min</span>
          {#if dash.running.waiting_for_limit_until !== null}
            <span class="note">waiting for limit reset ({minutesUntil(dash.running.waiting_for_limit_until)} min)</span>
          {/if}
          {#if dash.running.transcript}
            <a class="pr" href={dash.running.transcript} target="_blank" rel="noreferrer">transcript</a>
          {/if}
        </p>
      {:else}
        <p class="empty">Nothing running.</p>
      {/if}
    </section>

    {#each otherGroups as group (group.title)}
      <section class="group">
        <h2>{group.title} <span class="count">{group.issues.length}</span></h2>
        {#each group.issues as issue (issue.number)}
          <p>{@render issueLine(issue)}</p>
        {/each}
      </section>
    {/each}
  {:else}
    <p class="empty">Waiting for the daemon at /api/events…</p>
  {/if}
</main>

<style>
  main {
    max-width: 720px;
    margin: 0 auto;
    padding: 16px;
  }
  header {
    display: flex;
    align-items: center;
    justify-content: space-between;
  }
  h1 {
    font-size: 1.25rem;
    margin: 0;
  }
  h2 {
    font-size: 1rem;
    margin: 0 0 8px;
  }
  .connection {
    font-size: 0.8rem;
    color: var(--warn);
  }
  .connection.on {
    color: var(--good);
  }
  .summary {
    color: var(--muted);
  }
  .controls {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
    align-items: end;
  }
  label {
    display: flex;
    flex-direction: column;
    font-size: 0.8rem;
    color: var(--muted);
    flex: 1 1 160px;
  }
  input,
  button {
    font: inherit;
    padding: 10px 14px;
    border-radius: 8px;
    border: 1px solid var(--border);
    background: var(--card);
    color: var(--text);
  }
  button {
    cursor: pointer;
    min-width: 88px;
  }
  button.danger {
    color: var(--warn);
  }
  .error {
    color: var(--warn);
  }
  .group {
    background: var(--card);
    border: 1px solid var(--border);
    border-radius: 10px;
    padding: 12px 14px;
    margin-top: 12px;
  }
  .group p {
    margin: 4px 0;
  }
  .needs-you {
    border-color: var(--warn);
  }
  .count,
  .note,
  .empty {
    color: var(--muted);
    font-weight: normal;
  }
  .note::before {
    content: '· ';
  }
  .pr {
    margin-left: 4px;
  }
</style>
