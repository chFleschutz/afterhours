import { expect, test } from 'vitest';
import { milestone, pr, project, row } from './scenes';
import type { Action } from './types/Action';
import type { IssueRow } from './types/IssueRow';
import type { Moment } from './types/Moment';
import type { Problem } from './types/Problem';
import type { Status } from './types/Status';
import type { Work } from './types/Work';
import {
  boxOf,
  closing,
  decisions,
  filled,
  isFree,
  issueRuns,
  lines,
  milestoneRuns,
  onceResumed,
  ownWord,
  phaseLine,
  takenAsItIs,
  problemsOf,
  projectWord,
  rowWord,
  statusLine,
  toneOf,
  type Part,
} from './words';

const text = (parts: Part[]) => parts.map((part) => part.text).join('');
const amber = (parts: Part[]) => parts.filter((part) => part.tone === 'you').map((part) => part.text);
const is = (number: number, status: Status, over: Partial<IssueRow> = {}): IssueRow => ({ ...row(number), status, ...over });

test('a milestone that is not on says what can run', () => {
  const issues = [is(1, 'idle'), is(2, 'decision'), is(3, 'decision')];
  expect(text(phaseLine(milestone('M1: A', issues, { total: 3, can_run: 3 }), 'off'))).toBe(
    'All 3 can run. They become one pull request that you merge.',
  );
  expect(text(phaseLine(milestone('M1: A', [is(1, 'idle'), is(2, 'idle')], { total: 2, can_run: 2 }), 'off'))).toBe(
    'Both can run. They become one pull request that you merge.',
  );
  expect(text(phaseLine(milestone('M1: A', issues, { total: 3, can_run: 1, need_decision: 2 }), 'off'))).toBe(
    '1 of 3 can run. 2 need a decision from you first.',
  );
  expect(text(phaseLine(milestone('M1: A', issues, { total: 3, can_run: 0, need_decision: 1 }), 'off'))).toBe(
    'Nothing can run yet. 1 needs a decision from you first, 2 wait for something else.',
  );
});

test('what the owner took themselves does not wait for something else', () => {
  const some = milestone('M1: A', [], { total: 4, can_run: 1, need_decision: 0, yours: 2 });
  expect(text(phaseLine(some, 'off'))).toBe('1 of 4 can run. 2 are assigned to you, 1 waits for something else.');
  const all = milestone('M1: A', [], { total: 1, yours: 1 });
  expect(text(phaseLine(all, 'off'))).toBe('Nothing can run yet. 1 is assigned to you.');
});

test('a milestone that is off names what waits for the owner in it', () => {
  const issues = [is(1, 'landed'), is(2, 'question'), is(3, 'failed'), is(4, 'stopped'), is(5, 'idle'), is(6, 'look'), is(7, 'ready'), is(8, 'working'), is(9, 'skipped')];
  const line = phaseLine(milestone('M1: A', issues, { total: 9, landed: 1, can_run: 1 }), 'off');
  expect(text(line)).toBe(
    '1 of 9 issues is done. 1 of 8 can run. 1 asks you, 1 needs a look, 1 failed, 1 waits for your merge, 1 was stopped by you, 1 runs already, 1 waits for something else.',
  );
  expect(amber(line)).toEqual(['1 asks you', '1 needs a look', '1 waits for your merge']);
});

test('a milestone that is off with all issues in still has its last tests to run', () => {
  const all = milestone('M1: A', [is(1, 'landed'), is(2, 'landed')], { total: 2, landed: 2, actions: ['run', 'discard'] });
  expect(text(phaseLine(all, 'off'))).toBe('Both issues are done. Only the last tests are left. You get one pull request after them.');
});

test('a merged milestone promises nothing about its folders, one may be kept', () => {
  const merged = milestone('M1: A', [], { phase: 'merged', total: 2, landed: 2, pr: pr(9) });
  expect(text(phaseLine(merged, 'off'))).toBe('Merged into main. Its issues are closed.');
});

