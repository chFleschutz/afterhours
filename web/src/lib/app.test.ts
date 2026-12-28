import { afterEach, beforeEach, expect, test, vi } from 'vitest';
import { App } from './app.svelte';
import type { Core } from './core';
import { derive } from './core.fake';
import { QUIET } from './place';
import { scene } from './scenes';
import type { Act } from './types/Act';
import type { ActError } from './types/ActError';
import type { AppState } from './types/AppState';

const ENGINE = 'chfleschutz/aegis-engine';

/** A core that answers every act with `answer`, and `show` to send the page a state. */
function begin(state: AppState, answer: (act: Act) => ActError | null = () => null) {
  const acts: Act[] = [];
  let select: Parameters<Core['onSelect']>[0] = () => {};
  let show: (state: AppState) => void = () => {};
  const core = {
    watch: async (onState: typeof show) => void (show = onState),
    act: async (_project: string, act: Act) => {
      acts.push(act);
      return answer(act);
    },
    onSelect: (show: typeof select) => void (select = show),
    onDrag() {},
  } as unknown as Core;
  const app = new App();
  app.start(core);
  show(state);
  return { app, acts, show, select };
}

function morning(): AppState {
  const world = scene('morning', Date.now() / 1000);
  derive(world);
  return world.state;
}

beforeEach(() => {
  // In the morning: the scene's times of the day come in another order at night.
  vi.useFakeTimers({ now: new Date(2026, 11, 22, 7, 42) });
  vi.stubGlobal('document', { querySelector: () => null });
});

afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

test('after an answer the next turn shows, before the app has taken the old one off', async () => {
  const { app, acts } = begin(morning());
  expect(app.place).toMatchObject({ kind: 'issue', id: 1046 });
  await app.act(ENGINE, { act: 'continue', issue: 1046, text: 'Take 1.' }, { say: 'It goes on.', settles: true });
  expect(acts).toEqual([{ act: 'continue', issue: 1046, text: 'Take 1.' }]);
  expect(app.place).toMatchObject({ kind: 'issue', id: 38 });
  expect(app.toast).toBe('It goes on.');
});

test('a second press right after an answer does not settle the next turn unseen', async () => {
  const { app, acts } = begin(morning());
  const answer = (issue: number) => app.act(ENGINE, { act: 'continue', issue, text: null }, { settles: true });
  await answer(1046);
  expect(await answer(38)).toBe(false);
  expect(app.place).toMatchObject({ id: 38 });
  expect(acts).toHaveLength(1);
  vi.advanceTimersByTime(1_000);
  expect(await answer(38)).toBe(true);
});

test('a turn the owner chose can be settled at once', async () => {
  const { app } = begin(morning());
  app.next();
  expect(app.place).toMatchObject({ id: 38 });
  expect(await app.act(ENGINE, { act: 'continue', issue: 38, text: null }, { settles: true })).toBe(true);
});

test('what ends no turn leads where the pane says, a turn to the next one', async () => {
  const { app } = begin(morning());
  const milestone = { project: ENGINE, kind: 'milestone', id: 'M55: Loading spares the frame loop' } as const;
  app.go({ project: ENGINE, kind: 'issue', id: 999 });
  await app.act(ENGINE, { act: 'continue', issue: 999, text: 'Yes.' }, { settles: true, then: () => milestone });
  expect(app.place).toEqual(milestone);
  app.go({ project: ENGINE, kind: 'issue', id: 1046 });
  await app.act(ENGINE, { act: 'continue', issue: 1046, text: 'Take 1.' }, { settles: true, then: () => milestone });
  expect(app.place).toMatchObject({ id: 38 });
});

test('back at the window the owner sees what waits, unless they had something open', () => {
  const quiet = morning();
  const { app, show } = begin({ ...quiet, turns: [] });
  expect(app.place).toEqual(QUIET);
  show(morning());
  expect(app.place).toEqual(QUIET);
  app.returned();
  expect(app.place).toMatchObject({ kind: 'issue', id: 1046 });
  app.go({ project: ENGINE, kind: 'project' });
  app.returned();
  expect(app.place).toEqual({ project: ENGINE, kind: 'project' });
});

