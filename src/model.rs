//! Types shared by the daemon, the CLI and the dashboard.
//!
//! `cargo test` exports every `#[ts(export)]` type to `web/src/lib/types/` (see
//! `.cargo/config.toml`). Never edit the generated files by hand; commit them with the change.

use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// Whether the driver is working on its milestone.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum RunState {
    /// Not launched on a milestone yet.
    #[default]
    Idle,
    /// Working through the milestone's ready issues.
    Running,
    /// Pause requested: the current issue finishes (PR, review and CI), then the driver waits.
    Pausing,
    /// Waiting for the owner to start again.
    Paused,
    /// Stopped by the owner; the interrupted issue is in "needs you".
    Stopped,
}

/// A GitHub issue as the dashboard lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct IssueRef {
    #[ts(type = "number")]
    pub number: u64,
    pub title: String,
    pub url: String,
    /// The PR that matters for the issue's group: the one waiting for the owner, or the
    /// merged one.
    pub pr: Option<PrLink>,
    /// Why the issue is in its group when the group name does not say, e.g. its blockers.
    pub note: Option<String>,
}

impl IssueRef {
    /// An issue without PR or note.
    pub fn new(number: u64, title: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            number,
            title: title.into(),
            url: url.into(),
            pr: None,
            note: None,
        }
    }
}

/// A link to a pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct PrLink {
    #[ts(type = "number")]
    pub number: u64,
    pub url: String,
}

/// An issue in the "needs you" group, with what the owner has to do about it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct NeedsYouItem {
    pub issue: IssueRef,
    pub reason: String,
}

/// The step an issue is in while the driver works on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum Step {
    Implement,
    Review,
    Ci,
}

/// The issue the driver is working on now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct RunningIssue {
    pub issue: IssueRef,
    pub step: Step,
    /// When the current step started, in Unix seconds.
    #[ts(type = "number")]
    pub step_started_at: u64,
    /// The API path of the step's session transcript, once a session runs.
    pub transcript: Option<String>,
    /// Set while the step waits for the Claude usage limit to reset: when it resets, in
    /// Unix seconds.
    #[ts(type = "number | null")]
    pub waiting_for_limit_until: Option<u64>,
}

/// Everything the dashboard shows. The groups follow the design doc's Dashboard section,
/// with the items that need the owner first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct DashboardState {
    pub milestone: Option<String>,
    pub run_state: RunState,
    pub needs_you: Vec<NeedsYouItem>,
    pub running: Option<RunningIssue>,
    pub ready_next: Vec<IssueRef>,
    pub waiting_for_merge: Vec<IssueRef>,
    pub blocked: Vec<IssueRef>,
    pub done: Vec<IssueRef>,
    /// When the driver last read the milestone from GitHub, in Unix seconds.
    #[ts(type = "number | null")]
    pub synced_at: Option<u64>,
    /// Why the last read from GitHub failed; `None` after a good read. The groups keep the
    /// last good read meanwhile.
    pub github_error: Option<String>,
}

/// How a recorded step ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum StepOutcome {
    /// An open PR is linked to the issue.
    Done,
    /// The session stopped with a question for the owner.
    Stopped,
    Failed,
    /// The owner's Stop ended it.
    Killed,
}

/// One step from the run log, as `GET /api/steps` lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct StepEntry {
    #[ts(type = "number")]
    pub issue: u64,
    pub step: Step,
    pub attempt: u32,
    /// Unix seconds.
    #[ts(type = "number")]
    pub started_at: u64,
    /// Unix seconds; `None` while the step runs or when it was interrupted.
    #[ts(type = "number | null")]
    pub ended_at: Option<u64>,
    pub outcome: Option<StepOutcome>,
    /// The API path of the step's session transcript, when it has one.
    pub transcript: Option<String>,
}

/// Body of `POST /api/start`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct StartRequest {
    pub milestone: String,
}
