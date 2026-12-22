import { numbers, sentence } from './format';
import { lists, openBlockers, startsWhen } from './issues';
import type { DashboardState } from './types/DashboardState';
import type { DismissRequest } from './types/DismissRequest';
import type { IssueRef } from './types/IssueRef';
import type { MilestoneInfo } from './types/MilestoneInfo';
import type { MoveRequest } from './types/MoveRequest';
import type { NeedsYouKind } from './types/NeedsYouKind';
import type { ParallelRequest } from './types/ParallelRequest';
import type { ProjectInfo } from './types/ProjectInfo';
import type { QueueRequest } from './types/QueueRequest';
import type { ReplyRequest } from './types/ReplyRequest';
import type { StartRequest } from './types/StartRequest';
import type { StopRequest } from './types/StopRequest';
import type { Talk } from './types/Talk';

/** A question the owner has to confirm before a command goes out. */
export interface Question {
  title: string;
  /** Asked again while the question shows, so it fits the newest state. */
  text: () => string;
  yes: string;
  danger?: boolean;
  /** What to say when the question no longer makes sense, else null. */
  moot?: () => string | null;
  run: () => void;
}

type Body =
  | DismissRequest
  | MoveRequest
  | ParallelRequest
  | QueueRequest
  | ReplyRequest
  | StartRequest
  | StopRequest;

export interface Notice {
  text: string;
  error: boolean;
}

const RECONNECT_MS = 3_000;
/** The daemon says something every 15 seconds; after this long the connection is dead. */
const SILENT_MS = 40_000;
/** A new connection this slow shows as "Reconnecting". */
const SLOW_MS = 1_500;
const NOTICE_MS = 6_000;

/** Everything the page knows about the daemon, and the commands it can send. */
class Live {
  dash = $state.raw<DashboardState | null>(null);
  project = $state.raw<ProjectInfo | null>(null);
  milestones = $state.raw<MilestoneInfo[] | null>(null);
  milestonesError = $state<string | null>(null);
  connected = $state(false);
  /** Unix seconds, ticking. */
  now = $state(Date.now() / 1000);
  notice = $state.raw<Notice | null>(null);
  question = $state.raw<Question | null>(null);
  /** The issue whose PR the owner sends back: the dialog for it is open. */
  sendingBack = $state.raw<IssueRef | null>(null);
  /** The commands under way, by path, so their buttons wait. */
  busy = $state<Record<string, boolean>>({});
  /** Why the last message or hand-back did not go out, by issue, for the box that shows it. */
  replyErrors = $state<Record<number, string>>({});
  /** The owner's pick of how many issues run at once, until a state has it. */
  picked = $state<number | null>(null);
  #picking = false;
  /** How many boxes on the page write to an issue. */
  #boxes = new Map<number, number>();

  /** Every issue any state had so far. */
  #seen = new Map<number, IssueRef>();
  #events: EventSource | null = null;
  #retry: ReturnType<typeof setTimeout> | undefined;
  #slow: ReturnType<typeof setTimeout> | undefined;
  #heard = Date.now();
  #noticeTimer: ReturnType<typeof setTimeout> | undefined;

