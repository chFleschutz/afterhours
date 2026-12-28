import { expect, test } from 'vitest';
import { draftKey, Drafts, patterns, settingsKey, typed } from './drafts.svelte';
import type { Place } from './place';

const HOME: Place = { project: 'owner/engine', kind: 'issue', id: 7 };

/** What the page needs of `localStorage`. */
function storage(content: Record<string, string> = {}): Storage {
  return {
    getItem: (key: string) => content[key] ?? null,
    setItem: (key: string, value: string) => void (content[key] = value),
  } as Storage;
}

test('a draft survives a reload', () => {
  const store = storage();
  new Drafts(store).set(draftKey(HOME, 'Which one?'), 'Take 1');
  expect(new Drafts(store).get(draftKey(HOME, 'Which one?'))).toBe('Take 1');
});

test('an answer does not show up under the next question, nor in another project', () => {
  const drafts = new Drafts(storage());
  drafts.set(draftKey(HOME, 'Which one?'), 'Take 1');
  expect(drafts.get(draftKey(HOME, 'And how fast?'))).toBe('');
  expect(drafts.get(draftKey(HOME, null))).toBe('');
  expect(drafts.get(draftKey({ ...HOME, project: 'owner/site' }, 'Which one?'))).toBe('');
});

test('settings that were not saved come back, also a field that was emptied', () => {
  const store = storage();
  const key = settingsKey('owner/engine');
  const text = { prepare: '', implement: '/mine {issue}', gate: 'npm test', checks: '', tests: 'tests/**\n' };
  new Drafts(store).set(key, JSON.stringify(text));
  const after = new Drafts(store);
  expect(typed(after.get(key))).toEqual(text);
  expect(typed(after.get(settingsKey('owner/site')))).toBeNull();
  expect(typed('{"prepare":1}')).toBeNull();
  expect(typed('{"prepare":"npm ci","implement":""}')).toEqual({ prepare: 'npm ci', implement: '', gate: '' });
  expect(typed('{"prepare":"","implement":"","checks":[]}')).toBeNull();
});

test('a list of patterns has one per line', () => {
  expect(patterns(' .github/** \r\n\n tests/a b/*')).toEqual(['.github/**', 'tests/a b/*']);
  expect(patterns('\n ')).toEqual([]);
});

test('a sent text is gone after a reload, too', () => {
  const store = storage();
  const drafts = new Drafts(store);
  drafts.set('a', 'text');
  drafts.set('a', '');
  expect(new Drafts(store).get('a')).toBe('');
});

test('the oldest drafts go first', () => {
  const store = storage();
  const drafts = new Drafts(store);
  for (let index = 0; index < 200; index++) drafts.set(`k${index}`, 'x');
  drafts.set('k0', 'written again');
  drafts.set('one more', 'x');
  const after = new Drafts(store);
  expect(after.get('k0')).toBe('written again');
  expect(after.get('k1')).toBe('');
  expect(after.get('one more')).toBe('x');
});

test('storage that is broken, full or missing loses no text while the page is open', () => {
  expect(new Drafts(storage({ 'afterhours.drafts': '{oops' })).get('a')).toBe('');
  expect(new Drafts(storage({ 'afterhours.drafts': '{"a":7,"b":"x"}' })).get('a')).toBe('');
  const full = { getItem: () => null, setItem: () => { throw new Error('full'); } } as unknown as Storage;
  for (const store of [full, null]) {
    const drafts = new Drafts(store);
    drafts.set('a', 'text');
    expect(drafts.get('a')).toBe('text');
  }
});
