import { capital, plural } from './format';
import type { DashboardState } from './types/DashboardState';
import type { IssueRef } from './types/IssueRef';
import type { MilestoneState } from './types/MilestoneState';
import type { NeedsYouItem } from './types/NeedsYouItem';
import type { NeedsYouKind } from './types/NeedsYouKind';
import type { PrLink } from './types/PrLink';
import type { RunningIssue } from './types/RunningIssue';

/** Where an issue stands, in the order a milestone lists its issues. */
export type Status = 'needs' | 'running' | 'review' | 'next' | 'blocked' | 'skipped' | 'reading' | 'done';

export const statusName: Record<Status, string> = {
  needs: 'Needs you',
  running: 'Running',
  review: 'Your review',
  next: 'Next',
  blocked: 'Blocked',
  skipped: 'Not queued',
  reading: 'Updating',
  done: 'Done',
};

export const needsName: Record<NeedsYouKind, string> = {
  question: 'Asked a question',
  stopped: 'Stopped by you',
  failed: 'Failed',
  paused: 'Pipeline paused',
  comment: 'New comment',
  merge_refused: 'Merge refused',
  worktree_kept: 'Worktree kept',
};

/** The kinds that hold the issue up. The others come on top of where it stands. */
export const holdsUp: NeedsYouKind[] = ['question', 'stopped', 'failed', 'merge_refused'];

/** One issue of a milestone, as its list shows it. */
export interface Row {
  issue: IssueRef;
  status: Status;
  note: string | null;
  /** What else the owner should know, e.g. a new comment. */
  flags: string[];
  /** The issue's place among the ready ones, from 1. */
  place: number | null;
  running: RunningIssue | null;
}

/** Whether the issue is one of the milestone's. */
export function belongs(milestone: MilestoneState, issue: IssueRef): boolean {
  if (issue.milestone !== null) return issue.milestone === milestone.title;
  return lists(milestone, issue.number);
}

/** Whether the last read of the milestone had the issue. */
export function lists(milestone: MilestoneState, number: number): boolean {
  return milestone.open_issues.includes(number) || milestone.done.some((done) => done.number === number);
}

/**
 * Every issue of a queued milestone with its status. `seen` knows the issues of earlier states:
 * for a moment, from its end to the next read of GitHub, an open issue is in no group.
 */
export function rowsOf(
  dash: DashboardState,
  milestone: MilestoneState,
  seen: (number: number) => IssueRef | undefined,
): Row[] {
  const items = dash.needs_you.filter((item) => belongs(milestone, item.issue));
  const rows = new Map<number, Row>();
  /** What an issue needs the owner for besides `kind`. A paused pipeline is not about the issue. */
  const flags = (number: number, kind: NeedsYouKind | null = null) => {
    const others = items.filter(
      (item) => item.issue.number === number && item.kind !== kind && item.kind !== 'paused',
    );
    return [...new Set(others.map((item) => needsName[item.kind]))];
  };
  const add = (status: Status, issue: IssueRef, more: Partial<Row> = {}) => {
    if (rows.has(issue.number)) return;
    rows.set(issue.number, {
      issue,
      status,
      note: note(status, issue.note),
      flags: flags(issue.number),
      place: null,
      running: null,
      ...more,
    });
  };
  const needs = (item: NeedsYouItem) => {
    const { number } = item.issue;
    const pr = item.issue.pr ?? milestone.waiting_for_merge.find((other) => other.number === number)?.pr ?? null;
    add('needs', { ...item.issue, pr }, { note: needsName[item.kind], flags: flags(number, item.kind) });
  };

  const done = new Set(milestone.done.map((issue) => issue.number));
  const runs = new Set(dash.running.map((running) => running.issue.number));
  const listed = items.filter(({ issue }) => !done.has(issue.number) && !runs.has(issue.number));

  // What holds an issue up says more than the group GitHub puts it in.
  listed.filter((item) => holdsUp.includes(item.kind)).forEach(needs);
  for (const running of dash.running) {
    if (belongs(milestone, running.issue)) add('running', running.issue, { running, note: null });
  }
  milestone.waiting_for_merge.forEach((issue) => add('review', issue));
  milestone.ready_next.forEach((issue, index) => add('next', issue, { place: index + 1 }));
  milestone.blocked.forEach((issue) => add('blocked', issue));
  milestone.not_queued.forEach((issue) => add('skipped', issue));
  // An issue the driver lists in "needs you" may be in no group.
  listed.forEach(needs);
  milestone.done.forEach((issue) => add('done', issue));
  for (const number of milestone.open_issues) {
    const issue = seen(number);
    if (issue) add('reading', { ...issue, note: null });
  }

  const order = Object.keys(statusName);
  return [...rows.values()].sort((a, b) => order.indexOf(a.status) - order.indexOf(b.status));
}

