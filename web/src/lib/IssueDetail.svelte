<script lang="ts">
  import { tick } from 'svelte';
  import Chat from './Chat.svelte';
  import Composer from './Composer.svelte';
  import { ago, clockTime, duration, sentence, stepName } from './format';
  import { askOf, holdText, isBack, needsName, rowsOf, startsWhen, statusName, type Row } from './issues';
  import Icon from './Icon.svelte';
  import { live } from './live.svelte';
  import Question from './Question.svelte';
  import StepProgress from './StepProgress.svelte';
  import Transcript from './Transcript.svelte';
  import type { DashboardState } from './types/DashboardState';
  import type { StepEntry } from './types/StepEntry';
  import Title from './Title.svelte';

  let { number, dash }: { number: number; dash: DashboardState } = $props();

  const running = $derived(dash.running.find((run) => run.issue.number === number) ?? null);
  const needs = $derived(dash.needs_you.filter((item) => item.issue.number === number));

  /** The issue as its milestone lists it, and the milestone. */
  const listed = $derived.by((): { row: Row; hold: string | null } | null => {
    for (const milestone of dash.milestones) {
      const row = rowsOf(dash, milestone, live.seen).find((other) => other.issue.number === number);
      if (row) return { row, hold: holdText(milestone) };
    }
    return null;
  });
  const issue = $derived(listed?.row.issue ?? running?.issue ?? needs[0]?.issue ?? live.seen(number));
  const reading = $derived(
    listed?.row.status === 'reading' || dash.milestones.some((milestone) => milestone.synced_at === null),
  );
  /** The milestone's name, when more than one is in the list. */
  const within = $derived(dash.milestones.length > 1 && (listed || running) ? (issue?.milestone ?? null) : null);
  const status = $derived.by(() => {
    if (running) {
      return `${statusName.running}: ${stepName[running.step]} for ${duration(live.now - running.step_started_at)}`;
    }
    if (talk) return talk.terminal ? 'Open in a terminal on the PC' : 'Its session is answering you';
    if (!listed && issue && live.isElsewhere(issue)) {
      if (live.isQueued(issue.milestone)) return `No longer in ${issue.milestone}`;
      return issue.milestone ? `${issue.milestone} is not in the list of milestones` : 'Its milestone is not in the list';
    }
    if (!listed || listed.row.status === 'reading') return reading ? 'Reading GitHub…' : 'In no milestone of the list';
    const { row } = listed;
    const name = `${statusName[row.status]}${row.place !== null ? `, number ${row.place}` : ''}`;
    if (!row.note || row.status === 'needs') return name;
    return row.note.startsWith('By #') ? `${name} by ${row.note.slice(3)}` : `${name}: ${row.note}`;
  });

  /** A PR that afterhours had no part in waits for the owner, too, but has no session to write to. */
  const ask = $derived.by(() => {
    const kind = askOf(dash, number);
    return kind === 'review' && !live.takesBack(number) ? null : kind;
  });
  const question = $derived(needs.find((item) => item.kind === 'question')?.question ?? null);

  /** When an issue that is in line starts. */
  const starts = $derived.by(() => {
    if (listed?.row.status !== 'next') return null;
    if (talk) return `#${number} goes on once ${talk.terminal ? 'you close its terminal' : 'its session has answered you'}.`;
    const { place } = listed.row;
    const back = isBack(listed.row.issue);
    if (listed.hold && !back) return listed.hold;
    if (place !== null && place > 1) {
      return `#${number} is number ${place} in its milestone. The next one starts ${startsWhen(dash, back)}.`;
    }
    return `#${number} is the next one of its milestone. It starts ${startsWhen(dash, back)}.`;
  });

  const talk = $derived(live.talkOf(number));
  const closed = $derived(listed?.row.status === 'done');

  let session = $state<HTMLElement>();
  let goOn = $state<HTMLElement>();
  let transcript = $state<Transcript>();
  function toBox() {
    picked = null;
    const card = goOn ?? session;
    const box = card?.querySelector('textarea');
    (box ?? card)?.scrollIntoView({ block: 'center' });
    box?.focus({ preventScroll: true });
  }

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
    return () => (picked = talked = null);
  });
  /** What the owner last talked to stays on the page after the answer. */
  let talked = $state<string | null>(null);
  $effect(() => {
    if (running) talked = null;
    else if (talk) talked = talk.transcript;
  });
  const shown = $derived(
    picked ??
      talk?.transcript ??
      running?.transcript ??
      talked ??
      steps?.find((step) => step.transcript)?.transcript ??
      null,
  );
  const shownStep = $derived(steps?.find((step) => transcriptOf(step) === shown) ?? null);
  /** A session, and not only the worktree's setup, worked on the issue. */
  const hasSession = $derived(
    steps?.some((step) => step.transcript !== null && !step.transcript.endsWith('/setup.log')) ?? false,
  );
  // The window opens on the PC: from the phone the owner would not see it.
  const atPc = ['localhost', '127.0.0.1', '[::1]'].includes(location.hostname);

  function sent() {
    picked = null;
    transcript?.refresh();
  }

  async function pick(transcript: string | null) {
    picked = transcript;
    await tick();
    session?.scrollIntoView({ block: 'nearest' });
  }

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

  /** The issue can go on, but it does not wait for an answer. */
  const canHandBack = $derived(ask === null && listed?.row.status !== 'next' && live.canHandBack(number));
</script>

