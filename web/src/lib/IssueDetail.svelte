<script lang="ts">
  import { ago, clockTime, duration, stepName } from './format';
  import { live } from './live.svelte';
  import Transcript from './Transcript.svelte';
  import type { DashboardState } from './types/DashboardState';
  import type { IssueRef } from './types/IssueRef';
  import type { StepEntry } from './types/StepEntry';

  let { number, dash }: { number: number; dash: DashboardState } = $props();

  const running = $derived(dash.running?.issue.number === number ? dash.running : null);
  const needs = $derived(dash.needs_you.filter((item) => item.issue.number === number));

  /** The issue as its group lists it, and the group's name. */
  const found = $derived.by((): { issue: IssueRef; group: string } | null => {
    if (running) return { issue: running.issue, group: 'Running now' };
    const groups: [string, IssueRef[]][] = [
      ['Waiting for your merge', dash.waiting_for_merge],
      ['Ready next', dash.ready_next],
      ['Blocked', dash.blocked],
      ['Not queued', dash.not_queued],
      ['Done', dash.done],
      ['Needs you', needs.map((item) => item.issue)],
    ];
    for (const [group, issues] of groups) {
      const issue = issues.find((other) => other.number === number);
      if (issue) return { issue, group };
    }
    return null;
  });

  // An issue is in no group for a moment, from its end to the next read of GitHub.
  let last = $state.raw<{ number: number; issue: IssueRef; synced: number | null } | null>(null);
  $effect(() => {
    if (found) last = { number, issue: found.issue, synced: dash.synced_at };
  });
  const known = $derived(last?.number === number ? last : null);
  const issue = $derived(found?.issue ?? known?.issue);
  const between = $derived(!found && known !== null && known.synced === dash.synced_at);

  let steps = $state.raw<StepEntry[] | null>(null);
  let stepsError = $state<string | null>(null);
  $effect(() => {
    // Every new state may have ended a step or started one.
    void dash;
    let stale = false;
    let again: ReturnType<typeof setTimeout> | undefined;
    const load = async () => {
      try {
        const response = await fetch(`/api/steps?issue=${number}&limit=200`);
        if (!response.ok) throw new Error(await response.text());
        const list = (await response.json()) as StepEntry[];
        if (!stale) {
          steps = list;
          stepsError = null;
          // The daemon shows an issue as running a moment before its step is in the run log.
          if (running && (list.length === 0 || list[0].ended_at !== null)) {
            again = setTimeout(load, 2000);
          }
        }
      } catch {
        if (!stale) stepsError = 'Cannot read the steps from the daemon.';
      }
    };
    load();
    return () => {
      stale = true;
      clearTimeout(again);
    };
  });

  /** The session shown: the one picked, else the running one, else the newest. */
  let picked = $state<string | null>(null);
  $effect(() => {
    void number;
    return () => (picked = null);
  });
  const shown = $derived(
    picked ?? running?.transcript ?? steps?.find((step) => step.transcript)?.transcript ?? null,
  );

  const isNow = (step: StepEntry) =>
    step === steps?.[0] && step.ended_at === null && step.step === running?.step;

  /** The running step's transcript is the one the daemon reports: the list may lag behind. */
  const transcriptOf = (step: StepEntry) =>
    isNow(step) ? (running?.transcript ?? step.transcript) : step.transcript;

  function outcome(step: StepEntry): { text: string; tone: string } {
    switch (step.outcome) {
      case 'done':
        return { text: 'Done', tone: 'good' };
      case 'stopped':
        return { text: 'Asked a question', tone: 'warn' };
      case 'failed':
        return { text: 'Failed', tone: 'bad' };
      case 'killed':
        return { text: 'Stopped', tone: 'warn' };
      default:
        return isNow(step)
          ? { text: 'Running', tone: 'now' }
          : { text: 'Interrupted', tone: 'warn' };
    }
  }

  const queued = $derived(dash.ready_next.some((next) => next.number === number));
  const canHandBack = $derived(live.canHandBack(number) && !queued);
</script>

<nav><a class="button quiet" href="#/">← Dashboard</a></nav>

