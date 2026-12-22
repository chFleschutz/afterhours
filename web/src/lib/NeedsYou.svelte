<script lang="ts">
  import { tick } from 'svelte';
  import Composer from './Composer.svelte';
  import { sentence } from './format';
  import Icon from './Icon.svelte';
  import { holdsUp, needsName } from './issues';
  import { live } from './live.svelte';
  import Question from './Question.svelte';
  import type { NeedsYouItem } from './types/NeedsYouItem';
  import Title from './Title.svelte';

  let { items }: { items: NeedsYouItem[] } = $props();

  // A card keeps its box and its focus when another card goes or comes. The driver lists new
  // comments behind the rest at every read, so what holds an issue up has a place of its own.
  const cards = $derived.by(() => {
    const times = new Map<string, number>();
    const holds = (item: NeedsYouItem) => holdsUp.includes(item.kind);
    return [...items.filter(holds), ...items.filter((item) => !holds(item))].map((item) => {
      const name = `${item.issue.number}:${item.kind}`;
      const time = (times.get(name) ?? 0) + 1;
      times.set(name, time);
      return { item, key: `${name}:${time}` };
    });
  });

  function text(item: NeedsYouItem): string {
    switch (item.kind) {
      case 'question':
        return item.question === null ? 'afterhours could not read its question. Read it in the session or on the issue.' : '';
      case 'stopped':
        return 'Its work is still in the worktree. Continue picks it up where it was.';
      case 'comment': {
        const who = item.reason.replace(/^comment from /, '').replace(/, ([^,]*)$/, ' and $1');
        return (
          `${who} commented on this issue. Sessions follow only your own comments, so repeat there what should ` +
          `count.${item.issue.auto_merge ? ' Its PR waits for you to merge it.' : ''} ` +
          'This goes away once the comment is deleted or the issue is closed.'
        );
      }
      case 'worktree_kept':
        return `${sentence(item.reason)} Save what you need from it.${
          canDismiss(item) ? '' : ' This goes away once the worktree is clean or gone.'
        }`;
      default:
        return sentence(item.reason);
    }
  }

  /** The milestone to add again before the driver can go on with the issue. */
  function missing(item: NeedsYouItem): string | null {
    const { milestone } = item.issue;
    const open = live.milestones?.some((other) => other.title === milestone);
    return open && !live.isQueued(milestone) && live.isElsewhere(item.issue) ? milestone : null;
  }

  /** GitHub or the driver takes the other items away on its own. */
  function canDismiss(item: NeedsYouItem): boolean {
    if (item.kind === 'comment') return false;
    if (item.kind === 'question') return live.isElsewhere(item.issue);
    // While it runs, the driver looks at the worktree again by itself.
    if (item.kind === 'worktree_kept') return live.dash?.run_state !== 'running' || live.isElsewhere(item.issue);
    return true;
  }

  /** What starts the pipeline again after it paused on its own. */
  const resume = $derived.by(() => {
    const { run_state, milestones } = live.dash ?? { run_state: 'idle', milestones: [] };
    if (milestones.length === 0) return null;
    if (run_state === 'pausing') return 'Keep running';
    return run_state === 'paused' || run_state === 'stopped' ? 'Resume' : null;
  });

  /** The issue's card goes away: the focus must not go with it. */
  async function settled(issue: number) {
    await tick();
    const at = document.activeElement;
    const lost = !at || at === document.body || at.closest<HTMLElement>('[data-issue]')?.dataset.issue === `${issue}`;
    if (!lost) return;
    const last = items.every((item) => item.issue.number === issue);
    const heading = last ? null : document.getElementById('needs-you');
    (heading ?? document.getElementById('pipeline'))?.focus({ preventScroll: true });
  }

  async function dismiss(item: NeedsYouItem) {
    const { number } = item.issue;
    if (await live.dismiss(number, item.kind)) settled(number);
  }
</script>

