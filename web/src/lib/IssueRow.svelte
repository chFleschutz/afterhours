<script lang="ts">
  import { duration, stepName } from './format';
  import Icon from './Icon.svelte';
  import { askOf, statusName, type Row } from './issues';
  import { live } from './live.svelte';
  import Title from './Title.svelte';

  let { row }: { row: Row } = $props();

  const { issue, status, running } = $derived(row);
  /** What "back" means for the issue: a PR goes back to a session, other work goes on. */
  const back = $derived.by(() => {
    if (!live.dash || !live.canHandBack(issue.number)) return null;
    const ask = askOf(live.dash, issue.number);
    if (ask === 'review') return 'send';
    return ask === null && (status === 'skipped' || status === 'needs') ? 'hand' : null;
  });
  const note = $derived.by(() => {
    if (!running) return row.note;
    if (running.waiting_for_limit_until !== null) return 'Waits for the Claude usage limit';
    return `${stepName[running.step]} for ${duration(live.now - running.step_started_at)}`;
  });
</script>

<li class={status}>
  <span class="status small">
    {#if row.place !== null}
      <span class="place" aria-hidden="true">{row.place}</span>
    {:else if status !== 'next'}
      <Icon name={status} />
    {/if}
    {statusName[status]}{#if row.place !== null}<span class="sr-only">, number {row.place}</span>{/if}
  </span>
  <div class="what">
    <a class="title" href="#/issue/{issue.number}">
      <span class="number">#{issue.number}</span>
      <Title text={issue.title} />
    </a>
    {#if note || row.flags.length > 0 || (issue.auto_merge && status !== 'done')}
      <p class="small detail">
        {#if note}<span class="note">{note}</span>{/if}
        {#each row.flags as flag (flag)}<span class="tag flag">{flag}</span>{/each}
        {#if issue.auto_merge && status !== 'done'}
          <span class="tag" title="Merged by afterhours once review and CI pass">auto-merge</span>
        {/if}
      </p>
    {/if}
  </div>
  <div class="actions">
    {#if back === 'send'}
      <button class="compact" onclick={() => (live.sendingBack = issue)}>Send back</button>
    {:else if back === 'hand'}
      <button
        class="compact"
        onclick={() => live.reply(issue.number, '')}
        disabled={live.isSending(issue.number)}
      >
        Hand back
      </button>
    {/if}
    {#if issue.pr}
      <a
        class="button compact"
        class:soft={status === 'review'}
        href={issue.pr.url}
        target="_blank"
        rel="noreferrer"
        title="Pull request on GitHub"
      >
        PR #{issue.pr.number}<Icon name="away" />
      </a>
    {/if}
    <a class="button compact" href={issue.url} target="_blank" rel="noreferrer" title="Issue on GitHub">
      Issue{' '}<span class="sr-only">#{issue.number} on GitHub</span><Icon name="away" />
    </a>
  </div>
</li>

<style>
  li {
    display: grid;
    grid-template-columns: 116px minmax(0, 1fr) auto;
    align-items: start;
    gap: 4px 12px;
    padding: 8px 16px;
  }
  li + :global(li) {
    border-top: 1px solid var(--border);
  }
  .status {
    display: flex;
    align-items: center;
    gap: 7px;
    min-height: 30px;
    font-weight: 600;
    color: var(--muted);
    white-space: nowrap;
  }
  .needs .status,
  .review .status {
    color: var(--warn);
  }
  .running .status {
    color: var(--accent);
  }
  .done .status {
    font-weight: 500;
  }
  .done .status :global(svg) {
    color: var(--good);
  }
  .next .status {
    color: var(--text);
  }
  .place {
    display: grid;
    place-items: center;
    min-width: 17px;
    height: 17px;
    margin-left: -0.5px;
    border-radius: 99px;
    background: var(--muted);
    color: var(--card);
    font-size: 0.6875rem;
    font-weight: 700;
    font-variant-numeric: tabular-nums;
  }
  .what {
    min-width: 0;
    padding-top: 4px;
    font-size: 0.9375rem;
  }
  .title {
    display: block;
    color: var(--text);
    text-decoration: none;
    overflow-wrap: anywhere;
  }
  .title:hover {
    text-decoration: underline;
  }
  .done .title {
    color: var(--muted);
  }
  .number {
    color: var(--muted);
    font-variant-numeric: tabular-nums;
  }
  .detail {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 2px 8px;
    margin-top: 1px;
    color: var(--muted);
  }
  .note {
    overflow-wrap: anywhere;
  }
  .tag {
    font-size: 0.75rem;
    padding: 1px 7px;
    border-radius: 99px;
    background: var(--good-soft);
    color: var(--good);
  }
  .tag.flag {
    background: var(--warn-soft);
    color: var(--warn);
  }
  .actions {
    display: flex;
    flex-wrap: wrap;
    justify-content: flex-end;
    gap: 6px;
  }
  .soft {
    border-color: transparent;
    background: var(--accent-soft);
    color: var(--accent);
  }
  /* What is done does not compete with what is open. */
  .done .button:not(:hover, :focus-visible) {
    border-color: transparent;
    background: none;
    color: var(--muted);
    font-weight: 450;
  }
  /* In a narrow card the title gets the whole width. */
  @container (max-width: 520px) {
    li {
      grid-template-columns: auto minmax(0, 1fr);
      padding: 8px 12px 10px;
    }
    .what {
      grid-row: 2;
      grid-column: 1 / -1;
      padding-top: 0;
    }
    li {
      column-gap: 6px;
    }
    .status {
      gap: 5px;
    }
    .actions {
      gap: 4px;
    }
    .compact {
      gap: 4px;
      padding: 0 5px;
    }
  }
  @media (pointer: coarse) {
    .status {
      min-height: 34px;
    }
  }
</style>
