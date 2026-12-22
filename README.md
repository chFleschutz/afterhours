# afterhours

Runs autonomous agent loops over a GitHub milestone on your PC and shows them on a dashboard
you can open from the PC or your phone.

## Requirements

Rust (stable), Node 24+, git with Git Bash, the GitHub CLI (`gh`, logged in) and Claude Code
(`claude`, logged in). The project is on GitHub and its default branch is `main`.

## Build

```
cd web && npm ci && npm run build && cd ..
cargo build --release
```

Copy `target/release/afterhours.exe` to a folder on your PATH that stays put.

## Use it on a project

1. In the project's checkout, run `afterhours init`. It reads the GitHub repository from
   `origin`, writes `%LOCALAPPDATA%\afterhours\config.toml`, creates the labels the pipeline
   reads and says what is missing (`gh` login, `claude`, Git Bash, the project's `CLAUDE.md`
   or `AGENTS.md`). See `config.example.toml` for the other settings, such as
   your own implement prompt or a setup command for each new worktree.
2. `afterhours serve` runs the daemon, with the dashboard at http://127.0.0.1:7400;
   `afterhours install` starts it at every logon instead.
3. Put issues in a milestone, written as `plugin/skills/implement/ISSUE-FORMAT.md` describes,
   and pick the milestone on the dashboard (or run `afterhours start <milestone>`).

An issue is **ready** when you wrote it, nobody is assigned, no open issue blocks it and it is not
labelled `needs-design` or `idea`. afterhours takes the ready ones one at a time: it implements the
issue, reviews the PR and waits for CI. A PR whose issue is labelled `auto-merge` is then merged;
every other one waits for you.

## When it needs you

The dashboard shows it first, and [ntfy](https://ntfy.sh) can push it to your phone (`[notify]` in
the config).

| What | What to do |
|---|---|
| A question on the issue | Answer in a comment, then **Hand back**; the session goes on |
| A PR waits for your merge | Merge or close it. To have something changed, comment on the PR, then **Send back** |
| You stopped an issue | **Continue**: the stopped session goes on and reads what you wrote meanwhile. Stopped while it waited for CI, the PR is reviewed again first |
| An issue failed | See what the session did, then **Try again** |
| Too many PRs wait (`max_waiting_prs`, default 3) | Merge or close one; the next issue then starts |

Handing back means: unassign the issue and remove `needs-design`. You can do that on GitHub too.

**Pause** lets the running issue finish and starts nothing after it; **Stop** ends its session at
once. The PC stays awake while an issue runs.

From a terminal: `afterhours status | start | pause | stop | hand-back <issue> | logs [issue]`.
On the phone, reach the dashboard through [Tailscale](https://tailscale.com/kb/1312/serve)
(`tailscale serve 7400`) and add it to the home screen.

afterhours works on one project at a time: `afterhours init --force` in another checkout switches
it.

Development and conventions: see [CLAUDE.md](CLAUDE.md).
