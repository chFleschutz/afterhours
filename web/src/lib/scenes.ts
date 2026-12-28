import type { AppState } from './types/AppState';
import type { Before } from './types/Before';
import type { Finding } from './types/Finding';
import type { IssueRow } from './types/IssueRow';
import type { Milestone } from './types/Milestone';
import type { Moment } from './types/Moment';
import type { Pr } from './types/Pr';
import type { Problem } from './types/Problem';
import type { Project } from './types/Project';
import type { Step } from './types/Step';
import type { StepView } from './types/StepView';
import type { TranscriptEntry } from './types/TranscriptEntry';
import type { TranscriptKind } from './types/TranscriptKind';
import type { Turn } from './types/Turn';

// What the invented app of `core.fake.ts` begins with. The issues are aegis-engine's, their
// states are made up.

export type Scene = {
  state: AppState;
  /** What running issues do right now, by number. */
  now: Map<number, string>;
  /** Issues that wait for another one, by number. */
  after: Map<number, number>;
  /** What a session that runs writes next, over and over. */
  live: TranscriptEntry[];
  /** Turns no issue in the lists stands for. */
  kept: Turn[];
  /** Turns the owner took off the list. */
  dismissed: string[];
  row: typeof row;
  pr: typeof pr;
  project: typeof project;
};

export const SCENES = [
  'welcome',
  'first',
  'evening',
  'morning',
  'quiet',
  'problems',
  'limit',
  'paused',
  'big',
  'finishing',
  'last-question',
  'partial',
  'talk',
] as const;

const TITLES: Record<number, string> = {
  1043: "Let scripts set a character's velocity and its gravity",
  1044: 'Report what a character stands on and touches',
  1045: 'Teleport a body or a character',
  1046: "Resize a character's capsule while it plays",
  1047: 'Add sweeps, a capsule overlap and an all-hits ray cast',
  1048: 'Scale an input axis binding',
  1049: 'Hand a fixed step the presses since the last one',
  1050: 'Add a movement course sample and its device check',
  1035: 'Log what a loading frame waits for',
  999: 'Keep background jobs from slowing the frame loop',
  391: 'Let a submit wait on other queues',
  1036: 'Stage uploads from the jobs that prepare them',
  1037: 'Upload assets on the transfer queue',
  1038: 'Warm the pipeline cache while assets load',
  1009: "Carry the wheel, typed text and the clipboard in the UI's input",
  1010: 'Feed the wheel, typed text and the clipboard to canvases',
  1011: 'Add a `ScrollContainer`',
  1012: 'Add a `LineEdit`',
  1013: 'Add popups and internal children to the control tree',
  1014: 'Add a virtualized `ItemList`',
  1015: 'Add an `OptionButton`',
  1016: 'Add a controls sample scene and its device check',
  1025: 'Leave a game its text shortcuts in editor play mode',
  1026: 'Edit multi-line String fields in the inspector',
  1052: 'Change the scene and quit from a script',
  1053: 'Keep game state across scene changes',
  1054: 'Keep player data between runs',
  1055: 'Keep game state in save games',
  1056: 'Switch the window to fullscreen and back',
  1057: 'Choose the present mode and limit the frame rate',
  1058: "Load, apply and save the player's settings",
  1059: 'Rebind input actions at run time',
  1060: 'Add a menu-to-level sample and its check',
  5: "Add a project page for the Master's thesis",
  6: 'Expand the About page',
  7: 'Expand the short project write-ups',
};

const LOOSE = [
  'Show the GPU time of each pass in the profiler',
  'Warn when a scene has two active cameras',
  'Copy a transform between entities',
  'Name the file when a texture cannot be read',
  'Keep the selection when a scene reloads',
  'Speed up the first build on a clean checkout',
  'Report leaks of physics bodies at shutdown',
  'Draw the light probes in the viewport',
  'Let a prefab override a nested field',
  'Remember the folder of the last import',
  'Sort the assets by size',
  'Explain the frame graph in the docs',
  'Drop the old shader cache on an update',
  'Test the editor on a second monitor with another scale',
];

export const CI_PASSED = 'No session was needed: the checks on GitHub passed.';
const MIN = 60;
const HOUR = 3_600;

export function row(number: number, title = TITLES[number] ?? `Issue ${number}`): IssueRow {
  return {
    number,
    title,
    url: `https://github.com/chFleschutz/aegis-engine/issues/${number}`,
    status: 'idle',
    reason: null,
    question: null,
    since: null,
    step: null,
    pr: null,
    steps: [],
    actions: [],
    talk: null,
  };
}

