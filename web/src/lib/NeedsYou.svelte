<script lang="ts">
  import { live } from './live.svelte';
  import type { NeedsYouItem } from './types/NeedsYouItem';
  import type { NeedsYouKind } from './types/NeedsYouKind';

  let { items }: { items: NeedsYouItem[] } = $props();

  const heading: Record<NeedsYouKind, string> = {
    question: 'Asked a question',
    stopped: 'Stopped by you',
    failed: 'Failed',
    paused: 'Pipeline paused',
    comment: 'New comment',
    merge_refused: 'Merge refused',
    worktree_kept: 'Worktree kept',
  };

  function text(item: NeedsYouItem): string {
    switch (item.kind) {
      case 'question':
        return 'Answer it in a comment on the issue, then hand it back. The session goes on where it stopped.';
      case 'stopped':
        return 'Its work is still in the worktree. Continue picks it up where it was.';
      case 'paused':
        return 'Two issues in a row failed, so nothing new starts. Look at why, then resume.';
      case 'comment':
        return `There is a ${item.reason}. Only what you write counts for the sessions.`;
      case 'worktree_kept':
        return `${sentence(item.reason)} Save what you need from it.${
          live.isElsewhere(item.issue.number)
            ? ''
            : ' This goes away once the worktree is clean or gone.'
        }`;
      default:
        return sentence(item.reason);
    }
  }

  function sentence(text: string): string {
    const reason = text.charAt(0).toUpperCase() + text.slice(1);
    return /[.!?]$/.test(reason) ? reason : `${reason}.`;
  }

  /** The kinds the driver goes on with once the owner hands the issue back. */
  const goesOn: NeedsYouKind[] = ['question', 'stopped', 'failed'];

  const canStart = $derived(live.dash?.run_state === 'paused' || live.dash?.run_state === 'stopped');
</script>

<ul>
  {#each items as item, index (`${item.issue.number}:${item.kind}:${index}`)}
    {@const number = item.issue.number}
    {@const back = live.canHandBack(number)}
    {@const busy = live.busy[`/api/issues/${number}/hand-back`]}
    <li class="card">
      <p class="kind small">{heading[item.kind]}</p>
      <h3>
        <a href="#/issue/{number}"><span class="muted">#{number}</span> {item.issue.title}</a>
      </h3>
      <p class="reason small">
        {text(item)}
        {#if goesOn.includes(item.kind) && !back && live.isElsewhere(number)}
          It belongs to another milestone: start that one to go on with it.
        {/if}
      </p>
      <div class="actions">
        {#if item.kind === 'question'}
          <a class="button primary" href={item.issue.url} target="_blank" rel="noreferrer">Read and answer</a>
          {#if back}<button onclick={() => live.handBack(number)} disabled={busy}>Hand back</button>{/if}
        {:else if item.kind === 'stopped'}
          {#if back}
            <button class="primary" onclick={() => live.handBack(number)} disabled={busy}>Continue</button>
          {/if}
          <a class="button" href="#/issue/{number}">See what it did</a>
        {:else if item.kind === 'failed'}
          {#if back}
            <button class="primary" onclick={() => live.handBack(number)} disabled={busy}>Try again</button>
          {/if}
          <a class="button" href="#/issue/{number}">See what it did</a>
        {:else if item.kind === 'paused'}
          {#if canStart && live.dash?.milestone}
            {@const milestone = live.dash.milestone}
            <button class="primary" onclick={() => live.start(milestone)}>Resume</button>
          {/if}
        {:else if item.kind === 'comment'}
          <a class="button" href={item.issue.url} target="_blank" rel="noreferrer">Open the issue</a>
        {:else if item.kind === 'merge_refused' && item.issue.pr}
          <a class="button primary" href={item.issue.pr.url} target="_blank" rel="noreferrer">
            Open PR #{item.issue.pr.number}
          </a>
        {/if}
        {#if !['comment', 'question', 'worktree_kept'].includes(item.kind) || (item.kind === 'worktree_kept' && live.isElsewhere(number))}
          <button class="quiet" onclick={() => live.dismiss(number, item.kind)}>Dismiss</button>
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
    gap: 10px;
  }
  li {
    padding: 14px 16px;
    border-color: color-mix(in srgb, var(--warn) 45%, var(--border));
  }
  .kind {
    color: var(--warn);
    font-weight: 650;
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
  .actions {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
    margin-top: 12px;
  }
  .actions:empty {
    display: none;
  }
  @media (max-width: 480px) {
    /* All three buttons stay on one line. */
    .actions {
      gap: 6px;
    }
    .actions > * {
      padding: 0 11px;
    }
  }
</style>
