import { render } from 'svelte/server';
import { beforeEach, expect, test } from 'vitest';
import { app } from './app.svelte';
import IssuePane from './IssuePane.svelte';
import OtherPane from './OtherPane.svelte';
import { findIssue, type Place } from './place';
import { milestone, pr, project, row } from './scenes';
import type { AppState } from './types/AppState';
import type { Finding } from './types/Finding';
import type { Project } from './types/Project';
import type { Turn } from './types/Turn';

const about = (over: Partial<Project> = {}) => project('o/engine', 'engine', { repo: 'o/engine', ...over });

const showing = (one: Project, turns: Turn[] = []): AppState => ({
  version: '0.1.0',
  projects: [one],
  turns,
  working: [],
  at_once: 2,
  most_at_once: 4,
  claude: { problem: null, limited_until: null, five_hours: null, week: null, sign_in_ends: null },
  notifications: true,
  paused_together: false,
  left_at: null,
});

beforeEach(() => {
  app.state = null;
});

test('before a merge the page has the words of everything it asks back about', () => {
  const findings: Finding[] = [
    { path: 'src/scroll.ts', by: null, text: 'The old layout is lost.', url: 'https://github.com/o/engine/pull/44#1' },
    { path: null, by: 'eve', text: 'Not before the demo.', url: 'https://github.com/o/engine/pull/44#2' },
  ];
  const ready = pr(44, { findings, open_threads: 3 });
  const alone = about({ loose: [{ ...row(41), status: 'ready', pr: ready, actions: ['merge'] }] });
  const own = { ...row(44), status: 'ready' as const, pr: ready, actions: ['merge' as const] };
  const round = about({ milestones: [milestone('M1: A', [], { phase: 'ready', pr: ready, own })] });
  for (const [one, number] of [
    [alone, 41],
    [round, 44],
  ] as const) {
    app.state = showing(one);
    const { body } = render(IssuePane, { props: { project: one, found: findIssue(one, number)! } });
    for (const said of ['Merge into main', 'src/scroll.ts', 'The old layout is lost.', 'by eve', 'Not before the demo.', '2 more findings']) expect(body).toContain(said);
  }
});

test('what went into the wrong branch leads to GitHub', () => {
  const place: Place = { project: 'o/engine', kind: 'issue', id: 101 };
  const title = "#101 went into main instead of its milestone's branch";
  const state = showing(about(), [{ project: 'o/engine', subject: { kind: 'issue', id: 101 }, kind: 'look', title, since: 1 }]);
  app.state = state;
  const { body } = render(OtherPane, { props: { place, state } });
  expect(body).toContain('went into main');
  expect(body).toContain('href="https://github.com/o/engine/issues/101"');
  expect(body).not.toContain('not on GitHub any more');
});
