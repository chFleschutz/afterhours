<script lang="ts">
  import { app } from './app.svelte';
  import { every, plural, sentence, when } from './format';
  import Head from './Head.svelte';
  import IssueList from './IssueList.svelte';
  import Menu, { type Entry } from './Menu.svelte';
  import Pane from './Pane.svelte';
  import Problems from './Problems.svelte';
  import Settings from './Settings.svelte';
  import type { AppState } from './types/AppState';
  import type { Milestone } from './types/Milestone';
  import type { Project } from './types/Project';
  import { isOn, milestoneRuns, problemsOf, rests } from './words';
  import Words from './Words.svelte';

  let { project, state: all }: { project: Project; state: AppState } = $props();

  let settings = $state(false);
  const problems = $derived(problemsOf(project, all.claude.problem));
  /** The first Run is the button to press as long as nothing is on. */
  const first = $derived(project.activity === 'off' ? project.milestones.find((milestone) => milestone.actions.includes('run')) : null);
  const running = $derived(all.working.filter((work) => work.project === project.id).length);
  const canRun = $derived(project.milestones.some((milestone) => milestone.actions.includes('run')));

  async function run(milestone: Milestone, anyway: boolean) {
    const { title } = milestone;
    const confirm = { label: 'Run anyway', does: () => run(milestone, true) };
    if (await app.act(project.id, { act: 'run', milestone: title, anyway }, { say: milestoneRuns(milestone, project), confirm })) {
      app.go({ project: project.id, kind: 'milestone', id: title });
    }
  }

  const more = $derived.by(() => {
    const entries: Entry[] = [{ label: 'Read GitHub again', does: () => app.act(project.id, { act: 'refresh' }) }];
    if (running > 0) {
      entries.push({
        label: 'Stop its sessions now',
        does: () => app.act(project.id, { act: 'stop_now' }, { say: 'Stopped. They go on where they were when you resume.' }),
      });
    }
    return entries;
  });

  function where(milestone: Milestone): string {
    const { landed, total } = milestone;
    const inside = `${landed} of ${total} done`;
    switch (milestone.phase) {
      case 'working':
        return `${project.activity === 'paused' ? 'Paused' : 'Working'}, ${inside}`;
      case 'pausing':
        return `Pausing, ${inside}`;
      case 'finishing':
        return 'Last tests';
      case 'ready':
        return 'Waits for your merge';
      case 'merged':
        return 'Merged';
      default: {
        // The line below says why nothing of it can run.
        if (milestone.refused) return plural(total, 'issue');
        const left = total - landed;
        const able = milestone.can_run >= left ? (left === 1 ? '1 can run' : `${every(left)} can run`) : `${milestone.can_run} of ${left} can run`;
        return landed > 0 ? `${inside}, ${able.charAt(0).toLowerCase()}${able.slice(1)}` : able;
      }
    }
  }
</script>

