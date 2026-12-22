<script lang="ts">
  import { tick } from 'svelte';
  import { plural } from './lib/format';
  import Group from './lib/Group.svelte';
  import IssueDetail from './lib/IssueDetail.svelte';
  import IssueRow from './lib/IssueRow.svelte';
  import { live } from './lib/live.svelte';
  import NeedsYou from './lib/NeedsYou.svelte';
  import Pipeline from './lib/Pipeline.svelte';
  import Running from './lib/Running.svelte';

  $effect(() => live.connect());

  // `#/issue/7` shows one issue, so the phone's back button returns to the dashboard.
  let hash = $state(location.hash);
  const opened = $derived(Number(/^#\/issue\/(\d+)$/.exec(hash)?.[1] ?? 0));

  // Back on the dashboard everything is where the owner left it.
  let scroll = 0;
  let doneOpen = $state(false);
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
    return `${waiting > 0 ? `(${waiting}) ` : ''}afterhours${dash.milestone ? ` · ${dash.milestone}` : ''}`;
  });

  /** Why nothing runs, when the pipeline is on. */
  const quiet = $derived.by(() => {
    if (!dash?.milestone || dash.running) return null;
    const next = dash.ready_next[0];
    const goesOn = next ? `#${next.number} is next.` : '';
    switch (dash.run_state) {
      case 'paused':
      case 'stopped':
        return next ? `Nothing runs. Resume to go on: ${goesOn}` : 'Nothing runs.';
      case 'running': {
        if (dash.synced_at === null) return null;
        if (dash.hold) {
          const { waiting, limit } = dash.hold;
          return `${plural(waiting, 'PR waits', 'PRs wait')} for your review, and the limit is ${limit}. Merge or close ${waiting > limit ? waiting - limit + 1 : 'one'} and ${next ? `#${next.number}` : 'the next issue'} starts.`;
        }
        if (next) return `Starting #${next.number}…`;
        if (dash.open_issues.length === 0) {
          return dash.done.length > 0
            ? 'Every issue is closed. New issues in the milestone start on their own.'
            : 'The milestone has no issues yet. Add some on GitHub and they start on their own.';
        }
        return 'Nothing is ready to start. afterhours goes on once GitHub changes.';
      }
      default:
        return null;
    }
  });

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
    <div class="groups" class:stale={!live.connected}>
      <Pipeline {dash} />

      {#if dash.needs_you.length > 0}
        <section aria-labelledby="needs-you">
          <h2 id="needs-you">Needs you <span class="badge">{dash.needs_you.length}</span></h2>
          <NeedsYou items={dash.needs_you} />
        </section>
      {/if}

      {#if dash.running}
        <Running running={dash.running} />
      {:else if quiet}
        <section class="card quiet-card" class:hold={dash.hold !== null}>{quiet}</section>
      {/if}

      {#if dash.waiting_for_merge.length > 0}
        <Group title="Waiting for your merge" count={dash.waiting_for_merge.length}>
          {#each dash.waiting_for_merge as issue (issue.number)}
            <IssueRow {issue}>
              {#snippet actions()}
                {#if issue.pr}
                  <a class="button primary" href={issue.pr.url} target="_blank" rel="noreferrer">
                    Review PR #{issue.pr.number}
                  </a>
                {/if}
                {#if live.canHandBack(issue.number)}
                  <button
                    onclick={() => live.askSendBack(issue)}
                    disabled={live.busy[`/api/issues/${issue.number}/hand-back`]}
                  >
                    Send back
                  </button>
                {/if}
              {/snippet}
            </IssueRow>
          {/each}
        </Group>
      {/if}

      {#if dash.ready_next.length > 0}
        <Group title="Ready next" hint="in this order" count={dash.ready_next.length}>
          {#each dash.ready_next as issue (issue.number)}<IssueRow {issue} />{/each}
        </Group>
      {/if}

      {#if dash.blocked.length > 0}
        <Group title="Blocked" count={dash.blocked.length}>
          {#each dash.blocked as issue (issue.number)}<IssueRow {issue} />{/each}
        </Group>
      {/if}

      {#if dash.not_queued.length > 0}
        <Group title="Not queued" hint="afterhours leaves these alone" count={dash.not_queued.length}>
          {#each dash.not_queued as issue (issue.number)}
            {#snippet handBack()}
              <button
                onclick={() => live.handBack(issue.number)}
                disabled={live.busy[`/api/issues/${issue.number}/hand-back`]}
              >
                Hand back
              </button>
            {/snippet}
            <IssueRow {issue} showPr actions={live.canHandBack(issue.number) ? handBack : undefined} />
          {/each}
        </Group>
      {/if}

      {#if dash.done.length > 0}
        <Group title="Done" count={dash.done.length} folds bind:open={doneOpen}>
          {#each dash.done as issue (issue.number)}<IssueRow {issue} />{/each}
        </Group>
      {/if}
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

<dialog bind:this={dialog} onclose={() => (live.question = null)} aria-labelledby="question">
  {#if live.question}
    <h2 id="question">{live.question.title}</h2>
    <p class="muted">{live.question.text}</p>
    <div class="answers">
      <button onclick={() => dialog?.close()}>Cancel</button>
      <button class="primary" class:danger={live.question.danger} onclick={confirmed}>{live.question.yes}</button>
    </div>
  {/if}
</dialog>

<style>
  main {
    max-width: 760px;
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
  .groups {
    display: grid;
    /* Long titles wrap instead of widening the page. */
    grid-template-columns: minmax(0, 1fr);
    gap: 16px;
  }
  .stale {
    opacity: 0.7;
  }
  #needs-you {
    display: flex;
    align-items: center;
    gap: 8px;
    margin: 4px 0 8px;
    font-size: 1rem;
    font-weight: 650;
  }
  .badge {
    font-size: 0.8125rem;
    padding: 0 8px;
    border-radius: 99px;
    background: var(--warn);
    color: var(--bg);
    font-variant-numeric: tabular-nums;
  }
  .quiet-card {
    padding: 14px 16px;
    color: var(--muted);
  }
  .quiet-card.hold {
    color: var(--text);
    background: var(--warn-soft);
    border-color: color-mix(in srgb, var(--warn) 45%, var(--border));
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
