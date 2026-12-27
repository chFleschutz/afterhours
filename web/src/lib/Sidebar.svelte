<script lang="ts">
  import { tick } from 'svelte';
  import { app } from './app.svelte';
  import { doing, duration, plural, when } from './format';
  import Glyph, { type Mark } from './Glyph.svelte';
  import { markOf, third, TURN_MARK } from './marks';
  import { findIssue, keyOf, projectOf, turnPlace, workPlace, type Place } from './place';
  import Strip from './Strip.svelte';
  import Title from './Title.svelte';
  import type { AppState } from './types/AppState';
  import type { IssueRow } from './types/IssueRow';
  import type { Milestone } from './types/Milestone';
  import type { Project } from './types/Project';
  import type { Subject } from './types/Subject';
  import type { Turn } from './types/Turn';
  import { FIX, projectWord, TURN } from './words';

  let { state: all }: { state: AppState } = $props();

  /** Issues listed under a running milestone or a project; the pane has the rest. */
  const FEW = 4;
  const CHOSEN = '[data-row][tabindex="0"]';

  const selected = $derived(keyOf(app.place));
  // Each issue is one row, once: what waits or works is not listed again below its project.
  // Two problems of a project are one row, too: its page shows both.
  const turns = $derived(
    all.turns
      .map((turn) => ({ turn, place: turnPlace(all, turn), code: codeOf(turn.project, turn.subject) }))
      .filter(({ place }, index, list) => list.findIndex((other) => keyOf(other.place) === keyOf(place)) === index),
  );
  const working = $derived(all.working.map((work) => ({ work, place: workPlace(all, work), code: codeOf(work.project, work.subject) })));
  const above = $derived(new Set([...turns, ...working].map(({ place }) => keyOf(place))));

  /** A milestone's row, below or in Your turn, stands for an issue that has none of its own. */
  const near = $derived.by(() => {
    const { place } = app;
    const project = place.kind === 'issue' ? projectOf(all, place.project) : null;
    if (!project || place.kind !== 'issue' || above.has(keyOf(place))) return null;
    const found = findIssue(project, place.id);
    if (!found) return null;
    const { milestone } = found;
    if (milestone) return first(next(project, milestone)).includes(found.row) ? null : keyOf(milestonePlace(project, milestone));
    return listed(project).includes(found.row) ? null : keyOf({ project: project.id, kind: 'loose' });
  });

  /** Every row, from top to bottom. */
  const rows = $derived([
    ...[...turns, ...working].map(({ place }) => keyOf(place)),
    ...all.projects.flatMap((project) => [
      keyOf({ project: project.id, kind: 'project' }),
      ...project.milestones.flatMap((milestone) => [
        keyOf(milestonePlace(project, milestone)),
        ...first(next(project, milestone)).map((issue) => keyOf(issuePlace(project, issue))),
      ]),
      keyOf({ project: project.id, kind: 'loose' }),
      ...listed(project).map((issue) => keyOf(issuePlace(project, issue))),
    ]),
  ]);
  /** The Tab key stops at one row, the arrows go through all of them. */
  const stop = $derived(near ?? (rows.includes(selected) ? selected : rows[0]));

  let list = $state<HTMLElement>();
  // What the owner did not click on, like the next turn, may be out of view.
  $effect(() => {
    void selected;
    tick().then(() => {
      if (document.activeElement?.matches(CHOSEN)) return;
      list?.querySelector(CHOSEN)?.scrollIntoView({ block: 'nearest' });
    });
  });

  function codeOf(project: string, subject: Subject): string {
    if (subject.kind === 'issue') return `#${subject.id}`;
    if (subject.kind === 'project') return '';
    const milestone = projectOf(all, project)?.milestones.find((other) => other.title === subject.id);
    return milestone?.code ?? '';
  }

  /** A project's problem is a sentence, too long to stand beside the project's name. */
  function aboutProject(turn: Turn): string | null {
    if (turn.subject.kind !== 'project') return null;
    return turn.title === all.claude.problem?.text ? 'All projects' : (projectOf(all, turn.project)?.name ?? turn.project);
  }

  function issuePlace(project: Project, issue: IssueRow): Place {
    return { project: project.id, kind: 'issue', id: issue.number };
  }

  function milestonePlace(project: Project, milestone: Milestone): Place {
    return { project: project.id, kind: 'milestone', id: milestone.title };
  }

  const isAbove = (project: Project, issue: IssueRow) => above.has(keyOf(issuePlace(project, issue)));
  const isNext = (issue: IssueRow) => issue.status === 'next' || issue.status === 'waiting';

  /** What a running milestone takes by itself from here on. */
  function next(project: Project, milestone: Milestone): IssueRow[] {
    if (milestone.phase !== 'working' && milestone.phase !== 'finishing') return [];
    return milestone.issues.filter((issue) => isNext(issue) && !isAbove(project, issue));
  }

  /** One more than fits is shown at once: `1 more` takes the same line. */
  const first = (issues: IssueRow[]) => (issues.length <= FEW + 1 ? issues : issues.slice(0, FEW));

  const rest = (project: Project) => project.loose.filter((issue) => !isAbove(project, issue));

  /** The issues without a milestone that have a row: all of a few, of many those that come next. */
  function listed(project: Project): IssueRow[] {
    const others = rest(project);
    return others.length <= FEW ? others : others.filter(isNext).slice(0, FEW);
  }

  function milestoneWord(milestone: Milestone): string {
    switch (milestone.phase) {
      case 'finishing':
        return 'Last tests';
      case 'ready':
        return 'Ready';
      case 'merged':
        return 'Merged';
      default:
        return milestone.phase !== 'off' || milestone.landed > 0 ? `${milestone.landed} of ${milestone.total} done` : plural(milestone.total, 'issue');
    }
  }

  const claude = $derived(all.claude);
  const used = $derived(claude.five_hours ?? claude.week);
  const limited = $derived(claude.limited_until !== null && claude.limited_until > app.now ? claude.limited_until : null);
  const planUse = $derived(
    [
      claude.five_hours !== null ? `${Math.round(claude.five_hours)}% of the five hours` : '',
      claude.week !== null ? `${Math.round(claude.week)}% of the week` : '',
    ]
      .filter((part) => part !== '')
      .join(', ') + ' of your Claude plan used',
  );
  const isWeek = $derived(claude.week !== null && (claude.five_hours === null || claude.week >= 90));
