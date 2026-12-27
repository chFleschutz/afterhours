import { capital, count, every, numbers, plural, prSize, sentence, stepName } from './format';
import type { Action } from './types/Action';
import type { Activity } from './types/Activity';
import type { Decision } from './types/Decision';
import type { Fix } from './types/Fix';
import type { IssueRow } from './types/IssueRow';
import type { Milestone } from './types/Milestone';
import type { Moment } from './types/Moment';
import type { Pr } from './types/Pr';
import type { Problem } from './types/Problem';
import type { Project } from './types/Project';
import type { Status } from './types/Status';
import type { TurnKind } from './types/TurnKind';
import type { Work } from './types/Work';

// The words for what the app says is so. Nothing here decides anything: states, reasons and
// actions come from the app.

/** A piece of a line; `you` is what waits for the owner. */
export type Part = { text: string; tone?: 'strong' | 'you' | 'bad' };

/** Amber is the owner's, blue the machine's, red failed, green is done; `hold` needs a decision first. */
export type Tone = 'in' | 'ask' | 'fail' | 'work' | 'hold' | 'plain';

const TONES: Record<Status, Tone> = {
  working: 'work',
  question: 'ask',
  look: 'ask',
  ready: 'ask',
  failed: 'fail',
  landed: 'in',
  decision: 'hold',
  stopped: 'hold',
  skipped: 'hold',
  next: 'plain',
  waiting: 'plain',
  idle: 'plain',
};

export function toneOf(status: Status): Tone {
  return TONES[status] ?? 'plain';
}

/** The issues as a bar that fills from the left. */
export function filled(issues: IssueRow[]): IssueRow[] {
  const landed = issues.filter((issue) => issue.status === 'landed');
  return [...landed, ...issues.filter((issue) => issue.status !== 'landed')];
}

/** What stands behind an issue in a list. */
export function rowWord(row: IssueRow): Part {
  switch (row.status) {
    case 'working':
      return { text: row.step ? stepName(row.step) : 'Working' };
    case 'question':
      return { text: 'Asks you', tone: 'you' };
    case 'failed':
      return { text: 'Failed', tone: 'bad' };
    case 'look':
      return { text: 'Needs a look', tone: 'you' };
    case 'ready':
      return { text: 'Merge', tone: 'you' };
    case 'landed':
      return { text: 'Done' };
    case 'decision':
      // Not amber: nothing waits for it before the owner runs the issue.
      return { text: 'Needs a decision' };
    case 'next':
      return { text: row.reason ?? 'Next' };
    case 'waiting':
      return { text: row.reason ?? 'Waits' };
    case 'idle':
      return { text: row.reason ?? 'Can run' };
    case 'stopped':
      return { text: row.reason ?? 'Stopped by you' };
    case 'skipped':
      return { text: row.reason ?? 'Left out' };
    default:
      return { text: row.reason ?? capital(String(row.status)) };
  }
}

export const TURN: Record<TurnKind, string> = {
  question: 'Question',
  failed: 'Failed',
  look: 'Look',
  merge: 'Merge',
  paused: 'Paused',
  problem: 'Problem',
  worktree_kept: 'Left over',
};

/** Whether the milestone is switched on and not through yet. */
export function isOn(milestone: Milestone): boolean {
  return milestone.phase === 'working' || milestone.phase === 'finishing';
}

/** Nothing starts, goes on or lands before the owner resumes the project. */
export function rests(activity: Activity): boolean {
  return activity === 'paused' || activity === 'pausing';
}

/** Ends a sentence about work that goes on: in a paused project it does so only later. */
export function onceResumed(project: Project): string {
  return rests(project.activity) ? ` once you resume ${project.name}` : '';
}

/** What Run did for a milestone. It lets a paused project go on, too. */
export function milestoneRuns(milestone: Milestone, project: Project): string {
  const works = `${project.name} works again`;
  if (isOn(milestone)) return `${works}.`;
  const name = milestone.code ?? milestone.name;
  return `${name} runs${rests(project.activity) ? ` and ${works}` : ''}. You can close the window, the work goes on.`;
}

/** Said when the owner takes a milestone's pull request though issues are missing. */
export function takenAsItIs(name: string, project: Project): string {
  return `${name} is accepted as it is. Its checks run${onceResumed(project)}, then it is your turn to merge.`;
}

