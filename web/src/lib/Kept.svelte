<script lang="ts">
  import { app } from './app.svelte';
  import Glyph from './Glyph.svelte';
  import { turnAt, type Place } from './place';

  /** A worktree that is still there although its issue is over, and why. Shows nothing without one. */
  let { place }: { place: Place } = $props();

  const turn = $derived(app.state ? turnAt(app.state, place, 'worktree_kept') : null);
  const issue = $derived(place.kind === 'issue' ? place.id : null);
</script>

{#if turn}
  <div class="wash">
    <p class="what"><Glyph mark="kept" />{turn.reason ?? 'Its worktree is still there'}.</p>
    <p>Save what you need from the folder. Then delete it, or take this off the list.</p>
    <div class="buttons">
      {#if issue !== null}
        <button class="b" onclick={() => app.act(place.project, { act: 'open_worktree', issue, editor: false })}>Open its folder</button>
        <button class="b" onclick={() => app.act(place.project, { act: 'open_worktree', issue, editor: true })}>Open in VS Code</button>
      {/if}
      <button
        class="b y"
        disabled={app.pending !== null}
        onclick={() => app.act(place.project, { act: 'dismiss', subject: turn.subject, kind: turn.kind }, { settles: true })}>Take it off the list</button
      >
    </div>
  </div>
{/if}

<style>
  .what {
    display: flex;
    gap: 10px;
    color: var(--youtext);
    font-weight: 600;
  }
  .what > :global(svg) {
    margin-top: 3px;
  }
</style>
