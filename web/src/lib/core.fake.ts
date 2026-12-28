import type { Core } from './core';
import { CI_PASSED, scene, transcript, type Scene } from './scenes';
import type { Act } from './types/Act';
import type { ActError } from './types/ActError';
import type { Action } from './types/Action';
import type { AppState } from './types/AppState';
import type { IssueRow } from './types/IssueRow';
import type { Milestone } from './types/Milestone';
import type { Project } from './types/Project';
import type { Step } from './types/Step';
import type { Subject } from './types/Subject';
import type { TranscriptEntry } from './types/TranscriptEntry';
import type { TranscriptPage } from './types/TranscriptPage';
import type { Turn } from './types/Turn';
import type { TurnKind } from './types/TurnKind';
import type { Work } from './types/Work';

// An invented app for `npm run dev` in a browser and for screenshots: `?scene=morning`. It
// plays the rules of the real one only as far as every button does something believable.

/** Beats of the simulation a step takes. It runs from the first act on, so a scene stands still. */
const BEATS = 5;
const BEAT_MS = 1_200;

const NOW: Record<Step, string[]> = {
  implement: ['Prepares its worktree', 'Read AGENTS.md', 'Edit input_map.cppm', 'Bash cmake --build', 'Bash gh pr create'],
  review: ['Bash gh pr diff', 'Read queries.cppm', 'Edit character.test.cpp', 'Bash ctest', 'Bash git push'],
  ci: ['Waits for CI'],
  finish: ['Bash git merge origin/main', 'Bash ctest -L gpu', 'Read controls.scene', 'Bash gh pr edit'],
  gate: ['Waits for a place'],
};

const NEXT: Partial<Record<Step, Step>> = { implement: 'review', review: 'ci', finish: 'ci', gate: 'ci' };

const seconds = () => Date.now() / 1000;
const wait = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

