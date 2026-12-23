/** The parts of Markdown that sessions and pull requests use. Anything else shows as written. */
export type Block =
  | { kind: 'text'; text: string }
  | { kind: 'heading'; text: string }
  | { kind: 'code'; text: string }
  | { kind: 'quote'; blocks: Block[] }
  | { kind: 'list'; start: number | null; items: Block[][] }
  | { kind: 'table'; head: string[]; align: Align[]; rows: string[][] };

export type Align = 'left' | 'center' | 'right';

export type Inline = { kind: 'text' | 'code' | 'strong' | 'em' | 'link'; text: string; href?: string };

const FENCE = /^ {0,3}(`{3,}|~{3,})/;
const ITEM = /^( *)(?:[-*+]|(\d{1,9})[.)])( +)/;
const HEADING = /^ {0,3}#{1,6} +/;
const QUOTE = /^ {0,3}> ?/;
const TABLE = /^ {0,3}\|/;
/** The line under a table's head. */
const RULE = /^ {0,3}\| *:?-+:? *(\| *:?-+:? *)*\|? *$/;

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
      found.push(table(take((other) => TABLE.test(other))));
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

/** Lines that begin with `|`. Without the rule under the head they are no table, but text art. */
function table(lines: string[]): Block {
  if (lines.length < 2 || !RULE.test(lines[1])) return { kind: 'code', text: lines.join('\n') };
  const head = cells(lines[0]);
  const align = cells(lines[1]).map((rule): Align => {
    if (!rule.endsWith(':')) return 'left';
    return rule.startsWith(':') ? 'center' : 'right';
  });
  // Every row gets as many cells as the head, as on GitHub.
  const rows = lines.slice(2).map((line) => {
    const row = cells(line);
    return head.map((_, column) => row[column] ?? '');
  });
  return { kind: 'table', head, align: head.map((_, column) => align[column] ?? 'left'), rows };
}

/** The cells of a table's line. A `|` inside `code` or after a backslash belongs to the text. */
function cells(line: string): string[] {
  const inner = line.trim().replace(/^\|/, '');
  const found: string[] = [];
  let cell = '';
  for (const [part] of inner.matchAll(/\\\||`[^`]*`|[\s\S]/g)) {
    if (part === '|') {
      found.push(cell.trim());
      cell = '';
    } else {
      cell += part === '\\|' ? '|' : part;
    }
  }
  if (cell.trim() !== '') found.push(cell.trim());
  return found;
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