  /** Follows the daemon until the returned function is called. */
  connect(): () => void {
    this.#open();
    const clock = setInterval(() => {
      this.now = Date.now() / 1000;
      if (Date.now() - this.#heard > SILENT_MS) this.#open();
    }, 5_000);
    // A phone suspends the page and drops its connection without telling it.
    const wake = () => {
      if (document.visibilityState !== 'visible') return;
      this.now = Date.now() / 1000;
      this.#open();
    };
    document.addEventListener('visibilitychange', wake);
    return () => {
      document.removeEventListener('visibilitychange', wake);
      clearInterval(clock);
      clearTimeout(this.#retry);
      clearTimeout(this.#slow);
      this.#events?.close();
    };
  }

  #open() {
    clearTimeout(this.#retry);
    clearTimeout(this.#slow);
    this.#events?.close();
    this.#heard = Date.now();
    this.#slow = setTimeout(() => (this.connected = false), SLOW_MS);
    const events = new EventSource('/api/events');
    this.#events = events;
    const heard = () => {
      clearTimeout(this.#slow);
      this.#heard = Date.now();
      this.connected = true;
    };
    events.onopen = () => {
      heard();
      this.#loadProject();
      this.loadMilestones();
    };
    events.addEventListener('ping', heard);
    events.onmessage = (event: MessageEvent<string>) => {
      heard();
      this.now = Date.now() / 1000;
      const before = this.dash;
      const dash = JSON.parse(event.data) as DashboardState;
      this.#remember(dash);
      this.dash = dash;
      // From the last answer on, every state knows the pick.
      if (!this.#picking) this.picked = null;
      // A milestone in the queue may be newer than the list of them.
      const queue = (state: DashboardState) => state.milestones.map((milestone) => milestone.title).join('\n');
      if (before && queue(before) !== queue(dash)) this.loadMilestones();
    };
    events.onerror = () => {
      clearTimeout(this.#slow);
      this.connected = false;
      // The browser tries again on its own unless it gave up.
      if (events.readyState === EventSource.CLOSED) {
        clearTimeout(this.#retry);
        this.#retry = setTimeout(() => this.#open(), RECONNECT_MS);
      }
    };
  }

  #remember(dash: DashboardState) {
    const issues = [...dash.needs_you, ...dash.running].map((item) => item.issue);
    for (const milestone of dash.milestones) {
      issues.push(
        ...milestone.ready_next,
        ...milestone.waiting_for_merge,
        ...milestone.blocked,
        ...milestone.not_queued,
        ...milestone.done,
      );
    }
    for (const issue of issues) this.#seen.set(issue.number, issue);
  }

  /** The issue as the last state that had it showed it. */
  seen = (issue: number): IssueRef | undefined => this.#seen.get(issue);

  async #loadProject() {
    try {
      const response = await fetch('/api/project');
      if (!response.ok) return;
      const project = (await response.json()) as ProjectInfo;
      // A newer daemon brings a newer page.
      if (this.project && this.project.version !== project.version) location.reload();
      this.project = project;
    } catch {
      // The header does without the repository's name.
    }
  }

  async loadMilestones() {
    try {
      const response = await fetch('/api/milestones');
      if (!response.ok) throw new Error(await response.text());
      this.milestones = (await response.json()) as MilestoneInfo[];
      this.milestonesError = null;
    } catch (error) {
      this.milestonesError =
        error instanceof TypeError ? 'Cannot reach the daemon.' : String((error as Error).message);
    }
  }

  /** Goes on with the queue, with this milestone added to it first when there is one. */
  start(milestone: string | null = null) {
    return this.#post('/api/start', { milestone } satisfies StartRequest);
  }

  pause() {
    return this.#post('/api/pause');
  }

  refresh() {
    this.loadMilestones();
    return this.#post('/api/refresh');
  }

  /** The arrow keys pick faster than the daemon answers: the last pick is the one that counts. */
  async setParallel(issues: number) {
    this.picked = issues;
    if (this.#picking) return;
    this.#picking = true;
    let sent = issues;
    let done = await this.#post('/api/parallel', { issues: sent } satisfies ParallelRequest);
    while (this.picked !== sent) {
      sent = this.picked;
      done = await this.#post('/api/parallel', { issues: sent } satisfies ParallelRequest);
    }
    this.#picking = false;
    if (!done) this.picked = null;
  }

  add(milestone: string) {
    return this.#post('/api/queue/add', { milestone } satisfies QueueRequest);
  }

  move(milestone: string, to: number) {
    return this.#post('/api/queue/move', { milestone, to } satisfies MoveRequest);
  }

  /** Takes a milestone off the queue; `removed` runs once it is off. */
  remove(milestone: string, running: number[], removed: () => void) {
    const run = async () => {
      if (!(await this.#post('/api/queue/remove', { milestone } satisfies QueueRequest))) return;
      this.say(`${milestone} is off the list. You can add it again at any time.`);
      removed();
    };
    if (running.length === 0) {
      run();
      return;
    }
    const one = running.length === 1;
    this.question = {
      title: `Remove ${milestone}?`,
      text: () =>
        `${numbers(running)} ${one ? 'runs' : 'run'} now and ${one ? 'finishes' : 'finish'} first. ` +
        'No other issue of this milestone starts after that.',
      yes: 'Remove',
      run,
    };
  }

  askStopAll() {
    if (this.dash?.running.length === 0) {
      this.#post('/api/stop');
      return;
    }
    const active = () => this.dash?.run_state === 'running' || this.dash?.run_state === 'pausing';
    this.question = {
      title: 'Stop everything now?',
      text: () =>
        'Every running session ends at once and its issue moves to Needs you. The work so far stays ' +
        'in the worktrees, so you can continue it later. To let the issues finish first, use Pause.',
      yes: 'Stop everything',
      danger: true,
      // Between two issues nothing runs for a moment, and the next one starts.
      moot: () => (active() ? null : 'The pipeline does not run any more.'),
      run: () => this.#post('/api/stop'),
    };
  }

  askStop(issue: number) {
    const runs = () => this.dash?.running.some((running) => running.issue.number === issue);
    const then = () => {
      const others = (this.dash?.running.length ?? 0) > 1;
      if (this.dash?.run_state === 'pausing') {
        return others ? 'The other issues finish, then the pipeline pauses.' : 'Nothing else runs, so the pipeline pauses.';
      }
      return others ? 'The other issues go on.' : 'The pipeline stays on and takes the next issue that is ready.';
    };
    this.question = {
      title: `Stop #${issue}?`,
      text: () =>
        'Its session ends at once and the issue moves to Needs you, where you can write to it and ' +
        `continue it. The work so far stays in its worktree. ${then()}`,
      yes: `Stop #${issue}`,
      danger: true,
      moot: () => (runs() ? null : `#${issue} no longer runs.`),
      run: () => this.#post('/api/stop', { issue } satisfies StopRequest),
    };
  }

  /** Whether the driver takes the issue when the owner hands it back now. */
  canHandBack(issue: number): boolean {
    return this.talkOf(issue) === null && this.takesBack(issue);
  }

  /** The same, once its session has answered the owner. */
  takesBack(issue: number): boolean {
    const dash = this.dash;
    if (!dash || dash.running.some((running) => running.issue.number === issue)) return false;
    return dash.milestones.some(
      (milestone) =>
        milestone.hand_back.includes(issue) || milestone.ready_next.some((next) => next.number === issue),
    );
  }

  isQueued(milestone: string | null): boolean {
    return this.dash?.milestones.some((queued) => queued.title === milestone) ?? false;
  }

  /** Whether the issue is in no milestone of the queue. One that was not read yet may have it. */
  isElsewhere(issue: IssueRef): boolean {
    const queue = this.dash?.milestones ?? [];
    return !queue.some(
      (milestone) =>
        lists(milestone, issue.number) ||
        (milestone.synced_at === null && (issue.milestone === null || issue.milestone === milestone.title)),
    );
  }

  /** Why the driver does not take the issue back now, when it does not. */
  whyNot(issue: IssueRef): string | null {
    const { number } = issue;
    if (!this.dash || this.canHandBack(number)) return null;
    if (this.dash.running.some((running) => running.issue.number === number)) return `#${number} runs now.`;
    const talk = this.talkOf(number);
    if (talk) {
      return talk.terminal
        ? 'Its session is open in a terminal on the PC. Close that window to go on.'
        : 'Its session is answering you. It can go on after that.';
    }
    if (this.isElsewhere(issue)) {
      if (this.isQueued(issue.milestone)) {
        return `#${number} is no longer in ${issue.milestone}. Put it back on GitHub to go on with it.`;
      }
      return issue.milestone === null
        ? 'Its milestone is not in the list. Add it to go on with this issue.'
        : `${issue.milestone} is not in the list. Add it to go on with this issue.`;
    }
    const milestone = this.dash.milestones.find((other) => lists(other, number));
    if (!milestone) return 'This works once the milestone is read from GitHub.';
    if (!milestone.open_issues.includes(number)) return `#${number} is closed.`;
    const groups = [milestone.waiting_for_merge, milestone.blocked, milestone.not_queued];
    const note = groups.flat().find((other) => other.number === number)?.note;
    return note
      ? `afterhours cannot go on with #${number} yet: ${note}. Change that on GitHub, then refresh.`
      : `afterhours cannot go on with #${number} yet. Check its labels, assignee and PR on GitHub, then refresh.`;
  }

  /** The issue's session while it answers the owner or is open in a terminal. */
  talkOf(issue: number): Talk | null {
    return this.dash?.talks.find((talk) => talk.issue === issue) ?? null;
  }

  /** Whether a message to the issue or its hand-back is under way. */
  isSending(issue: number): boolean {
    return ['reply', 'hand-back', 'talk', 'terminal'].some((what) => this.busy[`/api/issues/${issue}/${what}`]);
  }

  /** Gives the owner's words to the issue's session, which does not go on because of them. */
  async talk(issue: number, text: string): Promise<boolean> {
    const words = text.trim();
    if (!words || this.isSending(issue)) return false;
    delete this.replyErrors[issue];
    const error = await this.#send(`/api/issues/${issue}/talk`, { text: words } satisfies ReplyRequest);
    if (error !== null) this.replyErrors[issue] = error;
    return error === null;
  }

  stopTalk(issue: number) {
    return this.#post('/api/stop', { issue } satisfies StopRequest);
  }

  openTerminal(issue: number) {
    return this.#post(`/api/issues/${issue}/terminal`);
  }

  /** A box that writes to the issue shows, until the returned function is called. */
  openBox(issue: number): () => void {
    const count = (by: number) => {
      const boxes = (this.#boxes.get(issue) ?? 0) + by;
      this.#boxes.set(issue, boxes);
      return boxes;
    };
    count(1);
    return () => {
      if (count(-1) === 0) delete this.replyErrors[issue];
    };
  }

  /**
   * Gives the issue back to its session, with the owner's words when there are any. Answers
   * whether it worked; why it did not shows in the issue's box, or as a notice without one or
   * for a button somewhere else.
   */
  async reply(issue: number, text: string, inBox = true): Promise<boolean> {
    if (this.isSending(issue)) return false;
    delete this.replyErrors[issue];
    const words = text.trim();
    const blockers = this.dash && openBlockers(this.dash, issue);
    const error = words
      ? await this.#send(`/api/issues/${issue}/reply`, { text: words } satisfies ReplyRequest)
      : await this.#send(`/api/issues/${issue}/hand-back`);
    if (error !== null) {
      if (inBox && this.#boxes.get(issue)) this.replyErrors[issue] = error;
      else this.say(`${words ? `Your text did not reach #${issue}` : `#${issue} was not handed back`}: ${error}`, true);
      return false;
    }
    if (this.dash) {
      const when = blockers ? `once ${blockers} is closed` : startsWhen(this.dash, true);
      this.say(`${words ? `Sent to #${issue}.` : `#${issue} is back in line.`} It goes on ${when}.`);
    }
    return true;
  }

  dismiss(issue: number, kind: NeedsYouKind) {
    return this.#post(`/api/issues/${issue}/dismiss`, { kind } satisfies DismissRequest);
  }

  say(text: string, error = false) {
    this.notice = { text, error };
    clearTimeout(this.#noticeTimer);
    // An error stays until it is read.
    if (!error) this.#noticeTimer = setTimeout(() => (this.notice = null), NOTICE_MS);
  }

  /** Sends a command and says why when it fails. */
  async #post(path: string, body?: Body): Promise<boolean> {
    if (this.busy[path]) return false;
    this.notice = null;
    const error = await this.#send(path, body);
    if (error !== null) this.say(error, true);
    return error === null;
  }

  /**
   * Sends a command; the state it leads to arrives through the event stream. Answers why it
   * failed, or null.
   */
  async #send(path: string, body?: Body): Promise<string | null> {
    this.busy[path] = true;
    try {
      const response = await fetch(path, {
        method: 'POST',
        headers: body ? { 'content-type': 'application/json' } : undefined,
        body: body ? JSON.stringify(body) : undefined,
      });
      if (response.ok) return null;
      return sentence((await response.text()) || `The daemon answered ${response.status}.`);
    } catch {
      return 'Cannot reach the daemon. Is afterhours running on the PC?';
    } finally {
      this.busy[path] = false;
    }
  }
}

export const live = new Live();