export function fake(): Core {
  const world: Scene = scene(new URLSearchParams(location.search).get('scene') ?? 'morning', seconds());
  let onState: (state: AppState) => void = () => {};
  let heartbeat: ReturnType<typeof setInterval> | undefined;
  const beats = new Map<IssueRow, number>();
  let folders = 0;
  /** What "Pause all" paused. */
  const together = new Set<string>();

  const { state } = world;
  const rowsOf = (project: Project) => [
    ...project.milestones.flatMap((milestone) => (milestone.own ? [...milestone.issues, milestone.own] : milestone.issues)),
    ...project.loose,
  ];

  function emit() {
    derive(world);
    state.paused_together = together.size > 0;
    // As over the real channel: the page never holds the app's own objects.
    onState(structuredClone(state));
  }

  function begin(row: IssueRow, step: Step) {
    const attempt = row.steps.filter((run) => run.step === step).length + 1;
    row.steps.push({
      step,
      attempt,
      started_at: Math.floor(seconds()),
      ended_at: null,
      outcome: null,
      transcript: step === 'ci' ? null : `${step}-${attempt}.jsonl`,
      note: null,
    });
    Object.assign(row, { status: 'working', step, reason: null, question: null, since: seconds() });
    world.now.set(row.number, NOW[step][0]);
    beats.set(row, 0);
  }

  function end(row: IssueRow, outcome: 'done' | 'killed' = 'done') {
    const run = row.steps.at(-1);
    if (run && run.ended_at === null) {
      const note = outcome === 'killed' ? 'It was stopped before its checks were through.' : CI_PASSED;
      Object.assign(run, { ended_at: Math.floor(seconds()), outcome, note: run.transcript === null ? note : null });
    }
    row.step = null;
  }

  const sessions = () => state.projects.flatMap(rowsOf).filter((row) => row.status === 'working').length;

  /** Gives every free place to what comes next. */
  function fill() {
    for (const project of state.projects) {
      if (project.activity !== 'working') continue;
      for (const milestone of project.milestones) {
        if (milestone.phase !== 'working') continue;
        const landed = (number: number) => milestone.issues.find((row) => row.number === number)?.status === 'landed';
        for (const row of milestone.issues) {
          const after = world.after.get(row.number);
          if (row.status === 'idle') row.status = 'waiting';
          if (row.status !== 'waiting' && row.status !== 'next') continue;
          if (after !== undefined && !landed(after)) Object.assign(row, { status: 'waiting', reason: `Waits for #${after}, same area` });
          else if (row.status === 'waiting') Object.assign(row, { status: 'next', reason: null });
        }
        if (milestone.issues.length > 0 && milestone.issues.every(({ status }) => ['landed', 'decision', 'skipped'].includes(status))) finish(milestone);
      }
      for (const row of rowsOf(project)) {
        if (row.status === 'next' && sessions() < state.at_once) begin(row, 'implement');
      }
    }
  }

  function finish(milestone: Milestone) {
    if (!milestone.issues.some((row) => row.status === 'landed')) return;
    milestone.phase = 'finishing';
    milestone.pr ??= world.pr(1100 + state.projects.length, { summary: null });
    milestone.own ??= { ...world.row(milestone.pr.number, milestone.name), pr: milestone.pr };
    begin(milestone.own, 'finish');
  }

  function beat() {
    for (const project of state.projects) {
      for (const row of rowsOf(project)) {
        if (row.status !== 'working' || state.claude.limited_until !== null || !row.step) continue;
        const at = (beats.get(row) ?? 0) + 1;
        beats.set(row, at);
        world.now.set(row.number, NOW[row.step][at % NOW[row.step].length]);
        if (at < BEATS) continue;
        const next = NEXT[row.step];
        end(row);
        if (next) begin(row, next);
        else through(project, row);
      }
    }
    fill();
    emit();
  }

  /** CI is green: an issue lands, a milestone or a single issue waits for the owner. */
  function through(project: Project, row: IssueRow) {
    const milestone = project.milestones.find((other) => other.own === row || other.issues.includes(row));
    row.since = seconds();
    row.pr ??= world.pr(row.number + 100, {});
    if (milestone?.own === row) {
      milestone.phase = 'ready';
      Object.assign(row, { status: 'idle', reason: null });
      milestone.history.push({ at: seconds(), kind: 'ready', issue: null, size: null });
    } else if (milestone) {
      row.status = 'landed';
      milestone.history.push({ at: seconds(), kind: 'landed', issue: row.number, size: [row.pr.added, row.pr.removed] });
    } else {
      row.status = 'ready';
    }
  }

  function start(project: Project) {
    project.activity = 'working';
    project.paused_because = null;
    together.delete(project.id);
    fill();
    heartbeat ??= setInterval(beat, BEAT_MS);
  }

  /** The owner's words stand in the session they answer. */
  function say(row: IssueRow, text: string) {
    const file = row.steps.findLast((run) => run.transcript)?.transcript;
    if (file) push(row.number, file, [{ kind: 'owner', text, nested: false }]);
  }

  function carry(project: Project, act: Act): ActError | null {
    const milestoneOf = (title: string) => project.milestones.find((milestone) => milestone.title === title);
    const row = 'issue' in act ? rowsOf(project).find((other) => other.number === act.issue) : undefined;
    const rejected = (text: string): ActError => ({ kind: 'rejected', text });
    switch (act.act) {
      case 'run': {
        const milestone = milestoneOf(act.milestone);
        if (!milestone) return rejected('This milestone is not on GitHub any more.');
        if (milestone.refused) return rejected(milestone.refused);
        if (milestone.phase === 'off') {
          const about = milestone.issues.flatMap(({ number, status }) => {
            const waits = milestone.issues.filter((other) => other.reason === `Waits for #${number}`).map((other) => `#${other.number}`);
            if (status !== 'decision' || waits.length === 0) return [];
            return `#${number} needs a decision from you, and ${waits.join(', ')} ${waits.length === 1 ? 'waits' : 'wait'} for it.`;
          });
          if (!act.anyway && about.length > 0) {
            return { kind: 'confirm', text: [`Before ${milestone.code ?? milestone.name} runs:`, ...about].join('\n') };
          }
          milestone.phase = 'working';
          milestone.history.push({ at: seconds(), kind: 'started', issue: null, size: null });
        }
        start(project);
        break;
      }
      case 'pause': {
        const milestone = milestoneOf(act.milestone);
        if (milestone) milestone.phase = milestone.issues.some((issue) => issue.status === 'working') ? 'pausing' : 'off';
        break;
      }
      case 'run_issue':
        if (row) row.status = 'next';
        start(project);
        break;
      case 'pause_project':
        project.activity = rowsOf(project).some((other) => other.status === 'working') ? 'pausing' : 'paused';
        break;
      case 'resume_project':
        start(project);
        break;
      case 'stop_now':
        for (const other of rowsOf(project)) {
          if (other.status !== 'working') continue;
          end(other, 'killed');
          Object.assign(other, { status: 'next', reason: 'Goes on when you resume' });
        }
        project.activity = 'paused';
        break;
      case 'continue': {
        if (!row) return rejected('This issue is closed.');
        const milestone = project.milestones.find((other) => other.own === row);
        if (act.text !== null) say(row, act.text);
        row.question = null;
        if (milestone) {
          milestone.phase = 'finishing';
          begin(row, 'finish');
          heartbeat ??= setInterval(beat, BEAT_MS);
        } else {
          const decided = row.status === 'decision';
          const rests = project.activity === 'paused' || project.activity === 'pausing';
          const reason = rests ? 'Goes on when you resume' : 'Goes on when a place is free';
          Object.assign(row, { status: 'next', reason: decided ? null : reason, since: seconds() });
          if (rests && !decided) break;
          if (!decided || project.activity === 'working') start(project);
          else row.status = 'idle';
        }
        break;
      }
      case 'ask': {
        if (!row) return rejected('This issue is closed.');
        const file = row.steps.findLast((run) => run.transcript)?.transcript;
        if (!file) return rejected('No session of this issue is left to ask.');
        push(row.number, file, [{ kind: 'owner', text: act.text, nested: false }]);
        if (row.status !== 'working') row.talk = { transcript: file, since: seconds(), terminal: false };
        setTimeout(() => {
          push(row.number, file, [
            { kind: 'tool', text: 'Read docs/physics.md', nested: false },
            { kind: 'output', text: '# Physics (+212 lines)', nested: false },
            { kind: 'say', text: 'Yes, that works, too. It costs one more check per step, which is not measurable. **My advice stays the first option.**', nested: false },
          ]);
          row.talk = null;
          emit();
        }, 2_500);
        break;
      }
      case 'stop':
        if (!row) return rejected('This issue does not run any more.');
        end(row, 'killed');
        Object.assign(row, { status: 'stopped', reason: 'Stopped by you', since: seconds() });
        break;
      case 'merge': {
        const milestone = project.milestones.find((other) => other.pr?.number === act.pr);
        const single = rowsOf(project).find((other) => other.pr?.number === act.pr);
        const pr = milestone?.pr ?? single?.pr;
        if (!pr || pr.head !== act.head) return rejected('It changed since you looked. Look at it again.');
        if (pr.conflicts) return rejected(`It conflicts with ${pr.into}. Ask its session to solve that.`);
        const about: string[] = {
          none: ['This repository runs no checks on pull requests, so nothing but the review has tested it.'],
          running: ['Its checks still run.'],
          failed: ['Its checks failed.'],
          passed: [],
        }[pr.checks];
        const first = pr.before_merging.map((before) => before.text.replace(/\.$/, '') + (before.issue ? ` (#${before.issue})` : ''));
        if (first.length > 0) about.unshift(`Do this first: ${first.join('; ')}.`);
        if (!act.anyway && about.length > 0) return { kind: 'confirm', text: about.join(' ') };
        if (milestone) project.milestones = project.milestones.filter((other) => other !== milestone);
        project.loose = project.loose.filter((other) => other !== single);
        break;
      }
      case 'land_anyway':
        if (row && project.milestones.some((other) => other.own === row)) {
          // Its checks come first.
          begin(row, 'ci');
          heartbeat ??= setInterval(beat, BEAT_MS);
        } else if (row) through(project, row);
        break;
      case 'take':
        if (row) Object.assign(row, { status: 'idle', reason: null });
        break;
      case 'dismiss':
        world.dismissed.push(JSON.stringify([project.id, act.subject, act.kind]));
        world.kept = world.kept.filter((turn) => JSON.stringify(turn.subject) !== JSON.stringify(act.subject));
        break;
      case 'discard':
        project.milestones = project.milestones.filter((milestone) => milestone.title !== act.milestone);
        break;
      case 'settings':
        if (act.settings.implement && !act.settings.implement.includes('{issue}')) {
          return rejected('The prompt needs {issue} where the number goes.');
        }
        project.settings = act.settings;
        break;
      case 'fix':
        project.problems = project.problems.filter((problem) => problem.fix !== act.fix);
        if (state.claude.problem?.fix === act.fix) state.claude.problem = null;
        if (act.fix === 'sign_in_claude') state.claude.sign_in_ends = null;
        if (act.fix === 'retry') state.claude.limited_until = null;
        project.read_at ??= seconds();
        break;
      case 'refresh':
        project.read_at = seconds();
        break;
      default:
        // `open_terminal`, `open_worktree`: nothing of the page changes.
        break;
    }
    return null;
  }

  // Transcripts: what was written, and who follows it.
  const written = new Map<string, TranscriptEntry[]>();
  let follower: { key: string; onPage: (page: TranscriptPage) => void } | null = null;

  function entriesOf(issue: number, file: string): TranscriptEntry[] {
    const key = `${issue}/${file}`;
    let entries = written.get(key);
    if (!entries) {
      const row = state.projects.flatMap(rowsOf).find((other) => other.number === issue);
      entries = transcript(issue, file, row ?? null);
      written.set(key, entries);
    }
    return entries;
  }

  function push(issue: number, file: string, more: TranscriptEntry[]) {
    const entries = entriesOf(issue, file);
    entries.push(...more);
    if (follower?.key === `${issue}/${file}`) follower.onPage({ entries: structuredClone(more), next: entries.length, truncated: false });
  }

  return {
    async watch(show) {
      onState = show;
      await wait(20);
      emit();
    },
    async openFolder(path) {
      await wait(200);
      const first = state.projects.length === 0 ? scene('first', seconds()) : null;
      if (first) {
        state.projects.push(...first.state.projects);
        for (const [issue, after] of first.after) world.after.set(issue, after);
        emit();
        return state.projects[0].id;
      }
      const name = path?.split(/[\\/]/).at(-1) ?? `new-project-${++folders}`;
      const id = `chfleschutz/${name}`;
      if (!state.projects.some((project) => project.id === id)) {
        const project = { ...world.project(id, name), read_at: null };
        state.projects.push(project);
        setTimeout(() => {
          const real = state.projects.find((other) => other.id === id);
          if (real) Object.assign(real, { read_at: seconds(), loose: [world.row(3, 'Write the first page of the manual'), world.row(4, 'Say where the settings are')] });
          emit();
        }, 2_000);
        emit();
      }
      return id;
    },
    async closeProject(id) {
      state.projects = state.projects.filter((project) => project.id !== id);
      emit();
    },
    async act(id, act) {
      await wait(act.act === 'merge' ? 600 : 80);
      const project = state.projects.find((other) => other.id === id);
      if (!project) return { kind: 'closed', text: 'This project is not open any more.' };
      const error = carry(project, act);
      if (error === null) emit();
      return error;
    },
    async setAtOnce(n) {
      state.at_once = n;
      if (heartbeat) fill();
      emit();
    },
    async setNotifications(on) {
      state.notifications = on;
      emit();
    },
    async pauseAll() {
      for (const project of state.projects) {
        if (project.activity !== 'working') continue;
        carry(project, { act: 'pause_project' });
        together.add(project.id);
      }
      emit();
    },
    async resumeAll() {
      for (const project of state.projects) if (together.has(project.id)) carry(project, { act: 'resume_project' });
      emit();
    },
    async quit() {
      document.body.textContent = 'afterhours is closed. Reload the page to begin again.';
    },
    follow(_project, issue, file, onPage) {
      const key = `${issue}/${file}`;
      const mine = { key, onPage };
      follower = mine;
      const entries = entriesOf(issue, file);
      setTimeout(() => follower === mine && onPage({ entries: structuredClone(entries), next: entries.length, truncated: entries.length > 300 }), 30);
      // A session that runs goes on writing.
      let line = 0;
      const lines = world.live;
      const writing = setInterval(() => {
        const row = state.projects.flatMap(rowsOf).find((other) => other.number === issue);
        const isLive = row?.status === 'working' && row.steps.at(-1)?.transcript === file && state.claude.limited_until === null;
        if (isLive) push(issue, file, [lines[line++ % lines.length]]);
      }, 1_800);
      return () => {
        clearInterval(writing);
        if (follower === mine) follower = null;
      };
    },
    async openLink(url) {
      window.open(url, '_blank', 'noreferrer');
    },
    onSelect(show) {
      // From the console: `dispatchEvent(new CustomEvent('select', { detail: { project, subject, kind } }))`.
      window.addEventListener('select', (event) => {
        const { project, subject, kind } = (event as CustomEvent<{ project: string; subject: Subject; kind?: TurnKind }>).detail ?? {};
        if (project && subject) show(project, subject, kind);
      });
    },
    onDrag() {},
  };
}

