<script lang="ts">
  import { Feed } from './feed.svelte';
  import { clockTime, duration, stepName } from './format';
  import Icon from './Icon.svelte';
  import { live } from './live.svelte';
  import StepProgress from './StepProgress.svelte';
  import type { RunningIssue } from './types/RunningIssue';
  import type { TranscriptEntry } from './types/TranscriptEntry';
  import Title from './Title.svelte';

  let { running, milestone }: { running: RunningIssue; milestone: string | null } = $props();

  const { issue } = $derived(running);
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

<li class="card">
  {#if milestone}<p class="small muted milestone">{milestone}</p>{/if}
  <h3>
    <a href="#/issue/{issue.number}">
      <span class="muted">#{issue.number}</span>
      <Title text={issue.title} />
    </a>
  </h3>

  <div class="steps"><StepProgress {running} /></div>

  {#if running.waiting_for_limit_until !== null}
    <p class="limit small" role="status">
      The Claude usage limit is reached. The session goes on at
      <strong>{clockTime(running.waiting_for_limit_until, live.now)}</strong>
      (in {duration(running.waiting_for_limit_until - live.now)}).
    </p>
  {:else}
    <p class="activity small" title={activity}>{activity}</p>
  {/if}

  <p class="small muted time">{stepName[running.step]} for {duration(live.now - running.step_started_at)}</p>
  <div class="actions">
    <a class="button compact" href="#/issue/{issue.number}">Open session{' '}<span class="sr-only">of #{issue.number}</span></a>
    <a class="button compact" href={issue.url} target="_blank" rel="noreferrer" title="Issue on GitHub">
      Issue{' '}<span class="sr-only">#{issue.number} on GitHub</span><Icon name="away" />
    </a>
    {#if issue.pr}
      <a class="button compact" href={issue.pr.url} target="_blank" rel="noreferrer" title="Pull request on GitHub">
        PR #{issue.pr.number}<Icon name="away" />
      </a>
    {/if}
    <button class="compact danger stop" onclick={() => live.askStop(issue.number)} disabled={live.busy['/api/stop']}>
      Stop{' '}<span class="sr-only">#{issue.number}</span>
    </button>
  </div>
</li>

<style>
  .card {
    display: flex;
    flex-direction: column;
    padding: 14px 16px;
  }
  .milestone {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  h3 {
    font-size: 1rem;
    font-weight: 650;
    overflow-wrap: anywhere;
  }
  h3 a {
    color: inherit;
    text-decoration: none;
  }
  h3 a:hover {
    text-decoration: underline;
  }
  .steps {
    margin: 12px 0;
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
  .time {
    margin-top: 8px;
  }
  /* Cards side by side have their buttons on one line. */
  .actions {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    margin-top: auto;
    padding-top: 8px;
  }
  .stop {
    margin-left: auto;
  }
</style>