export function pr(number: number, over: Partial<Pr> = {}): Pr {
  return {
    number,
    url: `https://github.com/chFleschutz/aegis-engine/pull/${number}`,
    head: `c0ffee${number}`,
    into: 'main',
    draft: false,
    checks: 'passed',
    conflicts: false,
    files: 7,
    added: 214,
    removed: 38,
    open_threads: 0,
    resolved_threads: 2,
    findings: [],
    before_merging: [],
    summary: 'Does what the issue asks for and adds a test for it.',
    decided: [],
    changed_checks: [],
    try_it: null,
    ...over,
  };
}

export function project(id: string, name: string, over: Partial<Project> = {}): Project {
  return {
    id,
    name,
    repo: `chFleschutz/${name}`,
    path: `C:\\Workspace\\repos\\${name}`,
    default_branch: 'main',
    activity: 'off',
    paused_because: null,
    problems: [],
    read_at: null,
    milestones: [],
    loose: [],
    settings: { prepare: null, implement: null, gate: null, checks: ['.github/**', '.claude/**'], tests: [] },
    ...over,
  };
}

export function milestone(title: string, issues: IssueRow[], over: Partial<Milestone> = {}): Milestone {
  const code = /^([A-Z]{1,3}\d+):? +/.exec(title);
  return {
    title,
    code: code ? code[1] : null,
    name: code ? title.slice(code[0].length) : title,
    url: 'https://github.com/chFleschutz/aegis-engine/milestone/56',
    phase: 'off',
    issues,
    total: 0,
    landed: 0,
    can_run: 0,
    need_decision: 0,
    yours: 0,
    pr: null,
    own: null,
    refused: null,
    actions: [],
    history: [],
    ...over,
  };
}

/** Steps that follow each other and end at `until`; the last one runs when `runs`. */
function steps(until: number, runs: boolean, ...list: [Step, number, StepView['outcome']?][]): StepView[] {
  let start = until - list.reduce((sum, [, minutes]) => sum + minutes * MIN, 0);
  const seen = new Map<Step, number>();
  return list.map(([step, minutes, outcome], index) => {
    const attempt = (seen.get(step) ?? 0) + 1;
    seen.set(step, attempt);
    const started_at = start;
    start += minutes * MIN;
    const isRunning = runs && index === list.length - 1;
    // Only a red CI needs a session.
    const hasSession = step !== 'ci' || outcome === 'failed';
    return {
      step,
      attempt,
      started_at,
      ended_at: isRunning ? null : start,
      outcome: isRunning ? null : (outcome ?? 'done'),
      transcript: hasSession ? `${step}-${attempt}.${step === 'gate' ? 'log' : 'jsonl'}` : null,
      note: hasSession || isRunning ? null : CI_PASSED,
    };
  });
}

/** An issue that landed at `at`. */
function landed(number: number, at: number, over: Partial<Pr> = {}): IssueRow {
  return {
    ...row(number),
    status: 'landed',
    since: at,
    steps: steps(at, false, ['implement', 44], ['review', 18], ['ci', 9]),
    pr: pr(number + 90, { into: 'milestone/m56-characters-move-like-a-player', ...over }),
  };
}

function working(number: number, step: Step, now: number, ...before: [Step, number, StepView['outcome']?][]): IssueRow {
  const [, minutes] = before.at(-1)!;
  return { ...row(number), status: 'working', step, since: now - minutes * MIN, steps: steps(now, true, ...before) };
}

function waiting(number: number, reason: string): IssueRow {
  return { ...row(number), status: 'waiting', reason };
}

function decision(number: number): IssueRow {
  return { ...row(number), status: 'decision' };
}

/** The last time it was `hour`:`minute`. */
function clockAt(now: number, hour: number, minute: number): number {
  const at = new Date(now * 1000);
  at.setHours(hour, minute, 0, 0);
  const seconds = at.getTime() / 1000;
  return seconds > now ? seconds - 24 * HOUR : seconds;
}

export function entry(kind: TranscriptKind, text: string, nested = false): TranscriptEntry {
  return { kind, text, nested };
}

const CAPSULE_QUESTION = `On a slope of 35° or more, \`SetShape\` refuses to stand the character up with **nothing above it**: the taller capsule sinks 7 mm into the slope, and the issue allows 3 mm. How should it behave?

1. **Lift it onto the slope first** (recommended), then check the new shape at 3 mm. The feet move up by at most 7 mm.
2. **Allow 10 mm everywhere.** The feet stay exactly in place, but a character can also stand up under a beam that is 10 mm too low.

<!-- afterhours -->`;

const FINDINGS: Finding[] = [
  {
    path: 'assets/js/theme.js',
    by: null,
    text: '**The position is restored before the fonts are there.** With the serif font the page grows by about 40 px after that, so a reader far down still jumps by two lines.\n\nWaiting for `document.fonts.ready` fixes it, but then the page visibly moves once. I left it open because the issue does not say which of the two is worse.',
    url: 'https://github.com/chFleschutz/chfleschutz.github.io/pull/44#discussion_r1',
  },
  {
    path: 'layouts/partials/head.html',
    by: 'dependabot',
    text: 'The inline script needs a `nonce` when a content security policy is added later:\n\n```html\n<script nonce="{{ .Site.Params.nonce }}">\n```',
    url: 'https://github.com/chFleschutz/chfleschutz.github.io/pull/44#discussion_r2',
  },
];

