<script lang="ts">
  import type { Snippet } from 'svelte';
  import { app } from './app.svelte';
  import Markdown from './Markdown.svelte';
  import { items, short, split, summary, type Item } from './transcript';
  import type { TranscriptEntry } from './types/TranscriptEntry';

  /** What the page keeps of a long session. */
  const MOST = 1_500;
  /** Failed calls that stand open below their fold. */
  const OPEN_FAILURES = 2;
  /** The last calls of a session that runs stand open, too; what it does now stands below them. */
  const OPEN_CALLS = 3;

  let {
    project,
    issue,
    file,
    checkout,
    question = null,
    live = false,
    children,
  }: {
    project: string;
    issue: number;
    /** `null` when no session ran. */
    file: string | null;
    /** The project's folder, left out of the paths a session names. */
    checkout: string;
    question?: string | null;
    live?: boolean;
    /** What stands below the last words. */
    children?: Snippet;
  } = $props();

  let entries = $state.raw<TranscriptEntry[]>([]);
  let truncated = $state(false);
  let loaded = $state(false);
  let error = $state<string | null>(null);

  // Only another transcript opens anew, not every new state of the page.
  const of = $derived(JSON.stringify([project, issue, file]));
  $effect(() => {
    const [id, number, name] = JSON.parse(of) as [string, number, string | null];
    entries = [];
    truncated = false;
    error = null;
    loaded = name === null;
    if (name === null) return;
    return app.core.follow(
      id,
      number,
      name,
      (page) => {
        const all = page.entries.length > 0 ? [...entries, ...page.entries] : entries;
        truncated ||= page.truncated || all.length > MOST;
        entries = all.slice(-MOST);
        loaded = true;
        error = null;
      },
      (text) => {
        error = text;
        loaded = true;
      },
    );
  });

  // Nothing is shown twice: before the transcript is there, only the question would be.
  const all = $derived(items(entries, loaded ? question : null));
  // A session that runs shows whole, and stays so when it ends while the owner reads.
  let whole = $state(false);
  $effect(() => {
    if (live) whole = true;
  });
  const parts = $derived(whole ? { earlier: [], rest: all } : split(all));
  const asked = $derived(parts.rest.findLastIndex((item) => item.kind === 'question'));
  /** The owner and the session have talked about the question since. */
  const talked = $derived(asked >= 0 && parts.rest.slice(asked).some((item) => item.kind === 'owner'));
  let unfolded = $state(false);

  /** What a running session did last, when it does more than one thing without a word. */
  function lately(item: Item & { kind: 'tools' }, isLast: boolean): string[] {
    if (!live || !isLast || item.failures.length > 0) return [];
    return item.entries
      .filter((entry) => entry.kind === 'tool')
      .slice(0, -1)
      .slice(-OPEN_CALLS)
      .map((entry) => entry.text);
  }
</script>

{#snippet calls(item: Item & { kind: 'tools' }, isLast: boolean)}
  <div class="calls">
    <details>
      <summary>
        {summary([item])}{#if item.failures.length > OPEN_FAILURES}<span class="bad">, {item.failures.length} errors</span>{/if}
      </summary>
      <div class="log">
        {#each item.entries as entry, index (index)}
          <p class={entry.kind} class:nested={entry.nested}>{short(entry.text, checkout)}</p>
        {/each}
      </div>
    </details>
    {#if item.failures.length > 0}
      <div class="log open">
        {#each item.failures.slice(-OPEN_FAILURES) as failure, index (index)}
          {#if failure.call}<p>{short(failure.call, checkout)}</p>{/if}
          <p class="error">{short(failure.text, checkout)}</p>
        {/each}
      </div>
    {/if}
    {#if lately(item, isLast).length > 0}
      <div class="log open">
        {#each lately(item, isLast) as call, index (index)}<p>{short(call, checkout)}</p>{/each}
      </div>
    {/if}
  </div>
{/snippet}

{#snippet show(list: Item[])}
  {#each list as item, index (index)}
    {#if item.kind === 'say'}
      <div class:nested={item.nested}><Markdown text={item.text} /></div>
    {:else if item.kind === 'owner'}
      <p class="owner"><span class="sr-only">You: </span>{item.text}</p>
    {:else if item.kind === 'note'}
      <p class="note">{item.text}</p>
    {:else if item.kind === 'tools'}
      {@render calls(item, index === list.length - 1)}
    {:else if item.kind === 'log'}
      <pre class="log">{item.text}</pre>
    {:else}
      <div class="wash" data-start={talked ? undefined : ''}><Markdown text={item.text} /></div>
    {/if}
  {/each}
{/snippet}

{#if parts.earlier.length > 0}
  <details class="earlier" bind:open={unfolded}>
    <summary>{summary(parts.earlier)} before this</summary>
    {#if unfolded}
      <div class="inside">
        {#if truncated}<p class="note">What came before is left out here.</p>{/if}
        {@render show(parts.earlier)}
      </div>
    {/if}
  </details>
{:else if truncated}
  <p class="note">What came before is left out here.</p>
{/if}
{@render show(parts.rest)}
{#if error}
  <p class="bad">{error}</p>
{:else if loaded && all.length === 0 && file !== null && !live}
  <p class="dim">This session left nothing to read.</p>
{/if}
{@render children?.()}

<style>
  details {
    color: var(--ink3);
    font-size: 13px;
  }
  summary {
    width: fit-content;
    border-radius: 4px;
    cursor: pointer;
  }
  summary:hover {
    color: var(--ink);
  }
  .inside {
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    gap: 16px;
    margin-top: 14px;
    padding-left: 14px;
    border-left: 2px solid var(--line);
    color: var(--ink);
    font-size: 14px;
  }
  .log {
    padding: 6px 0 0 14px;
    color: var(--ink2);
    font: 12px/19px var(--mono);
    overflow-wrap: anywhere;
  }
  /* On the lines alone: the gaps between them are no lines of their own. */
  .log p,
  pre.log {
    white-space: pre-wrap;
  }
  .log.open {
    padding-top: 2px;
  }
  .log .output {
    padding-left: 16px;
    color: var(--ink3);
  }
  .log .error {
    padding-left: 16px;
    color: var(--bad);
  }
  .nested {
    padding-left: 14px;
    border-left: 2px solid var(--line);
  }
  .owner {
    justify-self: end;
    max-width: 85%;
    padding: 8px 12px;
    border-radius: 10px 10px 3px 10px;
    background: var(--pick);
    overflow-wrap: anywhere;
    white-space: pre-wrap;
  }
  .note {
    color: var(--ink3);
    font-size: 12px;
  }
  .wash :global(ol > li::marker) {
    color: var(--youtext);
  }
</style>
