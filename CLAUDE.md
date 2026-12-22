# afterhours

A local daemon that takes the issues of the queued GitHub milestones to merged or
ready-for-review PRs, up to four at once, by running `claude -p` sessions on the owner's
Windows PC. A web
dashboard (PC and phone) shows what runs now, what runs next and what needs the owner.

The behaviour is specified in the design doc: https://claude.ai/artifact/M4x4c6qTjhe3ZYPKizMUyk
("Automated implementation pipeline: design"). When code and doc disagree, ask; do not guess.

## Commands

| What | Command |
|---|---|
| Full check (run before every commit; CI runs the same) | `bash scripts/check.sh` |
| Quick Rust feedback | `cargo check` |
| Rust tests (also regenerates `web/src/lib/types`) | `cargo test` |
| Run the daemon | `cargo run -- serve` (dashboard at http://127.0.0.1:7400) |
| CLI against a running daemon | `cargo run -- status`, `start [milestone]`, `pause`, `stop [issue]`, `queue` (`add` / `remove` / `first <milestone>`), `parallel <n>`, `reply <issue> <text>`, `hand-back <issue>`, `logs [issue]` |
| Point afterhours at a project (run in its checkout) | `afterhours init [--force]` |
| Set up the PC and a project | `afterhours install` / `uninstall` (logon task), `afterhours labels` |
| Trial sandbox: a throwaway repository with a milestone that reaches the three endings and a second one to run beside it (writes to GitHub) | `bash scripts/sandbox.sh create`, then `reset` / `issues` / `issues-2` / `break-main` / `push-main` |
| Dashboard dev server (forwards `/api` to the daemon) | `cd web && npm run dev` |
| Dashboard type check / build | `cd web && npm run check` / `npm run build` |

## Layout

One Rust crate, two apps: the `afterhours` executable (daemon + CLI) and the Svelte dashboard
in `web/`, which the daemon serves (embedded into release builds with rust-embed).

| Module | Job |
|---|---|
| `src/main.rs` | CLI: `init`, `serve`, `status`, `start`, `pause`, `stop`, `queue`, `parallel`, `reply`, `hand-back`, `logs`, `install`, `uninstall`, `labels` |
| `src/init.rs` | `init`: repository from the `origin` remote (`github_repo`), the config file it writes (`render_config`), labels and the checks it reports |
| `src/model.rs` | Types shared with the dashboard; exported to TypeScript by ts-rs |
| `src/pipeline.rs` | Driver task, GitHub poller and the worker that starts one task per running issue (worktree, implement, review, CI, merge or hand over), and between issues merges what the gate lets through, retargets stacked PRs and removes merged PRs' worktrees; `apply` / `apply_read` / `apply_event`, `implement_outcome`, `ci_next`, `merge_gate`, `start_job` and `to_resume` are the pure rules; `Handle::reply` hands an issue back with the owner's message for its next session, `Handle::talk` gives it to the session that runs or has an idle one answer without going on, `Handle::open_terminal` opens it in a window |
| `src/api.rs` | HTTP routes, SSE stream, embedded dashboard files |
| `src/client.rs` | CLI's API client, the terminal status view and `logs`' step list and transcript text |
| `src/setup.rs` | `install` / `uninstall`: the hidden Task Scheduler task that runs `serve` at logon (`task_xml`, `schtasks`); `labels`: the pipeline's labels a repository lacks |
| `src/config.rs` | `config.toml` (see `config.example.toml`), by default at `%LOCALAPPDATA%\afterhours\config.toml` |
| `src/github.rs` | GitHub reads and the driver's own writes (an issue's labels and assignee, update-branch, retarget, merge), and the repository labels `labels` creates behind the `Github` trait (GraphQL and REST, fake for tests) |
| `src/picker.rs` | Pure ready rule, pick order within and across the queued milestones, the limit on waiting PRs, stacking on a waiting PR, handed-back issues and the dashboard groups GitHub decides |
| `src/worktree.rs` | Branch names, `<checkout>.worktrees/` paths, `git worktree add` and the setup command, and removal after the merge (refused on uncommitted or unpushed work) behind the `Workspace` trait (fake for tests) |
| `src/runner.rs` | `claude` sessions behind the `Runner` trait (fake for tests): transcripts, Job Object timeouts and kills, resume; recorded streams in `tests/fixtures/stream-json/` |
| `src/transcript.rs` | Turns a session's stream-json file into the entries the dashboard's session view shows |
| `src/awake.rs` | Keeps the PC from sleeping while an issue runs |
| `src/store.rs` | SQLite run log in the data directory (queue, running issues, steps, "needs you", messages for sessions); the driver loads it at startup and writes every command |
| `src/notify.rs` | ntfy pushes: the rule `Watcher::pushes` (one per new Needs you item, PR waiting for the owner, review-limit wait, finished milestone and pause; each milestone's first read is its baseline) and the task that sends them behind the `Notifier` trait (fake for tests) |
| `src/plugin.rs` | Embeds `plugin/` in release builds and writes it to `<data_dir>/plugin/<version>/`; debug builds use the source folder |
| `plugin/` | The Claude Code plugin every session loads with `--plugin-dir`: the `implement`, `review` and `fix-ci` skills (`/afterhours:<skill>`) and `skills/implement/ISSUE-FORMAT.md`, the issue body they expect |
| `.claude/skills/` | Skills for working on afterhours itself, not shipped: `/implement <issue>` takes an issue to a PR for the owner to review |

## Conventions

- `bash scripts/check.sh` must pass: rustfmt, clippy with `-D warnings`, tests, svelte-check
  with `--fail-on-warnings`, dashboard build.
- Keep rules in pure functions (`pipeline::apply`, the picker) and test them directly. GitHub
  and `claude` go behind traits with in-memory fakes; tests never call the network, spend
  tokens or touch a real repository. Each rule in the design doc's "Safety and failures"
  section gets a test.
- Shared types live in `src/model.rs` with `#[ts(export)]`. Never edit `web/src/lib/types/`
  by hand; run `cargo test` and commit the regenerated files with the change.
- The daemon listens on 127.0.0.1 only. Remote access is `tailscale serve`'s job.
- Svelte 5 runes only (`$state`, `$derived`, `$effect`, `$props`, snippets, `onclick=`).
  The compiler runs in runes mode, so `export let`, `$:` and `on:click` fail to build.
- Add a dependency only when a feature needs it, with `cargo add` / `npm install -D`.
- A project may run its own implement prompt (`[project] implement`, one placeholder `{issue}`). The
  driver relies only on its contract: work on the current branch without renaming it; end with an
  open PR against the named base that closes the issue, or stop by commenting the question, adding
  `needs-design` and unassigning; never merge.
- The skills in `plugin/` are project-neutral: a target project's own `CLAUDE.md` / `AGENTS.md`
  says how to build and test it. No skill merges a PR (`gh pr merge`) or renames the branch.
- Windows first: process trees are killed through Job Objects, worktree scripts run through
  the configured Git Bash, paths may contain spaces.
- Config fields are added with the feature that reads them, in `config.rs` and
  `config.example.toml` together (a test parses the example).