<div class="detail">
  <nav><a class="button quiet" href="#/">← Dashboard</a></nav>

  <header>
    <h1 tabindex="-1"><span class="muted">#{number}</span> <Title text={issue?.title ?? ''} /></h1>
    <p class="small muted">{within ? `${within} · ` : ''}{status}</p>
    {#if running}<div class="progress"><StepProgress {running} /></div>{/if}
    {#if running && running.waiting_for_limit_until !== null}
      <p class="needs small" role="status">
        The Claude usage limit is reached. The session goes on at
        {clockTime(running.waiting_for_limit_until, live.now)}.
      </p>
    {/if}
    {#each needs as item, index (`${item.kind}:${index}`)}
      <p class="needs small">
        {#if item.kind === 'question' || item.kind === 'stopped'}{needsName[item.kind]}.{:else}{sentence(item.reason)}{/if}
        {#if ask === item.kind}
          <button class="link" onclick={toBox}>{ask === 'question' ? 'Read and answer it' : hasSession ? 'Talk to its session' : 'Go on with it'}</button>
        {/if}
      </p>
    {/each}
    <div class="actions">
      {#if canHandBack}
        <button
          class="primary"
          onclick={() => live.reply(number, '', false)}
          disabled={live.isSending(number)}
        >
          Hand back
        </button>
      {/if}
      {#if issue?.pr}
        <a class="button" href={issue.pr.url} target="_blank" rel="noreferrer">
          PR #{issue.pr.number}<Icon name="away" />
        </a>
      {/if}
      {#if issue}
        <a class="button" href={issue.url} target="_blank" rel="noreferrer">
          Issue on GitHub<Icon name="away" />
        </a>
      {/if}
      {#if atPc && hasSession && !running && !talk && !closed}
        <button onclick={() => live.openTerminal(number)} disabled={live.isSending(number)}>Open in terminal</button>
      {/if}
      {#if running}
        <button class="danger" onclick={() => live.askStop(number)} disabled={live.busy['/api/stop']}>Stop</button>
      {/if}
    </div>
  </header>

  {#if ask === 'question' && !running && issue}
    <section class="card box">
      <h2>The session asks</h2>
      <div class="asked">
        {#if question !== null}
          <Question issue={number} text={question} />
        {:else}
          <p class="small muted">
            afterhours could not read the question. It is at the end of the session below and
            <a href={issue.url} target="_blank" rel="noreferrer">on the issue</a>.
          </p>
        {/if}
      </div>
    </section>
  {:else if starts}
    <p class="card box small" role="status">{starts}</p>
  {/if}

  {#if issue && ask && steps !== null && !hasSession}
    <section class="card box" bind:this={goOn} aria-labelledby="go-on">
      <h2 id="go-on">Go on with it</h2>
      <p class="small muted about">No session has worked on it yet.</p>
      {#key number}<Composer {issue} {ask} {question} />{/key}
    </section>
  {/if}

  {#if shown}
    <section class="card session" bind:this={session} aria-label="Session">
      <div class="title">
        <h2>
          {#if shown.endsWith('/setup.log')}
            Worktree setup
          {:else if shownStep}
            {stepName[shownStep.step]} session{#if shownStep.attempt > 1}&nbsp;<span class="muted">{shownStep.attempt}</span>{/if}
          {:else}
            Session
          {/if}
        </h2>
        {#if picked}<button class="link small" onclick={() => pick(null)}>Back to the newest</button>{/if}
      </div>
      {#key shown}
        <Transcript
          bind:this={transcript}
          path={shown}
          live={running?.transcript === shown || (talk !== null && talk.transcript === shown)}
          doing={talk?.terminal
            ? 'Open in a terminal on the PC'
            : talk
              ? 'Answering…'
              : running?.waiting_for_limit_until
                ? 'Waiting for the usage limit to reset'
                : 'Working…'}
        />
      {/key}
      {#if !closed && (hasSession || running)}
        {#key number}<Chat {number} {issue} {running} {ask} {question} onsent={sent} />{/key}
      {/if}
    </section>
  {/if}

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
              onclick={() => pick(isNow(step) ? null : transcript)}
            >
              <span class="name">
                {stepName[step.step]}{#if step.attempt > 1}&nbsp;<span class="muted">{step.attempt}</span>{/if}
                {#if transcript?.endsWith('/setup.log')}<span class="muted">(setup)</span>{/if}
              </span>
              <span class="outcome {end.tone}">{end.text}</span>
              <span class="time small muted">
                {#if end.tone === 'now'}
                  <span>{duration(live.now - step.started_at)}</span>
                {:else if step.ended_at !== null}
                  <span>took {duration(step.ended_at - step.started_at)}</span>
                  <span>{ago(live.now - step.ended_at)}</span>
                {:else}
                  <span>{ago(live.now - step.started_at)}</span>
                {/if}
              </span>
            </button>
          </li>
        {/each}
      </ul>
    {/if}
  </section>
</div>

<style>
  .detail {
    max-width: 860px;
    margin: 0 auto;
  }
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
  .progress {
    max-width: 480px;
    margin-top: 12px;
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
  section {
    margin-top: 12px;
  }
  .session {
    overflow: hidden;
  }
  .title {
    display: flex;
    align-items: center;
    justify-content: space-between;
    padding-right: 16px;
  }
  .box {
    padding: 14px 16px;
  }
  .box h2 {
    padding: 0;
  }
  .asked {
    margin-top: 8px;
  }
  .about {
    margin: 4px 0 12px;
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
    display: flex;
    justify-content: flex-end;
    gap: 0 14px;
    font-weight: 400;
    white-space: nowrap;
  }
  @media (max-width: 480px) {
    .step {
      grid-template-columns: auto auto minmax(0, 1fr);
      justify-items: stretch;
      text-align: left;
    }
    .time {
      flex-direction: column;
      align-items: flex-end;
      padding: 4px 0;
    }
  }
</style>