</script>

{#snippet row(place: Place, mark: Mark, k: number, code: string, title: string, meta: { text: string; tone?: string }, sub = '', dim = false)}
  {@const key = keyOf(place)}
  <button class="row" class:two={sub !== ''} class:faint={dim} class:on={key === selected || key === near} aria-current={key === selected} data-row tabindex={key === stop ? 0 : -1} onclick={() => app.go(place)} title={sub === '' ? title : `${title}: ${sub}`}>
    <Glyph {mark} {k} />
    <span class="t">
      <span class="cut">{#if code}<span class="n">{code}</span>{/if}<Title text={title} /></span>
      {#if sub}<small class="cut">{sub}</small>{/if}
    </span>
    <span class="m {meta.tone ?? ''}">{meta.text}</span>
  </button>
{/snippet}

<aside>
  <nav class="list" aria-label="Your turn, working and projects" bind:this={list}>
    {#if turns.length > 0}
      <h2 class="group you" title="N shows the next one">Your turn<span>{turns.length}</span></h2>
      {#each turns as { turn, place, code } (keyOf(place))}
        {@const about = aboutProject(turn)}
        {@const word = { text: TURN[turn.kind] ?? 'Look', tone: turn.kind === 'failed' ? 'bad' : 'you' }}
        {@render row(place, TURN_MARK[turn.kind] ?? 'problem', 0, code, about ?? turn.title, word, about === null ? '' : turn.title)}
      {/each}
    {/if}
    {#if working.length > 0}
      <h2 class="group">
        Working<span>{working.length <= all.at_once ? `${working.length} of ${all.at_once}` : working.length}</span>
      </h2>
      {#each working as { work, place, code }, index (`${keyOf(place)}${index}`)}
        {@render row(place, 'ring', third(work.step), code, work.title, { text: duration(app.now - work.since) }, doing(work.step, work.now))}
      {/each}
    {/if}
    {#each all.projects as project, index (project.id)}
      {@const place = { project: project.id, kind: 'project' } as Place}
      {@const word = projectWord(project, all.working)}
      <div class="project" class:first={index === 0 && turns.length + working.length === 0} class:on={keyOf(place) === selected}>
        <button class="name go cut" aria-current={keyOf(place) === selected} data-row tabindex={keyOf(place) === stop ? 0 : -1} onclick={() => app.go(place)} title={project.path}>{project.name}</button>
        {#if word}<span class="state">{word}</span>{/if}
        {#if project.activity === 'working'}
          <button class="b s" disabled={app.pending !== null} aria-label="Pause {project.name}" title="What runs finishes, nothing new starts" onclick={() => app.act(project.id, { act: 'pause_project' }, { say: 'What runs finishes, nothing new starts.' })}>Pause</button>
        {:else if project.activity !== 'off'}
          <button class="b s" disabled={app.pending !== null} aria-label="Resume {project.name}" onclick={() => app.act(project.id, { act: 'resume_project' }, { say: `${project.name} works again.` })}>Resume</button>
        {/if}
      </div>
      {#if project.read_at === null && project.problems.length === 0}
        <div class="skeletons" aria-label="Reading from GitHub">{#each [62, 48, 70] as width (width)}<i style:width="{width}%"></i>{/each}</div>
      {/if}
      {#each project.milestones as milestone (milestone.title)}
        {@const at = milestonePlace(project, milestone)}
        {@const key = keyOf(at)}
        {#if !above.has(key)}
          <button class="mile" class:on={key === selected || key === near} aria-current={key === selected} data-row tabindex={key === stop ? 0 : -1} onclick={() => app.go(at)} title={milestone.title}>
            <span class="cut">{#if milestone.code}<span class="n">{milestone.code}</span>{/if}<Title text={milestone.name || milestone.title} /></span>
            <span class="m">{milestoneWord(milestone)}</span>
            <Strip issues={milestone.issues} />
          </button>
        {/if}
        {@const waiting = next(project, milestone)}
        {#each first(waiting) as issue (issue.number)}
          {@render row(issuePlace(project, issue), markOf(issue), 0, `#${issue.number}`, issue.title, { text: '' }, '', true)}
        {/each}
        {#if waiting.length > FEW + 1}
          <button class="rest" onclick={() => app.go(at)}>{waiting.length - FEW} more</button>
        {/if}
      {/each}
      <!-- Right under a milestone they would look like issues of it. -->
      {#if rest(project).length > FEW || (rest(project).length > 0 && project.milestones.length > 0)}
        {@const loose = { project: project.id, kind: 'loose' } as Place}
        {@const key = keyOf(loose)}
        <button class="mile" class:on={key === selected || key === near} aria-current={key === selected} data-row tabindex={key === stop ? 0 : -1} onclick={() => app.go(loose)}>
          <span class="cut">Without a milestone</span><span class="m">{plural(project.loose.length, 'issue')}</span>
        </button>
      {/if}
      {#each listed(project) as issue (issue.number)}
        {@render row(issuePlace(project, issue), markOf(issue), 0, `#${issue.number}`, issue.title, { text: issue.status === 'next' ? 'Next' : '' }, '', true)}
      {/each}
    {/each}
  </nav>

  {#if limited !== null && all.projects.length > 0}
    <div class="ends">
      <span title="Sessions wait and go on by themselves">Claude's limit until {when(limited, app.now)}</span>
      <button class="b s" disabled={app.pending !== null} title="If you bought more usage or changed the account" onclick={() => app.act(all.projects[0].id, { act: 'fix', fix: 'retry' })}>{FIX.retry}</button>
    </div>
  {/if}
  {#if claude.sign_in_ends !== null && all.projects.length > 0}
    <div class="ends">
      <span>Claude's sign-in ends {when(claude.sign_in_ends, app.now)}</span>
      <button class="b s" onclick={() => app.act(all.projects[0].id, { act: 'fix', fix: 'sign_in_claude' })}>Sign in</button>
    </div>
  {/if}
  <div class="foot">
    <span class="pick">
      <select
        value={all.at_once}
        aria-label="Issues at once"
        title="Issues worked on at the same time, on this PC"
        onchange={(event) => {
          const n = Number(event.currentTarget.value);
          app.tell((core) => core.setAtOnce(n));
        }}
      >
        {#each { length: Math.max(all.most_at_once, all.at_once, 1) }, index (index)}<option value={index + 1}>{index + 1} at once</option>{/each}
      </select>
      <svg width="10" height="10" viewBox="0 0 10 10" aria-hidden="true"><path d="M2 3.500l3 3 3-3" /></svg>
    </span>
    <button onclick={() => app.openFolder()} title="Ctrl+O"
      ><svg width="10" height="10" viewBox="0 0 10 10" aria-hidden="true"><path d="M5 1v8M1 5h8" /></svg>Open folder</button
    >
    {#if used !== null && limited === null}
      <span class="plan" title={planUse}>
        <span class="meter"><b style:width="{Math.min(100, isWeek ? claude.week! : used)}%"></b></span>
        {isWeek ? 'Week' : 'Plan'} {Math.round(isWeek ? claude.week! : used)}%
      </span>
    {/if}
  </div>
</aside>

<style>
  aside {
    display: flex;
    flex-direction: column;
    min-height: 0;
    user-select: none;
  }
  .list {
    flex: 1;
    padding: 0 8px 12px;
    overflow-y: auto;
    scroll-padding: 14px 0;
    scrollbar-width: thin;
    scrollbar-color: var(--cell) transparent;
  }
  .group {
    display: flex;
    align-items: center;
    height: 30px;
    margin: 8px 0 0;
    padding: 0 8px;
    color: var(--ink2);
    font-size: 12px;
  }
  .group.you {
    color: var(--youtext);
  }
  .group span {
    margin-left: auto;
    color: var(--ink3);
    font-weight: 400;
    font-variant-numeric: tabular-nums;
  }
  .row {
    display: grid;
    grid-template-columns: 16px minmax(0, 1fr) auto;
    gap: 10px;
    align-items: center;
    width: 100%;
    min-height: 32px;
    padding: 0 8px;
    border-radius: 6px;
  }
  .row.two {
    min-height: 46px;
  }
  .row:hover,
  .mile:hover,
  .project:hover {
    background: var(--hover);
  }
  .row.on,
  .mile.on,
  .project.on {
    background: var(--pick);
  }
  /* Cells that are not reached yet must not sink into the chosen row. */
  .mile.on {
    --cell: light-dark(#aeb6c7, #4b5265);
  }
  /* Inside the row: beside it the list would cut the ring off. */
  .list :focus-visible {
    outline-offset: -2px;
  }
  .t,
  .t > span {
    display: block;
  }
  .t small {
    display: block;
    color: var(--ink3);
    font-size: 12px;
    line-height: 16px;
  }
  .faint .t {
    color: var(--ink2);
  }
  .m {
    color: var(--ink3);
    font-size: 12px;
    font-variant-numeric: tabular-nums;
    white-space: nowrap;
  }
  .on :is(.m, .n, small, .state) {
    color: var(--ink2);
  }
  .m.you {
    color: var(--youtext);
  }
  .m.bad {
    color: var(--bad);
  }
  .project {
    position: relative;
    display: flex;
    align-items: center;
    gap: 8px;
    height: 36px;
    margin-top: 21px;
    padding: 0 8px;
    border-radius: 6px;
  }
  .project::before {
    content: '';
    position: absolute;
    inset: -11px 0 auto;
    border-top: 1px solid var(--line);
  }
  .project.first {
    margin-top: 6px;
  }
  .project.first::before {
    content: none;
  }
  .name {
    font-weight: 650;
  }
  /* The whole line leads to the project, except for its button. */
  .name::after {
    content: '';
    position: absolute;
    inset: 0;
    border-radius: 6px;
  }
  .name:focus-visible {
    outline: none;
  }
  .name:focus-visible::after {
    outline: 2px solid var(--work);
    outline-offset: -2px;
  }
  .state {
    flex: none;
    margin-left: auto;
    color: var(--ink3);
    white-space: nowrap;
  }
  .project .b {
    position: relative;
    flex: none;
  }
  .mile {
    display: grid;
    grid-template-columns: minmax(0, 1fr) auto;
    gap: 3px 10px;
    align-items: center;
    width: 100%;
    padding: 7px 8px 8px;
    border-radius: 6px;
  }
  .mile > :global(.strip) {
    grid-column: 1/-1;
  }
  .rest {
    margin: 2px 0 4px 34px;
    border-radius: 4px;
    color: var(--ink3);
    font-size: 12px;
  }
  .rest:hover {
    color: var(--ink);
    text-decoration: underline;
    text-underline-offset: 3px;
  }
  .skeletons {
    display: grid;
    gap: 18px;
    padding: 12px 8px;
  }
  .skeletons i {
    height: 9px;
    border-radius: 5px;
    background: var(--pick);
    animation: breathe 1.8s ease-in-out infinite;
  }
  @keyframes breathe {
    50% {
      opacity: 0.4;
    }
  }
  .ends {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    padding: 8px 16px;
    border-top: 1px solid var(--line);
    color: var(--ink2);
    font-size: 12px;
  }
  .foot {
    display: flex;
    align-items: center;
    gap: 2px;
    height: 40px;
    padding: 0 16px 0 8px;
    border-top: 1px solid var(--line);
    color: var(--ink3);
    font-size: 12px;
  }
  .foot :is(button, select) {
    height: 26px;
    padding: 0 8px;
    border: 0;
    border-radius: 5px;
    background: none;
    color: var(--ink2);
    cursor: pointer;
  }
  .foot button {
    display: flex;
    align-items: center;
    gap: 7px;
  }
  .foot svg {
    flex: none;
    fill: none;
    stroke: currentColor;
    stroke-width: 1.3;
    stroke-linecap: round;
    stroke-linejoin: round;
  }
  .pick {
    position: relative;
    display: flex;
    flex: none;
    color: var(--ink2);
  }
  .pick svg {
    position: absolute;
    right: 8px;
    top: 8px;
    pointer-events: none;
  }
  .foot select {
    padding-right: 23px;
    appearance: none;
  }
  .foot option {
    background: var(--raised);
    color: var(--ink);
  }
  .foot :is(button, select):hover {
    background: var(--hover);
    color: var(--ink);
  }
  .plan {
    display: flex;
    align-items: center;
    gap: 10px;
    margin-left: auto;
    white-space: nowrap;
  }
  .meter {
    width: 48px;
    height: 4px;
    border-radius: 2px;
    background: var(--pick);
    overflow: hidden;
  }
  .meter b {
    display: block;
    height: 100%;
    background: var(--ink3);
  }
</style>
