import { expect, test } from 'vitest';
import { derive } from './core.fake';
import { findIssue, projectOf, turnPlaces, workPlace } from './place';
import { scene, SCENES } from './scenes';

const NOW = new Date(2026, 11, 22, 7, 42).getTime() / 1000;

/** The scene as the page gets it. */
function shown(name: string) {
  const world = scene(name, NOW);
  derive(world);
  return world.state;
}

test.each(SCENES)('in the scene %s every row of the list leads somewhere', (name) => {
  const state = shown(name);
  for (const place of [...turnPlaces(state), ...state.working.map((work) => workPlace(state, work))]) {
    const project = projectOf(state, place.project);
    expect(project, JSON.stringify(place)).not.toBeNull();
    if (place.kind === 'milestone') expect(project!.milestones.map((milestone) => milestone.title)).toContain(place.id);
    // The folder of a merged issue is kept without an issue in the lists.
    if (place.kind === 'issue' && place.id !== 29) expect(findIssue(project!, place.id), JSON.stringify(place)).not.toBeNull();
  }
});

test('the morning has one of everything that waits for the owner', () => {
  const kinds = shown('morning').turns.map((turn) => turn.kind);
  expect(kinds).toEqual(expect.arrayContaining(['question', 'failed', 'look', 'merge', 'worktree_kept']));
  expect(shown('paused').turns.map((turn) => turn.kind)).toContain('paused');
  expect(shown('problems').turns.map((turn) => turn.kind)).toContain('problem');
});

test('a milestone with an issue missing can be accepted as it is', () => {
  const state = shown('partial');
  const [open] = state.projects[0].milestones;
  expect(state.turns.map((turn) => [turn.kind, turn.subject.kind])).toEqual([
    ['question', 'issue'],
    ['look', 'milestone'],
  ]);
  expect(open.actions).toContain('land_anyway');
  expect(open.actions).not.toContain('merge');
  expect(open.own?.actions).toContain('land_anyway');
});

test('the quiet scenes ask nothing', () => {
  for (const name of ['welcome', 'first', 'evening', 'quiet', 'limit', 'finishing']) expect(shown(name).turns, name).toEqual([]);
});
