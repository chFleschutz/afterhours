<script lang="ts">
  import { app } from './app.svelte';
  import Head, { type Crumb } from './Head.svelte';
  import Kept from './Kept.svelte';
  import Pane from './Pane.svelte';
  import { onGithub, projectOf, turnAt, type Place } from './place';
  import type { AppState } from './types/AppState';

  // What is in no project's lists any more: closed, merged, renamed. Something of it may still
  // wait for the owner, like a worktree that holds work of a merged issue.
  let { place, state }: { place: Place; state: AppState } = $props();

  const project = $derived(projectOf(state, place.project));
  const turn = $derived(turnAt(state, place));
  const link = $derived(project ? onGithub(project, place) : null);
  const name = $derived(place.kind === 'issue' ? `#${place.id}` : place.kind === 'milestone' ? place.id : 'This');
  const crumbs = $derived<Crumb[]>([...(project ? [{ text: project.name, to: { project: project.id, kind: 'project' } as Place }] : []), { text: name }]);
</script>

<Pane shows="{place.project} {name}">
  {#snippet head()}
    <Head {crumbs} title={turn?.title ?? name}>
      {#snippet buttons()}
        {#if link}<a class="b q" data-github href={link} title="On GitHub (G)">See it on GitHub</a>{/if}
        {#if turn && turn.kind !== 'worktree_kept'}
          {@const { subject, kind } = turn}
          <button class="b y" disabled={app.pending !== null} onclick={() => app.act(place.project, { act: 'dismiss', subject, kind }, { settles: true })}>Done</button>
        {/if}
      {/snippet}
    </Head>
  {/snippet}
  <Kept {place} />
  <!-- What went into the wrong branch says so in its title, and is to be looked at on GitHub. -->
  {#if turn?.kind !== 'worktree_kept' && turn?.kind !== 'look'}<p>{name} is closed, merged or not on GitHub any more.</p>{/if}
</Pane>
