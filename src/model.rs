//! Types shared by the app and its page.
//!
//! `cargo test` exports every `#[ts(export)]` type to `web/src/lib/types/` (see
//! `.cargo/config.toml`). Never edit the generated files by hand; commit them with the change.

use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// The step an issue is in while the driver works on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum Step {
    Implement,
    Review,
    Ci,
    /// The last session on a milestone's own PR: it merges the default branch in, runs the
    /// project's full tests and says how to try it. Also makes the changes the owner asks for.
    Finish,
    /// The project's gate command on a milestone's branch, and the session that fixes what it
    /// found.
    Gate,
}

/// How a recorded step ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum StepOutcome {
    /// It did what it was for.
    Done,
    /// The session stopped with a question for the owner.
    Stopped,
    Failed,
    /// The owner's Stop ended it.
    Killed,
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

/// Part of a transcript, as the page follows it.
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

// What the window shows. `view.rs` builds these from the driver's state; the page decides
// nothing by itself: every status, reason and allowed action comes from here.

/// Everything the window shows.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct AppState {
    pub version: String,
    /// In the order the owner opened them.
    pub projects: Vec<Project>,
    /// What waits for the owner, over all projects, the longest wait first.
    pub turns: Vec<Turn>,
    /// What runs now, over all projects, the one that started first on top.
    pub working: Vec<Work>,
    /// How many Claude sessions run at once on this PC, for all projects together.
    pub at_once: u32,
    /// The most `at_once` can be.
    pub most_at_once: u32,
    pub claude: Claude,
    /// Windows notifications are on.
    pub notifications: bool,
    /// "Pause all" paused at least one project that has not been resumed, so "Resume all" does
    /// something.
    pub paused_together: bool,
    /// When the owner last had the window in front of them before now, in Unix seconds. "Since
    /// you left" begins here.
    #[ts(type = "number | null")]
    pub left_at: Option<u64>,
}

/// The Claude plan and sign-in all projects share.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct Claude {
    /// Set while sessions wait for the usage limit to reset: when it does, in Unix seconds.
    #[ts(type = "number | null")]
    pub limited_until: Option<u64>,
    /// The share of the plan's five-hour window that is used, 0 to 100, when `claude` said.
    pub five_hours: Option<f32>,
    /// The share of the plan's week that is used, 0 to 100, when `claude` said.
    pub week: Option<f32>,
    /// When the sign-in ends, in Unix seconds, once that is less than a week away.
    #[ts(type = "number | null")]
    pub sign_in_ends: Option<u64>,
    /// `claude` is missing or signed out, or Claude does not answer: no session starts before
    /// that is over, but for one that tries it now and then.
    pub problem: Option<Problem>,
}

/// Something outside the work itself that keeps a project from going on. Never an issue's
/// failure: the work waits and goes on by itself once it is fixed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct Problem {
    pub kind: ProblemKind,
    /// One sentence for the owner.
    pub text: String,
    /// What the button beside it does; `None` when the owner has to do it elsewhere.
    pub fix: Option<Fix>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum ProblemKind {
    /// The folder is gone or moved.
    FolderGone,
    NoGit,
    /// Not a git repository.
    NotARepository,
    /// No `origin` on GitHub.
    NoRemote,
    /// GitHub does not show the repository to the owner, or they cannot write to it.
    NoAccess,
    GhMissing,
    GhSignedOut,
    ClaudeMissing,
    ClaudeSignedOut,
    /// GitHub or Claude cannot be reached.
    Offline,
    DiskFull,
    /// The project's run log is open elsewhere or cannot be written.
    Storage,
}

/// What the button beside a [`Problem`] does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum Fix {
    /// Opens `gh auth login` in a terminal window.
    SignInGithub,
    /// Opens `claude auth login` in a terminal window.
    SignInClaude,
    /// Picks the project's folder again.
    ChooseFolder,
    /// Looks again.
    Retry,
}

/// Whether a project's driver takes issues.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum Activity {
    /// Nothing is switched on.
    #[default]
    Off,
    Working,
    /// Paused, but issues that run finish first.
    Pausing,
    Paused,
}

/// An open project.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct Project {
    /// `owner/name` in lower case; for a folder without a repository, its path.
    pub id: String,
    /// The repository's name, or the folder's.
    pub name: String,
    /// `owner/name` as GitHub spells it.
    pub repo: Option<String>,
    /// The main checkout.
    pub path: String,
    pub default_branch: String,
    pub activity: Activity,
    /// Why it is paused, when the owner did not do it.
    pub paused_because: Option<String>,
    pub problems: Vec<Problem>,
    /// When it was last read from GitHub, in Unix seconds; `None` before the first read.
    #[ts(type = "number | null")]
    pub read_at: Option<u64>,
    /// The open milestones with open issues, and those with a PR of their own.
    pub milestones: Vec<Milestone>,
    /// The open issues without a milestone, `idea`s left out.
    pub loose: Vec<IssueRow>,
    pub settings: ProjectSettings,
}