/** The same as `milestoneRuns` for an issue by itself. One that waits for another only starts after that. */
export function issueRuns(row: IssueRow, project: Project): string {
  const runs = row.reason
    ? `#${row.number} is on. ${sentence(row.reason)} Then it starts by itself.`
    : `#${row.number} runs by itself and gets its own pull request.`;
  return rests(project.activity) ? `${runs} ${project.name} works again.` : runs;
}

/** Said of an issue that may run from now on. In a milestone that is on it starts by itself. */
export function isFree(name: string, milestone: Milestone | null, project: Project): string {
  const later = milestone && isOn(milestone) ? onceResumed(project) : '';
  return `${name} can run${later || ' now'}.`;
}

/** Where a milestone is, in plain words. */
export function phaseLine(milestone: Milestone, activity: Activity): Part[] {
  const { landed, total, issues, own, pr } = milestone;
  const on = isOn(milestone);
  const rows = own ? [...issues, own] : issues;
  const working = rows.filter((row) => row.status === 'working').length;
  const inside = `${landed} of ${total} done`;
  const all =
    landed < total
      ? `${landed} of ${total} issues ${landed === 1 ? 'is' : 'are'} done.`
      : total === 1
        ? 'Its one issue is done.'
        : `${total > 0 ? every(total) : 'All'} issues are done.`;
  const pieces: Part[] = [];
  const say = (text: string, tone?: Part['tone']) => pieces.push({ text, tone });

  switch (milestone.phase) {
    case 'working':
    case 'pausing':
      if (activity === 'paused' && on) {
        say('Paused.', 'strong');
        say(` ${inside}`);
      } else if (!on || activity === 'pausing') {
        say('Pausing.', 'strong');
        say(` ${working > 0 ? `${working} still ${working === 1 ? 'runs and finishes' : 'run and finish'} first, ` : ''}${inside}`);
      } else {
        say(working > 0 ? `${count(working)} working` : 'Nothing runs right now', 'strong');
        say(`, ${inside}`);
      }
      const waiting = waits(rows);
      for (const part of waiting) {
        say(', ');
        say(part.text, part.tone);
      }
      say('.');
      if (!on || rests(activity)) break;
      // As long as something can go on, the PR does not wait for the owner's answers.
      if (waiting.length > 0 && (working > 0 || milestone.can_run > 0)) say(' The rest goes on, and you get one pull request.');
      else say(' You get one pull request when all are done.');
      break;
    case 'finishing':
      say(landed >= total ? all : `${all} The rest needs you.`, 'strong');
      if (pr?.conflicts && own && (own.status === 'next' || own.status === 'working')) {
        // It was ready until something else went into the default branch.
        say(` Its pull request conflicts with ${pr.into} now. A session solves that and tests it again.`);
      } else if (own && toneOf(own.status) !== 'work') {
        say(' Its pull request ');
        const word = { question: 'asks you something', failed: 'failed', look: 'needs a look' } as Partial<Record<Status, string>>;
        if (own.status in word) say(word[own.status]!, own.status === 'failed' ? 'bad' : 'you');
        else say(own.reason ? `waits: ${own.reason}` : 'gets its last tests next');
        say('.');
      } else if (own) {
        say(' The last tests run on its pull request.');
      } else {
        // Nothing of them began: they may wait for a place on the PC for hours.
        say(rests(activity) ? ' Paused before the last tests.' : ' The last tests come next.');
      }
      break;
    case 'ready':
      say(all, 'strong');
      for (const [index, part] of leftOut(issues).entries()) {
        say(index === 0 ? ' Not in it: ' : ', ');
        say(part.text, part.tone);
      }
      if (leftOut(issues).length > 0) say('.');
      if (pr) pieces.push(...prLine(pr));
      break;
    case 'merged':
      say(`Merged into ${pr?.into ?? 'the default branch'}.`, 'strong');
      say(total > landed ? ` ${plural(total - landed, 'issue is', 'issues are')} still open.` : ' Its issues are closed.');
      break;
    default: {
      if (landed > 0) say(`${all} `);
      if (milestone.refused !== null) {
        say(`It cannot run: ${sentence(milestone.refused)}`, 'strong');
        break;
      }
      const left = total - landed;
      const able = milestone.can_run;
      if (landed > 0 && left === 0) {
        say('Only the last tests are left.', 'strong');
        say(' You get one pull request after them.');
        break;
      }
      if (able >= left && left > 0) say(left === 1 ? '1 issue can run.' : `${every(left)} can run.`, 'strong');
      else say(able > 0 ? `${able} of ${left} can run.` : 'Nothing can run yet.', 'strong');
      const number = (status: Status) => issues.filter((row) => row.status === status).length;
      const rest = asking(issues);
      const [ready, stopped, alone] = [number('ready'), number('stopped'), number('working')];
      if (ready > 0) rest.push({ text: `${ready} ${ready === 1 ? 'waits' : 'wait'} for your merge`, tone: 'you' });
      if (stopped > 0) rest.push({ text: `${stopped} ${stopped === 1 ? 'was' : 'were'} stopped by you` });
      if (milestone.need_decision > 0) rest.push({ text: `${milestone.need_decision} ${milestone.need_decision === 1 ? 'needs' : 'need'} a decision from you first` });
      if (milestone.yours > 0) rest.push({ text: `${milestone.yours} ${milestone.yours === 1 ? 'is' : 'are'} assigned to you` });
      // An issue of a milestone that is off can run by itself.
      if (alone > 0) rest.push({ text: `${alone} ${alone === 1 ? 'runs' : 'run'} already` });
      const named = number('question') + number('look') + number('failed') + ready + stopped + alone;
      const others = left - able - milestone.need_decision - milestone.yours - named;
      if (others > 0) rest.push({ text: `${others} ${others === 1 ? 'waits' : 'wait'} for something else` });
      if (rest.length === 0) say(' They become one pull request that you merge.');
      for (const [index, part] of rest.entries()) {
        say(index === 0 ? ' ' : ', ');
        say(part.text, part.tone);
      }
      if (rest.length > 0) say('.');
    }
  }
  return pieces;
}

