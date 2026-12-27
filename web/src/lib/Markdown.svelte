<script lang="ts">
  import { app } from './app.svelte';
  import { opens } from './format';
  import { inline, parse, type Block } from './markdown';

  /** `copies` puts a Copy button beside code, for commands the owner is meant to run. */
  let { text, copies = false }: { text: string; copies?: boolean } = $props();
  const parsed = $derived(parse(text));

  async function copy(code: string) {
    try {
      await navigator.clipboard.writeText(code);
      app.say('Copied.');
    } catch {
      app.say('Windows did not let the page copy this.');
    }
  }
</script>

{#snippet words(source: string)}
  {#each inline(source) as part, index (index)}
    {#if part.kind === 'text'}{part.text}
    {:else if part.kind === 'code'}<code>{part.text}</code>
    {:else if part.kind === 'strong'}<strong>{@render words(part.text)}</strong>
    {:else if part.kind === 'em'}<em>{@render words(part.text)}</em>
    {:else if part.href && opens(part.href)}<a href={part.href} title={part.href}>{part.text}</a>
    {:else}<span title="Only links to GitHub and Claude open from here"
        >{part.text}{#if part.href !== part.text}{` (${part.href})`}{/if}</span
      >{/if}
  {/each}
{/snippet}

{#snippet show(list: Block[])}
  {#each list as block, index (index)}
    {#if block.kind === 'text'}
      <p>{@render words(block.text)}</p>
    {:else if block.kind === 'heading'}
      <p class="heading">{@render words(block.text)}</p>
    {:else if block.kind === 'code'}
      {#if copies}
        <div class="command"><pre>{block.text}</pre><button class="b s" onclick={() => copy(block.text)}>Copy</button></div>
      {:else}
        <pre>{block.text}</pre>
      {/if}
    {:else if block.kind === 'quote'}
      <blockquote>{@render show(block.blocks)}</blockquote>
    {:else if block.kind === 'table'}
      <div class="wide">
        <table>
          <thead>
            <tr>
              {#each block.head as cell, at (at)}<th class={block.align[at]}>{@render words(cell)}</th>{/each}
            </tr>
          </thead>
          <tbody>
            {#each block.rows as row, line (line)}
              <tr>
                {#each row as cell, at (at)}<td class={block.align[at]}>{@render words(cell)}</td>{/each}
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
    {:else if block.start !== null}
      <ol start={block.start}>
        {#each block.items as item, at (at)}<li>{@render show(item)}</li>{/each}
      </ol>
    {:else}
      <ul>
        {#each block.items as item, at (at)}<li>{@render show(item)}</li>{/each}
      </ul>
    {/if}
  {/each}
{/snippet}

<div class="markdown">{@render show(parsed)}</div>

<style>
  .markdown {
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    gap: 10px;
    overflow-wrap: anywhere;
  }
  /* A line of text that is much longer is hard to read. */
  p,
  ul,
  ol,
  blockquote {
    max-width: 740px;
  }
  p {
    /* GitHub keeps the line breaks of a comment, too. */
    white-space: pre-line;
  }
  strong,
  .heading {
    font-weight: 600;
  }
  .heading:not(:first-child) {
    margin-top: 6px;
  }
  ul,
  ol {
    padding-left: 22px;
  }
  ul {
    list-style: disc;
  }
  li::marker {
    color: var(--ink3);
  }
  ol > li::marker {
    font-weight: 600;
  }
  li + li,
  li > :global(* + *) {
    margin-top: 6px;
  }
  blockquote {
    display: grid;
    gap: 8px;
    padding-left: 12px;
    border-left: 2px solid var(--line);
    color: var(--ink2);
  }
  pre {
    padding: 10px 12px;
    border-radius: 6px;
    background: var(--well);
    font: 12.5px/19px var(--mono);
    overflow-x: auto;
    scrollbar-width: thin;
  }
  .command {
    display: flex;
    align-items: flex-start;
    gap: 8px;
    padding: 8px;
    border-radius: 6px;
    background: var(--well);
  }
  .command pre {
    flex: 1;
    padding: 2px 4px;
  }
  .wide {
    overflow-x: auto;
    scrollbar-width: thin;
  }
  table {
    border-collapse: collapse;
    font-size: 13px;
    line-height: 20px;
    font-variant-numeric: tabular-nums;
  }
  th,
  td {
    min-width: 72px;
    padding: 5px 16px 5px 0;
    border-bottom: 1px solid var(--line);
    text-align: left;
    vertical-align: top;
    overflow-wrap: break-word;
  }
  th {
    color: var(--ink2);
    font-weight: 600;
  }
  /* The table scrolls sideways before a name breaks at a hyphen. */
  td :global(code) {
    white-space: nowrap;
  }
  .center {
    text-align: center;
  }
  .right {
    text-align: right;
  }
</style>
