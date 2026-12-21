import type { TranscriptEntry } from './types/TranscriptEntry';
import type { TranscriptPage } from './types/TranscriptPage';

const POLL_MS = 3_000;
/** What the page keeps of a long session; the raw transcript has the rest. */
const MAX_ENTRIES = 1_500;

/** One session transcript, read in parts and followed while the session runs. */
export class Feed {
  entries = $state.raw<TranscriptEntry[]>([]);
  truncated = $state(false);
  loaded = $state(false);
  error = $state<string | null>(null);

  #next = 0;
  #timer: ReturnType<typeof setTimeout> | undefined;
  #closed = false;

  constructor(
    readonly path: string,
    private readonly live: boolean,
  ) {
    this.#read();
  }

  close() {
    this.#closed = true;
    clearTimeout(this.#timer);
  }

  async #read() {
    try {
      const response = await fetch(`${this.path}/entries?after=${this.#next}`);
      if (this.#closed) return;
      if (response.ok) {
        const page = (await response.json()) as TranscriptPage;
        if (this.#closed) return;
        this.#next = page.next;
        this.truncated ||= page.truncated;
        if (page.entries.length > 0) {
          const all = [...this.entries, ...page.entries];
          if (all.length > MAX_ENTRIES) this.truncated = true;
          this.entries = all.slice(-MAX_ENTRIES);
        }
        this.error = null;
      } else if (response.status === 404) {
        // The session has not written its first line yet.
        this.error = this.live ? null : 'This transcript is gone.';
      } else {
        this.error = `The daemon answered ${response.status}.`;
      }
    } catch {
      if (this.#closed) return;
      this.error = 'Cannot reach the daemon.';
    }
    this.loaded = true;
    if (this.live) this.#timer = setTimeout(() => this.#read(), POLL_MS);
  }
}