test('a milestone that cannot run says why and nothing else', () => {
  expect(text(phaseLine(milestone('M1: A', [is(1, 'idle')], { total: 1, can_run: 1, refused: '#9 is open' }), 'off'))).toBe('It cannot run: #9 is open.');
});

test('a milestone at work names in amber only what waits for the owner', () => {
  const issues = [is(1, 'landed'), is(2, 'question'), is(3, 'working'), is(4, 'failed'), is(5, 'decision')];
  const line = phaseLine(milestone('M1: A', issues, { phase: 'working', total: 5, landed: 1 }), 'working');
  expect(text(line)).toBe('1 working, 1 of 5 done, 1 asks you, 1 failed, 1 needs a decision. The rest goes on, and you get one pull request.');
  expect(amber(line)).toEqual(['1 asks you']);
});

test('a milestone in which only the owner can go on does not say that the rest goes on', () => {
  const line = (issues: IssueRow[], can_run = 0) => text(phaseLine(milestone('M1: A', issues, { phase: 'working', total: issues.length, can_run }), 'working'));
  expect(line([is(1, 'question')])).toBe('Nothing runs right now, 0 of 1 done, 1 asks you. You get one pull request when all are done.');
  expect(line([is(1, 'failed'), is(2, 'waiting')])).toBe('Nothing runs right now, 0 of 2 done, 1 failed. You get one pull request when all are done.');
  // The other one waits for a place.
  expect(line([is(1, 'question'), is(2, 'next')], 1)).toBe('Nothing runs right now, 0 of 2 done, 1 asks you. The rest goes on, and you get one pull request.');
});

test('a milestone that was ready says why it works again', () => {
  const one = milestone('M1: A', [is(1, 'landed')], { phase: 'finishing', total: 1, landed: 1, pr: pr(9, { conflicts: true }) });
  for (const status of ['next', 'working'] as const) {
    expect(text(phaseLine({ ...one, own: is(9, status) }, 'working'))).toBe(
      'Its one issue is done. Its pull request conflicts with main now. A session solves that and tests it again.',
    );
  }
  expect(text(phaseLine({ ...one, own: is(9, 'question') }, 'working'))).toBe('Its one issue is done. Its pull request asks you something.');
});

test('a pause is said before anything else', () => {
  const one = milestone('M1: A', [is(1, 'working'), is(2, 'next')], { phase: 'working', total: 2 });
  expect(text(phaseLine(one, 'pausing'))).toBe('Pausing. 1 still runs and finishes first, 0 of 2 done.');
  expect(text(phaseLine(one, 'paused'))).toBe('Paused. 0 of 2 done.');
  expect(text(phaseLine({ ...one, phase: 'pausing' }, 'working'))).toBe('Pausing. 1 still runs and finishes first, 0 of 2 done.');
});

test('the last tests say when they need the owner', () => {
  const one = milestone('M1: A', [is(1, 'landed')], { phase: 'finishing', total: 1, landed: 1, own: is(9, 'working') });
  expect(text(phaseLine(one, 'working'))).toBe('Its one issue is done. The last tests run on its pull request.');
  const asks = phaseLine({ ...one, own: is(9, 'question') }, 'working');
  expect(text(asks)).toBe('Its one issue is done. Its pull request asks you something.');
  expect(amber(asks)).toEqual(['asks you something']);
});

test('the last tests run only once they began', () => {
  const one = milestone('M1: A', [is(1, 'landed')], { phase: 'finishing', total: 1, landed: 1, own: null });
  expect(text(phaseLine(one, 'working'))).toBe('Its one issue is done. The last tests come next.');
  for (const activity of ['paused', 'pausing'] as const) {
    expect(text(phaseLine(one, activity))).toBe('Its one issue is done. Paused before the last tests.');
  }
});

