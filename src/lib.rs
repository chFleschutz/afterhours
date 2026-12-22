//! afterhours: a local driver that takes the issues of queued GitHub milestones to merged or
//! ready-for-review PRs, a few at once, and the API and dashboard it serves.
//!
//! The module map and conventions are in `CLAUDE.md`; the behaviour is specified in the
//! design doc linked from there.

pub mod api;
pub mod awake;
pub mod client;
pub mod config;
pub mod github;
pub mod init;
pub mod model;
pub mod notify;
pub mod picker;
pub mod pipeline;
pub mod plugin;
pub mod runner;
pub mod setup;
pub mod store;
pub mod transcript;
pub mod worktree;
