import { expect, test } from 'vitest';
import { pr, row } from './scenes';
import { firstTab, runKey, spent, tabs } from './steps';
import type { Step } from './types/Step';
import type { StepView } from './types/StepView';

function run(step: Step, attempt = 1, over: Partial<StepView> = {}): StepView {
  return { step, attempt, started_at: 100, ended_at: 160, outcome: 'done', transcript: `${step}-${attempt}.jsonl`, note: null, ...over };
}

test('steps that are not reached yet show, too', () => {
  expect(tabs([run('implement')], false).map(({ step, runs }) => [step, runs.length])).toEqual([
    ['implement', 1],
    ['review', 0],
    ['ci', 0],
  ]);
});

test("a milestone's own work begins with its last tests and shows what else it did", () => {
  const steps = [run('finish'), run('ci'), run('finish', 2), run('review')];
  expect(tabs(steps, true).map(({ step, runs }) => [step, runs.length])).toEqual([
    ['finish', 2],
    ['ci', 1],
    ['review', 1],
  ]);
});

test('the gate of a milestone comes before its checks', () => {
  const kinds = (steps: StepView[]) => tabs(steps, true).map(({ step }) => step);
  expect(kinds([run('finish'), run('ci'), run('gate')])).toEqual(['finish', 'gate', 'ci']);
  expect(kinds([run('finish')])).toEqual(['finish', 'ci']);
});

test('the runs of a step are added up, one that runs up to now', () => {
  expect(spent([run('ci'), run('ci', 2, { started_at: 200, ended_at: null })], 230)).toBe(90);
  expect(spent([run('ci', 1, { started_at: 200, ended_at: null })], 190)).toBe(0);
});

test('an issue opens with its last step', () => {
  expect(firstTab({ ...row(1), status: 'question', steps: [run('implement'), run('review')] })).toBe('review-1');
  expect(firstTab(row(1))).toBeNull();
});

test('an issue that waits for a merge or a look opens with its pull request', () => {
  const steps = [run('implement'), run('ci')];
  expect(firstTab({ ...row(1), status: 'ready', steps, pr: pr(9) })).toBe('pr');
  expect(firstTab({ ...row(1), status: 'look', steps, pr: pr(9) })).toBe('pr');
  expect(firstTab({ ...row(1), status: 'failed', steps, pr: pr(9) })).toBe('ci-1');
});

test('the session that answers comes first', () => {
  const steps = [run('implement'), run('review')];
  const talk = { transcript: 'implement-1.jsonl', since: 0, terminal: false };
  expect(firstTab({ ...row(1), status: 'ready', steps, pr: pr(9), talk })).toBe(runKey(steps[0]));
});