const LONG_QUESTION = `## The staging buffer is shared, and the issue assumes it is not

The issue says each job writes into its **own** staging range. In \`upload_context.cpp\` all jobs share one ring, and the ring is only advanced on the main thread. I measured what that costs before I ask:

| Scene | Today | Range per job | One lock-free ring |
|:------|------:|--------------:|-------------------:|
| \`controls.scene\` | 4.1 ms | 1.2 ms | 1.3 ms |
| \`sponza.scene\` | 38.7 ms | 9.8 ms | 11.4 ms |
| \`city_block.scene\` with \`--stream\` | 212.0 ms | 44.1 ms | 47.9 ms |
| Memory held for the whole run | 64 MB | 64 MB × jobs | 128 MB |

This is the place. The assert is what fails as soon as a second job gets here:

\`\`\`cpp
auto UploadContext::allocate(vk::DeviceSize size, vk::DeviceSize alignment) -> StagingRange
{
    // Only the main thread may move the head: the fence of the oldest range is not atomic, and a job that waits for it here would hold a worker of the job system.
    AGX_ASSERT(std::this_thread::get_id() == m_mainThread);
    const auto offset = alignUp(m_head, alignment);
    if (offset + size > m_capacity)
        waitForOldestRange();
    m_head = offset + size;
    return { m_mapped + offset, offset, size };
}
\`\`\`

What I need to know:

1. **A range per job** (recommended). It is what the issue describes, and the fastest.
   - It needs 64 MB for each worker, which is 960 MB on this PC.
   - A cap of 256 MB with a fallback to the shared ring keeps that in check. The issue does not name a cap.
2. **One lock-free ring.** 10 % slower on large scenes and 128 MB in total.
   - It touches \`FrameScheduler\`, which the issue lists under *Out of scope*.
3. **Leave the ring and split the work instead:** jobs prepare the data, the main thread copies it. No new memory, but only a third of the gain.

> Hazards: a wrong fence here shows as corrupted textures, and only on the real GPU.

Whatever you choose, I would write it into \`docs/architecture/uploads.md\`, because the next two issues (#1037 and #391) build on it. Is that all right, too?`;

const ANSWER = [
  entry('owner', 'Would the feet still snap back to the ground after the lift?'),
  entry('tool', 'Grep stickToFloor'),
  entry('output', 'aegis/physics/physics_system.cpp:412 (+3 lines)'),
  entry('say', 'Yes. `ExtendedUpdate` runs in the same step and puts them back on the slope, because the lift is far below the 0.5 m it searches.'),
  entry('owner', 'And on a moving platform?'),
  entry('tool', 'Read C:\\Workspace\\repos\\aegis-engine.worktrees\\1046-resize\\tests\\physics\\character.test.cpp'),
  entry('output', '#include <doctest/doctest.h> (+611 lines)'),
];