test('a milestone that is ready says what the owner should know before the merge', () => {
  const ready = milestone('M1: A', [], { phase: 'ready', total: 10, landed: 10, pr: pr(9, { files: 85, added: 9715, removed: 460 }) });
  expect(text(phaseLine(ready, 'off'))).toBe('All 10 issues are done. Checks passed. 85 files, +9,715 −460.');
  const worse = phaseLine({ ...ready, landed: 8, pr: pr(9, { conflicts: true, checks: 'none', open_threads: 1 }) }, 'off');
  expect(text(worse)).toBe('8 of 10 issues are done. Conflicts with main. No checks. 1 review comment is open. 7 files, +214 −38.');
});

test('a milestone that is ready says why some of its issues are not in it', () => {
  const blocked = { reason: 'Waits for #20, which is not switched on' };
  const issues = [is(1, 'landed'), is(2, 'failed'), is(3, 'waiting', blocked), is(4, 'idle', blocked), is(5, 'decision')];
  const line = (rows: IssueRow[]) => text(phaseLine(milestone('M1: A', rows, { phase: 'ready', total: rows.length, landed: 1, pr: pr(9) }), 'working'));
  expect(line(issues)).toBe(
    '1 of 5 issues is done. Not in it: 1 failed, 1 needs a decision, 2 wait for something else. Checks passed. 7 files, +214 −38.',
  );
  expect(line(issues.slice(0, 2))).toBe('1 of 2 issues is done. Not in it: 1 failed. Checks passed. 7 files, +214 −38.');
});

test('the strip fills from the left', () => {
  expect(filled([is(1, 'working'), is(2, 'landed'), is(3, 'next'), is(4, 'landed')]).map((issue) => issue.number)).toEqual([2, 4, 1, 3]);
});

test('amber is for turns: an issue that needs a decision before a run is not one', () => {
  expect(rowWord(is(1, 'question')).tone).toBe('you');
  expect(rowWord(is(1, 'ready')).tone).toBe('you');
  expect(rowWord(is(1, 'decision')).tone).toBeUndefined();
  expect(boxOf(['decide'], 'decision')?.amber).toBe('no');
});

test('a status this page does not know shows as the app calls it', () => {
  const odd = is(1, 'resting' as Status);
  expect(rowWord(odd)).toEqual({ text: 'Resting' });
  expect(toneOf(odd.status)).toBe('plain');
  expect(statusLine(odd, null, 'off')).toBe('');
});

test('an issue says why it is where it is', () => {
  const one = milestone('M1: A', []);
  const waits = is(1, 'waiting', { reason: 'Waits for #2, same area' });
  expect(statusLine(waits, one, 'working')).toBe('Waits for #2, same area. It starts by itself after that.');
  expect(statusLine(waits, one, 'paused')).toBe('Waits for #2, same area. Nothing starts while the project is paused.');
  expect(statusLine(is(1, 'idle'), one, 'off')).toBe('Ready. It starts when you run M1.');
  expect(statusLine(is(1, 'idle'), null, 'off')).toBe('Ready to run. It gets its own pull request.');
});

test('what is merged with its milestone does not wait for that merge', () => {
  const [own, issue] = [is(9, 'landed'), is(1, 'landed')];
  const open = milestone('M1: A', [issue], { phase: 'working' });
  expect(statusLine(issue, open, 'working')).toBe('Done: reviewed and merged into the branch of M1. The issue closes when you merge the milestone.');
  const merged = milestone('M1: A', [issue], { phase: 'merged', pr: pr(9), own });
  for (const row of [own, issue]) expect(statusLine(row, merged, 'off')).toBe('Done: merged into main.');
});

test('an issue that needs a decision says where the question is and where the answer goes', () => {
  const line = statusLine(is(1, 'decision'), null, 'off');
  expect(line).toContain('The question is on GitHub.');
  expect(line).toContain('Write your decision below');
  // It ran before, and its question was taken off the list: the box asks for the same.
  expect(boxOf(['continue', 'ask'], 'decision')).toMatchObject({ placeholder: 'Your decision', needsText: true });
});

const engine = (activity: 'off' | 'working' | 'pausing' | 'paused') => project('o/engine', 'engine', { activity });

