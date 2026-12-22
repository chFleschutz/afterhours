//! Types shared by the daemon, the CLI and the dashboard.
//!
//! `cargo test` exports every `#[ts(export)]` type to `web/src/lib/types/` (see
//! `.cargo/config.toml`). Never edit the generated files by hand; commit them with the change.

use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// The most issues the driver works on at once: they share one PC and one Claude plan.
pub const MAX_PARALLEL: u32 = 4;

/// Whether the driver is working on its queue of milestones.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum RunState {
    /// Not started yet, or nothing is queued.
    #[default]
    Idle,
    /// Working through the ready issues of the queued milestones.
    Running,
    /// Pause requested: the running issues finish (PR, review and CI), then the driver waits.
    Pausing,
    /// Waiting for the owner to start again.
    Paused,
    /// Stopped by the owner; the interrupted issues are in "needs you".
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
    /// Title of the issue's milestone.
    pub milestone: Option<String>,
    /// The PR that matters for the issue's group: the one waiting for the owner, or the
    /// merged one.
    pub pr: Option<PrLink>,
    /// Why the issue is in its group when the group name does not say, e.g. its blockers.
    pub note: Option<String>,
    /// The owner approved merging it without them (the `auto-merge` label).
    pub auto_merge: bool,
}

impl IssueRef {
    /// An issue without milestone, PR or note.
    pub fn new(number: u64, title: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            number,
            title: title.into(),
            url: url.into(),
            milestone: None,
            pr: None,
            note: None,
            auto_merge: false,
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

/// Why an issue needs the owner, which decides what they can do about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum NeedsYouKind {
    /// The implement session stopped with a question.
    Question,
    /// The owner's Stop ended its session.
    Stopped,
    /// A step failed.
    Failed,
    /// The pipeline paused after failures in a row; this issue was the last of them.
    Paused,
    /// Someone else commented on the issue. The one kind GitHub decides, not the driver.
    Comment,
    /// GitHub refused to merge its PR.
    MergeRefused,
    /// Its PR merged, but the worktree holds work the PR does not.
    WorktreeKept,
}

/// An issue in the "needs you" group, with what the owner has to do about it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct NeedsYouItem {
    pub issue: IssueRef,
    pub kind: NeedsYouKind,
    pub reason: String,
    /// What the session asked, in its own words (Markdown), for a question the driver could
    /// read.
    pub question: Option<String>,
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

/// An issue the driver is working on now.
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

/// The driver starts no new issue: as many PRs as the limit allows wait for the owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct ReviewHold {
    pub waiting: u32,
    pub limit: u32,
}

impl ReviewHold {
    /// "3 PRs wait for your review", the reason every view gives.
    pub fn reason(&self) -> String {
        match self.waiting {
            1 => "1 PR waits for your review".to_owned(),
            n => format!("{n} PRs wait for your review"),
        }
    }
}

/// Everything the dashboard shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct DashboardState {
    pub run_state: RunState,
    /// How many issues the driver works on at once.
    pub parallel: u32,
    /// The queued milestones, in the owner's order.
    pub milestones: Vec<MilestoneState>,
    pub needs_you: Vec<NeedsYouItem>,
    /// The issues that run now, the one that started first on top.
    pub running: Vec<RunningIssue>,
    /// The sessions the owner talks to outside a run of their issue.
    pub talks: Vec<Talk>,
}

/// A session that answers the owner, or that they have open in a terminal. Its issue does not
/// go on meanwhile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct Talk {
    #[ts(type = "number")]
    pub issue: u64,
    /// URL path of the transcript it goes on in.
    pub transcript: String,
    /// Unix seconds.
    #[ts(type = "number")]
    pub since: u64,
    pub terminal: bool,
}

impl Default for DashboardState {
    fn default() -> Self {
        Self {
            run_state: RunState::default(),
            parallel: 1,
            milestones: Vec::new(),
            needs_you: Vec::new(),
            running: Vec::new(),
            talks: Vec::new(),
        }
    }
}

impl DashboardState {
    /// The queued milestone with this title.
    pub fn milestone(&self, title: &str) -> Option<&MilestoneState> {
        self.milestones.iter().find(|m| m.title == title)
    }

    pub fn milestone_mut(&mut self, title: &str) -> Option<&mut MilestoneState> {
        self.milestones.iter_mut().find(|m| m.title == title)
    }

