# agent-dashboard

Runs autonomous agent loops over a GitHub milestone on your PC and shows them on a dashboard
you can open from the PC or your phone.

- `pipeline serve` runs the driver and serves the dashboard and its API on 127.0.0.1.
- `pipeline status | start <milestone> | pause | stop` control it from a terminal.
- The dashboard is one responsive web page; on the phone, reach it through
  [Tailscale](https://tailscale.com/kb/1312/serve) (`tailscale serve 7400`) and add it to the
  home screen.

Status: skeleton. Commands change the driver's state; picking issues and running sessions
are not built yet.

## Requirements

Rust (stable), Node 24+, git with Git Bash, the GitHub CLI (`gh`, logged in) and Claude Code
(`claude`, logged in).

## Build and run

```
cd web && npm ci && npm run build && cd ..
cp config.example.toml config.toml   # then edit
cargo run --release -- serve
```

Development and conventions: see [CLAUDE.md](CLAUDE.md).
