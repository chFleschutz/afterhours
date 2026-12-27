import { expect, test } from 'vitest';
import { firstPlace, nextTurn, placeOf, QUIET, resting, turnAt, turnPlaces, type Place } from './place';
import { milestone, pr, project, row } from './scenes';
import type { AppState } from './types/AppState';
import type { Turn } from './types/Turn';

const HOME = 'owner/engine';

const issue = (id: number): Place => ({ project: HOME, kind: 'issue', id });
const [a, b, c, d] = [1, 2, 3, 4].map(issue);

function state(over: Partial<AppState> = {}): AppState {
  const one = milestone('M1: First', [row(1), row(2)], { pr: pr(90), own: row(90, 'First') });
  return {
    version: '1.0.0',
    projects: [project(HOME, 'engine', { milestones: [one], loose: [row(7)] })],
    turns: [],
    working: [],
    at_once: 2,
    most_at_once: 4,
    claude: { limited_until: null, five_hours: null, week: null, sign_in_ends: null, problem: null },
    notifications: true,
    paused_together: false,
    left_at: null,
    ...over,
  };
}

const turn = (subject: Turn['subject'], kind: Turn['kind']): Turn => ({ project: HOME, subject, kind, title: '', since: 0 });

test('after an answer the turn below it is next', () => {
  expect(nextTurn([a, b, c], [a, c], b)).toEqual(c);
});

test('after the last turn the first one is next', () => {
  expect(nextTurn([a, b, c], [a, b], c)).toEqual(a);
});

test('a turn that was settled meanwhile is left out', () => {
  expect(nextTurn([a, b, c, d], [a, d], b)).toEqual(d);
});

test('the turn itself is not its own next, though the app has not taken it off yet', () => {
  expect(nextTurn([a, b], [a, b], b)).toEqual(a);
  expect(nextTurn([a], [a], a)).toBeNull();
});

test('a turn that came meanwhile is next when none is left', () => {
  expect(nextTurn([a], [d], a)).toEqual(d);
});

test('from anywhere else the first turn is next', () => {
  expect(nextTurn([a, b], [a, b], { project: HOME, kind: 'project' })).toEqual(a);
  expect(nextTurn([], [], QUIET)).toBeNull();
});

test('a milestone that asks shows the session on its pull request', () => {
  const subject = { kind: 'milestone', id: 'M1: First' } as const;
  expect(placeOf(state(), HOME, subject, 'question')).toEqual(issue(90));
  expect(placeOf(state(), HOME, subject, 'work')).toEqual(issue(90));
  expect(placeOf(state(), HOME, subject, 'merge')).toEqual({ project: HOME, ...subject });
  expect(placeOf(state(), HOME, subject)).toEqual({ project: HOME, ...subject });
});

test("a milestone's pull request that is ready shows the milestone", () => {
  expect(placeOf(state(), HOME, { kind: 'issue', id: 90 }, 'merge')).toEqual({ project: HOME, kind: 'milestone', id: 'M1: First' });
  expect(placeOf(state(), HOME, { kind: 'issue', id: 7 }, 'merge')).toEqual(issue(7));
});

test('a subject the page does not know keeps its own place', () => {
  expect(placeOf(state(), 'gone/away', { kind: 'milestone', id: 'M9' }, 'question')).toEqual({ project: 'gone/away', kind: 'milestone', id: 'M9' });
});

test('two turns of one place count as one', () => {
  const turns = [turn({ kind: 'project' }, 'problem'), turn({ kind: 'issue', id: 1 }, 'question'), turn({ kind: 'project' }, 'paused')];
  expect(turnPlaces(state({ turns }))).toEqual([{ project: HOME, kind: 'project' }, a]);
  expect(turnAt(state({ turns }), a)).toEqual(turns[1]);
  expect(turnAt(state({ turns }), b)).toBeNull();
  expect(turnAt(state({ turns }), { project: HOME, kind: 'project' }, 'paused')).toEqual(turns[2]);
});

test('the window opens with what waits for the owner', () => {
  expect(firstPlace(state({ turns: [turn({ kind: 'issue', id: 2 }, 'failed')] }))).toEqual(b);
});

test('when nothing works the start page names what is on and stands still', () => {
  const [one] = state().projects;
  const on = (over: Partial<AppState> = {}) =>
    state({ projects: [{ ...one, activity: 'working', milestones: [{ ...one.milestones[0], phase: 'working' }] }], ...over });
  expect(resting(on())).toEqual({ name: 'M1', place: { project: HOME, kind: 'milestone', id: 'M1: First' } });
  const work = { project: HOME, subject: { kind: 'issue', id: 1 } as const, title: '', step: 'review' as const, since: 0, now: null };
  expect(resting(on({ working: [work] }))).toBeNull();
  expect(resting(state())).toBeNull();
  const alone = { ...row(7), status: 'waiting' as const };
  expect(resting(state({ projects: [{ ...one, activity: 'working', loose: [alone] }] }))).toEqual({ name: '#7', place: issue(7) });
});

test('before the first run the window opens with the project, later with nothing', () => {
  expect(firstPlace(state())).toEqual({ project: HOME, kind: 'project' });
  const [one] = state().projects;
  expect(firstPlace(state({ projects: [{ ...one, activity: 'working' }] }))).toEqual(QUIET);
  expect(firstPlace(state({ projects: [] }))).toEqual(QUIET);
});