/** What session `file` of an issue wrote. */
export function transcript(issue: number, file: string, of: IssueRow | null): TranscriptEntry[] {
  const folder = `C:\\Workspace\\repos\\aegis-engine.worktrees\\${issue}-work\\`;
  const started = [entry('session', 'session started (claude-opus-5-5)')];
  const before: TranscriptEntry[] = [];
  for (let step = 0; step < 8; step++) {
    before.push(entry('say', ['I read the issue and the code it names first.', 'The tests of the untouched tree pass.', 'Now the change itself.', 'The tests cover the new path as well.'][step % 4]));
    for (let call = 0; call < 7; call++) {
      before.push(
        entry('tool', [`Read ${folder}aegis\\physics\\physics_system.cpp`, `Edit ${folder}aegis\\physics\\forces.cppm`, 'Bash cmake --build --preset windows-clang-debug --target aegis-tests'][call % 3]),
        entry('output', ['module; (+840 lines)', 'The file was updated.', '[212/212] Linking aegis-tests.exe'][call % 3]),
      );
    }
  }
  const step = file.split('-')[0];
  if (file.endsWith('.log') && file !== 'setup.log') return [entry('plain', 'Test project C:/Workspace/repos/aegis-engine/build'), entry('plain', '100% tests passed, 0 tests failed out of 812')];
  if (file === 'setup.log') return [entry('plain', 'npm ci'), entry('plain', 'added 212 packages in 9 s')];
  if (of?.status === 'question' || of?.question) {
    const words = of.question ?? CAPSULE_QUESTION;
    const end = [
      ...started,
      ...before,
      entry('say', issue === 1046 ? '`resizeCharacter` works on flat ground and under the beam. On a slope it does not, and the issue only allows raising the depth for a character on a floor.' : 'I stop here: the issue and the code disagree about who owns the staging buffer.'),
      entry('tool', 'Bash gh issue comment --body-file question.md'),
      entry('output', 'https://github.com/chFleschutz/aegis-engine/issues/1046#issuecomment-1'),
      entry('say', words.replace('<!-- afterhours -->', '').trim()),
      entry('session', 'session finished'),
      entry('result', words.replace('<!-- afterhours -->', '').trim()),
    ];
    return of.talk ? [...end, ...ANSWER] : end;
  }
  if (step === 'review') {
    return [
      ...started,
      entry('say', 'The contacts are read after `ExtendedUpdate`, so a character that was pushed in the same step reports the wall it touches now. That matches the issue.'),
      entry('tool', 'Bash gh pr diff 1136'),
      entry('output', 'diff --git a/aegis/physics/queries.cppm (+302 lines)'),
      entry('tool', `Read ${folder}aegis\\physics\\queries.cppm`),
      entry('output', 'export module aegis.physics:queries; (+188 lines)'),
      entry('tool', `Read ${folder}tests\\physics\\character.test.cpp`),
      entry('output', '#include <doctest/doctest.h> (+611 lines)'),
      entry('tool', 'Bash ctest --preset windows-clang-debug -L "^physics$"'),
      entry('error', 'character: ground velocity on a turning platform FAILED (+14 lines)'),
      entry('say', "One finding: `characterGround` returns the platform's velocity at its centre and not at the contact, which is wrong on a turning platform. I am fixing it and adding a test."),
      entry('tool', `Edit ${folder}aegis\\physics\\queries.cppm`),
      entry('output', 'The file was updated.'),
    ];
  }
  if (step === 'finish') {
    return [
      ...started,
      entry('say', 'All 8 issues are in. I bring `main` in first, then run everything that needs the real GPU.'),
      entry('tool', 'Bash git merge origin/main'),
      entry('output', 'Merge made by the ort strategy. (+12 lines)'),
      entry('tool', 'Bash ctest --preset windows-clang-release -L gpu'),
      entry('output', '100% tests passed, 0 tests failed out of 64 (+70 lines)'),
      entry('say', 'The GPU tests pass. Now I play the movement course once and write down how to try it.'),
      entry('tool', 'Bash Examples.exe --scene scenes/course.scene --frames 600'),
    ];
  }
  if (of?.status === 'failed') {
    return [
      ...started,
      ...before,
      entry('say', 'The build stops in a file I did not touch. I look for the reason.'),
      entry('tool', 'Bash cmake --build --preset windows-clang-debug'),
      entry('error', "error: no member named 'timeline' in 'vk::SemaphoreSubmitInfo' (+37 lines)"),
      entry('session', 'session ended: error max turns'),
    ];
  }
  if (of?.status === 'working') {
    return [
      ...started,
      entry('say', "`AxisBinding` is a struct now, and the gamepad's dead zone is applied before the scale. The project file reader comes next."),
      entry('tool', `Edit ${folder}aegis\\platform\\input_map.cppm`),
      entry('output', 'The file was updated.'),
      entry('tool', `Edit ${folder}aegis\\platform\\input_state.cpp`),
      entry('output', 'The file was updated.'),
      entry('tool', 'Bash cmake --build --preset windows-clang-debug --target aegis-tests'),
    ];
  }
  return [...started, ...before, entry('say', `Opened [pull request #${issue + 90}](https://github.com/chFleschutz/aegis-engine/pull/${issue + 90}). Its checks run.`)];
}

const LIVE = [
  entry('output', '[188/188] Linking aegis-tests.exe'),
  entry('tool', 'Bash ctest --preset windows-clang-debug -L "^input$"'),
  entry('output', '100% tests passed, 0 tests failed out of 41 (+44 lines)'),
  entry('say', 'The tests pass. A binding without a scale reads as before, so old project files stay valid.'),
  entry('tool', 'Read docs/input.md'),
  entry('output', '# Input (+96 lines)'),
];

function moment(at: number, kind: Moment['kind'], issue: number | null = null, size: [number, number] | null = null): Moment {
  return { at, kind, issue, size };
}

