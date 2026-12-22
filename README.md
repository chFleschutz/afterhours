# afterhours

Runs autonomous agent loops over GitHub milestones on your PC and shows them on a dashboard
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
   and start the milestone on the dashboard (or run `afterhours start <milestone>`).

An issue is **ready** when you wrote it, nobody is assigned, no open issue blocks it and it is not
labelled `needs-design` or `idea`. For each ready one afterhours implements the issue, reviews the
PR and waits for CI. A PR whose issue is labelled `auto-merge` is then merged; every other one waits
for you.

## Several milestones, several issues at once

**Add** puts more milestones in the queue. **At once** says how many issues run at the same time,
from 1 to 4:

- With 1, the milestones run one after the other: an issue of the next one starts only when the
  first has nothing ready.
- With more, the milestones share the places: with 2 at once and two milestones, each gets one.

Both can change while issues run. Sessions that run at once use up your Claude limit faster, and
their PRs can conflict. An `auto-merge` PR that does gets a session that resolves the conflict before
it merges; any other says so, and **Send back** has a session resolve it.

## When it needs you

The dashboard shows it first, and [ntfy](https://ntfy.sh) can push it to your phone (`[notify]` in
the config).

| What | What to do |
|---|---|
| A session has a question | Read it on the dashboard and answer right there: **Answer and continue**. The session gets your text and goes on; it is also posted as your comment on the issue |
| A PR waits for your merge | Merge or close it. To have something changed, **Send back** and write what |
| You stopped an issue | **Continue**, with a message for the session if you like. Stopped while it waited for CI, the PR is reviewed again first |
| An issue failed | See what the session did, then **Try again**, with a message if you like |
| Too many PRs of a milestone wait (`max_waiting_prs`, default 3) | Merge or close one; its next issue then starts |

You can answer on GitHub too: comment, unassign the issue and remove `needs-design`.

To tell a running session something, stop its issue, write and continue: the session goes on where
it was, with your message.

**Pause** lets the running issues finish and starts nothing after them; **Stop** ends every session
at once, and **Stop** on an issue only that one. The PC stays awake while an issue runs.

From a terminal: `afterhours status`, `start [milestone]`, `pause`, `stop [issue]`,
`queue [add|remove|first <milestone>]`, `parallel <n>`, `reply <issue> "<text>"`,
`hand-back <issue>` and `logs [issue]`.
On the phone, reach the dashboard through [Tailscale](https://tailscale.com/kb/1312/serve)
(`tailscale serve 7400`) and add it to the home screen.

afterhours works on one project at a time: `afterhours init --force` in another checkout switches
it.

Development and conventions: see [CLAUDE.md](CLAUDE.md).
