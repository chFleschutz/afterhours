import type { Ask } from './issues';

const KEY = 'afterhours.drafts';

/**
 * What a text answers: an old answer must not come back in the box for the next question, or
 * for something else about the same issue.
 */
export function draftKey(issue: number, ask: Ask | 'talk', question: string | null): string {
  let hash = 0;
  for (const char of question ?? '') hash = (Math.imul(hash, 31) + (char.codePointAt(0) ?? 0)) | 0;
  return `${issue}:${ask}:${hash}`;
}

/** What the owner has typed to a session and not sent, by `draftKey`. It survives a reload. */
class Drafts {
  #texts = $state<Record<string, string>>(stored());

  get(key: string): string {
    return this.#texts[key] ?? '';
  }

  set(key: string, text: string) {
    if (text === '') delete this.#texts[key];
    else this.#texts[key] = text;
    try {
      sessionStorage.setItem(KEY, JSON.stringify(this.#texts));
    } catch {
      // Without storage a draft lives as long as the page.
    }
  }
}

function stored(): Record<string, string> {
  try {
    return JSON.parse(sessionStorage.getItem(KEY) ?? '{}') as Record<string, string>;
  } catch {
    return {};
  }
}

export const drafts = new Drafts();