<Pane shows={project.id}>
  {#snippet head()}
    <Head crumbs={[{ text: project.path }]} title={project.name}>
      {#snippet buttons()}
        {#if project.repo}<a class="b q" data-github href="https://github.com/{project.repo}" title="On GitHub (G)">GitHub</a>{/if}
        <button class="b q" aria-expanded={settings} onclick={() => (settings = !settings)}>Settings</button>
        <Menu entries={more} />
        {#if project.activity === 'working'}
          <button
            class="b"
            disabled={app.pending !== null}
            onclick={() => app.act(project.id, { act: 'pause_project' }, { say: 'What runs finishes, nothing new starts.' })}>Pause</button
          >
        {:else if project.activity !== 'off'}
          <button
            class="b"
            class:y={project.paused_because !== null}
            class:p={project.paused_because === null}
            disabled={app.pending !== null}
            onclick={() => app.act(project.id, { act: 'resume_project' }, { say: `${project.name} works again.`, settles: true })}>Resume</button
          >
        {/if}
      {/snippet}
      <p class="say">
        {#if project.paused_because}
          <b>Paused.</b> <Words parts={sentence(project.paused_because)} project={project.id} />
        {:else if project.activity === 'paused'}
          <b>Paused.</b> Nothing starts until you resume it.
        {:else if project.activity === 'pausing'}
          <b>Pausing.</b> What runs finishes first, nothing new starts.
        {:else if project.activity === 'working'}
          <b>{running === 0 ? 'Nothing runs right now.' : `${running} working.`}</b>
          {#if canRun}You can run another milestone beside it.{/if}
        {:else if canRun}
          Run a milestone. Claude works through its issues and you get one pull request to merge.
        {:else if project.milestones.some((milestone) => milestone.phase === 'off')}
          No milestone can run yet. Open one to see what it waits for.
        {:else if project.milestones.length > 0}
          <!-- The list says what its milestones wait for. -->
        {:else if project.loose.length > 0}
          No milestones here. Run an issue by itself and it gets its own pull request.
        {:else if project.read_at !== null}
          No open issues. Write some on GitHub, best in a milestone, and they show up here.
        {:else if problems.length === 0}
          Reading its milestones and issues from GitHub…
        {/if}
      </p>
    </Head>
  {/snippet}

  <Problems project={project.id} {problems} />
  {#if settings}<Settings {project} state={all} onclose={() => (settings = false)} />{/if}
  {#if project.read_at === null && problems.length === 0}
    <div class="skeletons" aria-hidden="true">
      {#each [46, 38, 52] as width (width)}<div><i style:width="{width}%"></i></div>{/each}
    </div>
  {:else if project.milestones.length > 0}
    <div>
      {#each project.milestones as milestone (milestone.title)}
        <div class="pick">
          <button class="go" onclick={() => app.go({ project: project.id, kind: 'milestone', id: milestone.title })}>
            {#if milestone.code}<span class="n">{milestone.code}</span>{/if}{milestone.name}
          </button>
          <span>
            {where(milestone)}{#if milestone.phase === 'off' && milestone.need_decision > 0}, {milestone.need_decision}
              {milestone.need_decision === 1 ? 'needs' : 'need'} a decision{/if}{#if milestone.phase === 'off' && milestone.yours > 0}, {milestone.yours}
              {milestone.yours === 1 ? 'is' : 'are'} assigned to you{/if}
          </span>
          <!-- One that is on goes on with the project's Resume above. -->
          {#if milestone.actions.includes('run') && !(isOn(milestone) && rests(project.activity))}
            <button
              class="b"
              class:p={milestone === first && !app.isAsked}
              disabled={app.pending !== null}
              aria-label="Run {milestone.title}"
              onclick={() => run(milestone, false)}>Run</button
            >
          {:else}
            <button class="b" onclick={() => app.go({ project: project.id, kind: 'milestone', id: milestone.title })}>Show</button>
          {/if}
          {#if milestone.refused}<p>It cannot run: <Words parts={sentence(milestone.refused)} project={project.id} /></p>{/if}
        </div>
      {/each}
      {#if project.loose.length > 0}
        <div class="pick">
          <button class="go" onclick={() => app.go({ project: project.id, kind: 'loose' })}>Without a milestone</button>
          <span>{project.loose.length === 1 ? '1 issue' : `${project.loose.length} issues`}, each its own pull request</span>
          <button class="b" onclick={() => app.go({ project: project.id, kind: 'loose' })}>Show</button>
        </div>
      {/if}
    </div>
  {:else if project.loose.length > 0}
    <div><IssueList {project} issues={project.loose} /></div>
  {/if}
  {#if problems.length > 0 && project.read_at !== null}
    <p class="read">Last read from GitHub {when(project.read_at, app.now)}.</p>
  {/if}
</Pane>

<style>
  .say {
    margin-top: 6px;
    color: var(--ink2);
  }
  .say:empty {
    display: none;
  }
  b {
    color: var(--ink);
    font-weight: 600;
  }
  .pick {
    display: grid;
    grid-template-columns: minmax(0, 1fr) auto auto;
    gap: 4px 18px;
    align-items: center;
    padding: 11px 0;
  }
  /* The head's own line stands above the first. */
  .pick:first-child {
    margin-top: -11px;
  }
  .pick + .pick {
    border-top: 1px solid var(--line);
  }
  .pick > .go {
    justify-self: start;
    font-weight: 600;
  }
  .pick > span {
    color: var(--ink3);
    font-size: 13px;
  }
  .pick > .b {
    min-width: 64px;
  }
  .pick p {
    grid-column: 1/-1;
    font-size: 13px;
    line-height: 20px;
  }
  .read {
    color: var(--ink3);
    font-size: 12px;
  }
  .skeletons div {
    display: flex;
    align-items: center;
    height: 53px;
  }
  .skeletons {
    margin-top: -11px;
  }
  .skeletons div + div {
    border-top: 1px solid var(--line);
  }
  .skeletons i {
    height: 10px;
    border-radius: 5px;
    background: var(--pick);
    animation: breathe 1.8s ease-in-out infinite;
  }
  @keyframes breathe {
    50% {
      opacity: 0.4;
    }
  }
  @media (max-width: 560px) {
    .pick {
      grid-template-columns: minmax(0, 1fr) auto;
    }
    .pick > span {
      grid-row: 2;
      grid-column: 1/-1;
    }
  }
</style>
