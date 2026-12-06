//! The run log in SQLite: steps, session ids, worktrees, failure counts and the pause state,
//! so a restarted daemon picks up where it stopped. Session transcripts are files beside it.
//!
//! Planned. Design doc: "Safety and failures" (the driver or PC dies mid-issue).
