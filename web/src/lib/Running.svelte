<script lang="ts">
  import { Feed } from './feed.svelte';
  import { clockTime, duration, stepName } from './format';
  import { live } from './live.svelte';
  import type { RunningIssue } from './types/RunningIssue';
  import type { TranscriptEntry } from './types/TranscriptEntry';

  let { running }: { running: RunningIssue } = $props();

  const steps = ['implement', 'review', 'ci'] as const;
  const at = $derived(steps.indexOf(running.step));
  const setup = $derived(running.transcript?.endsWith('/setup.log') ?? false);

  // What the session does right now, from the end of its transcript.
  const path = $derived(running.transcript);
  let feed = $state.raw<Feed | null>(null);
  $effect(() => {
    if (!path) {
      feed = null;
      return;
    }
    const opened = new Feed(path, true);
    feed = opened;
    return () => opened.close();
  });

  function latest(entries: TranscriptEntry[]): string | null {
    for (let i = entries.length - 1; i >= 0; i--) {
      const { kind, text } = entries[i];
      if (kind === 'say' || kind === 'tool' || kind === 'result' || kind === 'plain') {
        return text.split('\n', 1)[0];
      }
    }
    return null;
  }

  const activity = $derived.by(() => {
    if (running.waiting_for_limit_until !== null) return null;
    if (running.step === 'ci' && !running.transcript) return 'Waiting for the checks on the PR';
    const line = feed ? latest(feed.entries) : null;
    return line ?? (setup ? 'Preparing the worktree' : 'Starting the session');
  });
</script>

<section class="card" aria-label="Running now">
  <div class="top">
    <p class="small muted">Running now</p>
    <h2>
      <a href="#/issue/{running.issue.number}">
        <span class="muted">#{running.issue.number}</span>
        {running.issue.title}
      </a>
    </h2>
  </div>

  <ol>
    {#each steps as step, index (step)}
      <li class:done={index < at} class:now={index === at} aria-current={index === at ? 'step' : undefined}>
        {stepName[step]}
        {#if index < at}<span class="sr-only">done</span>{/if}
      </li>
    {/each}
    <li>{running.issue.auto_merge ? 'Merge' : 'Your review'}</li>
  </ol>

  {#if running.waiting_for_limit_until !== null}
    <p class="limit small" role="status">
      The Claude usage limit is reached. The session goes on at
      <strong>{clockTime(running.waiting_for_limit_until, live.now)}</strong>
      (in {duration(running.waiting_for_limit_until - live.now)}).
    </p>
  {:else}
    <p class="activity small" title={activity}>{activity}</p>
  {/if}

  <div class="foot small">
    <span class="muted">{stepName[running.step]} for {duration(live.now - running.step_started_at)}</span>
    {#if running.transcript}<a href="#/issue/{running.issue.number}">Follow the session</a>{/if}
    {#if running.issue.pr}
      <a href={running.issue.pr.url} target="_blank" rel="noreferrer">PR #{running.issue.pr.number}</a>
    {/if}
  </div>
</section>

<style>
  section {
    padding: 14px 16px;
  }
  h2 {
    font-size: 1.125rem;
    font-weight: 650;
    overflow-wrap: anywhere;
  }
  h2 a {
    color: inherit;
    text-decoration: none;
  }
  h2 a:hover {
    text-decoration: underline;
  }
  ol {
    display: grid;
    grid-template-columns: repeat(4, 1fr);
    gap: 6px;
    list-style: none;
    margin: 14px 0 12px;
    padding: 0;
    font-size: 0.8125rem;
    color: var(--muted);
  }
  ol li {
    padding-top: 6px;
    border-top: 4px solid var(--border);
  }
  ol li.done {
    border-color: var(--good);
  }
  ol li.now {
    border-color: var(--accent);
    color: var(--text);
    font-weight: 650;
    animation: pulse 2s ease-in-out infinite;
  }
  @keyframes pulse {
    50% {
      border-color: color-mix(in srgb, var(--accent) 45%, var(--border));
    }
  }
  .activity {
    font-family: var(--mono);
    font-size: 0.8125rem;
    padding: 8px 10px;
    border-radius: 8px;
    background: var(--inset);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .limit {
    padding: 8px 10px;
    border-radius: 8px;
    background: var(--warn-soft);
  }
  .foot {
    display: flex;
    flex-wrap: wrap;
    gap: 4px 14px;
    margin-top: 10px;
  }
</style>
