# afterhours

A Windows app that takes the issues of GitHub milestones to one reviewed pull request per
milestone, a few at once, by running `claude -p` sessions on the owner's PC. The owner opens a
folder, presses Run on a milestone and later merges its PR; the window shows what runs, what
comes next and what waits for them.

The behaviour is specified in the design doc: https://claude.ai/artifact/M4x4c6qTjhe3ZYPKizMUyk
("Automated implementation pipeline: design"). When code and doc disagree, ask; do not guess.

## Commands

| What | Command |
|---|---|
| Full check (run before every commit; CI runs the same) | `bash scripts/check.sh` |
| Quick Rust feedback | `cargo check` |
| Rust tests (also regenerates `web/src/lib/types`) | `cargo test` |
| Run the app on a project | `cargo run -- <folder>` (debug builds keep their data in `~/.afterhours-dev`) |
| Release build | `cd web && npm run build`, then `cargo build --release --features custom-protocol` |
| The page alone, on invented data | `cd web && npm run dev`, then `?scene=morning` (scenes in `scenes.ts`) |
| Page type check / tests / build | `cd web && npm run check` / `npm test` / `npm run build` |
| The whole app on invented projects | `cargo run --example demo` |
| Smoke test of that: the real window, page, tray and host (page built first) | `cargo build --example demo && node scripts/smoke.mjs target/debug/examples/demo.exe` |
| Trial sandbox: a throwaway repository whose milestone reaches every ending (writes to GitHub; running it spends tokens) | `bash scripts/sandbox.sh create`, then `reset` / `issues` / `issues-2` / `break-main` / `push-main` |

`AFTERHOURS_HOME=<folder>` gives the app another data folder, so a trial runs beside the owner's app.

## Words

- **Entry:** what the owner switched on, a milestone or one issue.
- **Round:** one branch of a milestone (`milestone/…`) from its creation to the merge of its PR.
- **Partial:** a round while open issues of its milestone, other than an `idea`, are not in its
  branch. Its PR stays a draft until they are, or until the owner accepts it as it is.
- **Land:** the driver merges an issue's PR into its round's branch, by itself.
- **Merge:** a PR goes into the default branch. Only the owner's click does that.
- **Own work:** the driver's work on the round's PR (last tests, conflicts, changes the owner asked
  for). It goes by the PR's number wherever an issue goes by its own.
- **Gate:** the command a project may set that has to pass on a round's PR before it is ready.
  (`land_gate` and `owner_gate` are other things: the rules for a landing and a merge.)
- **Turn:** something that waits for the owner.

## Layout

One Rust crate with a Tauri 2 window, no `src-tauri/`, and the Svelte page in `web/`, which the
executable embeds. There is no server and no port.

The app around the projects:

| Module | Job |
|---|---|
| `src/main.rs`, `src/app.rs` | From the command line to the open window, in the order that matters |
| `src/launch.rs` | Command line, the detached copy that gives a shell its prompt back, the start at Windows sign-in |
| `src/shell.rs` | Everything Tauri: window, tray, toasts, taskbar number, the page's commands |
| `src/host.rs` | All open projects together: the state the page gets, sign-in checks, `app.json`, quitting. Knows no Tauri |
| `src/project.rs` | One open project and its problems; the `Engine` and `Driver` traits, with fakes |
| `src/engine.rs` | The real `Engine`: run log, GitHub, `claude` and git for `pipeline::start`, with `view` in front |
| `src/home.rs`, `src/folder.rs`, `src/tools.rs`, `src/log.rs` | Data folder and lock; any folder to its checkout and repository; `gh`, `claude`, Git Bash, Explorer and VS Code behind the `Tools` trait; the log file |
| `src/awake.rs`, `src/quiet.rs`, `src/clock.rs` | Keeps the PC awake while something runs; child processes without a console window; the time |
| `web/` | The page. `core.ts` is the only file that knows Tauri, `core.fake.ts` stands in for it with `scenes.ts`; `words.ts` has what the statuses read like |
| `examples/demo.rs`, `scripts/smoke.mjs` | The whole app on invented projects, and the test that drives it |

The driver of one project:

