import { tick } from 'svelte';
import type { Core } from './core';
import { Drafts } from './drafts.svelte';
import { asError } from './format';
import {
  firstPlace,
  keyOf,
  nextTurn,
  placeOf,
  projectOf,
  QUIET,
  same,
  turnPlaces,
  type Place,
} from './place';
import type { Act } from './types/Act';
import type { ActErrorKind } from './types/ActErrorKind';
import type { ActError } from './types/ActError';
import type { AppState } from './types/AppState';

const TOAST_MS = 5_000;
/**
 * So long after the next turn came up by itself it cannot be settled: a second press of the same
 * key or button was meant for the one before, which the owner had read.
 */
const NOT_YET_MS = 700;

/** A question or an answer of the app that shows in the pane it is about. */
export type Notice = {
  /** The pane, by `keyOf`. */
  at: string;
  text: string;
  /** `null` for a question of the page's own, e.g. before a milestone's branch is deleted. */
  kind: ActErrorKind | null;
  /** What the owner can do about it. */
  again?: { label: string; does: () => void };
};

/** What happens in the page once the app carried an act out. */
type After = {
  /** Said for a few seconds. */
  say?: string;
  /** It ends a turn: the next one shows after it. */
  settles?: boolean;
  /** Where to go when it ended no turn. */
  then?: () => Place | null;
  /** The same act once more, although the app had something to say about it, and its button. */
  confirm?: NonNullable<Notice['again']>;
};

/** What the window shows and what the owner does in it. */
export class App {
  /** `null` until the app answered for the first time. */
  state = $state.raw<AppState | null>(null);
  place = $state.raw<Place>(QUIET);
  /** With one column: whether the pane shows instead of the list. */
  open = $state(false);
  notice = $state.raw<Notice | null>(null);
  toast = $state<string | null>(null);
  /** The act that is on its way to the app, by its name. */
  pending = $state<string | null>(null);
  /** Unix seconds, for "9 min". */
  now = $state(Date.now() / 1000);
  /** A folder is held over the window. */
  dragging = $state(false);
  /** Why the page cannot reach the app at all. */
  broken = $state<string | null>(null);
  readonly drafts = new Drafts(storage());

  #core!: Core;
  #toastTimer: ReturnType<typeof setTimeout> | undefined;
  /** A project that was just opened and has not arrived with the state yet. */
  #expected: string | null = null;
  /** When the pane last changed without the owner choosing what it shows. */
  #broughtAt = -Infinity;

  /** The app asked back, and the button beside its question is the one to press. */
  get isAsked(): boolean {
    return this.notice?.kind === 'confirm' && this.notice.at === keyOf(this.place);
  }

  get core(): Core {
    return this.#core;
  }

  start(core: Core) {
    this.#core = core;
    setInterval(() => (this.now = Date.now() / 1000), 5_000);
    core.onSelect((project, subject, kind) => {
      this.#expected = project;
      this.go(this.state ? placeOf(this.state, project, subject, kind) : ({ project, ...subject } as Place));
      this.focusBox(true);
    });
    core.onDrag(
      (is) => (this.dragging = is),
      (path) => this.openFolder(path),
    );
    core.watch((state) => this.#receive(state)).catch((error) => (this.broken = asError(error).text));
  }

  #receive(state: AppState) {
    const isFirst = this.state === null;
    this.state = state;
    this.now = Date.now() / 1000;
    this.broken = null;
    const { project } = this.place;
    if (project !== '' && projectOf(state, project)) this.#expected = null;
    else if (project !== '' ? project !== this.#expected : isFirst) {
      this.place = firstPlace(state);
      // In a narrow window the list is the start; a first look at one project is its page.
      this.open = this.place.kind === 'project';
      this.focusBox(true);
    }
  }

  /** Shows `place`. */
  go(place: Place) {
    if (!same(place, this.place)) this.notice = null;
    this.place = place;
    this.open = true;
    this.#broughtAt = -Infinity;
  }

