<script lang="ts">
  import { tick, untrack } from 'svelte';
  import { Feed } from './feed.svelte';
  import Markdown from './Markdown.svelte';
  import type { TranscriptEntry } from './types/TranscriptEntry';

  let { path, live, doing = 'Working…' }: { path: string; live: boolean; doing?: string } = $props();

  // Only a change of the value opens the transcript again, not every new state of the page.
  const source = $derived(path);
  const follow = $derived(live);
  let feed = $state.raw<Feed | null>(null);
  $effect(() => {
    // The owner watches this one: it follows closer than the cards do.
    const opened = new Feed(source, untrack(() => follow), 1_000);
    feed = opened;
    return () => opened.close();
  });
  $effect(() => feed?.follow(follow));

  /** Something was just written. */
  export function refresh() {
    feed?.refresh();
  }

  let tools = $state(true);
  const shown = $derived(
    talk(feed?.entries ?? []).filter((entry) => tools || !['tool', 'output', 'error'].includes(entry.kind)),
  );

  /** Without what a conversation says twice: the last words of a turn, and where each one begins and ends. */
  function talk(entries: TranscriptEntry[]): TranscriptEntry[] {
    const talked = entries.some((entry) => entry.kind === 'owner');
    return entries.filter((entry, index) => {
      if (entry.kind === 'say') {
        const end = entries.slice(index + 1, index + 3).find((next) => next.kind === 'result');
        return end?.text !== entry.text;
      }
      if (entry.kind !== 'session' || !talked) return true;
      return !entry.text.startsWith('session finished') && (index === 0 || !entry.text.startsWith('session started'));
    });
  }

  let box = $state<HTMLElement>();
  /** Whether the newest line is in view; then the view follows. */
  let following = $state(true);

  function scrolled() {
    if (!box) return;
    following = box.scrollHeight - box.scrollTop - box.clientHeight < 40;
  }

  function toEnd() {
    if (box) box.scrollTop = box.scrollHeight;
  }

  $effect(() => {
    void shown;
    if (following) tick().then(toEnd);
  });
</script>

<div class="bar small">
  <label><input type="checkbox" bind:checked={tools} /> Tool calls</label>
  <a href={path} target="_blank" rel="noreferrer">Raw transcript</a>
</div>

<div class="frame">
  <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
  <div class="log" class:live bind:this={box} onscroll={scrolled} tabindex="0" role="log" aria-label="Session" aria-live="off">
    {#if feed?.truncated}<p class="session">Older entries are in the raw transcript</p>{/if}
    {#each shown as entry, index (index)}
      {#if entry.kind === 'say' || entry.kind === 'result'}
        <div class="{entry.kind} text" class:nested={entry.nested}><Markdown text={entry.text} /></div>
      {:else}
        <div class={entry.kind} class:nested={entry.nested}>{#if entry.kind === 'owner'}<span class="sr-only">You: </span>{/if}{entry.text}</div>
      {/if}
    {:else}
      <p class="muted">
        {feed?.error ?? (feed?.loaded ? (live ? 'The session has not said anything yet.' : 'Nothing to show.') : 'Loading…')}
      </p>
    {/each}
    {#if live && shown.length > 0}<p class="working muted">{doing}</p>{/if}
  </div>
  {#if !following && shown.length > 0}
    <button class="latest" onclick={toEnd}>{live ? 'Follow' : 'To the end'}</button>
  {/if}
</div>

<style>
  .bar {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 8px 16px;
    border-top: 1px solid var(--border);
  }
  .bar label {
    display: flex;
    align-items: center;
    gap: 6px;
    min-height: 32px;
  }
  .frame {
    position: relative;
  }
  .log {
    min-height: 120px;
    max-height: min(62vh, 720px);
    overflow: auto;
    overscroll-behavior: contain;
    padding: 12px 16px;
    border-top: 1px solid var(--border);
    background: var(--inset);
    font-size: 0.875rem;
  }
  /* A session that grows does not push the page down. */
  .log.live {
    height: min(62vh, 720px);
  }
  .log > * {
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }
  .log > .text {
    white-space: normal;
  }
  .owner {
    width: fit-content;
    max-width: min(85%, 78ch);
    margin: 14px 0 14px auto;
    padding: 8px 12px;
    border-radius: 12px 12px 3px 12px;
    background: var(--accent-soft);
  }
  .say {
    margin: 10px 0;
    max-width: 78ch;
  }
  .tool,
  .output,
  .error,
  .plain {
    font-family: var(--mono);
    font-size: 0.8125rem;
  }
  .tool {
    margin-top: 6px;
    color: var(--accent);
  }
  .output {
    padding-left: 14px;
    color: var(--muted);
  }
  .error {
    padding-left: 14px;
    color: var(--bad);
  }
  .nested {
    margin-left: 14px;
    padding-left: 10px;
    border-left: 2px solid var(--border);
  }
  .session {
    margin: 10px 0;
    font-size: 0.8125rem;
    color: var(--muted);
    text-align: center;
  }
  .result {
    margin: 12px 0 4px;
    padding: 10px 12px;
    border-radius: 8px;
    border: 1px solid var(--border);
    background: var(--card);
  }
  .working {
    margin-top: 10px;
  }
  .latest {
    position: absolute;
    right: 20px;
    bottom: 14px;
    box-shadow: 0 2px 10px rgb(0 0 0 / 0.2);
  }
</style>