/** What the real app's `view.rs` does: actions, counts, turns and what works, from the rows. */
export function derive(world: Scene) {
  const { state } = world;
  const turns: Turn[] = [...world.kept];
  const working: Work[] = [];
  const turn = (project: Project, subject: Subject, kind: TurnKind, title: string, since: number | null) => {
    if (!world.dismissed.includes(JSON.stringify([project.id, subject, kind]))) {
      turns.push({ project: project.id, subject, kind, title, since: since ?? 0 });
    }
  };
  for (const project of state.projects) {
    const look = (row: IssueRow, milestone: Milestone | null) => {
      const own = milestone?.own === row;
      row.actions = actionsOf(row, own);
      const subject: Subject = own ? { kind: 'milestone', id: milestone.title } : { kind: 'issue', id: row.number };
      const title = own ? milestone.name : row.title;
      if (row.status === 'question' || row.status === 'failed' || row.status === 'look') turn(project, subject, row.status, title, row.since);
      if (row.status === 'ready') turn(project, subject, 'merge', title, row.since);
      if (row.status === 'working' && row.step) {
        const since = row.steps.at(-1)?.started_at ?? row.since ?? seconds();
        const limited = state.claude.limited_until !== null && row.step !== 'ci';
        working.push({ project: project.id, subject, title, step: row.step, since, now: limited ? "Waits for Claude's limit" : (world.now.get(row.number) ?? null) });
      }
    };
    for (const milestone of project.milestones) {
      const { issues } = milestone;
      const number = (...of: IssueRow['status'][]) => issues.filter((row) => of.includes(row.status)).length;
      const runs = number('working') > 0;
      if (milestone.phase === 'pausing' && !runs) milestone.phase = 'off';
      issues.forEach((row) => look(row, milestone));
      if (milestone.own) look(milestone.own, milestone);
      milestone.total = issues.length;
      milestone.landed = number('landed');
      milestone.can_run = milestone.refused ? 0 : number('idle', 'next', 'waiting', 'working');
      milestone.need_decision = number('decision');
      milestone.yours = issues.filter((row) => row.status === 'skipped' && row.reason === 'Assigned to you').length;
      milestone.actions = [];
      const isOn = ['working', 'finishing'].includes(milestone.phase);
      const rests = project.activity === 'paused' || project.activity === 'pausing';
      if (!milestone.refused && (isOn ? rests : milestone.phase === 'off' && milestone.can_run > 0)) milestone.actions.push('run');
      if (milestone.own?.actions.includes('land_anyway')) milestone.actions.push('land_anyway');
      if (isOn) milestone.actions.push('pause');
      if (isOn && project.activity === 'paused') milestone.actions.push('discard');
      if (milestone.phase === 'ready') milestone.actions.push('merge', 'request_changes', 'discard');
      if (milestone.phase === 'off' && milestone.landed > 0) milestone.actions.push('discard');
      if (milestone.phase === 'ready') turn(project, { kind: 'milestone', id: milestone.title }, 'merge', milestone.name, milestone.own?.since ?? null);
    }
    project.loose.forEach((row) => look(row, null));
    const busy = working.some((work) => work.project === project.id);
    if (project.activity === 'pausing' && !busy) project.activity = 'paused';
    const isOn = busy || project.milestones.some((milestone) => milestone.phase !== 'off' && milestone.phase !== 'ready');
    if (project.activity === 'working' && !isOn) project.activity = 'off';
    if (project.paused_because) turn(project, { kind: 'project' }, 'paused', 'Two issues in a row failed', seconds() - 600);
    for (const problem of project.problems) turn(project, { kind: 'project' }, 'problem', problem.text, seconds() - 300);
  }
  const first = state.projects[0];
  if (state.claude.problem && first) turn(first, { kind: 'project' }, 'problem', state.claude.problem.text, seconds() - 1_200);
  state.turns = turns.sort((one, other) => one.since - other.since);
  state.working = working.sort((one, other) => one.since - other.since);
}

function actionsOf(row: IssueRow, own: boolean): Action[] {
  if (row.talk?.terminal) return ['open_worktree'];
  const session: Action[] = row.steps.some((run) => run.transcript) ? ['open_terminal', 'open_worktree'] : [];
  switch (row.status) {
    case 'working':
      return ['tell', 'stop', ...session];
    case 'question':
    case 'failed':
      return ['continue', 'ask', 'dismiss', ...session];
    case 'look':
      return own ? ['land_anyway', 'request_changes', 'ask', ...session] : ['continue', 'ask', 'land_anyway', ...session];
    case 'ready':
      return ['merge', 'request_changes', 'ask', ...session];
    case 'stopped':
      return ['continue', 'ask', ...session];
    case 'decision':
      return ['decide'];
    case 'landed':
      return session.length > 0 ? ['ask', 'open_terminal'] : [];
    case 'skipped':
      return row.reason === 'Assigned to you' ? ['take'] : [];
    case 'idle':
      return own ? ['ask', ...session] : ['run'];
    default:
      return session.length > 0 ? ['ask', ...session] : [];
  }
}
