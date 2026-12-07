# afterhours

Runs autonomous agent loops over a GitHub milestone on your PC and shows them on a dashboard
you can open from the PC or your phone.

## Requirements

Rust (stable), Node 24+, git with Git Bash, the GitHub CLI (`gh`, logged in) and Claude Code
(`claude`, logged in).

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
   or `AGENTS.md`). See `config.example.toml` for the other settings.
2. `afterhours serve` runs the daemon, with the dashboard at http://127.0.0.1:7400;
   `afterhours install` starts it at every logon instead.
3. Put issues in a milestone, written as `plugin/skills/implement/ISSUE-FORMAT.md` describes,
   and run `afterhours start <milestone>`.

`afterhours status | pause | stop | logs [issue]` control it from a terminal. The dashboard
is one responsive web page; on the phone, reach it through
[Tailscale](https://tailscale.com/kb/1312/serve) (`tailscale serve 7400`) and add it to the
home screen. afterhours works on one project at a time: `afterhours init --force` in another
checkout switches it.

Development and conventions: see [CLAUDE.md](CLAUDE.md).