test('in a paused project nothing is said to go on by itself', () => {
  expect(onceResumed(engine('working'))).toBe('');
  expect(onceResumed(engine('paused'))).toBe(' once you resume engine');
  expect(onceResumed(engine('pausing'))).toBe(' once you resume engine');
  expect(takenAsItIs('M1', engine('working'))).toBe('M1 is accepted as it is. Its checks run, then it is your turn to merge.');
  expect(takenAsItIs('M1', engine('paused'))).toBe('M1 is accepted as it is. Its checks run once you resume engine, then it is your turn to merge.');
  const on = milestone('M1: A', [], { phase: 'working' });
  expect(isFree('#1', on, engine('paused'))).toBe('#1 can run once you resume engine.');
  expect(isFree('#1', on, engine('working'))).toBe('#1 can run now.');
  // Run lets the project go on, too.
  expect(isFree('#1', milestone('M1: A', []), engine('paused'))).toBe('#1 can run now.');
});

test('a Run says what it did, also to the project', () => {
  const [off, on] = [milestone('M1: A', []), milestone('M1: A', [], { phase: 'working' })];
  const close = 'You can close the window, the work goes on.';
  expect(milestoneRuns(off, engine('off'))).toBe(`M1 runs. ${close}`);
  expect(milestoneRuns(off, engine('paused'))).toBe(`M1 runs and engine works again. ${close}`);
  expect(milestoneRuns(on, engine('paused'))).toBe('engine works again.');
  expect(issueRuns(is(2, 'idle'), engine('off'))).toBe('#2 runs by itself and gets its own pull request.');
  const blocked = is(2, 'idle', { reason: 'Waits for #1' });
  expect(issueRuns(blocked, engine('off'))).toBe('#2 is on. Waits for #1. Then it starts by itself.');
  expect(issueRuns(blocked, engine('paused'))).toBe('#2 is on. Waits for #1. Then it starts by itself. engine works again.');
});

test("a milestone leads to its own work only when that does not go on by itself", () => {
  const leads = (['question', 'failed', 'look', 'stopped', 'decision'] as Status[]).map((status) => ownWord(is(9, status))?.button);
  expect(leads).toEqual(['Read and answer', 'See what failed', 'Look at it', 'Go on with it', 'Decide it']);
  for (const status of ['working', 'next', 'waiting', 'ready', 'landed'] as Status[]) expect(ownWord(is(9, status)), status).toBeNull();
});

test('the box follows the actions of the app and nothing else', () => {
  expect(boxOf([], 'question')).toBeNull();
  expect(boxOf(['merge', 'stop'], 'ready')).toBeNull();
  expect(boxOf(['continue', 'ask'], 'question')).toMatchObject({ send: 'Continue', goesOn: true, needsText: true, amber: 'yes', asks: true });
  expect(boxOf(['continue'], 'failed')).toMatchObject({ send: 'Continue', needsText: false, asks: false });
  expect(boxOf(['tell', 'stop'], 'working')).toMatchObject({ send: 'Send', goesOn: false });
  expect(boxOf(['ask'], 'landed')).toMatchObject({ send: 'Ask', goesOn: false });
});

test('the cursor goes by itself only where the work waits for words', () => {
  const waits = (actions: Action[], status: Status) => boxOf(actions, status)?.waits;
  expect([waits(['continue'], 'question'), waits(['continue'], 'failed'), waits(['continue'], 'look'), waits(['decide'], 'decision')]).toEqual([true, true, true, true]);
  expect([waits(['request_changes'], 'ready'), waits(['tell'], 'working'), waits(['ask'], 'landed'), waits(['continue'], 'stopped')]).toEqual([false, false, false, false]);
});

test('while Merge can settle a turn, the box is amber only with text in it', () => {
  expect(boxOf(['merge', 'request_changes', 'ask'], 'ready')).toMatchObject({ send: 'Request changes', amber: 'late', needsText: true });
});

const at = (time: number, kind: Moment['kind'], issue: number | null = null, size: Moment['size'] = null): Moment => ({ at: time, kind, issue, size });