<header>
  <h1 tabindex="-1"><span class="muted">#{number}</span> {issue?.title ?? ''}</h1>
  <p class="small muted">
    {#if found}
      {found.group}{#if found.issue.note}: {found.issue.note}{/if}
    {:else if between || dash.synced_at === null}
      Reading GitHub…
    {:else}
      Not in the launched milestone.
    {/if}
  </p>
  {#if running && running.waiting_for_limit_until !== null}
    <p class="needs small" role="status">
      The Claude usage limit is reached. The session goes on at
      {clockTime(running.waiting_for_limit_until, live.now)}.
    </p>
  {/if}
  {#each needs as item, index (`${item.kind}:${index}`)}
    <p class="needs small">{item.reason}</p>
  {/each}
  <div class="actions">
    {#if canHandBack}
      <button
        class="primary"
        onclick={() => live.handBack(number)}
        disabled={live.busy[`/api/issues/${number}/hand-back`]}
      >
        Hand back to afterhours
      </button>
    {/if}
    {#if issue?.pr}
      <a class="button" href={issue.pr.url} target="_blank" rel="noreferrer">PR #{issue.pr.number}</a>
    {/if}
    {#if issue}
      <a class="button" href={issue.url} target="_blank" rel="noreferrer">Issue on GitHub</a>
    {/if}
  </div>
</header>

<section class="card">
  <h2>Steps</h2>
  {#if stepsError}
    <p class="empty small muted">{stepsError}</p>
  {:else if steps === null}
    <p class="empty small muted">Loading…</p>
  {:else if steps.length === 0 && !running}
    <p class="empty small muted">afterhours has not worked on this issue yet.</p>
  {:else}
    <ul>
      {#each steps as step (`${step.step}-${step.attempt}-${step.started_at}`)}
        {@const end = outcome(step)}
        {@const transcript = transcriptOf(step)}
        <li>
          <button
            class="step"
            aria-pressed={transcript !== null && shown === transcript}
            disabled={transcript === null}
            title={transcript === null ? 'No session ran in this step' : undefined}
            onclick={() => (picked = isNow(step) ? null : transcript)}
          >
            <span class="name">
              {stepName[step.step]}{#if step.attempt > 1}&nbsp;<span class="muted">{step.attempt}</span>{/if}
              {#if transcript?.endsWith('/setup.log')}<span class="muted">(setup)</span>{/if}
            </span>
            <span class="outcome {end.tone}">{end.text}</span>
            <span class="time small muted">
              {#if end.tone === 'now'}
                {duration(live.now - step.started_at)}
              {:else if step.ended_at !== null}
                {duration(step.ended_at - step.started_at)}, {ago(live.now - step.ended_at)}
              {:else}
                {ago(live.now - step.started_at)}
              {/if}
            </span>
          </button>
        </li>
      {/each}
    </ul>
  {/if}
  {#if shown}
    {#key shown}
      <Transcript
        path={shown}
        live={running?.transcript === shown}
        waiting={running !== null && running.waiting_for_limit_until !== null}
      />
    {/key}
  {/if}
</section>

<style>
  nav {
    margin: 0 0 4px -14px;
  }
  header {
    margin-bottom: 16px;
  }
  h1 {
    font-size: 1.375rem;
    line-height: 1.25;
    overflow-wrap: anywhere;
  }
  h1:focus {
    outline: none;
  }
  .needs {
    margin-top: 8px;
    padding: 8px 12px;
    border-radius: 8px;
    background: var(--warn-soft);
    overflow-wrap: anywhere;
  }
  .actions {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
    margin-top: 12px;
  }
  h2 {
    font-size: 1rem;
    font-weight: 650;
    padding: 12px 16px 8px;
  }
  .empty {
    padding: 0 16px 14px;
  }
  ul {
    list-style: none;
    margin: 0;
    padding: 0 8px 8px;
    max-height: 264px;
    overflow: auto;
  }
  .step {
    display: grid;
    grid-template-columns: minmax(84px, auto) 1fr auto;
    justify-items: start;
    gap: 10px;
    width: 100%;
    padding: 0 10px;
    border-color: transparent;
    background: none;
    font-weight: 500;
  }
  .step:disabled {
    opacity: 1;
  }
  .step[aria-pressed='true'] {
    background: var(--accent-soft);
  }
  .outcome {
    font-size: 0.875rem;
  }
  .good {
    color: var(--good);
  }
  .warn {
    color: var(--warn);
  }
  .bad {
    color: var(--bad);
  }
  .now {
    color: var(--accent);
  }
  .time {
    text-align: right;
    font-weight: 400;
  }
</style>
