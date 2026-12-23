import type { AppState } from './types/AppState';
import type { IssueRow } from './types/IssueRow';
import type { Milestone } from './types/Milestone';
import type { Project } from './types/Project';
import type { Subject } from './types/Subject';
import type { Turn } from './types/Turn';
import type { TurnKind } from './types/TurnKind';
import type { Work } from './types/Work';
import { isOn } from './words';

/**
 * What the detail pane shows: what a turn or a session is about, a project's issues without a
 * milestone, or that nothing needs the owner.
 */
export type Place = { project: string } & (Subject | { kind: 'loose' } | { kind: 'quiet' });

export const QUIET: Place = { project: '', kind: 'quiet' };

export function keyOf(place: Place): string {
  return JSON.stringify([place.project, place.kind, 'id' in place ? place.id : null]);
}

export function same(one: Place, other: Place): boolean {
  return keyOf(one) === keyOf(other);
}

export function projectOf(state: AppState, id: string): Project | null {
  return state.projects.find((project) => project.id === id) ?? null;
}

/** An issue's or a pull request's page, by its number alone: GitHub leads from one to the other. */
export function onGithub(project: Project, place: Place): string | null {
  return place.kind === 'issue' && project.repo !== null ? `https://github.com/${project.repo}/issues/${place.id}` : null;
}

export type Found = {
  row: IssueRow;
  /** `null` for an issue without a milestone. */
  milestone: Milestone | null;
  /** The milestone's own work on its PR, numbered by that PR. */
  own: boolean;
};

export function findIssue(project: Project, number: number): Found | null {
  for (const milestone of project.milestones) {
    const row = milestone.issues.find((issue) => issue.number === number);
    if (row) return { row, milestone, own: false };
    if (milestone.own?.number === number) return { row: milestone.own, milestone, own: true };
  }
  const row = project.loose.find((issue) => issue.number === number);
  return row ? { row, milestone: null, own: false } : null;
}

/**
 * Where a subject shows. A milestone that asks, failed or works does so in the session on its
 * own PR; merging that PR is the milestone's.
 */
export function placeOf(state: AppState, project: string, subject: Subject, kind?: TurnKind | 'work'): Place {
  const milestones = projectOf(state, project)?.milestones ?? [];
  if (subject.kind === 'milestone') {
    const own = milestones.find((milestone) => milestone.title === subject.id)?.own;
    const session = kind === 'work' || kind === 'question' || kind === 'failed' || kind === 'look';
    if (own && session) return { project, kind: 'issue', id: own.number };
  }
  if (subject.kind === 'issue' && kind === 'merge') {
    const milestone = milestones.find((other) => other.pr?.number === subject.id);
    if (milestone) return { project, kind: 'milestone', id: milestone.title };
  }
  return { project, ...subject };
}

export function turnPlace(state: AppState, turn: Turn): Place {
  return placeOf(state, turn.project, turn.subject, turn.kind);
}

export function workPlace(state: AppState, work: Work): Place {
  return placeOf(state, work.project, work.subject, 'work');
}

/** The turn that is settled at `place`, if one is; with `kind` only one of that kind. */
export function turnAt(state: AppState, place: Place, kind?: TurnKind): Turn | null {
  return state.turns.find((turn) => (kind === undefined || turn.kind === kind) && same(turnPlace(state, turn), place)) ?? null;
}

/** Every place that waits for the owner, once, in the order of the list. */
export function turnPlaces(state: AppState): Place[] {
  const places = state.turns.map((turn) => turnPlace(state, turn));
  return places.filter((place, index) => places.findIndex((other) => same(other, place)) === index);
}

/**
 * Where the owner goes after `from`: the turn below it, from the last one to the first.
 * `before` is the list `from` was in, `now` what is left of it: what was settled meanwhile is
 * left out. `null` when nothing else waits.
 */
export function nextTurn(before: Place[], now: Place[], from: Place): Place | null {
  const at = before.findIndex((place) => same(place, from));
  const order = at < 0 ? before : [...before.slice(at + 1), ...before.slice(0, at)];
  const left = order.find((place) => now.some((other) => same(other, place)));
  return left ?? now.find((place) => !same(place, from)) ?? null;
}

/**
 * What is switched on in a project where nothing works: a milestone, or an issue by itself.
 * `null` when nothing is, so there is something to run.
 */
export function resting(state: AppState): { name: string; place: Place } | null {
  for (const project of state.projects) {
    if (project.activity !== 'working' || state.working.some((work) => work.project === project.id)) continue;
    const milestone = project.milestones.find(isOn);
    if (milestone) return { name: milestone.code ?? milestone.name, place: { project: project.id, kind: 'milestone', id: milestone.title } };
    const issue = project.loose.find((row) => row.status === 'next' || row.status === 'waiting');
    if (issue) return { name: `#${issue.number}`, place: { project: project.id, kind: 'issue', id: issue.number } };
  }
  return null;
}

/** What the window opens with: what waits for the owner, else what runs, else the plan. */
export function firstPlace(state: AppState): Place {
  const turns = turnPlaces(state);
  if (turns.length > 0) return turns[0];
  const on = state.projects.some((project) => project.activity !== 'off');
  if (on || state.working.length > 0 || state.projects.length === 0) return QUIET;
  return { project: state.projects[0].id, kind: 'project' };
}