/** What the milestone's page says about its own work when that does not go on by itself, and the button to it. */
export function ownWord(own: IssueRow): { text: string; tone: Part['tone']; button: string } | null {
  switch (own.status) {
    case 'question':
      return { text: 'The session on its pull request asks you something.', tone: 'you', button: 'Read and answer' };
    case 'look':
      return { text: 'Its pull request needs a look from you.', tone: 'you', button: 'Look at it' };
    case 'failed':
      return { text: 'The work on its pull request failed.', tone: 'bad', button: 'See what failed' };
    case 'decision':
      return { text: 'Its pull request needs a decision from you.', tone: 'you', button: 'Decide it' };
    case 'stopped':
      return { text: 'You stopped the work on its pull request.', tone: undefined, button: 'Go on with it' };
    default:
      return null;
  }
}

/** `1 asks you` and `1 failed`: what a session left for the owner. */
function asking(rows: IssueRow[]): Part[] {
  const number = (of: Status) => rows.filter((row) => row.status === of).length;
  const [asks, looks, failed] = [number('question'), number('look'), number('failed')];
  const parts: Part[] = [];
  if (asks > 0) parts.push({ text: `${asks} ${asks === 1 ? 'asks' : 'ask'} you`, tone: 'you' });
  if (looks > 0) parts.push({ text: `${looks} ${looks === 1 ? 'needs' : 'need'} a look`, tone: 'you' });
  if (failed > 0) parts.push({ text: `${failed} failed`, tone: 'bad' });
  return parts;
}

/** The same with what needs a decision before it can run. */
function waits(rows: IssueRow[]): Part[] {
  const decide = rows.filter((row) => row.status === 'decision').length;
  return decide > 0 ? [...asking(rows), { text: `${decide} ${decide === 1 ? 'needs' : 'need'} a decision` }] : asking(rows);
}

/** The same with what waits for an issue that is not done, such as one of another milestone. */
function leftOut(rows: IssueRow[]): Part[] {
  const others = rows.filter((row) => row.status === 'waiting' || (row.status === 'idle' && row.reason !== null)).length;
  return others > 0 ? [...waits(rows), { text: `${others} ${others === 1 ? 'waits' : 'wait'} for something else` }] : waits(rows);
}

