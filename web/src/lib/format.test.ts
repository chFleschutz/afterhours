import { expect, test } from 'vitest';
import { asError, clock, day, doing, duration, numbers, opens, plural, references, sentence, size, stepName, took, when } from './format';
import type { Step } from './types/Step';

/** Unix seconds of a local time in December 2026. */
const at = (date: number, hour: number, minute = 0) => new Date(2026, 11, date, hour, minute).getTime() / 1000;

test('a duration names minutes, then hours, then days', () => {
  expect([0, 59, 60, 12 * 60, 60 * 60, 65 * 60, 10.5 * 3600, 47 * 3600, 72 * 3600].map(duration)).toEqual([
    'now',
    'now',
    '1 min',
    '12 min',
    '1 h',
    '1 h 5 min',
    '10 h',
    '47 h',
    '3 d',
  ]);
});

test('a clock that is a little behind shows no negative time', () => {
  expect(duration(-5)).toBe('now');
  expect(took(-5)).toBe('0 s');
});

test('what took less than a minute is counted in seconds', () => {
  expect(took(40)).toBe('40 s');
  expect(took(90)).toBe('1 min');
});

test('a time today stands alone, others name their day', () => {
  const now = at(22, 7, 42);
  expect(clock(at(22, 4, 3))).toBe('04:03');
  expect(when(at(22, 4, 3), now)).toBe('04:03');
  expect(when(at(21, 23, 10), now)).toBe('yesterday, 23:10');
  expect(when(at(23, 1), now)).toBe('tomorrow, 01:00');
  expect(when(at(18, 9, 30), now)).toBe('Fri 18 Dec, 09:30');
  expect(day(at(18, 9, 30))).toBe('Fri 18 Dec');
});

test('numbers have commas and the right plural', () => {
  expect(size(9715, 460)).toBe('+9,715 −460');
  expect(plural(1, 'issue')).toBe('1 issue');
  expect(plural(1200, 'issue')).toBe('1,200 issues');
  expect([[], [7], [7, 9], [7, 9, 12]].map(numbers)).toEqual(['', '#7', '#7 and #9', '#7, #9 and #12']);
});

test('the reasons of the app become sentences', () => {
  expect(sentence('waits for #1043, same area')).toBe('Waits for #1043, same area.');
  expect(sentence('CI is red.')).toBe('CI is red.');
  expect(sentence('')).toBe('');
});

test('a step says what it does, and what it waits for without the step', () => {
  expect(doing('review', 'Edit forces.cppm')).toBe('Review: Edit forces.cppm');
  expect(doing('ci', 'Waits for CI')).toBe('Waits for CI');
  expect(doing('ci', 'Goes into its milestone')).toBe('Goes into its milestone');
  expect(doing('implement', null)).toBe('Implement');
  expect(doing('finish', 'Bash ctest')).toBe('Last tests: Bash ctest');
});

test('a step this page does not know shows under its own name', () => {
  expect(stepName('polish' as Step)).toBe('Polish');
});

test('only pages of GitHub and Claude open', () => {
  expect(opens('https://github.com/a/b/pull/1')).toBe(true);
  expect(opens('https://claude.ai/code')).toBe(true);
  expect(opens('http://github.com/a/b')).toBe(false);
  expect(opens('https://github.com.evil.example/a')).toBe(false);
  expect(opens('https://evil.example/https://github.com/')).toBe(false);
  expect(opens('javascript:alert(1)')).toBe(false);
});

test('the issues a line names are found', () => {
  expect(references('Waits for #1043, same area')).toEqual([
    { text: 'Waits for ', issue: null },
    { text: '#1043', issue: 1043 },
    { text: ', same area', issue: null },
  ]);
  expect(references('Nothing here')).toEqual([{ text: 'Nothing here', issue: null }]);
});

test('an issue of another repository is not taken for the one here with its number', () => {
  for (const line of ['Waits for other/repo#12', 'Waits for other/repo.js#12, other/r-#7']) {
    expect(references(line)).toEqual([{ text: line, issue: null }]);
  }
  expect(references('(#7)')[1]).toEqual({ text: '#7', issue: 7 });
});

test('whatever a command throws becomes words for the owner', () => {
  expect(asError({ kind: 'confirm', text: 'No checks ran.' })).toEqual({ kind: 'confirm', text: 'No checks ran.' });
  expect(asError(new Error('command act not found'))).toEqual({ kind: 'rejected', text: 'Command act not found.' });
  expect(asError('state not managed')).toEqual({ kind: 'rejected', text: 'State not managed.' });
});