function note(status: Status, text: string | null): string | null {
  if (text === null) return null;
  if (status !== 'blocked') return capital(text);
  // The status says "Blocked" already.
  return capital(text.replace(/^blocked by/, 'by').replace('needs-design', 'waits for a decision (needs-design)'));
}

/** What the owner can tell an issue's session, if anything. */
export type Ask = 'question' | 'stopped' | 'failed' | 'review';

export function askOf(dash: DashboardState, number: number): Ask | null {
  if (dash.running.some((running) => running.issue.number === number)) return null;
  const kinds = dash.needs_you.filter((item) => item.issue.number === number).map((item) => item.kind);
  for (const kind of ['question', 'stopped', 'failed'] as const) {
    if (kinds.includes(kind)) return kind;
  }
  const waits = dash.milestones.some((m) => m.waiting_for_merge.some((issue) => issue.number === number));
  return waits ? 'review' : null;
}

/**
 * Whether a ready issue goes on with earlier work because the owner handed it back or answered
 * it. Such an issue starts before the new ones, however many PRs wait for the owner.
 */
export function isBack(issue: IssueRef): boolean {
  return /^(handed back|answered)\b/.test(issue.note ?? '');
}

/** The issues that start next, one for each free place, as the driver chooses them. */
export function upNext(dash: DashboardState): IssueRef[] {
  const queue = dash.milestones.map((milestone) => ({
    held: milestone.hold !== null,
    ready: [...milestone.ready_next],
    running: dash.running.filter((running) => belongs(milestone, running.issue)).length,
  }));
  const starts: IssueRef[] = [];
  while (starts.length + dash.running.length < dash.parallel) {
    const back = queue.filter((milestone) => milestone.ready.length > 0 && isBack(milestone.ready[0]));
    const open = back.length > 0 ? back : queue.filter((milestone) => milestone.ready.length > 0 && !milestone.held);
    if (open.length === 0) break;
    const least = open.reduce((best, other) => (other.running < best.running ? other : best));
    starts.push(...least.ready.splice(0, 1));
    least.running += 1;
  }
  return starts;
}

/** Why a milestone's ready issues wait for the owner's reviews, and what ends that. */
export function holdText(milestone: MilestoneState): string | null {
  if (!milestone.hold) return null;
  const { waiting, limit } = milestone.hold;
  const next = milestone.ready_next.find((issue) => !isBack(issue));
  const merge = waiting > limit ? waiting - limit + 1 : 'one';
  return `${plural(waiting, 'PR waits', 'PRs wait')} for your review, and the limit is ${limit}. Merge or close ${merge} and ${next ? `#${next.number}` : 'the next issue'} starts.`;
}

/** Whether every issue of the milestone is closed. */
export function isDone(milestone: MilestoneState): boolean {
  return milestone.synced_at !== null && milestone.open_issues.length === 0 && milestone.done.length > 0;
}

/**
 * When an issue that is first in line starts, as the end of a sentence. With others running, a
 * new issue may have to wait for them: their PRs count towards the review limit, too.
 */
export function startsWhen(dash: DashboardState, back: boolean): string {
  if (dash.run_state === 'idle') return 'once you start the pipeline';
  if (dash.run_state !== 'running') return 'once the pipeline runs again';
  if (dash.running.length >= dash.parallel) return 'when a running issue is done';
  return back || dash.running.length === 0 ? 'in a moment' : 'soon';
}

/** The open issues that keep one without a PR from going on, as in "#4, #7", else null. */
export function openBlockers(dash: DashboardState, number: number): string | null {
  const blocked = dash.milestones.flatMap((milestone) => milestone.blocked).find((issue) => issue.number === number);
  return (!blocked?.pr && blocked?.note?.match(/^blocked by (#\d+(?:, #\d+)*)/)?.[1]) || null;
}

/** The PR of the issue that waits for the driver or the owner: a comment for it goes there. */
export function openPr(dash: DashboardState, number: number): PrLink | null {
  const groups = dash.milestones.flatMap((m) => [m.ready_next, m.waiting_for_merge, m.blocked, m.not_queued]);
  return groups.flat().find((issue) => issue.number === number)?.pr ?? null;
}

/** The PRs that wait for the owner's review, without those that have a card of their own. */
export function reviews(dash: DashboardState): { issue: IssueRef; pr: PrLink }[] {
  const refused = dash.needs_you.filter((item) => item.kind === 'merge_refused').map((item) => item.issue.number);
  return dash.milestones
    .flatMap((milestone) => milestone.waiting_for_merge)
    .flatMap((issue) => (issue.pr && !refused.includes(issue.number) ? { issue, pr: issue.pr } : []));
}

/** Why the pipeline paused on its own, else null. */
export function pauseReason(dash: DashboardState): string | null {
  const last = dash.needs_you.find((item) => item.kind === 'paused');
  return last ? `Two issues in a row failed, the last one is #${last.issue.number}.` : null;
}