test('issues that start together share a line of the history', () => {
  const found = lines([at(0, 'started'), at(5, 'started', 1), at(20, 'started', 2), at(500, 'started', 3)], 90);
  expect(found.map((line) => line.text)).toEqual(['Started', '#1 and #2 started', '#3 started']);
  expect(found[1].issues).toEqual([1, 2]);
});

test('once the history tells how an issue went on, its start is left out', () => {
  const found = lines([at(0, 'started'), at(5, 'started', 1), at(20, 'started', 2), at(900, 'landed', 1, [412, 38]), at(950, 'asked', 2), at(990, 'started', 2)], 90);
  expect(found.map((line) => line.text)).toEqual(['Started', '#1 is done', '#2 asked you something', '#2 started']);
  expect(found[1].size).toEqual([412, 38]);
});

test("the milestone's own work reads as the pull request's", () => {
  const found = lines([at(0, 'started', 90), at(9, 'asked', 90), at(99, 'ready', 90)], 90);
  expect(found.map((line) => line.text)).toEqual(['The last tests started', 'The pull request asked you something', 'Ready for your merge']);
});

test('a moment of a newer app still shows', () => {
  expect(lines([at(0, 'split' as Moment['kind'], 4)], null)[0].text).toBe('Split #4');
});

test("before a milestone has a pull request its issues' decisions show with their numbers", () => {
  const decided = [{ issue: null, text: 'Zero until the first step.', undo: null }];
  const issues = [is(1, 'landed', { pr: pr(11, { decided }) }), is(2, 'working', { pr: pr(12, { decided }) })];
  expect(decisions(milestone('M1: A', issues))).toEqual([{ ...decided[0], issue: 1 }]);
  const own = [{ issue: 2, text: 'Kept.', undo: null }];
  expect(decisions(milestone('M1: A', issues, { pr: pr(9, { decided: own }) }))).toEqual(own);
});

test("Claude's problem stands in every project, each kind once", () => {
  const signedOut: Problem = { kind: 'claude_signed_out', text: 'You are signed out of Claude.', fix: 'sign_in_claude' };
  const offline: Problem = { kind: 'offline', text: 'GitHub cannot be reached.', fix: 'retry' };
  expect(problemsOf(project('a', 'a', { problems: [offline, signedOut] }), signedOut)).toEqual([signedOut, offline]);
  expect(problemsOf(project('a', 'a'), null)).toEqual([]);
  expect(projectWord(project('a', 'a', { problems: [offline], activity: 'working' }), [])).toBe('Offline');
});

test('closing a project asks while a session works or answers', () => {
  const talk = (terminal: boolean) => ({ transcript: 'implement-1.jsonl', since: 0, terminal });
  const answers = is(1, 'failed', { talk: talk(false) });
  const own = is(9, 'ready', { talk: talk(false) });
  expect(closing(project('a', 'a', { loose: [is(1, 'failed', { talk: talk(true) })] }), 0)).toBeNull();
  expect(closing(project('a', 'a'), 2)).toBe('2 sessions stop now and go on when you open the project again.');
  expect(closing(project('a', 'a', { loose: [answers] }), 0)).toBe('1 session answers you now and will not finish that.');
  expect(closing(project('a', 'a', { loose: [answers], milestones: [milestone('M1: A', [], { own })] }), 1)).toBe(
    '1 session stops now and goes on when you open the project again. 2 sessions answer you now and will not finish that.',
  );
});

test('a project works only while something of it runs', () => {
  const work = (id: string): Work => ({ project: id, subject: { kind: 'issue', id: 1 }, title: '', step: 'review', since: 0, now: null });
  const word = (activity: 'off' | 'working' | 'pausing', working: Work[]) => projectWord(project('a', 'a', { activity }), working);
  expect(word('working', [work('b'), work('a')])).toBe('Working');
  expect(word('working', [work('b')])).toBe('Waits');
  expect(word('pausing', [])).toBe('Pausing');
  expect(word('off', [])).toBe('');
});