/// What the owner can set for a project. Each has a default that fits most.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(default)]
#[ts(export)]
pub struct ProjectSettings {
    /// A command that Git Bash runs in every new worktree.
    pub prepare: Option<String>,
    /// The project's own implement prompt, with `{issue}` for the number.
    pub implement: Option<String>,
    /// A command that Git Bash runs on a milestone's branch. Only its exit code 0 lets the
    /// milestone's PR become ready.
    pub gate: Option<String>,
    /// The files that say whether work is good, such as workflows and check scripts. A milestone's
    /// PR lists every change of them. In a pattern `*` stays inside one folder and `**` crosses
    /// folders.
    pub checks: Vec<String>,
    /// The files of which it lists only a loss: a deleted one, or removed lines.
    pub tests: Vec<String>,
}

impl Default for ProjectSettings {
    fn default() -> Self {
        Self {
            prepare: None,
            implement: None,
            gate: None,
            checks: vec![".github/**".to_owned(), ".claude/**".to_owned()],
            tests: Vec::new(),
        }
    }
}

/// A milestone: its issues land in one branch, which ends as one PR.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct Milestone {
    /// The whole title, which names it in every [`Act`].
    pub title: String,
    /// `M54` when the title begins with such a code.
    pub code: Option<String>,
    /// The title without the code.
    pub name: String,
    pub url: String,
    pub phase: Phase,
    /// In the order they are taken, those that landed last.
    pub issues: Vec<IssueRow>,
    /// How many issues the milestone has, those already closed left out.
    pub total: u32,
    pub landed: u32,
    /// How many could start now or once others landed, without the owner.
    pub can_run: u32,
    /// How many need a decision from the owner before they can start.
    pub need_decision: u32,
    /// How many are assigned to the owner, so the driver leaves them alone.
    pub yours: u32,
    /// The milestone's PR into the default branch, once there is one.
    pub pr: Option<Pr>,
    /// The milestone's own work on that PR (the last tests, a conflict, changes the owner
    /// asked for), numbered by the PR. `None` before the first.
    pub own: Option<IssueRow>,
    /// Why it cannot run, e.g. because another branch for it is open already.
    pub refused: Option<String>,
    pub actions: Vec<Action>,
    /// What happened, the newest last, the last 50 at most.
    pub history: Vec<Moment>,
}

/// Where a milestone is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum Phase {
    /// Not switched on. Some of it may have landed already.
    #[default]
    Off,
    /// Switched on.
    Working,
    /// Switched off, but issues of it that run finish first.
    Pausing,
    /// Nothing more can land without the owner: the milestone's PR gets its last tests.
    Finishing,
    /// Its PR waits for the owner's Merge.
    Ready,
    /// Merged into the default branch since the owner last looked.
    Merged,
}

/// An issue, or a milestone's own work, with everything the owner can know and do about it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct IssueRow {
    #[ts(type = "number")]
    pub number: u64,
    pub title: String,
    pub url: String,
    pub status: Status,
    /// Why it has that status, as one short sentence without a full stop, when the status
    /// alone does not say it: "Waits for #1043, same area".
    pub reason: Option<String>,
    /// What its session asked (Markdown), for [`Status::Question`].
    pub question: Option<String>,
    /// Since when it has that status, in Unix seconds, when that is known.
    #[ts(type = "number | null")]
    pub since: Option<u64>,
    /// The step it is in, for [`Status::Working`].
    pub step: Option<Step>,
    pub pr: Option<Pr>,
    /// Every step so far, the oldest first.
    pub steps: Vec<StepView>,
    /// What the owner can do about it now.
    pub actions: Vec<Action>,
    /// A session answers the owner now without going on, or shows in a terminal.
    pub talk: Option<TalkView>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum Status {
    /// A session works on it, or it waits for CI.
    Working,
    /// Its session stopped with a question.
    Question,
    /// A step failed; `reason` says why.
    Failed,
    /// The review left findings open, or someone else commented: only the owner can let it
    /// land.
    Look,
    /// Its own PR waits for the owner's Merge.
    Ready,
    /// The driver takes it by itself as soon as there is a place.
    Next,
    /// The driver takes it by itself once what `reason` names is through.
    Waiting,
    /// Could run, but nothing switched it on.
    Idle,
    /// Labelled `needs-design`, and no session asks: the owner has to decide something first.
    Decision,
    /// The owner stopped it.
    Stopped,
    /// The driver never takes it as it is; `reason` says why.
    Skipped,
    /// In the milestone's branch.
    Landed,
}