/** What the owner should know about a PR before the merge, after `All 10 issues are done.` */
export function prLine(pr: Pr): Part[] {
  const pieces: Part[] = [{ text: ' ' }];
  if (pr.conflicts) pieces.push({ text: `Conflicts with ${pr.into}.`, tone: 'bad' }, { text: ' ' });
  const checks = checksWord(pr);
  pieces.push({ text: `${checks.text}.`, tone: checks.tone }, { text: ' ' });
  if (pr.open_threads > 0) {
    pieces.push({ text: `${plural(pr.open_threads, 'review comment is', 'review comments are')} open.`, tone: 'you' }, { text: ' ' });
  }
  pieces.push({ text: `${prSize(pr)}.` });
  return pieces;
}

export function checksWord(pr: Pr): Part {
  switch (pr.checks) {
    case 'passed':
      return { text: 'Checks passed' };
    case 'failed':
      return { text: 'Checks failed', tone: 'bad' };
    case 'running':
      return { text: 'Checks are running' };
    default:
      return { text: 'No checks' };
  }
}

/** Why an issue is where it is, and what happens next. */
export function statusLine(row: IssueRow, milestone: Milestone | null, activity: Activity): string {
  const reason = row.reason ? sentence(row.reason) : '';
  const name = milestone ? (milestone.code ?? milestone.name) : '';
  switch (row.status) {
    case 'next':
      return reason || 'Starts when a place is free.';
    case 'waiting':
      return `${reason || 'Waits.'} ${rests(activity) ? 'Nothing starts while the project is paused.' : 'It starts by itself after that.'}`;
    case 'idle':
      return reason || (milestone ? `Ready. It starts when you run ${name}.` : 'Ready to run. It gets its own pull request.');
    case 'decision':
      return 'Claude does not start this one before you decide something. The question is on GitHub. Write your decision below, then it can run.';
    case 'stopped':
      return `${reason || 'Stopped by you.'} Its work is kept.`;
    case 'skipped':
      return reason || 'Claude leaves this one out.';
    case 'landed':
      if (milestone?.phase === 'merged') return `Done: merged into ${milestone.pr?.into ?? 'the default branch'}.`;
      return `Done: reviewed and merged into the branch of ${name || 'the milestone'}. The issue closes when you merge the milestone.`;
    default:
      return reason;
  }
}

/** The one box under the pane. */
export type Box = {
  placeholder: string;
  /** What Ctrl+Enter does. */
  send: string;
  /** Lets the work go on; else it only writes to the session. */
  goesOn: boolean;
  /** Whether it does nothing without words. */
  needsText: boolean;
  /** Amber when it settles a turn, `late` once there is text, because Merge would settle it, too. */
  amber: 'yes' | 'late' | 'no';
  /** Ctrl+Shift+Enter asks without letting the work go on. */
  asks: boolean;
  /** The work waits for these words: the box is large, and the cursor goes into it by itself. */
  waits: boolean;
};

/** The box an issue's or milestone's actions ask for; `null` when there is nothing to write to. */
export function boxOf(actions: Action[], status: Status | null): Box | null {
  const has = (action: Action) => actions.includes(action);
  const asks = has('ask');
  if (has('request_changes')) {
    return { placeholder: 'What should change?', send: 'Request changes', goesOn: true, needsText: true, amber: 'late', asks, waits: false };
  }
  if (has('decide')) {
    return { placeholder: 'Your decision', send: 'Save the decision', goesOn: true, needsText: true, amber: 'no', asks, waits: true };
  }
  if (has('continue')) {
    const base = { send: 'Continue', goesOn: true, asks, waits: true };
    if (status === 'question') return { ...base, placeholder: 'Your answer', needsText: true, amber: 'yes' };
    if (status === 'look') return { ...base, placeholder: 'What should it do about it?', needsText: false, amber: 'yes' };
    if (status === 'failed') return { ...base, placeholder: 'Anything it should do differently?', needsText: false, amber: 'yes' };
    if (status === 'decision') return { ...base, placeholder: 'Your decision', needsText: true, amber: 'no' };
    return { ...base, placeholder: 'Anything it should do differently?', needsText: false, amber: 'no', waits: false };
  }
  const only = { goesOn: false, needsText: true, amber: 'no', asks: false, waits: false } as const;
  if (has('tell')) return { ...only, placeholder: 'Tell it something', send: 'Send' };
  if (asks) return { ...only, placeholder: 'Ask its session', send: 'Ask' };
  return null;
}

