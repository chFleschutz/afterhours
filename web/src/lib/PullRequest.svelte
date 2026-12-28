<script lang="ts">
  import Changed from './Changed.svelte';
  import Decided from './Decided.svelte';
  import { plural, size } from './format';
  import Markdown from './Markdown.svelte';
  import type { Pr } from './types/Pr';
  import { checksWord } from './words';

  /** What the owner needs to know about an issue's pull request. */
  let { pr, project, reviewed }: { pr: Pr; project: string; reviewed: boolean } = $props();

  const checks = $derived(checksWord(pr));
  const threads = $derived(pr.open_threads + pr.resolved_threads);
</script>

<div class="facts">
  {#if pr.conflicts}
    <p><b class="bad">Conflicts</b><span>with {pr.into}</span></p>
  {/if}
  <p>
    <b class={checks.tone}>{checks.text}</b>
    <span>{pr.checks === 'none' ? 'None run on this pull request' : 'on its last commit'}</span>
  </p>
  {#if reviewed || threads > 0}
    <p>
      {#if pr.open_threads > 0}
        <b class="you">{plural(pr.open_threads, 'finding')} open</b><span>{plural(pr.resolved_threads, 'other')} fixed</span>
      {:else}
        <b>Reviewed</b><span>{threads > 0 ? `${plural(threads, 'finding')} fixed, none open` : 'Nothing blocking'}</span>
      {/if}
    </p>
  {/if}
  <p><b>{size(pr.added, pr.removed)}</b><span>{plural(pr.files, 'file')}{pr.draft ? ', a draft' : ''}, into {pr.into}</span></p>
</div>
{#if pr.summary}<Markdown text={pr.summary} />{/if}
<Decided decided={pr.decided} {project} />
<Changed changed={pr.changed_checks} {project} />
{#if pr.try_it}
  <section>
    <h2>Try it</h2>
    <Markdown text={pr.try_it} copies />
  </section>
{/if}

<style>
  .facts {
    display: flex;
    flex-wrap: wrap;
    gap: 10px 34px;
  }
  .facts b {
    display: block;
    font: 600 15px/22px var(--ui);
  }
  .facts b.you {
    color: var(--youtext);
  }
  .facts span {
    color: var(--ink2);
    font-size: 12px;
  }
</style>
