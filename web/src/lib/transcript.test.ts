import { expect, test } from 'vitest';
import { entry } from './scenes';
import { items, short, split, summary, type Item } from './transcript';

const kinds = (all: Item[]) => all.map((item) => item.kind);

test('the tool calls between two messages are one item', () => {
  const all = items([
    entry('say', 'I read the code.'),
    entry('tool', 'Read a.rs'),
    entry('output', 'fn a() (+3 lines)'),
    entry('tool', 'Read b.rs'),
    entry('output', 'fn b()'),
    entry('say', 'Now the change.'),
  ]);
  expect(kinds(all)).toEqual(['say', 'tools', 'say']);
  expect(summary(all)).toBe('2 tool calls, 2 messages');
});

test('a failed call is shown with the call it answers', () => {
  const [tools] = items([
    entry('tool', 'Read a.rs'),
    entry('tool', 'Bash cargo test'),
    entry('output', 'fn a()'),
    entry('error', 'test failed'),
  ]);
  expect(tools).toMatchObject({ failures: [{ call: 'Bash cargo test', text: 'test failed' }] });
});

test('the calls of a sub-agent do not mix with those of its session', () => {
  const [tools] = items([
    entry('tool', 'Agent review the change'),
    entry('tool', 'Read a.rs', true),
    entry('error', 'no such file', true),
    entry('output', 'Nothing found.'),
  ]);
  expect(tools).toMatchObject({ calls: 2, failures: [{ call: 'Read a.rs', text: 'no such file' }] });
});

test('the last words show once, though they come as text and as result', () => {
  const all = items([entry('session', 'session started (opus)'), entry('say', 'Done.'), entry('session', 'session finished'), entry('result', 'Done.')]);
  expect(all).toEqual([{ kind: 'say', text: 'Done.', nested: false }]);
});

test('a result that nobody said before shows', () => {
  expect(items([entry('result', 'Credit balance is too low')])).toEqual([{ kind: 'say', text: 'Credit balance is too low', nested: false }]);
});

test('the end of a session shows only when it is not the usual one', () => {
  expect(items([entry('session', 'session ended: error max turns')])).toEqual([{ kind: 'note', text: 'The session ended: it had no turns left.' }]);
  expect(items([entry('session', 'session ended: something new')])).toEqual([{ kind: 'note', text: 'session ended: something new' }]);
});

test('the lines of a log stay together', () => {
  expect(items([entry('plain', 'npm ci'), entry('plain', 'added 212 packages')])).toEqual([{ kind: 'log', text: 'npm ci\nadded 212 packages' }]);
});

test('the question stands where the session asked it', () => {
  const all = items(
    [entry('say', 'Which  one?\n\n1. A'), entry('owner', 'Why not B?'), entry('say', 'B is slower.')],
    '<!-- afterhours --> Which one?\n1. A\n',
  );
  expect(kinds(all)).toEqual(['question', 'owner', 'say']);
});

test('a question the session did not say itself comes last', () => {
  expect(kinds(items([entry('say', 'I stop here.')], 'Which one?'))).toEqual(['say', 'question']);
  expect(kinds(items([], 'Which one?'))).toEqual(['question']);
});

test('what an entry of a newer app holds shows as text', () => {
  expect(items([{ kind: 'thought' as never, text: 'Hm.', nested: false }])).toEqual([{ kind: 'say', text: 'Hm.', nested: false }]);
});

const long = [entry('say', 'One.'), entry('tool', 'Read a'), entry('say', 'Two.'), entry('tool', 'Read b'), entry('say', 'Three.')];

test('only the last message stays open', () => {
  const { earlier, rest } = split(items(long));
  expect(kinds(earlier)).toEqual(['say', 'tools', 'say', 'tools']);
  expect(rest).toEqual([{ kind: 'say', text: 'Three.', nested: false }]);
});

test('before a question the last words stay open, and all that was said after it', () => {
  const all = items([...long, entry('tool', 'Bash gh issue comment'), entry('say', 'Which one?'), entry('owner', 'Why?'), entry('say', 'Because.')], 'Which one?');
  const { earlier, rest } = split(all);
  expect(earlier).toHaveLength(4);
  expect(kinds(rest)).toEqual(['say', 'tools', 'question', 'owner', 'say']);
});

test('the words of a sub-agent are not the last message', () => {
  const { rest } = split(items([...long, entry('tool', 'Agent look'), entry('say', 'Found it.', true)]));
  expect(rest[0]).toMatchObject({ text: 'Three.' });
});

test('two items are not worth a fold', () => {
  const all = items([entry('say', 'One.'), entry('tool', 'Read a'), entry('say', 'Two.')]);
  expect(split(all)).toEqual({ earlier: [], rest: all });
  expect(split([])).toEqual({ earlier: [], rest: [] });
});

test('a tool call names its file without the folder it works in', () => {
  const checkout = 'C:\\My Repos\\engine';
  expect(short('Read C:\\My Repos\\engine.worktrees\\7-fix\\src\\a.rs', checkout)).toBe('Read src\\a.rs');
  expect(short('Read c:/my repos/engine/src/a.rs', checkout)).toBe('Read src/a.rs');
  expect(short('Bash cat "/c/My Repos/engine.worktrees/7-fix/a.rs"', checkout)).toBe('Bash cat "a.rs"');
  expect(short('Read C:\\My Repos\\engine2\\a.rs', checkout)).toBe('Read C:\\My Repos\\engine2\\a.rs');
  expect(short('Read a.rs', '')).toBe('Read a.rs');
});
