import type { Mark } from './Glyph.svelte';
import type { IssueRow } from './types/IssueRow';
import type { Status } from './types/Status';
import type { Step } from './types/Step';
import type { TurnKind } from './types/TurnKind';

const STATUS: Record<Status, Mark> = {
  working: 'ring',
  question: 'question',
  failed: 'failed',
  look: 'look',
  ready: 'merge',
  next: 'next',
  waiting: 'next',
  idle: 'idle',
  decision: 'hold',
  stopped: 'hold',
  skipped: 'hold',
  landed: 'in',
};

export function markOf(row: IssueRow): Mark {
  return STATUS[row.status] ?? 'idle';
}

export const TURN_MARK: Record<TurnKind, Mark> = {
  question: 'question',
  failed: 'failed',
  look: 'look',
  merge: 'merge',
  paused: 'paused',
  problem: 'problem',
  worktree_kept: 'kept',
};

/** Which third of the ring a step is; a milestone's last tests come after all reviews. */
export function third(step: Step | null): number {
  return step === 'ci' ? 2 : step === 'review' || step === 'finish' || step === 'gate' ? 1 : 0;
}
