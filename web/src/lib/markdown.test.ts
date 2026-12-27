import { expect, test } from 'vitest';
import { inline, parse, type Block } from './markdown';

const kinds = (blocks: Block[]) => blocks.map((block) => block.kind);

test('a table becomes a table with its alignment', () => {
  const [table] = parse('| Scene | Today | Then |\n|---|---:|:-:|\n| `a.scene` | 4.1 ms | 1.2 ms |\n| b | 38 ms |');
  expect(table).toEqual({
    kind: 'table',
    head: ['Scene', 'Today', 'Then'],
    align: ['left', 'right', 'center'],
    rows: [
      ['`a.scene`', '4.1 ms', '1.2 ms'],
      ['b', '38 ms', ''],
    ],
  });
});

test('a table may leave out the last bar of its lines', () => {
  const [table] = parse('| a | b\n| --- | ---\n| 1 | 2');
  expect(table).toMatchObject({ kind: 'table', head: ['a', 'b'], rows: [['1', '2']] });
});

test('a bar in code or after a backslash does not begin a new cell', () => {
  const [table] = parse('| a | b |\n|---|---|\n| `x | y` | one \\| two |');
  expect(table).toMatchObject({ rows: [['`x | y`', 'one | two']] });
});

test('lines with bars and no rule stay as they were drawn', () => {
  expect(parse('| a | b |\n| c | d |')).toEqual([{ kind: 'code', text: '| a | b |\n| c | d |' }]);
});

test('text around a table keeps its own blocks', () => {
  expect(kinds(parse('Before:\n| a |\n|---|\n| 1 |\nAfter'))).toEqual(['text', 'table', 'text']);
});

test('a numbered list keeps its first number and what stands inside its items', () => {
  const [list] = parse('3. **First**\n   ```\n   code\n   ```\n4. Second\n   goes on');
  expect(list).toMatchObject({ kind: 'list', start: 3 });
  if (list.kind !== 'list') throw new Error('not a list');
  expect(list.items.map(kinds)).toEqual([['text', 'code'], ['text']]);
});

test('comments that GitHub hides are hidden here', () => {
  expect(parse('<!-- afterhours\nquestion -->Which one?')).toEqual([{ kind: 'text', text: 'Which one?' }]);
});

test('an open fence takes the rest', () => {
  expect(parse('```rust\nlet a = 1;\n# not a heading')).toEqual([{ kind: 'code', text: 'let a = 1;\n# not a heading' }]);
});

test('names with underscores and stars in code are no emphasis', () => {
  expect(inline('ground_state and `a*b*c` *really*')).toEqual([
    { kind: 'text', text: 'ground_state and ' },
    { kind: 'code', text: 'a*b*c' },
    { kind: 'text', text: ' ' },
    { kind: 'em', text: 'really' },
  ]);
});

test('a link keeps its address, a bare one leaves the full stop out', () => {
  expect(inline('[PR](https://github.com/a/b/pull/1)')).toEqual([{ kind: 'link', text: 'PR', href: 'https://github.com/a/b/pull/1' }]);
  expect(inline('See https://github.com/a/b.')).toEqual([
    { kind: 'text', text: 'See ' },
    { kind: 'link', text: 'https://github.com/a/b', href: 'https://github.com/a/b' },
    { kind: 'text', text: '.' },
  ]);
});

test('HTML shows as written', () => {
  expect(parse('<img src=x onerror=alert(1)>')).toEqual([{ kind: 'text', text: '<img src=x onerror=alert(1)>' }]);
});