/// What the owner can do about an issue or a milestone. Each is one [`Act`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum Action {
    /// Switch a milestone on; an issue: run it alone, with its own PR.
    Run,
    /// Switch it off again. What runs finishes.
    Pause,
    /// Let its session go on, with or without words.
    Continue,
    /// Give a decision to an issue that has not run yet.
    Decide,
    /// Ask its session something without letting it go on.
    Ask,
    /// Write to the session that runs.
    Tell,
    Stop,
    Merge,
    /// Continue on a PR that is ready: say what should change.
    RequestChanges,
    /// Land it although the review left findings or someone else commented. For a milestone: take
    /// its PR as it is, though issues are missing.
    LandAnyway,
    /// Take an issue that is assigned to the owner for the driver.
    Take,
    /// Take an item off "Your turn".
    Dismiss,
    /// Open its session in a terminal window.
    OpenTerminal,
    /// Open its worktree in Explorer or VS Code.
    OpenWorktree,
    /// Close the milestone's PR and delete its branch. The issues stay open.
    Discard,
}

/// A step of an issue in the run log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct StepView {
    pub step: Step,
    pub attempt: u32,
    #[ts(type = "number")]
    pub started_at: u64,
    #[ts(type = "number | null")]
    pub ended_at: Option<u64>,
    pub outcome: Option<StepOutcome>,
    /// Names the transcript for `follow`, when a session ran, or the output of a command.
    pub transcript: Option<String>,
    /// What happened in a step without a session, as one sentence: "The checks on GitHub
    /// passed."
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct TalkView {
    pub transcript: String,
    #[ts(type = "number")]
    pub since: u64,
    pub terminal: bool,
}

/// A pull request as the owner needs it to decide.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct Pr {
    #[ts(type = "number")]
    pub number: u64,
    pub url: String,
    /// The commit the owner sees: a Merge counts for this one only.
    pub head: String,
    /// The branch it merges into.
    pub into: String,
    pub draft: bool,
    pub checks: Checks,
    pub conflicts: bool,
    pub files: u32,
    pub added: u32,
    pub removed: u32,
    pub open_threads: u32,
    pub resolved_threads: u32,
    /// What is still open on it: the review threads nobody resolved, and what others said on it
    /// or on its issue.
    pub findings: Vec<Finding>,
    /// What the owner has to do before they merge it, as its sessions wrote it.
    pub before_merging: Vec<Before>,
    /// What it does, from its text (Markdown).
    pub summary: Option<String>,
    /// What sessions decided that the issues left open.
    pub decided: Vec<Decision>,
    /// The tests and checks that its commits changed, as git has it. On a milestone's PR only.
    pub changed_checks: Vec<ChangedChecks>,
    /// How to try it, from its text (Markdown).
    pub try_it: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum Checks {
    /// The repository runs none on this PR.
    None,
    Running,
    Passed,
    Failed,
}

/// A choice a session made for the owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct Decision {
    /// The issue it belongs to, on a milestone's PR.
    #[ts(type = "number | null")]
    pub issue: Option<u64>,
    pub text: String,
    pub undo: Option<String>,
}

/// The tests and checks that one issue changed, or the milestone's own work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct ChangedChecks {
    /// `None` for the own work.
    #[ts(type = "number | null")]
    pub issue: Option<u64>,
    /// The own work's commits that changed them, shortened.
    pub commits: Vec<String>,
    pub files: Vec<ChangedFile>,
    /// How many files there are beside those.
    pub more: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct ChangedFile {
    pub path: String,
    /// In a word or in lines: "deleted", "+4 −1".
    pub what: String,
}

/// Something on a pull request that is still open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct Finding {
    /// The file it is about.
    pub path: Option<String>,
    /// Who wrote it, when it was neither the owner nor a session.
    pub by: Option<String>,
    /// Its beginning (Markdown).
    pub text: String,
    pub url: String,
}

/// Something to do before a merge, such as a secret to add.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct Before {
    /// The issue it belongs to, on a milestone's PR.
    #[ts(type = "number | null")]
    pub issue: Option<u64>,
    /// Markdown.
    pub text: String,
}