test('an owner who looks at something else by then stays there', async () => {
  const { app } = begin(morning());
  const answer = app.act(ENGINE, { act: 'continue', issue: 1046, text: 'Take 1.' }, { settles: true });
  app.go({ project: ENGINE, kind: 'project' });
  await answer;
  expect(app.place).toEqual({ project: ENGINE, kind: 'project' });
});

test('what the app does not do is said in the pane, and the pane stays', async () => {
  const { app } = begin(morning(), () => ({ kind: 'rejected', text: 'Its session still runs.' }));
  expect(await app.act(ENGINE, { act: 'continue', issue: 1046, text: 'Take 1.' }, { settles: true })).toBe(false);
  expect(app.place).toMatchObject({ id: 1046 });
  expect(app.notice).toMatchObject({ kind: 'rejected', text: 'Its session still runs.' });
  app.go({ project: ENGINE, kind: 'project' });
  expect(app.notice).toBeNull();
});

test('a merge that needs a second look asks with the reason and merges on the second click', async () => {
  const { app, acts } = begin(morning(), (act) => (act.act === 'merge' && !act.anyway ? { kind: 'confirm', text: 'No checks ran.' } : null));
  const merge = (anyway: boolean): Promise<boolean> =>
    app.act(ENGINE, { act: 'merge', pr: 5, head: 'c0ffee', anyway }, { confirm: { label: 'Merge anyway', does: () => merge(true) } });
  expect(await merge(false)).toBe(false);
  expect(app.notice).toMatchObject({ kind: 'confirm', text: 'No checks ran.', again: { label: 'Merge anyway' } });
  app.notice?.again?.does();
  await vi.runOnlyPendingTimersAsync();
  expect(acts).toEqual([
    { act: 'merge', pr: 5, head: 'c0ffee', anyway: false },
    { act: 'merge', pr: 5, head: 'c0ffee', anyway: true },
  ]);
  expect(app.notice).toBeNull();
});

test('a milestone that asks before it runs has the label of its own button', async () => {
  const { app, acts } = begin(morning(), (act) => (act.act === 'run' && !act.anyway ? { kind: 'confirm', text: 'Before M59 runs:' } : null));
  const run = (anyway: boolean): Promise<boolean> =>
    app.act(ENGINE, { act: 'run', milestone: 'M59', anyway }, { confirm: { label: 'Run anyway', does: () => run(true) } });
  expect(app.isAsked).toBe(false);
  expect(await run(false)).toBe(false);
  expect(app.isAsked).toBe(true);
  expect(app.notice).toMatchObject({ again: { label: 'Run anyway' } });
  app.notice?.again?.does();
  await vi.runOnlyPendingTimersAsync();
  expect(acts.at(-1)).toEqual({ act: 'run', milestone: 'M59', anyway: true });
  expect(app.isAsked).toBe(false);
});

test('a second click while the first is on its way does nothing', async () => {
  const { app, acts } = begin(morning());
  const first = app.act(ENGINE, { act: 'refresh' });
  expect(await app.act(ENGINE, { act: 'refresh' })).toBe(false);
  expect(await first).toBe(true);
  expect(acts).toHaveLength(1);
});

test('a new state does not take the owner away from what they read', () => {
  const { app, show } = begin(morning());
  app.go({ project: ENGINE, kind: 'issue', id: 1048 });
  show(morning());
  expect(app.place).toEqual({ project: ENGINE, kind: 'issue', id: 1048 });
});

test('a click on a notification shows what it told about, the question on the pull request too', () => {
  const { app, select } = begin(morning());
  const subject = { kind: 'milestone', id: 'M53: UI for tools' } as const;
  select(ENGINE, subject, 'question');
  expect(app.place).toEqual({ project: ENGINE, kind: 'issue', id: 1042 });
  select(ENGINE, subject, 'merge');
  expect(app.place).toEqual({ project: ENGINE, ...subject });
  select(ENGINE, { kind: 'project' });
  expect(app.place).toEqual({ project: ENGINE, kind: 'project' });
});

test('when the project of the pane is closed, the first turn shows', () => {
  const { app, show } = begin(morning());
  const state = morning();
  const projects = state.projects.filter((project) => project.id !== ENGINE);
  show({ ...state, projects, turns: state.turns.filter((turn) => turn.project !== ENGINE) });
  expect(app.place).toMatchObject({ kind: 'issue', id: 38 });
});