    /// The titles of the queued milestones, in order.
    pub fn queue(&self) -> Vec<String> {
        self.milestones.iter().map(|m| m.title.clone()).collect()
    }

    pub fn talk(&self, issue: u64) -> Option<&Talk> {
        self.talks.iter().find(|talk| talk.issue == issue)
    }

    pub fn runs(&self, issue: u64) -> bool {
        self.running.iter().any(|r| r.issue.number == issue)
    }
}

/// A queued milestone: every issue of it in the group GitHub decides, as of the last read. An
/// issue that runs is in no group, only in [`DashboardState::running`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct MilestoneState {
    pub title: String,
    /// In the order the driver takes them.
    pub ready_next: Vec<IssueRef>,
    pub waiting_for_merge: Vec<IssueRef>,
    pub blocked: Vec<IssueRef>,
    pub done: Vec<IssueRef>,
    /// Open issues the driver will not take as they are, with why.
    pub not_queued: Vec<IssueRef>,
    /// The open issues of the milestone, whatever group they are in.
    #[ts(type = "Array<number>")]
    pub open_issues: Vec<u64>,
    /// The open issues the driver takes again only when the owner hands them back.
    #[ts(type = "Array<number>")]
    pub hand_back: Vec<u64>,
    /// Set while a ready issue waits only because too many PRs wait for the owner.
    pub hold: Option<ReviewHold>,
    /// When the driver last read the milestone from GitHub, in Unix seconds.
    #[ts(type = "number | null")]
    pub synced_at: Option<u64>,
    /// Why the last read from GitHub failed; `None` after a good read. The groups keep the
    /// last good read meanwhile.
    pub github_error: Option<String>,
}

impl MilestoneState {
    /// A milestone that was not read from GitHub yet.
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            ..Self::default()
        }
    }
}

/// Body of `POST /api/stop`. Without one the whole pipeline stops.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct StopRequest {
    /// Stop only this issue's session; the pipeline goes on with the others.
    #[ts(type = "number | null")]
    pub issue: Option<u64>,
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

/// One entry of a session transcript, ready to show.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct TranscriptEntry {
    pub kind: TranscriptKind,
    pub text: String,
    /// Written by a sub-agent the session started.
    pub nested: bool,
}

/// What a [`TranscriptEntry`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum TranscriptKind {
    /// The session started, resumed or hit the usage limit.
    Session,
    /// The assistant's words.
    Say,
    /// A tool call with its main argument.
    Tool,
    /// The first line of a tool's output.
    Output,
    /// The first line of a tool's error.
    Error,
    /// The session's final message.
    Result,
    /// A line that is no session event, such as the setup command's output.
    Plain,
    /// What the owner wrote to the session.
    Owner,
}

/// Part of a transcript, as `GET /api/transcripts/{issue}/{file}/entries` answers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct TranscriptPage {
    pub entries: Vec<TranscriptEntry>,
    /// Pass it as `after` to get only what was written since.
    #[ts(type = "number")]
    pub next: u64,
    /// Whether older entries were left out.
    pub truncated: bool,
}

/// An open milestone, as `GET /api/milestones` lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct MilestoneInfo {
    pub title: String,
    pub url: String,
    pub open_issues: u32,
    pub closed_issues: u32,
}

/// What the daemon works on, as `GET /api/project` answers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct ProjectInfo {
    /// `owner/name` on GitHub.
    pub repo: String,
    /// The daemon's version.
    pub version: String,
    /// The most issues that can run at once.
    pub max_parallel: u32,
}

/// Body of `POST /api/issues/{issue}/dismiss`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct DismissRequest {
    pub kind: NeedsYouKind,
}

/// Body of `POST /api/start`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct StartRequest {
    /// Queued first when it is not in the queue yet; `None` starts on the queue as it is.
    pub milestone: Option<String>,
}

/// Body of `POST /api/queue/add` and `POST /api/queue/remove`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct QueueRequest {
    pub milestone: String,
}

/// Body of `POST /api/queue/move`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct MoveRequest {
    pub milestone: String,
    /// Its new place in the queue, 0 for the first.
    pub to: u32,
}

/// Body of `POST /api/parallel`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct ParallelRequest {
    /// How many issues run at once, from 1 to `max_parallel`.
    pub issues: u32,
}

/// Body of `POST /api/issues/{issue}/reply`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct ReplyRequest {
    /// What the owner tells the issue's session.
    pub text: String,
}
