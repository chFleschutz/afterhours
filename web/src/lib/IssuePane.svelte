<script lang="ts">
  import { app } from './app.svelte';
  import Before from './Before.svelte';
  import Dock from './Dock.svelte';
  import { draftKey } from './drafts.svelte';
  import Findings from './Findings.svelte';
  import { capital, clock, sentence } from './format';
  import Glyph from './Glyph.svelte';
  import Head, { type Crumb } from './Head.svelte';
  import Kept from './Kept.svelte';
  import { third } from './marks';
  import Menu, { type Entry } from './Menu.svelte';
  import MergeButton from './MergeButton.svelte';
  import Pane from './Pane.svelte';
  import { turnAt, workPlace, type Found, type Place } from './place';
  import PullRequest from './PullRequest.svelte';
  import Session from './Session.svelte';
  import StepBar from './StepBar.svelte';
  import { firstTab, runKey } from './steps';
  import type { Action } from './types/Action';
  import type { Project } from './types/Project';
  import { boxOf, isFree, issueRuns, onceResumed, statusLine, takenAsItIs } from './words';
  import Words from './Words.svelte';

  // An issue, or a milestone's own work on its PR.
  let { project, found }: { project: Project; found: Found } = $props();

  const row = $derived(found.row);
  const milestone = $derived(found.milestone);
  const number = $derived(row.number);
  const place = $derived<Place>({ project: project.id, kind: 'issue', id: number });
  const has = (action: Action) => row.actions.includes(action);
  const box = $derived(boxOf(row.actions, row.status));
  const hasText = $derived(app.drafts.get(draftKey(place, row.question)).trim() !== '');
  const turn = $derived(app.state ? turnAt(app.state, place) : null);

  /** The tab the owner chose. Without one the pane goes along with the work. */
  let picked = $state<string | null>(null);
  const natural = $derived(firstTab(row));
  const shown = $derived(
    picked !== null && (picked === 'pr' ? row.pr : row.steps.some((run) => runKey(run) === picked)) ? picked : natural,
  );
  const run = $derived(row.steps.find((step) => runKey(step) === shown) ?? null);
  /** What waits or happens now belongs to the tab where it does. */
  const isNow = $derived(shown === natural);
  const answers = $derived(row.talk !== null && !row.talk.terminal);
  const live = $derived(isNow && (answers || (row.status === 'working' && (run === null || run.ended_at === null))));
  const file = $derived((isNow ? row.talk?.transcript : null) ?? run?.transcript ?? null);
  const question = $derived(isNow && shown !== 'pr' ? row.question : null);
  const now = $derived(app.state?.working.find((work) => app.state && keyMatches(work))?.now ?? null);

  function keyMatches(work: NonNullable<typeof app.state>['working'][number]): boolean {
    const at = workPlace(app.state!, work);
    return at.project === project.id && at.kind === 'issue' && at.id === number;
  }

  const crumbs = $derived<Crumb[]>([
    { text: project.name, to: { project: project.id, kind: 'project' } },
    ...(milestone
      ? [{ text: `${milestone.code ?? ''} ${milestone.name}`.trim(), to: { project: project.id, kind: 'milestone', id: milestone.title } as Place }]
      : []),
    { text: found.own ? `Pull request #${number}` : `#${number}` },
  ]);

  /** The page on GitHub that goes with what shows: the checks, the PR once there is one to look at, else the issue. */
  const link = $derived.by(() => {
    const { pr } = row;
    if (pr && run?.step === 'ci') return { text: 'Checks', href: `${pr.url}/checks` };
    if (pr && (shown === 'pr' || found.own || ['ready', 'look', 'landed'].includes(row.status))) return { text: 'Review on GitHub', href: `${pr.url}/files` };
    return { text: 'Issue', href: row.url };
  });
  const more = $derived.by(() => {
    const entries: Entry[] = [];
    if (link.text !== 'Issue' && !found.own) entries.push({ label: 'Issue on GitHub', href: row.url });
    if (link.text !== 'Review on GitHub' && row.pr) entries.push({ label: `Pull request #${row.pr.number} on GitHub`, href: row.pr.url });
    if (has('open_worktree')) {
      entries.push(
        { label: 'Open its folder', does: () => act({ act: 'open_worktree', issue: number, editor: false }) },
        { label: 'Open its folder in VS Code', does: () => act({ act: 'open_worktree', issue: number, editor: true }) },
      );
    }
    if (row.status === 'question' && has('continue')) entries.push({ label: 'Go on without an answer', does: () => goOn(null) });
    if (has('dismiss') && turn) {
      const { subject, kind } = turn;
      entries.push({ label: 'Take it off Your turn', does: () => act({ act: 'dismiss', subject, kind }, { settles: true }) });
    }
    return entries;
  });

  function act(what: Parameters<typeof app.act>[1], after: Parameters<typeof app.act>[2] = {}) {
    return app.act(project.id, what, after);
  }

  const name = $derived(found.own ? (milestone?.code ?? 'The pull request') : `#${number}`);

  const later = $derived(onceResumed(project));

  function goOn(text: string | null) {
    const say = has('request_changes')
      ? `A session makes the changes to ${name}${later}, then it is your turn again.`
      : has('decide')
        ? isFree(name, milestone, project)
        : `${name} goes on${text && row.status === 'question' ? ' with your answer' : ''}${later}.`;
    return act({ act: 'continue', issue: number, text }, { say, settles: true, then: has('decide') ? decided : undefined });
  }

  const accepted = $derived(
    found.own ? takenAsItIs(name, project) : `${name} is accepted as it is.${milestone && later ? ` It goes into the milestone's branch${later}.` : ''}`,
  );

  /** The milestone's next issue that needs a decision, after the last one the milestone and its Run. */
  function decided(): Place | null {
    if (!milestone) return null;
    const next = milestone.issues.find((other) => other.status === 'decision' && other.number !== number);
    return next ? { project: project.id, kind: 'issue', id: next.number } : { project: project.id, kind: 'milestone', id: milestone.title };
  }

  function send(text: string | null, goesOn: boolean) {
    if (goesOn) return goOn(text);
    const say = row.status === 'working' ? 'It reads this at its next step.' : 'It answers here and waits for you.';
    return act({ act: 'ask', issue: number, text: text ?? '' }, { say });
  }
