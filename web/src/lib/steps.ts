import type { IssueRow } from './types/IssueRow';
import type { Step } from './types/Step';
import type { StepView } from './types/StepView';

/** One kind of step with all its runs, the oldest first. */
export type Tab = { step: Step; runs: StepView[] };

/**
 * The steps an issue goes through, reached or not; a milestone's own work begins with its last tests.
 * Its gate shows once it ran: most projects have none.
 */
export function tabs(steps: StepView[], own: boolean): Tab[] {
  const kinds: Step[] = own ? ['finish', 'ci'] : ['implement', 'review', 'ci'];
  if (own && steps.some(({ step }) => step === 'gate')) kinds.splice(1, 0, 'gate');
  for (const { step } of steps) if (!kinds.includes(step)) kinds.push(step);
  return kinds.map((step) => ({ step, runs: steps.filter((run) => run.step === step) }));
}

/** Names a run: its step and attempt, which stay the same while it runs. */
export function runKey(run: StepView): string {
  return `${run.step}-${run.attempt}`;
}

/** Seconds all runs took together, one that still runs up to now. */
export function spent(runs: StepView[], now: number): number {
  return runs.reduce((sum, run) => sum + Math.max(0, (run.ended_at ?? now) - run.started_at), 0);
}

/**
 * What an issue's pane opens with: the session that answers, the PR that waits for the owner,
 * else the last step. `pr` for the PR, `null` when there is nothing yet.
 */
export function firstTab(row: IssueRow): string | null {
  const talked = row.talk && row.steps.findLast((run) => run.transcript === row.talk?.transcript);
  if (talked) return runKey(talked);
  if (row.pr && ['ready', 'look', 'landed'].includes(row.status)) return 'pr';
  const last = row.steps.at(-1);
  return last ? runKey(last) : row.pr ? 'pr' : null;
}