  back() {
    this.open = false;
  }

  /** Puts the cursor into the pane's box, if it has one. `onlyWaiting`: if the work waits for its words. */
  async focusBox(onlyWaiting = false): Promise<boolean> {
    await tick();
    const box = document.querySelector<HTMLElement>(onlyWaiting ? '#box[data-waits]' : '#box');
    box?.focus({ preventScroll: true });
    return box !== null;
  }

  /** The keys go on from the row in the list that shows. */
  async #toRow() {
    await tick();
    document.querySelector<HTMLElement>('[data-row][tabindex="0"]')?.focus({ preventScroll: true });
  }

  /** Shows what the owner did not click on, with the cursor in its box when it asks for words. */
  async #bring(place: Place) {
    this.go(place);
    this.#broughtAt = Date.now();
    if (!(await this.focusBox(true))) await this.#toRow();
  }

  /** The next thing that waits for the owner. The key works again and again, so no box takes it. */
  next() {
    if (!this.state) return;
    const places = turnPlaces(this.state);
    this.go(nextTurn(places, places, this.place) ?? places[0] ?? QUIET);
    this.#toRow();
  }

  /** The first thing that waits for the owner, ready for their answer. */
  first() {
    if (this.state) this.#bring(turnPlaces(this.state)[0] ?? QUIET);
  }

  /** The owner is back at the window. A pane with nothing on it makes room for what waits. */
  returned() {
    if (!this.state || this.place.kind !== 'quiet' || this.state.turns.length === 0) return;
    const { open } = this;
    this.first();
    // With one column the list shows it already.
    this.open = open;
  }

  say(text: string) {
    clearTimeout(this.#toastTimer);
    this.toast = text;
    this.#toastTimer = setTimeout(() => (this.toast = null), TOAST_MS);
  }

  /** Shows `text` in the pane, with what the owner can do about it. */
  ask(text: string, again: Notice['again'], kind: ActErrorKind | null = null) {
    this.notice = { at: keyOf(this.place), text, kind, again };
  }

  /** Has the app do something for the pane that shows, and says there why it did not. */
  async act(project: string, act: Act, after: After = {}): Promise<boolean> {
    if (this.pending !== null) return false;
    if (after.settles && Date.now() - this.#broughtAt < NOT_YET_MS) return false;
    const from = this.place;
    const before = this.state ? turnPlaces(this.state) : [];
    this.pending = act.act;
    let error: ActError | null;
    try {
      error = await this.#core.act(project, act);
    } catch (thrown) {
      error = asError(thrown);
    } finally {
      this.pending = null;
    }
    const isHere = same(from, this.place);
    if (error) {
      const again = error.kind === 'confirm' ? after.confirm : undefined;
      if (isHere) this.notice = { at: keyOf(from), text: error.text, kind: error.kind, again };
      else this.say(error.text);
      return false;
    }
    if (isHere) this.notice = null;
    if (after.say) this.say(after.say);
    if (!isHere) return true;
    if (after.settles && before.some((place) => same(place, from))) {
      this.#bring(nextTurn(before, this.state ? turnPlaces(this.state) : [], from) ?? QUIET);
    } else {
      const place = after.then?.();
      if (place) this.#bring(place);
    }
    return true;
  }

  async openFolder(path?: string) {
    try {
      const id = await this.#core.openFolder(path);
      if (id === null) return;
      this.#expected = id;
      this.go({ project: id, kind: 'project' });
    } catch (error) {
      this.say(asError(error).text);
    }
  }

  /** For the few things that are no act of a project. */
  async tell(does: (core: Core) => Promise<void>) {
    try {
      await does(this.#core);
    } catch (error) {
      this.say(asError(error).text);
    }
  }
}

function storage(): Storage | null {
  try {
    return localStorage;
  } catch {
    return null;
  }
}

export const app = new App();
