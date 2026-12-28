<script lang="ts">
  import { app } from './app.svelte';
  import Before from './Before.svelte';
  import BigStrip from './BigStrip.svelte';
  import Changed from './Changed.svelte';
  import Decided from './Decided.svelte';
  import Dock from './Dock.svelte';
  import Findings from './Findings.svelte';
  import { draftKey } from './drafts.svelte';
  import { clock, count, day, plural, sentence, size, stepName, when } from './format';
  import Glyph from './Glyph.svelte';
  import Head from './Head.svelte';
  import Kept from './Kept.svelte';
  import Markdown from './Markdown.svelte';
  import { markOf } from './marks';
  import Menu, { type Entry } from './Menu.svelte';
  import MergeButton from './MergeButton.svelte';
  import Pane from './Pane.svelte';
  import { turnAt, type Place } from './place';
  import Title from './Title.svelte';
  import type { Action } from './types/Action';
  import type { IssueRow } from './types/IssueRow';
  import type { Milestone } from './types/Milestone';
  import type { Project } from './types/Project';
  import { boxOf, decisions, isFree, isOn, lines, milestoneRuns, onceResumed, ownWord, phaseLine, rests, rowWord, takenAsItIs, type Line } from './words';
  import Words from './Words.svelte';

  let { project, milestone }: { project: Project; milestone: Milestone } = $props();

  const title = $derived(milestone.title);
  const name = $derived(milestone.code ?? milestone.name);
  const pr = $derived(milestone.pr);
  const own = $derived(milestone.own);
  const place = $derived<Place>({ project: project.id, kind: 'milestone', id: title });
  const has = (action: Action) => milestone.actions.includes(action);
  // What is written here goes to the session on the milestone's PR, which has that PR's number.
  const writeTo = $derived(own?.number ?? pr?.number ?? null);
  /** The own work asks or stopped: its session is the place to answer, not a box here. */
  const asks = $derived(own ? ownWord(own) : null);
  const waits = $derived(own && app.state ? turnAt(app.state, { project: project.id, kind: 'issue', id: own.number }) !== null : false);
  const box = $derived(
    writeTo === null || asks ? null : boxOf([...milestone.actions.filter((action) => action === 'request_changes' || action === 'ask'), ...(own?.actions.includes('ask') ? (['ask'] as Action[]) : [])], null),
  );
  const turn = $derived(app.state ? turnAt(app.state, place) : null);
  const hasText = $derived(app.drafts.get(draftKey(place, null)).trim() !== '');

  function act(what: Parameters<typeof app.act>[1], after: Parameters<typeof app.act>[2] = {}) {
    return app.act(project.id, what, after);
  }

  function change(text: string | null) {
    if (writeTo === null) return Promise.resolve(false);
    return act({ act: 'continue', issue: writeTo, text }, { say: `A session makes the changes to ${name}${onceResumed(project)}, then it is your turn again.`, settles: true });
  }

  function send(text: string | null, goesOn: boolean) {
    if (writeTo === null) return Promise.resolve(false);
    return goesOn
      ? change(text)
      : act({ act: 'ask', issue: writeTo, text: text ?? '' }, { say: 'It answers on its pull request and waits for you.' });
  }

  function discard() {
    const gone = pr ? `This closes pull request #${pr.number} and deletes the milestone's branch.` : "This deletes the milestone's branch.";
    const back = milestone.landed > 0 ? ` The ${plural(milestone.landed, 'issue')} in it can run again from the start.` : '';
    app.ask(gone + back, {
      label: 'Discard it',
      does: () => act({ act: 'discard', milestone: title }, { say: `${name} is discarded. Its issues are open.`, settles: true }),
    });
  }

  function run(anyway: boolean) {
    const confirm = { label: 'Run anyway', does: () => run(true) };
    act({ act: 'run', milestone: title, anyway }, { say: milestoneRuns(milestone, project), confirm });
  }

  /** In a paused project Run has all of it go on, this milestone too. */
  const resumes = $derived(has('run') && isOn(milestone) && rests(project.activity));

  const more = $derived.by(() => {
    const entries: Entry[] = [];
    if (pr) entries.push({ label: 'Milestone on GitHub', href: milestone.url });
    if (own?.actions.includes('open_worktree')) {
      const issue = own.number;
      entries.push(
        { label: 'Open its folder', does: () => act({ act: 'open_worktree', issue, editor: false }) },
        { label: 'Open its folder in VS Code', does: () => act({ act: 'open_worktree', issue, editor: true }) },
      );
    }
    if (has('dismiss') && turn) {
      const { subject, kind } = turn;
      entries.push({ label: 'Take it off Your turn', does: () => act({ act: 'dismiss', subject, kind }, { settles: true }) });
    }
    if (has('pause') && resumes) {
      const say = `${name} stays off when you resume ${project.name}.`;
      entries.push({ label: 'Switch this milestone off', does: () => act({ act: 'pause', milestone: title }, { say }) });
    }
    if (has('discard')) entries.push({ label: 'Discard this branch…', does: discard });
    return entries;
  });

  // Since the owner left: what is older waits in a fold.
  const left = $derived(app.state?.left_at ?? null);
  const all = $derived(lines(milestone.history, own?.number ?? null));
  const since = $derived(left === null ? [] : all.filter((line) => line.at >= left));
  const before = $derived(all.filter((line) => !since.includes(line)));

  const decided = $derived(decisions(milestone));
  const isReady = $derived(milestone.phase === 'ready' || milestone.phase === 'merged');
  const rows = $derived(own ? [...milestone.issues, own] : milestone.issues);
  const titleOf = (number: number) => milestone.issues.find((issue) => issue.number === number)?.title ?? '';

  /** Behind an issue in the list. One that could run says so only when the milestone can. */
  function word(row: IssueRow) {
    if (row === own && row.status === 'working' && row.step) return { text: stepName(row.step), tone: undefined };
    return milestone.refused !== null && row.status === 'idle' && row.reason === null ? { text: '', tone: undefined } : rowWord(row);
  }
