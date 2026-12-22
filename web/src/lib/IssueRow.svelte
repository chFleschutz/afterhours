<script lang="ts">
  import type { Snippet } from 'svelte';
  import type { IssueRef } from './types/IssueRef';

  let {
    issue,
    actions,
    showPr = !actions,
  }: { issue: IssueRef; actions?: Snippet; showPr?: boolean } = $props();
</script>

<li>
  <div class="what">
    <a class="title" href="#/issue/{issue.number}">
      <span class="number">#{issue.number}</span>
      {issue.title}
    </a>
    {#if issue.note || issue.auto_merge || (issue.pr && showPr)}
      <p class="small muted detail">
        {#if issue.note}<span>{issue.note}</span>{/if}
        {#if issue.pr && showPr}
          <a href={issue.pr.url} target="_blank" rel="noreferrer">PR #{issue.pr.number}</a>
        {/if}
        {#if issue.auto_merge}
          <span class="tag" title="Merged by afterhours once review and CI pass">auto-merge</span>
        {/if}
      </p>
    {/if}
  </div>
  {#if actions}<div class="actions">{@render actions()}</div>{/if}
</li>

<style>
  li {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 8px 12px;
    padding: 10px 16px;
  }
  li + :global(li) {
    border-top: 1px solid var(--border);
  }
  .what {
    flex: 1 1 260px;
    min-width: 0;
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
  .number {
    color: var(--muted);
    font-variant-numeric: tabular-nums;
  }
  .detail {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 2px 10px;
    margin-top: 2px;
  }
  .detail span:first-child {
    overflow-wrap: anywhere;
  }
  .tag {
    font-size: 0.75rem;
    padding: 1px 7px;
    border-radius: 99px;
    background: var(--good-soft);
    color: var(--good);
  }
  .actions {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
  }
</style>
