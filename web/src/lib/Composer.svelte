<script lang="ts">
  import { tick, untrack, type Snippet } from 'svelte';
  import { draftKey, drafts } from './drafts.svelte';
  import { openPr, type Ask } from './issues';
  import { live } from './live.svelte';
  import type { IssueRef } from './types/IssueRef';

  let {
    issue,
    ask,
    question = null,
    folds = false,
    inDialog = false,
    onsent,
    children,
  }: {
    issue: IssueRef;
    ask: Ask;
    /** What the text answers, when the question is known. */
    question?: string | null;
    /** The box shows once the owner wants to write. */
    folds?: boolean;
    /** The buttons stand as in every dialog: at the right, the main one last. */
    inDialog?: boolean;
    onsent?: (issue: number) => void;
    /** More buttons for the row under the box. */
    children?: Snippet;
  } = $props();

  const words: Record<Ask, { label: string; send: string }> = {
    question: { label: 'Your answer', send: 'Answer and continue' },
    stopped: { label: 'Message to the session (optional)', send: 'Continue' },
    failed: { label: 'Message to the session (optional)', send: 'Try again' },
    review: { label: 'What should change? (optional)', send: 'Send back' },
  };

  const id = $props.id();
  const number = $derived(issue.number);
  const key = $derived(draftKey(number, ask, question));
  const draft = $derived(drafts.get(key));
  const whyNot = $derived(live.whyNot(issue));
  /** Text from before a reload opens the box, and emptying it does not close it. */
  let wanted = $state(untrack(() => draft !== ''));
  /** No box for a text that cannot go out, unless there is one already. */
  const open = $derived(whyNot === null ? !folds || wanted : draft !== '');

  /** An answer needs words; everything else goes on without them, too. */
  const empty = $derived(ask === 'question' && draft.trim() === '');
  // The page may show a second box for the issue, or this one again, before the answer is here.
  const sending = $derived(live.isSending(number));
  const error = $derived(live.replyErrors[number]);
  $effect(() => live.openBox(number));
  let box = $state<HTMLTextAreaElement>();

  const posted = $derived.by(() => {
    const pr = live.dash && openPr(live.dash, number);
    if (pr) return `on PR #${pr.number}`;
    return ask === 'question' ? 'on the issue' : 'on GitHub';
  });

  async function send(text: string) {
    if (sending || whyNot !== null) return;
    // The new state may take this box away before the daemon's answer is here.
    const [to, from, sent] = [number, key, onsent];
    if (!(await live.reply(to, text))) return;
    drafts.set(from, '');
    wanted = false;
    sent?.(to);
  }

  function pressed(event: KeyboardEvent) {
    if (event.key !== 'Enter' || !(event.ctrlKey || event.metaKey) || event.isComposing) return;
    event.preventDefault();
    if (!empty) send(draft);
  }

  async function write() {
    wanted = true;
    await tick();
    box?.focus();
  }
</script>

<div class="composer">
  {#if open}
    <label class="small" for="{id}-box">{words[ask].label}</label>
    <textarea
      id="{id}-box"
      bind:this={box}
      bind:value={() => draft, (text) => drafts.set(key, text)}
      onkeydown={pressed}
      readonly={sending}
      aria-describedby="{id}-hint"
      aria-keyshortcuts="Control+Enter"
    ></textarea>
    <p class="hint small muted" id="{id}-hint">
      {#if ask === 'question'}
        Also posted as your comment {posted}.
        {#if draft === ''}
          Answered there already?
          <button class="link" onclick={() => send('')} disabled={sending}>Continue without text</button>
        {/if}
      {:else if ask === 'review'}
        The session reads your comments on the PR, too. What you write here is also posted there.
      {:else}
        What you write is also posted as your comment {posted}.
      {/if}
      <span class="keys">Ctrl+Enter sends.</span>
    </p>
  {/if}
  {#if error}<p class="problem small" role="alert">{error}</p>{/if}
  {#if whyNot}<p class="small why">{whyNot}</p>{/if}
  <div class="actions" class:end={inDialog}>
    {#if inDialog}{@render children?.()}{/if}
    {#if whyNot === null}
      <button class="primary" onclick={() => send(draft)} disabled={sending || empty}>
        {sending ? 'Sending…' : words[ask].send}
      </button>
      {#if !open}<button onclick={write}>Write to the session</button>{/if}
    {/if}
    {#if !inDialog}{@render children?.()}{/if}
  </div>
</div>

<style>
  .composer {
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    gap: 6px;
  }
  label {
    font-weight: 600;
  }
  .keys {
    white-space: nowrap;
  }
  @media (pointer: coarse) {
    .keys {
      display: none;
    }
  }
  .why {
    color: var(--warn);
  }
  .actions {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
    margin-top: 4px;
  }
  .actions.end {
    justify-content: flex-end;
    margin-top: 12px;
  }
  .actions:empty {
    display: none;
  }
</style>
