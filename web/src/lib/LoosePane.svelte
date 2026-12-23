<script lang="ts">
  import Head from './Head.svelte';
  import IssueList from './IssueList.svelte';
  import Pane from './Pane.svelte';
  import type { Project } from './types/Project';

  let { project }: { project: Project } = $props();
</script>

<Pane shows="{project.id} loose">
  {#snippet head()}
    <Head crumbs={[{ text: project.name, to: { project: project.id, kind: 'project' } }, { text: 'Without a milestone' }]} title="Without a milestone">
      <p class="say">An issue you run by itself gets its own pull request into {project.default_branch || 'the default branch'}.</p>
    </Head>
  {/snippet}
  {#if project.loose.length > 0}
    <div><IssueList {project} issues={project.loose} /></div>
  {:else}
    <p class="say">There is no open issue without a milestone.</p>
  {/if}
</Pane>

<style>
  .say {
    color: var(--ink2);
  }
  :global(h1) + .say {
    margin-top: 6px;
  }
</style>