</script>

{#snippet timeline(list: Line[])}
  <!-- One night needs no dates, its times say enough. -->
  {@const isLong = list.length > 0 && list.at(-1)!.at - list[0].at > 20 * 3600}
  <div class="table">
    {#each list as line, index (index)}
      {#if isLong && (index === 0 || day(line.at) !== day(list[index - 1].at))}
        <div class="day"><time>{day(line.at).replace(/^\w+ /, '')}</time></div>
      {/if}
      {@const time = new Date(line.at * 1000)}
      {#if line.issues.length === 1}
        <button onclick={() => app.go({ project: project.id, kind: 'issue', id: line.issues[0] })}>
          <time datetime={time.toISOString()}>{clock(line.at)}</time>
          <span>{line.text}<span class="which"><Title text={titleOf(line.issues[0])} /></span></span>
          <span class="m">{line.size ? size(...line.size) : ''}</span>
        </button>
      {:else}
        <div><time datetime={time.toISOString()}>{clock(line.at)}</time><span><Words parts={line.text} project={project.id} /></span></div>
      {/if}
    {/each}
  </div>
{/snippet}

{#snippet night()}
  {#if since.length > 0}
    <section>
      <h2>Since you left<small>{when(left!, app.now)}</small></h2>
      {@render timeline(since)}
    </section>
  {/if}
{/snippet}

<Pane shows="{project.id} {title}">
  {#snippet head()}
    <Head
      crumbs={[{ text: project.name, to: { project: project.id, kind: 'project' } }, { text: milestone.code ?? 'Milestone' }]}
      title={milestone.name || title}
    >
      {#snippet buttons()}
        <a class="b q" data-github href={pr ? `${pr.url}/files` : milestone.url} title="On GitHub (G)">{pr ? 'Review on GitHub' : 'Milestone'}</a>
        <Menu entries={more} />
        {#if has('pause') && !resumes}
          <button
            class="b"
            disabled={app.pending !== null}
            onclick={() => act({ act: 'pause', milestone: title }, { say: 'What runs finishes, nothing new starts.' })}>Pause</button
          >
        {/if}
        {#if has('run')}
          <button
            class="b"
            class:p={!has('merge') && !app.isAsked}
            disabled={app.pending !== null}
            onclick={() => run(false)}>{resumes ? 'Resume' : 'Run'}</button
          >
        {/if}
        {#if has('land_anyway') && own}
          <button
            class="b"
            disabled={app.pending !== null}
            onclick={() => act({ act: 'land_anyway', issue: own.number }, { say: takenAsItIs(name, project), settles: true })}>Accept it as it is</button
          >
        {/if}
        {#if has('merge') && pr}
          <MergeButton project={project.id} {pr} {name} {hasText} onsolve={has('request_changes') && writeTo !== null ? change : null} />
        {/if}
      {/snippet}
      <p class="say"><Words parts={phaseLine(milestone, project.activity)} project={project.id} /></p>
      <BigStrip project={project.id} {milestone} />
    </Head>
  {/snippet}

  {#if own && asks}
    <div class="wash" class:failed={own.status === 'failed'}>
      <p class="what {asks.tone ?? ''}"><Glyph mark={markOf(own)} />{asks.text}</p>
      {#if own.reason && own.status !== 'stopped'}<p>{sentence(own.reason)}</p>{/if}
      <div class="buttons"><button class="b" class:y={waits} onclick={() => app.go({ project: project.id, kind: 'issue', id: own.number })}>{asks.button}</button></div>
    </div>
  {/if}
  {#if has('merge') && pr}<Before before={pr.before_merging} project={project.id} />{/if}
  <Kept {place} />
  <!-- Before the merge counts what the pull request does, not how the night went. -->
  {#if isReady}
    {#if pr?.summary}<Markdown text={pr.summary} />{/if}
  {:else}
    {@render night()}
  {/if}
  {#if has('merge') && pr && pr.findings.length > 0}
    <section>
      <h2>Still open on it</h2>
      <Findings {pr} />
    </section>
  {/if}
  <Decided {decided} project={project.id} note={pr ? '' : `${count(decided.length)} so far`} />
  {#if pr}<Changed changed={pr.changed_checks} project={project.id} />{/if}
  {#if pr?.try_it}
    <section class="try">
      <h2>Try it</h2>
      <Markdown text={pr.try_it} copies />
    </section>
  {/if}
  {#if pr?.summary && !isReady}
    <section class="try">
      <h2>What it does</h2>
      <Markdown text={pr.summary} />
    </section>
  {/if}
  <section>
    <h2>Issues</h2>
    <div class="table">
      {#each rows as row (row.number)}
        {@const { text, tone } = word(row)}
        <div class="issue">
          <button onclick={() => app.go({ project: project.id, kind: 'issue', id: row.number })}>
            <span class="no">#{row.number}</span>
            <span>{#if row === own}The pull request: last tests and checks{:else}<Title text={row.title} />{/if}</span>
            <span class="m {tone ?? ''}">{text}</span>
          </button>
          {#if row.actions.includes('take')}
            <button
              class="b s"
              disabled={app.pending !== null}
              aria-label="Hand #{row.number} to Claude"
              onclick={() => act({ act: 'take', issue: row.number }, { say: isFree(`#${row.number}`, milestone, project) })}>Hand it to Claude</button
            >
          {/if}
        </div>
      {/each}
    </div>
  </section>
  {#if isReady}{@render night()}{/if}
  {#if before.length > 0}
    {#if since.length > 0}
      <details>
        <summary>{plural(before.length, 'thing')} before that</summary>
        {@render timeline(before)}
      </details>
    {:else}
      <section>
        <h2>So far</h2>
        {@render timeline(before)}
      </section>
    {/if}
  {/if}

  {#snippet dock()}
    {#if box}<Dock {place} {box} onsend={send} />{/if}
  {/snippet}
</Pane>

<style>
  .say {
    margin-top: 6px;
    color: var(--ink2);
  }
  .which {
    margin-left: 10px;
    color: var(--ink3);
  }
  .what {
    display: flex;
    gap: 10px;
    font-weight: 600;
  }
  .what > :global(svg) {
    margin-top: 3px;
  }
  /* An issue of the owner's has a button of its own beside the row's. */
  .issue {
    grid-template-columns: minmax(0, 1fr) auto;
    align-items: start;
    gap: 0;
    padding: 0;
  }
  .issue > button:first-child {
    display: grid;
    grid-template-columns: 52px minmax(0, 1fr) auto;
    gap: 12px;
    padding: 7px 8px;
    border-radius: 6px;
  }
  .issue > button:first-child:hover {
    background: var(--hover);
  }
  .issue > .b {
    margin: 5px 8px 0 4px;
  }
  .try :global(.markdown) {
    margin-top: 6px;
  }
  .day {
    padding-bottom: 0;
  }
  details {
    color: var(--ink3);
    font-size: 13px;
  }
  details .table {
    margin-top: 6px;
    color: var(--ink);
  }
  summary {
    width: fit-content;
    border-radius: 4px;
    cursor: pointer;
  }
  summary:hover {
    color: var(--ink);
  }
</style>