| Module | Job |
|---|---|
| `src/pipeline.rs`, `src/pipeline/` | The driver task, the GitHub poller, `worker` (what comes next), `run` (one issue through its steps), `job` and `prompts` (pure), `handle` (what the owner does) |
| `src/state.rs` | What the driver knows, and the pure rules that change it: `apply`, `apply_event`, `apply_read` |
| `src/picker.rs` | What may start and why not (`held`), when own work is due, and what speaks against starting a round (`against_running`) |
| `src/landing.rs` | When a PR may land or merge (`land_gate`, `owner_gate`), and the text of a round's PR |
| `src/changes.rs` | Which tests and checks a round's commits changed, and for which issue |
| `src/view.rs` | From the driver's state to what the page shows: every status, reason and action |
| `src/machine.rs` | What all projects share: places for sessions, the usage limit, the Claude sign-in |
| `src/github.rs`, `src/github/` | One read per repository and the driver's writes behind the `Github` trait; which PR belongs to which issue; what a PR's checks and remarks say; the fake |
| `src/runner.rs` | `claude` sessions behind the `Runner` trait: transcripts, Job Objects, resume, the rules they may not break; recorded streams in `tests/fixtures/stream-json/` |
| `src/worktree.rs` | Branch names, `<checkout>.worktrees/`, the owner's prepare and gate commands, what a session left on its branch and the push of it, what a round's commits changed, removal after the merge, behind the `Workspace` trait |
| `src/store.rs` | The run log in SQLite, one per repository. Migrations are never edited, only added |
| `src/transcript.rs` | A session's stream-json file as entries for the page |
| `src/model.rs` | Types shared with the page, exported to TypeScript by ts-rs |
| `src/plugin.rs`, `plugin/` | The plugin every session loads: the `implement`, `review`, `fix-ci` and `finish` skills, `ISSUE-FORMAT.md`, and the `Stop` hook in `plugin/hooks/` that holds an implement session until its PR is open or its question asked. Release builds embed it, debug builds use the folder |
| `.claude/skills/` | Skills for working on afterhours itself, not shipped: `/implement <issue>` takes an issue to a PR for the owner to review |

## Conventions

- `bash scripts/check.sh` must pass: rustfmt, clippy with `-D warnings`, tests, svelte-check with
  `--fail-on-warnings`, the page's tests and its build.
- Keep rules in pure functions (`state`, `picker`, `landing`, `view`) and test them directly. GitHub,
  `claude`, git and the PC go behind traits with in-memory fakes; tests never call the network,
  spend tokens or touch a real repository. Each rule in the design doc's "Safety and failures"
  section gets a test.
- The page decides nothing: what it shows or offers comes from `view.rs`, by the same functions the
  driver goes by.
- **Nothing reaches the default branch without the owner's click.** No skill merges a PR
  (`gh pr merge`) or renames the branch, and `runner::denied` keeps sessions from it.
- Shared types live in `src/model.rs` with `#[ts(export)]`. Never edit `web/src/lib/types/` by hand;
  run `cargo test` and commit the regenerated files with the change.
- No setup: the owner opens a folder and that is all. A new setting needs a default that fits most
  projects; what a project needs its sessions to know belongs in its own `CLAUDE.md`.
- Start every child process through `quiet::command`, or a console window flashes (clippy refuses
  the bare `Command::new`). Process trees are killed through Job Objects. Paths may contain spaces.
- Never hold a lock or a watch borrow while asking a Tauri window something from another thread: the
  window's thread may wait for the same lock.
- Svelte 5 runes only (`$state`, `$derived`, `$effect`, `$props`, snippets, `onclick=`). The
  compiler runs in runes mode, so `export let`, `$:` and `on:click` fail to build.
- Add a dependency only when a feature needs it, with `cargo add` / `npm install -D`.
- A project may set its own implement prompt (one placeholder, `{issue}`). The driver relies only on
  its contract: work on the current branch without renaming it; end with an open PR against the named
  base that closes the issue, or stop by commenting the question, adding `needs-design` and
  unassigning; never merge.
- The skills in `plugin/` are project-neutral: a target project's own `CLAUDE.md` / `AGENTS.md` says
  how to build and test it.