/// What a [`Turn`] or [`Work`] is about.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, TS)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
#[ts(export)]
pub enum Subject {
    Issue(#[ts(type = "number")] u64),
    Milestone(String),
    /// The project itself, for one that is paused or has a problem.
    Project,
}

/// Something that waits for the owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct Turn {
    /// The project's id.
    pub project: String,
    pub subject: Subject,
    pub kind: TurnKind,
    /// The issue's or milestone's title without a code, or the problem's sentence.
    pub title: String,
    /// Why a worktree was kept, as one short sentence without a full stop. The other kinds have
    /// their reason elsewhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub reason: Option<String>,
    /// Unix seconds.
    #[ts(type = "number")]
    pub since: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum TurnKind {
    Question,
    Failed,
    /// [`Status::Look`].
    Look,
    Merge,
    /// The project paused after two failures in a row.
    Paused,
    Problem,
    /// The worktree of an issue that is over is still there: it holds work that is nowhere else,
    /// or git did not remove it.
    WorktreeKept,
}

/// Something that runs now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct Work {
    pub project: String,
    pub subject: Subject,
    pub title: String,
    pub step: Step,
    /// When the step started, in Unix seconds.
    #[ts(type = "number")]
    pub since: u64,
    /// What it does right now, in a few words: "Edit forces.cppm", "Waits for CI".
    pub now: Option<String>,
}

/// One line of a milestone's history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct Moment {
    /// Unix seconds.
    #[ts(type = "number")]
    pub at: u64,
    pub kind: MomentKind,
    #[ts(type = "number | null")]
    pub issue: Option<u64>,
    /// Lines added and removed, for [`MomentKind::Landed`].
    pub size: Option<(u32, u32)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum MomentKind {
    Started,
    Landed,
    Asked,
    Failed,
    Stopped,
    Ready,
    Merged,
}

/// What the owner tells a project to do. `issue` is an issue's number, or a milestone PR's for
/// the milestone's own work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "act", rename_all = "snake_case")]
#[ts(export)]
pub enum Act {
    /// Switch a milestone on. Without `anyway` one that would get a new branch answers
    /// [`ActErrorKind::Confirm`] when its relations or its description speak against that.
    Run {
        milestone: String,
        anyway: bool,
    },
    /// Switch it off. Its running issues finish.
    Pause {
        milestone: String,
    },
    /// Run one issue by itself, with its own PR into the default branch.
    RunIssue {
        #[ts(type = "number")]
        issue: u64,
    },
    /// Start nothing new in the whole project. What runs finishes.
    PauseProject,
    ResumeProject,
    /// End the project's sessions now. They go on at [`Act::ResumeProject`].
    StopNow,
    /// Let an issue go on, with the owner's words for its session. Also answers a question,
    /// gives a decision and requests changes.
    Continue {
        #[ts(type = "number")]
        issue: u64,
        text: Option<String>,
    },
    /// Write to an issue's session without letting the issue go on; one that runs reads it at
    /// its next step.
    Ask {
        #[ts(type = "number")]
        issue: u64,
        text: String,
    },
    Stop {
        #[ts(type = "number")]
        issue: u64,
    },
    /// Merge PR `pr` into the default branch, if its head is still `head`. Without `anyway`
    /// something that is no obstacle for GitHub but worth a look answers
    /// [`ActErrorKind::Confirm`].
    Merge {
        #[ts(type = "number")]
        pr: u64,
        head: String,
        anyway: bool,
    },
    /// `issue` is the PR's number for a milestone's own work.
    LandAnyway {
        #[ts(type = "number")]
        issue: u64,
    },
    Take {
        #[ts(type = "number")]
        issue: u64,
    },
    Dismiss {
        subject: Subject,
        kind: TurnKind,
    },
    OpenTerminal {
        #[ts(type = "number")]
        issue: u64,
    },
    OpenWorktree {
        #[ts(type = "number")]
        issue: u64,
        /// In VS Code instead of Explorer.
        editor: bool,
    },
    Discard {
        milestone: String,
    },
    Settings {
        settings: ProjectSettings,
    },
    /// Do what a [`Problem`]'s button says.
    Fix {
        fix: Fix,
    },
    /// Read GitHub now.
    Refresh,
}

/// Why an [`Act`] was not carried out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct ActError {
    pub kind: ActErrorKind,
    /// For the owner: a sentence, or several with a line for each.
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum ActErrorKind {
    /// It does not fit how things are now.
    Rejected,
    /// It works, but `text` is worth knowing first: send it again with `anyway`.
    Confirm,
    /// GitHub did not carry it out.
    Github,
    /// The run log could not record it.
    Storage,
    /// The project is closed.
    Closed,
}
