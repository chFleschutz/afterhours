<script lang="ts">
  import { plural } from './format';
  import Markdown from './Markdown.svelte';
  import type { Pr } from './types/Pr';

  /** What is still open on a pull request, so nobody has to look it up on GitHub to decide. */
  let { pr }: { pr: Pr } = $props();

  // A finding of the review names its file, what somebody only said does not.
  const others = $derived(pr.open_threads - pr.findings.filter((one) => one.path !== null).length);
</script>

{#if pr.findings.length > 0}
  <ul>
    {#each pr.findings as { path, by, text, url }, index (index)}
      <li>
        <p class="where">
          {#if path}<code>{path}</code>{/if}
          {#if by}<span>by {by}</span>{/if}
          <a href={url}>On GitHub</a>
        </p>
        <Markdown {text} />
      </li>
    {/each}
    {#if others > 0}
      <li><p class="where"><a href="{pr.url}/files">{plural(others, 'more finding')} on GitHub</a></p></li>
    {/if}
  </ul>
{/if}

<style>
  li {
    padding: 10px 0;
    border-top: 1px solid var(--line);
  }
  li:last-child {
    padding-bottom: 0;
  }
  .where {
    display: flex;
    flex-wrap: wrap;
    align-items: baseline;
    gap: 2px 12px;
    margin-bottom: 4px;
    color: var(--ink2);
    font-size: 12px;
    line-height: 20px;
  }
  .where a {
    margin-left: auto;
  }
</style>
