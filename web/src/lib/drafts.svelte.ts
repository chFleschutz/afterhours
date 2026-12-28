import { keyOf, type Place } from './place';

const KEY = 'afterhours.drafts';
/** More than anyone leaves unsent; the oldest go first. */
const MOST = 200;

/**
 * What a text answers. The question is part of it: an old answer must not come back in the box
 * for the next question of the same issue.
 */
export function draftKey(place: Place, question: string | null): string {
  let hash = 0;
  for (const char of question ?? '') hash = (Math.imul(hash, 31) + (char.codePointAt(0) ?? 0)) | 0;
  return `${keyOf(place)}:${hash}`;
}

/** The key of what the owner typed into a project's settings and did not save. */
export function settingsKey(project: string): string {
  return `settings:${project}`;
}

interface Typed {
  prepare: string;
  implement: string;
  gate: string;
  /** Not in a draft from before there were such lists. */
  checks?: string;
  tests?: string;
}

/** Those settings; all fields are one text, or a field they emptied would be filled again. */
export function typed(draft: string): Typed | null {
  try {
    // A draft from before there was a gate has none.
    const { prepare, implement, gate = '', checks, tests } = JSON.parse(draft);
    const all = [prepare, implement, gate, checks ?? '', tests ?? ''];
    return all.every((text) => typeof text === 'string') ? { prepare, implement, gate, checks, tests } : null;
  } catch {
    return null;
  }
}

/** One pattern per line, without empty lines. */
export function patterns(text: string): string[] {
  return text.split('\n').map((line) => line.trim()).filter((line) => line !== '');
}

/** What the owner has typed and not sent, by {@link draftKey} or {@link settingsKey}. It survives a reload and a restart. */
export class Drafts {
  #texts = $state<Record<string, string>>({});
  #store: Storage | null;

  constructor(store: Storage | null) {
    this.#store = store;
    try {
      const stored: unknown = JSON.parse(store?.getItem(KEY) ?? '{}');
      if (typeof stored === 'object' && stored !== null) {
        this.#texts = Object.fromEntries(Object.entries(stored).filter(([, text]) => typeof text === 'string'));
      }
    } catch {
      // Nothing that can be read: begin with no drafts.
    }
  }

  get(key: string): string {
    return this.#texts[key] ?? '';
  }

  set(key: string, text: string) {
    // Deleted first: what was written last stands last.
    delete this.#texts[key];
    if (text !== '') this.#texts[key] = text;
    const all = Object.entries(this.#texts);
    try {
      this.#store?.setItem(KEY, JSON.stringify(Object.fromEntries(all.slice(-MOST))));
    } catch {
      // Without storage a draft lives as long as the page.
    }
  }
}
