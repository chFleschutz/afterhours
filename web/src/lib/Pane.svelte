<script lang="ts">
  import type { Snippet } from 'svelte';

  /**
   * The detail pane: a head that stays, a body that scrolls and what is docked below. With
   * `follow` it keeps the end in view, as long as the owner does not scroll away from it.
   */
  let {
    head,
    children,
    dock,
    follow = false,
    latest = 'To the end',
    shows = '',
  }: {
    head: Snippet;
    children: Snippet;
    dock?: Snippet;
    follow?: boolean;
    /** The button that goes back to the end. */
    latest?: string;
    /** Names what the body shows. When it changes, the pane begins anew. */
    shows?: string;
  } = $props();

  let scroller = $state<HTMLElement>();
  let content = $state<HTMLElement>();
  /** The end is in view; what is written next scrolls it there again. */
  let atEnd = $state(true);
  /** From the owner's first own move on, only the end is kept. */
  let touched = false;

  function settle() {
    if (!scroller || !follow) return;
    const end = scroller.scrollHeight - scroller.clientHeight;
    if (touched) {
      if (atEnd) scroller.scrollTop = end;
      return;
    }
    // A long question is read from its first line, everything else from the end.
    const start = scroller.querySelector('[data-start]');
    const top = start ? start.getBoundingClientRect().top - bottomOfHead() - 16 + scroller.scrollTop : end;
    scroller.scrollTop = Math.max(0, Math.min(end, top));
    look();
  }

  /** The line the body begins at: below a head that stays, else the top of the pane. */
  function bottomOfHead(): number {
    const head = scroller?.firstElementChild;
    if (head && getComputedStyle(head).position === 'sticky') return head.getBoundingClientRect().bottom;
    return scroller?.getBoundingClientRect().top ?? 0;
  }

  function look() {
    if (scroller) atEnd = scroller.scrollHeight - scroller.scrollTop - scroller.clientHeight < 40;
  }

  function touch(event: Event) {
    touched = true;
    // What unfolds stays where it was clicked.
    if (event.target instanceof Element && event.target.closest('summary')) atEnd = false;
  }

  function toEnd() {
    touched = true;
    atEnd = true;
    scroller?.scrollTo({ top: scroller.scrollHeight });
  }

  $effect(() => {
    if (!scroller || !content) return;
    const watcher = new ResizeObserver(settle);
    watcher.observe(scroller);
    watcher.observe(content);
    return () => watcher.disconnect();
  });

  const shown = $derived(shows);
  $effect(() => {
    void shown;
    touched = false;
    if (follow) settle();
    else if (scroller) scroller.scrollTop = 0;
  });
</script>

<main>
  <!-- svelte-ignore a11y_no_noninteractive_tabindex, a11y_no_noninteractive_element_interactions -->
  <div
    class="scroll"
    bind:this={scroller}
    onscroll={() => touched && look()}
    onwheel={touch}
    onpointerdown={touch}
    onkeydown={touch}
    role="region"
    aria-label="Details"
    tabindex="0"
  >
    <header><div>{@render head()}</div></header>
    <div class="body"><div class="col" bind:this={content}>{@render children()}</div></div>
  </div>
  {#if (follow && !atEnd) || dock}
    <div class="below">
      {#if follow && !atEnd}<button class="b s latest" onclick={toEnd}>{latest}</button>{/if}
      {@render dock?.()}
    </div>
  {/if}
</main>

<style>
  main {
    container-type: inline-size;
    display: flex;
    flex-direction: column;
    min-height: 0;
    border: solid var(--line);
    border-width: 1px 0 0 1px;
    border-top-left-radius: 10px;
    background: var(--sheet);
    overflow: hidden;
  }
  .scroll {
    position: relative;
    flex: 1;
    display: flex;
    flex-direction: column;
    overflow-y: auto;
    overscroll-behavior: contain;
    scrollbar-width: thin;
    scrollbar-color: var(--cell) transparent;
  }
  .scroll:focus-visible {
    outline-offset: -2px;
  }
  header {
    position: sticky;
    top: 0;
    z-index: 2;
    flex: none;
    padding: 18px 28px 14px;
    border-bottom: 1px solid var(--line);
    background: var(--sheet);
  }
  header > div {
    max-width: var(--col);
    margin-left: var(--side);
  }
  .body {
    padding: 22px 28px 28px;
    font-size: 14px;
    line-height: 22px;
    overflow-wrap: anywhere;
  }
  .col {
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    gap: 20px;
    max-width: var(--col);
    margin-left: var(--side);
  }
  .below {
    position: relative;
    padding: 12px 28px 18px;
  }
  .below:not(:has(:global(.box))) {
    padding: 0;
  }
  /* What goes on under the box fades out there, beside the scroll bar. */
  .below::before {
    content: '';
    position: absolute;
    inset: auto 14px 100% 0;
    height: 20px;
    background: linear-gradient(transparent, var(--sheet));
    pointer-events: none;
  }
  .latest {
    position: absolute;
    left: 50%;
    bottom: calc(100% + 4px);
    translate: -50%;
    border-radius: 12px;
    box-shadow: 0 2px 10px #0004;
  }
  @media (max-width: 820px) {
    main {
      border-width: 0;
      border-radius: 0;
    }
    header {
      padding: 12px 16px;
    }
    .body {
      padding: 16px;
    }
    .below {
      padding: 10px 16px 14px;
    }
  }
  /* A short window, or a large zoom: the head scrolls away with the rest. */
  @media (max-height: 620px) {
    header {
      position: static;
    }
  }
</style>
