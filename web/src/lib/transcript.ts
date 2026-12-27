import type { TranscriptEntry } from './types/TranscriptEntry';

/** A failed tool call, with the call it belongs to when that is known. */
export type Failure = { call: string | null; text: string };

/** What the session view shows, one below the other. */
export type Item =
  | { kind: 'say'; text: string; nested: boolean }
  | { kind: 'owner'; text: string }
  | { kind: 'note'; text: string }
  /** The question the session stopped with, in the place where it was asked. */
  | { kind: 'question'; text: string }
  | { kind: 'tools'; entries: TranscriptEntry[]; calls: number; failures: Failure[] }
  /** Lines of a log that no session wrote. */
  | { kind: 'log'; text: string };

/** Where a session's transcript begins and ends says nothing the page does not show already. */
const BOOKENDS = /^session (started|finished)\b/;

/** The ends of a session in words; others show as `claude` names them. */
const ENDS: Record<string, string> = {
  'session ended: error max turns': 'The session ended: it had no turns left.',
  'session ended: error during execution': 'The session ended with an error.',
  'usage limit reached': "Claude's limit was reached.",
};

/**
 * The entries as a conversation: what the session and the owner said, with the tool calls in
 * between as one item each. The last words of a session come twice, as text and as its result:
 * they show once. The text of `question` becomes the question itself.
 */
export function items(entries: TranscriptEntry[], question: string | null = null): Item[] {
  const found: Item[] = [];
  for (const entry of entries) {
    const last = found.at(-1);
    switch (entry.kind) {
      case 'tool':
      case 'output':
      case 'error':
        if (last?.kind === 'tools') last.entries.push(entry);
        else found.push({ kind: 'tools', entries: [entry], calls: 0, failures: [] });
        break;
      case 'owner':
        found.push({ kind: 'owner', text: entry.text });
        break;
      case 'session':
        if (!BOOKENDS.test(entry.text)) found.push({ kind: 'note', text: ENDS[entry.text] ?? entry.text });
        break;
      case 'plain':
        if (last?.kind === 'log') last.text += `\n${entry.text}`;
        else found.push({ kind: 'log', text: entry.text });
        break;
      case 'result':
        if (last?.kind !== 'say' || last.text !== entry.text) {
          found.push({ kind: 'say', text: entry.text, nested: entry.nested });
        }
        break;
      default:
        // `say`, and what a newer app may add.
        found.push({ kind: 'say', text: entry.text, nested: entry.nested });
    }
  }
  for (const item of found) {
    if (item.kind !== 'tools') continue;
    item.calls = item.entries.filter((entry) => entry.kind === 'tool').length;
    item.failures = failures(item.entries);
  }
  return question === null ? found : asked(found, question);
}

/** Calls that run side by side answer in the order they were made. */
function failures(entries: TranscriptEntry[]): Failure[] {
  const found: Failure[] = [];
  const waiting: Record<'main' | 'nested', string[]> = { main: [], nested: [] };
  for (const entry of entries) {
    const calls = waiting[entry.nested ? 'nested' : 'main'];
    if (entry.kind === 'tool') calls.push(entry.text);
    else {
      const call = calls.shift() ?? null;
      if (entry.kind === 'error') found.push({ call, text: entry.text });
    }
  }
  return found;
}

/** Puts `question` in the place of the message that asked it, else behind everything. */
function asked(found: Item[], question: string): Item[] {
  const wanted = plain(question);
  const at = found.findLastIndex((item) => item.kind === 'say' && plain(item.text) === wanted);
  const item: Item = { kind: 'question', text: question };
  return at < 0 ? [...found, item] : found.with(at, item);
}

/** Without hidden marks and with every gap as one space. */
function plain(text: string): string {
  return text.replace(/<!--[\s\S]*?-->/g, '').replace(/\s+/g, ' ').trim();
}

/**
 * What came before the last words worth reading: before the message in front of the question,
 * or before the last message. One or two items are not worth a fold.
 */
export function split(all: Item[]): { earlier: Item[]; rest: Item[] } {
  const question = all.findLastIndex((item) => item.kind === 'question');
  const isSay = (item: Item) => item.kind === 'say' && !item.nested;
  const until = question < 0 ? all.length : question;
  const say = all.findLastIndex((item, index) => index < until && isSay(item));
  const at = say < 0 ? until : say;
  return at < 3 ? { earlier: [], rest: all } : { earlier: all.slice(0, at), rest: all.slice(at) };
}

/** `58 tool calls, 9 messages`. */
export function summary(all: Item[]): string {
  const calls = all.reduce((sum, item) => sum + (item.kind === 'tools' ? item.calls : 0), 0);
  const messages = all.filter((item) => item.kind === 'say' || item.kind === 'owner').length;
  const parts = [
    calls > 0 ? `${calls} tool ${calls === 1 ? 'call' : 'calls'}` : '',
    messages > 0 ? `${messages} ${messages === 1 ? 'message' : 'messages'}` : '',
  ].filter((part) => part !== '');
  return parts.join(', ') || 'More';
}

/** A tool call without the path of the worktree it runs in: `Read aegis/physics/queries.cppm`. */
export function short(text: string, checkout: string): string {
  if (checkout === '') return text;
  const slash = '[\\\\/]+';
  const folder = checkout
    .split(/[\\/]+/)
    .filter((part) => part !== '')
    .map((part) => part.replace(/[.*+?^${}()|[\]\\]/g, '\\$&'))
    .join(slash);
  // Git Bash writes C:\repos as /c/repos.
  const drive = folder.replace(/^([A-Za-z]):/, '(?:$1:|/$1)');
  return text.replace(new RegExp(`${drive}(?:\\.worktrees${slash}[^\\\\/\\s"']+)?${slash}`, 'gi'), '');
}