export const FIX: Record<Fix, string> = {
  sign_in_github: 'Sign in to GitHub',
  sign_in_claude: 'Sign in to Claude',
  choose_folder: 'Choose the folder',
  retry: 'Try again',
};

/** What ends when the owner closes the project while `running` sessions of it work; `null` when nothing does. */
export function closing(project: Project, running: number): string | null {
  const rows = [...project.milestones.flatMap((milestone) => [...milestone.issues, ...(milestone.own ? [milestone.own] : [])]), ...project.loose];
  const answers = rows.filter((row) => row.talk !== null && !row.talk.terminal).length;
  const said = [];
  if (running > 0) said.push(`${running === 1 ? '1 session stops now and goes on' : `${running} sessions stop now and go on`} when you open the project again.`);
  if (answers > 0) said.push(answers === 1 ? '1 session answers you now and will not finish that.' : `${answers} sessions answer you now and will not finish that.`);
  return said.length > 0 ? said.join(' ') : null;
}

/** What a project says beside its name in the list; `working` is what runs in all of them. */
export function projectWord(project: Project, working: Work[]): string {
  const problem = project.problems[0];
  if (problem) return problem.kind === 'offline' ? 'Offline' : 'Stuck';
  const runs = working.some((work) => work.project === project.id);
  return { off: '', working: runs ? 'Working' : 'Waits', pausing: 'Pausing', paused: 'Paused' }[project.activity] ?? '';
}

/** What keeps a project from going on, the PC's Claude problem included, each kind once. */
export function problemsOf(project: Project, claude: Problem | null): Problem[] {
  const all = claude ? [claude, ...project.problems] : project.problems;
  return all.filter((problem, index) => all.findIndex((other) => other.kind === problem.kind) === index);
}

/**
 * One line of a milestone's history. The starts of one minute share a line, and a start says
 * nothing any more once the list tells how that issue went on.
 */
export type Line = { at: number; text: string; issues: number[]; size: [number, number] | null };

export function lines(history: Moment[], own: number | null): Line[] {
  const found: (Line & { kind: string })[] = [];
  for (const [index, { at, kind, issue, size }] of history.entries()) {
    if (kind === 'started' && issue !== null && issue !== own && history.slice(index + 1).some((later) => later.issue === issue)) continue;
    const last = found.at(-1);
    if (kind === 'started' && issue !== null && issue !== own && last?.kind === kind && last.issues.length > 0 && at - last.at < 60) {
      last.issues.push(issue);
      last.text = `${numbers(last.issues)} started`;
      continue;
    }
    const isOwn = issue === null || issue === own;
    found.push({ at, kind, issues: issue === null ? [] : [issue], size: size ?? null, text: moment(kind, isOwn, issue) });
  }
  return found.map(({ at, text, issues, size }) => ({ at, text, issues, size }));
}

function moment(kind: Moment['kind'], own: boolean, issue: number | null): string {
  const name = own ? 'The pull request' : `#${issue}`;
  switch (kind) {
    case 'started':
      return own ? (issue === null ? 'Started' : 'The last tests started') : `${name} started`;
    case 'landed':
      return own ? 'An issue is done' : `${name} is done`;
    case 'asked':
      return `${name} asked you something`;
    case 'failed':
      return `${name} failed`;
    case 'stopped':
      return own ? 'Stopped by you' : `You stopped ${name}`;
    case 'ready':
      return own ? 'Ready for your merge' : `${name} was ready for your merge`;
    case 'merged':
      return own ? 'Merged' : `${name} was merged`;
    default:
      return `${capital(String(kind))} ${issue === null ? '' : `#${issue}`}`.trim();
  }
}

/** What sessions decided: from the milestone's PR, before there is one from its issues' PRs. */
export function decisions(milestone: Milestone): Decision[] {
  if (milestone.pr && milestone.pr.decided.length > 0) return milestone.pr.decided;
  return milestone.issues.flatMap((row) =>
    row.status === 'landed' ? (row.pr?.decided ?? []).map((decision) => ({ ...decision, issue: decision.issue ?? row.number })) : [],
  );
}
