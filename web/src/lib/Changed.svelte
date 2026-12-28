<script lang="ts">
  import { app } from './app.svelte';
  import { count } from './format';
  import type { ChangedChecks } from './types/ChangedChecks';

  /** The tests and checks that the commits of a milestone changed. The pictures are on GitHub. */
  let { changed, project }: { changed: ChangedChecks[]; project: string } = $props();
</script>

{#if changed.length > 0}
  <section>
    <h2>Changed checks</h2>
    <ul>
      {#each changed as one, index (index)}
        <li>
          {#if one.issue !== null}
            <button class="go n" onclick={() => app.go({ project, kind: 'issue', id: one.issue! })}>#{one.issue}</button>
          {:else}
            <span class="own">Own work</span>
          {/if}
          <div>
            {#if one.commits.length > 0}<p class="more">{one.commits.join(', ')}</p>{/if}
            {#each one.files as file (file.path)}
              <p><span class="path">{file.path}</span> <span class="what">{file.what}</span></p>
            {/each}
            {#if one.more > 0}<p class="more">{count(one.more)} more</p>{/if}
          </div>
        </li>
      {/each}
    </ul>
  </section>
{/if}

<style>
  ul {
    display: grid;
    gap: 10px;
    margin-top: 6px;
    font-size: 13px;
    line-height: 20px;
  }
  li {
    display: grid;
    grid-template-columns: 52px minmax(0, 1fr);
    gap: 12px;
  }
  .n {
    justify-self: start;
    align-self: start;
    margin: 0;
  }
  .own {
    white-space: nowrap;
    font-size: 12px;
  }
  .path {
    font: 12px/20px var(--mono);
    overflow-wrap: anywhere;
  }
  .what {
    color: var(--ink2);
    white-space: nowrap;
  }
  .more {
    color: var(--ink3);
    font-size: 12px;
  }
</style>
