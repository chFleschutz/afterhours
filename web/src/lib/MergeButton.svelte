<script lang="ts">
  import { app } from './app.svelte';
  import { keyOf } from './place';
  import type { Pr } from './types/Pr';

  /**
   * The owner's click that brings a PR into the default branch, at the commit they see. GitHub
   * merges nothing that conflicts: then it has a session solve that first, when one can.
   */
  let {
    project,
    pr,
    name,
    hasText,
    onsolve,
  }: { project: string; pr: Pr; name: string; hasText: boolean; onsolve: ((text: string) => void) | null } = $props();

  const solve = $derived(pr.conflicts ? onsolve : null);
  /** The app asked back, and the button beside its question is the one to press. */
  const isAsked = $derived(app.notice?.kind === 'confirm' && app.notice.at === keyOf(app.place));

  async function merge(anyway: boolean) {
    await app.act(
      project,
      { act: 'merge', pr: pr.number, head: pr.head, anyway },
      { say: `${name} is merged into ${pr.into}.`, settles: true, confirm: () => merge(true) },
    );
  }
</script>

{#if hasText}<span class="why" id="why-no-merge">Send or clear your text first</span>{/if}
<button
  class="b"
  class:y={!hasText && !isAsked}
  onclick={() => (solve ? solve(`This pull request conflicts with ${pr.into}. Bring ${pr.into} in and solve the conflicts.`) : merge(false))}
  disabled={hasText || app.pending !== null}
  aria-describedby={hasText ? 'why-no-merge' : undefined}
>
  {app.pending === 'merge' ? 'Merging…' : solve ? 'Solve the conflicts' : `Merge into ${pr.into}`}
</button>

<style>
  .why {
    color: var(--ink3);
    font-size: 12px;
  }
</style>
