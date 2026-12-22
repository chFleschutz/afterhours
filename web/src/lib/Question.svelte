<script lang="ts" module>
  /** The questions the owner opened in full, so they stay open when the page comes back. */
  const opened = $state<Record<number, boolean>>({});
</script>

<script lang="ts">
  import { tick } from 'svelte';
  import Markdown from './Markdown.svelte';

  let { issue, text }: { issue: number; text: string } = $props();

  /** A question that is only a little taller shows in full. */
  const MOST = 320;

  const id = $props.id();
  let height = $state(0);
  const long = $derived(height > MOST);
  const folded = $derived(long && !opened[issue]);

  let box = $state<HTMLElement>();
  async function toggle() {
    opened[issue] = folded;
    await tick();
    // The end of a long question is far below the start of the short one.
    if (folded) box?.scrollIntoView({ block: 'nearest' });
  }
</script>

<div class="question" bind:this={box}>
  <div class="text" class:folded {id}><div bind:offsetHeight={height}><Markdown {text} /></div></div>
  {#if long}
    <button class="compact" aria-expanded={!folded} aria-controls={id} onclick={toggle}>
      {folded ? 'Show all' : 'Show less'}
    </button>
  {/if}
</div>

<style>
  .question {
    padding: 10px 14px;
    border-left: 3px solid var(--warn);
    border-radius: 4px 9px 9px 4px;
    background: var(--warn-soft);
    font-size: 0.9375rem;
  }
  .text.folded {
    max-height: 260px;
    overflow: hidden;
    mask-image: linear-gradient(black 75%, transparent);
  }
  button {
    margin-top: 8px;
  }
</style>
