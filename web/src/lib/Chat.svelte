<script lang="ts">
  import { tick, untrack } from 'svelte';
  import { stepName } from './format';
  import { draftKey, drafts } from './drafts.svelte';
  import type { Ask } from './issues';
  import { live } from './live.svelte';
  import type { IssueRef } from './types/IssueRef';
  import type { RunningIssue } from './types/RunningIssue';

  let {
    number,
    issue = null,
    running,
    ask,
    question = null,
    onsent,
  }: {
    number: number;
    /** Unknown for one in no milestone of the list. Its session answers all the same. */
    issue?: IssueRef | null;
    running: RunningIssue | null;
    /** What the issue waits for the owner with, if it does. */
    ask: Ask | null;
    question?: string | null;
    onsent?: () => void;
  } = $props();

  const id = $props.id();
  const talk = $derived(live.talkOf(number));
  // The dashboard's box for the same question has the same draft.
  const key = $derived(draftKey(number, ask ?? 'talk', question));
  const draft = $derived(drafts.get(key));
  const empty = $derived(draft.trim() === '');
  const sending = $derived(live.isSending(number));
  const error = $derived(live.replyErrors[number]);
  $effect(() => live.openBox(number));

  // The issue may stop, ask or go on while the owner writes: the text stays in the box.
  let shownKey = untrack(() => key);
  $effect.pre(() => {
    const [before, now] = [shownKey, key];
    if (before === now) return;
    shownKey = now;
    untrack(() => {
      const text = drafts.get(before);
      if (text === '' || drafts.get(now) !== '') return;
      drafts.set(now, text);
      drafts.set(before, '');
    });
  });

  /** Why nothing reaches the session now. */
  const deaf = $derived.by(() => {
    if (talk?.terminal) return 'This session is open in a terminal on the PC. Talk to it there; close the window to go on here.';
    if (!running) return null;
    if (running.waiting_for_limit_until !== null) return 'The session waits for the usage limit. You can write to it after that.';
    if (running.step === 'ci' && !running.transcript) {
      return 'No session works right now: afterhours waits for the checks on the PR. Stop the issue to talk to its session.';
    }
    if (!running.transcript || running.transcript.endsWith('/setup.log')) return `The ${stepName[running.step].toLowerCase()} session is just starting.`;
    return null;
  });

  const goOn = $derived(ask === 'review' ? 'Review again' : ask === 'failed' ? 'Try again' : 'Continue');
  const whyNot = $derived(running || talk ? null : issue && live.whyNot(issue));

  let box = $state<HTMLTextAreaElement>();
  let stop = $state<HTMLButtonElement>();

  /** For those who do not see the answer appear. */
  let said = $state('');
  let answering = false;
  $effect.pre(() => {
    const now = talk !== null && !talk.terminal;
    if (now === answering) return;
    answering = now;
    said = now ? 'The session is answering.' : 'The session has answered.';
    // Its button goes away.
    if (!now && untrack(() => stop) === document.activeElement) tick().then(() => box?.focus({ preventScroll: true }));
  });

  async function send(on: boolean) {
    if (sending || deaf !== null) return;
    const [from, text] = [key, draft];
    if (!(await (on ? live.reply(number, text) : live.talk(number, text)))) return;
    // The new state may be here already and have taken the text along.
    for (const sent of new Set([from, key])) if (drafts.get(sent) === text) drafts.set(sent, '');
    box?.focus({ preventScroll: true });
    onsent?.();
  }

  function pressed(event: KeyboardEvent) {
    if (event.key !== 'Enter' || !(event.ctrlKey || event.metaKey) || event.isComposing) return;
    event.preventDefault();
    if (!empty) send(false);
  }
</script>

<div class="chat">
  <p class="sr-only" role="status">{said}</p>
  {#if deaf}
    <p class="small muted" role="status">{deaf}</p>
  {:else}
    <label class="sr-only" for="{id}-box">Message to the session</label>
    <textarea
      id="{id}-box"
      bind:this={box}
      bind:value={() => draft, (text) => drafts.set(key, text)}
      onkeydown={pressed}
      readonly={sending}
      placeholder={ask === 'question' ? 'Ask something back, or answer' : 'Write to the session'}
      aria-describedby="{id}-hint"
      aria-keyshortcuts="Control+Enter"
    ></textarea>
    {#if error}<p class="problem small" role="alert">{error}</p>{/if}
    <div class="row">
      <p class="hint small muted" id="{id}-hint">
        {#if running}
          The session reads this at its next step, then works on.
        {:else if talk}
          It is answering you. Another message joins in.
        {:else if ask}
          <strong>Send</strong>: it answers you and waits.
          {#if issue && whyNot === null}<strong>{goOn}</strong>: it goes on with its task.{/if}
        {:else}
          It answers you here and does nothing else on its own.
        {/if}
        <span class="keys">Ctrl+Enter sends.</span>
      </p>
      <div class="actions">
        {#if talk}
          <button class="danger" bind:this={stop} onclick={() => live.stopTalk(number)} disabled={live.busy['/api/stop']}>Stop the answer</button>
        {:else if issue && ask && !running && whyNot === null}
          <button onclick={() => send(true)} disabled={sending}>{empty ? goOn : `Send and ${goOn.toLowerCase()}`}</button>
        {/if}
        <button class="primary" onclick={() => send(false)} disabled={sending || empty}>
          {sending ? 'Sending…' : 'Send'}
        </button>
      </div>
    </div>
    {#if ask && whyNot}<p class="small why">{whyNot}</p>{/if}
  {/if}
</div>

<style>
  .chat {
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    gap: 8px;
    padding: 12px 16px 14px;
    border-top: 1px solid var(--border);
  }
  textarea {
    min-height: 64px;
  }
  .row {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: 8px 16px;
  }
  .hint {
    flex: 1 1 260px;
  }
  .hint strong {
    font-weight: 600;
  }
  .actions {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
    margin-left: auto;
  }
  .keys {
    white-space: nowrap;
  }
  .why {
    color: var(--warn);
  }
  @media (pointer: coarse) {
    .keys {
      display: none;
    }
  }
</style>