export function scene(name: string, now: number): Scene {
  const time = (hour: number, minute: number) => clockAt(now, hour, minute);
  const world: Scene = {
    state: {
      version: '0.2.0',
      projects: [],
      turns: [],
      working: [],
      at_once: 2,
      most_at_once: 4,
      claude: { limited_until: null, five_hours: 31, week: 18, sign_in_ends: null, problem: null },
      notifications: true,
      paused_together: false,
      left_at: null,
    },
    now: new Map(),
    after: new Map([
      [1044, 1043],
      [1045, 1044],
      [1046, 1045],
      [1047, 1046],
      [1049, 1048],
      [1050, 1049],
    ]),
    live: LIVE,
    kept: [],
    dismissed: [],
    row,
    pr,
    project,
  };
  const { state } = world;
  const M56 = 'M56: Characters move like a player';
  const later = () => [
    milestone('M55: Loading spares the frame loop', [row(1035), decision(999), decision(391), decision(1036), decision(1037), waiting(1038, 'Waits for #1037')]),
    milestone('M57: A game runs its own flow', [1052, 1053, 1054, 1055, 1056, 1057, 1058, 1059, 1060].map((number) => row(number))),
  ];
  const loose = (count: number) =>
    Array.from({ length: count }, (_, index): IssueRow => {
      const issue = row(700 + index * 7, LOOSE[index % LOOSE.length]);
      if (index % 9 === 4) return { ...issue, status: 'skipped', reason: 'Assigned to you' };
      if (index % 9 === 7) return { ...issue, status: 'decision' };
      return issue;
    });
  const aegis = (milestones: Milestone[], over: Partial<Project> = {}) =>
    project('chfleschutz/aegis-engine', 'aegis-engine', { milestones, loose: loose(38), read_at: now - 40, ...over });
  const site = (over: Partial<Project> = {}) =>
    project('chfleschutz/chfleschutz.github.io', 'chfleschutz.github.io', { loose: [row(6), row(7)], read_at: now - 55, ...over });
  const thesisPage: IssueRow = {
    ...row(5),
    status: 'ready',
    since: time(5, 20),
    steps: steps(time(5, 20), false, ['implement', 26], ['review', 11], ['ci', 10]),
    pr: pr(31, {
      checks: 'none',
      files: 4,
      added: 164,
      removed: 3,
      summary: 'Adds the page for the thesis on GPU-driven rendering with mesh shaders: summary, two figures, the PDF and a link from the project list.',
      before_merging: [{ issue: null, text: 'Upload `thesis.pdf` to the release *v1.0*. The page links to it there.' }],
      decided: [{ issue: null, text: 'The page sits first in the project list.', undo: 'its `weight` in the front matter' }],
    }),
  };
  const evening = () => {
    world.now.set(1043, 'Edit forces.cppm').set(1048, 'Bash cmake --build');
    return milestone(
      M56,
      [
        working(1043, 'implement', now, ['implement', 7]),
        waiting(1044, 'Waits for #1043, same area'),
        waiting(1045, 'Waits for #1043, same area'),
        waiting(1046, 'Waits for #1043, same area'),
        waiting(1047, 'Waits for #1043, same area'),
        working(1048, 'implement', now, ['implement', 6]),
        waiting(1049, 'Waits for #1048'),
        waiting(1050, 'Waits for #1049'),
      ],
      { phase: 'working', history: [moment(now - 7 * MIN, 'started'), moment(now - 7 * MIN, 'started', 1043), moment(now - 7 * MIN + 20, 'started', 1048)] },
    );
  };
  const m56 = () => {
    world.now.set(1044, 'Read physics_system.cpp').set(1048, 'Bash cmake --build');
    return milestone(
      M56,
      [
        {
          ...row(1046),
          status: 'question',
          question: CAPSULE_QUESTION,
          since: time(2, 20),
          steps: steps(time(2, 20), false, ['implement', 41, 'stopped']),
        },
        working(1044, 'review', now, ['implement', 52], ['review', 9]),
        working(1048, 'implement', now, ['implement', 22]),
        waiting(1047, 'Waits for #1044, same area'),
        waiting(1049, 'Waits for #1048'),
        waiting(1050, 'Waits for #1049'),
        landed(1043, time(1, 5), {
          files: 11,
          added: 412,
          removed: 38,
          decided: [{ issue: null, text: "A character's velocity reads zero until its first physics step.", undo: '`physics::linearVelocity` in `forces.cppm`' }],
        }),
        landed(1045, time(3, 2), { files: 5, added: 188, removed: 12, decided: [{ issue: null, text: 'A teleport wakes a sleeping body.', undo: 'the activation flag in `physics::teleport`' }] }),
      ],
      {
        phase: 'working',
        history: [
          moment(time(23, 12), 'started'),
          moment(time(23, 13), 'started', 1043),
          moment(time(1, 5), 'landed', 1043, [412, 38]),
          moment(time(1, 6), 'started', 1045),
          moment(time(1, 6) + 8, 'started', 1046),
          moment(time(2, 20), 'asked', 1046),
          moment(time(3, 2), 'landed', 1045, [188, 12]),
          moment(time(6, 1), 'started', 1044),
          moment(time(6, 1) + 12, 'started', 1048),
        ],
      },
    );
  };
  const tools = [1009, 1010, 1011, 1013, 1014, 1015, 1012, 1016, 1026, 1025];
  const m53 = (before_merging: Before[] = []) => {
    const at = time(4, 48);
    const own = pr(1042, {
      files: 85,
      added: 9_715,
      removed: 460,
      resolved_threads: 14,
      summary: 'Gives the editor and games the controls that tools need: scrolling, text fields, lists, popups and option buttons.',
      decided: [
        { issue: 1016, text: 'The reference image `controls.png` is committed without your look.', undo: 'record it again or drop its test' },
        { issue: 1015, text: 'A long option in an OptionButton is cut with an ellipsis, so the button does not grow with its items.', undo: '`OptionButton::contentMinimumSize`' },
        { issue: 1013, text: 'Escape in a popup leaves the text field first. The next Escape closes the popup.', undo: 'the Escape branch of `ControlTree::handleInput`' },
        { issue: 1014, text: 'The list draws one row more than fits above and below.', undo: '`ItemList::overscan`' },
        { issue: 1011, text: 'The wheel scrolls three rows, as Windows does by default.', undo: '`ScrollContainer::wheelStep`' },
        { issue: 1012, text: 'A double-click selects a word up to the next space or punctuation.', undo: '`LineEdit::wordAt`' },
        { issue: 1026, text: 'Enter makes a new line in the inspector, Ctrl+Enter ends the edit.', undo: '`StringEditor::handleKey`' },
        { issue: 1025, text: 'Play mode leaves Ctrl+C and Ctrl+V to the game.', undo: 'the list in `EditorShortcuts::inPlayMode`' },
      ],
      changed_checks: [
        { issue: 1016, commits: [], files: [{ path: 'tests/render_passes/snapshots/controls.txt', what: '+4 −1' }, { path: 'tests/ui/controls.test.cpp', what: '−7' }], more: 0 },
        { issue: null, commits: ['ca8bbd8'], files: [{ path: 'tests/device/main.cpp', what: '+12 −0' }], more: 0 },
      ],
      before_merging,
      try_it: 'Scroll the settings, open *Quality*, type a name and press Enter.\n\n```\nExamples.exe --scene scenes/controls.scene\n```',
    });
    return milestone('M53: UI for tools', tools.map((number, index) => landed(number, time(23, 30) + index * 25 * MIN, { into: 'milestone/m53-ui-for-tools' })), {
      phase: 'ready',
      pr: own,
      own: { ...row(1042, 'UI for tools'), url: own.url, status: 'idle', since: at, pr: own, steps: steps(at, false, ['finish', 31], ['gate', 12], ['ci', 14]) },
      history: [moment(time(4, 3), 'started', 1042), moment(at, 'ready')],
    });
  };

  switch (name) {
    case 'welcome':
      break;
    case 'first':
      state.projects = [
        aegis([milestone(M56, [1043, 1044, 1045, 1046, 1047, 1048, 1049, 1050].map((number) => row(number))), ...later()]),
      ];
      break;
    case 'evening':
      state.projects = [aegis([evening(), ...later()], { activity: 'working' })];
      break;
    case 'quiet':
      state.projects = [aegis([evening(), ...later()], { activity: 'working' }), site()];
      state.left_at = now - 5 * MIN;
      break;
    case 'limit': {
      const running = evening();
      state.projects = [aegis([running, ...later()], { activity: 'working' })];
      state.claude = { ...state.claude, limited_until: now + 2 * HOUR + 18 * MIN, five_hours: 100, week: 64 };
      break;
    }
    case 'finishing':
    case 'last-question':
    case 'partial': {
      const at = now - 12 * MIN;
      const draft = pr(1103, { draft: true, checks: 'none', summary: null, files: 41, added: 2_204, removed: 310 });
      world.now.set(1103, 'Bash Examples.exe --scene scenes/course.scene');
      state.projects = [
        aegis(
          [
            milestone(M56, [1043, 1045, 1044, 1048, 1046, 1047, 1049, 1050].map((number, index) => landed(number, at - (8 - index) * 40 * MIN)), {
              phase: 'finishing',
              pr: draft,
              own: { ...row(1103, 'Characters move like a player'), url: draft.url, status: 'working', step: 'finish', since: at, pr: draft, steps: steps(now, true, ['finish', 12]) },
              history: [moment(at - 60, 'landed', 1050, [96, 4]), moment(at, 'started', 1103)],
            }),
            ...later(),
          ],
          { activity: 'working' },
        ),
      ];
      if (name === 'partial') {
        const [open] = state.projects[0].milestones;
        const asks = open.issues.find((issue) => issue.number === 1046)!;
        Object.assign(asks, { status: 'question', question: CAPSULE_QUESTION, since: at - 60 * MIN, pr: null, steps: steps(at - 60 * MIN, false, ['implement', 21, 'stopped']) });
        Object.assign(open.own!, { status: 'look', reason: '7 of 8 issues are in it', step: null, since: now, steps: steps(now, false, ['finish', 12]) });
      }
      if (name === 'last-question') {
        Object.assign(state.projects[0].milestones[0].own!, { status: 'question', question: CAPSULE_QUESTION, step: null, steps: steps(now, false, ['finish', 12, 'stopped']) });
        const before = [
          { issue: 1016, text: 'Add the secret `DEVICE_FARM_TOKEN` to the repository. Without it the new job `device-check` fails on every pull request after this one.' },
          { issue: 1025, text: 'Run the migration of your own projects once: `Examples.exe --migrate-shortcuts`' },
        ];
        state.projects[0].milestones.unshift(m53(before));
        // Only the owner can hand these over.
        for (const issue of state.projects[0].milestones[3].issues.slice(0, 2)) Object.assign(issue, { status: 'skipped', reason: 'Assigned to you' });
      }
      break;
    }
    case 'paused': {
      const running = m56();
      const failed = (number: number, at: number, reason: string): IssueRow => ({
        ...row(number),
        status: 'failed',
        reason,
        since: at,
        steps: steps(at, false, ['implement', 38], ['review', 12], ['ci', 11, 'failed'], ['ci', 9, 'failed'], ['ci', 13, 'failed']),
        pr: pr(number + 90, { checks: 'failed', into: 'milestone/m56-characters-move-like-a-player' }),
      });
      running.issues = running.issues.map((issue) => {
        if (issue.number === 1044) return failed(1044, time(4, 10), 'CI is still red after 3 sessions');
        if (issue.number === 1048) return { ...failed(1048, time(5, 2), 'The session ended without a pull request'), steps: steps(time(5, 2), false, ['implement', 67, 'failed']), pr: null };
        return issue;
      });
      state.projects = [aegis([running, ...later()], { activity: 'paused', paused_because: '#1044 and #1048 failed one after the other' }), site()];
      state.left_at = time(23, 10);
      break;
    }
    case 'talk': {
      const running = m56();
      const asked = running.issues[0];
      asked.talk = { transcript: 'implement-1.jsonl', since: now - 20, terminal: false };
      state.projects = [aegis([running, ...later()], { activity: 'working' }), site({ loose: [thesisPage, row(6), row(7)] })];
      break;
    }
    case 'problems': {
      const problem = (kind: Problem['kind'], text: string, fix: Problem['fix']): Problem => ({ kind, text, fix });
      state.projects = [
        aegis([evening(), ...later()], { activity: 'working', read_at: now - 50 * MIN, problems: [problem('offline', 'GitHub cannot be reached. The work goes on by itself as soon as it can.', 'retry')] }),
        site({ read_at: null, loose: [], problems: [problem('gh_signed_out', 'You are not signed in to GitHub on this PC.', 'sign_in_github')] }),
        project('c:/workspace/repos/light-probe', 'light-probe', { repo: null, problems: [problem('folder_gone', 'The folder C:\\Workspace\\repos\\light-probe is gone or was moved.', 'choose_folder')] }),
        project('c:/workspace/notes', 'notes', { repo: null, problems: [problem('no_remote', 'This folder has no repository on GitHub. Create one there and push to it, then look again.', 'retry')] }),
      ];
      state.claude = { ...state.claude, five_hours: null, week: null, problem: problem('claude_signed_out', 'You are signed out of Claude. No session starts before you sign in.', 'sign_in_claude') };
      break;
    }
    case 'big':
      big(world, now, aegis);
      break;
    default: {
      // morning
      const look: IssueRow = {
        ...row(41, 'Keep the reader on the page when the theme changes'),
        status: 'look',
        reason: 'The review left 2 findings open',
        since: time(4, 30),
        steps: steps(time(4, 30), false, ['implement', 19], ['review', 14], ['ci', 6]),
        pr: pr(44, { files: 3, added: 58, removed: 21, open_threads: 2, resolved_threads: 3, findings: FINDINGS, into: 'main', summary: 'Stores the scroll position before the theme changes and restores it after.' }),
      };
      const failed: IssueRow = {
        ...row(38, 'Build the site with the new image pipeline'),
        status: 'failed',
        reason: 'CI is still red after 3 sessions',
        since: time(3, 41),
        steps: steps(time(3, 41), false, ['implement', 31], ['review', 9], ['ci', 6, 'failed'], ['ci', 5, 'failed'], ['ci', 7, 'failed']),
        pr: pr(45, { checks: 'failed', files: 12, added: 302, removed: 288 }),
      };
      state.projects = [
        aegis([m53(), m56(), ...later()], { activity: 'working' }),
        site({ loose: [failed, look, thesisPage, row(6), row(7)] }),
      ];
      state.left_at = time(23, 10);
      state.claude.sign_in_ends = now + 5 * 24 * HOUR;
      world.kept = [
        { project: 'chfleschutz/chfleschutz.github.io', subject: { kind: 'issue', id: 29 }, kind: 'worktree_kept', title: 'Move the fonts into the repository', reason: 'Its worktree has changes that are not committed', since: time(6, 40) },
      ];
    }
  }
  return world;
}

