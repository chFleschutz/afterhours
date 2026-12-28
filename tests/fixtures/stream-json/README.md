# `claude` stream recordings

Real output of `claude -p --output-format stream-json --verbose` (Claude Code 2.1.337), the
input of the runner's parser tests in `src/runner.rs`. Lines are trimmed: the bulky init
lists, usage and timing telemetry are left out and the working directory is replaced. Nothing
else is edited. The exception is `api-error.jsonl`.

| File | Recorded from |
|---|---|
| `success.jsonl` | A one-turn session that answered "ok" (exit code 0). |
| `error-result.jsonl` | `--resume` with a session id that does not exist (exit code 1). |
| `usage-limit-session-record.jsonl` | A real usage-limit hit, taken from a Claude Code session file (`~/.claude/projects/...`), not from a `stream-json` run. |
| `held.jsonl` | An implement session that the plugin's `Stop` hook held once before its PR was open (exit code 0), with `--include-hook-events` (Claude Code 2.1.357). A stub answered for the API and for `gh`, so nothing in it is a model's words. |
| `api-error.jsonl` | **Not recorded.** Put together from Claude Code's documentation (headless mode and error reference) and the fields of the other files: a session whose requests the API refuses. |

`api-error.jsonl` stands in until a real run meets such an outage: then replace it with that
transcript.

The usage-limit record is a gap, too: no `stream-json` run has hit the limit yet. The record
carries the same `rate_limit_info` object (`status: "rejected"`, `resetsAt`) that `stream-json`
prints in its `rate_limit_event` lines (see `success.jsonl`, where the status is `allowed`).
When a real run hits the limit, add its transcript here as `usage-limit.jsonl` and test against
it.
