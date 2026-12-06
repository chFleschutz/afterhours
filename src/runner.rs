//! Runs one `claude -p --output-format stream-json` session per step in the issue's worktree:
//! writes the transcript, records the session id, enforces the hard timeout with a Windows
//! Job Object (closing it kills the whole process tree) and resumes with `--resume` after a
//! crash or a usage-limit wait.
//!
//! Planned: a trait the pipeline depends on, the real runner and a fake for tests.
//! Design doc: "Each issue", "Safety and failures".
