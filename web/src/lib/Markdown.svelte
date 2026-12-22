<script lang="ts" module>
  /** The parts of Markdown a session's question uses. Anything else shows as it was written. */
  type Block =
    | { kind: 'text'; text: string }
    | { kind: 'heading'; text: string }
    | { kind: 'code'; text: string }
    | { kind: 'quote'; blocks: Block[] }
    | { kind: 'list'; start: number | null; items: Block[][] };

  type Inline = { kind: 'text' | 'code' | 'strong' | 'em' | 'link'; text: string; href?: string };

  const FENCE = /^ {0,3}(`{3,}|~{3,})/;
  const ITEM = /^( *)(?:[-*+]|(\d{1,9})[.)])( +)/;
  const HEADING = /^ {0,3}#{1,6} +/;
  const QUOTE = /^ {0,3}> ?/;
  const TABLE = /^ {0,3}\|/;

  export function parse(source: string): Block[] {
    return blocks(source.replace(/\r/g, '').replace(/\t/g, '    ').replace(/<!--[\s\S]*?-->/g, '').split('\n'));
  }

  function blocks(lines: string[]): Block[] {
    const found: Block[] = [];
    let at = 0;
    const isText = (line: string) =>
      line.trim() !== '' && ![FENCE, ITEM, HEADING, QUOTE, TABLE].some((other) => other.test(line));
    const take = (while_: (line: string) => boolean) => {
      const from = at;
      while (at < lines.length && while_(lines[at])) at++;
      return lines.slice(from, at);
    };
    while (at < lines.length) {
      const line = lines[at];
      const fence = FENCE.exec(line)?.[1];
      if (line.trim() === '' || /^ {0,3}([-*_])( *\1){2,} *$/.test(line)) {
        at++;
      } else if (fence) {
        at++;
        const code = take((other) => !other.trim().startsWith(fence));
        at++;
        found.push({ kind: 'code', text: code.join('\n') });
      } else if (HEADING.test(line)) {
        at++;
        found.push({ kind: 'heading', text: line.replace(HEADING, '').replace(/ +#+ *$/, '') });
      } else if (QUOTE.test(line)) {
        const quote = take((other) => QUOTE.test(other)).map((other) => other.replace(QUOTE, ''));
        found.push({ kind: 'quote', blocks: blocks(quote) });
      } else if (TABLE.test(line)) {
        found.push({ kind: 'code', text: take((other) => TABLE.test(other)).join('\n') });
      } else if (ITEM.test(line)) {
        found.push(list());
      } else {
        found.push({ kind: 'text', text: [lines[at++], ...take(isText)].map((other) => other.trim()).join('\n') });
      }
    }
    return found;

    function list(): Block {
      const [, indent, number] = ITEM.exec(lines[at]) ?? [];
      const items: Block[][] = [];
      const starts = (line: string) => {
        const next = ITEM.exec(line);
        return next !== null && next[1].length <= indent.length + 1 && (next[2] === undefined) === (number === undefined);
      };
      while (at < lines.length && starts(lines[at])) {
        const marker = ITEM.exec(lines[at])?.[0].length ?? 0;
        const first = lines[at++].slice(marker);
        let blank = false;
        const rest = take((line) => {
          const inside = /^ */.exec(line)![0].length > indent.length + 1;
          const goesOn = line.trim() === '' || inside || (!blank && isText(line));
          blank = line.trim() === '';
          return goesOn;
        });
        // The item's own indent goes; what is indented further is a list or code inside it.
        const inner = rest.map((line) => line.replace(new RegExp(`^ {0,${marker}}`), ''));
        items.push(blocks([first, ...inner]));
      }
      return { kind: 'list', start: number === undefined ? null : Number(number), items };
    }
  }

  const INLINE =
    /(?<tick>`+)(?<code>[^`]|[^`].*?[^`])\k<tick>(?!`)|(?<!\w)(?<mark>\*\*|__)(?=\S)(?<strong>.+?)(?<=\S)\k<mark>(?!\w)|(?<![\w*])(?<slant>[*_])(?=[^\s*_])(?<em>[^\n]+?)(?<=[^\s*_])\k<slant>(?![\w*])|\[(?<label>[^\]\n]+)\]\((?<href>https?:\/\/[^\s)]+)\)|(?<url>https?:\/\/[^\s<>`]*[^\s<>`.,;:!?'")\]*])|\\(?<plain>[!-/:-@[-`{-~])/gs;

  export function inline(text: string): Inline[] {
    const parts: Inline[] = [];
    let end = 0;
    for (const match of text.matchAll(INLINE)) {
      if (match.index > end) parts.push({ kind: 'text', text: text.slice(end, match.index) });
      end = match.index + match[0].length;
      const { code, strong, em, label, href, url, plain } = match.groups ?? {};
      if (code !== undefined) parts.push({ kind: 'code', text: code });
      else if (strong !== undefined) parts.push({ kind: 'strong', text: strong });
      else if (em !== undefined) parts.push({ kind: 'em', text: em });
      else if (label !== undefined) parts.push({ kind: 'link', text: label, href });
      else if (url !== undefined) parts.push({ kind: 'link', text: url, href: url });
      else parts.push({ kind: 'text', text: plain ?? match[0] });
    }
    if (end < text.length) parts.push({ kind: 'text', text: text.slice(end) });
    return parts;
  }
</script>

<script lang="ts">
  let { text }: { text: string } = $props();
  const parsed = $derived(parse(text));
</script>

{#snippet words(source: string)}
  {#each inline(source) as part, index (index)}
    {#if part.kind === 'text'}{part.text}
    {:else if part.kind === 'code'}<code>{part.text}</code>
    {:else if part.kind === 'strong'}<strong>{@render words(part.text)}</strong>
    {:else if part.kind === 'em'}<em>{@render words(part.text)}</em>
    {:else}<a href={part.href} target="_blank" rel="noreferrer">{part.text}</a>{/if}
  {/each}
{/snippet}

{#snippet show(list: Block[])}
  {#each list as block, index (index)}
    {#if block.kind === 'text'}
      <p>{@render words(block.text)}</p>
    {:else if block.kind === 'heading'}
      <p class="heading">{@render words(block.text)}</p>
    {:else if block.kind === 'code'}
      <pre>{block.text}</pre>
    {:else if block.kind === 'quote'}
      <blockquote>{@render show(block.blocks)}</blockquote>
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
    gap: 8px;
    max-width: 72ch;
    overflow-wrap: anywhere;
  }
  p {
    /* GitHub keeps the line breaks of a comment, too. */
    white-space: pre-line;
  }
  .heading {
    font-weight: 650;
  }
  ul,
  ol {
    margin: 0;
    padding-left: 24px;
  }
  li + li,
  li > :global(* + *) {
    margin-top: 4px;
  }
  blockquote {
    display: grid;
    gap: 8px;
    margin: 0;
    padding-left: 12px;
    border-left: 3px solid var(--border);
    color: var(--muted);
  }
  ul {
    list-style-type: disc;
  }
  code,
  pre {
    font-family: var(--mono);
    font-size: 0.875em;
    border-radius: 5px;
    background: color-mix(in srgb, var(--text) 8%, transparent);
  }
  code {
    padding: 1px 4px;
  }
  pre {
    margin: 0;
    padding: 10px 12px;
    overflow: auto;
    line-height: 1.4;
  }
</style>