/** More of everything: 4 projects, 80 issues, very long titles and a very long question. */
function big(world: Scene, now: number, aegis: (milestones: Milestone[], over?: Partial<Project>) => Project) {
  const { state } = world;
  const long = [
    'Make the renderer pick the present mode per monitor when the window spans two of them with different refresh rates and one supports variable refresh',
    'Rückwärtskompatibilitätsprüfungen für `SceneSerializationContextDescriptor` und alle abgeleiteten Klassen im Editor nachholen',
    'aegis::rendering::RenderGraphResourceAliasingTransientAllocationBarrierBatcherImplementationDetail',
  ];
  const number = (index: number) => 1200 + index;
  const many = Array.from({ length: 34 }, (_, index): IssueRow => {
    const issue = row(number(index), index < 3 ? long[index] : LOOSE[index % LOOSE.length]);
    if (index === 0) return { ...issue, status: 'question', question: LONG_QUESTION, since: now - 7 * HOUR, steps: steps(now - 7 * HOUR, false, ['implement', 74], ['implement', 21, 'stopped']) };
    if (index === 1) return { ...working(number(1), 'ci', now, ['implement', 134], ['review', 41], ['ci', 12, 'failed'], ['ci', 10, 'failed'], ['ci', 6]), title: long[1], pr: pr(1291, { checks: 'running', into: 'milestone/m61-everything-the-renderer-still-owes' }) };
    if (index === 2) return { ...working(number(2), 'implement', now, ['implement', 171]), title: long[2] };
    if (index < 14) return { ...issue, status: 'waiting', reason: `Waits for #${number(index - 1)}, same area` };
    if (index < 17) return { ...issue, status: 'decision' };
    if (index === 17) return { ...issue, status: 'skipped', reason: 'Written by someone else' };
    if (index === 18) return { ...issue, status: 'stopped', reason: 'Stopped by you', steps: steps(now - 9 * HOUR, false, ['implement', 12, 'killed']) };
    return { ...landed(number(index), now - (40 - index) * 20 * MIN), title: issue.title };
  });
  world.now.set(number(1), 'Waits for CI').set(number(2), 'Edit render_graph_resource_aliasing_transient_allocation.cpp');
  const history = Array.from({ length: 24 }, (_, index) => moment(now - (24 - index) * 70 * MIN, 'landed', number(19 + (index % 15)), [80 + index * 13, index * 5]));
  state.projects = [
    aegis(
      [
        milestone('M61: Everything the renderer still owes, collected from two years of notes, reviews and half-finished branches', many, {
          phase: 'working',
          history: [moment(now - 30 * HOUR, 'started'), ...history],
        }),
        milestone('Milestone without a code', [row(1301, 'One issue')], { refused: '#1042 is already open for this milestone, merge or close it first' }),
        milestone('M57: A game runs its own flow', [1052, 1053, 1054, 1055, 1056, 1057, 1058, 1059, 1060].map((id) => row(id))),
      ],
      { activity: 'working' },
    ),
    project('chfleschutz/a-repository-with-a-name-that-is-longer-than-the-list', 'a-repository-with-a-name-that-is-longer-than-the-list', {
      activity: 'paused',
      read_at: now - 30,
      milestones: [
        milestone('v2: Second version', Array.from({ length: 21 }, (_, index) => (index < 9 ? landed(300 + index, now - 20 * HOUR) : { ...row(300 + index, LOOSE[index % 14]), status: 'next' as const })), { phase: 'working' }),
      ],
      loose: [{ ...working(290, 'review', now, ['implement', 12], ['review', 3]), title: 'Answer an issue while its project is paused' }],
    }),
    project('chfleschutz/chfleschutz.github.io', 'chfleschutz.github.io', {
      read_at: now - 55,
      loose: [
        { ...row(5), status: 'ready', since: now - 5 * HOUR, steps: steps(now - 5 * HOUR, false, ['implement', 26], ['review', 11], ['ci', 10]), pr: pr(31, { conflicts: true, files: 212, added: 18_402, removed: 9_911 }) },
        row(6),
      ],
    }),
    project('chfleschutz/just-opened', 'just-opened'),
  ];
  world.now.set(290, 'Bash gh pr diff');
  world.kept = [{ project: state.projects[0].id, subject: { kind: 'issue', id: number(19) }, kind: 'worktree_kept', title: many[19].title, reason: 'Not all of its folder could be deleted, a program may still use it', since: now - 2 * HOUR }];
  state.at_once = 4;
  state.left_at = now - 9 * HOUR;
  state.claude = { ...state.claude, five_hours: 71, week: 93 };
}