{#snippet onGithub(item: NeedsYouItem)}
  <a class="button" href={item.issue.url} target="_blank" rel="noreferrer">
    <span>Issue{' '}<span class:where={item.issue.pr !== null}>on GitHub</span></span>
    <Icon name="away" />
  </a>
  {#if item.issue.pr}
    <a
      class="button"
      class:primary={item.kind === 'merge_refused'}
      href={item.issue.pr.url}
      target="_blank"
      rel="noreferrer"
    >
      PR #{item.issue.pr.number}<Icon name="away" />
    </a>
  {/if}
{/snippet}

<ul>
  {#each cards as { item, key } (key)}
    {@const { number } = item.issue}
    {@const words = item.kind === 'paused' ? '' : text(item)}
    <li class="card" data-issue={number}>
      <div class="head small">
        <strong>{needsName[item.kind]}</strong>
        {#if item.kind !== 'paused' && item.issue.milestone && (live.dash?.milestones.length !== 1 || live.isElsewhere(item.issue))}
          <span class="muted">{item.issue.milestone}</span>
        {/if}
        {#if canDismiss(item)}
          <button class="quiet compact" onclick={() => dismiss(item)}>
            {item.kind === 'merge_refused' && !live.isElsewhere(item.issue) ? 'Try again' : 'Dismiss'}{' '}<span class="sr-only">{item.kind === 'paused' ? 'the pause' : `#${number}`}</span>
          </button>
        {/if}
      </div>
      {#if item.kind === 'paused'}
        <p class="small">
          Two issues in a row failed, the last one is <a href="#/issue/{number}">#{number}</a>. Look at why, then go on.
        </p>
      {:else}
        <h3>
          <a href="#/issue/{number}"><span class="muted">#{number}</span> <Title text={item.issue.title} /></a>
        </h3>
      {/if}
      {#if words}<p class="reason small">{words}</p>{/if}
      {#if item.kind === 'question' && item.question !== null}
        <div class="asked"><Question issue={number} text={item.question} /></div>
      {/if}
      <div class="rest">
        {#if item.kind === 'question' || item.kind === 'stopped' || item.kind === 'failed'}
          {@const milestone = missing(item)}
          <Composer
            issue={item.issue}
            ask={item.kind}
            question={item.question}
            folds={item.kind !== 'question'}
            onsent={settled}
          >
            {#if milestone}
              <button class="primary" onclick={() => live.add(milestone)} disabled={live.busy['/api/queue/add']}>
                Add {milestone}
              </button>
            {/if}
            <a class="button" href="#/issue/{number}">
              {item.kind === 'question' ? 'Talk to the session' : 'Open the session'}
            </a>
            {@render onGithub(item)}
          </Composer>
        {:else if item.kind === 'paused'}
          {#if resume}
            <button class="primary" onclick={() => live.start()} disabled={live.busy['/api/start']}>{resume}</button>
          {/if}
        {:else}
          <div class="actions">
            {#if item.kind === 'merge_refused' && item.issue.pr && live.canHandBack(number)}
              <button onclick={() => (live.sendingBack = item.issue)}>Send back</button>
            {/if}
            {@render onGithub(item)}
          </div>
        {/if}
      </div>
    </li>
  {/each}
</ul>

<style>
  ul {
    list-style: none;
    margin: 0;
    padding: 0;
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    gap: 10px;
  }
  li {
    padding: 14px 16px;
    border-color: color-mix(in srgb, var(--warn) 45%, var(--border));
  }
  .head {
    display: flex;
    align-items: center;
    gap: 10px;
    margin-bottom: 2px;
  }
  .head strong {
    flex: none;
    color: var(--warn);
    font-weight: 650;
  }
  .head button {
    flex: none;
    margin: -5px -10px -5px auto;
  }
  .head > span {
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  h3 {
    font-size: 1rem;
    font-weight: 600;
    overflow-wrap: anywhere;
  }
  h3 a {
    color: inherit;
    text-decoration: none;
  }
  h3 a:hover {
    text-decoration: underline;
  }
  .reason {
    margin-top: 4px;
    max-width: 68ch;
    color: var(--muted);
    overflow-wrap: anywhere;
  }
  .asked {
    margin-top: 10px;
  }
  .rest {
    margin-top: 12px;
  }
  .rest:empty {
    display: none;
  }
  /* The PR's button next to it needs the room. */
  .where {
    position: absolute;
    clip-path: inset(50%);
  }
  .actions {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
  }
  @media (max-width: 480px) {
    li {
      padding: 12px;
    }
    /* More buttons fit on a line. */
    li :global(.actions) {
      gap: 6px;
    }
    li :global(.actions > *) {
      padding: 0 11px;
      font-size: 0.875rem;
    }
  }
</style>
