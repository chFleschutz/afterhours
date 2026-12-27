<script lang="ts" module>
  export type Entry = { label: string; href?: string; does?: () => void };
</script>

<script lang="ts">
  import { tick } from 'svelte';

  /** What is needed seldom, behind one button. */
  let { entries }: { entries: Entry[] } = $props();

  let open = $state(false);
  let root = $state<HTMLElement>();
  let button = $state<HTMLButtonElement>();
  const id = $props.id();

  const items = () => [...(root?.querySelectorAll<HTMLElement>('[role=menuitem]') ?? [])];

  async function toggle() {
    open = !open;
    if (!open) return;
    await tick();
    items()[0]?.focus();
  }

  function close() {
    open = false;
    button?.focus();
  }

  function pressed(event: KeyboardEvent) {
    if (!open) return;
    const all = items();
    const at = all.indexOf(document.activeElement as HTMLElement);
    const to = { ArrowDown: at + 1, ArrowUp: at - 1, Home: 0, End: all.length - 1 }[event.key];
    if (to !== undefined) all.at(to % all.length)?.focus();
    else if (event.key === 'Escape') close();
    else return;
    event.preventDefault();
    event.stopPropagation();
  }
</script>

<svelte:window onpointerdown={(event) => open && !root?.contains(event.target as Node) && (open = false)} />

{#if entries.length > 0}
  <div
    class="menu"
    bind:this={root}
    onkeydown={pressed}
    onfocusout={(event) => event.relatedTarget && !root?.contains(event.relatedTarget as Node) && (open = false)}
    role="none"
  >
    <button bind:this={button} class="b q" aria-label="More" title="More" aria-haspopup="menu" aria-expanded={open} aria-controls={id} onclick={toggle}>
      <svg width="16" height="16" viewBox="0 0 16 16" aria-hidden="true"><path d="M3.500 8v.01M8 8v.01M12.500 8v.01" /></svg>
    </button>
    {#if open}
      <div class="list" role="menu" {id}>
        {#each entries as entry (entry.label)}
          {#if entry.href}
            <a role="menuitem" tabindex="-1" href={entry.href} onclick={() => (open = false)}>{entry.label}</a>
          {:else}
            <button
              role="menuitem"
              tabindex="-1"
              onclick={() => {
                close();
                entry.does?.();
              }}>{entry.label}</button
            >
          {/if}
        {/each}
      </div>
    {/if}
  </div>
{/if}

<style>
  .menu {
    position: relative;
  }
  .menu > .b {
    padding: 0 7px;
  }
  svg {
    fill: none;
    stroke: currentColor;
    stroke-width: 2.2;
    stroke-linecap: round;
  }
  .list {
    position: absolute;
    right: 0;
    top: calc(100% + 4px);
    z-index: 5;
    display: grid;
    width: max-content;
    max-width: min(320px, 80vw);
    padding: 4px;
    border: 1px solid var(--line);
    border-radius: 8px;
    background: var(--raised);
    box-shadow: 0 8px 28px light-dark(#1a1f3330, #0008);
  }
  .list > * {
    padding: 6px 12px;
    border-radius: 5px;
    color: var(--ink);
    text-decoration: none;
  }
  .list > :global(:is(:hover, :focus-visible)) {
    background: var(--pick);
    outline: none;
  }
</style>