</script>

{#snippet status()}
  {#if answers && isNow}
    <p class="live"><Glyph mark="ring" k={third(run?.step ?? null)} />It answers you</p>
  {:else if row.talk?.terminal && isNow}
    <p class="live">Open in a terminal since {clock(row.talk.since)}. Close it there to go on here.</p>
  {:else if !isNow || row.status === 'question'}
    <!-- The question itself says it, and an older tab has nothing to add. -->
  {:else if row.status === 'working'}
    <p class="live"><Glyph mark="ring" k={third(row.step)} />{capital(now ?? row.reason ?? 'Works')}</p>
  {:else if row.status === 'failed'}
    <div class="wash failed" data-start>
      <p class="what bad"><Glyph mark="failed" />{sentence(row.reason ?? 'This step failed')}</p>
    </div>
  {:else if row.status === 'look'}
    <div class="wash">
      <p class="what you"><Glyph mark="look" /><span><Words parts={sentence(row.reason ?? 'The review left findings open')} project={project.id} /></span></p>
      {#if found.own}
        <p>It gets ready by itself once the missing issues are in. You can also accept it as it is.</p>
      {:else}
        <p>It goes no further by itself. Say what to do about it{has('land_anyway') ? ', or accept it as it is' : ''}.</p>
      {/if}
      {#if row.pr}<Findings pr={row.pr} />{/if}
    </div>
  {:else if row.status === 'ready'}
    <!-- Merge asks back because of these, so they stand here with their words. -->
    {#if row.pr && row.pr.findings.length > 0}
      <section>
        <h2>Still open on it</h2>
        <Findings pr={row.pr} />
      </section>
    {/if}
  {:else}
    <p class="line"><Words parts={statusLine(row, milestone, project.activity)} project={project.id} /></p>
    {#if row.status === 'decision' && row.question === null}
      <div class="buttons"><a class="b" href={row.url}>Read the question on GitHub</a></div>
    {/if}
  {/if}
{/snippet}

<Pane follow={shown !== 'pr' && run !== null} latest={live ? 'Follow' : 'To the end'} shows="{project.id} {number} {shown}">
  {#snippet head()}
    <Head {crumbs} title={row.title}>
      {#snippet buttons()}
        <a class="b q" data-github href={link.href} title="On GitHub (G)">{link.text}</a>
        {#if has('open_terminal')}
          <button class="b q" onclick={() => act({ act: 'open_terminal', issue: number })}>Open in Claude Code</button>
        {/if}
        {#if has('stop')}
          <button
            class="b q"
            disabled={app.pending !== null}
            onclick={() => act({ act: 'stop', issue: number }, { say: `${name} stopped. Its work is kept.` })}>Stop</button
          >
        {/if}
        <Menu entries={more} />
        {#if has('take')}
          <button
            class="b"
            disabled={app.pending !== null}
            onclick={() => act({ act: 'take', issue: number }, { say: isFree(name, milestone, project) })}>Hand it to Claude</button
          >
        {/if}
        {#if has('run')}
          <button
            class="b"
            class:p={milestone === null}
            disabled={app.pending !== null}
            onclick={() => act({ act: 'run_issue', issue: number }, { say: issueRuns(row, project) })}
          >
            {milestone ? 'Run this issue alone' : 'Run'}
          </button>
        {/if}
        {#if has('land_anyway')}
          <button
            class="b"
            disabled={app.pending !== null}
            onclick={() => act({ act: 'land_anyway', issue: number }, { say: accepted, settles: true })}>Accept it as it is</button
          >
        {/if}
        {#if has('merge') && row.pr}
          <MergeButton project={project.id} pr={row.pr} {name} {hasText} onsolve={has('request_changes') ? goOn : null} />
        {/if}
      {/snippet}
      {#if row.steps.length > 0 || row.pr}
        <StepBar
          steps={row.steps}
          own={found.own}
          hasPr={row.pr !== null}
          {shown}
          onpick={(key) => (picked = key === natural ? null : key)}
        />
      {/if}
    </Head>
  {/snippet}

  {#if has('merge') && row.pr}<Before before={row.pr.before_merging} project={project.id} />{/if}
  <Kept {place} />
  {#if shown === 'pr' && row.pr}
    {@render status()}
    <PullRequest pr={row.pr} project={project.id} reviewed={row.steps.some((step) => step.step === 'review' && step.outcome === 'done')} />
  {:else if run || question}
    <Session project={project.id} issue={number} {file} checkout={project.path} {question} {live}>
      {#if run && file === null && !live && question === null}
        <p class="dim">{run.note ?? 'No session ran in this step.'}</p>
      {/if}
      {@render status()}
    </Session>
  {:else}
    {@render status()}
  {/if}

  {#snippet dock()}
    {#if box}<Dock {place} {box} question={row.question} onsend={send} />{/if}
  {/snippet}
</Pane>

<style>
  .live {
    display: flex;
    align-items: center;
    gap: 10px;
    color: var(--ink2);
    font-size: 13px;
  }
  .what {
    display: flex;
    gap: 10px;
    font-weight: 600;
  }
  .what > :global(svg) {
    margin-top: 3px;
  }
  .line {
    color: var(--ink);
  }
</style>
