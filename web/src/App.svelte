<script lang="ts">
  import { tick } from 'svelte';
  import AddMilestone from './lib/AddMilestone.svelte';
  import Composer from './lib/Composer.svelte';
  import { plural } from './lib/format';
  import IssueDetail from './lib/IssueDetail.svelte';
  import { upNext } from './lib/issues';
  import { live } from './lib/live.svelte';
  import Milestone from './lib/Milestone.svelte';
  import NeedsYou from './lib/NeedsYou.svelte';
  import Pipeline from './lib/Pipeline.svelte';
  import Running from './lib/Running.svelte';
  import Title from './lib/Title.svelte';

  $effect(() => live.connect());

  // `#/issue/7` shows one issue, so the phone's back button returns to the dashboard.
  let hash = $state(location.hash);
  const opened = $derived(Number(/^#\/issue\/(\d+)$/.exec(hash)?.[1] ?? 0));

  // Back on the dashboard everything is where the owner left it.
  let scroll = 0;
  $effect(() => {
    history.scrollRestoration = 'manual';
  });
  async function navigated() {
    if (opened === 0) scroll = window.scrollY;
    hash = location.hash;
    await tick();
    window.scrollTo(0, opened > 0 ? 0 : scroll);
    if (opened > 0) document.querySelector('h1')?.focus();
  }

  const dash = $derived(live.dash);

  const title = $derived.by(() => {
    if (!dash) return 'afterhours';
    if (opened > 0) return `#${opened} · afterhours`;
    const waiting = dash.needs_you.length;
    const { milestones } = dash;
    const name = milestones.length === 1 ? milestones[0].title : plural(milestones.length, 'milestone');
    return `${waiting > 0 ? `(${waiting}) ` : ''}afterhours${milestones.length > 0 ? ` · ${name}` : ''}`;
  });

  /** The milestone every issue is from, so the cards do not name it. */
  const only = $derived(dash?.milestones.length === 1 ? dash.milestones[0].title : null);

  /** Whether the pipeline has room for one more issue and finds none. */
  const room = $derived(
    dash?.run_state === 'running' &&
      dash.running.length < dash.parallel &&
      upNext(dash).length === 0 &&
      // One is ready there, and its milestone says why it waits.
      dash.milestones.every((milestone) => milestone.hold === null),
  );

  /** What is below the pipeline on a phone, by the id of its heading. */
  const sections = $derived(
    [
      { id: 'needs-you', name: 'Needs you', count: dash?.needs_you.length ?? 0 },
      { id: 'running', name: 'Running', count: dash?.running.length ?? 0 },
      { id: 'milestones', name: 'Milestones', count: dash?.milestones.length ?? 0 },
    ].filter((section) => section.count > 0),
  );
  /** Not a link: the address says which page is open. */
  function jump(id: string) {
    const heading = document.getElementById(id);
    heading?.scrollIntoView();
    heading?.focus({ preventScroll: true });
  }

  let dialog = $state<HTMLDialogElement>();
  $effect(() => {
    if (live.question) dialog?.showModal();
  });
  $effect(() => {
    const moot = live.question?.moot?.();
    if (!moot) return;
    dialog?.close();
    live.say(moot);
  });

  function confirmed() {
    const question = live.question;
    // Answered: from now on it cannot become moot.
    live.question = null;
    dialog?.close();
    question?.run();
  }

  // The browser reports a closed dialog a little later: by then it may show the next question.
  let sendBack = $state<HTMLDialogElement>();
  $effect(() => {
    if (live.sendingBack) sendBack?.showModal();
  });
</script>

<svelte:head><title>{title}</title></svelte:head>
<svelte:window onhashchange={navigated} />

<main>
  <div class="brand small">
    <a class="home" href="#/">
      <img src="/icon.svg" alt="" width="24" height="24" />
      <strong>afterhours</strong>
    </a>
    {#if live.project}
      <a class="repo muted" href="https://github.com/{live.project.repo}" target="_blank" rel="noreferrer">
        {live.project.repo}
      </a>
    {/if}
    <span class="connection" class:off={!live.connected} role="status">
      {live.connected ? 'Live' : 'Reconnecting…'}
    </span>
  </div>

  {#if !dash}
    <section class="card alone">
      <h2>{live.connected ? 'Loading…' : 'Looking for the daemon…'}</h2>
      {#if !live.connected}
        <p class="small muted">Start it on the PC with <code>afterhours serve</code>. This page connects on its own.</p>
      {/if}
    </section>
  {:else if opened > 0}
    <IssueDetail number={opened} {dash} />
  {:else}
    <h1 class="sr-only">Dashboard</h1>
    <div class="columns" class:stale={!live.connected}>
      <div class="column">
        <Pipeline {dash} />

        {#if sections.length > 0}
          <nav class="jumps" aria-label="On this page">
            {#each sections as { id, name, count } (id)}
              <button class="compact" onclick={() => jump(id)}>
                {name} <span class="count" class:waiting={id === 'needs-you'}>{count}</span>
              </button>
            {/each}
            <button class="compact" onclick={() => jump('add')}>Add</button>
          </nav>
        {/if}

        {#if dash.needs_you.length > 0}
          <section aria-labelledby="needs-you">
            <h2 class="section" id="needs-you" tabindex="-1">
              Needs you <span class="count waiting">{dash.needs_you.length}</span>
            </h2>
            <NeedsYou items={dash.needs_you} />
          </section>
        {/if}

        {#if dash.running.length > 0}
          <section aria-labelledby="running">
            <h2 class="section" id="running" tabindex="-1">Running now <span class="count">{dash.running.length}</span></h2>
            <ul class="running">
              {#each dash.running as running (running.issue.number)}
                <Running {running} milestone={only === running.issue.milestone ? null : running.issue.milestone} />
              {/each}
            </ul>
            {#if room}
              <p class="small muted room">There is room for one more, but nothing else is ready.</p>
            {/if}
          </section>
        {/if}
      </div>

      <div class="column">
        {#if dash.milestones.length > 0}
          <section aria-labelledby="milestones">
            <h2 class="section" id="milestones" tabindex="-1">
              {dash.milestones.length === 1 ? 'Milestone' : 'Milestones'}
              {#if dash.milestones.length > 1}<span class="small muted">in this order</span>{/if}
            </h2>
            <div class="column">
              {#each dash.milestones as milestone, place (milestone.title)}
                <Milestone {milestone} {place} {dash} />
              {/each}
            </div>
          </section>
        {/if}
        <AddMilestone {dash} />
      </div>
    </div>
  {/if}
</main>

<div class="notices" aria-live="polite">
  {#if live.notice}
    <div class="notice" class:error={live.notice.error}>
      <span>{live.notice.text}</span>
      <button class="quiet" onclick={() => (live.notice = null)}>Close</button>
    </div>
  {/if}
</div>

<dialog bind:this={dialog} onclose={() => dialog?.open || (live.question = null)} aria-labelledby="question">
  {#if live.question}
    <h2 id="question">{live.question.title}</h2>
    <p class="muted">{live.question.text()}</p>
    <div class="answers">
      <button onclick={() => dialog?.close()}>Cancel</button>
      <button class="primary" class:danger={live.question.danger} onclick={confirmed}>{live.question.yes}</button>
    </div>
  {/if}
</dialog>

<dialog
  class="wide"
  bind:this={sendBack}
  onclose={() => sendBack?.open || (live.sendingBack = null)}
  aria-labelledby="send-back"
>
  {#if live.sendingBack}
    {@const issue = live.sendingBack}
    <h2 id="send-back">Send PR #{issue.pr?.number} back</h2>
    <p class="muted">#{issue.number} <Title text={issue.title} /></p>
    <p class="small about">A new review session makes the changes, pushes them and waits for CI.</p>
    <Composer
      {issue}
      ask="review"
      inDialog
      onsent={(sent) => {
        // By now it may be the dialog of another PR.
        if (live.sendingBack?.number === sent) sendBack?.close();
      }}
    >
      <button onclick={() => sendBack?.close()}>Cancel</button>
    </Composer>
  {/if}
</dialog>

<style>
  main {
    max-width: 1280px;
    margin: 0 auto;
    padding: 12px 16px calc(80px + env(safe-area-inset-bottom));
  }
  .brand {
    display: flex;
    align-items: center;
    gap: 12px;
    min-height: 44px;
    margin-bottom: 8px;
  }
  .home {
    display: flex;
    align-items: center;
    gap: 8px;
    color: inherit;
    text-decoration: none;
    font-size: 1rem;
  }
  .home img {
    border-radius: 6px;
  }
  .repo {
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    text-decoration: none;
  }
  .repo:hover {
    text-decoration: underline;
  }
  .connection {
    display: flex;
    align-items: center;
    gap: 6px;
    margin-left: auto;
    white-space: nowrap;
    color: var(--muted);
  }
  .connection::before {
    content: '';
    width: 8px;
    height: 8px;
    border-radius: 50%;
    background: var(--good);
  }
  .connection.off {
    color: var(--warn);
  }
  .connection.off::before {
    background: var(--warn);
  }
  .columns {
    display: grid;
    gap: 20px;
  }
  .column {
    display: grid;
    /* Long titles wrap instead of widening the page. */
    grid-template-columns: minmax(0, 1fr);
    align-content: start;
    gap: 16px;
    min-width: 0;
  }
  .jumps {
    display: flex;
    flex-wrap: wrap;
    gap: 5px;
  }
  .jumps button {
    gap: 4px;
    padding: 0 7px;
    font-size: 0.78rem;
  }
  .jumps .count {
    padding: 0 6px;
    font-size: 0.75rem;
  }
  @media (min-width: 1040px) {
    .jumps {
      display: none;
    }
    main {
      padding-inline: 24px;
    }
    .columns {
      grid-template-columns: minmax(0, 1fr) minmax(0, 1fr);
      gap: 24px;
    }
  }
  .stale {
    opacity: 0.7;
  }
  .waiting {
    background: var(--warn);
    color: var(--bg);
  }
  .section .small {
    font-weight: 400;
  }
  .running {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(min(100%, 280px), 1fr));
    gap: 10px;
    list-style: none;
    margin: 0;
    padding: 0;
  }
  .room {
    margin-top: 8px;
  }
  .alone {
    padding: 24px 16px;
    text-align: center;
  }
  .alone h2 {
    font-size: 1.125rem;
  }
  .alone p {
    margin-top: 6px;
  }
  code {
    font-family: var(--mono);
  }
  .notices {
    position: fixed;
    inset: auto 0 0;
    display: flex;
    justify-content: center;
    padding: 0 16px calc(16px + env(safe-area-inset-bottom));
    pointer-events: none;
  }
  .notice {
    display: flex;
    align-items: center;
    gap: 8px;
    max-width: 560px;
    padding: 6px 6px 6px 16px;
    border: 1px solid var(--border);
    border-radius: var(--radius);
    background: var(--card);
    box-shadow: 0 6px 24px rgb(0 0 0 / 0.25);
    overflow-wrap: anywhere;
    pointer-events: auto;
  }
  .notice.error {
    border-color: var(--bad);
    background: var(--bad-soft);
  }
  dialog {
    width: min(440px, calc(100vw - 32px));
    padding: 20px;
    border: 1px solid var(--border);
    border-radius: 14px;
    background: var(--card);
    color: var(--text);
  }
  dialog.wide {
    width: min(560px, calc(100vw - 32px));
  }
  .about {
    margin-bottom: 14px;
  }
  dialog::backdrop {
    background: rgb(0 0 0 / 0.5);
  }
  dialog h2 {
    font-size: 1.125rem;
  }
  dialog p {
    margin-top: 8px;
  }
  .answers {
    display: flex;
    justify-content: flex-end;
    gap: 8px;
    margin-top: 18px;
  }
</style>
