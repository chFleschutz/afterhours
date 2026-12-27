<script lang="ts">
  import { app } from './app.svelte';
  import type { IssueRow } from './types/IssueRow';
  import type { Project } from './types/Project';
  import Title from './Title.svelte';
  import { issueRuns, rowWord } from './words';

  /** Issues without a milestone, each with its own Run. */
  let { project, issues }: { project: Project; issues: IssueRow[] } = $props();

  /** From this many on, looking for one by eye takes too long. */
  const MANY = 10;
  let filter = $state('');
  const wanted = $derived(filter.toLowerCase().split(/\s+/).filter((word) => word !== ''));
  const shown = $derived(
    issues.filter((issue) => {
      const text = `#${issue.number} ${issue.title}`.toLowerCase();
      return wanted.every((word) => text.includes(word));
    }),
  );
</script>

{#if issues.length >= MANY}
  <input type="search" bind:value={filter} placeholder="Find one of {issues.length}" aria-label="Find an issue" />
{/if}
<ul>
  {#each shown as issue (issue.number)}
    {@const word = rowWord(issue)}
    <li>
      <button class="go" onclick={() => app.go({ project: project.id, kind: 'issue', id: issue.number })}>
        <span class="n">#{issue.number}</span><Title text={issue.title} />
      </button>
      {#if issue.status !== 'idle' || issue.reason}<span class="word {word.tone ?? ''}">{word.text}</span>{/if}
      {#if issue.actions.includes('run')}
        <button
          class="b s"
          disabled={app.pending !== null}
          aria-label="Run #{issue.number}"
          onclick={() =>
            app.act(project.id, { act: 'run_issue', issue: issue.number }, { say: issueRuns(issue, project) })}>Run</button
        >
      {:else if issue.actions.includes('take')}
        <button
          class="b s"
          disabled={app.pending !== null}
          onclick={() => app.act(project.id, { act: 'take', issue: issue.number }, { say: `Claude can take #${issue.number} now.` })}
          >Hand it to Claude</button
        >
      {/if}
    </li>
  {:else}
    <li class="dim">No issue has “{filter}” in its title.</li>
  {/each}
</ul>

<style>
  input {
    width: 100%;
    max-width: 320px;
    height: 30px;
    margin-bottom: 6px;
    padding: 0 10px;
    border: 1px solid var(--line);
    border-radius: 6px;
    background: var(--raised);
    font-size: 13px;
  }
  input::placeholder {
    color: var(--ink3);
    opacity: 1;
  }
  li {
    display: flex;
    align-items: center;
    gap: 16px;
    min-height: 38px;
    padding: 6px 0;
    font-size: 13px;
    line-height: 20px;
  }
  /* The head's own line stands above the first. */
  ul:first-child {
    margin-top: -11px;
  }
  li + li {
    border-top: 1px solid var(--line);
  }
  .go {
    flex: 1;
  }
  .word {
    max-width: 30ch;
    color: var(--ink3);
    font-size: 12px;
    text-align: right;
  }
  .word.you {
    color: var(--youtext);
  }
  .word.bad {
    color: var(--bad);
  }
</style>
