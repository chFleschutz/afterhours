import type { DashboardState } from './types/DashboardState';
import type { DismissRequest } from './types/DismissRequest';
import type { IssueRef } from './types/IssueRef';
import type { MilestoneInfo } from './types/MilestoneInfo';
import type { NeedsYouKind } from './types/NeedsYouKind';
import type { ProjectInfo } from './types/ProjectInfo';
import type { StartRequest } from './types/StartRequest';
import type { StopRequest } from './types/StopRequest';

/** A question the owner has to confirm before a command goes out. */
export interface Question {
  title: string;
  text: string;
  yes: string;
  danger?: boolean;
  /** What to say when the question no longer makes sense, else null. */
  moot?: () => string | null;
  run: () => void;
}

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
  /** The commands under way, by path, so their buttons wait. */
  busy = $state<Record<string, boolean>>({});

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
      this.dash = JSON.parse(event.data) as DashboardState;
      // The picker shows again, or the milestone is newer than its list.
      if (before && (before.run_state !== this.dash.run_state || before.milestone !== this.dash.milestone)) {
        this.loadMilestones();
      }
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

  start(milestone: string) {
    const body: StartRequest = { milestone };
    return this.#post('/api/start', body);
  }

  pause() {
    return this.#post('/api/pause');
  }

  refresh() {
    this.loadMilestones();
    return this.#post('/api/refresh');
  }

  askStop() {
    const running = this.dash?.running;
    if (!running) {
      this.#post('/api/stop');
      return;
    }
    const number = running.issue.number;
    this.question = {
      title: `Stop #${number} now?`,
      text:
        'Its session ends at once and the issue moves to Needs you. The work so far stays in its ' +
        'worktree, so you can continue it later. To let it finish first, use Pause.',
      yes: 'Stop now',
      danger: true,
      moot: () => (this.dash?.running?.issue.number === number ? null : `#${number} no longer runs.`),
      run: () => this.#post('/api/stop', { issue: number } satisfies StopRequest),
    };
  }

  /** Whether the driver takes the issue when the owner hands it back. */
  canHandBack(issue: number): boolean {
    const dash = this.dash;
    if (!dash || dash.running?.issue.number === issue) return false;
    return dash.hand_back.includes(issue) || dash.ready_next.some((next) => next.number === issue);
  }

  /** Whether the issue belongs to a milestone that is not launched now. */
  isElsewhere(issue: number): boolean {
    const dash = this.dash;
    if (!dash || dash.synced_at === null) return false;
    return !dash.open_issues.includes(issue) && !dash.done.some((done) => done.number === issue);
  }

  async handBack(issue: number) {
    if (await this.#post(`/api/issues/${issue}/hand-back`)) {
      const waits = this.dash?.run_state !== 'running';
      this.say(`#${issue} is back in the queue.${waits ? ' It goes on once the pipeline runs.' : ''}`);
    }
  }

  askSendBack(issue: IssueRef) {
    this.question = {
      title: `Send PR #${issue.pr?.number} back?`,
      text:
        'A new review session takes up your comments on the PR, pushes fixes and waits for CI. ' +
        'Write the comments on GitHub first.',
      yes: 'Send back',
      run: () => this.handBack(issue.number),
    };
  }

  dismiss(issue: number, kind: NeedsYouKind) {
    const body: DismissRequest = { kind };
    return this.#post(`/api/issues/${issue}/dismiss`, body);
  }

  say(text: string, error = false) {
    this.notice = { text, error };
    clearTimeout(this.#noticeTimer);
    // An error stays until it is read.
    if (!error) this.#noticeTimer = setTimeout(() => (this.notice = null), NOTICE_MS);
  }

  /** Sends a command; the state it leads to arrives through the event stream. */
  async #post(path: string, body?: StartRequest | StopRequest | DismissRequest): Promise<boolean> {
    if (this.busy[path]) return false;
    this.busy[path] = true;
    this.notice = null;
    try {
      const response = await fetch(path, {
        method: 'POST',
        headers: body ? { 'content-type': 'application/json' } : undefined,
        body: body ? JSON.stringify(body) : undefined,
      });
      if (response.ok) return true;
      const reason = await response.text();
      this.say(sentence(reason || `The daemon answered ${response.status}.`), true);
    } catch {
      this.say('Cannot reach the daemon. Is afterhours running on the PC?', true);
    } finally {
      this.busy[path] = false;
    }
    return false;
  }
}

function sentence(text: string): string {
  const upper = text.charAt(0).toUpperCase() + text.slice(1);
  return /[.!?]$/.test(upper) ? upper : `${upper}.`;
}

export const live = new Live();
