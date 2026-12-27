<script lang="ts">
  import { app } from './app.svelte';
  import { draftKey } from './drafts.svelte';
  import type { Place } from './place';
  import type { Box } from './words';

  let {
    place,
    box,
    question = null,
    onsend,
  }: {
    place: Place;
    box: Box;
    /** What the text answers, when a session asked something. */
    question?: string | null;
    /** Resolves to whether it was taken. `goesOn` lets the work go on. */
    onsend: (text: string | null, goesOn: boolean) => Promise<boolean>;
  } = $props();

  const key = $derived(draftKey(place, question));
  const text = $derived(app.drafts.get(key));
  const hasText = $derived(text.trim() !== '');
  const amber = $derived(box.amber === 'yes' || (box.amber === 'late' && hasText));
  let area = $state<HTMLTextAreaElement>();

  async function send(goesOn: boolean) {
    const words = text.trim();
    if (words === '' && (!goesOn || box.needsText)) {
      area?.focus();
      return;
    }
    // The new state may bring the next question before the answer to this one is through.
    const from = key;
    if (await onsend(words === '' ? null : words, goesOn)) app.drafts.set(from, '');
  }

  function pressed(event: KeyboardEvent) {
    if (event.key !== 'Enter' || !(event.ctrlKey || event.metaKey) || event.isComposing) return;
    event.preventDefault();
    // A key that is held down sends once, not to the next one as well.
    if (event.repeat) return;
    if (!event.shiftKey) send(box.goesOn);
    else if (box.asks || !box.goesOn) send(false);
  }
</script>

<div class="box" class:line={!box.waits}>
  <textarea
    id="box"
    bind:this={area}
    bind:value={() => text, (value) => app.drafts.set(key, value)}
    onkeydown={pressed}
    readonly={app.pending !== null}
    placeholder={box.placeholder}
    aria-label={box.placeholder}
    aria-keyshortcuts={box.asks ? 'Control+Enter Control+Shift+Enter' : 'Control+Enter'}
    data-waits={box.waits ? '' : undefined}
    rows={box.waits ? 2 : 1}
  ></textarea>
  <div class="buttons">
    {#if box.asks}
      <button class="b q" onclick={() => send(false)} disabled={app.pending !== null} title="It answers here and the work stays where it is (Ctrl+Shift+Enter)">Just ask</button>
    {/if}
    <button class="b" class:y={amber} class:p={box.amber === 'no'} onclick={() => send(box.goesOn)} disabled={app.pending !== null}>
      {box.send}{#if box.amber !== 'late' || hasText}<kbd>Ctrl Enter</kbd>{/if}
    </button>
  </div>
</div>

<style>
  .box {
    max-width: var(--col);
    margin-left: var(--side);
    padding: 10px 12px;
    border: 1px solid var(--line);
    border-radius: 10px;
    background: var(--raised);
  }
  .box:focus-within {
    border-color: var(--ink3);
  }
  /* The frame shows the focus of the field inside it. */
  .box:has(textarea:focus-visible) {
    border-color: var(--work);
    box-shadow: 0 0 0 1px var(--work);
  }
  textarea {
    display: block;
    field-sizing: content;
    width: 100%;
    min-height: 44px;
    max-height: min(220px, 30vh);
    padding: 0 2px;
    border: 0;
    outline: 0;
    background: none;
    resize: none;
    font: 14px/22px var(--ui);
    scrollbar-width: thin;
  }
  textarea::placeholder {
    color: var(--ink3);
    opacity: 1;
  }
  .buttons {
    justify-content: flex-end;
    margin-top: 4px;
  }
  /* Nothing waits for these words: one line, until they need more. */
  .line {
    display: flex;
    flex-wrap: wrap;
    align-items: flex-end;
    gap: 4px 12px;
    padding: 7px 8px 7px 12px;
  }
  .line textarea {
    flex: 1 1 240px;
    min-height: 30px;
    padding: 4px 2px;
  }
  .line .buttons {
    margin: 0 0 0 auto;
  }
</style>
